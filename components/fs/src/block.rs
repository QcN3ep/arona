// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Bounded block access to device sessions and file images.

use alloc::{boxed::Box, vec::Vec};
use core::cell::RefCell;
use devmgr::block::{Session, Status};
use runtime::{
    Handle, Memory, Rights, Task,
    memory::{MappedPages, Permissions},
};

use crate::Error;

/// Largest on-disk filesystem block supported by the filesystem backends.
pub const MAX_BLOCK_SIZE: usize = 4096;

pub struct Disk {
    storage: Storage,
    capacity: u64,
    block_size: u64,
    read_only: bool,
    flush: bool,
    volumes: RefCell<Vec<(u64, u64)>>,
}

enum Storage {
    Device(RefCell<State>),
    Image { file: Box<dyn Image>, offset: u64 },
}

/// A retained open file used as block storage inside the file service.
pub(crate) trait Image {
    fn read(&self, offset: usize, output: &mut [u8]) -> Result<(), Error>;
    fn write(&self, offset: usize, input: &[u8]) -> Result<(), Error>;
    fn writeback_range(&self, offset: usize, end: usize) -> Result<(), Error>;
    fn flush(&self) -> Result<(), Error>;
}

struct State {
    session: Session,
    #[allow(dead_code)]
    buffer: Handle<Memory>,
    mapping: MappedPages,
    transfer: usize,
    batch: usize,
    next: u64,
    failed: bool,
}

impl Disk {
    pub fn new(task: &Handle<Task>, session: Session) -> Result<Self, Error> {
        let info = session.info()?;
        let batch = info.max_requests.min(devmgr::block::MAX_ACKNOWLEDGEMENTS);
        let transfer = info.max_transfer.min(64 * 1024);
        let pages = (transfer * batch).div_ceil(4096) as u64;
        let buffer = task.allocate(
            pages,
            Rights::READ_WRITE | Rights::DUPLICATE | Rights::TRANSFER | Rights::MAP,
        )?;
        let mapping = MappedPages::map(&buffer, 0, pages, Permissions::ReadWrite)?;
        session.register_buffer(&buffer, transfer)?;
        Ok(Self {
            storage: Storage::Device(RefCell::new(State {
                session,
                buffer,
                mapping,
                transfer,
                batch,
                next: 1,
                failed: false,
            })),
            capacity: info.capacity,
            block_size: u64::from(info.block_size),
            read_only: info.read_only,
            flush: info.flush,
            volumes: RefCell::new(Vec::new()),
        })
    }

    pub(crate) fn from_image(
        file: Box<dyn Image>,
        offset: u64,
        capacity: u64,
        read_only: bool,
    ) -> Self {
        Self {
            storage: Storage::Image { file, offset },
            capacity,
            block_size: 512,
            read_only,
            flush: true,
            volumes: RefCell::new(Vec::new()),
        }
    }

    pub fn block_size(&self) -> u64 {
        self.block_size
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }
    pub fn read_only(&self) -> bool {
        self.read_only
    }
    pub(crate) fn restrict_writes(&mut self) {
        self.read_only = true;
    }
    pub fn supports_flush(&self) -> bool {
        self.flush
    }

    pub(crate) fn claim(&self, start: u64, length: u64) -> Result<(), Error> {
        let end = start.checked_add(length).ok_or(Error::InvalidRequest)?;
        let mut volumes = self.volumes.borrow_mut();
        if volumes
            .iter()
            .any(|&(first, last)| start < last && first < end)
        {
            return Err(Error::Busy);
        }
        volumes.push((start, end));
        Ok(())
    }
    pub(crate) fn release(&self, start: u64) {
        self.volumes
            .borrow_mut()
            .retain(|&(first, _)| first != start);
    }

    pub fn flush(&self) -> Result<(), Error> {
        if !self.flush {
            return Err(Error::Unsupported);
        }
        let mut state = match &self.storage {
            Storage::Device(state) => state.borrow_mut(),
            Storage::Image { file, .. } => return file.flush(),
        };
        if state.failed {
            return Err(Error::Unavailable);
        }
        let id = state.next;
        state.next = id.checked_add(1).ok_or(Error::Unavailable)?;
        state.failed = true;
        let completion = state.session.flush_sync(id)?;
        state.failed = false;
        if completion.status != Status::Success || completion.bytes != 0 {
            return Err(Error::Io);
        }
        Ok(())
    }

    pub fn write(&self, offset: u64, input: &[u8]) -> Result<(), Error> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        self.validate(offset, input.len())?;
        let mut state = match &self.storage {
            Storage::Device(state) => state.borrow_mut(),
            Storage::Image { file, offset: base } => {
                return file.write(
                    usize::try_from(base + offset).map_err(|_| Error::InvalidRequest)?,
                    input,
                );
            }
        };
        if state.failed {
            return Err(Error::Unavailable);
        }
        let transfer = state.transfer;
        for (index, chunk) in input.chunks(transfer).enumerate() {
            state.mapping.write(0, chunk)?;
            let id = state.next;
            state.next = id.checked_add(1).ok_or(Error::Unavailable)?;
            state.failed = true;
            let completion =
                state
                    .session
                    .write_sync(id, offset + (index * transfer) as u64, 0, chunk.len())?;
            state.failed = false;
            if completion.status != Status::Success || completion.bytes != chunk.len() {
                return Err(Error::Io);
            }
        }
        Ok(())
    }

    pub fn read(&self, offset: u64, output: &mut [u8]) -> Result<(), Error> {
        self.validate(offset, output.len())?;
        let mut state = match &self.storage {
            Storage::Device(state) => state.borrow_mut(),
            Storage::Image { file, offset: base } => {
                return file.read(
                    usize::try_from(base + offset).map_err(|_| Error::InvalidRequest)?,
                    output,
                );
            }
        };
        if state.failed {
            return Err(Error::Unavailable);
        }
        let transfer = state.transfer;
        for (index, chunk) in output.chunks_mut(transfer).enumerate() {
            let id = state.next;
            state.next = id.checked_add(1).ok_or(Error::Unavailable)?;
            state.failed = true;
            let completion =
                state
                    .session
                    .read_sync(id, offset + (index * transfer) as u64, 0, chunk.len())?;
            state.failed = false;
            if completion.status != Status::Success || completion.bytes != chunk.len() {
                return Err(Error::Io);
            }
            state.mapping.read(0, chunk)?;
        }
        Ok(())
    }

    /// Propagates submitted block writes through the cache backing a file-based device.
    pub(crate) fn writeback_image(
        &self,
        ranges: impl Iterator<Item = (u64, usize)>,
    ) -> Result<(), Error> {
        let Storage::Image { file, offset } = &self.storage else {
            return Ok(());
        };
        let mut ranges = ranges.map(|(start, count)| {
            let start = (*offset + start) as usize;
            start..start + count
        });
        let Some(mut pending) = ranges.next() else {
            return Ok(());
        };
        for range in ranges {
            if pending.end == range.start {
                pending.end = range.end;
            } else {
                file.writeback_range(pending.start, pending.end)?;
                pending = range;
            }
        }
        file.writeback_range(pending.start, pending.end)
    }

    /// Writes non-overlapping ranges, combining adjacent ranges and acknowledging each batch together.
    pub(crate) fn write_many(&self, writes: &[(u64, &[u8])]) -> Result<(), Error> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        for &(offset, bytes) in writes {
            self.validate(offset, bytes.len())?;
        }
        let mut ranges: Vec<_> = writes
            .iter()
            .map(|(offset, bytes)| (*offset, offset + bytes.len() as u64))
            .collect();
        ranges.sort_unstable();
        if ranges.windows(2).any(|pair| pair[0].1 > pair[1].0) {
            return Err(Error::InvalidRequest);
        }
        let mut state = match &self.storage {
            Storage::Device(state) => state.borrow_mut(),
            Storage::Image { .. } => {
                for &(offset, bytes) in writes {
                    self.write(offset, bytes)?;
                }
                return Ok(());
            }
        };
        if state.failed {
            return Err(Error::Unavailable);
        }
        let (raw_chunks, merged) = coalesce_writes(writes, state.transfer);
        let batch_size = state.batch.min(4);
        for batch in merged.chunks(batch_size) {
            state
                .next
                .checked_add(batch.len() as u64)
                .filter(|next| *next <= u64::from(u32::MAX) + 1)
                .ok_or(Error::Unavailable)?;
            let mut batch_items = [(0u64, 0usize); 4];
            let mut batch_len = 0;
            for (slot, span) in batch.iter().enumerate() {
                let mut inside = slot * state.transfer;
                for &(_, slice) in &raw_chunks[span.first..span.first + span.count] {
                    state.mapping.write(inside, slice)?;
                    inside += slice.len();
                }
                batch_items[batch_len] = (span.offset, span.length);
                batch_len += 1;
            }
            let batch_items = &batch_items[..batch_len];
            if batch_items.is_empty() {
                continue;
            }
            let base_id = state.next;
            state.next = base_id
                .checked_add(batch_items.len() as u64)
                .ok_or(Error::Unavailable)?;
            state.failed = true;
            let completions = match state.session.write_batch_sync(base_id, batch_items) {
                Ok(completions) => {
                    state.failed = false;
                    completions
                }
                Err(error) => {
                    state.failed = true;
                    return Err(error.into());
                }
            };
            if completions.len() != batch_items.len()
                || completions
                    .iter()
                    .zip(batch_items)
                    .any(|(c, &(_, len))| c.status != Status::Success || c.bytes != len)
            {
                return Err(Error::Io);
            }
        }
        Ok(())
    }

    fn validate(&self, offset: u64, length: usize) -> Result<(), Error> {
        if length == 0
            || !offset.is_multiple_of(self.block_size)
            || !(length as u64).is_multiple_of(self.block_size)
            || offset
                .checked_add(length as u64)
                .is_none_or(|end| end > self.capacity)
        {
            return Err(Error::InvalidRequest);
        }
        Ok(())
    }
}

struct MergedSpan {
    offset: u64,
    length: usize,
    first: usize,
    count: usize,
}

fn coalesce_writes<'a>(
    writes: &[(u64, &'a [u8])],
    transfer: usize,
) -> (Vec<(u64, &'a [u8])>, Vec<MergedSpan>) {
    let mut raw_chunks = Vec::with_capacity(writes.len());
    for &(offset, bytes) in writes {
        for (index, chunk) in bytes.chunks(transfer).enumerate() {
            raw_chunks.push((offset + (index * transfer) as u64, chunk));
        }
    }
    raw_chunks.sort_unstable_by_key(|&(offset, _)| offset);
    let mut merged: Vec<MergedSpan> = Vec::with_capacity(raw_chunks.len());
    for (idx, &(offset, chunk)) in raw_chunks.iter().enumerate() {
        if let Some(prev) = merged.last_mut()
            && prev.offset + prev.length as u64 == offset
            && prev.length + chunk.len() <= transfer
        {
            prev.length += chunk.len();
            prev.count += 1;
        } else {
            merged.push(MergedSpan {
                offset,
                length: chunk.len(),
                first: idx,
                count: 1,
            });
        }
    }
    (raw_chunks, merged)
}
