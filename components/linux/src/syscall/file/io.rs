// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! File content access, positioning, truncation, and synchronization.

use super::super::{
    Outcome,
    abi::{
        EBADF, EFBIG, EINVAL, EIO, EISDIR, ENOSPC, ENXIO, EOPNOTSUPP, EOVERFLOW, EROFS, ESPIPE,
        SyscallResult,
    },
};
use super::{
    Buffer, Pending,
    buffer::{CHUNK_SIZE, IoVectors, with_buffer},
    completion, fd, filesystem_error, outcome,
};
use crate::{
    file::{FilePosition, O_APPEND, O_DSYNC, OpenFileDescription},
    process::Process,
};
use alloc::{rc::Rc, vec::Vec};
use runtime::{Call, Handle};

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/linux/fs.h?h=v6.12
const RWF_HIPRI: u32 = 1;
const RWF_DSYNC: u32 = 2;
const RWF_SYNC: u32 = 4;
const RWF_APPEND: u32 = 16;
const RWF_NOAPPEND: u32 = 32;

pub(in crate::syscall) struct Read<'a> {
    pub(in crate::syscall) fd: usize,
    description: Rc<OpenFileDescription<'a>>,
    buffers: IoVectors,
    transferred: usize,
    requested: usize,
    offset: Option<usize>,
    position: Option<FilePosition<'a>>,
    request: Option<fs::client::PendingRead>,
}

pub(in crate::syscall) struct Seek<'a> {
    description: Rc<OpenFileDescription<'a>>,
    displacement: i64,
    whence: u32,
    position: Option<FilePosition<'a>>,
    request: Option<SeekRequest>,
}

enum SeekRequest {
    Size(fs::client::PendingSize),
    DataOrHole(fs::client::Pending<Option<usize>>),
}

pub(in crate::syscall) struct Write<'a> {
    pub(in crate::syscall) fd: usize,
    description: Rc<OpenFileDescription<'a>>,
    append: bool,
    sync: bool,
    buffers: IoVectors,
    chunk: Vec<u8>,
    transferred: usize,
    requested: usize,
    capped: bool,
    offset: Option<usize>,
    limit: Option<usize>,
    position: Option<FilePosition<'a>>,
    request: Option<WriteRequest<'a>>,
}

enum WriteRequest<'a> {
    At(fs::client::PendingWrite<'a>),
    Append(fs::client::PendingAppend),
    Flush(fs::client::Pending<()>),
}

pub(super) fn vectored<'a>(
    process: &Process<'a>,
    index: usize,
    services: &crate::Services<'_>,
    number: usize,
    arguments: [usize; 6],
) -> Outcome<'a> {
    let [raw, address, count, offset, _, flags] = arguments;
    let offset = (offset != usize::MAX).then_some(offset);
    if offset.is_some_and(|value| value > i64::MAX as usize) {
        return Outcome::Complete(Err(EINVAL));
    }
    if process.files.get(raw as i32 as usize).is_none() {
        return Outcome::Complete(Err(EBADF));
    }
    let flags = flags as u32;
    if flags & !(RWF_HIPRI | RWF_DSYNC | RWF_SYNC | RWF_APPEND | RWF_NOAPPEND) != 0 {
        return Outcome::Complete(Err(EOPNOTSUPP));
    }
    if flags & RWF_APPEND != 0 && flags & RWF_NOAPPEND != 0 {
        return Outcome::Complete(Err(EINVAL));
    }
    let buffer = Buffer::Vector { address, count };
    if number == super::abi::PREADV2 {
        read(process, index, raw, buffer, offset, services)
    } else {
        write(process, index, raw, buffer, offset, flags)
    }
}

pub(in crate::syscall) fn read<'a>(
    process: &Process<'a>,
    index: usize,
    fd_raw: usize,
    buffer: Buffer,
    offset: Option<usize>,
    services: &crate::Services<'_>,
) -> Outcome<'a> {
    if super::virtual_file::is_virtual(process, fd_raw) {
        return Outcome::Complete(super::virtual_file::read(process, fd_raw, buffer, offset));
    }
    let Some(descriptor) = process.files.get(fd_raw as i32 as usize) else {
        return Outcome::Complete(Err(EBADF));
    };
    match descriptor.description.as_ref() {
        OpenFileDescription::BpfMap { flags, .. } => {
            return Outcome::Complete(Err(if flags.get() & 3 == 1 {
                EBADF
            } else if offset.is_some() {
                ESPIPE
            } else {
                EINVAL
            }));
        }
        OpenFileDescription::Socket { .. } | OpenFileDescription::SocketPair { .. } => {
            return super::super::socket::io(process, fd_raw, buffer, offset, false);
        }
        OpenFileDescription::Pipe { .. } => {
            return super::pipe::start(process, index, fd_raw, buffer, offset, false);
        }
        OpenFileDescription::Virtual { .. } => {
            return virtual_read(process, fd_raw, buffer, offset, services);
        }
        OpenFileDescription::Rtc { .. } => {
            return super::rtc::read(process, fd_raw, buffer, offset, services);
        }
        OpenFileDescription::Directory { .. } | OpenFileDescription::VirtualDirectory { .. } => {
            return Outcome::Complete(Err(EISDIR));
        }
        OpenFileDescription::MountObject(_) => {
            return Outcome::Complete(Err(if descriptor.description.path_only() {
                EBADF
            } else {
                super::abi::ENODATA
            }));
        }
        OpenFileDescription::MessageQueue { .. } => return Outcome::Complete(Err(EBADF)),
        OpenFileDescription::MqueueFile {
            queue,
            offset: position,
            ..
        } => {
            if descriptor.description.flags() & 3 == 1 {
                return Outcome::Complete(Err(EBADF));
            }
            let result = match offset {
                Some(offset) if offset > i64::MAX as usize => Err(EINVAL),
                Some(offset) => {
                    super::super::mqueue::read_attribute(process, queue, offset, buffer)
                }
                None => super::super::mqueue::read_attribute_file(process, queue, position, buffer),
            };
            return Outcome::Complete(result);
        }
        OpenFileDescription::Block { .. } => {
            return block_read(process, fd_raw, buffer, offset);
        }
        OpenFileDescription::Regular { .. } => {}
        OpenFileDescription::Pidfd { .. } => return Outcome::Complete(Err(EINVAL)),
        _ if offset.is_some() => return Outcome::Complete(Err(ESPIPE)),
        OpenFileDescription::Terminal { .. } => {
            return super::terminal::read(process, index, fd_raw, buffer);
        }
        OpenFileDescription::Eventfd { .. } => {
            return super::eventfd::read(process, fd_raw, buffer);
        }
        OpenFileDescription::PerfClock { event, .. } => {
            return Outcome::Complete(super::perf_clock::read(process, event, buffer, offset));
        }
        OpenFileDescription::Inotify { .. } => {
            return super::inotify::read(process, &descriptor.description, buffer);
        }
        OpenFileDescription::Timerfd { .. } => {
            return super::timerfd::read(process, fd_raw, buffer);
        }
        OpenFileDescription::Signalfd { .. } => {
            return super::signalfd::read(process, fd_raw, buffer);
        }
        OpenFileDescription::Epoll { .. } => return Outcome::Complete(Err(EINVAL)),
        OpenFileDescription::VirtualFile { .. } => unreachable!(),
    }
    regular_read(
        process,
        fd_raw as i32 as usize,
        &descriptor.description,
        buffer,
        offset,
    )
}

fn regular_read<'a>(
    process: &Process<'a>,
    fd: usize,
    description: &Rc<OpenFileDescription<'a>>,
    buffer: Buffer,
    offset: Option<usize>,
) -> Outcome<'a> {
    let operation = (|| {
        let flags = description.flags();
        if flags & 3 == 1 || description.path_only() {
            return Err(EBADF);
        }
        if offset.is_some_and(|offset| offset > i64::MAX as usize) {
            return Err(EINVAL);
        }
        let buffers = buffer.import(process)?;
        if buffers.total_length() == 0 {
            return Ok(None);
        }
        Ok(Some(Read {
            fd,
            description: Rc::clone(description),
            buffers,
            transferred: 0,
            requested: 0,
            offset,
            position: None,
            request: None,
        }))
    })();
    match operation {
        Ok(Some(mut operation)) => match operation.poll(process) {
            Some(result) => {
                if let Ok(count) = result
                    && count > 0
                {
                    let io_offset = operation.io_offset_for_record();
                    drop(operation);
                    process
                        .fast_filter
                        .record_regular_io(process, fd, io_offset, false, 0);
                }
                Outcome::Complete(result)
            }
            None => Outcome::Pending(super::super::Operation::File(Pending::Read(operation))),
        },
        Ok(None) => Outcome::Complete(Ok(0)),
        Err(error) => Outcome::Complete(Err(error)),
    }
}

fn block_read<'a>(
    process: &Process<'a>,
    raw: usize,
    buffer: Buffer,
    offset: Option<usize>,
) -> Outcome<'a> {
    let operation = (|| {
        let descriptor = process.files.get(fd(raw)?).ok_or(EBADF)?;
        if descriptor.description.flags() & 3 == 1 {
            return Err(EBADF);
        }
        let OpenFileDescription::Block {
            device,
            offset: position,
            ..
        } = descriptor.description.as_ref()
        else {
            unreachable!()
        };
        let buffers = buffer.import(process)?;
        let start = match offset {
            Some(offset) => u64::try_from(offset).map_err(|_| EINVAL)?,
            None => position.get() as u64,
        };
        let total = buffers.total_length();
        let done = with_buffer(total.min(CHUNK_SIZE), |data| {
            let mut done = 0usize;
            while done < total {
                let step = (total - done).min(CHUNK_SIZE);
                let count = match device.read(start + done as u64, &mut data[..step]) {
                    Ok(count) => count,
                    Err(_) if done > 0 => break,
                    Err(error) => return Err(error),
                };
                if count == 0 {
                    break;
                }
                let copied = match buffers.scatter_at(process, done, &data[..count]) {
                    Ok(copied) => copied,
                    Err(_) if done > 0 => break,
                    Err(error) => return Err(error),
                };
                done += copied;
                if copied < count || count < step {
                    break;
                }
            }
            Ok(done)
        })?;
        if offset.is_none() {
            position.set(
                usize::try_from(start)
                    .map_err(|_| EOVERFLOW)?
                    .checked_add(done)
                    .ok_or(EOVERFLOW)?,
            );
        }
        Ok(done)
    })();
    Outcome::Complete(operation)
}

fn block_write<'a>(
    process: &Process<'a>,
    raw: usize,
    buffer: Buffer,
    offset: Option<usize>,
) -> Outcome<'a> {
    let operation = (|| {
        let descriptor = process.files.get(fd(raw)?).ok_or(EBADF)?;
        if descriptor.description.flags() & 3 == 0 {
            return Err(EBADF);
        }
        let OpenFileDescription::Block {
            device,
            offset: position,
            ..
        } = descriptor.description.as_ref()
        else {
            unreachable!()
        };
        let buffers = buffer.import(process)?;
        let total = buffers.total_length();
        let start = match offset {
            Some(offset) => u64::try_from(offset).map_err(|_| EINVAL)?,
            None => position.get() as u64,
        };
        let total = device.write_length(start, total)?;
        let mut done = 0usize;
        while done < total {
            let step = (total - done).min(CHUNK_SIZE);
            let (count, length) = match buffers.with_gathered(process, done, step, |input| {
                device
                    .write(start + done as u64, input)
                    .map(|count| (count, input.len()))
            }) {
                Ok(result) => result,
                Err(_) if done > 0 => break,
                Err(error) => return Err(error),
            };
            done += count;
            if length < step || count < length {
                break;
            }
        }
        if offset.is_none() {
            position.set(
                usize::try_from(start)
                    .map_err(|_| EOVERFLOW)?
                    .checked_add(done)
                    .ok_or(EOVERFLOW)?,
            );
        }
        Ok(done)
    })();
    Outcome::Complete(operation)
}

fn virtual_read<'a>(
    process: &Process<'a>,
    raw: usize,
    buffer: Buffer,
    _offset: Option<usize>,
    services: &crate::Services<'_>,
) -> Outcome<'a> {
    let result = (|| {
        let descriptor = process.files.get(fd(raw)?).ok_or(EBADF)?;
        let flags = descriptor.description.flags();
        if flags & 3 == 1 || descriptor.description.path_only() {
            return Err(EBADF);
        }
        let buffers = buffer.import(process)?;
        let OpenFileDescription::Virtual { kind, .. } = descriptor.description.as_ref() else {
            unreachable!()
        };
        let total = buffers.total_length();
        Ok(match kind {
            crate::file::Virtual::LoopControl => return Err(EINVAL),
            crate::file::Virtual::Null => 0,
            crate::file::Virtual::Zero | crate::file::Virtual::Full => {
                stream_virtual(process, &buffers, total, |_| Ok(()))?
            }
            crate::file::Virtual::Random => stream_virtual(process, &buffers, total, |bytes| {
                fill_random(services, bytes)
            })?,
        })
    })();
    Outcome::Complete(result)
}

fn stream_virtual(
    process: &Process<'_>,
    buffers: &IoVectors,
    total: usize,
    mut fill: impl FnMut(&mut [u8]) -> Result<(), super::super::abi::Errno>,
) -> SyscallResult {
    with_buffer(total.min(CHUNK_SIZE), |chunk| {
        let mut done = 0;
        while done < total {
            let step = (total - done).min(CHUNK_SIZE);
            if let Err(error) = fill(&mut chunk[..step]) {
                return if done > 0 { Ok(done) } else { Err(error) };
            }
            match buffers.scatter_at(process, done, &chunk[..step]) {
                Ok(copied) => {
                    done += copied;
                    if copied < step {
                        break;
                    }
                }
                Err(_) if done > 0 => break,
                Err(error) => return Err(error),
            }
        }
        Ok(done)
    })
}

fn fill_random(
    services: &crate::Services<'_>,
    bytes: &mut [u8],
) -> Result<(), super::super::abi::Errno> {
    if let Some(entropy) = &services.entropy {
        let deadline = runtime::thread::now_ns()
            .map_err(|_| EIO)?
            .saturating_add(1_000_000_000);
        entropy.fill(bytes, deadline).map_err(|_| EIO)
    } else {
        services
            .generator
            .as_ref()
            .ok_or(EOPNOTSUPP)?
            .random(bytes)
            .map_err(|error| match error {
                runtime::Error::Kernel(runtime::KernelError::InvalidState) => EOPNOTSUPP,
                _ => EIO,
            })
    }
}

fn virtual_write<'a>(process: &Process<'a>, raw: usize, buffer: Buffer) -> Outcome<'a> {
    let result = (|| {
        let descriptor = process.files.get(fd(raw)?).ok_or(EBADF)?;
        let OpenFileDescription::Virtual { kind, .. } = descriptor.description.as_ref() else {
            unreachable!();
        };
        if descriptor.description.flags() & 3 == 0 || descriptor.description.path_only() {
            return Err(EBADF);
        }
        let vectored = matches!(buffer, Buffer::Vector { .. });
        let length = buffer.import(process)?.total_length();
        match kind {
            crate::file::Virtual::LoopControl => Err(EINVAL),
            crate::file::Virtual::Full if length != 0 || !vectored => Err(ENOSPC),
            _ => Ok(length),
        }
    })();
    Outcome::Complete(result)
}

pub(in crate::syscall) fn write<'a>(
    process: &Process<'a>,
    index: usize,
    fd_raw: usize,
    buffer: Buffer,
    offset: Option<usize>,
    flags: u32,
) -> Outcome<'a> {
    if super::virtual_file::is_virtual(process, fd_raw) {
        return Outcome::Complete(super::virtual_file::write(process, fd_raw));
    }
    let Some(descriptor) = process.files.get(fd_raw as i32 as usize) else {
        return Outcome::Complete(Err(EBADF));
    };
    match descriptor.description.as_ref() {
        OpenFileDescription::BpfMap { flags, .. } => {
            return Outcome::Complete(Err(if flags.get() & 3 == 0 {
                EBADF
            } else if offset.is_some() {
                ESPIPE
            } else {
                EINVAL
            }));
        }
        OpenFileDescription::Socket { .. } | OpenFileDescription::SocketPair { .. } => {
            return super::super::socket::io(process, fd_raw, buffer, offset, true);
        }
        OpenFileDescription::Terminal { .. } => {
            return super::terminal::write_output(process, index, fd_raw, buffer, offset);
        }
        OpenFileDescription::Pipe { .. } => {
            return super::pipe::start(process, index, fd_raw, buffer, offset, true);
        }
        OpenFileDescription::Virtual { .. } => return virtual_write(process, fd_raw, buffer),
        OpenFileDescription::Rtc { .. } => {
            return Outcome::Complete(super::rtc::write(process, fd_raw));
        }
        OpenFileDescription::Block { .. } => return block_write(process, fd_raw, buffer, offset),
        OpenFileDescription::Eventfd { .. } => {
            return if offset.is_some() {
                Outcome::Complete(Err(ESPIPE))
            } else {
                super::eventfd::write(process, fd_raw, buffer)
            };
        }
        OpenFileDescription::Pidfd { .. } => return Outcome::Complete(Err(EINVAL)),
        OpenFileDescription::Inotify { .. }
        | OpenFileDescription::PerfClock { .. }
        | OpenFileDescription::MountObject(_) => {
            return Outcome::Complete(Err(EBADF));
        }
        OpenFileDescription::Timerfd { .. }
        | OpenFileDescription::Signalfd { .. }
        | OpenFileDescription::Epoll { .. } => {
            return Outcome::Complete(Err(if offset.is_some() { ESPIPE } else { EINVAL }));
        }
        OpenFileDescription::Directory { .. } | OpenFileDescription::VirtualDirectory { .. } => {
            return Outcome::Complete(Err(EBADF));
        }
        OpenFileDescription::MessageQueue { .. } => {
            return Outcome::Complete(Err(if offset.is_some() { ESPIPE } else { EINVAL }));
        }
        OpenFileDescription::MqueueFile { .. } => return Outcome::Complete(Err(EROFS)),
        OpenFileDescription::Regular { .. } => {}
        OpenFileDescription::VirtualFile { .. } => unreachable!(),
    }
    regular_write(
        process,
        fd_raw as i32 as usize,
        &descriptor.description,
        buffer,
        offset,
        flags,
    )
}

fn regular_write<'a>(
    process: &Process<'a>,
    fd: usize,
    description: &Rc<OpenFileDescription<'a>>,
    buffer: Buffer,
    offset: Option<usize>,
    flags: u32,
) -> Outcome<'a> {
    let operation = (|| {
        if description.flags() & 3 == 0 {
            return Err(EBADF);
        }
        if offset.is_some_and(|offset| offset > i64::MAX as usize) {
            return Err(EINVAL);
        }
        let buffers = buffer.import(process)?;
        if buffers.total_length() == 0 {
            return Ok(None);
        }
        Ok(Some(Write {
            fd,
            description: Rc::clone(description),
            append: flags & RWF_APPEND != 0
                || (flags & RWF_NOAPPEND == 0 && description.flags() & O_APPEND != 0),
            sync: flags & (RWF_DSYNC | RWF_SYNC) != 0 || description.flags() & O_DSYNC != 0,
            buffers,
            chunk: Vec::new(),
            transferred: 0,
            requested: 0,
            capped: false,
            offset,
            limit: process.limits.file_size(),
            position: None,
            request: None,
        }))
    })();
    match operation {
        Ok(Some(mut operation)) => match operation.poll(process) {
            Some(result) => {
                if let Ok(count) = result
                    && count > 0
                {
                    let io_offset = operation.io_offset_for_record();
                    drop(operation);
                    process
                        .fast_filter
                        .record_regular_io(process, fd, io_offset, true, 0);
                }
                Outcome::Complete(result)
            }
            None => Outcome::Pending(super::super::Operation::File(Pending::Write(operation))),
        },
        Ok(None) => Outcome::Complete(Ok(0)),
        Err(error) => Outcome::Complete(Err(error)),
    }
}

pub(in crate::syscall) fn truncate<'a>(
    process: &Process<'a>,
    raw: usize,
    length: usize,
) -> Outcome<'a> {
    let operation = (|| {
        let descriptor = process.files.get(fd(raw)?).ok_or(EBADF)?;
        let flags = descriptor.description.flags();
        if descriptor.description.path_only() {
            return Err(EBADF);
        }
        if length > i64::MAX as usize || flags & 3 == 0 {
            return Err(EINVAL);
        }
        let OpenFileDescription::Regular { file, .. } = descriptor.description.as_ref() else {
            return Err(EINVAL);
        };
        if process
            .limits
            .file_size()
            .is_some_and(|limit| length > limit)
        {
            return Err(EFBIG);
        }
        process.fast_filter.invalidate();
        Ok(Pending::Truncate {
            request: file.start_truncate(length).map_err(filesystem_error)?,
            _description: Rc::clone(&descriptor.description),
        })
    })();
    outcome(operation)
}

// REFERENCE: https://man7.org/linux/man-pages/man2/fallocate.2.html
pub(super) fn allocate<'a>(process: &Process<'a>, arguments: [usize; 6]) -> Outcome<'a> {
    outcome((|| {
        let [raw, mode, offset, length, ..] = arguments;
        let descriptor = process.files.get(fd(raw)?).ok_or(EBADF)?;
        if descriptor.description.path_only() {
            return Err(EBADF);
        }
        if offset > i64::MAX as usize || length == 0 || length > i64::MAX as usize {
            return Err(EINVAL);
        }
        let mode = mode as u32;
        if !matches!(mode, 0 | 1 | 3) {
            return Err(EOPNOTSUPP);
        }
        if descriptor.description.flags() & 3 == 0 {
            return Err(EBADF);
        }
        let file = match descriptor.description.as_ref() {
            OpenFileDescription::Regular { file, .. } => file,
            OpenFileDescription::Pipe { .. } => return Err(ESPIPE),
            OpenFileDescription::Directory { .. }
            | OpenFileDescription::VirtualDirectory { .. } => {
                return Err(EISDIR);
            }
            OpenFileDescription::Block { .. } => return Err(EOPNOTSUPP),
            _ => return Err(super::super::abi::ENODEV),
        };
        let end = offset
            .checked_add(length)
            .filter(|end| *end <= i64::MAX as usize)
            .ok_or(EFBIG)?;
        if mode != 3 && process.limits.file_size().is_some_and(|limit| end > limit) {
            return Err(EFBIG);
        }
        Ok(Pending::Sync {
            request: file
                .start_allocate_range(offset, end, mode)
                .map_err(filesystem_error)?,
            _description: Rc::clone(&descriptor.description),
        })
    })())
}

pub(in crate::syscall) fn sync<'a>(process: &Process<'a>, raw: usize) -> Outcome<'a> {
    if let Some(descriptor) = process.files.get(raw as i32 as usize)
        && let OpenFileDescription::Block { device, .. } = descriptor.description.as_ref()
    {
        return Outcome::Complete(device.flush().map(|()| 0));
    }
    let operation = (|| {
        let descriptor = process.files.get(fd(raw)?).ok_or(EBADF)?;
        if descriptor.description.path_only() {
            return Err(EBADF);
        }
        let request = match descriptor.description.as_ref() {
            OpenFileDescription::Regular { file, .. } => file.start_fsync(),
            OpenFileDescription::Directory { session, .. } => session.start_fsync(),
            OpenFileDescription::Terminal { .. }
            | OpenFileDescription::Socket { .. }
            | OpenFileDescription::SocketPair { .. }
            | OpenFileDescription::Pipe { .. }
            | OpenFileDescription::Eventfd { .. }
            | OpenFileDescription::Inotify { .. }
            | OpenFileDescription::BpfMap { .. }
            | OpenFileDescription::PerfClock { .. }
            | OpenFileDescription::MountObject(_)
            | OpenFileDescription::Epoll { .. }
            | OpenFileDescription::Timerfd { .. }
            | OpenFileDescription::Pidfd { .. }
            | OpenFileDescription::Signalfd { .. }
            | OpenFileDescription::Virtual { .. }
            | OpenFileDescription::VirtualFile { .. }
            | OpenFileDescription::Block { .. }
            | OpenFileDescription::Rtc { .. }
            | OpenFileDescription::VirtualDirectory { .. }
            | OpenFileDescription::MessageQueue { .. }
            | OpenFileDescription::MqueueFile { .. } => {
                return Err(EINVAL);
            }
        }
        .map_err(filesystem_error)?;
        Ok(Pending::Sync {
            request,
            _description: Rc::clone(&descriptor.description),
        })
    })();
    outcome(operation)
}

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/fs/sync.c?h=v6.12
pub(super) fn syncfs<'a>(process: &Process<'a>, raw: usize) -> Outcome<'a> {
    let operation = (|| {
        let descriptor = process.files.get(fd(raw)?).ok_or(EBADF)?;
        if descriptor.description.path_only() {
            return Err(EBADF);
        }
        let request = match descriptor.description.as_ref() {
            OpenFileDescription::Regular { file, .. }
            | OpenFileDescription::Pipe {
                node: Some(crate::file::pipe::NamedNode { file, .. }),
                ..
            } => file.start_syncfs(),
            OpenFileDescription::Directory { session, .. } => session.start_syncfs(),
            _ => return Ok(Pending::Completed(Ok(0))),
        }
        .map_err(filesystem_error)?;
        Ok(Pending::Sync {
            request,
            _description: Rc::clone(&descriptor.description),
        })
    })();
    outcome(operation)
}

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/fs/sync.c?h=v6.12
pub(super) fn sync_file_range<'a>(process: &Process<'a>, args: [usize; 6]) -> Outcome<'a> {
    const WAIT_BEFORE: u32 = 1;
    const WRITE: u32 = 2;
    const WAIT_AFTER: u32 = 4;

    outcome((|| {
        let descriptor = process.files.get(fd(args[0])?).ok_or(EBADF)?;
        if descriptor.description.path_only() {
            return Err(EBADF);
        }
        let offset = args[1] as i64;
        let length = args[2] as i64;
        let flags = args[3] as u32;
        if offset < 0 || length < 0 || flags & !(WAIT_BEFORE | WRITE | WAIT_AFTER) != 0 {
            return Err(EINVAL);
        }
        let end = if length == 0 {
            i64::MAX as usize + 1
        } else {
            offset.checked_add(length).ok_or(EINVAL)? as usize
        };
        let offset = offset as usize;
        // Filesystem writeback is serialized through completion. Wait-only requests
        // have no outstanding pages to wait for, and writes report their errors inline.
        let request = match descriptor.description.as_ref() {
            OpenFileDescription::Regular { file, .. } if flags & WRITE != 0 => Some(
                file.start_writeback_range(offset, end)
                    .map_err(filesystem_error)?,
            ),
            OpenFileDescription::Block { device, .. } if flags & WRITE != 0 => {
                device.start_writeback_range(offset as u64, end as u64)?
            }
            OpenFileDescription::Regular { .. }
            | OpenFileDescription::Block { .. }
            | OpenFileDescription::Directory { .. }
            | OpenFileDescription::VirtualDirectory { .. }
            | OpenFileDescription::VirtualFile { .. }
            | OpenFileDescription::MessageQueue { .. }
            | OpenFileDescription::MqueueFile { .. } => None,
            _ => return Err(ESPIPE),
        };
        Ok(match request {
            Some(request) => Pending::Sync {
                request,
                _description: Rc::clone(&descriptor.description),
            },
            None => Pending::Completed(Ok(0)),
        })
    })())
}

pub(in crate::syscall) fn seek<'a>(
    process: &Process<'a>,
    fd_raw: usize,
    offset: usize,
    whence: usize,
) -> Outcome<'a> {
    let Some(descriptor) = process.files.get(fd_raw as i32 as usize) else {
        return Outcome::Complete(Err(EBADF));
    };
    let description = &descriptor.description;
    if description.path_only() {
        return Outcome::Complete(Err(EBADF));
    }
    let whence = whence as u32;
    if whence > 4 {
        return Outcome::Complete(Err(EINVAL));
    }
    if super::virtual_file::is_virtual(process, fd_raw) {
        return Outcome::Complete(super::virtual_file::seek(process, fd_raw, offset, whence));
    }
    match description.as_ref() {
        OpenFileDescription::Eventfd { .. }
        | OpenFileDescription::Epoll { .. }
        | OpenFileDescription::Signalfd { .. }
        | OpenFileDescription::Timerfd { .. } => Outcome::Complete(Ok(0)),
        OpenFileDescription::Virtual { .. } => {
            Outcome::Complete(if whence <= 2 { Ok(0) } else { Err(EINVAL) })
        }
        OpenFileDescription::Socket { .. }
        | OpenFileDescription::SocketPair { .. }
        | OpenFileDescription::Terminal { .. }
        | OpenFileDescription::Pipe { .. }
        | OpenFileDescription::Pidfd { .. }
        | OpenFileDescription::Inotify { .. }
        | OpenFileDescription::BpfMap { .. }
        | OpenFileDescription::PerfClock { .. }
        | OpenFileDescription::MountObject(_)
        | OpenFileDescription::Rtc { .. }
        | OpenFileDescription::MessageQueue { .. } => Outcome::Complete(Err(ESPIPE)),
        OpenFileDescription::VirtualFile {
            data,
            metadata,
            loop_stats,
            offset: current,
            ..
        } => Outcome::Complete(seek_cached(
            current,
            offset as i64,
            whence,
            Some(if loop_stats.is_some() {
                metadata.size as usize
            } else {
                data.borrow().len()
            }),
        )),
        OpenFileDescription::MqueueFile {
            queue,
            offset: current,
            ..
        } => {
            let length = super::super::mqueue::attribute_len(queue);
            Outcome::Complete(seek_cached(current, offset as i64, whence, Some(length)))
        }
        OpenFileDescription::VirtualDirectory {
            offset: current,
            entries,
            ..
        } => {
            let result = seek_cached(current, offset as i64, whence, None);
            if result == Ok(0) {
                *entries.borrow_mut() = None;
            }
            Outcome::Complete(result)
        }
        OpenFileDescription::Block {
            device,
            offset: current,
            ..
        } => {
            let next = device
                .seek(current.get() as u64, offset as i64, whence as usize)
                .and_then(|value| usize::try_from(value).map_err(|_| EINVAL))
                .inspect(|&value| current.set(value));
            Outcome::Complete(next)
        }
        OpenFileDescription::Directory { .. } if whence >= 2 => Outcome::Complete(Err(EINVAL)),
        OpenFileDescription::Regular { .. } | OpenFileDescription::Directory { .. } => {
            let mut seek = Seek {
                description: Rc::clone(description),
                displacement: offset as i64,
                whence,
                position: None,
                request: None,
            };
            match seek.poll() {
                Some(result) => Outcome::Complete(result),
                None => outcome(Ok(Pending::Seek(seek))),
            }
        }
    }
}

fn seek_cached(
    current: &core::cell::Cell<usize>,
    displacement: i64,
    whence: u32,
    length: Option<usize>,
) -> SyscallResult {
    let base = match whence {
        0 => 0,
        1 => current.get(),
        2 => length.ok_or(EINVAL)?,
        _ => return Err(EINVAL),
    };
    let position = seek_offset(base, displacement)?;
    current.set(position);
    Ok(position)
}

fn seek_offset(base: usize, displacement: i64) -> SyscallResult {
    let offset = base as i128 + i128::from(displacement);
    if offset < 0 {
        return Err(EINVAL);
    }
    if offset > i128::from(i64::MAX) {
        return Err(EOVERFLOW);
    }
    Ok(offset as usize)
}

impl Read<'_> {
    pub fn call(&self) -> Option<&Handle<Call>> {
        self.request
            .as_ref()
            .and_then(fs::client::PendingRead::call)
    }

    pub fn poll(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        let result = self.transfer(process)?;
        Some(super::inotify::io(
            &self.description,
            crate::file::inotify::ACCESS,
            result,
        ))
    }

    fn transfer(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        let total = self.buffers.total_length();
        if total == 0 {
            return Some(Ok(0));
        }
        let description = Rc::clone(&self.description);
        let OpenFileDescription::Regular { file, advice, .. } = description.as_ref() else {
            unreachable!()
        };
        while self.transferred < total {
            if self.request.is_none() {
                let offset = self.current_offset()?;
                let length = (total - self.transferred)
                    .min(CHUNK_SIZE)
                    .min((i64::MAX as usize).saturating_sub(offset));
                if length == 0 {
                    break;
                }
                match self
                    .buffers
                    .copy_file(process, file, offset, self.transferred, length, false)
                {
                    Ok(Some(count)) => {
                        if let Some(position) = &self.position {
                            position.set(position.get() + count);
                        }
                        self.transferred += count;
                        if count < length {
                            break;
                        }
                        continue;
                    }
                    Ok(None) => {}
                    Err(_) if self.transferred > 0 => break,
                    Err(error) => return Some(Err(error)),
                }
                let request = if advice.get() == crate::file::ReadAdvice::Sequential {
                    file.start_sequential_read_at(offset, length)
                } else {
                    file.start_read_at(offset, length)
                };
                match request {
                    Ok(request) => {
                        self.requested = length;
                        self.request = Some(request);
                    }
                    Err(_) if self.transferred > 0 => break,
                    Err(error) => return Some(Err(filesystem_error(error))),
                }
            }
            match self.complete_pending(process)? {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => return Some(Err(error)),
            }
        }
        drop(description);
        self.record_io(process);
        Some(Ok(self.transferred))
    }

    fn current_offset(&mut self) -> Option<usize> {
        if let Some(offset) = self.offset {
            Some(offset.saturating_add(self.transferred))
        } else {
            if self.position.is_none() {
                self.position = Some(self.description.position()?);
            }
            Some(self.position.as_ref().unwrap().get())
        }
    }

    fn complete_pending(
        &mut self,
        process: &Process<'_>,
    ) -> Option<Result<bool, super::super::abi::Errno>> {
        let bytes = match completion(self.request.as_mut().unwrap().try_complete())? {
            Ok(bytes) => {
                self.request = None;
                bytes
            }
            Err(_) if self.transferred > 0 => {
                self.request = None;
                return Some(Ok(false));
            }
            Err(error) => return Some(Err(filesystem_error(error))),
        };
        if bytes.is_empty() {
            return Some(Ok(false));
        }
        let copied = match self.buffers.scatter_at(process, self.transferred, &bytes) {
            Ok(copied) => copied,
            Err(_) if self.transferred > 0 => return Some(Ok(false)),
            Err(error) => return Some(Err(error)),
        };
        if let Some(position) = &self.position {
            position.set(position.get() + copied);
        }
        self.transferred += copied;
        let done = copied < bytes.len() || bytes.len() < self.requested;
        Some(Ok(!done))
    }

    fn record_io(&self, process: &Process<'_>) {
        if self.transferred > 0 {
            let io_offset = self.io_offset_for_record();
            process
                .fast_filter
                .record_regular_io(process, self.fd, io_offset, false, 1);
        }
    }

    fn io_offset_for_record(&self) -> usize {
        match self.offset {
            Some(offset) => offset,
            None => self
                .position
                .as_ref()
                .map(|pos| pos.get())
                .or_else(|| self.description.position().map(|pos| pos.get()))
                .unwrap_or(0)
                .saturating_sub(self.transferred),
        }
    }
}

impl<'a> Write<'a> {
    pub fn call(&self) -> Option<&Handle<Call>> {
        match &self.request {
            Some(WriteRequest::At(request)) => request.call(),
            Some(WriteRequest::Append(request)) => Some(request.call()),
            Some(WriteRequest::Flush(request)) => Some(request.call()),
            None => None,
        }
    }

    pub fn poll(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        let result = self.transfer(process)?;
        Some(super::inotify::io(
            &self.description,
            crate::file::inotify::MODIFY,
            result,
        ))
    }

    fn transfer(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        let description = Rc::clone(&self.description);
        let OpenFileDescription::Regular { file, .. } = description.as_ref() else {
            unreachable!()
        };
        loop {
            if self.request.is_none() {
                match self.copy_next(process, file) {
                    Ok(Some(count)) => {
                        if let Some(position) = &self.position {
                            position.set(position.get() + count);
                        }
                        self.transferred += count;
                        if count < self.requested
                            || self.capped
                            || self.transferred >= self.buffers.total_length()
                        {
                            return self.finish(process, file);
                        }
                        continue;
                    }
                    Ok(None) => {}
                    Err(_) if self.transferred > 0 => return self.finish(process, file),
                    Err(error) => return Some(Err(error)),
                }
                match self.start_next(process, file) {
                    Ok(true) => {}
                    Ok(false) => return self.finish(process, file),
                    Err(error) => return Some(Err(error)),
                }
            }
            let (offset, count) = match self.request.as_mut().unwrap() {
                WriteRequest::At(request) => match completion(request.try_complete())? {
                    Ok(count) => (self.current_offset(), count),
                    Err(_) if self.transferred > 0 => {
                        self.request = None;
                        return self.finish(process, file);
                    }
                    Err(error) => return Some(Err(filesystem_error(error))),
                },
                WriteRequest::Append(request) => match completion(request.try_complete())? {
                    Ok(result) => result,
                    Err(_) if self.transferred > 0 => {
                        self.request = None;
                        return self.finish(process, file);
                    }
                    Err(error) => return Some(Err(filesystem_error(error))),
                },
                WriteRequest::Flush(request) => {
                    let result = completion(request.try_complete())?
                        .map(|()| self.transferred)
                        .map_err(filesystem_error);
                    if let Ok(count) = result
                        && count > 0
                    {
                        self.record_io(process);
                    }
                    return Some(result);
                }
            };
            self.request = None;
            if let Some(position) = &self.position {
                position.set(offset + count);
            }
            self.transferred += count;
            if self.should_finish(count) {
                return self.finish(process, file);
            }
        }
    }

    fn should_finish(&mut self, count: usize) -> bool {
        let partial_gather =
            self.chunk.len() < CHUNK_SIZE && self.transferred < self.buffers.total_length();
        self.chunk.clear();
        count < self.requested
            || self.capped
            || partial_gather
            || self.transferred >= self.buffers.total_length()
    }

    fn copy_next(
        &mut self,
        process: &Process<'_>,
        file: &fs::File<'a>,
    ) -> Result<Option<usize>, super::super::abi::Errno> {
        if self.append {
            return Ok(None);
        }
        if self.offset.is_none() && self.position.is_none() {
            let Some(position) = self.description.position() else {
                return Ok(None);
            };
            self.position = Some(position);
        }
        let offset = self.current_offset();
        let remaining = self.buffers.total_length().saturating_sub(self.transferred);
        let mut length = remaining
            .min(CHUNK_SIZE)
            .min((i64::MAX as usize).saturating_sub(offset));
        if let Some(limit) = self.limit {
            if offset >= limit {
                return Err(EFBIG);
            }
            length = length.min(limit - offset);
        }
        if length == 0 {
            return if remaining == 0 {
                Ok(Some(0))
            } else {
                Err(EFBIG)
            };
        }
        self.requested = length;
        self.capped = length < remaining.min(CHUNK_SIZE);
        self.buffers
            .copy_file(process, file, offset, self.transferred, length, true)
    }

    fn current_offset(&self) -> usize {
        self.offset
            .map(|offset| offset + self.transferred)
            .unwrap_or_else(|| self.position.as_ref().unwrap().get())
    }

    fn start_next(
        &mut self,
        process: &Process<'_>,
        file: &fs::File<'a>,
    ) -> Result<bool, super::super::abi::Errno> {
        if self.offset.is_none() && self.position.is_none() {
            self.position = Some(self.description.position().ok_or(EIO)?);
        }
        if self.chunk.is_empty() {
            let remaining = self.buffers.total_length().saturating_sub(self.transferred);
            if remaining == 0 {
                return Ok(false);
            }
            match self
                .buffers
                .gather_at(process, self.transferred, CHUNK_SIZE)
            {
                Ok(chunk) if !chunk.is_empty() => self.chunk = chunk,
                Ok(_) => return Ok(false),
                Err(_) if self.transferred > 0 => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        let request = if self.append {
            // REFERENCE: https://man7.org/linux/man-pages/man2/pwrite.2.html
            self.requested = self.chunk.len();
            self.capped = false;
            file.start_append_bounded(&self.chunk, self.limit)
                .map(WriteRequest::Append)
        } else {
            let offset = self.current_offset();
            let mut length = self
                .chunk
                .len()
                .min((i64::MAX as usize).saturating_sub(offset));
            if let Some(limit) = self.limit {
                if offset >= limit {
                    return if self.transferred > 0 {
                        Ok(false)
                    } else {
                        Err(EFBIG)
                    };
                }
                length = length.min(limit - offset);
            }
            if length == 0 {
                return if self.transferred > 0 {
                    Ok(false)
                } else {
                    Err(EFBIG)
                };
            }
            self.requested = length;
            self.capped = length < self.chunk.len();
            file.start_write_at(offset, &self.chunk[..length])
                .map(WriteRequest::At)
        };
        match request {
            Ok(request) => {
                self.request = Some(request);
                Ok(true)
            }
            Err(_) if self.transferred > 0 => Ok(false),
            Err(error) => Err(filesystem_error(error)),
        }
    }

    fn finish(&mut self, process: &Process<'_>, file: &fs::File<'_>) -> Option<SyscallResult> {
        if self.sync && self.transferred > 0 {
            return match file.start_fsync() {
                Ok(request) => {
                    self.request = Some(WriteRequest::Flush(request));
                    None
                }
                Err(error) => Some(Err(filesystem_error(error))),
            };
        }
        self.record_io(process);
        Some(Ok(self.transferred))
    }

    fn io_offset_for_record(&self) -> usize {
        match self.offset {
            Some(offset) => offset,
            None => self
                .position
                .as_ref()
                .map(|pos| pos.get())
                .or_else(|| self.description.position().map(|pos| pos.get()))
                .unwrap_or(0)
                .saturating_sub(self.transferred),
        }
    }

    fn record_io(&self, process: &Process<'_>) {
        if self.transferred > 0 {
            let io_offset = self.io_offset_for_record();
            process
                .fast_filter
                .record_regular_io(process, self.fd, io_offset, true, 1);
        }
    }
}
impl Seek<'_> {
    pub fn call(&self) -> Option<&Handle<Call>> {
        match self.request.as_ref()? {
            SeekRequest::Size(request) => Some(request.call()),
            SeekRequest::DataOrHole(request) => Some(request.call()),
        }
    }

    pub fn poll(&mut self) -> Option<SyscallResult> {
        if self.position.is_none() {
            self.position = Some(self.description.position()?);
        }
        if self.whence >= 3 {
            return self.data_or_hole();
        }
        let position = self.position.as_ref().unwrap();
        let base = match self.whence {
            0 => 0,
            1 => position.get(),
            _ => {
                let OpenFileDescription::Regular { file, .. } = self.description.as_ref() else {
                    unreachable!()
                };
                if self.request.is_none() {
                    match file.cached_size() {
                        Ok(Some(size)) => return Some(self.finish(size)),
                        Ok(None) => {}
                        Err(error) => return Some(Err(filesystem_error(error))),
                    }
                }
                if self.request.is_none() {
                    match file.start_size() {
                        Ok(request) => self.request = Some(SeekRequest::Size(request)),
                        Err(error) => return Some(Err(filesystem_error(error))),
                    }
                }
                let Some(SeekRequest::Size(request)) = self.request.as_mut() else {
                    unreachable!()
                };
                match completion(request.try_complete())? {
                    Ok(size) => size,
                    Err(error) => return Some(Err(filesystem_error(error))),
                }
            }
        };
        Some(self.finish(base))
    }

    fn data_or_hole(&mut self) -> Option<SyscallResult> {
        let OpenFileDescription::Regular { file, .. } = self.description.as_ref() else {
            unreachable!()
        };
        if self.request.is_none() {
            let Ok(offset) = usize::try_from(self.displacement) else {
                return Some(Err(ENXIO));
            };
            match file.start_seek_data_or_hole(offset, self.whence == 3) {
                Ok(request) => self.request = Some(SeekRequest::DataOrHole(request)),
                Err(error) => return Some(Err(filesystem_error(error))),
            }
        }
        let Some(SeekRequest::DataOrHole(request)) = self.request.as_mut() else {
            unreachable!()
        };
        Some(match completion(request.try_complete())? {
            Ok(Some(offset)) => {
                self.position.as_ref().unwrap().set(offset);
                Ok(offset)
            }
            Ok(None) => Err(ENXIO),
            Err(error) => Err(filesystem_error(error)),
        })
    }

    fn finish(&self, base: usize) -> SyscallResult {
        let offset = seek_offset(base, self.displacement)?;
        self.position.as_ref().unwrap().set(offset);
        Ok(offset)
    }
}
