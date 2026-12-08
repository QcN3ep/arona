// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux file handles backed by linked inodes in a mounted tmpfs.

use super::{fd, filesystem_error, open, resolve::Prepared};
use crate::{
    file::{O_PATH, OpenFileDescription},
    process::Process,
    syscall::{
        abi::{
            EBADF, EFAULT, EINVAL, EIO, EMFILE, ENOENT, EOPNOTSUPP, EOVERFLOW, EPERM, ESTALE,
            Errno, SyscallResult,
        },
        is_at_fdcwd,
    },
};
use fs::client::OpenedNode;
use runtime::ipc::WaitMode;

const AT_EMPTY_PATH: usize = 0x1000;
const AT_HANDLE_MNT_ID_UNIQUE: usize = 1;
const HANDLE_TYPE: u32 = 1;
const HANDLE_BYTES: usize = 16;
const MAX_HANDLE_BYTES: usize = 128;
const O_CREAT: u32 = 0x40;
const O_TRUNC: u32 = 0x200;
const O_DIRECTORY: u32 = 0x10000;
const O_TMPFILE: u32 = 0x400000;

// REFERENCE: https://github.com/torvalds/linux/blob/v6.12/fs/fhandle.c
pub(super) fn name(
    process: &Process<'_>,
    files: &fs::Client<'_>,
    args: [usize; 6],
    paths: &mut Prepared<'_>,
) -> SyscallResult {
    let [directory, path, user_handle, user_mount_id, flags, _] = args;
    let until = deadline()?;
    let info = if open::path_bytes(process, path)?.is_empty() {
        if flags & AT_EMPTY_PATH == 0 {
            return Err(ENOENT);
        }
        anchor_metadata(process, files, directory, until)?
    } else {
        let resolved = paths.take()?;
        if resolved.local {
            return Err(EOPNOTSUPP);
        }
        resolved.info.ok_or(ENOENT)?
    };
    if info.links == 0 || !matches!(info.mode & 0o170000, 0o100000 | 0o040000 | 0o120000) {
        return Err(EOPNOTSUPP);
    }
    // Probe the same inode the handle would open, with no write authority.
    open_inode(files, info.mount, info.inode, O_PATH, until)
        .map_err(|error| if error == ESTALE { EOPNOTSUPP } else { error })?;
    let capacity = header(process, user_handle)?.0;
    if capacity > MAX_HANDLE_BYTES {
        return Err(EINVAL);
    }
    let mut handle = [0; 8 + HANDLE_BYTES];
    handle[..4].copy_from_slice(&(HANDLE_BYTES as u32).to_le_bytes());
    let length = if capacity < HANDLE_BYTES {
        handle[4..8].copy_from_slice(&255u32.to_le_bytes());
        8
    } else {
        handle[4..8].copy_from_slice(&HANDLE_TYPE.to_le_bytes());
        handle[8..16].copy_from_slice(&info.mount.to_le_bytes());
        handle[16..24].copy_from_slice(&info.inode.to_le_bytes());
        handle.len()
    };
    let mount = info.mount.to_le_bytes();
    let mount_bytes = if flags & AT_HANDLE_MNT_ID_UNIQUE != 0 {
        8
    } else {
        4
    };
    process
        .address_space
        .write(user_mount_id, &mount[..mount_bytes])
        .map_err(|_| EFAULT)?;
    process
        .address_space
        .write(user_handle, &handle[..length])
        .map_err(|_| EFAULT)?;
    if length == 8 { Err(EOVERFLOW) } else { Ok(0) }
}

pub(super) fn open<'a>(
    process: &mut Process<'a>,
    files: &fs::Client<'a>,
    args: [usize; 6],
) -> SyscallResult {
    let [anchor, user_handle, flags, ..] = args;
    let flags = open::validate_flags(flags)?;
    if flags & (O_CREAT | O_TMPFILE) != 0 || flags & 3 == 3 {
        return Err(EINVAL);
    }
    if process.credentials.euid != 0 {
        return Err(EPERM);
    }
    let (length, kind) = header(process, user_handle)?;
    if length == 0 || length > MAX_HANDLE_BYTES || kind > i32::MAX as u32 {
        return Err(EINVAL);
    }
    if length != HANDLE_BYTES || kind != HANDLE_TYPE {
        return Err(ESTALE);
    }
    let mut data = [0; HANDLE_BYTES];
    process
        .address_space
        .read(user_handle.checked_add(8).ok_or(EFAULT)?, &mut data)
        .map_err(|_| EFAULT)?;
    let mount = u64::from_le_bytes(data[..8].try_into().unwrap());
    let inode = u64::from_le_bytes(data[8..].try_into().unwrap());
    let until = deadline()?;
    if anchor_metadata(process, files, anchor, until)?.mount != mount {
        return Err(ESTALE);
    }
    if !process.files.has_available() {
        return Err(EMFILE);
    }
    match open_inode(files, mount, inode, flags, until)? {
        OpenedNode::File(file) => open::install_file(process, file, flags, None),
        OpenedNode::Directory(directory) => {
            open::install_directory(process, directory, None, flags)
        }
    }
}

fn anchor_metadata(
    process: &Process<'_>,
    files: &fs::Client<'_>,
    anchor: usize,
    until: u64,
) -> Result<fs::Metadata, Errno> {
    let description = if is_at_fdcwd(anchor) {
        let Some(description) = process.cwd.as_deref() else {
            return files.metadata(b"/", until).map_err(filesystem_error);
        };
        description
    } else {
        &process.files.get(fd(anchor)?).ok_or(EBADF)?.description
    };
    match description {
        OpenFileDescription::Regular { file, .. } => file.metadata(until),
        OpenFileDescription::Directory { session, .. } => session.metadata(until),
        _ => return Err(EOPNOTSUPP),
    }
    .map_err(filesystem_error)
}

fn open_inode<'a>(
    files: &fs::Client<'a>,
    mount: u64,
    inode: u64,
    flags: u32,
    until: u64,
) -> Result<OpenedNode<'a>, Errno> {
    let options = fs::OpenOptions {
        path_only: flags & O_PATH != 0,
        write: flags & 3 != 0,
        create: false,
        exclusive: false,
        truncate: flags & O_TRUNC != 0,
        permissions: 0,
    };
    files
        .start_open_inode(mount, inode, options, flags & O_DIRECTORY != 0)
        .and_then(|mut request| request.wait(WaitMode::Until(until)))
        .map_err(|error| match error {
            fs::Error::NotFound => ESTALE,
            other => filesystem_error(other),
        })
}

fn header(process: &Process<'_>, address: usize) -> Result<(usize, u32), Errno> {
    let mut bytes = [0; 8];
    process
        .address_space
        .read(address, &mut bytes)
        .map_err(|_| EFAULT)?;
    Ok((
        u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize,
        u32::from_le_bytes(bytes[4..].try_into().unwrap()),
    ))
}

fn deadline() -> Result<u64, Errno> {
    Ok(runtime::thread::now_ns()
        .map_err(|_| EIO)?
        .saturating_add(10_000_000_000))
}
