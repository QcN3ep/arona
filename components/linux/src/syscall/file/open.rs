// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux path and file open options.

use alloc::{rc::Rc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};
use fs::ReadAt;
use runtime::{Call, Handle};

use super::super::{
    Outcome,
    abi::{
        EBUSY, EFAULT, EINVAL, EIO, EISDIR, EMFILE, ENAMETOOLONG, ENOENT, ENOMEM, ENOTDIR,
        EOPNOTSUPP, EOVERFLOW, EROFS, Errno, SyscallResult,
    },
};
use super::{O_CLOEXEC, Pending, completion, filesystem_error, outcome};
use crate::{
    Services,
    elf::PAGE_SIZE,
    file::{
        Descriptor, O_APPEND, O_ASYNC, O_DSYNC, O_NONBLOCK, O_PATH, OpenFileDescription, Virtual,
        terminal::{Side, Terminal},
    },
    process::Process,
};

// REFERENCE: https://man7.org/linux/man-pages/man2/open.2.html
// REFERENCE: https://github.com/torvalds/linux/blob/master/include/uapi/asm-generic/fcntl.h
const O_CREAT: u32 = 0x40;
const O_EXCL: u32 = 0x80;
const O_TRUNC: u32 = 0x200;
const O_DIRECTORY: u32 = 0x10000;
const O_NOFOLLOW: u32 = 0x20000;
const O_SYNC_BIT: u32 = 0x100000;
const O_TMPFILE_BIT: u32 = 0x400000;
const O_TMPFILE: u32 = O_TMPFILE_BIT | O_DIRECTORY;
const PATH_MAX: usize = 4096;

static NEXT_TMPFILE_ID: AtomicU64 = AtomicU64::new(1);

pub(in crate::syscall) struct Open<'a> {
    phase: OpenPhase<'a>,
    flags: u32,
    path: Option<Rc<Vec<u8>>>,
    _directory: Option<Rc<OpenFileDescription<'a>>>,
}

enum OpenPhase<'a> {
    Opening {
        request: fs::client::PendingNode<'a>,
        temporary: Option<Vec<u8>>,
    },
    Unlinking {
        file: Option<fs::File<'a>>,
        request: fs::client::PendingOp,
    },
}

pub(in crate::syscall) fn openat<'a>(
    process: &mut Process<'a>,
    files: &fs::Client<'a>,
    services: &Services<'_>,
    flags: usize,
    mode: usize,
    paths: &mut super::resolve::Prepared<'a>,
) -> Outcome<'a> {
    let operation = (|| {
        let flags = validate_flags(flags)?;
        let mut resolved = paths.take()?;
        if is_tmpfile(flags) {
            return open_tmpfile(process, files, resolved, flags, mode);
        }
        if let Some(node) = resolved.opened.take() {
            return Ok(Outcome::Complete(install_opened(
                process,
                node,
                flags,
                Rc::new(resolved.path),
            )));
        }
        if !resolved.local
            && let Some(info) = resolved.info.as_ref()
        {
            check_existing(process, info, flags)?;
        }
        let lookup = resolved.lookup;
        let name = lookup.name.clone();
        if resolved.local
            && resolved.info.is_some()
            && flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL
        {
            return Err(super::super::abi::EEXIST);
        }
        if resolved.local
            && resolved
                .info
                .is_some_and(|info| info.mode & 0o170000 == 0o040000)
        {
            if flags & (3 | O_CREAT | O_TRUNC) != 0 {
                return Err(EISDIR);
            }
            let info = resolved.info.unwrap();
            check_access(process, &info, flags)?;
            return process
                .files
                .insert(
                    Descriptor::local_directory(
                        resolved.path,
                        info.inode,
                        flags & !O_CLOEXEC,
                        flags & O_CLOEXEC != 0,
                    ),
                    0,
                )
                .ok_or(EMFILE)
                .map(|fd| Outcome::Complete(Ok(fd)));
        }
        if resolved.local && flags & O_PATH != 0 {
            let info = resolved.info.ok_or(ENOENT)?;
            if flags & O_DIRECTORY != 0 {
                return Err(ENOTDIR);
            }
            let data = crate::vfs::local::link(process, &resolved.path).unwrap_or_default();
            return process
                .files
                .insert(
                    Descriptor::snapshot_node(
                        data,
                        info,
                        flags & !O_CLOEXEC,
                        flags & O_CLOEXEC != 0,
                    ),
                    0,
                )
                .ok_or(EMFILE)
                .map(|fd| Outcome::Complete(Ok(fd)));
        }
        if resolved.local
            && resolved
                .info
                .is_some_and(|info| info.mode & 0o170000 == 0o120000)
        {
            return Err(super::super::abi::ELOOP);
        }
        if resolved.local
            && let Some(info) = resolved.info.as_ref()
        {
            check_access(process, info, flags)?;
        }
        if name == b"/proc/mounts" {
            if flags & O_DIRECTORY != 0 {
                return Err(ENOTDIR);
            }
            if flags & (3 | O_CREAT | O_TRUNC) != 0 {
                return Err(EROFS);
            }
            let read = super::mounts::Read::new(files, resolved.info.ok_or(ENOENT)?.inode, flags)?;
            return Ok(outcome(Ok(Pending::MountTable(read))));
        }
        if name.starts_with(b"/proc/") || name.starts_with(b"/sys/") {
            return open_snapshot(process, services, &name, flags)
                .map(|fd| Outcome::Complete(Ok(fd)));
        }
        if let Some(result) = super::super::mqueue::open_path(process, &name, flags) {
            return match result {
                Ok(fd) => Ok(Outcome::Complete(Ok(fd))),
                Err(error) => Ok(Outcome::Complete(Err(error))),
            };
        }
        if name == b"/dev/tty" {
            return open_terminal(process, flags, false).map(|fd| Outcome::Complete(Ok(fd)));
        }
        if name == b"/dev/console" {
            return open_terminal(process, flags, true).map(|fd| Outcome::Complete(Ok(fd)));
        }
        if name == b"/dev/ptmx" {
            return open_pty(process, None, flags).map(|fd| Outcome::Complete(Ok(fd)));
        }
        if let Some(number) = pty_slave_number(&name) {
            return open_pty(process, Some(number), flags).map(|fd| Outcome::Complete(Ok(fd)));
        }
        match name.as_slice() {
            b"/dev/null" => {
                return open_virtual(process, flags, Virtual::Null)
                    .map(|fd| Outcome::Complete(Ok(fd)));
            }
            b"/dev/zero" => {
                return open_virtual(process, flags, Virtual::Zero)
                    .map(|fd| Outcome::Complete(Ok(fd)));
            }
            b"/dev/random" | b"/dev/urandom" => {
                return open_virtual(process, flags, Virtual::Random)
                    .map(|fd| Outcome::Complete(Ok(fd)));
            }
            b"/dev/rtc" | b"/dev/rtc0" | b"/dev/misc/rtc" => {
                return open_rtc(process, flags).map(|fd| Outcome::Complete(Ok(fd)));
            }
            _ => {}
        }
        if let Some(result) = crate::file::block::open(process, services, &name, flags) {
            return process
                .files
                .insert(result?, 0)
                .ok_or(EMFILE)
                .map(|fd| Outcome::Complete(Ok(fd)));
        }
        let path = Rc::new(resolved.path);
        let request = files
            .start_open_at(
                lookup.directory(),
                &lookup.name,
                fs::OpenOptions {
                    path_only: flags & O_PATH != 0,
                    write: flags & 3 != 0,
                    create: flags & O_CREAT != 0,
                    exclusive: flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL,
                    truncate: flags & O_TRUNC != 0,
                    permissions: mode as u16 & 0o7777 & !process.umask,
                },
                flags & O_NOFOLLOW == 0,
                flags & O_DIRECTORY != 0,
            )
            .map_err(filesystem_error)?;
        Ok(outcome(Ok(Pending::Open(Open {
            phase: OpenPhase::Opening {
                request,
                temporary: None,
            },
            flags,
            path: Some(path),
            _directory: lookup.anchor,
        }))))
    })();
    operation.unwrap_or_else(|error| Outcome::Complete(Err(error)))
}

fn check_access(process: &Process<'_>, info: &fs::Metadata, flags: u32) -> Result<(), Errno> {
    if flags & O_PATH != 0 {
        return Ok(());
    }
    let mut needed = match flags & 3 {
        0 => super::access::R_OK,
        1 => super::access::W_OK,
        _ => super::access::R_OK | super::access::W_OK,
    };
    if flags & O_TRUNC != 0 {
        needed |= super::access::W_OK;
    }
    super::access::permit(info, needed, &process.credentials.effective()).map(|_| ())
}

fn check_existing(process: &Process<'_>, info: &fs::Metadata, flags: u32) -> Result<(), Errno> {
    if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL {
        return Err(super::super::abi::EEXIST);
    }
    let kind = info.mode & 0o170000;
    if kind == 0o040000 && flags & (3 | O_CREAT | O_TRUNC) != 0 {
        return Err(EISDIR);
    }
    if kind == 0o120000 && flags & O_PATH == 0 {
        return Err(super::super::abi::ELOOP);
    }
    if kind != 0o040000 && flags & O_DIRECTORY != 0 {
        return Err(ENOTDIR);
    }
    check_access(process, info, flags)
}

/// Requests an anonymous temporary file in one directory. The name only
/// exists between creation and the unlink that follows the open.
fn open_tmpfile<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    resolved: crate::vfs::Resolved<'a>,
    flags: u32,
    mode: usize,
) -> Result<Outcome<'a>, Errno> {
    let info = resolved.info.ok_or(ENOENT)?;
    if info.mode & 0o170000 == 0o120000 {
        return Err(super::super::abi::ELOOP);
    }
    if info.mode & 0o170000 != 0o040000 {
        return Err(ENOTDIR);
    }
    if resolved.local {
        return Err(EOPNOTSUPP);
    }
    super::access::permit(
        &info,
        super::access::W_OK | super::access::X_OK,
        &process.credentials.effective(),
    )?;
    let temp_path = temporary_path(&resolved.path, process.pid)?;
    let request = files
        .start_open_at(
            None,
            &temp_path,
            fs::OpenOptions {
                path_only: false,
                write: true,
                create: true,
                exclusive: true,
                truncate: false,
                permissions: mode as u16 & 0o7777 & !process.umask,
            },
            false,
            false,
        )
        .map_err(filesystem_error)?;
    Ok(outcome(Ok(Pending::Open(Open {
        phase: OpenPhase::Opening {
            request,
            temporary: Some(temp_path),
        },
        flags,
        path: None,
        _directory: resolved.lookup.anchor,
    }))))
}

fn temporary_path(directory: &[u8], pid: usize) -> Result<Vec<u8>, Errno> {
    let id = NEXT_TMPFILE_ID.fetch_add(1, Ordering::Relaxed);
    let name = alloc::format!(".arona-tmp-{pid}-{id}");
    if name.len() > 255 {
        return Err(ENAMETOOLONG);
    }
    let mut path = Vec::with_capacity(directory.len() + 1 + name.len());
    path.extend_from_slice(directory);
    if path != b"/" {
        path.push(b'/');
    }
    path.extend_from_slice(name.as_bytes());
    if path.len() >= PATH_MAX {
        return Err(ENAMETOOLONG);
    }
    Ok(path)
}

pub(super) fn validate_flags(flags: usize) -> Result<u32, Errno> {
    let mut flags = flags as u32;
    // An O_PATH request resolves the node without opening it for I/O, so every other
    // flag — including the access mode — is ignored rather than rejected.
    if flags & O_PATH != 0 {
        flags &= O_PATH | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC;
    }
    if flags & O_SYNC_BIT != 0 {
        flags |= O_DSYNC;
    }
    let supported = 3
        | O_CREAT
        | O_EXCL
        | 0x100
        | O_TRUNC
        | O_APPEND
        | O_NONBLOCK
        | O_ASYNC
        | O_DSYNC
        | O_SYNC_BIT
        | 0x8000
        | 0x40000
        | 0x4000
        | O_DIRECTORY
        | O_NOFOLLOW
        | O_PATH
        | O_CLOEXEC
        | O_TMPFILE_BIT;
    if flags & !supported != 0 {
        return Err(EOPNOTSUPP);
    }
    if flags & O_TMPFILE_BIT != 0 && flags & O_DIRECTORY == 0 {
        return Err(EINVAL);
    }
    if is_tmpfile(flags) {
        let access = flags & 3;
        if (access != 1 && access != 2) || flags & O_CREAT != 0 {
            return Err(EINVAL);
        }
    }
    if flags & 3 == 3
        || (flags & O_TMPFILE != O_TMPFILE
            && flags & (O_CREAT | O_DIRECTORY) == O_CREAT | O_DIRECTORY)
    {
        return Err(EINVAL);
    }
    Ok(flags)
}

pub(super) fn is_tmpfile(flags: u32) -> bool {
    flags & O_TMPFILE == O_TMPFILE
}

pub(super) fn resolve_action(
    flags: u32,
    mode: usize,
    umask: u16,
) -> Option<fs::client::ResolveAction> {
    Some(fs::client::ResolveAction::Open {
        options: fs::OpenOptions {
            path_only: flags & O_PATH != 0,
            write: flags & 3 != 0,
            create: flags & O_CREAT != 0,
            exclusive: flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL,
            truncate: flags & O_TRUNC != 0,
            permissions: mode as u16 & 0o7777 & !umask,
        },
        directory: flags & O_DIRECTORY != 0,
    })
}

fn open_snapshot(
    process: &mut Process<'_>,
    services: &Services<'_>,
    name: &[u8],
    flags: u32,
) -> Result<usize, Errno> {
    let Some(file) = crate::vfs::procfs::resolve(process, name) else {
        return Err(ENOENT);
    };
    if flags & O_DIRECTORY != 0 {
        return Err(ENOTDIR);
    }
    if flags & (3 | O_CREAT | O_TRUNC) != 0 {
        return Err(EROFS);
    }
    let data = file.content(process, services)?;
    process
        .files
        .insert(
            Descriptor::snapshot(
                data,
                file.inode(process.pid),
                status_flags(flags, O_NONBLOCK | O_APPEND),
                flags & O_CLOEXEC != 0,
            ),
            0,
        )
        .ok_or(EMFILE)
}

fn open_virtual(process: &mut Process<'_>, flags: u32, kind: Virtual) -> Result<usize, Errno> {
    if flags & O_DIRECTORY != 0 {
        return Err(ENOTDIR);
    }
    process
        .files
        .insert(
            Descriptor::virtual_file(
                kind,
                status_flags(flags, 3 | O_NONBLOCK | O_ASYNC),
                flags & O_CLOEXEC != 0,
            ),
            0,
        )
        .ok_or(EMFILE)
}

fn open_rtc(process: &mut Process<'_>, flags: u32) -> Result<usize, Errno> {
    if flags & O_DIRECTORY != 0 {
        return Err(ENOTDIR);
    }
    process
        .files
        .insert(
            Descriptor::rtc(flags & (3 | O_NONBLOCK | O_ASYNC), flags & O_CLOEXEC != 0),
            0,
        )
        .ok_or(EMFILE)
}

fn open_terminal(process: &mut Process<'_>, flags: u32, console: bool) -> Result<usize, Errno> {
    if flags & O_DIRECTORY != 0 {
        return Err(ENOTDIR);
    }
    let terminal = if console {
        process
            .namespace
            .controlling_terminal(process.pid)
            .unwrap_or_else(|_| Rc::clone(&process.terminal))
    } else {
        process.namespace.controlling_terminal(process.pid)?
    };
    if terminal.exclusive() {
        return Err(EBUSY);
    }
    process
        .files
        .insert(
            Descriptor::terminal(
                terminal,
                status_flags(flags, 3 | O_NONBLOCK | O_ASYNC),
                flags & O_CLOEXEC != 0,
            ),
            0,
        )
        .ok_or(EMFILE)
}

fn open_pty(process: &mut Process<'_>, slave: Option<u32>, flags: u32) -> Result<usize, Errno> {
    if flags & O_DIRECTORY != 0 {
        return Err(ENOTDIR);
    }
    let terminal = match slave {
        Some(number) => {
            let pair = process.namespace.ptys.slave(number).ok_or(ENOENT)?;
            if !pair.unlocked() {
                return Err(EIO);
            }
            Rc::new(Terminal::pty(pair, Side::Slave))
        }
        None => {
            let pair = process.namespace.ptys.create().map_err(|()| ENOMEM)?;
            Rc::new(Terminal::pty(pair, Side::Master))
        }
    };
    process
        .files
        .insert(
            Descriptor::terminal(
                terminal,
                flags & (3 | O_NONBLOCK | O_ASYNC),
                flags & O_CLOEXEC != 0,
            ),
            0,
        )
        .ok_or(EMFILE)
}

/// Descriptor flags kept from an open: an `O_PATH` descriptor holds only its path identity,
/// dropping every I/O mode bit.
fn status_flags(flags: u32, mask: u32) -> u32 {
    if flags & O_PATH != 0 {
        O_PATH
    } else {
        flags & mask
    }
}

fn pty_slave_number(name: &[u8]) -> Option<u32> {
    let mut number = 0u32;
    let digits = name.strip_prefix(b"/dev/pts/")?;
    if digits.is_empty() {
        return None;
    }
    for &byte in digits {
        if !byte.is_ascii_digit() {
            return None;
        }
        number = number
            .checked_mul(10)?
            .checked_add(u32::from(byte - b'0'))?;
    }
    Some(number)
}

impl<'a> Open<'a> {
    pub fn call(&self) -> &Handle<Call> {
        match &self.phase {
            OpenPhase::Opening { request, .. } => request.call(),
            OpenPhase::Unlinking { request, .. } => request.call(),
        }
    }

    pub fn poll(
        &mut self,
        process: &mut Process<'a>,
        files: &fs::Client<'a>,
    ) -> Option<SyscallResult> {
        loop {
            match &mut self.phase {
                OpenPhase::Opening { request, temporary } => {
                    let node = match completion(request.try_complete())? {
                        Ok(node) => node,
                        Err(error) => return Some(Err(filesystem_error(error))),
                    };
                    match node {
                        fs::client::OpenedNode::File(file) => {
                            if let Some(temp_path) = temporary.take() {
                                let request = match files.start_unlink_at(None, &temp_path, false) {
                                    Ok(request) => request,
                                    Err(error) => return Some(Err(filesystem_error(error))),
                                };
                                self.phase = OpenPhase::Unlinking {
                                    file: Some(file),
                                    request,
                                };
                                continue;
                            }
                            return Some(install_file(
                                process,
                                file,
                                self.flags,
                                self.path.clone(),
                            ));
                        }
                        fs::client::OpenedNode::Directory(session) => {
                            if temporary.is_some() || self.flags & (3 | O_CREAT | O_TRUNC) != 0 {
                                return Some(Err(EISDIR));
                            }
                            return Some(install_directory(process, session, self.flags));
                        }
                    }
                }
                OpenPhase::Unlinking { file, request } => {
                    if let Err(error) = completion(request.try_complete())? {
                        return Some(Err(filesystem_error(error)));
                    }
                    let Some(file) = file.take() else {
                        return Some(Err(EIO));
                    };
                    return Some(install_file(process, file, self.flags, None));
                }
            }
        }
    }
}

fn install_opened<'a>(
    process: &mut Process<'a>,
    node: fs::client::OpenedNode<'a>,
    flags: u32,
    path: Rc<Vec<u8>>,
) -> SyscallResult {
    match node {
        fs::client::OpenedNode::File(file) => install_file(process, file, flags, Some(path)),
        fs::client::OpenedNode::Directory(session) => install_directory(process, session, flags),
    }
}

fn install_file<'a>(
    process: &mut Process<'a>,
    file: fs::File<'a>,
    flags: u32,
    path: Option<Rc<Vec<u8>>>,
) -> SyscallResult {
    if file.len() > i64::MAX as usize {
        return Err(EOVERFLOW);
    }
    let close_on_exec = flags & O_CLOEXEC != 0;
    let flags = status_flags(flags, !(O_CREAT | O_EXCL | O_TRUNC | O_CLOEXEC));
    process
        .files
        .insert(Descriptor::regular(file, flags, close_on_exec, path), 0)
        .ok_or(EMFILE)
}

fn install_directory<'a>(
    process: &mut Process<'a>,
    session: fs::Directory<'a>,
    flags: u32,
) -> SyscallResult {
    if flags & (3 | O_CREAT | O_TRUNC) != 0 {
        return Err(EISDIR);
    }
    let close_on_exec = flags & O_CLOEXEC != 0;
    let flags = status_flags(flags, !(O_CREAT | O_EXCL | O_TRUNC | O_CLOEXEC));
    let descriptor = super::path::directory_descriptor(session, flags, close_on_exec);
    process.files.insert(descriptor, 0).ok_or(EMFILE)
}

pub(crate) fn path(process: &Process<'_>, address: usize) -> Result<Vec<u8>, Errno> {
    let path = path_bytes(process, address)?;
    if path.is_empty() {
        return Err(ENOENT);
    }
    Ok(path)
}

pub(in crate::syscall) fn path_bytes(
    process: &Process<'_>,
    mut address: usize,
) -> Result<Vec<u8>, Errno> {
    let mut path = Vec::new();
    while path.len() < PATH_MAX {
        let mut bytes = [0; 256];
        let length = bytes
            .len()
            .min(PAGE_SIZE - address % PAGE_SIZE)
            .min(PATH_MAX - path.len());
        process
            .address_space
            .read(address, &mut bytes[..length])
            .map_err(|_| EFAULT)?;
        let end = bytes[..length].iter().position(|byte| *byte == 0);
        path.extend_from_slice(&bytes[..end.unwrap_or(length)]);
        if end.is_some() {
            for part in path.split(|byte| *byte == b'/') {
                if part.len() > 255 {
                    return Err(ENAMETOOLONG);
                }
            }
            return Ok(path);
        }
        address = address.checked_add(length).ok_or(EFAULT)?;
    }
    Err(ENAMETOOLONG)
}
