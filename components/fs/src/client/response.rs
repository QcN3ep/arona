// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Reply validation shared by blocking and asynchronous file sessions.

use super::{
    Directory, File,
    scratch::{ScratchBuffer, ScratchHold, ScratchPool},
};
use crate::{
    Error, Metadata,
    protocol::{self, response_result},
};
use alloc::{rc::Rc, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};
use runtime::{FrameAllocation, Handle, Task, ipc::ReceivedMessage};

pub(super) fn complete_open<'a>(
    (task, channel, scratch, hold): (
        &'a Handle<Task>,
        Rc<super::FileConnection>,
        Rc<ScratchPool>,
        ScratchHold,
    ),
    response: ReceivedMessage,
) -> Result<File<'a>, Error> {
    hold.recycle();
    let mut response = protocol::response_status(response)?;
    let words = response.words();
    let words = if words.last() == Some(&4) && words.len() >= 5 {
        &words[..words.len() - 2]
    } else {
        words
    };
    let (size, revision, offsets) = match *words {
        [size] => (size, 0, None),
        [size, 0, revision] => (size, revision, None),
        [size, 0, revision, status, completion] if status & 0xff == 1 && completion & 0xff == 1 => {
            (
                size,
                revision,
                Some(((status >> 8) as usize, (completion >> 8) as usize)),
            )
        }
        _ => return Err(Error::InvalidData),
    };
    let length = usize::try_from(size).map_err(|_| Error::InvalidData)?;
    if response.handles().len() != if offsets.is_some() { 2 } else { 0 } {
        return Err(Error::InvalidData);
    }
    let length = Arc::new(AtomicUsize::new(length));
    let data = if let Some((status_offset, completion_offset)) = offsets {
        let status = complete_frame(&mut response)?;
        let completion = complete_frame(&mut response)?;
        let data = Rc::new(super::window::DataCache::new(Arc::clone(&length)));
        data.install_status(&status, status_offset, &completion, completion_offset)?;
        Some(data)
    } else {
        None
    };
    Ok(File {
        task,
        channel,
        length,
        revision,
        data: core::cell::RefCell::new(data),
        scratch,
    })
}

pub(super) fn complete_frame(
    response: &mut ReceivedMessage,
) -> Result<Handle<FrameAllocation>, Error> {
    response
        .take_handle(0)
        .ok_or(Error::InvalidData)?
        .downcast::<FrameAllocation>()
        .map_err(|_| Error::InvalidData)
}

pub(super) fn response_size(response: ReceivedMessage) -> Result<usize, Error> {
    let [size] = *response.words() else {
        return Err(Error::InvalidData);
    };
    usize::try_from(size).map_err(|_| Error::InvalidData)
}

pub(super) fn read_count(response: ReceivedMessage, limit: usize) -> Result<usize, Error> {
    let count = response_size(response_result(response)?)?;
    if count > limit {
        return Err(Error::InvalidData);
    }
    Ok(count)
}

pub(super) fn complete_read(
    (buffer, limit): (ScratchBuffer, usize),
    response: ReceivedMessage,
) -> Result<Vec<u8>, Error> {
    let count = read_count(response, limit)?;
    let mut bytes = alloc::vec![0; count];
    buffer.read(0, &mut bytes)?;
    buffer.recycle();
    Ok(bytes)
}

pub(super) fn complete_read_held(
    (buffer, limit, hold): (ScratchBuffer, usize, ScratchHold),
    response: ReceivedMessage,
) -> Result<Vec<u8>, Error> {
    hold.recycle();
    complete_read((buffer, limit), response)
}

/// Decodes a page mapping reply carrying exactly one frame allocation.
pub(super) fn complete_page_map(response: ReceivedMessage) -> Result<crate::FrameSlice, Error> {
    let mut response = protocol::response_status(response)?;
    let [first, pages] = *response.words() else {
        return Err(Error::InvalidData);
    };
    if response.handles().len() != 1 {
        return Err(Error::InvalidData);
    }
    let frames = response
        .take_handle(0)
        .unwrap()
        .downcast::<FrameAllocation>()
        .map_err(|_| Error::InvalidData)?;
    crate::FrameSlice::new(frames, first, pages)
}

pub(super) fn complete_metadata(response: ReceivedMessage) -> Result<Metadata, Error> {
    let mut response = protocol::response_status(response)?;
    if response.handles().is_empty() {
        let words: &[u64; 8] = response
            .words()
            .try_into()
            .map_err(|_| Error::InvalidData)?;
        return Metadata::decode_inline(words).map_err(|_| Error::InvalidData);
    }
    if !response.words().is_empty() || response.handles().len() != 1 {
        return Err(Error::InvalidData);
    }
    let output = response
        .take_handle(0)
        .ok_or(Error::InvalidData)?
        .downcast::<FrameAllocation>()
        .map_err(|_| Error::InvalidData)?;
    let mut bytes = [0; Metadata::SIZE];
    output.read(0, &mut bytes)?;
    Metadata::decode(&bytes).map_err(|_| Error::InvalidData)
}

pub(super) fn complete_metadata_held(
    hold: ScratchHold,
    response: ReceivedMessage,
) -> Result<Metadata, Error> {
    hold.recycle();
    complete_metadata(response)
}

pub(super) fn complete_empty(response: ReceivedMessage) -> Result<(), Error> {
    if response_result(response)?.words().is_empty() {
        Ok(())
    } else {
        Err(Error::InvalidData)
    }
}

pub(super) fn complete_op(hold: ScratchHold, response: ReceivedMessage) -> Result<(), Error> {
    hold.recycle();
    complete_empty(response)
}

pub(super) fn complete_write(
    (length, limit): (&AtomicUsize, usize),
    response: ReceivedMessage,
) -> Result<usize, Error> {
    let response = response_result(response)?;
    let [count, size] = *response.words() else {
        return Err(Error::InvalidData);
    };
    if count > limit as u64 {
        return Err(Error::InvalidData);
    }
    length.store(
        usize::try_from(size).map_err(|_| Error::InvalidData)?,
        Ordering::Relaxed,
    );
    Ok(count as usize)
}

pub(super) fn complete_append(
    (length, limit): (&AtomicUsize, usize),
    response: ReceivedMessage,
) -> Result<(usize, usize), Error> {
    let response = response_result(response)?;
    let [count, size, offset] = *response.words() else {
        return Err(Error::InvalidData);
    };
    if count > limit as u64 || offset.checked_add(count) != Some(size) {
        return Err(Error::InvalidData);
    }
    length.store(
        usize::try_from(size).map_err(|_| Error::InvalidData)?,
        Ordering::Relaxed,
    );
    Ok((offset as usize, count as usize))
}

pub(super) fn complete_truncate(
    (length, size): (&AtomicUsize, usize),
    response: ReceivedMessage,
) -> Result<(), Error> {
    if response_result(response)?.words() != [size as u64] {
        return Err(Error::InvalidData);
    }
    length.store(size, Ordering::Relaxed);
    Ok(())
}

pub(super) fn complete_size(
    length: &AtomicUsize,
    response: ReceivedMessage,
) -> Result<usize, Error> {
    let size = response_size(response_result(response)?)?;
    length.store(size, Ordering::Relaxed);
    Ok(size)
}

pub(super) fn directory_entries(bytes: &[u8], count: usize) -> Result<Vec<crate::DirEntry>, Error> {
    if count > bytes.len() / crate::DirEntry::HEADER_SIZE {
        return Err(Error::InvalidData);
    }
    let mut entries = Vec::new();
    let mut remaining = bytes;
    for _ in 0..count {
        let (entry, length) = crate::DirEntry::decode_prefix(remaining)?;
        entries.push(entry);
        remaining = &remaining[length..];
    }
    if !remaining.is_empty() {
        return Err(Error::InvalidData);
    }
    Ok(entries)
}

pub(super) fn complete_directory<'a>(
    (task, channel, owner, scratch, hold): (
        &'a Handle<Task>,
        Rc<super::FileConnection>,
        Arc<()>,
        Rc<ScratchPool>,
        ScratchHold,
    ),
    response: ReceivedMessage,
) -> Result<Directory<'a>, Error> {
    hold.recycle();
    let response = response_result(response)?;
    let words = response.words();
    let words = if words.len() == 4 && words[3] == 4 {
        &words[..2]
    } else {
        words
    };
    let [0, id] = *words else {
        return Err(Error::InvalidData);
    };
    if id == 0 {
        return Err(Error::InvalidData);
    }
    Ok(Directory {
        file: File {
            task,
            channel,
            length: Arc::new(AtomicUsize::new(0)),
            revision: 0,
            data: core::cell::RefCell::new(None),
            scratch,
        },
        id,
        owner,
    })
}
