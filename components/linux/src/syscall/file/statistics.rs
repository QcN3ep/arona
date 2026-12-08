// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Filesystem statistics for resolved paths and open descriptions.

use alloc::rc::Rc;
use runtime::{Call, Handle};

use super::{Pending, completion, fd, filesystem_error, outcome};
use crate::{
    file::OpenFileDescription,
    process::Process,
    syscall::{
        Outcome,
        abi::{EBADF, EFAULT, SyscallResult},
    },
};

const PIPEFS_MAGIC: u64 = 0x5049_5045;
const SOCKFS_MAGIC: u64 = 0x534f_434b;
const ANON_INODE_FS_MAGIC: u64 = 0x0904_1934;

pub(in crate::syscall) struct Statistics<'a> {
    request: Source,
    address: usize,
    _description: Option<Rc<OpenFileDescription<'a>>>,
}

enum Source {
    Native(fs::client::PendingStatistics),
    Detached(fs::PendingDetachedStatistics),
    Local(fs::Statistics),
}

pub(super) fn start<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    source: usize,
    address: usize,
    descriptor: bool,
    paths: &mut super::resolve::Prepared<'a>,
) -> Outcome<'a> {
    outcome((|| {
        let (request, description) = if descriptor {
            let description = Rc::clone(&process.files.get(fd(source)?).ok_or(EBADF)?.description);
            let local_mount = process
                .files
                .get(fd(source)?)
                .and_then(|descriptor| descriptor.node)
                .and_then(|info| {
                    crate::vfs::mount::MOUNTS.iter().find(|mount| {
                        !matches!(mount.backend, crate::vfs::mount::Backend::Native)
                            && crate::vfs::mount::identity(mount.path) == info.device
                    })
                });
            let request = if let Some(mount) = local_mount {
                Source::Local(crate::vfs::mount::statistics(mount.path))
            } else {
                match description.as_ref() {
                    OpenFileDescription::Regular { file, .. }
                    | OpenFileDescription::Pipe {
                        node: Some(crate::file::pipe::NamedNode { file, .. }),
                        ..
                    } => Source::Native(file.start_statistics().map_err(filesystem_error)?),
                    OpenFileDescription::Directory { session, .. } => {
                        Source::Native(session.start_statistics().map_err(filesystem_error)?)
                    }
                    OpenFileDescription::VirtualDirectory { path, .. } => {
                        Source::Local(crate::vfs::mount::statistics(path))
                    }
                    OpenFileDescription::VirtualFile { metadata, .. } => Source::Local(
                        crate::vfs::mount::MOUNTS
                            .iter()
                            .find(|mount| {
                                crate::vfs::mount::identity(mount.path) == metadata.device
                            })
                            .map(|mount| crate::vfs::mount::statistics(mount.path))
                            .unwrap_or_else(|| crate::vfs::mount::statistics(b"/proc")),
                    ),
                    OpenFileDescription::MountObject(object) => {
                        let state = object.state.borrow();
                        match &*state {
                            crate::file::mount_object::State::Mount {
                                volume,
                                read_only,
                                no_symlink_follow,
                            } => Source::Detached(
                                volume
                                    .start_statistics(*read_only, *no_symlink_follow)
                                    .map_err(filesystem_error)?,
                            ),
                            _ => Source::Local(pseudo(ANON_INODE_FS_MAGIC)),
                        }
                    }
                    OpenFileDescription::Virtual { .. }
                    | OpenFileDescription::Rtc { .. }
                    | OpenFileDescription::Terminal { .. }
                    | OpenFileDescription::Block { .. } => {
                        Source::Local(crate::vfs::mount::statistics(b"/dev"))
                    }
                    OpenFileDescription::MessageQueue { .. }
                    | OpenFileDescription::MqueueFile { .. } => {
                        Source::Local(crate::vfs::mount::statistics(b"/dev/mqueue"))
                    }
                    OpenFileDescription::Pipe { .. } => Source::Local(pseudo(PIPEFS_MAGIC)),
                    OpenFileDescription::Socket { .. } | OpenFileDescription::SocketPair { .. } => {
                        Source::Local(pseudo(SOCKFS_MAGIC))
                    }
                    OpenFileDescription::Pidfd { .. }
                    | OpenFileDescription::Signalfd { .. }
                    | OpenFileDescription::Timerfd { .. }
                    | OpenFileDescription::Eventfd { .. }
                    | OpenFileDescription::Inotify { .. }
                    | OpenFileDescription::BpfMap { .. }
                    | OpenFileDescription::PerfClock { .. }
                    | OpenFileDescription::Epoll { .. } => {
                        Source::Local(pseudo(ANON_INODE_FS_MAGIC))
                    }
                }
            };
            (request, Some(description))
        } else {
            let resolved = paths.take()?;
            let lookup = resolved.lookup;
            let request = if resolved.local {
                Source::Local(crate::vfs::mount::statistics(&resolved.path))
            } else {
                Source::Native(
                    files
                        .start_statistics_at(lookup.directory(), &lookup.name)
                        .map_err(filesystem_error)?,
                )
            };
            (request, lookup.anchor)
        };
        Ok(Pending::Statistics(Statistics {
            request,
            address,
            _description: description,
        }))
    })())
}

pub(super) fn native_descriptor(
    description: &OpenFileDescription<'_>,
) -> Result<Option<fs::client::PendingStatistics>, super::super::abi::Errno> {
    let request = match description {
        OpenFileDescription::Regular { file, .. }
        | OpenFileDescription::Pipe {
            node: Some(crate::file::pipe::NamedNode { file, .. }),
            ..
        } => file.start_statistics(),
        OpenFileDescription::Directory { session, .. } => session.start_statistics(),
        _ => return Ok(None),
    };
    request.map(Some).map_err(filesystem_error)
}

pub(super) fn check_writable(
    request: &mut fs::client::PendingStatistics,
) -> Option<Result<(), super::super::abi::Errno>> {
    Some(
        completion(request.try_complete())?
            .map_err(filesystem_error)
            .and_then(writable),
    )
}

pub(super) fn writable(statistics: fs::Statistics) -> Result<(), super::super::abi::Errno> {
    if statistics.flags & 1 != 0 {
        Err(super::super::abi::EROFS)
    } else {
        Ok(())
    }
}

fn pseudo(kind: u64) -> fs::Statistics {
    fs::Statistics {
        kind,
        block_size: 4096,
        name_length: 255,
        ..fs::Statistics::default()
    }
}

impl Statistics<'_> {
    pub fn call(&self) -> Option<&Handle<Call>> {
        match &self.request {
            Source::Native(request) => Some(request.call()),
            Source::Detached(request) => Some(request.call()),
            Source::Local(_) => None,
        }
    }

    // REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/asm-generic/statfs.h?h=v6.12
    pub fn poll(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        Some(
            match &mut self.request {
                Source::Native(request) => {
                    completion(request.try_complete())?.map_err(filesystem_error)
                }
                Source::Detached(request) => {
                    completion(request.try_complete())?.map_err(filesystem_error)
                }
                Source::Local(statistics) => Ok(*statistics),
            }
            .and_then(|statistics| {
                let mut bytes = [0; 120];
                for (output, word) in bytes.chunks_exact_mut(8).zip([
                    statistics.kind,
                    statistics.block_size,
                    statistics.blocks,
                    statistics.free_blocks,
                    statistics.available_blocks,
                    statistics.files,
                    statistics.free_files,
                    statistics.device,
                    statistics.name_length,
                    statistics.block_size,
                    statistics.flags | 0x20,
                ]) {
                    output.copy_from_slice(&word.to_le_bytes());
                }
                process
                    .address_space
                    .write(self.address, &bytes)
                    .map(|()| 0)
                    .map_err(|_| EFAULT)
            }),
        )
    }
}
