// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! File cache window grants for ordinary byte I/O.

use crate::{Error, ReadAt, content::BLOCK_SIZE, namespace::File, protocol};
use runtime::{
    FrameAllocation, Handle, Rights, Task,
    ipc::{Message, ReceivedMessage},
};

const PAGE_SIZE: usize = 4096;

pub(super) fn acquire(
    task: &'static Handle<Task>,
    file: &File,
    pool: &crate::records::RecordPool,
    authority: bool,
    request: ReceivedMessage,
) -> Result<Message, Error> {
    let [
        offset,
        length,
        mode @ 0..=3,
        status @ 0..=1,
        completion @ 0..=2,
    ] = *request.words()
    else {
        return Err(Error::InvalidRequest);
    };
    if !request.handles().is_empty() || length == 0 {
        return Err(Error::InvalidRequest);
    }
    let offset = usize::try_from(offset).map_err(|_| Error::InvalidRequest)?;
    let length = usize::try_from(length).map_err(|_| Error::InvalidRequest)?;
    offset
        .checked_add(length)
        .filter(|end| *end <= 2 * 1024 * 1024 * 1024)
        .ok_or(Error::FileTooLarge)?;
    let writable = mode & 1 != 0;
    let persistent = mode & 2 != 0;
    if writable {
        file.check_writable()?;
    }
    let size = file.len();
    let huge = file.hugepage_size() as usize;
    if writable && huge != 0 && offset + length > size {
        return Err(Error::Unsupported);
    }
    let immutable_file = matches!(file, File::Archive(_));
    let send_status = !immutable_file && status == 0;
    let send_completion = !immutable_file && completion < if writable { 2 } else { 1 };
    let mut base = offset
        & !(if writable && !persistent {
            PAGE_SIZE
        } else {
            BLOCK_SIZE
        } - 1);
    let valid = if writable && huge == 0 && !persistent {
        (offset - base + length).min(BLOCK_SIZE - base % BLOCK_SIZE)
    } else {
        size.saturating_sub(base).min(BLOCK_SIZE)
    };
    let mut pages = valid.div_ceil(PAGE_SIZE);
    if offset >= size && (!writable || persistent) {
        base = offset & !(PAGE_SIZE - 1);
        pages = 0;
    }
    let rights = (if writable {
        Rights::READ_WRITE
    } else {
        Rights::READ
    }) | Rights::MAP
        | Rights::EXECUTE;
    let mut first = 0;
    let frames = if pages == 0 {
        None
    } else if immutable_file {
        Some(immutable(task, file, base, pages)?)
    } else if huge != 0 {
        first = (base % huge / PAGE_SIZE) as u64;
        pages = pages.min(huge / PAGE_SIZE - first as usize);
        Some(file.map_huge(base - base % huge)?)
    } else {
        let mut slice = file.map_pages(task, base, pages, writable, persistent)?;
        if offset >= base + slice.pages as usize * PAGE_SIZE {
            base = offset & !(PAGE_SIZE - 1);
            pages = (size
                .saturating_sub(base)
                .min(BLOCK_SIZE - base % BLOCK_SIZE))
            .div_ceil(PAGE_SIZE)
            .max(1);
            slice = file.map_pages(task, base, pages, writable, persistent)?;
        }
        first = slice.first;
        pages = slice.pages as usize;
        Some(alloc::rc::Rc::try_unwrap(slice.frames).map_err(|_| Error::InvalidData)?)
    };
    let status_grant = send_status.then(|| file.mapping_state(pool)).transpose()?;
    let completion_grant = send_completion
        .then(|| file.completion_state(pool, authority))
        .transpose()?;
    let mut response = Message::new(
        protocol::SUCCESS,
        &[
            size as u64,
            base as u64,
            file.window_epoch(),
            if immutable_file {
                protocol::WINDOW_IMMUTABLE
            } else {
                protocol::WINDOW_CONTIGUOUS
            },
            pages as u64,
            first,
            status_grant
                .as_ref()
                .map_or(0, |grant| 1 | ((grant.offset as u64) << 8)),
            completion_grant.as_ref().map_or(0, |grant| {
                (if writable { 2 } else { 1 }) | ((grant.offset as u64) << 8)
            }),
        ],
    )?;
    if let Some(frames) = frames {
        protocol::transfer(&mut response, frames, rights)?;
    }
    if let Some(grant) = status_grant {
        protocol::transfer(&mut response, grant.frames, Rights::READ | Rights::MAP)?;
    }
    if let Some(grant) = completion_grant {
        protocol::transfer(
            &mut response,
            grant.frames,
            (if writable {
                Rights::READ_WRITE
            } else {
                Rights::READ
            }) | Rights::MAP,
        )?;
    }
    Ok(response)
}

fn immutable(
    task: &Handle<Task>,
    file: &File,
    base: usize,
    pages: usize,
) -> Result<Handle<FrameAllocation>, Error> {
    let mut buffer = alloc::vec![0; pages * PAGE_SIZE];
    file.read_exact_at(
        base,
        &mut buffer[..(file.len() - base).min(pages * PAGE_SIZE)],
    )?;
    let mut allocation = task.allocate(
        pages as u64,
        Rights::READ_WRITE | Rights::MAP | Rights::TRANSFER | Rights::EXECUTE,
    )?;
    allocation.write(0, &buffer)?;
    Ok(allocation)
}
