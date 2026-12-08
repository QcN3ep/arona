// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Client mappings of file-service cache pages.

use crate::{
    Error, protocol,
    records::{COMPLETION_WORDS, STATUS_WORDS},
};
use alloc::{collections::BTreeMap, rc::Rc, sync::Arc, vec::Vec};
use core::{
    cell::{Cell, RefCell},
    sync::atomic::{AtomicUsize, Ordering},
};
use runtime::{
    Memory,
    ipc::ReceivedMessage,
    memory::{AtomicPageReader, AtomicPageWriter, MappedPages, Permissions},
};

const PAGE_SIZE: usize = 4096;
const MAX_WINDOWS: usize = 64;
pub(super) const MAX_TRANSFER: usize = protocol::MAX_WINDOW_PAGES * PAGE_SIZE;

pub(super) struct DataCache {
    length: Arc<AtomicUsize>,
    status: RefCell<Option<(AtomicPageReader, usize)>>,
    completion: RefCell<Option<(AtomicPageReader, usize)>>,
    publisher: RefCell<Option<(AtomicPageWriter, usize)>>,
    immutable: Cell<bool>,
    windows: RefCell<BTreeMap<usize, Rc<Window>>>,
    clock: Cell<u64>,
    epoch: Cell<Option<u64>>,
}

struct Window {
    base: usize,
    byte_len: usize,
    epoch: u64,
    writable: bool,
    mappings: RefCell<Vec<MappedPages>>,
    slices: Vec<crate::FrameSlice>,
    persistent: bool,
    used: Cell<u64>,
}

impl Window {
    fn end(&self) -> usize {
        self.base + self.byte_len
    }

    fn ensure_mapped(&self) -> Result<(), Error> {
        if !self.slices.is_empty() && self.mappings.borrow().is_empty() {
            let permissions = if self.writable {
                Permissions::ReadWrite
            } else {
                Permissions::ReadOnly
            };
            let mut mappings = Vec::with_capacity(self.slices.len());
            for slice in &self.slices {
                mappings.push(MappedPages::map(
                    &slice.frames,
                    slice.first,
                    slice.pages,
                    permissions,
                )?);
            }
            *self.mappings.borrow_mut() = mappings;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct State {
    size: usize,
    epoch: u64,
    can_grow: bool,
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
        status: &runtime::Handle<Memory>,
        status_offset: usize,
        completion: &runtime::Handle<Memory>,
        completion_offset: usize,
    ) -> Result<(), Error> {
        record_code(1 | ((status_offset as u64) << 8), 1, STATUS_WORDS)?;
        record_code(1 | ((completion_offset as u64) << 8), 1, COMPLETION_WORDS)?;
        let status = AtomicPageReader::new(status)?;
        let completion = AtomicPageReader::new(completion)?;
        self.publisher.borrow_mut().take();
        *self.status.borrow_mut() = Some((status, status_offset));
        *self.completion.borrow_mut() = Some((completion, completion_offset));
        Ok(())
    }

    pub fn has_status(&self) -> bool {
        self.status.borrow().is_some()
    }

    pub fn metadata(&self) -> Result<Option<crate::Metadata>, Error> {
        let status = self.status.borrow();
        let Some((status, offset)) = status.as_ref() else {
            return Ok(None);
        };
        let sequence = status.load_u64(*offset).ok_or(Error::InvalidData)?;
        let policy = status
            .load_u64(*offset + protocol::STATUS_METADATA_POLICY)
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
                .load_u64(*offset + protocol::STATUS_METADATA + index)
                .ok_or(Error::InvalidData)?
                .to_le_bytes();
        }
        if status.load_u64(*offset) != Some(sequence)
            || status.load_u64(*offset + protocol::STATUS_METADATA_POLICY) != Some(policy)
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
        let Some((status, offset)) = status.as_ref() else {
            return Ok(self.immutable.get().then(|| State {
                size: self.length.load(Ordering::Relaxed),
                epoch: 0,
                can_grow: false,
            }));
        };
        let sequence = status.load_u64(*offset).ok_or(Error::InvalidData)?;
        if sequence & 1 != 0 {
            return Ok(None);
        }
        let mut size = usize::try_from(status.load_u64(*offset + 1).ok_or(Error::InvalidData)?)
            .map_err(|_| Error::InvalidData)?;
        let epoch = status.load_u64(*offset + 3).ok_or(Error::InvalidData)?;
        let limit = status.load_u64(*offset + 4).ok_or(Error::InvalidData)? as usize;
        let policy = status
            .load_u64(*offset + protocol::STATUS_METADATA_POLICY)
            .ok_or(Error::InvalidData)?;
        let mut stale = false;
        if let Some((completion, offset)) = self.completion.borrow().as_ref() {
            let word = completion.load_u64(*offset).ok_or(Error::InvalidData)?;
            stale = word == u64::MAX || completion.load_u64(*offset + 1) != Some(epoch);
            if !stale {
                size = size.max((word as usize).min(limit));
            }
        }
        if stale {
            self.observe_epoch(epoch);
            return Ok(None);
        }
        if status.load_u64(*offset) != Some(sequence) {
            return Ok(None);
        }
        self.length.store(size, Ordering::Relaxed);
        self.observe_epoch(epoch);
        Ok(Some(State {
            size,
            epoch,
            can_grow: policy & protocol::STATUS_LOCAL_GROWTH != 0,
        }))
    }

    pub fn mapping_state(&self) -> Result<Option<(usize, u64)>, Error> {
        loop {
            let status = self.status.borrow();
            let (status, offset) = status.as_ref().ok_or(Error::InvalidData)?;
            let first = status.load_u64(*offset).ok_or(Error::InvalidData)?;
            if first & 1 == 0 {
                let state = self.state()?;
                let generation = status.load_u64(*offset + 2).ok_or(Error::InvalidData)?;
                if status.load_u64(*offset) == Some(first) {
                    return Ok(state.map(|state| (state.size, generation)));
                }
            }
            core::hint::spin_loop();
        }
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

    fn find(
        &self,
        offset: usize,
        epoch: u64,
        writable: bool,
        persistent: bool,
    ) -> Option<Rc<Window>> {
        let window = self
            .windows
            .borrow()
            .range(..=offset)
            .rev()
            .map(|(_, window)| window)
            .find(|window| {
                window.epoch == epoch
                    && (!writable || window.writable)
                    && (!persistent || window.persistent)
                    && offset < window.end()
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
            match self.find(next, state.epoch, writable, false) {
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
        Ok(self
            .first_missing(offset, length, writable)?
            .unwrap_or(offset))
    }

    pub fn first_missing(
        &self,
        offset: usize,
        length: usize,
        writable: bool,
    ) -> Result<Option<usize>, Error> {
        Ok(match self.state()? {
            Some(state) => self.missing(offset, length, writable, state),
            None => Some(offset),
        })
    }

    pub fn size(&self) -> Result<Option<usize>, Error> {
        Ok(self.state()?.map(|state| state.size))
    }

    pub fn can_grow(&self) -> Result<bool, Error> {
        Ok(self.state()?.is_some_and(|state| state.can_grow))
    }

    pub fn with_cached_window<R>(
        &self,
        offset: usize,
        writable: bool,
        f: impl FnOnce(&runtime::Handle<Memory>, u64, usize, usize, bool, usize, u64, bool) -> R,
    ) -> Option<R> {
        let state = self.state().ok()??;
        let window = self.find(offset, state.epoch, writable, false)?;
        if window.slices.len() == 1 {
            let s = &window.slices[0];
            Some(f(
                &s.frames,
                s.first,
                window.base,
                window.byte_len,
                window.writable,
                state.size,
                state.epoch,
                state.can_grow,
            ))
        } else {
            None
        }
    }

    pub fn commit_length(&self, epoch: u64, end: usize) -> Result<bool, Error> {
        self.commit(epoch, end)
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
        let Some((publisher, offset)) = publisher.as_ref() else {
            return Ok(false);
        };
        let mut old = publisher.load_u64(*offset).ok_or(Error::InvalidData)?;
        loop {
            if old == u64::MAX || publisher.load_u64(*offset + 1) != Some(epoch) {
                return Ok(false);
            }
            let size = (old as usize).max(end);
            let observed = publisher
                .compare_exchange_u64(*offset, old, size as u64)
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
        if self.state()?.is_none() {
            self.publisher.borrow_mut().take();
            self.completion.borrow_mut().take();
        }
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
            .filter(|end| !writable || *end <= i64::MAX as usize)
            .ok_or(Error::FileTooLarge)?;
        if writable && !state.can_grow && offset + length > state.size {
            return Ok(None);
        }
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
                .find(offset + done, state.epoch, writable, false)
                .ok_or(Error::InvalidData)?;
            window.ensure_mapped()?;
            let mut skip = offset + done - window.base;
            let mappings = window.mappings.borrow();
            for mapping in &*mappings {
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

    pub fn mapped_slice(
        &self,
        offset: usize,
        writable: bool,
    ) -> Result<Option<crate::FrameSlice>, Error> {
        self.prepare_mapping(writable);
        let Some(state) = self.state()? else {
            return Ok(None);
        };
        let Some(window) = self.find(offset, state.epoch, writable, true) else {
            return Ok(None);
        };
        let mut base = window.base;
        for slice in &window.slices {
            if (base..base + slice.pages as usize * PAGE_SIZE).contains(&offset) {
                let mut slice = slice.clone();
                slice.base = base;
                return Ok(Some(slice));
            }
            base += slice.pages as usize * PAGE_SIZE;
        }
        Ok(None)
    }

    pub fn mapping_request(
        &self,
        offset: usize,
        writable: bool,
    ) -> Result<runtime::ipc::Message, Error> {
        self.prepare_mapping(writable);
        let mut message = self.request(offset, MAX_TRANSFER, writable)?;
        let words = message.words().to_vec();
        message = runtime::ipc::Message::new(
            protocol::WINDOW,
            &[
                words[0],
                words[1].min((i64::MAX as usize).saturating_sub(offset) as u64),
                words[2] | 2,
                words[3],
                words[4],
            ],
        )?;
        Ok(message)
    }

    fn prepare_mapping(&self, writable: bool) {
        if !writable {
            self.windows
                .borrow_mut()
                .retain(|_, window| window.persistent || !window.writable);
        }
    }

    pub fn receive(
        &self,
        response: ReceivedMessage,
        requested: usize,
        writable: bool,
    ) -> Result<(), Error> {
        self.receive_mode(response, requested, writable, false)
    }

    pub fn receive_mapping(
        &self,
        response: ReceivedMessage,
        requested: usize,
        writable: bool,
    ) -> Result<(), Error> {
        self.receive_mode(response, requested, writable, true)
    }

    fn receive_mode(
        &self,
        response: ReceivedMessage,
        requested: usize,
        writable: bool,
        persistent: bool,
    ) -> Result<(), Error> {
        let mut response = protocol::response_status(response)?;
        let [size, base, epoch, kind, pages, first, status, completion] = *response.words() else {
            return Err(Error::InvalidData);
        };
        let (status, status_offset) = record_code(status, 1, STATUS_WORDS)?;
        let (completion, completion_offset) = record_code(completion, 2, COMPLETION_WORDS)?;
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
        let shared = kind == protocol::WINDOW_CONTIGUOUS;
        if !(shared || kind == protocol::WINDOW_IMMUTABLE && status == 0 && completion == 0) {
            return Err(Error::InvalidData);
        }
        let handles = status as usize + usize::from(completion != 0) + usize::from(pages != 0);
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
        let byte_len = pages * PAGE_SIZE;
        let mut mappings = RefCell::new(Vec::new());
        let mut slices = Vec::new();
        if pages != 0 {
            let frames = response
                .take_handle(0)
                .ok_or(Error::InvalidData)?
                .downcast::<Memory>()
                .map_err(|_| Error::InvalidData)?;
            if !persistent {
                mappings.get_mut().push(MappedPages::map(
                    &frames,
                    first,
                    pages as u64,
                    permissions,
                )?);
            }
            let mut slice = crate::FrameSlice::new(frames, first, pages as u64)?;
            slice.base = base;
            slices.push(slice);
        }
        if status != 0 {
            let frames = response
                .take_handle(0)
                .ok_or(Error::InvalidData)?
                .downcast::<Memory>()
                .map_err(|_| Error::InvalidData)?;
            *self.status.borrow_mut() = Some((AtomicPageReader::new(&frames)?, status_offset));
        }
        if completion != 0 {
            let frames = response
                .take_handle(0)
                .ok_or(Error::InvalidData)?
                .downcast::<Memory>()
                .map_err(|_| Error::InvalidData)?;
            if completion == 2 {
                *self.publisher.borrow_mut() =
                    Some((AtomicPageWriter::map(&frames)?, completion_offset));
            }
            *self.completion.borrow_mut() =
                Some((AtomicPageReader::new(&frames)?, completion_offset));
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
                    byte_len,
                    epoch,
                    writable,
                    mappings,
                    slices,
                    persistent,
                    used: Cell::new(used),
                }),
            );
        }
        Ok(())
    }
}

fn record_code(code: u64, maximum: u64, words: usize) -> Result<(u64, usize), Error> {
    let kind = code & 255;
    let offset = usize::try_from(code >> 8).map_err(|_| Error::InvalidData)?;
    if kind > maximum
        || kind == 0 && code != 0
        || !offset.is_multiple_of(words)
        || offset > 512 - words
    {
        return Err(Error::InvalidData);
    }
    Ok((kind, offset))
}
