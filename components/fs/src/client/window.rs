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
    memory::{AtomicPageReader, MappedPages, Permissions},
};

const PAGE_SIZE: usize = 4096;
const MAX_WINDOWS: usize = 64;
pub(super) const MAX_TRANSFER: usize = protocol::MAX_WINDOW_PAGES * PAGE_SIZE;

pub(super) struct DataCache {
    length: Arc<AtomicUsize>,
    status: RefCell<Option<AtomicPageReader>>,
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
            immutable: Cell::new(false),
            windows: RefCell::new(BTreeMap::new()),
            clock: Cell::new(0),
            epoch: Cell::new(None),
        }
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
        let size = usize::try_from(status.load_u64(1).ok_or(Error::InvalidData)?)
            .map_err(|_| Error::InvalidData)?;
        let epoch = status.load_u64(3).ok_or(Error::InvalidData)?;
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
        let end = offset + length.min(state.size.saturating_sub(offset));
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
        let Some(state) = self.state()? else {
            return Ok(None);
        };
        let count = output.len().min(state.size.saturating_sub(offset));
        if self.missing(offset, count, false, state).is_some() {
            return Ok(None);
        }
        let mut done = 0;
        while done < count {
            let window = self
                .find(offset + done, state.epoch, false)
                .ok_or(Error::InvalidData)?;
            let length = (window.end() - offset - done).min(count - done);
            window.read(offset + done, &mut output[done..done + length])?;
            done += length;
        }
        Ok(self
            .state()?
            .filter(|after| after.epoch == state.epoch && after.size == state.size)
            .map(|_| count))
    }

    pub fn write(&self, offset: usize, input: &[u8]) -> Result<Option<usize>, Error> {
        let Some(state) = self.state()? else {
            return Ok(None);
        };
        let end = offset.checked_add(input.len()).ok_or(Error::FileTooLarge)?;
        if end > state.size || self.missing(offset, input.len(), true, state).is_some() {
            return Ok(None);
        }
        let mut done = 0;
        while done < input.len() {
            let window = self
                .find(offset + done, state.epoch, true)
                .ok_or(Error::InvalidData)?;
            let length = (window.end() - offset - done).min(input.len() - done);
            window.write(offset + done, &input[done..done + length])?;
            done += length;
        }
        Ok(self
            .state()?
            .filter(|after| after.epoch == state.epoch && after.size >= end)
            .map(|_| input.len()))
    }

    pub fn receive(
        &self,
        response: ReceivedMessage,
        requested: usize,
        writable: bool,
    ) -> Result<(), Error> {
        let mut response = protocol::response_status(response)?;
        let [size, base, epoch, kind, pages, first] = *response.words() else {
            return Err(Error::InvalidData);
        };
        let (size, base, pages) = (
            usize::try_from(size).map_err(|_| Error::InvalidData)?,
            usize::try_from(base).map_err(|_| Error::InvalidData)?,
            usize::try_from(pages).map_err(|_| Error::InvalidData)?,
        );
        if pages > protocol::MAX_WINDOW_PAGES
            || base != (requested & !(PAGE_SIZE - 1))
            || base.checked_add(pages * PAGE_SIZE).is_none()
            || ((pages == 0) != (requested >= size))
        {
            return Err(Error::InvalidData);
        }
        let shared = kind == protocol::WINDOW_SHARED || kind == protocol::WINDOW_CONTIGUOUS;
        let handles = match kind {
            protocol::WINDOW_SHARED if pages < runtime::ipc::MESSAGE_HANDLES => pages + 1,
            protocol::WINDOW_IMMUTABLE => usize::from(pages != 0),
            protocol::WINDOW_CONTIGUOUS => 1 + usize::from(pages != 0),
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
        if shared {
            let frames = response
                .take_handle(0)
                .ok_or(Error::InvalidData)?
                .downcast::<FrameAllocation>()
                .map_err(|_| Error::InvalidData)?;
            if self.status.borrow().is_none() {
                *self.status.borrow_mut() = Some(AtomicPageReader::new(&frames)?);
            }
        } else {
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

    fn read(&self, offset: usize, output: &mut [u8]) -> Result<(), Error> {
        let mut skip = offset - self.base;
        let mut done = 0;
        for mapping in &self.mappings {
            if skip >= mapping.len() {
                skip -= mapping.len();
                continue;
            }
            let count = (mapping.len() - skip).min(output.len() - done);
            mapping.read(skip, &mut output[done..done + count])?;
            done += count;
            skip = 0;
            if done == output.len() {
                break;
            }
        }
        Ok(())
    }

    fn write(&self, offset: usize, input: &[u8]) -> Result<(), Error> {
        let mut skip = offset - self.base;
        let mut done = 0;
        for mapping in &self.mappings {
            if skip >= mapping.len() {
                skip -= mapping.len();
                continue;
            }
            let count = (mapping.len() - skip).min(input.len() - done);
            mapping.write(skip, &input[done..done + count])?;
            done += count;
            skip = 0;
            if done == input.len() {
                break;
            }
        }
        Ok(())
    }
}

pub(super) fn request(
    offset: usize,
    length: usize,
    writable: bool,
) -> Result<runtime::ipc::Message, Error> {
    Ok(runtime::ipc::Message::new(
        protocol::WINDOW,
        &[offset as u64, length as u64, u64::from(writable)],
    )?)
}
