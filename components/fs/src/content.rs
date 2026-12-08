// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! File contents in 64 KiB cache blocks, with contiguous I/O windows and individual mmap pages.

use crate::Error;
use alloc::{boxed::Box, collections::BTreeMap, rc::Rc, vec::Vec};
use core::cell::{Cell, RefCell};
use runtime::{
    Handle, Memory, Rights, Task,
    memory::{MappedPages, Permissions},
};

pub(crate) const BLOCK_SIZE: usize = PAGE_SIZE * crate::protocol::MAX_WINDOW_PAGES;
pub(crate) const PAGE_SIZE: usize = 4096;
const PAGES: usize = BLOCK_SIZE / PAGE_SIZE;
const FRAME_RIGHTS: Rights = Rights::READ_WRITE
    .union(Rights::MAP)
    .union(Rights::EXECUTE)
    .union(Rights::TRANSFER)
    .union(Rights::DUPLICATE);

#[derive(Default)]
pub struct Content {
    pub(crate) blocks: BTreeMap<usize, Block>,
    length: usize,
    pub(crate) reserved: usize,
    pub(crate) explicit_allocation: bool,
    allocation_end: usize,
}

pub(crate) struct Block {
    pages: [Option<Page>; PAGES],
    pub dirty: u16,
    data: u16,
    pub writable: u16,
    pub used: Cell<u64>,
}

pub(crate) struct Page {
    storage: Storage,
    // Superseded byte I/O windows stay charged until clients release their grants.
    retired: Vec<Rc<Backing>>,
}

enum Storage {
    Bytes(Box<[u8]>),
    Frames { backing: Rc<Backing>, index: usize },
}

struct Backing {
    mapped: Cell<bool>,
    writable_grant: Cell<bool>,
    frames: Handle<Memory>,
    mapping: RefCell<MappedPages>,
    writers: Cell<usize>,
}

/// Keeps a page charged while clients hold its allocation or mappings.
pub(crate) struct Retained(Vec<Rc<Backing>>);

struct WriteGuard(Rc<Backing>);

impl Drop for WriteGuard {
    fn drop(&mut self) {
        let writers = self.0.writers.get() - 1;
        self.0.writers.set(writers);
        if writers == 0 {
            self.0
                .mapping
                .borrow_mut()
                .protect(Permissions::ReadOnly)
                .expect("retained mapping downgrade");
        }
    }
}

impl Backing {
    fn guard(self: &Rc<Self>) -> Result<WriteGuard, Error> {
        if self.writers.get() == 0 {
            self.mapping.borrow_mut().protect(Permissions::ReadWrite)?;
        }
        self.writers.set(self.writers.get() + 1);
        Ok(WriteGuard(Rc::clone(self)))
    }

    fn reclaim_writable_grant(&self) -> Result<(), Error> {
        if self.writable_grant.get() && !self.in_use()? {
            self.writable_grant.set(false);
        }
        Ok(())
    }

    fn in_use(&self) -> Result<bool, Error> {
        let state = self.frames.state()?;
        // The service holds one handle and one mapping reference per base page.
        Ok(state.handle_owners > 1
            || state.mappings > (self.mapping.borrow().len() / PAGE_SIZE) as u64)
    }
}

impl Retained {
    pub(crate) fn in_use(&self) -> Result<bool, Error> {
        for backing in &self.0 {
            if backing.in_use()? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Page {
    fn zeroed() -> Result<Self, Error> {
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(PAGE_SIZE)
            .map_err(|_| Error::NoSpace)?;
        bytes.resize(PAGE_SIZE, 0);
        Ok(Self {
            storage: Storage::Bytes(bytes.into_boxed_slice()),
            retired: Vec::new(),
        })
    }

    fn read(&self, offset: usize, output: &mut [u8]) -> Result<(), Error> {
        match &self.storage {
            Storage::Bytes(bytes) => output.copy_from_slice(&bytes[offset..offset + output.len()]),
            Storage::Frames { backing, index } => {
                backing
                    .mapping
                    .borrow()
                    .read(index * PAGE_SIZE + offset, output)?;
            }
        }
        Ok(())
    }

    fn guard(&self) -> Result<Option<WriteGuard>, Error> {
        match &self.storage {
            Storage::Frames { backing, .. } => backing.guard().map(Some),
            Storage::Bytes(_) => Ok(None),
        }
    }

    fn evictable(&self) -> Result<bool, Error> {
        match &self.storage {
            Storage::Bytes(_) => Ok(true),
            Storage::Frames { backing, .. } => Ok(!backing.in_use()?),
        }
    }

    fn retained(&self) -> Vec<Rc<Backing>> {
        let mut backings: Vec<_> = self
            .retired
            .iter()
            .filter(|backing| backing.in_use().unwrap_or(true))
            .cloned()
            .collect();
        if let Storage::Frames { backing, .. } = &self.storage
            && backing.in_use().unwrap_or(true)
        {
            backings.push(Rc::clone(backing));
        }
        backings
    }

    pub fn into_retained(self) -> Option<Retained> {
        let backings = self.retained();
        (!backings.is_empty()).then_some(Retained(backings))
    }

    fn map(&mut self, task: &Handle<Task>) -> Result<crate::FrameSlice, Error> {
        if let Storage::Bytes(bytes) = &self.storage {
            let mut frames = task.allocate(1, FRAME_RIGHTS)?;
            frames.write(0, bytes)?;
            let mapping = MappedPages::map(&frames, 0, 1, Permissions::ReadOnly)?;
            self.storage = Storage::Frames {
                backing: Rc::new(Backing {
                    frames,
                    mapping: RefCell::new(mapping),
                    writers: Cell::new(0),
                    mapped: Cell::new(false),
                    writable_grant: Cell::new(false),
                }),
                index: 0,
            };
        }
        let Storage::Frames { backing, index } = &self.storage else {
            unreachable!()
        };
        backing.reclaim_writable_grant()?;
        crate::FrameSlice::new(backing.frames.try_clone(FRAME_RIGHTS)?, *index as u64, 1)
    }
}

impl Default for Block {
    fn default() -> Self {
        Self {
            pages: [const { None }; PAGES],
            dirty: 0,
            data: 0,
            writable: 0,
            used: Cell::new(0),
        }
    }
}

impl Block {
    pub fn data_run(&self, first: usize, pages: usize) -> usize {
        ((self.data >> first).trailing_ones() as usize).min(pages)
    }

    pub fn mark_data(&mut self, first: usize, pages: usize) {
        self.data |= (((1u32 << pages) - 1) << first) as u16;
    }

    pub fn read(&self, offset: usize, output: &mut [u8]) -> Result<(), Error> {
        let mut done = 0;
        while done < output.len() {
            let position = offset + done;
            let count = (PAGE_SIZE - position % PAGE_SIZE).min(output.len() - done);
            if let Some(page) = &self.pages[position / PAGE_SIZE] {
                page.read(position % PAGE_SIZE, &mut output[done..done + count])?;
            } else {
                output[done..done + count].fill(0);
            }
            done += count;
        }
        Ok(())
    }

    pub fn writeback_ranges(&self, first: usize, end: usize) -> Vec<core::ops::Range<usize>> {
        let pending = self.dirty | self.writable;
        let mut ranges: Vec<core::ops::Range<usize>> = Vec::new();
        for index in first..end {
            if pending & (1 << index) == 0 || self.pages[index].is_none() {
                continue;
            }
            let start = index * PAGE_SIZE;
            if let Some(range) = ranges.last_mut()
                && range.end == start
            {
                range.end += PAGE_SIZE;
            } else {
                ranges.push(start..start + PAGE_SIZE);
            }
        }
        ranges
    }

    pub fn evictable(&self) -> Result<bool, Error> {
        let mut previous = None;
        for page in self.pages.iter().flatten() {
            if let Storage::Frames { backing, .. } = &page.storage {
                if previous.is_some_and(|previous| Rc::ptr_eq(previous, backing)) {
                    continue;
                }
                previous = Some(backing);
            }
            if !page.evictable()? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn has_writable_grant(&self) -> Result<bool, Error> {
        // Frame accounting cannot distinguish the rights of external references.
        // Retain the write restriction until all references to this backing close.
        for page in self.pages.iter().flatten() {
            if let Storage::Frames { backing, .. } = &page.storage
                && backing.writable_grant.get()
                && backing.in_use()?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn grant_writable(&mut self, first: usize, pages: u64) {
        if let Some(Page {
            storage: Storage::Frames { backing, .. },
            ..
        }) = &self.pages[first]
        {
            backing.writable_grant.set(true);
        }
        self.writable |= (((1u32 << pages) - 1) << first) as u16;
    }

    pub fn reclaim(&mut self) {
        for page in self.pages.iter_mut().flatten() {
            if let Storage::Frames { backing, .. } = &page.storage
                && backing.in_use().is_ok_and(|used| !used)
            {
                backing.mapped.set(false);
                backing.writable_grant.set(false);
            }
            page.retired
                .retain(|backing| backing.in_use().unwrap_or(true));
        }
    }

    pub fn contiguous(&self) -> bool {
        self.pages.iter().flatten().any(|page| {
            matches!(&page.storage, Storage::Frames { backing, .. }
                if backing.mapping.borrow().len() == BLOCK_SIZE)
        })
    }

    fn complete_contiguous(&self) -> bool {
        let Some(Page {
            storage: Storage::Frames { backing: first, .. },
            ..
        }) = &self.pages[0]
        else {
            return false;
        };
        self.pages.iter().enumerate().all(|(index, page)| page.as_ref().is_some_and(|page| {
            matches!(&page.storage, Storage::Frames { backing, index: at } if Rc::ptr_eq(backing, first) && backing.mapping.borrow().len() == BLOCK_SIZE && *at == index)
        }))
    }

    pub fn mapped(&self) -> bool {
        self.pages.iter().flatten().any(
            |page| matches!(&page.storage, Storage::Frames { backing, .. } if backing.mapped.get()),
        )
    }

    pub fn split(&mut self) -> Result<(), Error> {
        let mut pages = [const { None }; PAGES];
        for (index, page) in self.pages.iter().enumerate() {
            if let Some(page) = page {
                let mut copy = Page::zeroed()?;
                let Storage::Bytes(bytes) = &mut copy.storage else {
                    unreachable!()
                };
                page.read(0, bytes)?;
                copy.retired = page.retained();
                pages[index] = Some(copy);
            }
        }
        self.pages = pages;
        Ok(())
    }

    pub fn map_contiguous(
        &mut self,
        task: &Handle<Task>,
        first: usize,
        count: usize,
        persistent: bool,
    ) -> Result<crate::FrameSlice, Error> {
        if !self.complete_contiguous() && self.evictable()? {
            let has_existing = self.pages.iter().any(Option::is_some);
            let frames = task.allocate(PAGES as u64, FRAME_RIGHTS)?;
            let mapping = if has_existing {
                let mut m = MappedPages::map(&frames, 0, PAGES as u64, Permissions::ReadWrite)?;
                let mut page_buf = [0u8; PAGE_SIZE];
                for (index, page) in self.pages.iter().enumerate() {
                    if let Some(page) = page {
                        page.read(0, &mut page_buf)?;
                        m.write(index * PAGE_SIZE, &page_buf)?;
                    }
                }
                m.protect(Permissions::ReadOnly)?;
                m
            } else {
                MappedPages::map(&frames, 0, PAGES as u64, Permissions::ReadOnly)?
            };
            let backing = Rc::new(Backing {
                frames,
                mapping: RefCell::new(mapping),
                writers: Cell::new(0),
                mapped: Cell::new(false),
                writable_grant: Cell::new(false),
            });
            for (index, page) in self.pages.iter_mut().enumerate() {
                let retired = page.as_ref().map_or_else(Vec::new, Page::retained);
                *page = Some(Page {
                    retired,
                    storage: Storage::Frames {
                        backing: Rc::clone(&backing),
                        index,
                    },
                });
            }
        }
        if let Some(Page {
            storage: Storage::Frames { backing, index },
            ..
        }) = &self.pages[first]
        {
            let mut pages = 1;
            while pages < count && self.pages[first + pages].as_ref().is_some_and(|page| {
                matches!(&page.storage, Storage::Frames { backing: other, index: next } if Rc::ptr_eq(backing, other) && *next == *index + pages)
            }) { pages += 1; }
            if persistent {
                backing.mapped.set(true);
            }
            backing.reclaim_writable_grant()?;
            return crate::FrameSlice::new(
                backing.frames.try_clone(FRAME_RIGHTS)?,
                *index as u64,
                pages as u64,
            );
        }
        let slice = self.map(task, first)?;
        if persistent
            && let Some(Page {
                storage: Storage::Frames { backing, .. },
                ..
            }) = &self.pages[first]
        {
            backing.mapped.set(true);
        }
        Ok(slice)
    }

    pub fn map(&mut self, task: &Handle<Task>, index: usize) -> Result<crate::FrameSlice, Error> {
        if self.pages[index].is_none() {
            self.pages[index] = Some(Page::zeroed()?);
        }
        let page = self.pages[index].as_mut().unwrap();
        page.map(task)
    }
}

impl Content {
    pub(crate) fn commit_length(&mut self, size: usize) {
        self.length = size;
    }

    pub fn len(&self) -> usize {
        self.length
    }
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }

    pub(crate) fn ensure(
        &mut self,
        offset: usize,
        valid_len: usize,
        load: impl FnOnce(&mut [u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if self.blocks.contains_key(&offset) {
            return Ok(());
        }
        if valid_len == 0 {
            self.blocks.insert(offset, Block::default());
            return Ok(());
        }
        let aligned_len = valid_len.next_multiple_of(PAGE_SIZE).min(BLOCK_SIZE);
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(aligned_len)
            .map_err(|_| Error::NoSpace)?;
        bytes.resize(aligned_len, 0);
        load(&mut bytes[..valid_len])?;
        let mut block = Block::default();
        for (index, chunk) in bytes.chunks_exact(PAGE_SIZE).enumerate() {
            let mut page = Page::zeroed()?;
            let Storage::Bytes(page_bytes) = &mut page.storage else {
                unreachable!()
            };
            page_bytes.copy_from_slice(chunk);
            block.pages[index] = Some(page);
        }
        self.blocks.insert(offset, block);
        Ok(())
    }

    pub fn read(&self, offset: usize, output: &mut [u8]) -> Result<usize, Error> {
        let count = output.len().min(self.length.saturating_sub(offset));
        let mut done = 0;
        while done < count {
            let position = offset + done;
            let base = position & !(BLOCK_SIZE - 1);
            let length = (BLOCK_SIZE - position % BLOCK_SIZE).min(count - done);
            if let Some(block) = self.blocks.get(&base) {
                block.read(position - base, &mut output[done..done + length])?;
            } else {
                output[done..done + length].fill(0);
            }
            done += length;
        }
        Ok(count)
    }

    pub(crate) fn write(&mut self, offset: usize, input: &[u8]) -> Result<(), Error> {
        if input.is_empty() {
            return Ok(());
        }
        let prepared = self.prepare_write(offset, input.len())?;
        self.apply_write(prepared, input);
        Ok(())
    }

    pub(crate) fn seek_data_or_hole(&self, offset: usize, data: bool) -> Option<usize> {
        if offset >= self.length {
            return None;
        }
        let base = offset & !(BLOCK_SIZE - 1);
        let mut cursor = offset;
        for (&base, block) in self.blocks.range(base..self.length) {
            if !data && cursor < base {
                return Some(cursor);
            }
            let first = (cursor.saturating_sub(base)) / PAGE_SIZE;
            let candidates = if data { block.data } else { !block.data };
            let index = first + (candidates >> first).trailing_zeros() as usize;
            if index < PAGES {
                let found = cursor.max(base + index * PAGE_SIZE);
                return if data {
                    (found < self.length).then_some(found)
                } else {
                    Some(found.min(self.length))
                };
            }
            cursor = base + BLOCK_SIZE;
        }
        (!data).then_some(cursor.min(self.length))
    }

    pub(crate) fn allocate(
        &mut self,
        offset: usize,
        end: usize,
        keep_size: bool,
    ) -> Result<(), Error> {
        let resize = self.prepare_resize(if keep_size {
            self.length
        } else {
            self.length.max(end)
        })?;
        let mut added = Vec::new();
        for position in (offset & !(PAGE_SIZE - 1)..end).step_by(PAGE_SIZE) {
            let base = position & !(BLOCK_SIZE - 1);
            let index = position % BLOCK_SIZE / PAGE_SIZE;
            if self
                .blocks
                .get(&base)
                .is_none_or(|block| block.pages[index].is_none())
            {
                added.try_reserve(1).map_err(|_| Error::NoSpace)?;
                added.push((base, index, Page::zeroed()?));
            }
        }
        for (base, index, page) in added {
            self.blocks.entry(base).or_default().pages[index] = Some(page);
        }
        self.apply_resize(resize);
        self.allocation_end = self.allocation_end.max(end);
        self.explicit_allocation = true;
        Ok(())
    }

    pub(crate) fn allocated_pages(&self) -> usize {
        // Writable window grants may reserve backing beyond EOF. Count only
        // pages visible in the file or explicitly allocated with KEEP_SIZE.
        let end = self.length.max(self.allocation_end);
        self.blocks
            .range(..end)
            .map(|(&base, block)| {
                let pages = (end - base).div_ceil(PAGE_SIZE);
                block
                    .pages
                    .iter()
                    .take(pages)
                    .filter(|page| page.is_some())
                    .count()
            })
            .sum()
    }

    pub(crate) fn punch_hole(&mut self, offset: usize, end: usize) -> Result<(), Error> {
        let base = offset & !(BLOCK_SIZE - 1);
        let mut guards = Vec::new();
        for (&base, block) in self.blocks.range(base..end) {
            for (index, page) in block.pages.iter().enumerate() {
                let start = base + index * PAGE_SIZE;
                let last = start + PAGE_SIZE;
                if start < end
                    && last > offset
                    && (start < offset || last > end)
                    && let Some(guard) = page.as_ref().map(Page::guard).transpose()?.flatten()
                {
                    guards.try_reserve(1).map_err(|_| Error::NoSpace)?;
                    guards.push(guard);
                }
            }
        }
        for (&base, block) in self.blocks.range_mut(base..end) {
            for (index, page) in block.pages.iter_mut().enumerate() {
                let start = base + index * PAGE_SIZE;
                let first = offset.max(start);
                let last = end.min(start + PAGE_SIZE);
                if first >= last {
                    continue;
                }
                if first == start && last == start + PAGE_SIZE {
                    *page = None;
                    block.dirty &= !(1 << index);
                    block.data &= !(1 << index);
                    block.writable &= !(1 << index);
                } else if let Some(page) = page {
                    let begin = first - start;
                    let count = last - first;
                    match &mut page.storage {
                        Storage::Bytes(bytes) => bytes[begin..begin + count].fill(0),
                        Storage::Frames { backing, index } => backing
                            .mapping
                            .borrow()
                            .zero(*index * PAGE_SIZE + begin, count)
                            .expect("retained writable file page"),
                    }
                }
            }
        }
        self.blocks
            .retain(|_, block| block.pages.iter().any(Option::is_some));
        self.explicit_allocation = true;
        Ok(())
    }

    pub(crate) fn prepare_write(&self, offset: usize, length: usize) -> Result<Write, Error> {
        let end = offset.checked_add(length).ok_or(Error::FileTooLarge)?;
        let resize = self.prepare_resize(self.length.max(end))?;
        let mut added = Vec::new();
        let mut guards = Vec::new();
        for position in (offset & !(PAGE_SIZE - 1)..end).step_by(PAGE_SIZE) {
            let base = position & !(BLOCK_SIZE - 1);
            let index = position % BLOCK_SIZE / PAGE_SIZE;
            match self
                .blocks
                .get(&base)
                .and_then(|block| block.pages[index].as_ref())
            {
                Some(page) => {
                    if let Some(guard) = page.guard()? {
                        guards.push(guard);
                    }
                }
                None => added.push((base, index, Page::zeroed()?)),
            }
        }
        Ok(Write {
            offset,
            added,
            guards,
            resize,
        })
    }

    pub(crate) fn apply_write(&mut self, prepared: Write, input: &[u8]) {
        let Write {
            offset,
            added,
            guards: _guards,
            mut resize,
        } = prepared;
        resize.size = self.length.max(offset + input.len());
        for (base, index, page) in added {
            self.blocks.entry(base).or_default().pages[index] = Some(page);
        }
        let _ = self.apply_resize(resize);
        let mut done = 0;
        while done < input.len() {
            let position = offset + done;
            let base = position & !(BLOCK_SIZE - 1);
            let count = (PAGE_SIZE - position % PAGE_SIZE).min(input.len() - done);
            let block = self.blocks.get_mut(&base).unwrap();
            let page = block.pages[position % BLOCK_SIZE / PAGE_SIZE]
                .as_mut()
                .unwrap();
            match &mut page.storage {
                Storage::Bytes(bytes) => bytes[position % PAGE_SIZE..position % PAGE_SIZE + count]
                    .copy_from_slice(&input[done..done + count]),
                Storage::Frames { backing, index } => backing
                    .mapping
                    .borrow()
                    .write(
                        *index * PAGE_SIZE + position % PAGE_SIZE,
                        &input[done..done + count],
                    )
                    .expect("validated file page"),
            }
            block.dirty |= 1 << (position % BLOCK_SIZE / PAGE_SIZE);
            block.mark_data(position % BLOCK_SIZE / PAGE_SIZE, 1);
            done += count;
        }
    }

    pub(crate) fn prepare_resize(&self, size: usize) -> Result<Resize, Error> {
        let zero = if size < self.length && !size.is_multiple_of(PAGE_SIZE) {
            Some((
                size & !(PAGE_SIZE - 1),
                size % PAGE_SIZE,
                PAGE_SIZE - size % PAGE_SIZE,
            ))
        } else if size > self.length && !self.length.is_multiple_of(PAGE_SIZE) {
            Some((
                self.length & !(PAGE_SIZE - 1),
                self.length % PAGE_SIZE,
                (size - self.length).min(PAGE_SIZE - self.length % PAGE_SIZE),
            ))
        } else {
            None
        };
        let guard = zero
            .and_then(|(position, _, _)| {
                self.blocks
                    .get(&(position & !(BLOCK_SIZE - 1)))
                    .and_then(|block| block.pages[position % BLOCK_SIZE / PAGE_SIZE].as_ref())
            })
            .map(Page::guard)
            .transpose()?
            .flatten();
        Ok(Resize {
            guard,
            size,
            zero,
            trim: size < self.length,
        })
    }

    pub(crate) fn prepare_truncate(&self, size: usize) -> Result<Resize, Error> {
        let mut resize = self.prepare_resize(size)?;
        resize.trim = true;
        Ok(resize)
    }

    pub(crate) fn apply_resize(&mut self, resize: Resize) -> Vec<Page> {
        let mut discarded = Vec::new();
        if let Some((position, offset, length)) = resize.zero
            && let Some(block) = self.blocks.get_mut(&(position & !(BLOCK_SIZE - 1)))
            && let Some(page) = block.pages[position % BLOCK_SIZE / PAGE_SIZE].as_mut()
        {
            match &mut page.storage {
                Storage::Bytes(bytes) => bytes[offset..offset + length].fill(0),
                Storage::Frames { backing, index } => backing
                    .mapping
                    .borrow()
                    .zero(*index * PAGE_SIZE + offset, length)
                    .expect("retained writable file page"),
            }
        }
        if resize.trim {
            self.allocation_end = self.allocation_end.min(resize.size);
            let first = resize.size.div_ceil(PAGE_SIZE) * PAGE_SIZE;
            for (&base, block) in self.blocks.range_mut((first & !(BLOCK_SIZE - 1))..) {
                for (index, page) in block.pages.iter_mut().enumerate() {
                    if base + index * PAGE_SIZE >= first {
                        if let Some(page) = page.take()
                            && base + index * PAGE_SIZE < self.length.max(self.reserved)
                        {
                            discarded.push(page);
                        }
                        block.dirty &= !(1 << index);
                        block.data &= !(1 << index);
                        block.writable &= !(1 << index);
                    }
                }
            }
            self.blocks.retain(|base, _| *base < resize.size);
        }
        self.length = resize.size;
        drop(resize.guard);
        discarded
    }

    pub(crate) fn resize(&mut self, size: usize) -> Result<Vec<Page>, Error> {
        let resize = self.prepare_truncate(size)?;
        Ok(self.apply_resize(resize))
    }
}

pub(crate) struct Resize {
    trim: bool,
    size: usize,
    zero: Option<(usize, usize, usize)>,
    guard: Option<WriteGuard>,
}

pub(crate) struct Write {
    offset: usize,
    added: Vec<(usize, usize, Page)>,
    guards: Vec<WriteGuard>,
    resize: Resize,
}
