// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux file accessibility checks.

use super::super::{
    Outcome,
    abi::{self, EACCES, EBADF, EINVAL, ENOENT, Errno, SyscallResult},
};
use super::{Pending, completion, filesystem_error, open, outcome};
use crate::{
    file::OpenFileDescription,
    process::{AccessIdentity, Process},
};
use alloc::rc::Rc;
use runtime::{Call, Handle};

pub(crate) const R_OK: u32 = 4;
pub(crate) const W_OK: u32 = 2;
pub(crate) const X_OK: u32 = 1;
pub(super) const F_OK: u32 = 0;

const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
const AT_EACCESS: u32 = 0x200;
const AT_EMPTY_PATH: u32 = 0x1000;

/// An in-flight accessibility check against path or descriptor metadata.
pub(in crate::syscall) struct Access<'a> {
    source: Source,
    requested: u32,
    identity: AccessIdentity,
    anchor: Option<Rc<OpenFileDescription<'a>>>,
}

enum Source {
    Pending(fs::client::PendingMetadata),
    Mount(fs::client::PendingStatistics),
    Ready(fs::Metadata),
}

pub(in crate::syscall) fn start<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    number: usize,
    arguments: [usize; 6],
    paths: &mut super::resolve::Prepared<'a>,
) -> Outcome<'a> {
    outcome(build(process, files, number, arguments, paths))
}

fn build<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    number: usize,
    arguments: [usize; 6],
    paths: &mut super::resolve::Prepared<'a>,
) -> Result<Pending<'a>, Errno> {
    let requested = arguments[2] as u32;
    // REFERENCE: https://man7.org/linux/man-pages/man2/faccessat.2.html
    if requested & !(R_OK | W_OK | X_OK | F_OK) != 0 {
        return Err(EINVAL);
    }
    let flags = if number == abi::FACCESSAT2 {
        arguments[3] as u32
    } else {
        0
    };
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EACCESS | AT_EMPTY_PATH) != 0 {
        return Err(EINVAL);
    }
    let identity = if flags & AT_EACCESS != 0 {
        process.credentials.effective()
    } else {
        process.credentials.real()
    };
    let path = open::path_bytes(process, arguments[1])?;
    if path.is_empty() {
        if flags & AT_EMPTY_PATH == 0 {
            return Err(ENOENT);
        }
        return descriptor(process, arguments[0], requested, identity);
    }
    let resolved = paths.take()?;
    let info = resolved.info.ok_or(ENOENT)?;
    permit(&info, requested, &identity)?;
    if !requires_writable_mount(&info, requested) {
        return Ok(Pending::Completed(Ok(0)));
    }
    if resolved.local {
        let result = super::statistics::writable(crate::vfs::mount::statistics(&resolved.path));
        return Ok(Pending::Completed(result.map(|()| 0)));
    }
    let lookup = resolved.lookup;
    let request = files
        .start_statistics_following_at(
            lookup.directory(),
            &lookup.name,
            flags & AT_SYMLINK_NOFOLLOW == 0,
        )
        .map_err(filesystem_error)?;
    Ok(Pending::Access(Access {
        source: Source::Mount(request),
        requested,
        identity,
        anchor: lookup.anchor,
    }))
}

fn descriptor<'a>(
    process: &Process<'a>,
    raw: usize,
    requested: u32,
    identity: AccessIdentity,
) -> Result<Pending<'a>, Errno> {
    let index = usize::try_from(raw as i32).map_err(|_| EBADF)?;
    let description = Rc::clone(&process.files.get(index).ok_or(EBADF)?.description);
    let source = if let Some(info) = process
        .files
        .get(index)
        .and_then(|descriptor| descriptor.node)
    {
        Source::Ready(info)
    } else {
        match description.as_ref() {
            OpenFileDescription::Regular { file, .. }
            | OpenFileDescription::Pipe {
                node: Some(crate::file::pipe::NamedNode { file, .. }),
                ..
            } => Source::Pending(file.start_metadata().map_err(filesystem_error)?),
            OpenFileDescription::Directory { session, .. } => {
                Source::Pending(session.start_metadata().map_err(filesystem_error)?)
            }
            OpenFileDescription::Socket { .. } | OpenFileDescription::SocketPair { .. } => {
                Source::Ready(synthetic(0o140777, 1))
            }
            OpenFileDescription::Pipe { end, .. } => {
                Source::Ready(synthetic(0o010600, end.inode()))
            }
            OpenFileDescription::Terminal { .. } => Source::Ready(synthetic(0o020600, 0)),
            OpenFileDescription::Pidfd { target, .. } => {
                Source::Ready(synthetic(0o700, target.pid as u64))
            }
            OpenFileDescription::Eventfd { .. }
            | OpenFileDescription::Inotify { .. }
            | OpenFileDescription::BpfMap { .. }
            | OpenFileDescription::PerfClock { .. }
            | OpenFileDescription::Epoll { .. }
            | OpenFileDescription::Timerfd { .. }
            | OpenFileDescription::Signalfd { .. } => Source::Ready(synthetic(0o100600, 0x10)),
            OpenFileDescription::Block { device, .. } => {
                Source::Ready(synthetic(0o060600, device.inode()))
            }
            OpenFileDescription::Rtc { .. } => Source::Ready(synthetic(0o020600, 0x11)),
            OpenFileDescription::VirtualDirectory { inode, .. } => {
                Source::Ready(synthetic(0o041777, *inode))
            }
            OpenFileDescription::MessageQueue { queue, .. }
            | OpenFileDescription::MqueueFile { queue, .. } => {
                let mode = if matches!(
                    description.as_ref(),
                    OpenFileDescription::MessageQueue { .. }
                ) {
                    queue.mode()
                } else {
                    0o444
                };
                Source::Ready(fs::Metadata {
                    mode: 0o100000 | mode,
                    inode: queue.inode(),
                    links: 1,
                    uid: queue.uid(),
                    gid: queue.gid(),
                    ..fs::Metadata::default()
                })
            }
            OpenFileDescription::Virtual { .. } => Source::Ready(synthetic(0o020666, 0)),
            OpenFileDescription::MountObject(_) => Source::Ready(synthetic(0o100000, 0)),
            OpenFileDescription::VirtualFile { metadata, .. } => Source::Ready(*metadata),
        }
    };
    Ok(Pending::Access(Access {
        source,
        requested,
        identity,
        anchor: Some(description),
    }))
}

/// Builds the synthetic metadata of a descriptor without a filesystem node.
fn synthetic(mode: u32, inode: u64) -> fs::Metadata {
    fs::Metadata {
        inode,
        mode,
        links: 1,
        ..fs::Metadata::default()
    }
}

impl Access<'_> {
    pub fn call(&self) -> Option<&Handle<Call>> {
        match &self.source {
            Source::Pending(request) => request.call(),
            Source::Mount(request) => Some(request.call()),
            Source::Ready(_) => None,
        }
    }

    pub fn poll(&mut self) -> Option<SyscallResult> {
        let info = match &mut self.source {
            Source::Pending(request) => match completion(request.try_complete())? {
                Ok(info) => info,
                Err(error) => return Some(Err(filesystem_error(error))),
            },
            Source::Mount(request) => {
                return super::statistics::check_writable(request).map(|result| result.map(|()| 0));
            }
            Source::Ready(info) => *info,
        };
        if let Err(error) = permit(&info, self.requested, &self.identity) {
            return Some(Err(error));
        }
        if let Some(description) = self.anchor.as_deref()
            && requires_writable_mount(&info, self.requested)
        {
            match super::statistics::native_descriptor(description) {
                Ok(Some(request)) => {
                    self.source = Source::Mount(request);
                    return None;
                }
                Ok(None) => {
                    if let Some(mount) = crate::vfs::mount::MOUNTS.iter().find(|mount| {
                        !matches!(mount.backend, crate::vfs::mount::Backend::Native)
                            && crate::vfs::mount::identity(mount.path) == info.device
                    }) {
                        return Some(
                            super::statistics::writable(crate::vfs::mount::statistics(mount.path))
                                .map(|()| 0),
                        );
                    }
                }
                Err(error) => return Some(Err(error)),
            }
        }
        Some(Ok(0))
    }
}

fn requires_writable_mount(info: &fs::Metadata, requested: u32) -> bool {
    // REFERENCE: https://github.com/torvalds/linux/blob/v6.12/fs/open.c
    requested & W_OK != 0
        && !matches!(
            info.mode & 0o170000,
            0o010000 | 0o020000 | 0o060000 | 0o140000
        )
}

/// Checks the requested access bits against one metadata record.
pub(crate) fn permit(
    info: &fs::Metadata,
    requested: u32,
    identity: &AccessIdentity,
) -> SyscallResult {
    permit_mode(info.mode, info.uid, info.gid, requested, identity)
}

pub(crate) fn permit_mode(
    mode: u32,
    uid: u32,
    gid: u32,
    requested: u32,
    identity: &AccessIdentity,
) -> SyscallResult {
    let credentials = fs::CreateOwner {
        uid: identity.uid,
        gid: identity.gid,
        groups: &identity.groups,
    };
    if credentials.permits(mode, uid, gid, requested & 0o7) {
        Ok(0)
    } else {
        Err(EACCES)
    }
}
