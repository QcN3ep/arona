// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Pipe creation and blocking I/O.

use super::super::{
    Outcome,
    abi::{
        EAGAIN, EBADF, EBUSY, EFAULT, EINTR, EINVAL, EMFILE, ENOMEM, EPERM, EPIPE, ESPIPE,
        SyscallResult,
    },
};
use super::{
    Buffer, O_CLOEXEC, Pending,
    buffer::{CHUNK_SIZE, IoVectors},
    fd,
};
use crate::{
    file::{
        Descriptor, O_NONBLOCK, OpenFileDescription,
        pipe::{CapacityError, PIPE_BUF, PipeEnd},
    },
    process::Process,
};
use alloc::rc::Rc;
use core::cell::Cell;

pub(in crate::syscall) enum PipeIo<'a> {
    Read {
        description: Rc<OpenFileDescription<'a>>,
        buffers: IoVectors,
    },
    Write {
        description: Rc<OpenFileDescription<'a>>,
        buffers: IoVectors,
        written: usize,
        atomic: bool,
    },
}

pub(super) fn create(process: &mut Process<'_>, address: usize, flags: usize) -> SyscallResult {
    let flags = flags as u32;
    if flags & !(O_CLOEXEC | O_NONBLOCK) != 0 {
        return Err(EINVAL);
    }
    let (reader, writer) = PipeEnd::pair(&process.namespace.woken).map_err(|()| ENOMEM)?;
    let descriptor = |end: PipeEnd| Descriptor {
        node: None,
        close_on_exec: flags & O_CLOEXEC != 0,
        description: Rc::new(OpenFileDescription::Pipe {
            flags: Cell::new(u32::from(!end.read) | flags & O_NONBLOCK),
            end,
            node: None,
        }),
    };
    let first = process.files.insert(descriptor(reader), 0).ok_or(EMFILE)?;
    let Some(second) = process.files.insert(descriptor(writer), 0) else {
        process.files.close(first);
        return Err(EMFILE);
    };
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(&(first as i32).to_le_bytes());
    bytes[4..].copy_from_slice(&(second as i32).to_le_bytes());
    if process.address_space.write(address, &bytes).is_err() {
        process.files.close(first);
        process.files.close(second);
        return Err(EFAULT);
    }
    Ok(0)
}

pub(super) fn capacity(description: &OpenFileDescription<'_>) -> SyscallResult {
    match description {
        OpenFileDescription::Pipe { end, .. } => Ok(end.capacity()),
        _ => Err(EBADF),
    }
}

pub(super) fn set_capacity(
    description: &OpenFileDescription<'_>,
    size: u32,
    privileged: bool,
) -> SyscallResult {
    let OpenFileDescription::Pipe { end, .. } = description else {
        return Err(EBADF);
    };
    end.set_capacity(size, privileged)
        .map_err(|error| match error {
            CapacityError::InvalidSize => EINVAL,
            CapacityError::PermissionDenied => EPERM,
            CapacityError::Busy => EBUSY,
        })
}

pub(super) fn start<'a>(
    process: &Process<'a>,
    index: usize,
    raw: usize,
    buffer: Buffer,
    offset: Option<usize>,
    write: bool,
) -> Outcome<'a> {
    let setup = (|| {
        let description = Rc::clone(&process.files.get(fd(raw)?).ok_or(EBADF)?.description);
        let OpenFileDescription::Pipe { end, .. } = description.as_ref() else {
            unreachable!()
        };
        if offset.is_some() {
            return Err(ESPIPE);
        }
        if if write { !end.write } else { !end.read } {
            return Err(EBADF);
        }
        let buffers = buffer.import(process)?;
        Ok((description, buffers))
    })();
    let (description, buffers) = match setup {
        Ok(setup) => setup,
        Err(error) => return Outcome::Complete(Err(error)),
    };
    if crate::process::signal::delivery::next(process, index).is_some() {
        return Outcome::Restart;
    }
    let OpenFileDescription::Pipe { end, .. } = description.as_ref() else {
        unreachable!()
    };
    let nonblocking = description.flags() & O_NONBLOCK != 0;
    if write {
        let atomic = buffers.total_length() <= PIPE_BUF;
        let mut written = 0;
        if let Some(result) = try_write(
            process,
            index,
            end,
            &buffers,
            &mut written,
            atomic,
            nonblocking,
        ) {
            return Outcome::Complete(result);
        }
        Outcome::Pending(super::super::Operation::File(Pending::Pipe(
            PipeIo::Write {
                description,
                buffers,
                written,
                atomic,
            },
        )))
    } else {
        if let Some(result) = try_read(process, end, &buffers, nonblocking) {
            return Outcome::Complete(result);
        }
        Outcome::Pending(super::super::Operation::File(Pending::Pipe(PipeIo::Read {
            description,
            buffers,
        })))
    }
}

impl PipeIo<'_> {
    pub fn interrupt(&self) -> (bool, SyscallResult) {
        match self {
            Self::Write { written, .. } if *written > 0 => (false, Ok(*written)),
            _ => (true, Err(EINTR)),
        }
    }

    pub fn poll(&mut self, process: &Process<'_>, index: usize) -> Option<SyscallResult> {
        let description = match self {
            Self::Read { description, .. } | Self::Write { description, .. } => {
                Rc::clone(description)
            }
        };
        let OpenFileDescription::Pipe { end, .. } = description.as_ref() else {
            unreachable!()
        };
        let nonblocking = description.flags() & O_NONBLOCK != 0;
        match self {
            Self::Read { buffers, .. } => try_read(process, end, buffers, nonblocking),
            Self::Write {
                buffers,
                written,
                atomic,
                ..
            } => try_write(process, index, end, buffers, written, *atomic, nonblocking),
        }
    }
}

fn try_read(
    process: &Process<'_>,
    end: &PipeEnd,
    buffers: &IoVectors,
    nonblocking: bool,
) -> Option<SyscallResult> {
    let total = buffers.total_length();
    if total == 0 {
        return Some(Ok(0));
    }
    if end.readable() == 0 {
        return if end.available() == 0 && end.peer_closed() {
            Some(Ok(0))
        } else if nonblocking {
            Some(Err(EAGAIN))
        } else {
            end.add_waiter(process.pid);
            None
        };
    }
    let result = end.slices(|head, tail| -> SyscallResult {
        let first = head.len().min(total);
        let mut copied = buffers.scatter(process, &head[..first])?;
        if copied == first && copied < total && !tail.is_empty() {
            let second = tail.len().min(total - copied);
            match buffers.scatter_at(process, copied, &tail[..second]) {
                Ok(more) => copied += more,
                Err(_) if copied > 0 => {}
                Err(error) => return Err(error),
            }
        }
        Ok(copied)
    });
    if let Ok(count) = result {
        end.consume(count);
    }
    Some(result)
}

fn try_write(
    process: &Process<'_>,
    index: usize,
    end: &PipeEnd,
    buffers: &IoVectors,
    written: &mut usize,
    atomic: bool,
    nonblocking: bool,
) -> Option<SyscallResult> {
    let total = buffers.total_length();
    if total == 0 {
        return Some(Ok(0));
    }
    loop {
        if end.peer_closed() {
            if *written == 0 {
                return Some(Err(EPIPE));
            }
            let _ = process.threads[index].signals.borrow_mut().pending.push(
                crate::process::signal::Info {
                    number: 13,
                    code: 0,
                    sender: process.pid,
                    uid: process.credentials.uid,
                    address: 0,
                    value: 0,
                },
            );
            return Some(Ok(*written));
        }
        let remaining = total - *written;
        if remaining == 0 {
            return Some(Ok(*written));
        }
        let free = end.free();
        if free == 0 || atomic && free < remaining {
            if nonblocking {
                return Some(if *written > 0 {
                    Ok(*written)
                } else {
                    Err(EAGAIN)
                });
            }
            end.add_waiter(process.pid);
            return None;
        }
        let target = remaining.min(free).min(CHUNK_SIZE);
        let copied = match buffers.with_gathered(process, *written, target, |chunk| {
            end.write(chunk).map_err(|_| ENOMEM)?;
            Ok(chunk.len())
        }) {
            Ok(copied) => copied,
            Err(_) if *written > 0 => return Some(Ok(*written)),
            Err(error) => return Some(Err(error)),
        };
        *written += copied;
        if copied < target {
            return Some(Ok(*written));
        }
    }
}
