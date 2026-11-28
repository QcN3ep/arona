// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Client mappings of file-service cache pages.

use crate::{Error, protocol};
use alloc::{collections::BTreeMap, rc::Rc, sync::Arc, vec::Vec};
use core::{
    cell::{Cell, RefCell},
    sync::atomic::{AtomicUsize, Ordering},
};
use runtime::{
    FrameAllocation,
    ipc::ReceivedMessage,
    memory::{AtomicPageReader, AtomicPageWriter, MappedPages, Permissions},
};

const PAGE_SIZE: usize = 4096;
const MAX_WINDOWS: usize = 64;
pub(super) const MAX_TRANSFER: usize = protocol::MAX_WINDOW_PAGES * PAGE_SIZE;

pub(super) struct DataCache {
    length: Arc<AtomicUsize>,
    status: RefCell<Option<AtomicPageReader>>,
    completion: RefCell<Option<AtomicPageReader>>,
    publisher: RefCell<Option<AtomicPageWriter>>,
    immutable: Cell<bool>,
    windows: RefCell<BTreeMap<usize, Rc<Window>>>,
    clock: Cell<u64>,
    epoch: Cell<Option<u64>>,
}

struct Window {
    base: usize,
    epoch: u64,
    writable: bool,
    mappings: Vec<MappedPages>,
    used: Cell<u64>,
}

#[derive(Clone, Copy)]
struct State {
    size: usize,
    epoch: u64,
}

impl DataCache {
    pub fn new(length: Arc<AtomicUsize>) -> Self {
        Self {
            length,
            status: RefCell::new(None),
            completion: RefCell::new(None),
            publisher: RefCell::new(None),
            immutable: Cell::new(false),
            windows: RefCell::new(BTreeMap::new()),
            clock: Cell::new(0),
            epoch: Cell::new(None),
        }
    }

    pub fn install_status(
        &self,
        status: &runtime::Handle<FrameAllocation>,
        completion: &runtime::Handle<FrameAllocation>,
    ) -> Result<(), Error> {
        *self.status.borrow_mut() = Some(AtomicPageReader::new(status)?);
        *self.completion.borrow_mut() = Some(AtomicPageReader::new(completion)?);
        Ok(())
    }

    pub fn metadata(&self) -> Result<Option<crate::Metadata>, Error> {
        let status = self.status.borrow();
        let Some(status) = status.as_ref() else {
            return Ok(None);
        };
        let sequence = status.load_u64(0).ok_or(Error::InvalidData)?;
        let policy = status
            .load_u64(protocol::STATUS_METADATA_POLICY)
            .ok_or(Error::InvalidData)?;
        if sequence & 1 != 0 || policy & protocol::STATUS_METADATA_VALID == 0 {
            return Ok(None);
        }
        let Some(state) = self.state()? else {
            return Ok(None);
        };
        let mut bytes = [0; crate::Metadata::SIZE];
        for (index, bytes) in bytes.as_chunks_mut::<8>().0.iter_mut().enumerate() {
            *bytes = status
                .load_u64(protocol::STATUS_METADATA + index)
                .ok_or(Error::InvalidData)?
                .to_le_bytes();
        }
        if status.load_u64(0) != Some(sequence)
            || status.load_u64(protocol::STATUS_METADATA_POLICY) != Some(policy)
        {
            return Ok(None);
        }
        let mut metadata = crate::Metadata::decode(&bytes).map_err(|_| Error::InvalidData)?;
        metadata.size = state.size as u64;
        let allocation_unit = policy >> 32;
        if allocation_unit != 0 {
            if !allocation_unit.is_multiple_of(512) {
                return Err(Error::InvalidData);
            }
            metadata.blocks = metadata.size.div_ceil(allocation_unit) * (allocation_unit / 512);
        }
        Ok(Some(metadata))
    }

    fn state(&self) -> Result<Option<State>, Error> {
        let status = self.status.borrow();
        let Some(status) = status.as_ref() else {
            return Ok(self.immutable.get().then(|| State {
                size: self.length.load(Ordering::Relaxed),
                epoch: 0,
            }));
        };
        let sequence = status.load_u64(0).ok_or(Error::InvalidData)?;
        if sequence & 1 != 0 {
            return Ok(None);
        }
        let mut size = usize::try_from(status.load_u64(1).ok_or(Error::InvalidData)?)
            .map_err(|_| Error::InvalidData)?;
        let epoch = status.load_u64(3).ok_or(Error::InvalidData)?;
        let limit = status.load_u64(4).ok_or(Error::InvalidData)? as usize;
        if let Some(completion) = self.completion.borrow().as_ref() {
            let word = completion.load_u64(0).ok_or(Error::InvalidData)?;
            if word >> 32 != epoch {
                return Ok(None);
            }
            size = size.max((word as u32 as usize).min(limit));
        }
        if status.load_u64(0) != Some(sequence) {
            return Ok(None);
        }
        self.length.store(size, Ordering::Relaxed);
        self.observe_epoch(epoch);
        Ok(Some(State { size, epoch }))
    }

    fn observe_epoch(&self, epoch: u64) {
        if self
            .epoch
            .replace(Some(epoch))
            .is_some_and(|previous| previous != epoch)
        {
            self.windows.borrow_mut().clear();
        }
    }

    fn find(&self, offset: usize, epoch: u64, writable: bool) -> Option<Rc<Window>> {
        let window = self
            .windows
            .borrow()
            .range(..=offset)
            .rev()
            .map(|(_, window)| window)
            .find(|window| {
                window.epoch == epoch && (!writable || window.writable) && offset < window.end()
            })?
            .clone();
        let clock = self.clock.get().wrapping_add(1);
        self.clock.set(clock);
        window.used.set(clock);
        Some(window)
    }

    fn missing(&self, offset: usize, length: usize, writable: bool, state: State) -> Option<usize> {
        let end = offset
            + if writable {
                length
            } else {
                length.min(state.size.saturating_sub(offset))
            };
        let mut next = offset;
        while next < end {
            match self.find(next, state.epoch, writable) {
                Some(window) => next = window.end().min(end),
                None => return Some(next),
            }
        }
        None
    }

    pub fn next_missing(
        &self,
        offset: usize,
        length: usize,
        writable: bool,
    ) -> Result<usize, Error> {
        Ok(match self.state()? {
            Some(state) => self
                .missing(offset, length, writable, state)
                .unwrap_or(offset),
            None => offset,
        })
    }

    pub fn size(&self) -> Result<Option<usize>, Error> {
        Ok(self.state()?.map(|state| state.size))
    }

    pub fn read(&self, offset: usize, output: &mut [u8]) -> Result<Option<usize>, Error> {
        let mut done = 0;
        let mut error = None;
        let result =
            self.copy_mapped(
                offset,
                output.len(),
                false,
                |mapping, start, length| match mapping.read(start, &mut output[done..done + length])
                {
                    Ok(()) => {
                        done += length;
                        length
                    }
                    Err(failure) => {
                        error = Some(failure);
                        0
                    }
                },
            )?;
        if let Some(error) = error {
            return Err(error.into());
        }
        Ok(result)
    }

    pub fn write(&self, offset: usize, input: &[u8]) -> Result<Option<usize>, Error> {
        let mut done = 0;
        let mut error = None;
        let result =
            self.copy_mapped(
                offset,
                input.len(),
                true,
                |mapping, start, length| match mapping.write(start, &input[done..done + length]) {
                    Ok(()) => {
                        done += length;
                        length
                    }
                    Err(failure) => {
                        error = Some(failure);
                        0
                    }
                },
            )?;
        if let Some(error) = error {
            return Err(error.into());
        }
        Ok(result)
    }

    fn commit(&self, epoch: u64, end: usize) -> Result<bool, Error> {
        let publisher = self.publisher.borrow();
        let Some(publisher) = publisher.as_ref() else {
            return Ok(false);
        };
        let mut old = publisher.load_u64(0).ok_or(Error::InvalidData)?;
        loop {
            if old >> 32 != epoch {
                return Ok(false);
            }
            let size = (old as u32 as usize).max(end);
            let observed = publisher
                .compare_exchange_u64(0, old, (epoch << 32) | size as u64)
                .ok_or(Error::InvalidData)?;
            if observed == old {
                self.length.store(size, Ordering::Relaxed);
                return Ok(true);
            }
            old = observed;
        }
    }

    pub fn request(
        &self,
        offset: usize,
        length: usize,
        writable: bool,
    ) -> Result<runtime::ipc::Message, Error> {
        Ok(runtime::ipc::Message::new(
            protocol::WINDOW,
            &[
                offset as u64,
                length as u64,
                u64::from(writable),
                u64::from(self.status.borrow().is_some()),
                if self.publisher.borrow().is_some() {
                    2
                } else {
                    u64::from(self.completion.borrow().is_some())
                },
            ],
        )?)
    }

    pub fn copy_mapped(
        &self,
        offset: usize,
        length: usize,
        writable: bool,
        mut copy: impl FnMut(&MappedPages, usize, usize) -> usize,
    ) -> Result<Option<usize>, Error> {
        let Some(state) = self.state()? else {
            return Ok(None);
        };
        offset
            .checked_add(length)
            .filter(|end| !writable || *end <= 2 * 1024 * 1024 * 1024)
            .ok_or(Error::FileTooLarge)?;
        let count = if writable {
            length
        } else {
            length.min(state.size.saturating_sub(offset))
        };
        if self.missing(offset, count, writable, state).is_some() {
            return Ok(None);
        }
        let mut done = 0;
        while done < count {
            let window = self
                .find(offset + done, state.epoch, writable)
                .ok_or(Error::InvalidData)?;
            let mut skip = offset + done - window.base;
            for mapping in &window.mappings {
                if skip >= mapping.len() {
                    skip -= mapping.len();
                    continue;
                }
                let span = (mapping.len() - skip).min(count - done);
                let copied = copy(mapping, skip, span);
                if copied > span {
                    return Err(Error::InvalidData);
                }
                done += copied;
                skip = 0;
                if copied < span || done == count {
                    break;
                }
            }
            if done < count && offset + done < window.end() {
                break;
            }
        }
        if writable && done != 0 {
            Ok(self.commit(state.epoch, offset + done)?.then_some(done))
        } else {
            Ok(self
                .state()?
                .filter(|after| after.epoch == state.epoch)
                .map(|_| done))
        }
    }

    pub fn receive(
        &self,
        response: ReceivedMessage,
        requested: usize,
        writable: bool,
    ) -> Result<(), Error> {
        let mut response = protocol::response_status(response)?;
        let [size, base, epoch, kind, pages, first, status, completion] = *response.words() else {
            return Err(Error::InvalidData);
        };
        let (size, base, pages) = (
            usize::try_from(size).map_err(|_| Error::InvalidData)?,
            usize::try_from(base).map_err(|_| Error::InvalidData)?,
            usize::try_from(pages).map_err(|_| Error::InvalidData)?,
        );
        if pages > protocol::MAX_WINDOW_PAGES
            || !base.is_multiple_of(PAGE_SIZE)
            || base > requested
            || requested.saturating_sub(base) >= pages.max(1) * PAGE_SIZE
            || base.checked_add(pages * PAGE_SIZE).is_none()
            || (!writable && ((pages == 0) != (requested >= size)))
            || status > 1
            || completion > 2
        {
            return Err(Error::InvalidData);
        }
        let shared = kind == protocol::WINDOW_SHARED || kind == protocol::WINDOW_CONTIGUOUS;
        let handles = match kind {
            protocol::WINDOW_SHARED => pages + status as usize + usize::from(completion != 0),
            protocol::WINDOW_IMMUTABLE if status == 0 && completion == 0 => usize::from(pages != 0),
            protocol::WINDOW_CONTIGUOUS => {
                status as usize + usize::from(completion != 0) + usize::from(pages != 0)
            }
            _ => return Err(Error::InvalidData),
        };
        if response.handles().len() != handles
            || (kind != protocol::WINDOW_CONTIGUOUS && first != 0)
            || (writable && kind == protocol::WINDOW_IMMUTABLE)
        {
            return Err(Error::InvalidData);
        }
        let permissions = if writable {
            Permissions::ReadWrite
        } else {
            Permissions::ReadOnly
        };
        let mut mappings = Vec::with_capacity(if kind == protocol::WINDOW_SHARED {
            pages
        } else {
            1
        });
        if pages != 0 {
            let segments = if kind == protocol::WINDOW_SHARED {
                pages
            } else {
                1
            };
            for _ in 0..segments {
                let frames = response
                    .take_handle(0)
                    .ok_or(Error::InvalidData)?
                    .downcast::<FrameAllocation>()
                    .map_err(|_| Error::InvalidData)?;
                let mapped = if kind == protocol::WINDOW_SHARED {
                    1
                } else {
                    pages as u64
                };
                mappings.push(MappedPages::map(&frames, first, mapped, permissions)?);
            }
        }
        if status != 0 {
            let frames = response
                .take_handle(0)
                .ok_or(Error::InvalidData)?
                .downcast::<FrameAllocation>()
                .map_err(|_| Error::InvalidData)?;
            *self.status.borrow_mut() = Some(AtomicPageReader::new(&frames)?);
        }
        if completion != 0 {
            let frames = response
                .take_handle(0)
                .ok_or(Error::InvalidData)?
                .downcast::<FrameAllocation>()
                .map_err(|_| Error::InvalidData)?;
            if completion == 2 {
                *self.publisher.borrow_mut() = Some(AtomicPageWriter::map(&frames)?);
            }
            *self.completion.borrow_mut() = Some(AtomicPageReader::new(&frames)?);
        }
        if !shared {
            self.immutable.set(true);
        }
        self.length.store(size, Ordering::Relaxed);
        self.observe_epoch(epoch);
        if pages != 0 {
            let mut windows = self.windows.borrow_mut();
            if !windows.contains_key(&base) && windows.len() == MAX_WINDOWS {
                let oldest = *windows
                    .iter()
                    .min_by_key(|(_, window)| window.used.get())
                    .unwrap()
                    .0;
                windows.remove(&oldest);
            }
            let used = self.clock.get().wrapping_add(1);
            self.clock.set(used);
            windows.insert(
                base,
                Rc::new(Window {
                    base,
                    epoch,
                    writable,
                    mappings,
                    used: Cell::new(used),
                }),
            );
        }
        Ok(())
    }
}

impl Window {
    fn end(&self) -> usize {
        self.base + self.mappings.iter().map(MappedPages::len).sum::<usize>()
    }
}
