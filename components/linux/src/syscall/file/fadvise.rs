// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! File access pattern advice and explicit read-ahead.

use super::{Pending, completion};
use crate::{
    file::{OpenFileDescription, ReadAdvice},
    process::Process,
    syscall::{
        Outcome,
        abi::{EBADF, EINVAL, ESPIPE, Errno, SyscallResult},
    },
};

// REFERENCE: https://man7.org/linux/man-pages/man2/posix_fadvise.2.html
pub(super) fn advise<'a>(process: &Process<'a>, arguments: [usize; 6]) -> Outcome<'a> {
    finish(start(process, arguments))
}

// REFERENCE: https://man7.org/linux/man-pages/man2/readahead.2.html
pub(super) fn readahead<'a>(process: &Process<'a>, arguments: [usize; 6]) -> Outcome<'a> {
    let [fd, offset, length, ..] = arguments;
    finish((|| {
        let description = &process.files.get(super::fd(fd)?).ok_or(EBADF)?.description;
        if description.path_only() || description.flags() & 1 != 0 {
            return Err(EBADF);
        }
        if (length as i64) < 0 {
            return Err(EINVAL);
        }
        match description.as_ref() {
            OpenFileDescription::Regular { file, .. } => Ok(will_need(file, offset, length)),
            OpenFileDescription::VirtualFile { metadata, .. }
                if metadata.mode & 0o170000 == 0o100000 =>
            {
                Ok(None)
            }
            OpenFileDescription::MqueueFile { .. } | OpenFileDescription::MessageQueue { .. } => {
                Ok(None)
            }
            _ => Err(EINVAL),
        }
    })())
}

fn finish<'a>(result: Result<Option<fs::client::PendingPrefetch>, Errno>) -> Outcome<'a> {
    match result {
        Ok(Some(request)) => super::outcome(Ok(Pending::Prefetch(request))),
        Ok(None) => Outcome::Complete(Ok(0)),
        Err(error) => Outcome::Complete(Err(error)),
    }
}

fn start(
    process: &Process<'_>,
    arguments: [usize; 6],
) -> Result<Option<fs::client::PendingPrefetch>, Errno> {
    let [fd, offset, length, advice, ..] = arguments;
    let description = &process.files.get(super::fd(fd)?).ok_or(EBADF)?.description;
    if description.path_only() {
        return Err(EBADF);
    }
    if matches!(description.as_ref(), OpenFileDescription::Pipe { .. }) {
        return Err(ESPIPE);
    }
    if (offset as i64) < 0 || (length as i64) < 0 {
        return Err(EINVAL);
    }
    let policy = match advice as i32 {
        0 => ReadAdvice::Normal,
        1 => ReadAdvice::Random,
        2 => ReadAdvice::Sequential,
        3 => {
            if let OpenFileDescription::Regular { file, flags, .. } = description.as_ref()
                && flags.get() & 3 != 1
            {
                return Ok(will_need(file, offset, length));
            }
            return Ok(None);
        }
        // FIXME: The filesystem exposes no safe range eviction or replacement hints.
        4 | 5 => return Ok(None),
        _ => return Err(EINVAL),
    };
    if let OpenFileDescription::Regular { advice, .. } = description.as_ref() {
        advice.set(policy);
    }
    Ok(None)
}

fn will_need(
    file: &fs::File<'_>,
    offset: usize,
    length: usize,
) -> Option<fs::client::PendingPrefetch> {
    file.start_prefetch_at(offset, length).ok().flatten()
}

pub(super) fn poll(request: &mut fs::client::PendingPrefetch) -> Option<SyscallResult> {
    let _ = completion(request.try_complete())?;
    Some(Ok(0))
}
