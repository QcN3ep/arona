// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux `mount` and `umount2` calls backed by the file service namespace.

use super::super::abi::{
    EAGAIN, EINVAL, ENODEV, ENOENT, ENOTBLK, ENOTDIR, EOPNOTSUPP, EPERM, Errno, SyscallResult,
};
use super::{Pending, completion, filesystem_error, open, outcome};
use crate::{file::OpenFileDescription, process::Process, syscall::Outcome};
use alloc::{boxed::Box, rc::Rc, vec::Vec};
use runtime::ipc::{READABLE, WaitItem};

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/linux/mount.h?h=v6.12
const MNT_EXPIRE: usize = 4;
pub(super) const UMOUNT_NOFOLLOW: usize = 8;
const MS_RDONLY: u32 = 1;
const MS_NOSYMFOLLOW: u32 = 256;
const MS_REMOUNT: u32 = 1 << 5;
const MS_SILENT: u32 = 1 << 15;
const MS_NOATIME: u32 = 1 << 10;
const MS_NODIRATIME: u32 = 1 << 11;
const MS_RELATIME: u32 = 1 << 21;
const MS_STRICTATIME: u32 = 1 << 24;
const MS_LAZYTIME: u32 = 1 << 25;
// MS_NOSUID, MS_NODEV, and MS_NOEXEC change how a mount is interpreted; the
// namespace does not store or enforce them yet, so reject them instead of
// accepting flags with no effect. SILENT and the atime flags have no distinct
// behavior for an in-memory volume.
const SUPPORTED_FLAGS: u32 = MS_RDONLY
    | MS_NOSYMFOLLOW
    | MS_REMOUNT
    | MS_SILENT
    | MS_NOATIME
    | MS_NODIRATIME
    | MS_RELATIME
    | MS_STRICTATIME
    | MS_LAZYTIME;

// A user mount is checked in two layers. The Linux layer restricts the canonical
// target to a writable root and its mount call is gated by the process mount
// capability. The file service independently requires the target to resolve
// below an existing mount, which keeps a client from shadowing the boot archive
// even if it bypasses this check; doing the first check here avoids a request the
// service would deny.
const USER_MOUNT_ROOTS: &[&[u8]] = &[b"/tmp", b"/var"];

#[derive(Clone, Copy)]
enum Request {
    Mount,
    Unmount,
}

enum Operation {
    Mount {
        kind: MountKind,
        source: Vec<u8>,
        capacity: usize,
        read_only: bool,
        no_symlink_follow: bool,
    },
    Remount {
        read_only: bool,
        no_symlink_follow: bool,
    },
    Unmount,
}

#[derive(Clone, Copy)]
enum MountKind {
    Tmpfs,
    Hugepages,
    Block(fs::BlockFsType),
}

impl MountKind {
    fn from_name(name: &[u8]) -> Option<Self> {
        match name {
            b"tmpfs" => Some(Self::Tmpfs),
            b"hugetlbfs" => Some(Self::Hugepages),
            b"ext2" => Some(Self::Block(fs::BlockFsType::Ext2)),
            b"ext3" => Some(Self::Block(fs::BlockFsType::Ext3)),
            b"ext4" => Some(Self::Block(fs::BlockFsType::Ext4)),
            b"vfat" | b"fat32" | b"msdos" => Some(Self::Block(fs::BlockFsType::Fat32)),
            _ => None,
        }
    }
}

pub(in crate::syscall) struct Mount<'a> {
    stage: Stage<'a>,
    operation: Operation,
    _directory: Option<fs::Directory<'a>>,
    _anchor: Option<Rc<OpenFileDescription<'a>>>,
    mounts: fs::MountControl<'a>,
}

enum Stage<'a> {
    Open(fs::client::PendingNode<'a>),
    Path(fs::client::PendingBytes),
    Device {
        source: Box<crate::vfs::Walk<'a>>,
        target: Vec<u8>,
        kind: fs::BlockFsType,
        read_only: bool,
        no_symlink_follow: bool,
    },
    Request(fs::client::Pending<()>),
    Unmount(fs::client::Pending<u64>),
}

pub(super) fn mount<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    services: &crate::Services<'a>,
    arguments: [usize; 6],
    paths: &mut super::resolve::Prepared<'a>,
) -> Outcome<'a> {
    start(process, files, services, arguments, Request::Mount, paths)
}

pub(super) fn umount2<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    services: &crate::Services<'a>,
    arguments: [usize; 6],
    paths: &mut super::resolve::Prepared<'a>,
) -> Outcome<'a> {
    start(process, files, services, arguments, Request::Unmount, paths)
}

fn start<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    services: &crate::Services<'a>,
    arguments: [usize; 6],
    request: Request,
    paths: &mut super::resolve::Prepared<'a>,
) -> Outcome<'a> {
    let request = (|| {
        check_privileged(process)?;
        let operation = match request {
            Request::Mount => mount_operation(process, arguments)?,
            Request::Unmount => Operation::Unmount,
        };
        let mounts = services
            .mounts
            .as_ref()
            .ok_or(EOPNOTSUPP)?
            .try_clone()
            .map_err(filesystem_error)?;
        // Resolve the target through the file service so relative paths, symbolic
        // links, and the mount's own directory name all reach the same canonical
        // path that mount table lookups use.
        let resolved = paths.take()?;
        if matches!(operation, Operation::Unmount)
            && arguments[1] & UMOUNT_NOFOLLOW != 0
            && resolved
                .info
                .is_some_and(|info| info.mode & 0o170000 == 0o120000)
        {
            return Err(EINVAL);
        }
        if resolved.local {
            return Err(EPERM);
        }
        if matches!(operation, Operation::Unmount) {
            if resolved
                .info
                .is_some_and(|info| info.mode & 0o170000 != 0o040000)
            {
                return Err(ENOTDIR);
            }
            let request = mounts
                .start_observed_unmount(&resolved.path, arguments[1] & MNT_EXPIRE != 0)
                .map_err(filesystem_error)?;
            return Ok(Mount {
                stage: Stage::Unmount(request),
                operation,
                _directory: None,
                _anchor: None,
                mounts,
            });
        }
        let lookup = resolved.lookup;
        let request = files
            .start_open_at(
                lookup.directory(),
                &lookup.name,
                fs::OpenOptions {
                    path_only: false,
                    write: false,
                    create: false,
                    exclusive: false,
                    truncate: false,
                    permissions: 0,
                },
                true,
                true,
            )
            .map_err(filesystem_error)?;
        Ok(Mount {
            stage: Stage::Open(request),
            operation,
            _directory: None,
            _anchor: lookup.anchor,
            mounts,
        })
    })();
    match request {
        Ok(request) => outcome(Ok(Pending::Mount(Box::new(request)))),
        Err(error) => Outcome::Complete(Err(error)),
    }
}

pub(super) fn validate_unmount_flags(flags: usize) -> Result<(), Errno> {
    // Forced and lazy unmounts are unsupported and cannot be combined with expiry.
    if flags & !(MNT_EXPIRE | UMOUNT_NOFOLLOW) != 0 {
        return Err(EINVAL);
    }
    Ok(())
}

fn mount_operation(process: &Process<'_>, arguments: [usize; 6]) -> Result<Operation, Errno> {
    if open::path_bytes(process, arguments[1])?.is_empty() {
        return Err(ENOENT);
    }
    let flags = u32::try_from(arguments[3]).map_err(|_| EINVAL)?;
    if flags & !SUPPORTED_FLAGS != 0 {
        return Err(EINVAL);
    }
    let source = optional_string(process, arguments[0])?;
    let filesystem = optional_string(process, arguments[2])?;
    let data = optional_string(process, arguments[4])?;
    let read_only = flags & MS_RDONLY != 0;
    let no_symlink_follow = flags & MS_NOSYMFOLLOW != 0;
    if flags & MS_REMOUNT != 0 {
        if !data.is_empty() {
            return Err(EINVAL);
        }
        return Ok(Operation::Remount {
            read_only,
            no_symlink_follow,
        });
    }
    let kind = MountKind::from_name(&filesystem).ok_or(ENODEV)?;
    if read_only && matches!(kind, MountKind::Hugepages) {
        return Err(EINVAL);
    }
    if matches!(kind, MountKind::Block(_)) && arguments[0] == 0 {
        return Err(super::super::abi::EFAULT);
    }
    let capacity = if data.is_empty() {
        0
    } else {
        if !matches!(kind, MountKind::Tmpfs | MountKind::Hugepages) {
            return Err(EINVAL);
        }
        capacity_option(&data)?
    };
    Ok(Operation::Mount {
        kind,
        source,
        capacity,
        read_only,
        no_symlink_follow,
    })
}

impl<'a> Mount<'a> {
    pub fn wait(&self) -> Option<WaitItem<'_>> {
        let call = match &self.stage {
            Stage::Open(request) => return request.wait_item(),
            Stage::Path(request) => request.call(),
            Stage::Device { source, .. } => return source.wait(),
            Stage::Request(request) => request.call(),
            Stage::Unmount(request) => request.call(),
        };
        Some(WaitItem::new(call, READABLE))
    }

    pub fn poll(
        &mut self,
        process: &Process<'a>,
        files: &fs::Client<'a>,
        services: &crate::Services<'_>,
    ) -> Option<SyscallResult> {
        match &mut self.stage {
            Stage::Open(request) => {
                let directory = match completion(request.try_complete())? {
                    Ok(fs::client::OpenedNode::Directory(directory)) => directory,
                    Ok(fs::client::OpenedNode::File(_)) => return Some(Err(ENOTDIR)),
                    Err(error) => return Some(Err(filesystem_error(error))),
                };
                let request = match directory.start_path() {
                    Ok(request) => request,
                    Err(error) => return Some(Err(filesystem_error(error))),
                };
                self.stage = Stage::Path(request);
                self._directory = Some(directory);
            }
            Stage::Path(request) => {
                let path = match completion(request.try_complete())? {
                    Ok(path) => path,
                    Err(error) => return Some(Err(filesystem_error(error))),
                };
                // Retaining the directory session would make its own unmount busy.
                self._directory = None;
                self._anchor = None;
                self.stage = match submit_mount(&self.mounts, &mut self.operation, path, process) {
                    Ok(stage) => stage,
                    Err(error) => return Some(Err(error)),
                };
                if matches!(self.stage, Stage::Device { .. }) {
                    return self.poll(process, files, services);
                }
            }
            Stage::Device {
                source,
                target,
                kind,
                read_only,
                no_symlink_follow,
            } => {
                let resolved = match source.poll(process, files, services)? {
                    Ok(source) => source,
                    Err(error) => return Some(Err(error)),
                };
                let source = match resolved.info {
                    Some(info) if info.mode & 0o170000 == 0o060000 => info.rdev,
                    _ => return Some(Err(ENOTBLK)),
                };
                match mount_device(
                    &self.mounts,
                    files,
                    process,
                    services,
                    fs::MountTarget {
                        path: target,
                        source: &resolved.path,
                        no_symlink_follow: *no_symlink_follow,
                    },
                    source,
                    (*kind, *read_only),
                ) {
                    Ok(request) => self.stage = Stage::Request(request),
                    Err(error) => return Some(Err(error)),
                }
            }
            Stage::Unmount(request) => {
                let result = completion(request.try_complete())?;
                return Some(
                    result
                        .map(|device| {
                            if process.namespace.inotify.unmount(device) {
                                crate::file::inotify::wake(&process.namespace);
                            }
                            0
                        })
                        .map_err(|error| match error {
                            fs::Error::Retry => EAGAIN,
                            error => filesystem_error(error),
                        }),
                );
            }
            Stage::Request(request) => {
                let result = completion(request.try_complete())?;
                return Some(result.map(|()| 0).map_err(|error| match error {
                    fs::Error::Retry => EAGAIN,
                    error => filesystem_error(error),
                }));
            }
        }
        None
    }
}

fn capacity_option(data: &[u8]) -> Result<usize, Errno> {
    let size = parse_capacity(data.strip_prefix(b"size=").ok_or(EINVAL)?)?;
    if size == 0 {
        return Err(EINVAL);
    }
    Ok(size)
}

pub(super) fn parse_capacity(mut value: &[u8]) -> Result<usize, Errno> {
    let factor = match value.last() {
        Some(b'k' | b'K') => 1024,
        Some(b'm' | b'M') => 1024 * 1024,
        Some(b'g' | b'G') => 1024 * 1024 * 1024,
        _ => 1,
    };
    if factor != 1 {
        value = &value[..value.len() - 1];
    }
    if value.is_empty() {
        return Err(EINVAL);
    }
    let size = value
        .iter()
        .try_fold(0usize, |size, byte| {
            if !byte.is_ascii_digit() {
                return None;
            }
            size.checked_mul(10)?.checked_add((byte - b'0') as usize)
        })
        .and_then(|size| size.checked_mul(factor))
        .ok_or(EINVAL)?;
    size.checked_next_multiple_of(4096).ok_or(EINVAL)
}

fn submit_mount<'a>(
    mounts: &fs::MountControl<'a>,
    operation: &mut Operation,
    path: Vec<u8>,
    process: &Process<'a>,
) -> Result<Stage<'a>, Errno> {
    let request = match operation {
        Operation::Mount { .. } | Operation::Remount { .. } if !mount_target_allowed(&path) => {
            return Err(EPERM);
        }
        Operation::Mount {
            kind: MountKind::Tmpfs,
            source,
            capacity,
            read_only,
            no_symlink_follow,
        } => mounts.start_mount_tmpfs_at(
            memory_mount_target(&path, source, *no_symlink_follow),
            *capacity,
            *read_only,
        ),
        Operation::Mount {
            kind: MountKind::Hugepages,
            source,
            capacity,
            no_symlink_follow,
            ..
        } => mounts.start_mount_hugepages_at(
            memory_mount_target(&path, source, *no_symlink_follow),
            *capacity,
        ),
        Operation::Mount {
            kind: MountKind::Block(kind),
            source,
            read_only,
            no_symlink_follow,
            ..
        } => {
            if source.is_empty() {
                return Err(ENOENT);
            }
            let lookup = crate::vfs::Lookup::from_name(
                process,
                crate::syscall::AT_FDCWD,
                core::mem::take(source),
            )?;
            let identity = process.credentials.effective();
            let source = crate::vfs::Walk::new(
                lookup,
                true,
                false,
                (identity.uid != 0).then_some(identity),
            )?;
            return Ok(Stage::Device {
                source: Box::new(source),
                target: path,
                kind: *kind,
                read_only: *read_only,
                no_symlink_follow: *no_symlink_follow,
            });
        }
        Operation::Remount {
            read_only,
            no_symlink_follow,
        } => mounts.start_remount(&path, *read_only, *no_symlink_follow),
        Operation::Unmount => unreachable!(),
    }
    .map_err(filesystem_error)?;
    Ok(Stage::Request(request))
}

fn memory_mount_target<'a>(
    path: &'a [u8],
    source: &'a [u8],
    no_symlink_follow: bool,
) -> fs::MountTarget<'a> {
    fs::MountTarget {
        path,
        source: if source.is_empty() { b"none" } else { source },
        no_symlink_follow,
    }
}

fn mount_device(
    mounts: &fs::MountControl<'_>,
    files: &fs::Client<'_>,
    process: &Process<'_>,
    services: &crate::Services<'_>,
    target: fs::MountTarget<'_>,
    source: u64,
    (kind, read_only): (fs::BlockFsType, bool),
) -> Result<fs::client::Pending<()>, Errno> {
    let (major, minor) = crate::vfs::mount::device_parts(source);
    if major == crate::file::loop_device::MAJOR {
        let image = process.loops.mount(minor)?;
        let end = image.offset().checked_add(image.capacity()).ok_or(EINVAL)?;
        let stats = image.statistics()?;
        let (request, lifetime) = mounts
            .start_accounted_image_at(
                files,
                (image.file(), Some(&stats)),
                target,
                image.offset()..end,
                kind,
                read_only || image.read_only(),
            )
            .map_err(filesystem_error)?;
        image.retain_until_closed(lifetime);
        return Ok(request);
    }
    let blocks = services.blocks.as_ref().ok_or(ENODEV)?;
    let (session, start, length) =
        crate::file::block::open_mount_session(process.supervisor, blocks, major, minor)?;
    mounts
        .start_mount_block_at(target, session, start, length, Some(kind), read_only)
        .map_err(filesystem_error)
}

pub(super) fn mount_target_allowed(path: &[u8]) -> bool {
    USER_MOUNT_ROOTS
        .iter()
        .any(|root| path == *root || path.starts_with(root) && path.get(root.len()) == Some(&b'/'))
}

pub(super) fn check_privileged(process: &Process<'_>) -> Result<(), Errno> {
    // Every guest starts as uid 0, so root credentials alone cannot distinguish an
    // ordinary program from one that init or a test granted mount permission.
    if process.mount && process.credentials.uid == 0 && process.credentials.euid == 0 {
        Ok(())
    } else {
        Err(EPERM)
    }
}

fn optional_string(process: &Process<'_>, address: usize) -> Result<Vec<u8>, Errno> {
    if address == 0 {
        Ok(Vec::new())
    } else {
        open::path_bytes(process, address)
    }
}
