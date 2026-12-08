// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Byte transfers between pipes and file descriptors.

use super::super::{
    Outcome,
    abi::{
        EAGAIN, EBADF, EFAULT, EFBIG, EINTR, EINVAL, ENOMEM, EPIPE, ESPIPE, Errno, SyscallResult,
    },
};
use super::{Pending, buffer::CHUNK_SIZE, completion, fd, filesystem_error, outcome};
use crate::{
    file::{
        FilePosition, O_APPEND, O_DSYNC, O_NONBLOCK, OpenFileDescription, Virtual,
        pipe::{PipeEnd, PipeRead},
    },
    process::{Process, signal::Info},
};
use alloc::{boxed::Box, rc::Rc};
use runtime::{Call, Handle};

const SPLICE_F_MOVE: u32 = 1;
const SPLICE_F_NONBLOCK: u32 = 2;
const SPLICE_F_MORE: u32 = 4;
const SPLICE_F_GIFT: u32 = 8;
const SPLICE_FLAGS: u32 = SPLICE_F_MOVE | SPLICE_F_NONBLOCK | SPLICE_F_MORE | SPLICE_F_GIFT;
const MAX_OFFSET: usize = i64::MAX as usize;

pub(in crate::syscall) struct Splice<'a> {
    source: Rc<OpenFileDescription<'a>>,
    destination: Rc<OpenFileDescription<'a>>,
    offset: Option<(usize, usize)>,
    length: usize,
    nonblocking: bool,
    duplicate: bool,
    transfer: Option<Transfer<'a>>,
}

enum Transfer<'a> {
    Read {
        request: fs::client::PendingRead,
        offset: usize,
        position: Option<FilePosition<'a>>,
    },
    Write {
        request: fs::client::PendingWrite<'a>,
        reserved: PipeRead,
        offset: usize,
        position: Option<FilePosition<'a>>,
    },
    Sync {
        request: fs::client::Pending<()>,
        count: usize,
    },
}

// REFERENCE: https://man7.org/linux/man-pages/man2/splice.2.html
pub(super) fn start<'a>(
    process: &Process<'a>,
    index: usize,
    number: usize,
    arguments: [usize; 6],
) -> Outcome<'a> {
    let duplicate = number == super::super::abi::TEE;
    let arguments = if duplicate {
        let [input, output, length, flags, ..] = arguments;
        if flags as u32 & !SPLICE_FLAGS != 0 {
            return Outcome::Complete(Err(EINVAL));
        }
        [input, 0, output, 0, length, flags]
    } else {
        arguments
    };
    if arguments[4] == 0 {
        return Outcome::Complete(Ok(0));
    }
    let mut splice = match build(process, arguments, duplicate) {
        Ok(splice) => splice,
        Err(error) => return Outcome::Complete(Err(error)),
    };
    if crate::process::signal::delivery::next(process, index).is_some() {
        return Outcome::Restart;
    }
    match splice.poll(process, index) {
        Some(result) => Outcome::Complete(result),
        None => outcome(Ok(Pending::Splice(Box::new(splice)))),
    }
}

fn build<'a>(
    process: &Process<'a>,
    arguments: [usize; 6],
    duplicate: bool,
) -> Result<Splice<'a>, Errno> {
    let [input, input_offset, output, output_offset, length, flags] = arguments;
    let flags = flags as u32;
    if flags & !SPLICE_FLAGS != 0 {
        return Err(EINVAL);
    }
    let description = |raw| {
        let entry = process.files.get(fd(raw)?).ok_or(EBADF)?;
        if entry.description.path_only() {
            return Err(EBADF);
        }
        Ok(Rc::clone(&entry.description))
    };
    let source = description(input)?;
    let destination = description(output)?;
    let source_pipe = pipe(&source);
    let destination_pipe = pipe(&destination);
    if source_pipe.is_some() && input_offset != 0
        || destination_pipe.is_some() && output_offset != 0
    {
        return Err(ESPIPE);
    }
    if source.flags() & 3 == 1 || destination.flags() & 3 == 0 {
        return Err(EBADF);
    }
    let address = match (source_pipe, destination_pipe) {
        (Some(input), Some(output)) if !input.same_pipe(output) => 0,
        _ if duplicate => return Err(EINVAL),
        (None, Some(_))
            if matches!(
                source.as_ref(),
                OpenFileDescription::Regular { .. }
                    | OpenFileDescription::Virtual {
                        kind: Virtual::Zero | Virtual::Full,
                        ..
                    }
            ) =>
        {
            input_offset
        }
        (Some(_), None) if writable(&destination) => output_offset,
        _ => return Err(EINVAL),
    };
    let offset = if address == 0 {
        None
    } else {
        let mut bytes = [0; 8];
        process
            .address_space
            .read(address, &mut bytes)
            .map_err(|_| EFAULT)?;
        let value = usize::try_from(i64::from_le_bytes(bytes)).map_err(|_| EINVAL)?;
        process
            .address_space
            .ensure_range(address, bytes.len(), true)
            .map_err(|_| EFAULT)?;
        Some((address, value))
    };
    Ok(Splice {
        source,
        destination,
        offset,
        length,
        nonblocking: flags & SPLICE_F_NONBLOCK != 0,
        duplicate,
        transfer: None,
    })
}

fn pipe<'a>(description: &'a OpenFileDescription<'_>) -> Option<&'a PipeEnd> {
    match description {
        OpenFileDescription::Pipe { end, .. } => Some(end),
        _ => None,
    }
}

fn writable(description: &OpenFileDescription<'_>) -> bool {
    description.flags() & O_APPEND == 0
        && matches!(
            description,
            OpenFileDescription::Regular { .. }
                | OpenFileDescription::Virtual {
                    kind: Virtual::Null | Virtual::Zero,
                    ..
                }
        )
}

impl<'a> Splice<'a> {
    pub fn call(&self) -> Option<&Handle<Call>> {
        match self.transfer.as_ref()? {
            Transfer::Read { request, .. } => request.call(),
            Transfer::Write { request, .. } => request.call(),
            Transfer::Sync { request, .. } => Some(request.call()),
        }
    }

    pub fn interrupt(&self) -> Option<(bool, SyscallResult)> {
        // A submitted write may have updated the file before its reply arrives.
        match self.transfer {
            Some(Transfer::Write { .. } | Transfer::Sync { .. }) => None,
            _ => Some((true, Err(EINTR))),
        }
    }

    pub fn poll(&mut self, process: &Process<'a>, index: usize) -> Option<SyscallResult> {
        let source = Rc::clone(&self.source);
        let destination = Rc::clone(&self.destination);
        if self.transfer.is_none() {
            let started = match (pipe(&source), pipe(&destination)) {
                (Some(input), Some(output)) => {
                    self.transfer_pipes(process, index, &source, input, &destination, output)
                }
                (None, Some(output)) => self.start_read(process, index, &source, output),
                (Some(input), None) => self.start_write(process, &source, input, &destination),
                (None, None) => unreachable!(),
            };
            match started {
                Ok(Some(count)) => return Some(Ok(count)),
                Err(error) => return Some(Err(error)),
                Ok(None) => {}
            }
        }
        self.poll_transfer(process, index)
    }

    fn transfer_pipes(
        &self,
        process: &Process<'_>,
        index: usize,
        source: &OpenFileDescription<'_>,
        input: &PipeEnd,
        destination: &OpenFileDescription<'_>,
        output: &PipeEnd,
    ) -> Result<Option<usize>, Errno> {
        let nonblocking =
            self.nonblocking || (source.flags() | destination.flags()) & O_NONBLOCK != 0;
        let Some(available) = pipe_input(process, input, nonblocking)? else {
            return Ok(None);
        };
        let Some(free) = pipe_output(process, index, output, nonblocking)? else {
            return Ok(None);
        };
        let count = self.length.min(free).min(available);
        input
            .slices(|head, tail| {
                let first = head.len().min(count);
                output.write_slices(&head[..first], &tail[..count - first])
            })
            .map_err(|_| ENOMEM)?;
        if !self.duplicate {
            input.consume(count);
        }
        Ok(Some(count))
    }

    fn start_read(
        &mut self,
        process: &Process<'_>,
        index: usize,
        source: &Rc<OpenFileDescription<'a>>,
        output: &PipeEnd,
    ) -> Result<Option<usize>, Errno> {
        let nonblocking = self.nonblocking || self.destination.flags() & O_NONBLOCK != 0;
        let Some(free) = pipe_output(process, index, output, nonblocking)? else {
            return Ok(None);
        };
        if matches!(source.as_ref(), OpenFileDescription::Virtual { .. }) {
            let offset = self.offset.map_or(0, |(_, value)| value);
            if self.length > MAX_OFFSET - offset {
                return Err(EINVAL);
            }
            let count = self.length.min(free).min(CHUNK_SIZE);
            output.write_zeroes(count).map_err(|_| ENOMEM)?;
            return Ok(Some(count));
        }
        let Some((offset, position)) = self.position(source)? else {
            return Ok(None);
        };
        let OpenFileDescription::Regular { file, .. } = source.as_ref() else {
            unreachable!()
        };
        let request = file
            .start_read_at(offset, self.length.min(free).min(CHUNK_SIZE))
            .map_err(filesystem_error)?;
        self.transfer = Some(Transfer::Read {
            request,
            offset,
            position,
        });
        Ok(None)
    }

    fn start_write(
        &mut self,
        process: &Process<'_>,
        source: &OpenFileDescription<'_>,
        input: &PipeEnd,
        destination: &Rc<OpenFileDescription<'a>>,
    ) -> Result<Option<usize>, Errno> {
        if !writable(destination) {
            return Err(EINVAL);
        }
        let nonblocking = self.nonblocking || source.flags() & O_NONBLOCK != 0;
        let count = match destination.as_ref() {
            OpenFileDescription::Regular { file, .. } => {
                let Some((offset, position)) = self.position(destination)? else {
                    return Ok(None);
                };
                let limit = process.limits.file_size().unwrap_or(MAX_OFFSET);
                let remaining = limit.min(MAX_OFFSET).saturating_sub(offset);
                if remaining == 0 {
                    return Err(EFBIG);
                }
                let Some(available) = pipe_input(process, input, nonblocking)? else {
                    return Ok(None);
                };
                if available == 0 {
                    return Ok(Some(0));
                }
                let reserved = input.reserve_read(self.length.min(remaining).min(CHUNK_SIZE));
                let bytes = reserved.copy().map_err(|_| ENOMEM)?;
                let request = file
                    .start_write_at(offset, &bytes)
                    .map_err(filesystem_error)?;
                self.transfer = Some(Transfer::Write {
                    request,
                    reserved,
                    offset,
                    position,
                });
                return Ok(None);
            }
            OpenFileDescription::Virtual { .. } => {
                if self.offset.is_some() {
                    return Err(EINVAL);
                }
                let Some(available) = pipe_input(process, input, nonblocking)? else {
                    return Ok(None);
                };
                self.length.min(available)
            }
            _ => unreachable!(),
        };
        input.consume(count);
        Ok(Some(count))
    }

    fn position(
        &self,
        file: &Rc<OpenFileDescription<'a>>,
    ) -> Result<Option<(usize, Option<FilePosition<'a>>)>, Errno> {
        let (offset, position) = if let Some((_, offset)) = self.offset {
            (offset, None)
        } else {
            let Some(position) = file.position() else {
                return Ok(None);
            };
            (position.get(), Some(position))
        };
        if self.length > MAX_OFFSET.saturating_sub(offset) {
            return Err(EINVAL);
        }
        Ok(Some((offset, position)))
    }

    fn advance_offset(
        &self,
        process: &Process<'_>,
        position: Option<&FilePosition<'a>>,
        offset: usize,
        count: usize,
    ) -> Result<usize, Errno> {
        if let Some((address, _)) = self.offset {
            process
                .address_space
                .write(address, &((offset + count) as i64).to_le_bytes())
                .map_err(|_| EFAULT)?;
        } else if let Some(position) = position {
            position.set(offset + count);
        }
        Ok(count)
    }

    fn poll_transfer(&mut self, process: &Process<'_>, index: usize) -> Option<SyscallResult> {
        match self.transfer.take()? {
            Transfer::Read {
                mut request,
                offset,
                position,
            } => match completion(request.try_complete()) {
                Some(Ok(bytes)) => {
                    self.finish_read(process, index, offset, position.as_ref(), &bytes)
                }
                Some(Err(error)) => Some(Err(filesystem_error(error))),
                None => {
                    self.transfer = Some(Transfer::Read {
                        request,
                        offset,
                        position,
                    });
                    None
                }
            },
            Transfer::Write {
                mut request,
                reserved,
                offset,
                position,
            } => match completion(request.try_complete()) {
                Some(Ok(count)) => {
                    reserved.consume(count);
                    self.finish_write(process, position.as_ref(), offset, count)
                }
                Some(Err(error)) => Some(Err(filesystem_error(error))),
                None => {
                    self.transfer = Some(Transfer::Write {
                        request,
                        reserved,
                        offset,
                        position,
                    });
                    None
                }
            },
            Transfer::Sync { mut request, count } => match completion(request.try_complete()) {
                Some(result) => Some(result.map(|()| count).map_err(filesystem_error)),
                None => {
                    self.transfer = Some(Transfer::Sync { request, count });
                    None
                }
            },
        }
    }

    fn finish_write(
        &mut self,
        process: &Process<'_>,
        position: Option<&FilePosition<'a>>,
        offset: usize,
        count: usize,
    ) -> Option<SyscallResult> {
        let result = self.advance_offset(process, position, offset, count);
        if result.is_ok()
            && count != 0
            && self.destination.flags() & O_DSYNC != 0
            && let OpenFileDescription::Regular { file, .. } = self.destination.as_ref()
        {
            return match file.start_fsync() {
                Ok(request) => {
                    self.transfer = Some(Transfer::Sync { request, count });
                    None
                }
                Err(error) => Some(Err(filesystem_error(error))),
            };
        }
        Some(result)
    }

    fn finish_read(
        &self,
        process: &Process<'_>,
        index: usize,
        offset: usize,
        position: Option<&FilePosition<'a>>,
        bytes: &[u8],
    ) -> Option<SyscallResult> {
        if bytes.is_empty() {
            return Some(Ok(0));
        }
        let output = pipe(&self.destination).unwrap();
        let nonblocking = self.nonblocking || self.destination.flags() & O_NONBLOCK != 0;
        let free = match pipe_output(process, index, output, nonblocking) {
            Ok(Some(free)) => free,
            Ok(None) => return None,
            Err(error) => return Some(Err(error)),
        };
        let count = free.min(bytes.len());
        Some((|| {
            // Reserve before advancing the source offset so allocation failure leaves it intact.
            output.reserve_write(count).map_err(|_| ENOMEM)?;
            let progress = self.advance_offset(process, position, offset, count)?;
            output.write(&bytes[..count]).map_err(|_| ENOMEM)?;
            Ok(progress)
        })())
    }
}

fn pipe_input(
    process: &Process<'_>,
    end: &PipeEnd,
    nonblocking: bool,
) -> Result<Option<usize>, Errno> {
    let count = end.readable();
    if count != 0 || end.available() == 0 && end.peer_closed() {
        return Ok(Some(count));
    }
    wait_for_pipe(process, end, nonblocking)
}

fn pipe_output(
    process: &Process<'_>,
    index: usize,
    end: &PipeEnd,
    nonblocking: bool,
) -> Result<Option<usize>, Errno> {
    if end.peer_closed() {
        let _ = process.threads[index]
            .signals
            .borrow_mut()
            .pending
            .push(Info {
                number: 13,
                code: 0,
                sender: process.pid,
                uid: process.credentials.uid,
                address: 0,
                value: 0,
            });
        return Err(EPIPE);
    }
    let count = end.free();
    if count != 0 {
        return Ok(Some(count));
    }
    wait_for_pipe(process, end, nonblocking)
}

fn wait_for_pipe(
    process: &Process<'_>,
    end: &PipeEnd,
    nonblocking: bool,
) -> Result<Option<usize>, Errno> {
    if nonblocking {
        return Err(EAGAIN);
    }
    end.add_waiter(process.pid);
    Ok(None)
}
