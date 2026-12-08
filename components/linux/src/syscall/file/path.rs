// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux working directory, links, and naming operations.

use alloc::{rc::Rc, vec::Vec};
use core::cell::{Cell, RefCell};
use runtime::ipc::{READABLE, WaitItem};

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
    notification: Option<alloc::boxed::Box<super::inotify::Mutation>>,
}

enum Request<'a> {
    Mutation(fs::client::PendingOp),
    Unlink {
        request: fs::client::PendingUnlink,
        name: Vec<u8>,
    },
    Rename {
        request: fs::client::PendingRename,
        from: Vec<u8>,
        to: Vec<u8>,
    },
    ChangeDirectory(fs::client::PendingNode<'a>),
    CheckChangeDirectory {
        request: fs::client::PendingMetadata,
        anchor: Rc<OpenFileDescription<'a>>,
    },
    ReadLink {
        request: fs::client::PendingBytes,
        address: usize,
        length: usize,
        empty_path: bool,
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
            read_local_link(process, files, args, paths)
        }
        abi::READLINKAT => outcome(start(process, files, number, args, paths)),
        abi::CHDIR
        | abi::MKNODAT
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
    if length as i32 <= 0 {
        return Err(EINVAL);
    }
    if crate::syscall::is_at_fdcwd(directory) {
        return Err(abi::ENOENT);
    }
    let anchor = Rc::clone(&process.files.get(fd(directory)?).ok_or(EBADF)?.description);
    if let OpenFileDescription::VirtualFile { data, metadata, .. } = anchor.as_ref() {
        if metadata.mode & 0o170000 != 0o120000 || !anchor.path_only() {
            return Err(abi::ENOENT);
        }
        let data = data.borrow();
        let count = data.len().min(length);
        process
            .address_space
            .write(address, &data[..count])
            .map_err(|_| EFAULT)?;
        return Ok(Pending::Completed(Ok(count)));
    }
    let OpenFileDescription::Regular { file, .. } = anchor.as_ref() else {
        return Err(abi::ENOENT);
    };
    if !anchor.path_only() {
        return Err(abi::ENOENT);
    }
    Ok(Pending::Path(PathOperation {
        request: Request::ReadLink {
            request: file.start_read_link().map_err(filesystem_error)?,
            address,
            length,
            empty_path: true,
        },
        _anchors: alloc::vec![anchor],
        notification: None,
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
                    notification: None,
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
    if matches!(number, abi::MKNODAT | abi::MKDIRAT | abi::SYMLINKAT) && resolved.info.is_some() {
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
            process.cwd = Some(
                Descriptor::local_directory(resolved.path, info.inode, 0, false, None).description,
            );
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
    if number == abi::MKNODAT {
        return make_node(process, files, resolved, args[2] as u16, args[3] as u32);
    }
    let notification = super::inotify::Mutation::prepare(process, files, number, &resolved.path)
        .map(alloc::boxed::Box::new);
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
        let (request, anchor) = pair(
            process,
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
            request,
            _anchors: anchors,
            notification: None,
        }));
    }
    let request = build_request(process, files, number, args, &lookup)?;
    anchors.extend(lookup.anchor);
    Ok(Pending::Path(PathOperation {
        request,
        _anchors: anchors,
        notification,
    }))
}

fn make_node<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    resolved: crate::vfs::Resolved<'a>,
    mode: u16,
    rdev: u32,
) -> Result<Pending<'a>, Errno> {
    if resolved.raw_name.ends_with(b"/") {
        return Err(abi::ENOENT);
    }
    let mode = mode & !process.umask;
    let path = resolved.lookup.name;
    let request = make_node_request(process, files, &path, mode, rdev)?;
    Ok(Pending::Path(PathOperation {
        request,
        _anchors: Vec::new(),
        notification: None,
    }))
}

fn make_node_request<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    path: &[u8],
    mode: u16,
    rdev: u32,
) -> Result<Request<'a>, Errno> {
    match mode & 0o170000 {
        0o020000 | 0o060000 if process.credentials.euid != 0 => return Err(abi::EPERM),
        _ => {}
    }
    files
        .start_make_node_at(None, path, mode, rdev, open::creation_owner(process))
        .map(Request::Mutation)
        .map_err(filesystem_error)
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
                .start_mkdir_with_owner(
                    lookup.directory(),
                    &lookup.name,
                    args[2] as u16 & 0o1777 & !process.umask,
                    Some(open::creation_owner(process)),
                )
                .map_err(filesystem_error)?,
        ),
        abi::UNLINKAT => {
            if args[2] as u32 & !0x200 != 0 {
                return Err(EINVAL);
            }
            Request::Unlink {
                request: files
                    .start_observed_unlink(
                        lookup.directory(),
                        &lookup.name,
                        args[2] & 0x200 != 0,
                        mutation_owner(process),
                    )
                    .map_err(filesystem_error)?,
                name: basename(&lookup.name),
            }
        }
        abi::READLINKAT => read_link(files, lookup, args[2], args[3])?,
        abi::SYMLINKAT => {
            let target = open::path_bytes(process, args[0])?;
            if target.is_empty() {
                return Err(abi::ENOENT);
            }
            Request::Mutation(
                files
                    .start_symlink_as(
                        &target,
                        lookup.directory(),
                        &lookup.name,
                        mutation_owner(process),
                    )
                    .map_err(filesystem_error)?,
            )
        }
        _ => unreachable!(),
    })
}

fn read_local_link<'a>(
    process: &Process<'_>,
    files: &fs::Client<'a>,
    args: [usize; 6],
    paths: &mut super::resolve::Prepared<'a>,
) -> Outcome<'a> {
    let result = (|| {
        let resolved = paths.take()?;
        let [_, _, address, length, ..] = args;
        if length as isize <= 0 {
            return Err(EINVAL);
        }
        if crate::vfs::procfs::fd_path(&resolved.path).is_some_and(|(_, fd)| fd.is_some()) {
            let fd = crate::vfs::procfs::descriptor(process, &resolved.path)?;
            if let Some(directory) = fd.directory {
                return files
                    .start_directory_path(&directory)
                    .map(|request| {
                        outcome(Ok(Pending::Path(PathOperation {
                            request: Request::ReadLink {
                                request,
                                address,
                                length,
                                empty_path: false,
                            },
                            _anchors: Vec::new(),
                            notification: None,
                        })))
                    })
                    .map_err(filesystem_error);
            }
        }
        let target = crate::vfs::local::link(process, &resolved.path).ok_or(EINVAL)?;
        let count = target.len().min(length);
        process
            .address_space
            .write(address, &target[..count])
            .map_err(|_| EFAULT)?;
        Ok(Outcome::Complete(Ok(count)))
    })();
    result.unwrap_or_else(|error| Outcome::Complete(Err(error)))
}

fn getcwd<'a>(process: &Process<'a>, address: usize, length: usize) -> Outcome<'a> {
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
                    notification: None,
                })
            })
            .map_err(filesystem_error),
    )
}

impl<'a> PathOperation<'a> {
    pub fn wait(&self) -> Option<WaitItem<'_>> {
        let call = match &self.request {
            Request::CheckChangeDirectory { request, .. } => request.call(),
            Request::Mutation(request) => Some(request.call()),
            Request::Unlink { request, .. } => Some(request.call()),
            Request::Rename { request, .. } => Some(request.call()),
            Request::ChangeDirectory(request) => return request.wait_item(),
            Request::ReadLink { request, .. } | Request::GetCwd { request, .. } => {
                Some(request.call())
            }
        };
        call.map(|call| WaitItem::new(call, READABLE))
    }

    pub fn poll(&mut self, process: &mut Process<'a>) -> Option<SyscallResult> {
        Some(match &mut self.request {
            Request::Mutation(request) => completion(request.try_complete())?
                .map(|()| {
                    if let Some(notification) = self.notification.take() {
                        notification.notify(process);
                    }
                    0
                })
                .map_err(filesystem_error),
            Request::Unlink { request, name } => completion(request.try_complete())?
                .map(|report| {
                    super::inotify::unlinked(process, report, name);
                    0
                })
                .map_err(filesystem_error),
            Request::Rename { request, from, to } => completion(request.try_complete())?
                .map(|report| {
                    if let Some(report) = report {
                        super::inotify::rename(process, report, from, to);
                    }
                    0
                })
                .map_err(filesystem_error),
            Request::ChangeDirectory(request) => match completion(request.try_complete())? {
                Ok(fs::client::OpenedNode::Directory(session)) => {
                    process.cwd = Some(
                        directory_descriptor(session, None, 0, false, &process.namespace)
                            .description,
                    );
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
                empty_path,
            } => match completion(request.try_complete())? {
                Ok(bytes) => {
                    let count = bytes.len().min(*length);
                    process
                        .address_space
                        .write(*address, &bytes[..count])
                        .map(|()| count)
                        .map_err(|_| EFAULT)
                }
                Err(fs::Error::InvalidRequest) if *empty_path => Err(abi::ENOENT),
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

pub(crate) fn directory_descriptor<'a>(
    session: fs::Directory<'a>,
    path: Option<Rc<Vec<u8>>>,
    flags: u32,
    close_on_exec: bool,
    namespace: &Rc<crate::process::namespace::PidNamespace>,
) -> Descriptor<'a> {
    Descriptor {
        node: None,
        description: Rc::new(OpenFileDescription::Directory {
            entries: RefCell::new(None),
            _lifetime: crate::file::inotify::Lifetime::new(namespace, session.inode_identity()),
            session,
            path,
            lock: crate::file::flock::Owner::default(),
            flags: Rc::new(Cell::new(flags)),
            offset: Rc::default(),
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
    process: &Process<'_>,
    files: &fs::Client<'a>,
    number: usize,
    args: [usize; 6],
    (lookup, source_raw, source_info): (&Lookup<'a>, &[u8], Option<fs::Metadata>),
    paths: &mut super::resolve::Prepared<'a>,
) -> Result<(Request<'a>, Option<Rc<OpenFileDescription<'a>>>), Errno> {
    let flags = if number == abi::RENAMEAT {
        0
    } else {
        args[4] as u32
    };
    if flags & !(if number == abi::LINKAT { 0x400 } else { 0 }) != 0 {
        return Err(EOPNOTSUPP);
    }
    if number == abi::LINKAT && source_info.is_some_and(|info| info.mode & 0o170000 == 0o040000) {
        return Err(abi::EPERM);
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
    let owner = mutation_owner(process);
    let request = if number != abi::LINKAT && process.namespace.inotify.active() {
        Request::Rename {
            request: files
                .start_observed_rename(source_path, target_path, owner)
                .map_err(filesystem_error)?,
            from: basename(source_raw),
            to: basename(&resolved.raw_name),
        }
    } else {
        Request::Mutation(
            files
                .start_link_as(
                    source_path,
                    target_path,
                    (number == abi::LINKAT).then_some(flags & 0x400 != 0),
                    owner,
                )
                .map_err(filesystem_error)?,
        )
    };
    Ok((request, target.anchor))
}

fn basename(path: &[u8]) -> Vec<u8> {
    path.rsplit(|byte| *byte == b'/')
        .find(|part| !part.is_empty())
        .expect("validated rename entry")
        .to_vec()
}

fn mutation_owner<'a>(process: &'a Process<'_>) -> Option<fs::CreateOwner<'a>> {
    (process.credentials.euid != 0).then(|| open::creation_owner(process))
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
        empty_path: false,
    })
}
