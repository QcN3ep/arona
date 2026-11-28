// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux working directory, links, and naming operations.

use alloc::{rc::Rc, vec::Vec};
use core::cell::{Cell, RefCell};
use runtime::{Call, Handle};

use super::super::{
    Outcome,
    abi::{self, EBADF, EFAULT, EINVAL, ENOTDIR, EOPNOTSUPP, ERANGE, Errno, SyscallResult},
};
use super::{Pending, completion, fd, filesystem_error, open, outcome};
use crate::{
    file::{Descriptor, OpenFileDescription},
    process::Process,
};

pub(crate) use crate::vfs::Lookup;

pub(in crate::syscall) struct PathOperation<'a> {
    request: Request<'a>,
    _anchors: Vec<Rc<OpenFileDescription<'a>>>,
}

enum Request<'a> {
    Mutation(fs::client::PendingOp),
    ChangeDirectory(fs::client::PendingNode<'a>),
    CheckChangeDirectory {
        request: fs::client::PendingMetadata,
        anchor: Rc<OpenFileDescription<'a>>,
    },
    ReadLink {
        request: fs::client::PendingBytes,
        address: usize,
        length: usize,
    },
    GetCwd {
        request: fs::client::PendingBytes,
        address: usize,
        length: usize,
    },
}

pub(super) fn dispatch<'a>(
    process: &mut Process<'a>,
    files: &fs::Client<'a>,
    services: &crate::Services<'_>,
    number: usize,
    args: [usize; 6],
    paths: &mut super::resolve::Prepared<'a>,
) -> Option<Outcome<'a>> {
    Some(match number {
        abi::FCHDIR => fchdir(process, services, args[0]),
        abi::GETCWD => getcwd(process, args[0], args[1]),
        abi::READLINKAT if paths.first().is_some_and(|resolved| resolved.local) => {
            Outcome::Complete((|| {
                let resolved = paths.take()?;
                let target = crate::vfs::local::link(process, &resolved.path).ok_or(EINVAL)?;
                if args[3] as isize <= 0 {
                    return Err(EINVAL);
                }
                let count = target.len().min(args[3]);
                process
                    .address_space
                    .write(args[2], &target[..count])
                    .map_err(|_| EFAULT)?;
                Ok(count)
            })())
        }
        abi::READLINKAT => outcome(start(process, files, number, args, paths)),
        abi::CHDIR
        | abi::MKDIRAT
        | abi::UNLINKAT
        | abi::SYMLINKAT
        | abi::LINKAT
        | abi::RENAMEAT
        | abi::RENAMEAT2 => outcome(start(process, files, number, args, paths)),
        _ => return None,
    })
}

fn read_link_fd<'a>(
    process: &Process<'a>,
    directory: usize,
    address: usize,
    length: usize,
) -> Result<Pending<'a>, Errno> {
    if length == 0 {
        return Err(EINVAL);
    }
    let anchor = Rc::clone(&process.files.get(fd(directory)?).ok_or(EBADF)?.description);
    if let OpenFileDescription::VirtualFile { data, metadata, .. } = anchor.as_ref() {
        if metadata.mode & 0o170000 != 0o120000 || !anchor.path_only() {
            return Err(EINVAL);
        }
        let count = data.len().min(length);
        process
            .address_space
            .write(address, &data[..count])
            .map_err(|_| EFAULT)?;
        return Ok(Pending::Completed(Ok(count)));
    }
    let OpenFileDescription::Regular { file, .. } = anchor.as_ref() else {
        return Err(EINVAL);
    };
    if !anchor.path_only() {
        return Err(EINVAL);
    }
    Ok(Pending::Path(PathOperation {
        request: Request::ReadLink {
            request: file.start_read_link().map_err(filesystem_error)?,
            address,
            length,
        },
        _anchors: alloc::vec![anchor],
    }))
}

fn fchdir<'a>(
    process: &mut Process<'a>,
    services: &crate::Services<'_>,
    raw: usize,
) -> Outcome<'a> {
    let result = (|| {
        let anchor = Rc::clone(&process.files.get(fd(raw)?).ok_or(EBADF)?.description);
        match anchor.as_ref() {
            OpenFileDescription::VirtualDirectory { path, .. } => {
                let info = crate::vfs::local::metadata(process, services, path)?;
                super::access::permit(
                    &info,
                    super::access::X_OK,
                    &process.credentials.effective(),
                )?;
                process.cwd = Some(anchor);
                Ok(None)
            }
            OpenFileDescription::Directory { session, .. } => {
                if process.credentials.euid == 0 {
                    process.cwd = Some(anchor);
                    return Ok(None);
                }
                let request = session.start_metadata().map_err(filesystem_error)?;
                Ok(Some(Pending::Path(PathOperation {
                    request: Request::CheckChangeDirectory {
                        request,
                        anchor: Rc::clone(&anchor),
                    },
                    _anchors: alloc::vec![anchor],
                })))
            }
            _ => Err(ENOTDIR),
        }
    })();
    match result {
        Ok(None) => Outcome::Complete(Ok(0)),
        Ok(Some(pending)) => outcome(Ok(pending)),
        Err(error) => Outcome::Complete(Err(error)),
    }
}

fn check_chdir(process: &Process<'_>, info: Option<fs::Metadata>) -> Result<fs::Metadata, Errno> {
    let info = info.ok_or(abi::ENOENT)?;
    if info.mode & 0o170000 != 0o040000 {
        return Err(ENOTDIR);
    }
    super::access::permit(&info, super::access::X_OK, &process.credentials.effective())?;
    Ok(info)
}

fn start<'a>(
    process: &mut Process<'a>,
    files: &fs::Client<'a>,
    number: usize,
    args: [usize; 6],
    paths: &mut super::resolve::Prepared<'a>,
) -> Result<Pending<'a>, Errno> {
    let (directory, name) = match number {
        abi::CHDIR => (crate::syscall::AT_FDCWD, args[0]),
        abi::SYMLINKAT => (args[1], args[2]),
        _ => (args[0], args[1]),
    };
    if number == abi::READLINKAT && open::path_bytes(process, name)?.is_empty() {
        return read_link_fd(process, directory, args[2], args[3]);
    }
    let resolved = paths.take()?;
    if resolved.removed {
        return Ok(Pending::Completed(Ok(0)));
    }
    if matches!(number, abi::MKDIRAT | abi::SYMLINKAT) && resolved.info.is_some() {
        return Err(abi::EEXIST);
    }
    if matches!(number, abi::UNLINKAT | abi::RENAMEAT | abi::RENAMEAT2)
        && crate::vfs::mount::MOUNTS
            .iter()
            .any(|mount| mount.path == resolved.path)
    {
        return Err(abi::EBUSY);
    }
    if resolved.local {
        if number == abi::CHDIR {
            let info = check_chdir(process, resolved.info)?;
            process.cwd =
                Some(Descriptor::local_directory(resolved.path, info.inode, 0, false).description);
            return Ok(Pending::Completed(Ok(0)));
        }
        if number == abi::UNLINKAT
            && let Some(result) =
                crate::syscall::mqueue::unlink_path(process, &resolved.path, args[2])
        {
            return result.map(|value| Pending::Completed(Ok(value)));
        }
        return Err(if number == abi::LINKAT {
            abi::EXDEV
        } else {
            abi::EROFS
        });
    }
    if number == abi::CHDIR {
        check_chdir(process, resolved.info)?;
    }
    let lookup = resolved.lookup;
    let raw_name = resolved.raw_name;
    let source_info = resolved.info;
    if number == abi::UNLINKAT {
        check_remove(&raw_name, args[2])?;
        if raw_name.ends_with(b"/")
            && source_info.is_none_or(|info| info.mode & 0o170000 != 0o040000)
        {
            return Err(ENOTDIR);
        }
    }
    let mut anchors = Vec::new();
    if matches!(number, abi::RENAMEAT | abi::RENAMEAT2 | abi::LINKAT) {
        let (pending, anchor) = pair(
            files,
            number,
            args,
            (&lookup, &raw_name, source_info),
            paths,
        )?;
        let mut anchors = alloc::vec![lookup.anchor]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        anchors.extend(anchor);
        return Ok(Pending::Path(PathOperation {
            request: Request::Mutation(pending),
            _anchors: anchors,
        }));
    }
    let request = build_request(process, files, number, args, &lookup)?;
    anchors.extend(lookup.anchor);
    Ok(Pending::Path(PathOperation {
        request,
        _anchors: anchors,
    }))
}

fn build_request<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    number: usize,
    args: [usize; 6],
    lookup: &Lookup<'a>,
) -> Result<Request<'a>, Errno> {
    Ok(match number {
        abi::CHDIR => Request::ChangeDirectory(
            files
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
                .map_err(filesystem_error)?,
        ),
        abi::MKDIRAT => Request::Mutation(
            files
                .start_mkdir_at(
                    lookup.directory(),
                    &lookup.name,
                    args[2] as u16 & 0o7777 & !process.umask,
                )
                .map_err(filesystem_error)?,
        ),
        abi::UNLINKAT => {
            if args[2] as u32 & !0x200 != 0 {
                return Err(EINVAL);
            }
            Request::Mutation(
                files
                    .start_unlink_at(lookup.directory(), &lookup.name, args[2] & 0x200 != 0)
                    .map_err(filesystem_error)?,
            )
        }
        abi::READLINKAT => read_link(files, lookup, args[2], args[3])?,
        abi::SYMLINKAT => {
            let target = open::path_bytes(process, args[0])?;
            if target.is_empty() {
                return Err(abi::ENOENT);
            }
            Request::Mutation(
                files
                    .start_symlink_at(&target, lookup.directory(), &lookup.name)
                    .map_err(filesystem_error)?,
            )
        }
        _ => unreachable!(),
    })
}

fn getcwd<'a>(process: &Process<'a>, address: usize, length: usize) -> Outcome<'a> {
    if length == 0 {
        return Outcome::Complete(Err(EINVAL));
    }
    let Some(anchor) = process.cwd.as_ref() else {
        return Outcome::Complete(write_cwd(process, address, length, b"/"));
    };
    if let OpenFileDescription::VirtualDirectory { path, .. } = anchor.as_ref() {
        return Outcome::Complete(write_cwd(process, address, length, path));
    }
    let OpenFileDescription::Directory { session, .. } = anchor.as_ref() else {
        unreachable!()
    };
    outcome(
        session
            .start_path()
            .map(|request| {
                Pending::Path(PathOperation {
                    request: Request::GetCwd {
                        request,
                        address,
                        length,
                    },
                    _anchors: alloc::vec![Rc::clone(anchor)],
                })
            })
            .map_err(filesystem_error),
    )
}

impl<'a> PathOperation<'a> {
    pub fn call(&self) -> Option<&Handle<Call>> {
        match &self.request {
            Request::CheckChangeDirectory { request, .. } => request.call(),
            Request::Mutation(request) => Some(request.call()),
            Request::ChangeDirectory(request) => Some(request.call()),
            Request::ReadLink { request, .. } | Request::GetCwd { request, .. } => {
                Some(request.call())
            }
        }
    }

    pub fn poll(&mut self, process: &mut Process<'a>) -> Option<SyscallResult> {
        Some(match &mut self.request {
            Request::Mutation(request) => completion(request.try_complete())?
                .map(|()| 0)
                .map_err(filesystem_error),
            Request::ChangeDirectory(request) => match completion(request.try_complete())? {
                Ok(fs::client::OpenedNode::Directory(session)) => {
                    process.cwd = Some(directory_descriptor(session, 0, false).description);
                    Ok(0)
                }
                Ok(fs::client::OpenedNode::File(_)) => Err(ENOTDIR),
                Err(error) => Err(filesystem_error(error)),
            },
            Request::CheckChangeDirectory { request, anchor } => {
                let metadata = match completion(request.try_complete())? {
                    Ok(metadata) => metadata,
                    Err(error) => return Some(Err(filesystem_error(error))),
                };
                match super::access::permit(
                    &metadata,
                    super::access::X_OK,
                    &process.credentials.effective(),
                ) {
                    Ok(value) => {
                        process.cwd = Some(Rc::clone(anchor));
                        Ok(value)
                    }
                    Err(error) => Err(error),
                }
            }
            Request::ReadLink {
                request,
                address,
                length,
            } => match completion(request.try_complete())? {
                Ok(bytes) => {
                    let count = bytes.len().min(*length);
                    process
                        .address_space
                        .write(*address, &bytes[..count])
                        .map(|()| count)
                        .map_err(|_| EFAULT)
                }
                Err(error) => Err(filesystem_error(error)),
            },
            Request::GetCwd {
                request,
                address,
                length,
            } => match completion(request.try_complete())? {
                Ok(bytes) => write_cwd(process, *address, *length, &bytes),
                Err(error) => Err(filesystem_error(error)),
            },
        })
    }
}

pub(crate) fn directory_descriptor(
    session: fs::Directory<'_>,
    flags: u32,
    close_on_exec: bool,
) -> Descriptor<'_> {
    Descriptor {
        node: None,
        description: Rc::new(OpenFileDescription::Directory {
            entries: RefCell::new(None),
            session,
            flags: Cell::new(flags),
            offset: Cell::new(0),
            busy: Cell::new(false),
        }),
        close_on_exec,
    }
}

fn write_cwd(process: &Process<'_>, address: usize, length: usize, name: &[u8]) -> SyscallResult {
    if length <= name.len() {
        return Err(ERANGE);
    }
    let mut bytes = name.to_vec();
    bytes.push(0);
    process
        .address_space
        .write(address, &bytes)
        .map_err(|_| EFAULT)?;
    Ok(bytes.len())
}

fn pair<'a>(
    files: &fs::Client<'a>,
    number: usize,
    args: [usize; 6],
    (lookup, source_raw, source_info): (&Lookup<'a>, &[u8], Option<fs::Metadata>),
    paths: &mut super::resolve::Prepared<'a>,
) -> Result<(fs::client::PendingOp, Option<Rc<OpenFileDescription<'a>>>), Errno> {
    let flags = if number == abi::RENAMEAT {
        0
    } else {
        args[4] as u32
    };
    if flags & !(if number == abi::LINKAT { 0x400 } else { 0 }) != 0 {
        return Err(EOPNOTSUPP);
    }
    let resolved = paths.take()?;
    if resolved.local {
        return Err(abi::EXDEV);
    }
    if number != abi::LINKAT {
        check_rename_entry(source_raw)?;
        check_rename_entry(&resolved.raw_name)?;
        let source_is_dir = source_info.is_some_and(|info| info.mode & 0o170000 == 0o040000);
        if source_raw.ends_with(b"/") && !source_is_dir {
            return Err(ENOTDIR);
        }
        if resolved.raw_name.ends_with(b"/")
            && resolved
                .info
                .map_or(!source_is_dir, |info| info.mode & 0o170000 != 0o040000)
        {
            return Err(ENOTDIR);
        }
    } else {
        check_rename_entry(&resolved.raw_name)?;
    }
    let target = resolved.lookup;
    let source_path = (lookup.directory(), lookup.name.as_slice());
    let target_path = (target.directory(), target.name.as_slice());
    let pending = if number == abi::LINKAT {
        files.start_hard_link_at(source_path, target_path, flags & 0x400 != 0)
    } else {
        files.start_rename_at(source_path, target_path)
    }
    .map_err(filesystem_error)?;
    Ok((pending, target.anchor))
}

fn check_rename_entry(name: &[u8]) -> Result<(), Errno> {
    match name
        .rsplit(|byte| *byte == b'/')
        .find(|part| !part.is_empty())
    {
        None => Err(abi::EBUSY),
        Some(b"." | b"..") => Err(EINVAL),
        Some(_) => Ok(()),
    }
}

pub(super) fn check_remove(name: &[u8], flags: usize) -> Result<(), Errno> {
    match name
        .rsplit(|byte| *byte == b'/')
        .find(|part| !part.is_empty())
    {
        Some(b".") if flags & 0x200 != 0 => return Err(EINVAL),
        Some(b"..") if flags & 0x200 != 0 => return Err(abi::ENOTEMPTY),
        Some(b"." | b"..") => return Err(abi::EISDIR),
        None => return Err(abi::EBUSY),
        _ => {}
    }
    Ok(())
}

fn read_link<'a>(
    files: &fs::Client<'a>,
    lookup: &Lookup<'_>,
    address: usize,
    length: usize,
) -> Result<Request<'a>, Errno> {
    if length as isize <= 0 {
        return Err(EINVAL);
    }
    Ok(Request::ReadLink {
        request: files
            .start_read_link_at(lookup.directory(), &lookup.name)
            .map_err(filesystem_error)?,
        address,
        length,
    })
}
