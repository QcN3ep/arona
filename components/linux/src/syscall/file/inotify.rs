// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux inotify descriptor operations and committed pathname events.

use super::{Buffer, Pending, buffer::IoVectors, fd, resolve::Prepared};
use crate::{
    file::{Descriptor, O_NONBLOCK, OpenFileDescription, inotify::*},
    process::Process,
    syscall::{
        Operation, Outcome,
        abi::{self, EAGAIN, EBADF, EFAULT, EINVAL, EMFILE, ENOENT, ENOTDIR, SyscallResult},
    },
};
use alloc::{rc::Rc, vec::Vec};
use core::cell::Cell;

const DONT_FOLLOW: u32 = 0x0200_0000;
const ONLYDIR: u32 = 0x0100_0000;

pub(super) fn follows(mask: usize) -> bool {
    mask as u32 & DONT_FOLLOW == 0
}

pub(super) fn dispatch<'a>(
    process: &mut Process<'a>,
    number: usize,
    args: [usize; 6],
    paths: &mut Prepared<'a>,
) -> SyscallResult {
    if number == abi::INOTIFY_INIT1 {
        let flags = args[0] as u32;
        if flags & !(O_NONBLOCK | super::O_CLOEXEC) != 0 {
            return Err(EINVAL);
        }
        return process
            .files
            .insert(
                Descriptor {
                    node: None,
                    close_on_exec: flags & super::O_CLOEXEC != 0,
                    description: Rc::new(OpenFileDescription::Inotify {
                        state: process.namespace.inotify.instance(),
                        flags: Rc::new(Cell::new(flags & O_NONBLOCK)),
                    }),
                },
                0,
            )
            .ok_or(EMFILE);
    }
    let descriptor = process.files.get(fd(args[0])?).ok_or(EBADF)?;
    let OpenFileDescription::Inotify { state, .. } = descriptor.description.as_ref() else {
        return Err(EINVAL);
    };
    if number == abi::INOTIFY_RM_WATCH {
        if !state.remove(args[1] as i32) {
            return Err(EINVAL);
        }
        wake(&process.namespace);
        return Ok(0);
    }
    let mask = args[2] as u32;
    if mask & 0xfff == 0
        || mask & !(0xfff | DONT_FOLLOW | ONLYDIR | EXCL_UNLINK | MASK_ADD | MASK_CREATE | ONESHOT)
            != 0
        || mask & MASK_ADD != 0 && mask & MASK_CREATE != 0
    {
        return Err(EINVAL);
    }
    let resolved = paths.take()?;
    let info = resolved.info.ok_or(ENOENT)?;
    if mask & ONLYDIR != 0 && info.mode & 0o170000 != 0o040000 {
        return Err(ENOTDIR);
    }
    super::access::permit(&info, super::access::R_OK, &process.credentials.effective())?;
    state
        .add((info.device, info.inode), mask)
        .map(|wd| wd as usize)
}

pub(in crate::syscall) struct Read<'a> {
    description: Rc<OpenFileDescription<'a>>,
    buffers: IoVectors,
}

pub(super) fn read<'a>(
    process: &Process<'a>,
    description: &Rc<OpenFileDescription<'a>>,
    buffer: Buffer,
) -> Outcome<'a> {
    let buffers = match buffer.import(process) {
        Ok(buffers) => buffers,
        Err(error) => return Outcome::Complete(Err(error)),
    };
    let read = Read {
        description: Rc::clone(description),
        buffers,
    };
    if let Some(result) = read.poll(process) {
        Outcome::Complete(result)
    } else if description.flags() & O_NONBLOCK != 0 {
        Outcome::Complete(Err(EAGAIN))
    } else {
        Outcome::Pending(Operation::File(Pending::Inotify(read)))
    }
}

impl Read<'_> {
    pub fn poll(&self, process: &Process<'_>) -> Option<SyscallResult> {
        let OpenFileDescription::Inotify { state, .. } = self.description.as_ref() else {
            unreachable!()
        };
        let mut events = state.events.borrow_mut();
        let mut written = 0;
        while let Some(event) = events.front() {
            let size = event.size();
            if size > self.buffers.total_length() - written {
                return Some(if written == 0 {
                    Err(EINVAL)
                } else {
                    Ok(written)
                });
            }
            let mut bytes = [0; 16 + 256];
            event.encode(&mut bytes[..size]);
            match self.buffers.scatter_at(process, written, &bytes[..size]) {
                Ok(count) if count == size => {}
                _ => {
                    return Some(if written == 0 {
                        Err(EFAULT)
                    } else {
                        Ok(written)
                    });
                }
            }
            events.pop_front();
            written += size;
        }
        (written != 0).then_some(Ok(written))
    }
}

pub(super) struct Mutation {
    parent: Option<Inode>,
    name: Vec<u8>,
}

impl Mutation {
    pub(super) fn prepare(
        process: &Process<'_>,
        files: &fs::Client<'_>,
        number: usize,
        path: &[u8],
    ) -> Option<Self> {
        if number != abi::MKDIRAT || !process.namespace.inotify.active() {
            return None;
        }
        let end = path.iter().rposition(|byte| *byte != b'/')? + 1;
        let path = &path[..end];
        let slash = path.iter().rposition(|byte| *byte == b'/')?;
        let (parent, name) = (&path[..slash], &path[slash + 1..]);
        let parent = runtime::thread::now_ns()
            .ok()
            .and_then(|now| {
                files
                    .metadata(
                        if parent.is_empty() { b"/" } else { parent },
                        now.saturating_add(10_000_000_000),
                    )
                    .ok()
            })
            .map(|info| (info.device, info.inode));
        Some(Self {
            parent,
            name: name.to_vec(),
        })
    }

    pub(super) fn notify(&self, process: &Process<'_>) {
        let watches = &process.namespace.inotify;
        if let Some(parent) = self.parent
            && watches.notify(parent, CREATE | ISDIR, 0, &self.name, false)
        {
            wake(&process.namespace);
        }
    }
}

pub(super) fn unlinked(process: &Process<'_>, info: fs::client::Unlink, name: &[u8]) {
    let watches = &process.namespace.inotify;
    let mut notified = !info.directory && watches.notify(info.inode, ATTRIB, 0, &[], false);
    if info.last_link {
        notified |= watches.deleted(info.inode);
    }
    let mask = DELETE | if info.directory { ISDIR } else { 0 };
    notified |= watches.notify(info.parent, mask, 0, name, false);
    if notified {
        wake(&process.namespace);
    }
}

pub(super) fn rename(process: &Process<'_>, info: fs::client::Rename, from: &[u8], to: &[u8]) {
    let watches = &process.namespace.inotify;
    let cookie = watches.next_cookie();
    let directory = if info.directory { ISDIR } else { 0 };
    let mut notified = watches.notify(info.from, MOVED_FROM | directory, cookie, from, false);
    notified |= watches.notify(info.to, MOVED_TO | directory, cookie, to, false);
    if let Some((inode, _)) = info.replaced {
        notified |= watches.notify(inode, ATTRIB | directory, 0, &[], false);
    }
    notified |= watches.notify(info.moved, MOVE_SELF, 0, &[], false);
    if let Some((inode, true)) = info.replaced {
        notified |= watches.deleted(inode);
    }
    if notified {
        wake(&process.namespace);
    }
}

pub(super) fn created(process: &Process<'_>, creation: fs::client::NamedEntry) {
    if process
        .namespace
        .inotify
        .notify(creation.parent, CREATE, 0, &creation.name, false)
    {
        wake(&process.namespace);
    }
}

pub(super) fn attributes(
    process: &Process<'_>,
    info: fs::Metadata,
    entry: Option<(fs::client::NamedEntry, bool)>,
) {
    let watches = &process.namespace.inotify;
    let mask = ATTRIB
        | if info.mode & 0o170000 == 0o040000 {
            ISDIR
        } else {
            0
        };
    let mut notified = false;
    if let Some((entry, unlinked)) = entry {
        notified |= watches.notify_entry(entry.parent, mask, 0, &entry.name, false, unlinked);
    }
    notified |= watches.notify((info.device, info.inode), mask, 0, &[], false);
    if notified {
        wake(&process.namespace);
    }
}

// A short successful transfer still accesses or modifies the opened file.
pub(super) fn io(
    description: &OpenFileDescription<'_>,
    mask: u32,
    result: SyscallResult,
) -> SyscallResult {
    if result.is_ok_and(|count| count != 0) {
        match description {
            OpenFileDescription::Regular {
                _lifetime: Some(lifetime),
                ..
            }
            | OpenFileDescription::Directory {
                _lifetime: lifetime,
                ..
            } => lifetime.io(mask),
            _ => {}
        }
    }
    result
}
