// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Inode caches shared by ordinary I/O and mapped files, with writeback at synchronization boundaries.

use crate::{
    Attributes, DirEntry, Error, Metadata, ReadAt, Statistics, backend,
    content::{BLOCK_SIZE, Content, PAGE_SIZE},
    protocol,
    records::{Record, RecordGrant, RecordPool},
};
use alloc::{
    boxed::Box,
    collections::BTreeMap,
    rc::{Rc, Weak},
    vec::Vec,
};
use core::cell::{Cell, RefCell};
use runtime::{Handle, Memory, Task};

/// Budget for reconstructible blocks; active client grants may pin additional blocks.
const MAX_BLOCKS: usize = 1024;
const MAX_FILES: usize = 512;
type Files = RefCell<BTreeMap<(u64, u64), Rc<Cached>>>;

#[derive(Default)]
pub(crate) struct Cache {
    files: Rc<Files>,
    clock: Rc<Cell<u64>>,
    next_revision: Rc<Cell<u64>>,
    resident: Rc<Cell<usize>>,
    reclaim_at: Rc<Cell<usize>>,
    reclaimed: Cell<u64>,
}

pub(crate) struct Cached {
    file: Box<dyn backend::File>,
    content: Rc<RefCell<Content>>,
    shared: bool,
    metadata: Cell<Metadata>,
    metadata_unit: Cell<usize>,
    seals: Cell<Option<u32>>,
    state: RefCell<State>,
    next_revision: Rc<Cell<u64>>,
    files: Weak<Files>,
    clock: Rc<Cell<u64>>,
    used: Cell<u64>,
    resident: Rc<Cell<usize>>,
    reclaim_at: Rc<Cell<usize>>,
}

#[derive(Default)]
struct State {
    status: Vec<Record>,
    completion: Vec<Record>,
    reserved: usize,
    generation: u64,
    window_epoch: u64,
    revision: u64,
    writable_mapped: bool,
    growth_shared: bool,
}

// REFERENCE: https://docs.kernel.org/locking/seqlock.html
fn write_status(
    writer: &Record,
    length: u64,
    generation: u64,
    window_epoch: u64,
    reserved: usize,
    metadata: Metadata,
    metadata_policy: u64,
) {
    let sequence = writer.load_u64(0).unwrap_or(0);
    writer.store_u64(0, sequence.wrapping_add(1));
    core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
    writer.store_u64(1, length);
    writer.store_u64(2, generation);
    writer.store_u64(3, window_epoch);
    writer.store_u64(4, reserved as u64);
    writer.store_u64(protocol::STATUS_METADATA_POLICY, metadata_policy);
    for (index, bytes) in metadata.encode().as_chunks::<8>().0.iter().enumerate() {
        writer.store_u64(
            protocol::STATUS_METADATA + index,
            u64::from_le_bytes(*bytes),
        );
    }
    writer.store_u64(0, sequence.wrapping_add(2));
}

impl State {
    fn complete(&mut self, mut length: usize, epoch: u64, reset: bool) -> Result<usize, Error> {
        let retire = epoch != self.window_epoch || reset;
        for writer in &self.completion {
            let mut old = writer.load_u64(0).ok_or(Error::InvalidData)?;
            loop {
                if !reset && old != u64::MAX {
                    length = length.max((old as usize).min(self.reserved));
                }
                // Sealing the old record makes concurrent publishers retry with a fresh grant.
                let value = if retire { u64::MAX } else { length as u64 };
                let observed = writer
                    .compare_exchange_u64(0, old, value)
                    .ok_or(Error::InvalidData)?;
                if observed == old {
                    break;
                }
                old = observed;
            }
        }
        if retire {
            self.completion.clear();
        }
        Ok(length)
    }

    fn publish_status(&self, length: usize, metadata: Metadata, unit: usize) {
        for writer in &self.status {
            write_status(
                writer,
                length as u64,
                self.generation,
                self.window_epoch,
                self.reserved,
                metadata,
                protocol::STATUS_METADATA_VALID
                    | ((unit as u64) << 32)
                    | if self.growth_shared {
                        0
                    } else {
                        protocol::STATUS_LOCAL_GROWTH
                    },
            );
        }
    }
}

fn next_revision(counter: &Cell<u64>) -> u64 {
    let next = counter.get().max(1).saturating_add(1);
    counter.set(next);
    next
}

impl Cache {
    pub(crate) fn wrap(
        &self,
        file: Box<dyn backend::File>,
    ) -> Result<Box<dyn backend::File>, Error> {
        self.wrap_with_seals(file, None)
    }

    pub(crate) fn wrap_with_seals(
        &self,
        file: Box<dyn backend::File>,
        seals: Option<u32>,
    ) -> Result<Box<dyn backend::File>, Error> {
        self.reclaim()?;
        let metadata = file.metadata()?;
        if crate::FileType::from_mode(metadata.mode) != crate::FileType::Regular {
            return Ok(file);
        }
        let key = (metadata.device, metadata.inode);
        if let Some(entry) = self.files.borrow().get(&key) {
            entry.touch();
            return Ok(Box::new(Rc::clone(entry)));
        }
        let shared = file.shared_content();
        let metadata_unit = if shared.is_some() && file.hugepage_size() == 0 {
            PAGE_SIZE
        } else {
            file.metadata_allocation_unit()
        };
        let content = match shared.as_ref() {
            Some(content) => Rc::clone(content),
            None => {
                let mut content = Content::default();
                content.resize(file.len())?;
                Rc::new(RefCell::new(content))
            }
        };
        let length = file.len();
        let entry = Rc::new(Cached {
            file,
            content,
            shared: shared.is_some(),
            metadata: Cell::new(metadata),
            metadata_unit: Cell::new(metadata_unit),
            seals: Cell::new(seals),
            state: RefCell::new(State {
                revision: next_revision(&self.next_revision),
                reserved: length,
                ..State::default()
            }),
            next_revision: Rc::clone(&self.next_revision),
            files: Rc::downgrade(&self.files),
            clock: Rc::clone(&self.clock),
            used: Cell::new(0),
            resident: Rc::clone(&self.resident),
            reclaim_at: Rc::clone(&self.reclaim_at),
        });
        entry.touch();
        self.files.borrow_mut().insert(key, Rc::clone(&entry));
        Ok(Box::new(entry))
    }

    pub(crate) fn reclaim(&self) -> Result<(), Error> {
        if self.clock.get().wrapping_sub(self.reclaimed.get()) < 128 {
            return Ok(());
        }
        self.reclaimed.set(self.clock.get());
        for file in self.files.borrow().values() {
            for block in file.content.borrow_mut().blocks.values_mut() {
                block.reclaim();
            }
        }
        self.reclaim_at.set(0);
        Self::reclaim_blocks(&self.files, &self.resident, &self.reclaim_at, MAX_BLOCKS)?;
        let mut files = self.files.borrow_mut();
        files.retain(|_, file| !file.shared || Rc::strong_count(file) != 1);
        let mut idle: Vec<_> = files
            .iter()
            .filter(|(_, file)| Rc::strong_count(file) == 1)
            .map(|(key, file)| (file.used.get(), *key))
            .collect();
        idle.sort_unstable();
        drop(files);
        for (_, key) in idle {
            if self.files.borrow().len() <= MAX_FILES {
                break;
            }
            let file = Rc::clone(&self.files.borrow()[&key]);
            let evictable = file
                .content
                .borrow()
                .blocks
                .values()
                .try_fold(true, |evictable, block| {
                    Ok::<_, Error>(evictable && block.evictable()?)
                })?;
            if evictable && file.writeback().is_ok() {
                self.files.borrow_mut().remove(&key);
            }
        }
        Ok(())
    }

    fn reclaim_blocks(
        files: &Files,
        resident: &Cell<usize>,
        reclaim_at: &Cell<usize>,
        limit: usize,
    ) -> Result<(), Error> {
        if resident.get() <= limit || resident.get() < reclaim_at.get() {
            return Ok(());
        }
        let target = limit.saturating_sub(MAX_BLOCKS / 8);
        let files = files.borrow();
        let mut blocks = resident.get();
        let mut candidates = Vec::new();
        for (key, file) in files.iter().filter(|(_, file)| !file.shared) {
            let content = file.content.borrow();
            candidates.extend(
                content
                    .blocks
                    .iter()
                    .map(|(base, block)| (block.used.get(), *key, *base)),
            );
        }
        if blocks <= limit {
            return Ok(());
        }
        candidates.sort_unstable();
        for (_, key, base) in candidates {
            let file = &files[&key];
            if !file.content.borrow().blocks[&base].evictable()? {
                continue;
            }
            // Keep failed writebacks cached so an explicit sync can report the error.
            if file.writeback_block(base).is_err() {
                continue;
            }
            file.content.borrow_mut().blocks.remove(&base);
            blocks -= 1;
            resident.set(blocks);
            if blocks <= target {
                break;
            }
        }
        reclaim_at.set(if blocks > target {
            blocks.saturating_add(MAX_BLOCKS / 8)
        } else {
            0
        });
        Ok(())
    }

    pub(crate) fn close(&self, key: (u64, u64)) {
        let mut files = self.files.borrow_mut();
        if files.get(&key).is_some_and(|file| {
            (file.shared || file.metadata.get().links == 0) && Rc::strong_count(file) == 1
        }) {
            files.remove(&key);
        }
    }

    pub(crate) fn metadata(&self, mut metadata: Metadata) -> Metadata {
        if let Some(file) = self.files.borrow().get(&(metadata.device, metadata.inode)) {
            metadata.size = file.length() as u64;
            if file.metadata_unit.get() != 0 {
                metadata.blocks = metadata.size.div_ceil(file.metadata_unit.get() as u64)
                    * (file.metadata_unit.get() / 512) as u64;
            }
        }
        metadata
    }

    pub(crate) fn invalidate_metadata(&self) {
        for file in self.files.borrow().values() {
            file.invalidate_metadata();
        }
    }

    pub(crate) fn changed(&self, metadata: Metadata) -> Result<(), Error> {
        if let Some(file) = self.files.borrow().get(&(metadata.device, metadata.inode)) {
            file.observe_length();
            file.publish(false)?;
        }
        Ok(())
    }

    pub(crate) fn unlink(&self, metadata: Metadata) {
        let key = (metadata.device, metadata.inode);
        let mut files = self.files.borrow_mut();
        if metadata.links <= 1
            && files
                .get(&key)
                .is_some_and(|file| Rc::strong_count(file) == 1)
        {
            files.remove(&key);
        }
    }

    pub(crate) fn forget_device(&self, device: u64) {
        self.files.borrow_mut().retain(|key, _| key.0 != device);
    }

    pub(crate) fn release_device(&self, device: u64) -> Result<(), Error> {
        let keys: Vec<_> = self
            .files
            .borrow()
            .iter()
            .filter(|(key, file)| key.0 == device && Rc::strong_count(file) == 1)
            .map(|(key, _)| *key)
            .collect();
        for key in keys {
            let file = Rc::clone(&self.files.borrow()[&key]);
            file.writeback()?;
            self.files.borrow_mut().remove(&key);
        }
        Ok(())
    }

    pub(crate) fn seal_device_completion(&self, device: u64) -> Result<(), Error> {
        for ((id, _), file) in self.files.borrow().iter() {
            if *id == device {
                file.seal_completion()?;
            }
        }
        Ok(())
    }

    pub(crate) fn writeback_device(&self, device: u64) -> Result<(), Error> {
        let mut result = Ok(());
        for ((id, _), file) in self.files.borrow().iter() {
            if *id == device {
                let written = file.writeback().and_then(|()| file.publish(false));
                result = result.and(written);
            }
        }
        result
    }

    pub(crate) fn sync(&self) -> Result<(), Error> {
        for file in self.files.borrow().values() {
            file.flush()?;
        }
        self.reclaim()
    }
}

impl Cached {
    fn invalidate_metadata(&self) {
        for writer in &self.state.borrow().status {
            writer.store_u64(protocol::STATUS_METADATA_POLICY, 0);
        }
    }

    fn refresh_metadata(&self) -> Result<(), Error> {
        match self.file.metadata() {
            Ok(metadata) => {
                self.metadata.set(metadata);
                Ok(())
            }
            Err(error) => {
                self.invalidate_metadata();
                if let Some(files) = self.files.upgrade() {
                    for ((device, _), file) in files.borrow().iter() {
                        if *device == self.metadata.get().device {
                            file.invalidate_metadata();
                        }
                    }
                }
                Err(error)
            }
        }
    }

    fn reserve_mapping(&self, offset: usize, length: usize) -> Result<(), Error> {
        self.file.check_writable()?;
        if let Err(error) = self.file.prepare_write(offset, length) {
            let _ = self.refresh_metadata();
            return Err(error);
        }
        {
            let mut state = self.state.borrow_mut();
            state.reserved = state.reserved.max(offset + length);
        }
        // Reservations change allocated blocks even when granting the mapping later fails.
        self.publish(false)
    }

    fn touch(&self) -> u64 {
        let clock = next_revision(&self.clock);
        self.used.set(clock);
        clock
    }

    fn length(&self) -> usize {
        if self.file.hugepage_size() != 0 {
            return self.file.len();
        }
        let state = self.state.borrow();
        let floor = self.content.borrow().len();
        state
            .completion
            .iter()
            .filter_map(|writer| writer.load_u64(0))
            .filter(|word| *word != u64::MAX)
            .fold(floor, |length, word| {
                length.max((word as usize).min(state.reserved))
            })
    }

    fn observe_length(&self) {
        let length = self.length();
        self.content.borrow_mut().commit_length(length);
    }

    fn publish(&self, truncated: bool) -> Result<(), Error> {
        self.refresh_metadata()?;
        let mut state = self.state.borrow_mut();
        state.revision = next_revision(&self.next_revision);
        if truncated {
            state.generation = state.generation.checked_add(1).ok_or(Error::Unavailable)?;
        }
        let length = if self.file.hugepage_size() == 0 {
            self.content.borrow().len()
        } else {
            self.file.len()
        };
        state.reserved = state.reserved.max(length);
        let epoch = state.window_epoch;
        let length = state.complete(length, epoch, truncated)?;
        state.publish_status(length, self.metadata.get(), self.metadata_unit.get());
        Ok(())
    }

    fn retire_completion(&self, state: &mut State) -> Result<usize, Error> {
        let epoch = state
            .window_epoch
            .checked_add(1)
            .ok_or(Error::Unavailable)?;
        let length = state.complete(self.content.borrow().len(), epoch, false)?;
        state.window_epoch = epoch;
        self.content.borrow_mut().commit_length(length);
        Ok(length)
    }

    fn seal_completion(&self) -> Result<(), Error> {
        let mut state = self.state.borrow_mut();
        let length = self.retire_completion(&mut state)?;
        state.publish_status(length, self.metadata.get(), self.metadata_unit.get());
        Ok(())
    }

    fn invalidate_windows(&self) -> Result<(), Error> {
        let mut state = self.state.borrow_mut();
        let length = self.retire_completion(&mut state)?;
        // Retire byte windows before changing the authoritative contents or permissions.
        for block in self.content.borrow_mut().blocks.values_mut() {
            if block.contiguous() && !block.mapped() {
                block.split()?;
            }
        }
        state.publish_status(length, self.metadata.get(), self.metadata_unit.get());
        Ok(())
    }

    fn ensure(&self, base: usize) -> Result<(), Error> {
        let used = self.touch();
        if let Some(block) = self.content.borrow().blocks.get(&base) {
            block.used.set(used);
            return Ok(());
        }
        if let Some(files) = self.files.upgrade() {
            Cache::reclaim_blocks(&files, &self.resident, &self.reclaim_at, MAX_BLOCKS - 1)?;
        }
        if self.shared {
            self.content
                .borrow_mut()
                .blocks
                .entry(base)
                .or_default()
                .used
                .set(used);
            return Ok(());
        }
        let count = BLOCK_SIZE.min(self.file.len().saturating_sub(base));
        self.content
            .borrow_mut()
            .ensure(base, count, |bytes| self.file.read_exact_at(base, bytes))?;
        self.resident.set(self.resident.get() + 1);
        self.content.borrow().blocks[&base].used.set(used);
        Ok(())
    }

    fn writeback_block(&self, offset: usize) -> Result<(), Error> {
        self.writeback_pages(offset, 0, BLOCK_SIZE / PAGE_SIZE)
    }

    fn writeback_pages(&self, offset: usize, first: usize, end: usize) -> Result<(), Error> {
        self.observe_length();
        if !self.shared {
            let content = self.content.borrow();
            let block = &content.blocks[&offset];
            for range in block.writeback_ranges(first, end) {
                if offset + range.start >= self.length() {
                    continue;
                }
                let count = range.len().min(self.length() - offset - range.start);
                let mut bytes = alloc::vec![0; count];
                block.read(range.start, &mut bytes)?;
                let mut done = 0;
                while done < count {
                    let written = self
                        .file
                        .writeback_at(offset + range.start + done, &bytes[done..])?;
                    if written == 0 || written > count - done {
                        return Err(Error::Io);
                    }
                    done += written;
                }
            }
        }
        let mask = ((1_u32 << end) - (1_u32 << first)) as u16;
        self.content
            .borrow_mut()
            .blocks
            .get_mut(&offset)
            .unwrap()
            .dirty &= !mask;
        Ok(())
    }

    fn writeback(&self) -> Result<(), Error> {
        let offsets: Vec<_> = self.content.borrow().blocks.keys().copied().collect();
        for offset in offsets {
            if let Err(error) = self.writeback_block(offset) {
                let _ = self.refresh_metadata();
                return Err(error);
            }
        }
        Ok(())
    }

    fn writeback_range(&self, offset: usize, end: usize) -> Result<(), Error> {
        if self.shared {
            return Ok(());
        }
        self.observe_length();
        let end = end.min(self.length());
        if offset >= end {
            return Ok(());
        }
        let base = offset & !(BLOCK_SIZE - 1);
        let blocks: Vec<_> = self
            .content
            .borrow()
            .blocks
            .range(base..end)
            .map(|(&base, _)| base)
            .collect();
        for base in blocks {
            let first = offset.saturating_sub(base) / PAGE_SIZE;
            let end = (end - base).min(BLOCK_SIZE).div_ceil(PAGE_SIZE);
            if let Err(error) = self.writeback_pages(base, first, end) {
                let _ = self.refresh_metadata();
                return Err(error);
            }
        }
        let result = self.file.submit_writeback();
        let published = self.publish(false);
        result.and(published)
    }

    fn flush(&self) -> Result<(), Error> {
        self.writeback()?;
        let result = self.file.fsync();
        let published = self.publish(false);
        result.and(published)
    }

    fn write(&self, offset: usize, bytes: &[u8]) -> Result<usize, Error> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let seals = self.seals.get().unwrap_or(0);
        if seals & crate::SEAL_WRITE != 0 {
            return Err(Error::Sealed);
        }
        let bytes = if seals & crate::SEAL_GROW != 0 {
            let length = self.length().saturating_sub(offset).min(bytes.len());
            if length == 0 {
                return Err(Error::Sealed);
            }
            &bytes[..length]
        } else {
            bytes
        };
        offset
            .checked_add(bytes.len())
            .filter(|end| *end <= i64::MAX as usize)
            .ok_or(Error::FileTooLarge)?;
        self.file.check_writable()?;
        self.invalidate_windows()?;
        let mut done = 0;
        while done < bytes.len() {
            let position = offset + done;
            let base = position & !(BLOCK_SIZE - 1);
            let count = (BLOCK_SIZE - position % BLOCK_SIZE).min(bytes.len() - done);
            let result = self.ensure(base).and_then(|()| {
                let prepared = self.content.borrow().prepare_write(position, count)?;
                self.file.prepare_write(position, count)?;
                let mut state = self.state.borrow_mut();
                state.reserved = state.reserved.max(position + count);
                drop(state);
                self.content
                    .borrow_mut()
                    .apply_write(prepared, &bytes[done..done + count]);
                Ok(())
            });
            if let Err(error) = result {
                if done == 0 {
                    let _ = self.publish(false);
                    return Err(error);
                }
                break;
            }
            done += count;
        }
        self.publish(false)?;
        Ok(done)
    }
}

impl ReadAt for Rc<Cached> {
    fn len(&self) -> usize {
        self.length()
    }
    fn read_at(&self, offset: usize, output: &mut [u8]) -> Result<usize, Error> {
        if self.file.hugepage_size() != 0 {
            return self.file.read_at(offset, output);
        }
        self.observe_length();
        let count = output.len().min(self.length().saturating_sub(offset));
        if count == 0 {
            return Ok(0);
        }
        let mut done = 0;
        while done < count {
            let position = offset + done;
            let base = position & !(BLOCK_SIZE - 1);
            let length = (BLOCK_SIZE - position % BLOCK_SIZE).min(count - done);
            self.ensure(base)?;
            self.content
                .borrow()
                .read(position, &mut output[done..done + length])?;
            done += length;
        }
        Ok(done)
    }
}

impl backend::File for Rc<Cached> {
    fn seek_data_or_hole(&self, offset: usize, data: bool) -> Option<usize> {
        let length = self.length();
        if self.shared {
            self.observe_length();
            self.content.borrow().seek_data_or_hole(offset, data)
        } else {
            (offset < length).then_some(if data { offset } else { length })
        }
    }

    fn reopen_regular(&self) -> Result<Box<dyn backend::File>, Error> {
        Ok(Box::new(Rc::clone(self)))
    }

    fn statistics(&self) -> Result<Statistics, Error> {
        self.file.statistics()
    }
    fn path(&self) -> Result<Vec<u8>, Error> {
        self.file.path()
    }
    fn check_writable(&self) -> Result<(), Error> {
        self.file.check_writable()
    }
    fn read_dir(&self) -> Result<Vec<DirEntry>, Error> {
        self.file.read_dir()
    }
    fn metadata(&self) -> Result<Metadata, Error> {
        self.observe_length();
        self.refresh_metadata()?;
        let mut metadata = self.metadata.get();
        metadata.size = self.length() as u64;
        if self.metadata_unit.get() != 0 {
            metadata.blocks = metadata.size.div_ceil(self.metadata_unit.get() as u64)
                * (self.metadata_unit.get() / 512) as u64;
        }
        Ok(metadata)
    }
    fn parent_metadata(&self) -> Result<Option<Metadata>, Error> {
        self.file.parent_metadata()
    }
    fn set_attributes(&self, attributes: Attributes) -> Result<(), Error> {
        self.invalidate_windows()?;
        self.writeback()?;
        let result = self.file.set_attributes(attributes);
        let published = self.publish(false);
        result.and(published)
    }
    fn xattr(
        &self,
        owner: crate::CreateOwner<'_>,
        operation: crate::Xattr<'_>,
        changed: Option<crate::Timestamp>,
    ) -> Result<Vec<u8>, Error> {
        let result = self.file.xattr(owner, operation, changed)?;
        if operation.mutates() {
            self.observe_length();
            self.publish(false)?;
        }
        Ok(result)
    }

    fn append(&self, bytes: &[u8]) -> Result<(usize, usize), Error> {
        self.append_bounded(bytes, i64::MAX as usize)
    }
    fn append_bounded(&self, bytes: &[u8], maximum: usize) -> Result<(usize, usize), Error> {
        if self.file.hugepage_size() != 0 {
            let result = self.file.append_bounded(bytes, maximum)?;
            self.publish(false)?;
            return Ok(result);
        }
        self.invalidate_windows()?;
        let offset = self.length();
        let bytes = backend::append_prefix(offset, bytes, maximum)?;
        self.write(offset, bytes).map(|count| (offset, count))
    }
    fn fsync(&self) -> Result<(), Error> {
        self.flush()
    }

    fn writeback_range(&self, offset: usize, end: usize) -> Result<(), Error> {
        Cached::writeback_range(self, offset, end)
    }
    fn write_at(&self, offset: usize, bytes: &[u8]) -> Result<usize, Error> {
        if self.file.hugepage_size() != 0 {
            let count = self.file.write_at(offset, bytes)?;
            self.publish(false)?;
            return Ok(count);
        }
        self.write(offset, bytes)
    }
    fn seals(&self) -> Option<u32> {
        self.seals.get()
    }
    fn add_seals(&self, seals: u32) -> Result<u32, Error> {
        let current = self.seals.get().ok_or(Error::InvalidRequest)?;
        if seals & !crate::SUPPORTED_SEALS != 0 {
            return Err(Error::InvalidRequest);
        }
        if current & crate::SEAL_SEAL != 0 {
            return Err(Error::Sealed);
        }
        let seals = current | seals;
        self.seals.set(Some(seals));
        Ok(seals)
    }
    fn allocate_range(&self, offset: usize, end: usize, keep_size: bool) -> Result<(), Error> {
        self.observe_length();
        if self.seals.get().unwrap_or(0) & crate::SEAL_GROW != 0 && end > self.length() {
            return Err(Error::Sealed);
        }
        self.invalidate_windows()?;
        let resize = if !self.shared && !keep_size {
            let content = self.content.borrow();
            Some(content.prepare_resize(content.len().max(end))?)
        } else {
            None
        };
        self.writeback()?;
        self.file.allocate_range(offset, end, keep_size)?;
        if let Some(resize) = resize {
            self.content.borrow_mut().apply_resize(resize);
        }
        self.metadata_unit.set(0);
        self.publish(false)
    }
    fn punch_hole(&self, offset: usize, end: usize) -> Result<(), Error> {
        if self.seals.get().unwrap_or(0) & crate::SEAL_WRITE != 0 {
            return Err(Error::Sealed);
        }
        self.invalidate_windows()?;
        self.file.punch_hole(offset, end)?;
        self.metadata_unit.set(0);
        self.publish(true)
    }
    fn truncate(&self, size: usize) -> Result<(), Error> {
        let seals = self.seals.get().unwrap_or(0);
        let length = self.length();
        if size < length && seals & crate::SEAL_SHRINK != 0
            || size > length && seals & crate::SEAL_GROW != 0
        {
            return Err(Error::Sealed);
        }
        self.invalidate_windows()?;
        self.writeback()?;
        let resize = self.content.borrow().prepare_truncate(size)?;
        if let Err(error) = self.file.truncate(size) {
            let _ = self.publish(false);
            return Err(error);
        }
        let before = self.content.borrow().blocks.len();
        self.content.borrow_mut().apply_resize(resize);
        if !self.shared {
            self.resident
                .set(self.resident.get() - before + self.content.borrow().blocks.len());
        }
        self.state.borrow_mut().reserved = size;
        self.publish(true)
    }
    fn content_revision(&self) -> u64 {
        let state = self.state.borrow();
        if state.writable_mapped {
            0
        } else {
            state.revision
        }
    }
    fn hugepage_size(&self) -> u64 {
        self.file.hugepage_size()
    }
    fn map_huge(&self, offset: usize) -> Result<Handle<Memory>, Error> {
        self.file.map_huge(offset)
    }
    fn window_epoch(&self) -> u64 {
        self.state.borrow().window_epoch
    }
    fn mapping_state(&self, pool: &RecordPool) -> Result<RecordGrant, Error> {
        self.observe_length();
        self.refresh_metadata()?;
        let mut state = self.state.borrow_mut();
        pool.record(&mut state.status, 0)?;
        state.publish_status(
            self.content.borrow().len(),
            self.metadata.get(),
            self.metadata_unit.get(),
        );
        pool.record(&mut state.status, 0)?.0.grant()
    }
    fn completion_state(&self, pool: &RecordPool, writable: bool) -> Result<RecordGrant, Error> {
        if writable {
            self.file.check_writable()?;
        }
        let kind = if writable { 2 } else { 1 };
        let shared = {
            let state = self.state.borrow();
            !state.growth_shared
                && !state.completion.is_empty()
                && !pool.contains(&state.completion, kind)
        };
        if shared {
            let mut state = self.state.borrow_mut();
            let epoch = state
                .window_epoch
                .checked_add(1)
                .ok_or(Error::Unavailable)?;
            let length = state.complete(self.content.borrow().len(), epoch, false)?;
            state.window_epoch = epoch;
            state.growth_shared = true;
            self.content.borrow_mut().commit_length(length);
            state.publish_status(length, self.metadata.get(), self.metadata_unit.get());
        }
        self.observe_length();
        let mut state = self.state.borrow_mut();
        let epoch = state.window_epoch;
        let (record, fresh) = pool.record(&mut state.completion, kind)?;
        if fresh {
            record.store_u64(0, self.content.borrow().len() as u64);
            record.store_u64(1, epoch);
        }
        record.grant()
    }
    fn map_pages(
        &self,
        task: &'static Handle<Task>,
        offset: usize,
        pages: usize,
        writable: bool,
        persistent: bool,
    ) -> Result<crate::FrameSlice, Error> {
        if let Some(seals) = self.seals.get()
            && writable
            && (!persistent || seals & crate::SEAL_WRITE != 0)
        {
            return Err(Error::Sealed);
        }
        let base = offset & !(BLOCK_SIZE - 1);
        let first = (offset - base) / PAGE_SIZE;
        if pages == 0
            || !offset.is_multiple_of(PAGE_SIZE)
            || pages > BLOCK_SIZE / PAGE_SIZE - first
            || (!writable
                && (offset >= self.length()
                    || pages > self.length().saturating_sub(offset).div_ceil(PAGE_SIZE)))
        {
            return Err(Error::InvalidRequest);
        }
        self.ensure(base)?;
        let (mut begin, mut end) = (first, first + pages);
        let size = self.length();
        let existing = size
            .saturating_sub(base)
            .min(BLOCK_SIZE)
            .div_ceil(PAGE_SIZE);
        end = end.max(existing);
        if !writable || persistent || offset < size {
            begin = 0;
        } else if offset - size < PAGE_SIZE {
            let growth = if size >= BLOCK_SIZE {
                BLOCK_SIZE / PAGE_SIZE
            } else {
                existing * 2
            };
            end = end.max(growth.min(BLOCK_SIZE / PAGE_SIZE));
        }
        if self.shared {
            if persistent && writable {
                // A writable tmpfs mmap fault instantiates the requested page.
                // Read-only mappings and byte windows can prefetch backing
                // without populating a hole.
                begin = first;
                end = first + 1;
            } else if !persistent && writable {
                // A writable byte window only reports EOF on completion.
                // Use an exact write request to fill holes inside the file.
                let run = self.content.borrow().blocks[&base].data_run(first, end - first);
                if run == 0 {
                    return Err(Error::Unsupported);
                }
                begin = first;
                end = first + run;
            }
        }
        let map = |begin, count| {
            self.content
                .borrow_mut()
                .blocks
                .get_mut(&base)
                .unwrap()
                .map_contiguous(task, begin, count, persistent)
        };
        let mut slice = map(begin, end - begin)?;
        // Select a run containing the requested page before charging any writable capacity.
        if first >= begin + slice.pages as usize {
            begin = first;
            slice = map(begin, end - begin)?;
        }
        if writable {
            match self.reserve_mapping(base + begin * PAGE_SIZE, slice.pages as usize * PAGE_SIZE) {
                Err(Error::NoSpace) if begin != first || slice.pages as usize > pages => {
                    drop(slice);
                    begin = first;
                    slice = map(begin, pages)?;
                    self.reserve_mapping(offset, slice.pages as usize * PAGE_SIZE)?;
                }
                result => result?,
            }
            self.content
                .borrow_mut()
                .blocks
                .get_mut(&base)
                .unwrap()
                .grant_writable(begin, slice.pages);
            self.state.borrow_mut().writable_mapped = true;
        }
        if self.shared && persistent && writable {
            self.content
                .borrow_mut()
                .blocks
                .get_mut(&base)
                .unwrap()
                .mark_data(begin, 1);
        }
        slice.base = base + begin * PAGE_SIZE;
        Ok(slice)
    }
}

impl Drop for Cached {
    fn drop(&mut self) {
        self.observe_length();
        if !self.shared {
            self.resident.set(
                self.resident
                    .get()
                    .saturating_sub(self.content.borrow().blocks.len()),
            );
        }
    }
}
