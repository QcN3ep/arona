// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! File cache window grants for ordinary byte I/O.

use crate::{Error, ReadAt, content::BLOCK_SIZE, namespace::File, protocol};
use alloc::vec::Vec;
use runtime::{
    FrameAllocation, Handle, Rights, Task,
    ipc::{Message, ReceivedMessage},
};

const PAGE_SIZE: usize = 4096;

pub(super) fn acquire(
    task: &'static Handle<Task>,
    file: &File,
    request: ReceivedMessage,
) -> Result<Message, Error> {
    let [offset, length, writable @ 0..=1] = *request.words() else {
        return Err(Error::InvalidRequest);
    };
    if !request.handles().is_empty() || length == 0 {
        return Err(Error::InvalidRequest);
    }
    let offset = usize::try_from(offset).map_err(|_| Error::InvalidRequest)?;
    let length = usize::try_from(length).map_err(|_| Error::InvalidRequest)?;
    offset.checked_add(length).ok_or(Error::InvalidRequest)?;
    let writable = writable != 0;
    if writable {
        file.check_writable()?;
    }
    let base = offset & !(PAGE_SIZE - 1);
    let size = file.len();
    let mut pages = if offset >= size {
        0
    } else {
        (offset - base + length.min(size - offset))
            .div_ceil(PAGE_SIZE)
            .min(protocol::MAX_WINDOW_PAGES)
            .min((BLOCK_SIZE - base % BLOCK_SIZE) / PAGE_SIZE)
    };
    let rights = (if writable {
        Rights::READ_WRITE
    } else {
        Rights::READ
    }) | Rights::MAP;
    let mut frames = Vec::with_capacity(pages);
    let huge = file.hugepage_size() as usize;
    let (kind, first) = if matches!(file, File::Archive(_)) {
        if pages != 0 {
            frames.push(immutable(task, file, base, pages)?);
        }
        (protocol::WINDOW_IMMUTABLE, 0)
    } else if huge != 0 {
        let first = base % huge / PAGE_SIZE;
        pages = pages.min(huge / PAGE_SIZE - first);
        if pages != 0 {
            frames.push(file.map_huge(base - base % huge)?);
        }
        (protocol::WINDOW_CONTIGUOUS, first as u64)
    } else if pages == 0 {
        (protocol::WINDOW_CONTIGUOUS, 0)
    } else if let Some(block) = file.map_block(task, base, pages, writable)? {
        frames.push(block);
        (
            protocol::WINDOW_CONTIGUOUS,
            (base % BLOCK_SIZE / PAGE_SIZE) as u64,
        )
    } else {
        pages = pages.min(runtime::ipc::MESSAGE_HANDLES - 1);
        for page in 0..pages {
            frames.push(file.map_page(task, base + page * PAGE_SIZE, writable)?);
        }
        (protocol::WINDOW_SHARED, 0)
    };
    let mut response = Message::new(
        protocol::SUCCESS,
        &[
            size as u64,
            base as u64,
            file.window_epoch(),
            kind,
            pages as u64,
            first,
        ],
    )?;
    for frames in frames {
        protocol::transfer(&mut response, frames, rights)?;
    }
    if kind != protocol::WINDOW_IMMUTABLE {
        protocol::transfer(
            &mut response,
            file.mapping_state(task)?,
            Rights::READ | Rights::MAP,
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
        Rights::READ_WRITE | Rights::MAP | Rights::TRANSFER,
    )?;
    allocation.write(0, &buffer)?;
    Ok(allocation)
}
