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
    let [
        offset,
        length,
        writable @ 0..=1,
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
    let writable = writable != 0;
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
    let mut base = offset & !(BLOCK_SIZE - 1);
    let valid = if writable && huge == 0 {
        BLOCK_SIZE
    } else {
        size.saturating_sub(base).min(BLOCK_SIZE)
    };
    let mut pages = valid.div_ceil(PAGE_SIZE);
    if !writable && offset >= size {
        base = offset & !(PAGE_SIZE - 1);
        pages = 0;
    }
    let rights = (if writable {
        Rights::READ_WRITE
    } else {
        Rights::READ
    }) | Rights::MAP;
    let mut frames = Vec::new();
    let (kind, first) = if immutable_file {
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
    } else {
        let block = match file.map_block(task, base, pages, writable) {
            Err(Error::NoSpace) if writable => {
                base = offset & !(PAGE_SIZE - 1);
                pages = (offset - base + length.min(BLOCK_SIZE - offset % BLOCK_SIZE))
                    .div_ceil(PAGE_SIZE);
                file.map_block(task, base, pages, true)?
            }
            result => result?,
        };
        if let Some(block) = block {
            frames.push(block);
            (
                protocol::WINDOW_CONTIGUOUS,
                (base % BLOCK_SIZE / PAGE_SIZE) as u64,
            )
        } else {
            base = offset & !(PAGE_SIZE - 1);
            pages = if writable {
                length + offset - base
            } else {
                length.min(size.saturating_sub(offset)) + offset - base
            }
            .div_ceil(PAGE_SIZE)
            .min((BLOCK_SIZE - base % BLOCK_SIZE) / PAGE_SIZE)
            .min(
                runtime::ipc::MESSAGE_HANDLES
                    - usize::from(send_status)
                    - usize::from(send_completion),
            );
            for page in 0..pages {
                frames.push(file.map_page(task, base + page * PAGE_SIZE, writable)?);
            }
            (protocol::WINDOW_SHARED, 0)
        }
    };
    let completion_rights = if writable { 2 } else { 1 };
    let mut response = Message::new(
        protocol::SUCCESS,
        &[
            size as u64,
            base as u64,
            file.window_epoch(),
            kind,
            pages as u64,
            first,
            u64::from(send_status),
            if send_completion {
                completion_rights
            } else {
                0
            },
        ],
    )?;
    for frames in frames {
        protocol::transfer(&mut response, frames, rights)?;
    }
    if send_status {
        protocol::transfer(
            &mut response,
            file.mapping_state(task)?,
            Rights::READ | Rights::MAP,
        )?;
    }
    if send_completion {
        protocol::transfer(&mut response, file.completion_state(writable)?, rights)?;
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
