// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux file status queries and structure encoding.

use alloc::rc::Rc;
use runtime::{Call, Handle};

use super::super::{
    Outcome,
    abi::{self, EBADF, EFAULT, EINVAL, ENOENT, EOVERFLOW, Errno, SyscallResult},
};
use super::{Pending, completion, fd, filesystem_error, open, outcome};
use crate::{file::OpenFileDescription, process::Process};

pub(in crate::syscall) struct Stat<'a> {
    request: fs::client::PendingMetadata,
    buffer: StatBuffer,
    _description: Option<Rc<OpenFileDescription<'a>>>,
}

#[derive(Clone, Copy)]
enum StatBuffer {
    Stat(usize),
    Fstat(usize, usize),
    Statx(usize),
}

pub(in crate::syscall) fn fstat<'a>(
    process: &Process<'a>,
    raw: usize,
    address: usize,
) -> Outcome<'a> {
    let buffer = fd(raw).ok().map_or(StatBuffer::Stat(address), |fd| {
        StatBuffer::Fstat(fd, address)
    });
    descriptor_stat(process, raw, buffer)
}

fn descriptor_stat<'a>(process: &Process<'a>, raw: usize, buffer: StatBuffer) -> Outcome<'a> {
    if let Some(mut metadata) = fd(raw)
        .ok()
        .and_then(|fd| process.files.get(fd))
        .and_then(|descriptor| descriptor.node)
    {
        if let Some(OpenFileDescription::MqueueFile { queue, .. }) = fd(raw)
            .ok()
            .and_then(|fd| process.files.get(fd))
            .map(|descriptor| descriptor.description.as_ref())
        {
            metadata.size = crate::syscall::mqueue::attribute_len(queue) as u64;
        }
        return Outcome::Complete(buffer.write(process, metadata));
    }
    let description = match fd(raw).ok().and_then(|fd| process.files.get(fd)) {
        Some(descriptor) => Rc::clone(&descriptor.description),
        None => return Outcome::Complete(Err(EBADF)),
    };
    let request = match description.as_ref() {
        OpenFileDescription::Socket { .. } | OpenFileDescription::SocketPair { .. } => {
            return Outcome::Complete(buffer.write(
                process,
                fs::Metadata {
                    inode: socket_inode(&description),
                    mode: 0o140777,
                    links: 1,
                    ..fs::Metadata::default()
                },
            ));
        }
        OpenFileDescription::Regular { file, .. }
        | OpenFileDescription::Pipe {
            node: Some(crate::file::pipe::NamedNode { file, .. }),
            ..
        } => match file.start_metadata() {
            Ok(mut request) if request.call().is_none() => {
                return Outcome::Complete(
                    request
                        .try_complete()
                        .map_err(filesystem_error)
                        .and_then(|info| buffer.write(process, info)),
                );
            }
            result => result,
        },
        OpenFileDescription::Block { device, .. } => {
            return Outcome::Complete(buffer.write(
                process,
                fs::Metadata {
                    device: 0x0103,
                    rdev: device.rdev(),
                    inode: device.inode(),
                    links: 1,
                    mode: 0o060660,
                    ..fs::Metadata::default()
                },
            ));
        }
        OpenFileDescription::Directory { session, .. } => session.start_metadata(),
        OpenFileDescription::VirtualFile { metadata, .. } => {
            return Outcome::Complete(buffer.write(process, *metadata));
        }
        OpenFileDescription::Terminal { .. } => {
            return Outcome::Complete(buffer.write(
                process,
                fs::Metadata {
                    mode: 0o020600,
                    links: 1,
                    ..fs::Metadata::default()
                },
            ));
        }
        OpenFileDescription::Pidfd { target, .. } => {
            return Outcome::Complete(buffer.write(
                process,
                fs::Metadata {
                    device: 0x0103,
                    inode: target.pid as u64,
                    mode: 0o700,
                    links: 1,
                    ..fs::Metadata::default()
                },
            ));
        }
        OpenFileDescription::Inotify { .. } => {
            return Outcome::Complete(buffer.write(process, crate::file::inotify::metadata()));
        }
        OpenFileDescription::Eventfd { .. }
        | OpenFileDescription::BpfMap { .. }
        | OpenFileDescription::PerfClock { .. }
        | OpenFileDescription::Epoll { .. }
        | OpenFileDescription::Timerfd { .. }
        | OpenFileDescription::Signalfd { .. } => {
            return Outcome::Complete(buffer.write(
                process,
                fs::Metadata {
                    device: 0x0103,
                    inode: 0x10,
                    mode: 0o600,
                    links: 1,
                    ..fs::Metadata::default()
                },
            ));
        }
        OpenFileDescription::Pipe { end, .. } => {
            return Outcome::Complete(buffer.write(
                process,
                fs::Metadata {
                    device: 3,
                    inode: end.inode(),
                    mode: 0o010600,
                    links: 1,
                    ..fs::Metadata::default()
                },
            ));
        }
        OpenFileDescription::Rtc { .. } => {
            return Outcome::Complete(buffer.write(
                process,
                fs::Metadata {
                    device: 0x0103,
                    inode: 0x11,
                    mode: 0o020600,
                    links: 1,
                    ..fs::Metadata::default()
                },
            ));
        }
        OpenFileDescription::MountObject(_) => {
            return Outcome::Complete(buffer.write(
                process,
                fs::Metadata {
                    mode: 0o100000,
                    links: 1,
                    ..fs::Metadata::default()
                },
            ));
        }
        OpenFileDescription::Virtual { kind, .. } => {
            use crate::file::Virtual;
            let (inode, rdev, mode) = match kind {
                Virtual::Null => (3, 0, 0o020666),
                Virtual::Zero => (5, 0, 0o020666),
                Virtual::Full => (7, (1 << 8) | 7, 0o020666),
                Virtual::Random => (8, 0, 0o020666),
                Virtual::LoopControl => (
                    crate::file::loop_device::CONTROL_INODE,
                    crate::file::loop_device::CONTROL_RDEV,
                    0o020600,
                ),
            };
            return Outcome::Complete(buffer.write(
                process,
                fs::Metadata {
                    device: 0x0103,
                    inode,
                    rdev,
                    mode,
                    links: 1,
                    ..fs::Metadata::default()
                },
            ));
        }
        OpenFileDescription::MessageQueue { queue, .. } => {
            return Outcome::Complete(buffer.write(
                process,
                fs::Metadata {
                    inode: queue.inode(),
                    mode: 0o100000 | queue.mode(),
                    links: 1,
                    uid: queue.uid(),
                    gid: queue.gid(),
                    ..fs::Metadata::default()
                },
            ));
        }
        OpenFileDescription::MqueueFile { queue, .. } => {
            return Outcome::Complete(buffer.write(
                process,
                fs::Metadata {
                    inode: queue.inode(),
                    mode: 0o100444,
                    links: 1,
                    size: crate::syscall::mqueue::attribute_len(queue) as u64,
                    uid: queue.uid(),
                    gid: queue.gid(),
                    ..fs::Metadata::default()
                },
            ));
        }
        OpenFileDescription::VirtualDirectory { inode, .. } => {
            return Outcome::Complete(buffer.write(
                process,
                fs::Metadata {
                    inode: *inode,
                    mode: 0o041777,
                    links: 2,
                    ..fs::Metadata::default()
                },
            ));
        }
    };
    outcome(
        request
            .map(|request| {
                Pending::Stat(Stat {
                    request,
                    buffer,
                    _description: Some(description),
                })
            })
            .map_err(filesystem_error),
    )
}

pub(in crate::syscall) fn statat<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    directory: usize,
    path: usize,
    address: usize,
    flags: usize,
    paths: &mut super::resolve::Prepared<'a>,
) -> Outcome<'a> {
    if flags as u32 & !(0x100 | 0x800 | 0x1000) != 0 {
        return Outcome::Complete(Err(EINVAL));
    }
    let buffer = if flags as u32 == 0x1000
        && (path == 0 || open::path_bytes(process, path).is_ok_and(|b| b.is_empty()))
    {
        fd(directory).ok().map_or(StatBuffer::Stat(address), |fd| {
            StatBuffer::Fstat(fd, address)
        })
    } else {
        StatBuffer::Stat(address)
    };
    lookup(process, files, directory, path, flags, buffer, paths)
}

pub(in crate::syscall) fn statx<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    arguments: [usize; 6],
    paths: &mut super::resolve::Prepared<'a>,
) -> Outcome<'a> {
    let flags = arguments[2] as u32;
    let mask = arguments[3] as u32;
    if flags & !(0x100 | 0x800 | 0x1000 | 0x6000) != 0
        || flags & 0x6000 == 0x6000
        || mask & 0x8000_0000 != 0
    {
        return Outcome::Complete(Err(EINVAL));
    }
    lookup(
        process,
        files,
        arguments[0],
        arguments[1],
        flags as usize,
        StatBuffer::Statx(arguments[4]),
        paths,
    )
}

fn lookup<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    directory: usize,
    path: usize,
    flags: usize,
    buffer: StatBuffer,
    paths: &mut super::resolve::Prepared<'a>,
) -> Outcome<'a> {
    if path == 0 && flags & 0x1000 != 0 {
        return empty_stat(process, files, directory, buffer);
    }
    let path = match open::path_bytes(process, path) {
        Ok(path) => path,
        Err(error) => return Outcome::Complete(Err(error)),
    };
    if path.is_empty() && flags & 0x1000 != 0 {
        return empty_stat(process, files, directory, buffer);
    }
    let operation = (|| {
        if path.is_empty() {
            return Err(ENOENT);
        }
        let resolved = paths.take()?;
        buffer
            .write(process, resolved.info.ok_or(ENOENT)?)
            .map(|result| Pending::Completed(Ok(result)))
    })();
    outcome(operation)
}

fn empty_stat<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    directory: usize,
    buffer: StatBuffer,
) -> Outcome<'a> {
    if !crate::syscall::is_at_fdcwd(directory) {
        return descriptor_stat(process, directory, buffer);
    }
    if let Some(anchor) = process.cwd.as_ref()
        && let OpenFileDescription::VirtualDirectory { inode, path, .. } = anchor.as_ref()
    {
        return Outcome::Complete(
            buffer.write(process, crate::vfs::local::directory_metadata(path, *inode)),
        );
    }
    let lookup = super::path::Lookup {
        name: b".".to_vec(),
        anchor: process.cwd.clone(),
    };
    outcome(
        files
            .start_metadata_at(lookup.directory(), b".", true)
            .map(|request| {
                Pending::Stat(Stat {
                    request,
                    buffer,
                    _description: lookup.anchor,
                })
            })
            .map_err(filesystem_error),
    )
}

impl Stat<'_> {
    pub fn call(&self) -> Option<&Handle<Call>> {
        self.request.call()
    }

    pub fn poll(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        let info = match completion(self.request.try_complete())? {
            Ok(info) => info,
            Err(error) => return Some(Err(filesystem_error(error))),
        };
        Some(self.buffer.write(process, info))
    }
}

pub(super) fn write_stat_result(
    process: &Process<'_>,
    number: usize,
    args: [usize; 6],
    info: fs::Metadata,
) -> SyscallResult {
    let buffer = if number == abi::STATX {
        StatBuffer::Statx(args[4])
    } else {
        StatBuffer::Stat(args[2])
    };
    buffer.write(process, info)
}

impl StatBuffer {
    fn write(self, process: &Process<'_>, info: fs::Metadata) -> SyscallResult {
        match self {
            Self::Stat(address) => write_stat(process, address, info, None),
            Self::Fstat(fd, address) => write_stat(process, address, info, Some(fd)),
            Self::Statx(address) => write_statx(process, address, info),
        }
    }
}

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/asm-generic/stat.h?h=v6.12
fn write_stat(
    process: &Process<'_>,
    address: usize,
    info: fs::Metadata,
    cache_fd: Option<usize>,
) -> Result<usize, Errno> {
    if info.size > i64::MAX as u64 || info.blocks > i64::MAX as u64 {
        return Err(EOVERFLOW);
    }
    let mut bytes = [0; 128];
    for (offset, value) in [
        (0, info.device),
        (8, info.inode),
        (32, info.rdev),
        (48, info.size),
        (64, info.blocks),
        (72, info.accessed.seconds as u64),
        (80, u64::from(info.accessed.nanoseconds)),
        (88, info.modified.seconds as u64),
        (96, u64::from(info.modified.nanoseconds)),
        (104, info.changed.seconds as u64),
        (112, u64::from(info.changed.nanoseconds)),
    ] {
        bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    for (offset, value) in [
        (16, info.mode),
        (20, info.links),
        (24, info.uid),
        (28, info.gid),
        (56, 4096),
    ] {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    process
        .address_space
        .write(address, &bytes)
        .map_err(|_| EFAULT)?;
    if let Some(fd) = cache_fd {
        process.fast_filter.record_fstat(fd, &bytes);
    }
    Ok(0)
}

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/linux/stat.h?h=v6.12
fn write_statx(process: &Process<'_>, address: usize, info: fs::Metadata) -> SyscallResult {
    let known = info.birth != fs::Timestamp::default();
    let mounted = info.mount != 0;
    let mask = 0x7ff | u32::from(known) << 11 | u32::from(mounted) << 12;
    let mut bytes = [0; 256];
    let (major, minor) = crate::vfs::mount::device_parts(info.device);
    let (rdev_major, rdev_minor) = crate::vfs::mount::device_parts(info.rdev);
    for (offset, value) in [(32, info.inode), (40, info.size), (48, info.blocks)] {
        bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    for (offset, value) in [
        (0, mask),
        (4, 4096),
        (16, info.links),
        (20, info.uid),
        (24, info.gid),
        (128, rdev_major),
        (132, rdev_minor),
        (136, major),
        (140, minor),
    ] {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    bytes[28..30].copy_from_slice(&(info.mode as u16).to_le_bytes());
    bytes[144..152].copy_from_slice(&info.mount.to_le_bytes());
    for (offset, time) in [
        (64, info.accessed),
        (80, info.birth),
        (96, info.changed),
        (112, info.modified),
    ] {
        bytes[offset..offset + 8].copy_from_slice(&time.seconds.to_le_bytes());
        bytes[offset + 8..offset + 12].copy_from_slice(&time.nanoseconds.to_le_bytes());
    }
    process
        .address_space
        .write(address, &bytes)
        .map_err(|_| EFAULT)?;
    Ok(0)
}

fn socket_inode(description: &OpenFileDescription<'_>) -> u64 {
    match description {
        OpenFileDescription::SocketPair { state, .. } => state.inode(),
        _ => 0,
    }
}
