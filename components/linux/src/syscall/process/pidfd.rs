// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux process identity descriptors and process-directed signal delivery.

use crate::{
    file::{Descriptor, O_NONBLOCK, OpenFileDescription},
    process::{Process, pidfd::Pidfd, signal::Info},
    syscall::{
        abi::{EBADF, EINVAL, EMFILE, EPERM, ESRCH, Errno, SyscallResult},
        file::fd,
        signal::{queued_info, signal_access},
    },
};
use alloc::rc::Rc;
use core::cell::Cell;

pub(super) fn open(process: &mut Process<'_>, raw_pid: usize, raw_flags: usize) -> SyscallResult {
    let pid = raw_pid as i32;
    let flags = raw_flags as u32;
    if pid <= 0 || flags & !O_NONBLOCK != 0 {
        return Err(EINVAL);
    }
    let pid = pid as usize;
    let mut records = process.namespace.processes.borrow_mut();
    let record = records.get_mut(&pid).ok_or(ESRCH)?;
    let target = identity(process, pid, record)?;
    drop(records);
    process
        .files
        .insert(descriptor(target, flags), 0)
        .ok_or(EMFILE)
}

pub(super) fn descriptor<'a>(target: Rc<Pidfd>, flags: u32) -> Descriptor<'a> {
    Descriptor {
        node: None,
        description: Rc::new(OpenFileDescription::Pidfd {
            target,
            flags: Cell::new(2 | flags),
        }),
        close_on_exec: true,
    }
}

pub(in crate::syscall) fn proc_directory(
    process: &Process<'_>,
    path: &[u8],
) -> Result<Option<Rc<Pidfd>>, Errno> {
    let Some(pid) = path
        .strip_prefix(b"/proc/")
        .and_then(crate::vfs::local::pid)
    else {
        return Ok(None);
    };
    // Only a thread group leader's proc directory is a process descriptor.
    let mut records = process.namespace.processes.borrow_mut();
    records
        .get_mut(&pid)
        .map(|record| identity(process, pid, record))
        .transpose()
}

fn identity(
    process: &Process<'_>,
    pid: usize,
    record: &mut crate::process::namespace::ProcessRecord,
) -> Result<Rc<Pidfd>, Errno> {
    if let Some(target) = &record.pidfd {
        return Ok(Rc::clone(target));
    }
    let target = Rc::new(
        Pidfd::new(process.supervisor, pid, record.status.is_some()).map_err(super::error)?,
    );
    record.pidfd = Some(Rc::clone(&target));
    Ok(target)
}

pub(super) fn send_signal(process: &Process<'_>, index: usize, args: [usize; 6]) -> SyscallResult {
    let [descriptor, signal, address, flags, ..] = args;
    let number = signal as u32;
    if number > 64 || flags != 0 {
        return Err(EINVAL);
    }
    let description = &process.files.get(fd(descriptor)?).ok_or(EBADF)?.description;
    let (OpenFileDescription::Pidfd { target, .. }
    | OpenFileDescription::VirtualDirectory {
        process: Some(target),
        ..
    }) = description.as_ref()
    else {
        return Err(EBADF);
    };
    let registered = process
        .namespace
        .processes
        .borrow()
        .get(&target.pid)
        .and_then(|record| record.pidfd.as_ref())
        .is_some_and(|current| Rc::ptr_eq(current, target));
    if !registered {
        return Err(ESRCH);
    }
    let info = if address != 0 {
        let (signo, info) = queued_info(process, number as u8, address)?;
        if signo != number as i32 {
            return Err(EINVAL);
        }
        if (info.code >= 0 || info.code == -6) && target.pid != process.threads[index].tid {
            return Err(EPERM);
        }
        Some(info)
    } else {
        None
    };
    signal_access(process, target.pid, number as u8)?;
    if let Some(info) = info {
        process.namespace.queue_signal(target.pid, info)?;
    } else {
        process.namespace.signal_process(
            target.pid,
            Info {
                number: number as u8,
                code: 0,
                sender: process.pid,
                uid: process.credentials.uid,
                address: 0,
                value: 0,
            },
        )?;
    }
    Ok(0)
}
