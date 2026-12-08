// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! POSIX process-owned advisory locking through fcntl.

use super::{Pending, completion, fd, filesystem_error, outcome};
use crate::{
    file::{
        OpenFileDescription,
        flock::Inode,
        record_lock::{EOF, Lock, Mode, Waiter},
    },
    process::Process,
    syscall::{
        Outcome,
        abi::{EAGAIN, EBADF, EDEADLK, EFAULT, EINVAL, EOVERFLOW, Errno, SyscallResult},
    },
};
use alloc::{boxed::Box, rc::Rc};
use core::ops::Range;
use runtime::{Call, Handle};

enum Command {
    Query(usize),
    Set { blocking: bool },
}

pub(in crate::syscall) struct Operation<'a> {
    command: Command,
    fd: usize,
    description: Rc<OpenFileDescription<'a>>,
    inode: Inode,
    mode: Option<Mode>,
    range: Range<u64>,
    input: Flock,
    metadata: Option<fs::client::PendingMetadata>,
    waiter: Option<Waiter>,
}

struct Flock([u8; 32]);

impl Flock {
    fn lock_mode(&self) -> Result<Option<Mode>, Errno> {
        match i16::from_le_bytes(self.0[..2].try_into().unwrap()) {
            0 => Ok(Some(Mode::Read)),
            1 => Ok(Some(Mode::Write)),
            2 => Ok(None),
            _ => Err(EINVAL),
        }
    }

    fn whence(&self) -> i16 {
        i16::from_le_bytes(self.0[2..4].try_into().unwrap())
    }

    fn range(&self, base: u64) -> Result<Range<u64>, Errno> {
        let offset = i64::from_le_bytes(self.0[8..16].try_into().unwrap());
        let length = i64::from_le_bytes(self.0[16..24].try_into().unwrap());
        let start = i128::from(base) + i128::from(offset);
        let end = start + i128::from(length);
        let (first, last) = match length.cmp(&0) {
            core::cmp::Ordering::Less => (end, start),
            core::cmp::Ordering::Equal => (start, i128::from(EOF)),
            core::cmp::Ordering::Greater => (start, end),
        };
        if first < 0 {
            return Err(EINVAL);
        }
        if start >= i128::from(EOF) || last > i128::from(EOF) {
            return Err(EOVERFLOW);
        }
        Ok(first as u64..last as u64)
    }

    fn report(
        &self,
        process: &Process<'_>,
        address: usize,
        conflict: Option<Lock>,
    ) -> SyscallResult {
        let mut bytes = self.0;
        if let Some(lock) = conflict {
            let mode = if lock.mode == Mode::Read { 0i16 } else { 1i16 };
            let length = if lock.range.end == EOF {
                0
            } else {
                lock.range.end - lock.range.start
            };
            bytes[..2].copy_from_slice(&mode.to_le_bytes());
            bytes[2..4].copy_from_slice(&0i16.to_le_bytes());
            bytes[8..16].copy_from_slice(&lock.range.start.to_le_bytes());
            bytes[16..24].copy_from_slice(&length.to_le_bytes());
            bytes[24..28].copy_from_slice(&(lock.pid as i32).to_le_bytes());
        } else {
            bytes[..2].copy_from_slice(&2i16.to_le_bytes());
        }
        process
            .address_space
            .write(address, &bytes)
            .map_err(|_| EFAULT)?;
        Ok(0)
    }
}

// REFERENCE: https://man7.org/linux/man-pages/man2/fcntl_locking.2.html
pub(super) fn start<'a>(
    process: &Process<'a>,
    fd: usize,
    command: u32,
    argument: usize,
) -> Outcome<'a> {
    outcome(prepare(process, fd, command, argument))
}

fn prepare<'a>(
    process: &Process<'a>,
    raw: usize,
    command: u32,
    argument: usize,
) -> Result<Pending<'a>, Errno> {
    let fd = fd(raw)?;
    let description = &process.files.get(fd).ok_or(EBADF)?.description;
    if description.path_only() {
        return Err(EBADF);
    }
    let mut input = Flock([0; 32]);
    process
        .address_space
        .read(argument, &mut input.0)
        .map_err(|_| EFAULT)?;
    let mode = input.lock_mode()?;
    let whence = input.whence();
    if !matches!(whence, 0..=2) {
        return Err(EINVAL);
    }
    let command = match command {
        5 if mode.is_some() => Command::Query(argument),
        5 => return Err(EINVAL),
        6 | 7 => Command::Set {
            blocking: command == 7,
        },
        _ => unreachable!("validated record lock command"),
    };
    if matches!(command, Command::Set { .. }) {
        let access = description.flags() & 3;
        if (mode == Some(Mode::Read) && access == 1) || (mode == Some(Mode::Write) && access == 0) {
            return Err(EBADF);
        }
    }
    let inode = description.inode_identity().ok_or(EBADF)?;
    let (range, metadata) = match whence {
        0 => (input.range(0)?, None),
        1 => {
            let position = match description.as_ref() {
                OpenFileDescription::Regular { offset, .. }
                | OpenFileDescription::Directory { offset, .. } => offset.get(),
                _ => return Err(EINVAL),
            };
            (input.range(position as u64)?, None)
        }
        2 => {
            let request = match description.as_ref() {
                OpenFileDescription::Regular { file, .. } => file.start_metadata(),
                OpenFileDescription::Directory { session, .. } => session.start_metadata(),
                _ => return Err(EINVAL),
            };
            (0..0, Some(request.map_err(filesystem_error)?))
        }
        _ => unreachable!("validated record lock origin"),
    };
    Ok(Pending::RecordLock(Box::new(Operation {
        command,
        fd,
        description: Rc::clone(description),
        inode,
        mode,
        range,
        input,
        metadata,
        waiter: None,
    })))
}

impl<'a> Operation<'a> {
    pub fn call(&self) -> Option<&Handle<Call>> {
        self.metadata
            .as_ref()
            .and_then(fs::client::PendingMetadata::call)
    }

    pub fn waiting(&self) -> bool {
        self.waiter.is_some()
    }

    pub fn poll(&mut self, process: &Process<'a>, index: usize) -> Option<SyscallResult> {
        if process
            .files
            .get(self.fd)
            .is_none_or(|entry| !Rc::ptr_eq(&entry.description, &self.description))
        {
            return Some(Err(EBADF));
        }
        if let Some(request) = &mut self.metadata {
            self.range = match completion(request.try_complete())?
                .map_err(filesystem_error)
                .and_then(|info| self.input.range(info.size))
            {
                Ok(range) => range,
                Err(error) => return Some(Err(error)),
            };
            self.metadata = None;
        }
        let table = &process.namespace.record_locks;
        if let Some(mode) = self.mode {
            let lock = Lock {
                pid: process.pid,
                mode,
                range: self.range.clone(),
            };
            let conflict = table.conflicts(self.inode, &lock);
            if let Command::Query(address) = self.command {
                return Some(self.input.report(process, address, conflict));
            }
            if conflict.is_some() {
                if !matches!(self.command, Command::Set { blocking: true }) {
                    return Some(Err(EAGAIN));
                }
                if self.waiter.is_none() {
                    if table.would_deadlock(self.inode, &lock) {
                        return Some(Err(EDEADLK));
                    }
                    self.waiter = Some(table.wait(process.threads[index].tid, self.inode, lock));
                }
                return None;
            }
        }
        table.replace(self.inode, process.pid, self.range.clone(), self.mode);
        Some(Ok(0))
    }
}
