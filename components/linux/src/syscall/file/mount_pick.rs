// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux reconfiguration contexts for mounted tmpfs roots.

use super::mount_context::{CREATE, CREATE_EXCL, RECONFIGURE, SET_FLAG, SET_STRING};
use super::{Pending, completion, fd, filesystem_error, mount, mount_context, open, outcome};
use crate::file::mount_object::{MountObject, Picked, State};
use crate::{
    Services,
    file::OpenFileDescription,
    process::Process,
    syscall::{Outcome, abi::*, is_at_fdcwd},
    vfs::{Lookup, Walk},
};
use alloc::{boxed::Box, rc::Rc};
use runtime::ipc::{READABLE, WaitItem};

const CLOEXEC: u32 = 1;
const SYMLINK_NOFOLLOW: u32 = 2;
const NO_AUTOMOUNT: u32 = 4;
const EMPTY_PATH: u32 = 8;

pub(in crate::syscall) enum Operation<'a> {
    Resolve {
        walk: Box<Walk<'a>>,
        mounts: fs::MountControl<'a>,
        cloexec: bool,
    },
    Open {
        request: fs::client::PendingNode<'a>,
        identity: (u64, u64),
        mounts: fs::MountControl<'a>,
        cloexec: bool,
    },
    Validate {
        request: fs::client::Pending<()>,
        directory: fs::Directory<'a>,
        cloexec: bool,
    },
    Reconfigure {
        request: fs::client::Pending<()>,
        context: Rc<MountObject<'a>>,
        directory: Option<fs::Directory<'a>>,
    },
}

pub(super) fn start<'a>(
    process: &Process<'a>,
    services: &Services<'a>,
    args: [usize; 6],
) -> Outcome<'a> {
    outcome((|| {
        mount::check_privileged(process)?;
        let flags = args[2] as u32;
        if flags & !(CLOEXEC | SYMLINK_NOFOLLOW | NO_AUTOMOUNT | EMPTY_PATH) != 0 {
            return Err(EINVAL);
        }
        let mut name = open::path_bytes(process, args[1])?;
        let cloexec = flags & CLOEXEC != 0;
        let mounts = services.mounts.as_ref().ok_or(EOPNOTSUPP)?;
        if name.is_empty() {
            if flags & EMPTY_PATH == 0 {
                return Err(ENOENT);
            }
            let anchor = if is_at_fdcwd(args[0]) {
                process.cwd.as_deref()
            } else {
                Some(
                    process
                        .files
                        .get(fd(args[0])?)
                        .ok_or(EBADF)?
                        .description
                        .as_ref(),
                )
            };
            if let Some(anchor) = anchor {
                let OpenFileDescription::Directory { session, .. } = anchor else {
                    return Err(EINVAL);
                };
                return validate(mounts, session.retain(), cloexec).map(pending);
            }
            name.push(b'/');
        }
        let walk = Walk::new(
            Lookup::from_name(process, args[0], name)?,
            flags & SYMLINK_NOFOLLOW == 0,
            false,
            None,
        )?;
        Ok(pending(Operation::Resolve {
            walk: Box::new(walk),
            mounts: mounts.try_clone().map_err(filesystem_error)?,
            cloexec,
        }))
    })())
}

fn validate<'a>(
    mounts: &fs::MountControl<'a>,
    directory: fs::Directory<'a>,
    cloexec: bool,
) -> Result<Operation<'a>, Errno> {
    let request = mounts
        .start_reconfigure_mount(directory.inode_identity(), None, None)
        .map_err(filesystem_error)?;
    Ok(Operation::Validate {
        request,
        directory,
        cloexec,
    })
}

fn pending(operation: Operation<'_>) -> Pending<'_> {
    Pending::MountContext(Box::new(mount_context::Operation::Pick(Box::new(
        operation,
    ))))
}

pub(super) fn configure<'a>(
    process: &Process<'a>,
    services: &Services<'a>,
    context: Rc<MountObject<'a>>,
    command: u32,
    key: usize,
    value: usize,
) -> Result<Pending<'a>, Errno> {
    let mut state = context.state.borrow_mut();
    let State::Picked(picked) = &mut *state else {
        return Err(EBUSY);
    };
    match command {
        SET_FLAG => picked.read_only = Some(mount_context::read_only_flag(process, key)?),
        SET_STRING => {
            let key = open::path_bytes(process, key)?;
            let value = open::path_bytes(process, value)?;
            match key.as_slice() {
                b"size" => picked.capacity = Some(mount::parse_capacity(&value)?),
                // Linux parses tmpfs root ownership and mode here but applies them only at creation.
                b"mode" if mount_context::number(&value, 8).is_some_and(|mode| mode <= 0o7777) => {}
                b"uid" | b"gid" if mount_context::number(&value, 10).is_some() => {}
                // tmpfs has no persistent writeback to perform on each write.
                b"sync" if matches!(value.as_slice(), b"true" | b"false") => {}
                _ => return Err(EINVAL),
            }
        }
        RECONFIGURE => {
            let mounts = services.mounts.as_ref().ok_or(EOPNOTSUPP)?;
            let request = mounts
                .start_reconfigure_mount(
                    picked.directory.inode_identity(),
                    picked.capacity,
                    picked.read_only,
                )
                .map_err(filesystem_error)?;
            let directory = picked.directory.retain();
            *state = State::Reconfiguring;
            drop(state);
            return Ok(pending(Operation::Reconfigure {
                request,
                context,
                directory: Some(directory),
            }));
        }
        CREATE | CREATE_EXCL => return Err(EBUSY),
        _ => unreachable!(),
    }
    Ok(Pending::Completed(Ok(0)))
}

impl<'a> Operation<'a> {
    pub fn wait(&self) -> Option<WaitItem<'_>> {
        let call = match self {
            Self::Resolve { walk, .. } => return walk.wait(),
            Self::Open { request, .. } => return request.wait_item(),
            Self::Validate { request, .. } | Self::Reconfigure { request, .. } => request.call(),
        };
        Some(WaitItem::new(call, READABLE))
    }

    pub fn poll(
        &mut self,
        process: &mut Process<'a>,
        files: &fs::Client<'a>,
        services: &Services<'_>,
    ) -> Option<SyscallResult> {
        let result = match self {
            Self::Resolve {
                walk,
                mounts,
                cloexec,
            } => walk.poll(process, files, services)?.and_then(|resolved| {
                let info = resolved.info.ok_or(ENOENT)?;
                if resolved.local || info.mode & 0o170000 != 0o040000 {
                    return Err(EINVAL);
                }
                let request = files
                    .start_open_at(
                        None,
                        &resolved.path,
                        fs::OpenOptions {
                            path_only: true,
                            write: false,
                            create: false,
                            exclusive: false,
                            truncate: false,
                            permissions: 0,
                        },
                        false,
                        true,
                    )
                    .map_err(filesystem_error)?;
                Ok(Self::Open {
                    request,
                    identity: (info.device, info.inode),
                    mounts: mounts.try_clone().map_err(filesystem_error)?,
                    cloexec: *cloexec,
                })
            }),
            Self::Open {
                request,
                mounts,
                identity,
                cloexec,
            } => completion(request.try_complete())?
                .map_err(filesystem_error)
                .and_then(|node| match node {
                    fs::client::OpenedNode::Directory(directory)
                        if directory.inode_identity() == *identity =>
                    {
                        validate(mounts, directory, *cloexec)
                    }
                    _ => Err(EAGAIN),
                }),
            Self::Validate {
                request,
                directory,
                cloexec,
            } => {
                return Some(
                    completion(request.try_complete())?
                        .map_err(filesystem_error)
                        .and_then(|()| {
                            let state = State::Picked(Picked {
                                directory: directory.retain(),
                                capacity: None,
                                read_only: None,
                            });
                            process
                                .files
                                .insert(mount_context::descriptor(state, None, 2, *cloexec), 0)
                                .ok_or(EMFILE)
                        }),
                );
            }
            Self::Reconfigure {
                request,
                context,
                directory,
            } => {
                let result = completion(request.try_complete())?.map_err(filesystem_error);
                *context.state.borrow_mut() = match result {
                    Ok(()) => State::Picked(Picked {
                        directory: directory.take().unwrap(),
                        capacity: None,
                        read_only: None,
                    }),
                    Err(_) => State::PickFailed {
                        _directory: directory.take().unwrap(),
                    },
                };
                return Some(result.map(|()| 0));
            }
        };
        match result {
            Ok(next) => {
                *self = next;
                None
            }
            Err(error) => Some(Err(error)),
        }
    }
}

impl Drop for Operation<'_> {
    fn drop(&mut self) {
        if let Self::Reconfigure {
            context, directory, ..
        } = self
            && matches!(*context.state.borrow(), State::Reconfiguring)
        {
            *context.state.borrow_mut() = State::PickFailed {
                _directory: directory.take().unwrap(),
            };
        }
    }
}
