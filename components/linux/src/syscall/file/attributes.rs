// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Permission mode and ownership updates for paths and descriptors.

use super::super::{
    Outcome,
    abi::{self, EBADF, EINVAL, EIO, ENOENT, EOPNOTSUPP, EPERM, EROFS, Errno, SyscallResult},
};
use super::{Pending, completion, filesystem_error, open, outcome};
use crate::{
    Services,
    file::OpenFileDescription,
    process::{AccessIdentity, Process},
};
use alloc::{rc::Rc, vec::Vec};
use runtime::{Call, Handle};

const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
const AT_EMPTY_PATH: u32 = 0x1000;
const FAT_SUPER_MAGIC: u64 = 0x4d44;

/// Target node whose permissions or ownership are updated.
enum Target<'a> {
    Path {
        directory: Option<Rc<OpenFileDescription<'a>>>,
        name: Vec<u8>,
        follow: bool,
    },
    Descriptor(Rc<OpenFileDescription<'a>>),
}

#[derive(Clone, Copy)]
enum Operation {
    Mode(u32),
    Owner { uid: u32, gid: u32 },
}

/// An in-flight permission mode or ownership update.
pub(in crate::syscall) struct SetAttributes<'a> {
    target: Target<'a>,
    operation: Operation,
    phase: Phase,
    identity: AccessIdentity,
    notify: Option<fs::Metadata>,
}

enum Phase {
    Metadata(fs::client::PendingMetadata),
    Mount(fs::client::PendingStatistics, fs::Metadata),
    Clock {
        request: devmgr::device::Pending<devmgr::rtc::Timestamp>,
        attributes: fs::Attributes,
    },
    Update(fs::client::Pending<()>),
    UpdatePath(fs::client::PendingOp),
    Observed(fs::client::PendingObservedAttributes),
    ObservedDescriptor(fs::client::Pending<Option<(fs::client::NamedEntry, bool)>>),
}

// REFERENCE: https://man7.org/linux/man-pages/man2/chmod.2.html
pub(in crate::syscall) fn fchmod<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    raw: usize,
    mode: usize,
) -> Outcome<'a> {
    outcome(descriptor(process, raw, false).and_then(|target| {
        start(
            process,
            files,
            target,
            Operation::Mode(mode as u32 & 0o7777),
        )
    }))
}

pub(in crate::syscall) fn fchmodat<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    number: usize,
    arguments: [usize; 6],
    paths: &mut super::resolve::Prepared<'a>,
) -> Outcome<'a> {
    let flags = if number == abi::FCHMODAT2 {
        arguments[3] as u32
    } else {
        0
    };
    start_at(
        process,
        files,
        arguments[0],
        arguments[1],
        flags,
        Operation::Mode(arguments[2] as u32 & 0o7777),
        paths,
    )
}

// REFERENCE: https://man7.org/linux/man-pages/man2/chown.2.html
pub(in crate::syscall) fn fchown<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    raw: usize,
    owner: usize,
    group: usize,
) -> Outcome<'a> {
    outcome(descriptor(process, raw, false).and_then(|target| {
        start(
            process,
            files,
            target,
            Operation::Owner {
                uid: owner as u32,
                gid: group as u32,
            },
        )
    }))
}

pub(in crate::syscall) fn fchownat<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    arguments: [usize; 6],
    paths: &mut super::resolve::Prepared<'a>,
) -> Outcome<'a> {
    start_at(
        process,
        files,
        arguments[0],
        arguments[1],
        arguments[4] as u32,
        Operation::Owner {
            uid: arguments[2] as u32,
            gid: arguments[3] as u32,
        },
        paths,
    )
}

fn start_at<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    dirfd: usize,
    path_address: usize,
    flags: u32,
    operation: Operation,
    paths: &mut super::resolve::Prepared<'a>,
) -> Outcome<'a> {
    outcome((|| {
        if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
            return Err(EINVAL);
        }
        let target = path_target(process, dirfd, path_address, flags, paths)?;
        start(process, files, target, operation)
    })())
}

fn path_target<'a>(
    process: &Process<'a>,
    dirfd: usize,
    path_address: usize,
    flags: u32,
    paths: &mut super::resolve::Prepared<'a>,
) -> Result<Target<'a>, Errno> {
    let path = open::path_bytes(process, path_address)?;
    if path.is_empty() {
        if flags & AT_EMPTY_PATH == 0 {
            return Err(ENOENT);
        }
        if crate::syscall::is_at_fdcwd(dirfd) {
            if matches!(
                process.cwd.as_deref(),
                Some(OpenFileDescription::VirtualDirectory { .. })
            ) {
                return Err(EROFS);
            }
            return Ok(Target::Path {
                directory: process.cwd.clone(),
                name: b".".to_vec(),
                follow: true,
            });
        }
        return descriptor(process, dirfd, true);
    }
    let resolved = paths.take()?;
    if resolved.local {
        if resolved.info.is_none() {
            return Err(ENOENT);
        }
        return Err(EROFS);
    }
    let lookup = resolved.lookup;
    Ok(Target::Path {
        directory: lookup.anchor,
        name: lookup.name,
        follow: flags & AT_SYMLINK_NOFOLLOW == 0,
    })
}

fn descriptor<'a>(
    process: &Process<'a>,
    raw: usize,
    allow_path_only: bool,
) -> Result<Target<'a>, Errno> {
    let index = usize::try_from(raw as i32).map_err(|_| EBADF)?;
    let description = Rc::clone(&process.files.get(index).ok_or(EBADF)?.description);
    if !allow_path_only && description.path_only() {
        return Err(EBADF);
    }
    match description.as_ref() {
        OpenFileDescription::Regular { .. }
        | OpenFileDescription::Directory { .. }
        | OpenFileDescription::Pipe { node: Some(_), .. } => Ok(Target::Descriptor(description)),
        OpenFileDescription::VirtualFile { .. }
        | OpenFileDescription::VirtualDirectory { .. }
        | OpenFileDescription::MqueueFile { .. } => Err(EROFS),
        _ => Err(EINVAL),
    }
}

fn start<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    target: Target<'a>,
    operation: Operation,
) -> Result<Pending<'a>, Errno> {
    let phase = start_target(&target, files)?;
    Ok(Pending::Attributes(alloc::boxed::Box::new(SetAttributes {
        target,
        operation,
        phase,
        identity: process.credentials.effective(),
        notify: None,
    })))
}

fn start_target<'a>(target: &Target<'a>, files: &fs::Client<'a>) -> Result<Phase, Errno> {
    if let Target::Path {
        directory,
        name,
        follow,
    } = target
    {
        let request = files
            .start_metadata_at(anchor_directory(directory), name, *follow)
            .map_err(filesystem_error)?;
        return Ok(Phase::Metadata(request));
    }
    metadata(target).map(Phase::Metadata)
}

fn anchor_directory<'a, 'b>(
    directory: &'b Option<Rc<OpenFileDescription<'a>>>,
) -> Option<&'b fs::Directory<'a>> {
    directory.as_ref().and_then(|anchor| match anchor.as_ref() {
        OpenFileDescription::Directory { session, .. } => Some(session),
        _ => None,
    })
}
fn metadata(target: &Target<'_>) -> Result<fs::client::PendingMetadata, Errno> {
    match target {
        Target::Descriptor(description) => match description.as_ref() {
            OpenFileDescription::Regular { file, .. }
            | OpenFileDescription::Pipe {
                node: Some(crate::file::pipe::NamedNode { file, .. }),
                ..
            } => file.start_metadata(),
            OpenFileDescription::Directory { session, .. } => session.start_metadata(),
            _ => unreachable!(),
        },
        Target::Path { .. } => unreachable!(),
    }
    .map_err(filesystem_error)
}

fn apply(
    info: fs::Metadata,
    operation: Operation,
    identity: &AccessIdentity,
) -> Result<fs::Attributes, Errno> {
    match operation {
        Operation::Mode(permissions) => apply_mode(info, permissions, identity),
        Operation::Owner { uid, gid } => apply_owner(info, uid, gid, identity),
    }
}

fn apply_mode(
    info: fs::Metadata,
    mut permissions: u32,
    identity: &AccessIdentity,
) -> Result<fs::Attributes, Errno> {
    if info.mode & 0o170000 == 0o120000 {
        return Err(EOPNOTSUPP);
    }
    if identity.uid != 0 && identity.uid != info.uid {
        return Err(EPERM);
    }
    if identity.uid != 0 && !identity.in_group(info.gid) {
        permissions &= !0o2000;
    }
    Ok(fs::Attributes {
        permissions,
        ..info.attributes()
    })
}

// REFERENCE: https://github.com/torvalds/linux/blob/v6.12/fs/fat/file.c
fn fat_permissions(current: u32, requested: u32) -> Result<u32, Errno> {
    if requested & !0o777 != 0 {
        return Err(EPERM);
    }
    let current_permissions = current & 0o777;
    let directory = current & 0o170000 == 0o040000;
    let mask = if directory { 0o755 } else { 0o644 };
    let requested = requested & mask;
    let write = requested & 0o222;
    // The FAT backend exposes fixed read and execute bits. A regular file can
    // also store a read-only bit, while vfat directories keep their write bits.
    if requested & 0o555 != current_permissions & 0o555
        || directory && write != current_permissions & 0o222
        || !directory && write != 0 && write != mask & 0o222
    {
        return Ok(current_permissions);
    }
    Ok(requested)
}

fn apply_owner(
    info: fs::Metadata,
    uid: u32,
    gid: u32,
    identity: &AccessIdentity,
) -> Result<fs::Attributes, Errno> {
    if identity.uid != 0 {
        if uid != u32::MAX && (identity.uid != info.uid || uid != info.uid) {
            return Err(EPERM);
        }
        if gid != u32::MAX
            && (identity.uid != info.uid || (gid != info.gid && !identity.in_group(gid)))
        {
            return Err(EPERM);
        }
    }
    let new_uid = if uid == u32::MAX { info.uid } else { uid };
    let new_gid = if gid == u32::MAX { info.gid } else { gid };
    let mut permissions = info.mode & 0o7777;
    if (uid != u32::MAX || gid != u32::MAX)
        && info.mode & 0o170000 == 0o100000
        && permissions & 0o111 != 0
    {
        permissions &= !0o4000;
        if permissions & 0o010 != 0 {
            permissions &= !0o2000;
        }
    }
    Ok(fs::Attributes {
        permissions,
        uid: new_uid,
        gid: new_gid,
        ..info.attributes()
    })
}

fn begin_update(
    target: &Target<'_>,
    attributes: fs::Attributes,
    files: &fs::Client<'_>,
    notify: Option<fs::Metadata>,
) -> Result<Phase, Errno> {
    if let Target::Path {
        directory,
        name,
        follow,
    } = target
    {
        if let Some(info) = notify {
            return files
                .start_observed_attributes_at(
                    anchor_directory(directory),
                    name,
                    attributes,
                    *follow,
                    (info.device, info.inode),
                )
                .map(Phase::Observed)
                .map_err(filesystem_error);
        }
        return files
            .start_set_attributes_at(anchor_directory(directory), name, attributes, *follow)
            .map(Phase::UpdatePath)
            .map_err(filesystem_error);
    }
    if notify.is_some()
        && let Target::Descriptor(description) = target
    {
        let session = match description.as_ref() {
            OpenFileDescription::Regular { file, .. }
            | OpenFileDescription::Pipe {
                node: Some(crate::file::pipe::NamedNode { file, .. }),
                ..
            } => file.channel(),
            OpenFileDescription::Directory { session, .. } => session.channel(),
            _ => unreachable!(),
        };
        return session
            .start_observed_attributes(attributes)
            .map(Phase::ObservedDescriptor)
            .map_err(filesystem_error);
    }
    start_update(target, attributes).map(Phase::Update)
}

fn start_update(
    target: &Target<'_>,
    attributes: fs::Attributes,
) -> Result<fs::client::Pending<()>, Errno> {
    match target {
        Target::Descriptor(description) => match description.as_ref() {
            OpenFileDescription::Regular { file, .. }
            | OpenFileDescription::Pipe {
                node: Some(crate::file::pipe::NamedNode { file, .. }),
                ..
            } => file.start_set_attributes(attributes),
            OpenFileDescription::Directory { session, .. } => {
                session.start_set_attributes(attributes)
            }
            _ => unreachable!(),
        },
        Target::Path { .. } => unreachable!(),
    }
    .map_err(filesystem_error)
}

impl SetAttributes<'_> {
    pub fn call(&self) -> Option<&Handle<Call>> {
        match &self.phase {
            Phase::Metadata(request) => request.call(),
            Phase::Mount(request, _) => Some(request.call()),
            Phase::Clock { request, .. } => Some(request.call()),
            Phase::Update(request) => Some(request.call()),
            Phase::UpdatePath(request) => Some(request.call()),
            Phase::Observed(request) => Some(request.call()),
            Phase::ObservedDescriptor(request) => Some(request.call()),
        }
    }

    pub fn poll(
        &mut self,
        process: &Process<'_>,
        services: &Services<'_>,
        files: &fs::Client<'_>,
    ) -> Option<SyscallResult> {
        match &mut self.phase {
            Phase::Metadata(request) => {
                let info = match completion(request.try_complete())? {
                    Ok(info) => info,
                    Err(error) => return Some(Err(filesystem_error(error))),
                };
                let request = match &self.target {
                    Target::Path {
                        directory,
                        name,
                        follow,
                    } => files
                        .start_statistics_following_at(anchor_directory(directory), name, *follow)
                        .map_err(filesystem_error),
                    Target::Descriptor(description) => {
                        super::statistics::native_descriptor(description)
                            .and_then(|request| request.ok_or(EINVAL))
                    }
                };
                match request {
                    Ok(request) => self.phase = Phase::Mount(request, info),
                    Err(error) => return Some(Err(error)),
                }
                None
            }
            Phase::Mount(request, info) => {
                let statistics = match completion(request.try_complete())?.map_err(filesystem_error)
                {
                    Ok(statistics) => statistics,
                    Err(error) => return Some(Err(error)),
                };
                if let Err(error) = super::statistics::writable(statistics) {
                    return Some(Err(error));
                }
                let attributes = match apply(*info, self.operation, &self.identity) {
                    Ok(attributes) => attributes,
                    Err(error) => return Some(Err(error)),
                };
                if matches!(
                    self.operation,
                    Operation::Owner {
                        uid: u32::MAX,
                        gid: u32::MAX
                    }
                ) {
                    return Some(Ok(0));
                }
                if process.namespace.inotify.active() {
                    self.notify = Some(*info);
                }
                if statistics.kind == FAT_SUPER_MAGIC
                    && matches!(self.operation, Operation::Mode(_))
                {
                    match start_fat_mode_update(
                        &self.target,
                        info.mode,
                        attributes,
                        files,
                        self.notify,
                    ) {
                        Ok(Some(request)) => self.phase = request,
                        Ok(None) => return Some(Ok(0)),
                        Err(error) => return Some(Err(error)),
                    }
                    return None;
                }
                if let Some(clock) = services.clock.as_ref() {
                    let Ok(request) = clock.start_now() else {
                        return Some(Err(EIO));
                    };
                    self.phase = Phase::Clock {
                        request,
                        attributes,
                    };
                    return None;
                }
                match begin_update(&self.target, attributes, files, self.notify) {
                    Ok(request) => self.phase = request,
                    Err(error) => return Some(Err(error)),
                }
                None
            }
            Phase::Clock {
                request,
                attributes,
            } => {
                let timestamp = match request.try_complete() {
                    Err(devmgr::Error::Runtime(runtime::Error::Kernel(
                        runtime::KernelError::WouldBlock,
                    ))) => return None,
                    Err(_) => return Some(Err(EIO)),
                    Ok(timestamp) => timestamp,
                };
                let mut updated = *attributes;
                updated.changed = fs::Timestamp {
                    seconds: timestamp.seconds,
                    nanoseconds: timestamp.nanoseconds,
                };
                let request = match begin_update(&self.target, updated, files, self.notify) {
                    Ok(request) => request,
                    Err(error) => return Some(Err(error)),
                };
                self.phase = request;
                None
            }
            Phase::Update(request) => Some(
                completion(request.try_complete())?
                    .map(|()| 0)
                    .map_err(filesystem_error),
            ),
            Phase::UpdatePath(request) => Some(
                completion(request.try_complete())?
                    .map(|()| 0)
                    .map_err(filesystem_error),
            ),
            Phase::ObservedDescriptor(request) => Some(
                completion(request.try_complete())?
                    .map(|entry| {
                        if let Some(info) = self.notify {
                            super::inotify::attributes(process, info, entry);
                        }
                        0
                    })
                    .map_err(filesystem_error),
            ),
            Phase::Observed(request) => Some(
                completion(request.try_complete())?
                    .map(|entry| {
                        if let Some(info) = self.notify {
                            super::inotify::attributes(
                                process,
                                info,
                                entry.map(|entry| (entry, false)),
                            );
                        }
                        0
                    })
                    .map_err(|error| {
                        if error == fs::Error::Retry {
                            abi::EAGAIN
                        } else {
                            filesystem_error(error)
                        }
                    }),
            ),
        }
    }
}

fn start_fat_mode_update(
    target: &Target<'_>,
    current: u32,
    mut attributes: fs::Attributes,
    files: &fs::Client<'_>,
    notify: Option<fs::Metadata>,
) -> Result<Option<Phase>, Errno> {
    attributes.permissions = fat_permissions(current, attributes.permissions)?;
    if attributes.permissions == current & 0o777 {
        return Ok(None);
    }
    // FAT shares the ctime and mtime field. A mode update preserves it.
    begin_update(target, attributes, files, notify).map(Some)
}
