// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux mount contexts for preparing and attaching native filesystem volumes.

use super::{
    Pending, completion, fd, filesystem_error,
    mount::{self, mount_target_allowed},
    open, outcome,
};
use crate::{
    Services,
    file::{
        Descriptor, O_PATH, OpenFileDescription,
        mount_object::{MountObject, Parameters, State},
    },
    process::Process,
    syscall::{Outcome, abi::*, is_at_fdcwd},
};
use alloc::{boxed::Box, rc::Rc};
use runtime::ipc::{READABLE, WaitItem};

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/linux/mount.h?h=v6.12
const CLOEXEC: usize = 1;
pub(super) const SET_FLAG: u32 = 0;
pub(super) const SET_STRING: u32 = 1;
const SET_BINARY: u32 = 2;
const SET_PATH: u32 = 3;
const SET_PATH_EMPTY: u32 = 4;
const SET_FD: u32 = 5;
pub(super) const CREATE: u32 = 6;
pub(super) const RECONFIGURE: u32 = 7;
pub(super) const CREATE_EXCL: u32 = 8;
const FROM_EMPTY_PATH: usize = 0x4;
const TO_SYMLINKS: usize = 0x10;
const TO_EMPTY_PATH: usize = 0x40;
const ATTR_RDONLY: usize = 0x1;
const ATTR_NOSYMFOLLOW: usize = 0x20_0000;

pub(in crate::syscall) enum Operation<'a> {
    Pick(Box<super::mount_pick::Operation<'a>>),
    Device {
        context: Option<Rc<MountObject<'a>>>,
        mounts: fs::MountControl<'a>,
        source: Box<crate::vfs::Walk<'a>>,
        kind: fs::BlockFsType,
        read_only: Option<bool>,
    },
    Create {
        request: fs::PendingDetachedMount<'a>,
        read_only: bool,
        block: bool,
        context: Rc<MountObject<'a>>,
    },
    Resolve {
        mount: Rc<MountObject<'a>>,
        target: Box<crate::vfs::Walk<'a>>,
    },
    DirectoryPath {
        mount: Rc<MountObject<'a>>,
        directory: fs::Directory<'a>,
        request: fs::client::PendingBytes,
    },
    Attach {
        request: fs::client::Pending<()>,
        _mount: Rc<MountObject<'a>>,
        _directory: Option<fs::Directory<'a>>,
    },
}

impl<'a> Operation<'a> {
    pub fn wait(&self) -> Option<WaitItem<'_>> {
        let call = match self {
            Self::Pick(operation) => return operation.wait(),
            Self::Create { request, .. } => request.call(),
            Self::Attach { request, .. } => request.call(),
            Self::DirectoryPath { request, .. } => request.call(),
            Self::Resolve { target, .. } => return target.wait(),
            Self::Device { source, .. } => return source.wait(),
        };
        Some(WaitItem::new(call, READABLE))
    }

    pub fn poll(
        &mut self,
        process: &mut Process<'a>,
        files: &fs::Client<'a>,
        services: &Services<'_>,
    ) -> Option<SyscallResult> {
        Some(match self {
            Self::Pick(operation) => return operation.poll(process, files, services),
            Self::Device {
                context,
                mounts,
                source,
                kind,
                read_only,
            } => {
                let result = source.poll(process, files, services)?;
                let (request, read_only) = match result.and_then(|resolved| {
                    prepare_device(
                        process,
                        files,
                        mounts,
                        resolved.info.ok_or(ENOENT)?,
                        &resolved.path,
                        *kind,
                        *read_only,
                    )
                }) {
                    Ok(prepared) => prepared,
                    Err(error) => return Some(Err(error)),
                };
                let context = context.take().unwrap();
                *self = Self::Create {
                    request,
                    context,
                    read_only,
                    block: true,
                };
                return None;
            }
            Self::Create {
                request,
                context,
                read_only,
                block,
            } => match completion(request.try_complete())? {
                Ok(volume) => {
                    *context.state.borrow_mut() = State::Prepared {
                        volume: Rc::new(volume),
                        read_only: *read_only,
                        block: *block,
                    };
                    Ok(0)
                }
                Err(error) => {
                    *context.state.borrow_mut() = State::Failed;
                    Err(filesystem_error(error))
                }
            },
            Self::Resolve { mount, target } => {
                let target = match target.poll(process, files, services)? {
                    Ok(target) => target,
                    Err(error) => return Some(Err(error)),
                };
                if target.local || !mount_target_allowed(&target.path) {
                    return Some(Err(EPERM));
                }
                let Some(info) = target.info else {
                    return Some(Err(ENOENT));
                };
                if info.mode & 0o170000 != 0o040000 {
                    return Some(Err(ENOTDIR));
                }
                let request = match attach(mount, &target.path, (info.device, info.inode)) {
                    Ok(request) => request,
                    Err(error) => return Some(Err(error)),
                };
                *self = Self::Attach {
                    request,
                    _mount: Rc::clone(mount),
                    _directory: None,
                };
                return None;
            }
            Self::DirectoryPath {
                mount,
                directory,
                request,
            } => {
                let path = match completion(request.try_complete())? {
                    Ok(path) => path,
                    Err(error) => return Some(Err(filesystem_error(error))),
                };
                if !mount_target_allowed(&path) {
                    return Some(Err(EPERM));
                }
                let request = match attach(mount, &path, directory.inode_identity()) {
                    Ok(request) => request,
                    Err(error) => return Some(Err(error)),
                };
                *self = Self::Attach {
                    request,
                    _mount: Rc::clone(mount),
                    _directory: Some(directory.retain()),
                };
                return None;
            }
            Self::Attach { request, .. } => completion(request.try_complete())?
                .map(|()| 0)
                .map_err(|error| {
                    if error == fs::Error::Retry {
                        EAGAIN
                    } else {
                        filesystem_error(error)
                    }
                }),
        })
    }
}

impl Drop for Operation<'_> {
    fn drop(&mut self) {
        let (Self::Create { context, .. }
        | Self::Device {
            context: Some(context),
            ..
        }) = self
        else {
            return;
        };
        if matches!(*context.state.borrow(), State::Creating) {
            *context.state.borrow_mut() = State::Failed;
        }
    }
}

pub(super) fn descriptor<'a>(
    state: State<'a>,
    metadata: Option<fs::Metadata>,
    flags: u32,
    close_on_exec: bool,
) -> Descriptor<'a> {
    Descriptor {
        node: metadata,
        description: Rc::new(OpenFileDescription::MountObject(Rc::new(MountObject::new(
            flags, state,
        )))),
        close_on_exec,
    }
}

fn object<'a>(process: &Process<'a>, raw: usize) -> Result<Rc<MountObject<'a>>, Errno> {
    let entry = process.files.get(fd(raw)?).ok_or(EBADF)?;
    match entry.description.as_ref() {
        OpenFileDescription::MountObject(object) => Ok(Rc::clone(object)),
        _ => Err(EINVAL),
    }
}

pub(super) fn fsopen(
    process: &mut Process<'_>,
    services: &Services<'_>,
    args: [usize; 6],
) -> SyscallResult {
    mount::check_privileged(process)?;
    if args[1] & !CLOEXEC != 0 {
        return Err(EINVAL);
    }
    let block_type = match open::path_bytes(process, args[0])?.as_slice() {
        b"tmpfs" => None,
        b"ext2" => Some(fs::BlockFsType::Ext2),
        b"ext3" => Some(fs::BlockFsType::Ext3),
        b"ext4" => Some(fs::BlockFsType::Ext4),
        b"vfat" => Some(fs::BlockFsType::Fat32),
        _ => return Err(ENODEV),
    };
    if services.mounts.is_none() {
        return Err(EOPNOTSUPP);
    }
    let state = State::Parameters(Parameters {
        block_type,
        capacity: 0,
        mode: 0o1777,
        uid: process.credentials.euid,
        gid: process.credentials.egid,
        read_only: None,
        source: if block_type.is_none() {
            b"tmpfs".to_vec()
        } else {
            alloc::vec::Vec::new()
        },
    });
    process
        .files
        .insert(descriptor(state, None, 2, args[1] != 0), 0)
        .ok_or(EMFILE)
}

pub(super) fn fsconfig<'a>(
    process: &Process<'a>,
    services: &Services<'a>,
    args: [usize; 6],
) -> Outcome<'a> {
    outcome(configure(process, services, args))
}

fn configure<'a>(
    process: &Process<'a>,
    services: &Services<'a>,
    args: [usize; 6],
) -> Result<Pending<'a>, Errno> {
    mount::check_privileged(process)?;
    let [descriptor, command, key, value, aux, _] = args;
    let command = command as u32;
    validate_configuration(descriptor, command, key, value, aux)?;
    let context = object(process, descriptor)?;
    if matches!(*context.state.borrow(), State::Mount { .. }) {
        return Err(EINVAL);
    }
    if matches!(command, SET_BINARY | SET_PATH | SET_PATH_EMPTY | SET_FD) {
        return Err(EOPNOTSUPP);
    }
    if matches!(*context.state.borrow(), State::Picked(_)) {
        return super::mount_pick::configure(process, services, context, command, key, value);
    }
    let mut state = context.state.borrow_mut();
    let parameters = match &mut *state {
        State::Parameters(parameters) => parameters,
        State::Failed | State::PickFailed { .. } => return Err(ECANCELED),
        _ => return Err(EBUSY),
    };
    match command {
        SET_FLAG => {
            parameters.read_only = Some(read_only_flag(process, key)?);
            Ok(Pending::Completed(Ok(0)))
        }
        SET_STRING => {
            set_parameter(process, parameters, key, value)?;
            Ok(Pending::Completed(Ok(0)))
        }
        CREATE | CREATE_EXCL => {
            let read_only = parameters.read_only;
            let mounts = services.mounts.as_ref().ok_or(EOPNOTSUPP)?;
            if let Some(kind) = parameters.block_type {
                if parameters.source.is_empty() {
                    return Err(EINVAL);
                }
                let lookup = crate::vfs::Lookup::from_name(
                    process,
                    crate::syscall::AT_FDCWD,
                    parameters.source.clone(),
                )?;
                let source = Box::new(crate::vfs::Walk::new(lookup, true, false, None)?);
                let mounts = mounts.try_clone().map_err(filesystem_error)?;
                *state = State::Creating;
                drop(state);
                return Ok(Pending::MountContext(Box::new(Operation::Device {
                    context: Some(context),
                    mounts,
                    source,
                    kind,
                    read_only,
                })));
            }
            let request = mounts
                .start_prepare_tmpfs(fs::TmpfsOptions {
                    source: &parameters.source,
                    capacity: parameters.capacity,
                    mode: parameters.mode,
                    uid: parameters.uid,
                    gid: parameters.gid,
                })
                .map_err(filesystem_error)?;
            *state = State::Creating;
            drop(state);
            Ok(Pending::MountContext(Box::new(Operation::Create {
                request,
                context,
                read_only: read_only.unwrap_or(false),
                block: false,
            })))
        }
        RECONFIGURE => Err(EBUSY),
        _ => unreachable!(),
    }
}

fn set_parameter(
    process: &Process<'_>,
    parameters: &mut Parameters,
    key: usize,
    value: usize,
) -> Result<(), Errno> {
    let key = open::path_bytes(process, key)?;
    let value = open::path_bytes(process, value)?;
    if parameters.block_type.is_some() && key != b"source" {
        return Err(EINVAL);
    }
    match key.as_slice() {
        b"size" => parameters.capacity = mount::parse_capacity(&value)?,
        b"mode" => {
            parameters.mode = number(&value, 8)
                .filter(|mode| *mode <= 0o7777)
                .ok_or(EINVAL)? as u16;
        }
        b"uid" => parameters.uid = number(&value, 10).ok_or(EINVAL)?,
        b"gid" => parameters.gid = number(&value, 10).ok_or(EINVAL)?,
        b"source" if !value.is_empty() => parameters.source = value,
        _ => return Err(EINVAL),
    }
    Ok(())
}

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/fs/fsopen.c?h=v6.12.116
fn validate_configuration(
    descriptor: usize,
    command: u32,
    key: usize,
    value: usize,
    aux: usize,
) -> Result<(), Errno> {
    if (descriptor as i32) < 0 {
        return Err(EINVAL);
    }
    let number = aux as i32;
    let valid = match command {
        SET_FLAG => key != 0 && value == 0 && number == 0,
        SET_STRING => key != 0 && value != 0 && number == 0,
        SET_BINARY => key != 0 && value != 0 && (1..=1024 * 1024).contains(&number),
        SET_PATH | SET_PATH_EMPTY => key != 0 && value != 0 && (is_at_fdcwd(aux) || number >= 0),
        SET_FD => key != 0 && value == 0 && number >= 0,
        CREATE | CREATE_EXCL | RECONFIGURE => key == 0 && value == 0 && number == 0,
        _ => return Err(EOPNOTSUPP),
    };
    if valid { Ok(()) } else { Err(EINVAL) }
}

pub(super) fn read_only_flag(process: &Process<'_>, key: usize) -> Result<bool, Errno> {
    match open::path_bytes(process, key)?.as_slice() {
        b"ro" => Ok(true),
        b"rw" => Ok(false),
        _ => Err(EINVAL),
    }
}

fn prepare_device<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    mounts: &fs::MountControl<'a>,
    info: fs::Metadata,
    name: &[u8],
    kind: fs::BlockFsType,
    read_only: Option<bool>,
) -> Result<(fs::PendingDetachedMount<'a>, bool), Errno> {
    if info.mode & 0o170000 != 0o060000 {
        return Err(ENOTBLK);
    }
    let (major, minor) = crate::vfs::mount::device_parts(info.rdev);
    if major != crate::file::loop_device::MAJOR {
        return Err(EOPNOTSUPP);
    }
    let image = process.loops.mount(minor)?;
    let start = image.offset();
    let end = start.checked_add(image.capacity()).ok_or(EINVAL)?;
    let stats = image.statistics()?;
    // REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/fs/super.c?h=v6.12.116
    if read_only == Some(false) && image.read_only() {
        return Err(EACCES);
    }
    let read_only = read_only.unwrap_or_else(|| image.read_only());
    let (request, lifetime) = mounts
        .start_prepare_image(
            files,
            (image.file(), Some(&stats)),
            name,
            start..end,
            kind,
            read_only,
        )
        .map_err(filesystem_error)?;
    image.retain_until_closed(lifetime);
    Ok((request, read_only))
}

pub(super) fn number(bytes: &[u8], radix: u32) -> Option<u32> {
    if bytes.is_empty() {
        return None;
    }
    bytes.iter().try_fold(0u32, |value, byte| {
        let digit = char::from(*byte).to_digit(radix)?;
        value.checked_mul(radix)?.checked_add(digit)
    })
}

pub(super) fn fsmount(process: &mut Process<'_>, args: [usize; 6]) -> SyscallResult {
    mount::check_privileged(process)?;
    if args[1] & !CLOEXEC != 0 || args[2] & !(ATTR_RDONLY | ATTR_NOSYMFOLLOW) != 0 {
        return Err(EINVAL);
    }
    let context = object(process, args[0])?;
    let mut state = context.state.borrow_mut();
    let (volume, read_only, block) = match &*state {
        State::Prepared {
            volume,
            read_only,
            block,
        } => (Rc::clone(volume), *read_only, *block),
        State::Mount { .. } => return Err(EINVAL),
        _ => return Err(EBUSY),
    };
    if block && !read_only && args[2] & ATTR_RDONLY != 0 {
        return Err(EOPNOTSUPP);
    }
    let metadata = volume.root;
    let mount = State::Mount {
        volume,
        read_only: read_only || args[2] & ATTR_RDONLY != 0,
        no_symlink_follow: args[2] & ATTR_NOSYMFOLLOW != 0,
    };
    let fd = process
        .files
        .insert(descriptor(mount, Some(metadata), O_PATH, args[1] != 0), 0)
        .ok_or(EMFILE)?;
    *state = State::Consumed;
    Ok(fd)
}

pub(super) fn move_mount<'a>(process: &Process<'a>, args: [usize; 6]) -> Outcome<'a> {
    outcome((|| {
        mount::check_privileged(process)?;
        if args[4] & !(FROM_EMPTY_PATH | TO_SYMLINKS | TO_EMPTY_PATH) != 0 {
            return Err(EINVAL);
        }
        let source = open::path_bytes(process, args[1])?;
        if !source.is_empty() {
            return Err(EOPNOTSUPP);
        }
        if args[4] & FROM_EMPTY_PATH == 0 {
            return Err(ENOENT);
        }
        let mount = object(process, args[0])?;
        if !matches!(*mount.state.borrow(), State::Mount { .. }) {
            return Err(EINVAL);
        }
        let name = open::path_bytes(process, args[3])?;
        if name.is_empty() {
            if args[4] & TO_EMPTY_PATH == 0 {
                return Err(ENOENT);
            }
            let directory = destination_directory(process, args[2])?;
            let request = directory.start_path().map_err(filesystem_error)?;
            return Ok(Pending::MountContext(Box::new(Operation::DirectoryPath {
                mount,
                directory,
                request,
            })));
        }
        let lookup = crate::vfs::Lookup::from_name(process, args[2], name)?;
        let target = crate::vfs::Walk::new(lookup, args[4] & TO_SYMLINKS != 0, false, None)?;
        Ok(Pending::MountContext(Box::new(Operation::Resolve {
            mount,
            target: Box::new(target),
        })))
    })())
}

fn destination_directory<'a>(
    process: &Process<'a>,
    raw: usize,
) -> Result<fs::Directory<'a>, Errno> {
    let description = if is_at_fdcwd(raw) {
        process.cwd.as_deref().ok_or(EPERM)?
    } else {
        process
            .files
            .get(fd(raw)?)
            .ok_or(EBADF)?
            .description
            .as_ref()
    };
    match description {
        OpenFileDescription::Directory { session, .. } => Ok(session.retain()),
        OpenFileDescription::VirtualDirectory { .. } => Err(EPERM),
        _ => Err(ENOTDIR),
    }
}

fn attach(
    mount: &MountObject<'_>,
    path: &[u8],
    identity: (u64, u64),
) -> Result<fs::client::Pending<()>, Errno> {
    let state = mount.state.borrow();
    let State::Mount {
        volume,
        read_only,
        no_symlink_follow,
    } = &*state
    else {
        unreachable!()
    };
    volume
        .start_attach(path, identity, *read_only, *no_symlink_follow)
        .map_err(filesystem_error)
}
