// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Bounded disk access over block device sessions.

use alloc::vec::Vec;
use core::cell::RefCell;
use devmgr::block::{Session, Status};
use runtime::{
    FrameAllocation, Handle, Rights, Task,
    memory::{MappedPages, Permissions},
    thread,
};

use crate::Error;

/// Largest on-disk filesystem block supported by the filesystem backends.
pub const MAX_BLOCK_SIZE: usize = 4096;

pub struct Disk {
    state: RefCell<State>,
    capacity: u64,
    block_size: u64,
    read_only: bool,
    flush: bool,
    volumes: RefCell<Vec<(u64, u64)>>,
}

struct State {
    session: Session,
    buffer: Handle<FrameAllocation>,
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
        Ok(Self {
            state: RefCell::new(State {
                session,
                buffer,
                mapping,
                transfer,
                batch,
                next: 1,
                failed: false,
            }),
            capacity: info.capacity,
            block_size: u64::from(info.block_size),
            read_only: info.read_only,
            flush: info.flush,
            volumes: RefCell::new(Vec::new()),
        })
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
        let mut state = self.state.borrow_mut();
        if state.failed {
            return Err(Error::Unavailable);
        }
        let id = state.next;
        state.next = id.checked_add(1).ok_or(Error::Unavailable)?;
        state.failed = true;
        state.session.flush(id)?;
        state.complete(id, 0)
    }

    pub fn write(&self, offset: u64, input: &[u8]) -> Result<(), Error> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        self.validate(offset, input.len())?;
        let mut state = self.state.borrow_mut();
        if state.failed {
            return Err(Error::Unavailable);
        }
        let transfer = state.transfer;
        for (index, chunk) in input.chunks(transfer).enumerate() {
            state.mapping.write(0, chunk)?;
            let id = state.next;
            state.next = id.checked_add(1).ok_or(Error::Unavailable)?;
            state.failed = true;
            state.session.write(
                id,
                offset + (index * transfer) as u64,
                &state.buffer,
                0,
                chunk.len(),
            )?;
            state.complete(id, chunk.len())?;
        }
        Ok(())
    }

    pub fn read(&self, offset: u64, output: &mut [u8]) -> Result<(), Error> {
        self.validate(offset, output.len())?;
        let mut state = self.state.borrow_mut();
        if state.failed {
            return Err(Error::Unavailable);
        }
        let transfer = state.transfer;
        for (index, chunk) in output.chunks_mut(transfer).enumerate() {
            let id = state.next;
            state.next = id.checked_add(1).ok_or(Error::Unavailable)?;
            state.failed = true;
            state.session.read(
                id,
                offset + (index * transfer) as u64,
                &state.buffer,
                0,
                chunk.len(),
            )?;
            state.complete(id, chunk.len())?;
            state.mapping.read(0, chunk)?;
        }
        Ok(())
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
        let mut state = self.state.borrow_mut();
        if state.failed {
            return Err(Error::Unavailable);
        }
        let mut merged: Vec<(u64, Vec<u8>)> = Vec::new();
        for &(offset, bytes) in writes {
            for (index, bytes) in bytes.chunks(state.transfer).enumerate() {
                let offset = offset + (index * state.transfer) as u64;
                if let Some((previous, data)) = merged.last_mut()
                    && *previous + data.len() as u64 == offset
                    && data.len() + bytes.len() <= state.transfer
                {
                    data.extend_from_slice(bytes);
                } else {
                    merged.push((offset, bytes.to_vec()));
                }
            }
        }
        for batch in merged.chunks(state.batch) {
            state
                .next
                .checked_add(batch.len() as u64)
                .filter(|next| *next <= u64::from(u32::MAX) + 1)
                .ok_or(Error::Unavailable)?;
            let mut pending = Vec::with_capacity(batch.len());
            let mut failure = None;
            for (index, (offset, bytes)) in batch.iter().enumerate() {
                let buffer_offset = index * state.transfer;
                if let Err(error) = state.mapping.write(buffer_offset, bytes) {
                    failure = Some(error.into());
                    break;
                }
                let id = state.next;
                state.next = id.checked_add(1).ok_or(Error::Unavailable)?;
                match state
                    .session
                    .write(id, *offset, &state.buffer, buffer_offset, bytes.len())
                {
                    Ok(()) => pending.push((id, bytes.len())),
                    Err(error) => {
                        state.failed |= matches!(error, devmgr::Error::Call(_));
                        failure = Some(error.into());
                        break;
                    }
                }
            }
            let uncertain = state.failed;
            let completion = if pending.is_empty() {
                Ok(())
            } else {
                state.complete_many(&pending)
            };
            state.failed |= uncertain;
            completion?;
            if let Some(error) = failure {
                return Err(error);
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

impl State {
    fn complete(&mut self, id: u64, length: usize) -> Result<(), Error> {
        self.complete_many(&[(id, length)])
    }

    fn complete_many(&mut self, pending: &[(u64, usize)]) -> Result<(), Error> {
        self.failed = true;
        let deadline = thread::now_ns()?
            .checked_add(10_000_000_000)
            .ok_or(Error::Unavailable)?;
        let ids: Vec<_> = pending.iter().map(|&(id, _)| id).collect();
        let completions = self.session.acknowledge_many(&ids, Some(deadline))?;
        self.failed = false;
        if completions
            .iter()
            .zip(pending)
            .any(|(completion, &(_, length))| {
                completion.status != Status::Success || completion.bytes != length
            })
        {
            return Err(Error::Io);
        }
        Ok(())
    }
}
