// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Reads and offsets for snapshots of Linux virtual files.

use super::{Buffer, fd};
use crate::{
    file::OpenFileDescription,
    process::Process,
    syscall::abi::{EBADF, EINVAL, ENXIO, EROFS, SyscallResult},
};

pub(super) fn is_virtual(process: &Process<'_>, raw: usize) -> bool {
    fd(raw)
        .ok()
        .and_then(|fd| process.files.get(fd))
        .is_some_and(|descriptor| {
            matches!(
                descriptor.description.as_ref(),
                OpenFileDescription::VirtualFile { .. }
            )
        })
}

pub(super) fn read(
    process: &Process<'_>,
    raw: usize,
    buffer: Buffer,
    offset: Option<usize>,
) -> SyscallResult {
    let descriptor = process.files.get(fd(raw)?).ok_or(EBADF)?;
    let OpenFileDescription::VirtualFile {
        data,
        loop_stats,
        offset: position,
        ..
    } = descriptor.description.as_ref()
    else {
        return Err(EBADF);
    };
    if descriptor.description.flags() & 3 == 1 || descriptor.description.path_only() {
        return Err(EBADF);
    }
    if offset.is_some_and(|offset| offset > i64::MAX as usize) {
        return Err(EINVAL);
    }
    let buffers = buffer.import(process)?;
    let start = offset.unwrap_or_else(|| position.get());
    if buffers.total_length() == 0 {
        return Ok(0);
    }
    if let Some(stats) = loop_stats
        && (start == 0 || data.borrow().is_empty())
    {
        *data.borrow_mut() = crate::file::loop_device::statistics_content(stats);
    }
    let data = data.borrow();
    let length = data.len().saturating_sub(start).min(buffers.total_length());
    if length == 0 {
        return Ok(0);
    }
    let count = buffers.scatter(process, &data[start..start + length])?;
    if offset.is_none() {
        position.set(start + count);
    }
    Ok(count)
}

pub(super) fn seek(process: &Process<'_>, raw: usize, offset: usize, whence: u32) -> SyscallResult {
    let descriptor = process.files.get(fd(raw)?).ok_or(EBADF)?;
    let OpenFileDescription::VirtualFile {
        data,
        loop_stats,
        offset: position,
        ..
    } = descriptor.description.as_ref()
    else {
        return Err(EBADF);
    };
    if let Some(stats) = loop_stats
        && data.borrow().is_empty()
    {
        *data.borrow_mut() = crate::file::loop_device::statistics_content(stats);
    }
    let len = data.borrow().len() as i64;
    let delta = offset as i64;
    let next = match whence {
        0 => delta,
        1 => (position.get() as i64).checked_add(delta).ok_or(EINVAL)?,
        2 => len.checked_add(delta).ok_or(EINVAL)?,
        3 => {
            if delta >= 0 && delta < len {
                delta
            } else {
                return Err(ENXIO);
            }
        }
        4 => {
            if delta >= 0 && delta < len {
                len
            } else {
                return Err(ENXIO);
            }
        }
        _ => return Err(EINVAL),
    };
    if next < 0 {
        return Err(EINVAL);
    }
    position.set(next as usize);
    Ok(next as usize)
}

pub(super) fn write(process: &Process<'_>, raw: usize) -> SyscallResult {
    process.files.get(fd(raw)?).ok_or(EBADF)?;
    Err(EROFS)
}
