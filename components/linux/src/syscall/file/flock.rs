// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! BSD-style whole-file advisory locks.

use super::{Pending, completion, fd, filesystem_error, outcome};
use crate::{
    file::{
        OpenFileDescription,
        flock::{Inode, Mode, Owner, Waiter},
    },
    process::Process,
    syscall::{
        Outcome,
        abi::{EAGAIN, EBADF, EINVAL, Errno, SyscallResult},
    },
};
use alloc::{boxed::Box, rc::Rc};
use runtime::{Call, Handle};

const LOCK_NB: u32 = 4;

pub(in crate::syscall) struct Operation<'a> {
    description: Rc<OpenFileDescription<'a>>,
    mode: Mode,
    nonblocking: bool,
    source: Source,
    waiter: Option<Waiter>,
}

enum Source {
    Metadata(fs::client::PendingMetadata),
    Known(Inode),
}

pub(super) fn start<'a>(process: &Process<'a>, raw: usize, operation: usize) -> Outcome<'a> {
    outcome(start_inner(process, raw, operation as u32))
}

fn start_inner<'a>(process: &Process<'a>, raw: usize, command: u32) -> Result<Pending<'a>, Errno> {
    let operation = match command & !LOCK_NB {
        1 => Some(Mode::Shared),
        2 => Some(Mode::Exclusive),
        8 => None,
        _ => return Err(EINVAL),
    };
    let descriptor = process.files.get(fd(raw)?).ok_or(EBADF)?;
    let description = Rc::clone(&descriptor.description);
    if description.path_only() {
        return Err(EBADF);
    }
    let owner = owner(&description)?;
    let Some(mode) = operation else {
        owner.release();
        return Ok(Pending::Completed(Ok(0)));
    };
    let request = match description.as_ref() {
        OpenFileDescription::Regular { file, .. } => file.start_metadata(),
        OpenFileDescription::Directory { session, .. } => session.start_metadata(),
        _ => unreachable!(),
    }
    .map_err(filesystem_error)?;
    Ok(Pending::Flock(Box::new(Operation {
        description,
        mode,
        nonblocking: command & LOCK_NB != 0,
        source: Source::Metadata(request),
        waiter: None,
    })))
}

fn owner<'a>(description: &'a OpenFileDescription<'_>) -> Result<&'a Owner, Errno> {
    match description {
        OpenFileDescription::Regular { lock, .. } | OpenFileDescription::Directory { lock, .. } => {
            Ok(lock)
        }
        _ => Err(EBADF),
    }
}

impl Operation<'_> {
    pub fn call(&self) -> Option<&Handle<Call>> {
        match &self.source {
            Source::Metadata(request) => request.call(),
            Source::Known(_) => None,
        }
    }

    pub fn waiting(&self) -> bool {
        self.waiter.is_some()
    }

    pub fn poll(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        let inode = match &mut self.source {
            Source::Known(inode) => *inode,
            Source::Metadata(request) => match completion(request.try_complete())? {
                Ok(info) => {
                    let inode = (info.device, info.inode);
                    self.source = Source::Known(inode);
                    inode
                }
                Err(error) => return Some(Err(filesystem_error(error))),
            },
        };
        let Ok(owner) = owner(&self.description) else {
            unreachable!("validated flock description");
        };
        let table = &process.namespace.file_locks;
        if owner.acquire(table, inode, self.mode) {
            Some(Ok(0))
        } else if self.nonblocking {
            Some(Err(EAGAIN))
        } else {
            self.waiter
                .get_or_insert_with(|| table.wait(inode, process.pid));
            None
        }
    }
}
