// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux path and file open options.

use alloc::{boxed::Box, rc::Rc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};
use fs::ReadAt;
use runtime::ipc::{READABLE, WaitItem};

use super::super::{
    Outcome,
    abi::{
        EBUSY, EFAULT, EINVAL, EIO, EISDIR, EMFILE, ENAMETOOLONG, ENOENT, ENOMEM, ENOTDIR, ENXIO,
        EOPNOTSUPP, EOVERFLOW, EROFS, Errno, SyscallResult,
    },
};
use super::{O_CLOEXEC, Pending, completion, filesystem_error, outcome};
use crate::{
    Services,
    elf::PAGE_SIZE,
    file::{
        Descriptor, O_APPEND, O_ASYNC, O_DSYNC, O_NONBLOCK, O_PATH, OpenFileDescription, ProcFd,
        Virtual,
        pipe::{NamedNode, OpenError},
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
pub(super) const O_NOFOLLOW: u32 = 0x20000;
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
    FdInfo {
        request: fs::client::PendingMetadata,
        entry: Box<ProcFd>,
        inode: u64,
    },

    CheckingProcFd {
        source: Box<ProcFd>,
        request: fs::client::PendingMetadata,
    },
    ReopeningProcFd {
        request: fs::client::PendingReopen<'a>,
        memfd: Option<Rc<crate::file::Memfd>>,
    },
    PathReference {
        request: fs::client::PendingReopen<'a>,
        _source: Rc<OpenFileDescription<'a>>,
    },
    Opening {
        request: fs::client::PendingNode<'a>,
        temporary: Option<Vec<u8>>,
    },
    OpeningFifo(fs::client::PendingNode<'a>),
    CheckingFifo {
        file: Option<Box<fs::File<'a>>>,
        request: fs::client::PendingMetadata,
    },
    WaitingFifo {
        description: Rc<OpenFileDescription<'a>>,
        generation: u64,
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
        if resolved.local
            && crate::vfs::procfs::fd_path(&resolved.path).is_some_and(|(_, fd)| fd.is_some())
        {
            return open_proc_fd(process, resolved, flags);
        }
        if is_tmpfile(flags) {
            return open_tmpfile(process, files, services, resolved, flags, mode);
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
            if flags & O_PATH == 0 && info.mode & 0o170000 == 0o010000 {
                return open_fifo(files, resolved, flags);
            }
            if flags & O_PATH == 0 && matches!(info.mode & 0o170000, 0o020000 | 0o060000) {
                return open_device(process, services, flags, *info)
                    .map(|fd| Outcome::Complete(Ok(fd)));
            }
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
            let target = if flags & O_PATH == 0 {
                crate::syscall::process::pidfd::proc_directory(process, &resolved.path)?
            } else {
                None
            };
            return process
                .files
                .insert(
                    Descriptor::local_directory(
                        resolved.path,
                        info.inode,
                        flags & !O_CLOEXEC,
                        flags & O_CLOEXEC != 0,
                        target,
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
            let queue = super::super::mqueue::path_queue(process, &resolved.path);
            return process
                .files
                .insert(
                    Descriptor::snapshot_node_with_queue(
                        data,
                        info,
                        flags & !O_CLOEXEC,
                        flags & O_CLOEXEC != 0,
                        queue,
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
            let read = super::mounts::Read::new(
                files,
                crate::vfs::mount::Format::Mounts,
                resolved.info.ok_or(ENOENT)?.inode,
                flags,
            )?;
            return Ok(outcome(Ok(Pending::MountTable(read))));
        }
        if let Some((owner, Some(fd))) = crate::vfs::procfs::fdinfo_path(&name) {
            let inode = resolved.info.ok_or(ENOENT)?.inode;
            return open_fdinfo(process, owner, fd, inode, flags);
        }
        if name.starts_with(b"/proc/") || name.starts_with(b"/sys/") {
            return open_snapshot(process, files, services, &name, flags);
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
            b"/dev/loop-control" => {
                let fd = open_virtual(process, flags, Virtual::LoopControl)?;
                process.files.get_mut(fd).unwrap().node = resolved.info;
                return Ok(Outcome::Complete(Ok(fd)));
            }
            b"/dev/null" => {
                return open_virtual(process, flags, Virtual::Null)
                    .map(|fd| Outcome::Complete(Ok(fd)));
            }
            b"/dev/zero" => {
                return open_virtual(process, flags, Virtual::Zero)
                    .map(|fd| Outcome::Complete(Ok(fd)));
            }
            b"/dev/full" => {
                return open_virtual(process, flags, Virtual::Full)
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
            .start_open_with_creation(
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
                (flags & O_DIRECTORY != 0, true),
                (flags & O_CREAT != 0).then(|| fs::client::CreateOptions {
                    owner: creation_owner(process),
                    timestamp: creation_time(services),
                    observe: process.namespace.inotify.active(),
                }),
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

pub(super) fn reopen_path<'a>(
    files: &fs::Client<'a>,
    source: Rc<OpenFileDescription<'a>>,
    flags: u32,
) -> Result<Pending<'a>, Errno> {
    let (file, path) = match source.as_ref() {
        OpenFileDescription::Regular { file, path, .. } => (file, path.clone()),
        OpenFileDescription::Pipe {
            node: Some(node), ..
        } => (&node.file, Some(Rc::clone(&node.path))),
        _ => return Err(EOPNOTSUPP),
    };
    let request = files
        .start_reopen_regular(file.channel(), true, false, false, false)
        .map_err(filesystem_error)?;
    Ok(Pending::Open(Open {
        phase: OpenPhase::PathReference {
            request,
            _source: source,
        },
        flags,
        path,
        _directory: None,
    }))
}

fn open_fifo<'a>(
    files: &fs::Client<'a>,
    resolved: crate::vfs::Resolved<'a>,
    flags: u32,
) -> Result<Outcome<'a>, Errno> {
    let request = files
        .start_open_at(
            resolved.lookup.directory(),
            &resolved.lookup.name,
            fs::OpenOptions {
                path_only: true,
                write: false,
                create: false,
                exclusive: false,
                truncate: false,
                permissions: 0,
            },
            false,
            false,
        )
        .map_err(filesystem_error)?;
    Ok(outcome(Ok(Pending::Open(Open {
        phase: OpenPhase::OpeningFifo(request),
        flags,
        path: Some(Rc::new(resolved.path)),
        _directory: resolved.lookup.anchor,
    }))))
}

fn fifo_description<'a>(
    process: &Process<'a>,
    node: NamedNode<'a>,
    info: &fs::Metadata,
    flags: u32,
) -> Result<(Rc<OpenFileDescription<'a>>, Option<u64>), Errno> {
    if info.mode & 0o170000 != 0o010000 {
        return Err(ENOENT);
    }
    check_access(process, info, flags)?;
    let (end, waiting) = process
        .namespace
        .named_pipes
        .borrow_mut()
        .open((info.device, info.inode), &process.namespace.woken, flags)
        .map_err(|error| match error {
            OpenError::NoReader => ENXIO,
            OpenError::NoMemory => ENOMEM,
        })?;
    let description = Rc::new(OpenFileDescription::Pipe {
        end,
        node: Some(node),
        flags: core::cell::Cell::new(status_flags(flags, 3 | O_NONBLOCK | O_ASYNC)),
    });
    Ok((description, waiting))
}

fn install_fifo<'a>(
    process: &mut Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    flags: u32,
) -> SyscallResult {
    process
        .files
        .insert(
            Descriptor {
                description,
                node: None,
                close_on_exec: flags & O_CLOEXEC != 0,
            },
            0,
        )
        .ok_or(EMFILE)
}

fn open_proc_fd<'a>(
    process: &mut Process<'a>,
    resolved: crate::vfs::Resolved<'a>,
    flags: u32,
) -> Result<Outcome<'a>, Errno> {
    let flags = if flags & O_PATH != 0 {
        flags & (O_PATH | O_CLOEXEC | O_DIRECTORY | O_NOFOLLOW)
    } else {
        flags
    };
    let source = crate::vfs::procfs::descriptor(process, &resolved.path)?;
    if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL {
        return Err(super::super::abi::EEXIST);
    }
    if flags & O_NOFOLLOW != 0 {
        if flags & O_PATH == 0 {
            return Err(super::super::abi::ELOOP);
        }
        let info = resolved.info.ok_or(ENOENT)?;
        let descriptor = Descriptor::snapshot_node(
            source.name.as_ref().clone(),
            info,
            O_PATH,
            flags & O_CLOEXEC != 0,
        );
        return Ok(Outcome::Complete(
            process.files.insert(descriptor, 0).ok_or(EMFILE),
        ));
    }
    if flags & O_DIRECTORY != 0 {
        return Err(ENOTDIR);
    }
    let native = source.regular.as_ref().ok_or(ENXIO)?;
    let request = native.start_metadata().map_err(filesystem_error)?;
    Ok(outcome(Ok(Pending::Open(Open {
        path: Some(Rc::clone(&source.name)),
        phase: OpenPhase::CheckingProcFd {
            source: Box::new(source),
            request,
        },
        flags,
        _directory: None,
    }))))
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
    check_access(process, info, flags)?;
    if kind == 0o140000 && flags & O_PATH == 0 {
        return Err(ENXIO);
    }
    Ok(())
}

/// Requests an anonymous temporary file in one directory. The name only
/// exists between creation and the unlink that follows the open.
fn open_tmpfile<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    services: &Services<'_>,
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
        .start_open_with_creation(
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
            (false, false),
            Some(fs::client::CreateOptions {
                owner: creation_owner(process),
                timestamp: creation_time(services),
                observe: false,
            }),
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

fn creation_time(services: &Services<'_>) -> Option<fs::Timestamp> {
    let (time, _) = services.realtime().ok()?;
    Some(fs::Timestamp {
        seconds: time.seconds,
        nanoseconds: time.nanoseconds,
    })
}

pub(super) fn creation_owner<'a>(process: &'a Process<'_>) -> fs::CreateOwner<'a> {
    fs::CreateOwner {
        uid: process.credentials.euid,
        gid: process.credentials.egid,
        groups: &process.credentials.groups,
    }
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
    credentials: &crate::process::Credentials,
    services: &Services<'_>,
    inotify_active: bool,
) -> Option<fs::client::ResolveAction> {
    let creating = flags & O_CREAT != 0;
    let create = if creating {
        if inotify_active || !credentials.groups.is_empty() {
            return None;
        }
        Some((credentials.euid, credentials.egid, creation_time(services)?))
    } else {
        None
    };
    Some(fs::client::ResolveAction::Open {
        options: fs::OpenOptions {
            path_only: flags & O_PATH != 0,
            write: flags & 3 != 0,
            create: creating,
            exclusive: creating && flags & O_EXCL != 0,
            truncate: flags & O_TRUNC != 0,
            permissions: mode as u16 & 0o7777 & !umask,
        },
        directory: flags & O_DIRECTORY != 0,
        create,
    })
}

fn open_fdinfo<'a>(
    process: &mut Process<'a>,
    owner: &[u8],
    fd: usize,
    inode: u64,
    flags: u32,
) -> Result<Outcome<'a>, Errno> {
    if flags & O_DIRECTORY != 0 {
        return Err(ENOTDIR);
    }
    if flags & (3 | O_CREAT | O_TRUNC) != 0 {
        return Err(EROFS);
    }
    let entry = crate::vfs::procfs::fdinfo(process, owner, fd)?;
    if let Some((mount, target_inode)) = entry.info.as_ref().and_then(|info| info.local) {
        return Ok(Outcome::Complete(install_fdinfo(
            process,
            &entry,
            inode,
            mount,
            target_inode,
            flags,
        )));
    }
    let connection = entry
        .regular
        .as_ref()
        .or(entry.directory.as_ref())
        .ok_or(ENOENT)?;
    let request = connection.start_metadata().map_err(filesystem_error)?;
    Ok(outcome(Ok(Pending::Open(Open {
        phase: OpenPhase::FdInfo {
            request,
            entry: Box::new(entry),
            inode,
        },
        flags,
        path: None,
        _directory: None,
    }))))
}

fn install_fdinfo(
    process: &mut Process<'_>,
    entry: &ProcFd,
    inode: u64,
    mount: u64,
    target_inode: u64,
    flags: u32,
) -> SyscallResult {
    let info = entry.info.as_ref().ok_or(ENOENT)?;
    let descriptor_flags = info.flags.get() | if entry.close_on_exec { O_CLOEXEC } else { 0 };
    let mut data = alloc::format!(
        "pos:\t{}\nflags:\t{:07o}\nmnt_id:\t{}\nino:\t{}\n",
        info.pos.get(),
        descriptor_flags,
        mount,
        target_inode,
    );
    if let Some(instance) = info.inotify.as_ref().and_then(alloc::rc::Weak::upgrade) {
        instance.append_fdinfo(&mut data);
    }
    process
        .files
        .insert(
            Descriptor::snapshot(
                data.into_bytes(),
                inode,
                status_flags(flags, O_NONBLOCK | O_APPEND),
                flags & O_CLOEXEC != 0,
            ),
            0,
        )
        .ok_or(EMFILE)
}

fn open_snapshot<'a>(
    process: &mut Process<'a>,
    files: &fs::Client<'a>,
    services: &Services<'_>,
    name: &[u8],
    flags: u32,
) -> Result<Outcome<'a>, Errno> {
    let Some(file) = crate::vfs::procfs::resolve(process, name) else {
        return Err(ENOENT);
    };
    if flags & O_DIRECTORY != 0 {
        return Err(ENOTDIR);
    }
    if flags & (3 | O_CREAT | O_TRUNC) != 0 {
        return Err(EROFS);
    }
    let inode = file.inode(process.pid);
    if let crate::vfs::procfs::File::MountTable(_, format) = file {
        let read = super::mounts::Read::new(files, format, inode, flags)?;
        return Ok(outcome(Ok(Pending::MountTable(read))));
    }
    if let crate::vfs::procfs::File::LoopStat { minor, .. } = file {
        let stats = process.loops.statistics(minor)?;
        let metadata = crate::vfs::local::metadata(process, services, name)?;
        let descriptor = Descriptor::loop_statistics(
            stats,
            metadata,
            status_flags(flags, O_NONBLOCK | O_APPEND),
            flags & O_CLOEXEC != 0,
        );
        return process
            .files
            .insert(descriptor, 0)
            .ok_or(EMFILE)
            .map(|fd| Outcome::Complete(Ok(fd)));
    }
    let data = file.content(process, services)?;
    process
        .files
        .insert(
            Descriptor::snapshot(
                data,
                inode,
                status_flags(flags, O_NONBLOCK | O_APPEND),
                flags & O_CLOEXEC != 0,
            ),
            0,
        )
        .map(|fd| Outcome::Complete(Ok(fd)))
        .ok_or(EMFILE)
}

fn open_device(
    process: &mut Process<'_>,
    services: &Services<'_>,
    flags: u32,
    info: fs::Metadata,
) -> Result<usize, Errno> {
    let (major, minor) = crate::vfs::mount::device_parts(info.rdev);
    let fd = if info.mode & 0o170000 == 0o060000 {
        let descriptor = crate::file::block::open_device(process, services, major, minor, flags)?;
        process.files.insert(descriptor, 0).ok_or(EMFILE)
    } else {
        match (major, minor) {
            (1, 3) => open_virtual(process, flags, Virtual::Null),
            (1, 5) => open_virtual(process, flags, Virtual::Zero),
            (1, 7) => open_virtual(process, flags, Virtual::Full),
            (1, 8 | 9) => open_virtual(process, flags, Virtual::Random),
            (5, 0) => open_terminal(process, flags, false),
            (5, 1) => open_terminal(process, flags, true),
            (5, 2) => open_pty(process, None, flags),
            (136, 0..=255) => open_pty(process, Some(minor), flags)
                .map_err(|error| if error == ENOENT { ENXIO } else { error }),
            (10, 237) => open_virtual(process, flags, Virtual::LoopControl),
            (254, 0) => open_rtc(process, flags),
            _ => Err(ENXIO),
        }
    }?;
    process.files.get_mut(fd).unwrap().node = Some(info);
    Ok(fd)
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
    pub fn interrupt(&self) -> Option<(bool, SyscallResult)> {
        matches!(&self.phase, OpenPhase::WaitingFifo { .. })
            .then_some((true, Err(super::super::abi::EINTR)))
    }

    pub fn wait(&self) -> Option<WaitItem<'_>> {
        let call = match &self.phase {
            OpenPhase::FdInfo { request, .. } => request.call()?,
            OpenPhase::CheckingProcFd { request, .. } => {
                request.call().expect("native metadata call")
            }
            OpenPhase::ReopeningProcFd { request, .. }
            | OpenPhase::PathReference { request, .. } => request.call(),
            OpenPhase::Opening { request, .. } | OpenPhase::OpeningFifo(request) => {
                return request.wait_item();
            }
            OpenPhase::CheckingFifo { request, .. } => request.call()?,
            OpenPhase::WaitingFifo { .. } => return None,
            OpenPhase::Unlinking { request, .. } => request.call(),
        };
        Some(WaitItem::new(call, READABLE))
    }

    pub fn poll(
        &mut self,
        process: &mut Process<'a>,
        files: &fs::Client<'a>,
    ) -> Option<SyscallResult> {
        loop {
            match &mut self.phase {
                OpenPhase::FdInfo {
                    request,
                    entry,
                    inode,
                } => {
                    return Some(
                        completion(request.try_complete())?
                            .map_err(filesystem_error)
                            .and_then(|info| {
                                install_fdinfo(
                                    process, entry, *inode, info.mount, info.inode, self.flags,
                                )
                            }),
                    );
                }
                OpenPhase::CheckingProcFd { source, request } => {
                    let metadata = completion(request.try_complete())?.map_err(filesystem_error);
                    let reopened = metadata.and_then(|metadata| {
                        check_existing(process, &metadata, self.flags)?;
                        files
                            .start_reopen_regular(
                                source.regular.as_ref().ok_or(ENOENT)?,
                                self.flags & O_PATH != 0,
                                self.flags & 3 != 0,
                                self.flags & O_TRUNC != 0,
                                source.memfd.is_some(),
                            )
                            .map_err(filesystem_error)
                    });
                    match reopened {
                        Ok(request) => {
                            self.phase = OpenPhase::ReopeningProcFd {
                                request,
                                memfd: source.memfd.clone(),
                            };
                        }
                        Err(error) => return Some(Err(error)),
                    }
                }
                OpenPhase::ReopeningProcFd { request, memfd } => {
                    let file = completion(request.try_complete())?.map_err(filesystem_error);
                    return Some(file.and_then(|file| {
                        let flags =
                            status_flags(self.flags, !(O_CREAT | O_EXCL | O_TRUNC | O_CLOEXEC));
                        process
                            .files
                            .insert(
                                Descriptor::regular_with_memfd(
                                    file,
                                    flags,
                                    self.flags & O_CLOEXEC != 0,
                                    self.path.clone(),
                                    memfd.clone(),
                                ),
                                0,
                            )
                            .ok_or(EMFILE)
                    }));
                }
                OpenPhase::PathReference { request, .. } => {
                    return Some(
                        completion(request.try_complete())?
                            .map_err(filesystem_error)
                            .and_then(|file| {
                                install_file(process, file, self.flags, self.path.clone())
                            }),
                    );
                }
                OpenPhase::Opening { request, temporary } => {
                    let node = match completion(request.try_complete())? {
                        Ok(node) => node,
                        Err(error) => return Some(Err(filesystem_error(error))),
                    };
                    match node {
                        fs::client::OpenedNode::File(mut file) => {
                            if let Some(creation) = file.take_creation() {
                                super::inotify::created(process, creation);
                            }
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
                            return Some(install_directory(
                                process,
                                session,
                                self.path.clone(),
                                self.flags,
                            ));
                        }
                    }
                }
                OpenPhase::OpeningFifo(request) => {
                    let file = match completion(request.try_complete())? {
                        Ok(fs::client::OpenedNode::File(file)) => file,
                        Ok(fs::client::OpenedNode::Directory(_)) => return Some(Err(EISDIR)),
                        Err(error) => return Some(Err(filesystem_error(error))),
                    };
                    let request = match file.start_metadata() {
                        Ok(request) => request,
                        Err(error) => return Some(Err(filesystem_error(error))),
                    };
                    self.phase = OpenPhase::CheckingFifo {
                        file: Some(Box::new(file)),
                        request,
                    };
                }
                OpenPhase::CheckingFifo { file, request } => {
                    let metadata = completion(request.try_complete())?.map_err(filesystem_error);
                    let node = NamedNode {
                        file: *file.take().unwrap(),
                        path: Rc::clone(self.path.as_ref().unwrap()),
                    };
                    match metadata
                        .and_then(|info| fifo_description(process, node, &info, self.flags))
                    {
                        Ok((description, Some(generation))) => {
                            self.phase = OpenPhase::WaitingFifo {
                                description,
                                generation,
                            };
                        }
                        Ok((description, None)) => {
                            return Some(install_fifo(process, description, self.flags));
                        }
                        Err(error) => return Some(Err(error)),
                    }
                }
                OpenPhase::WaitingFifo {
                    description,
                    generation,
                } => {
                    let OpenFileDescription::Pipe { end, .. } = description.as_ref() else {
                        unreachable!();
                    };
                    if !end.rendezvous(*generation) {
                        end.add_waiter(process.pid);
                        return None;
                    }
                    return Some(install_fifo(process, Rc::clone(description), self.flags));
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
        fs::client::OpenedNode::Directory(session) => {
            install_directory(process, session, Some(path), flags)
        }
    }
}

pub(super) fn install_file<'a>(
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
    let descriptor = Descriptor::regular(file, flags, close_on_exec, path, &process.namespace);
    install_native(process, descriptor)
}

pub(super) fn install_directory<'a>(
    process: &mut Process<'a>,
    session: fs::Directory<'a>,
    path: Option<Rc<Vec<u8>>>,
    flags: u32,
) -> SyscallResult {
    if flags & (3 | O_CREAT | O_TRUNC) != 0 {
        return Err(EISDIR);
    }
    let close_on_exec = flags & O_CLOEXEC != 0;
    let flags = status_flags(flags, !(O_CREAT | O_EXCL | O_TRUNC | O_CLOEXEC));
    let descriptor =
        super::path::directory_descriptor(session, path, flags, close_on_exec, &process.namespace);
    install_native(process, descriptor)
}

fn install_native<'a>(process: &mut Process<'a>, descriptor: Descriptor<'a>) -> SyscallResult {
    let description = Rc::clone(&descriptor.description);
    let fd = process.files.insert(descriptor, 0).ok_or(EMFILE)?;
    if !description.path_only() {
        match description.as_ref() {
            OpenFileDescription::Regular {
                _lifetime: Some(lifetime),
                file,
                ..
            } => {
                lifetime.opened(description.flags() & 3 != 0, false, file.identity());
            }
            OpenFileDescription::Directory {
                _lifetime: lifetime,
                session,
                ..
            } => {
                lifetime.opened(false, true, session.identity());
            }
            _ => {}
        }
    }
    Ok(fd)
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
