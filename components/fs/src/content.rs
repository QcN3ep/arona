// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! File contents grouped in 64 KiB cache blocks with independently shared 4 KiB pages.

use crate::Error;
use alloc::{boxed::Box, collections::BTreeMap, vec::Vec};
use runtime::{
    FrameAllocation, Handle, Rights, Task,
    memory::{MappedPages, Permissions},
};

pub(crate) const BLOCK_SIZE: usize = 64 * 1024;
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
}

pub(crate) struct Block {
    pages: [Option<Page>; PAGES],
    pub dirty: u16,
    pub writable: u16,
}

pub(crate) struct Page {
    storage: Storage,
}

enum Storage {
    Bytes(Box<[u8]>),
    Frames {
        frames: Handle<FrameAllocation>,
        mapping: MappedPages,
    },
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
        })
    }

    fn read(&self, offset: usize, output: &mut [u8]) -> Result<(), Error> {
        match &self.storage {
            Storage::Bytes(bytes) => output.copy_from_slice(&bytes[offset..offset + output.len()]),
            Storage::Frames { mapping, .. } => mapping.read(offset, output)?,
        }
        Ok(())
    }

    fn guard(&self) -> Result<Option<MappedPages>, Error> {
        match &self.storage {
            Storage::Bytes(_) => Ok(None),
            Storage::Frames { frames, .. } => Ok(Some(MappedPages::map(
                frames,
                0,
                1,
                Permissions::ReadWrite,
            )?)),
        }
    }

    fn evictable(&self) -> Result<bool, Error> {
        match &self.storage {
            Storage::Bytes(_) => Ok(true),
            Storage::Frames { frames, .. } => {
                let state = frames.state()?;
                Ok(state.handle_owners == 1 && state.mappings == 1)
            }
        }
    }

    pub fn into_retained(self) -> Option<Handle<FrameAllocation>> {
        if let Storage::Frames { frames, mapping } = self.storage {
            let _mapping = mapping;
            if frames
                .state()
                .map_or(true, |state| state.handle_owners > 1 || state.mappings > 1)
            {
                return Some(frames);
            }
        }
        None
    }

    fn map(&mut self, task: &Handle<Task>) -> Result<Handle<FrameAllocation>, Error> {
        if let Storage::Bytes(bytes) = &self.storage {
            let mut frames = task.allocate(1, FRAME_RIGHTS)?;
            frames.write(0, bytes)?;
            let mapping = MappedPages::map(&frames, 0, 1, Permissions::ReadOnly)?;
            self.storage = Storage::Frames { frames, mapping };
        }
        let Storage::Frames { frames, .. } = &self.storage else {
            unreachable!()
        };
        Ok(frames.try_clone(FRAME_RIGHTS)?)
    }
}

impl Default for Block {
    fn default() -> Self {
        Self {
            pages: [const { None }; PAGES],
            dirty: 0,
            writable: 0,
        }
    }
}

impl Block {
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

    pub fn writeback_ranges(&self) -> Vec<core::ops::Range<usize>> {
        let pending = self.dirty | self.writable;
        let mut ranges: Vec<core::ops::Range<usize>> = Vec::new();
        for index in 0..PAGES {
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
        for page in self.pages.iter().flatten() {
            if !page.evictable()? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn map(
        &mut self,
        task: &Handle<Task>,
        index: usize,
        writable: bool,
    ) -> Result<Handle<FrameAllocation>, Error> {
        if self.pages[index].is_none() {
            self.pages[index] = Some(Page::zeroed()?);
        }
        let page = self.pages[index].as_mut().unwrap();
        if writable {
            let _guard = page.guard()?;
            self.writable |= 1 << index;
        }
        page.map(task)
    }
}

impl Content {
    pub fn len(&self) -> usize {
        self.length
    }
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }

    pub(crate) fn ensure(
        &mut self,
        offset: usize,
        load: impl FnOnce(&mut [u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if self.blocks.contains_key(&offset) {
            return Ok(());
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(BLOCK_SIZE)
            .map_err(|_| Error::NoSpace)?;
        bytes.resize(BLOCK_SIZE, 0);
        load(&mut bytes)?;
        let mut block = Block::default();
        for (index, chunk) in bytes.chunks_exact(PAGE_SIZE).enumerate() {
            let mut page = Page::zeroed()?;
            let Storage::Bytes(bytes) = &mut page.storage else {
                unreachable!()
            };
            bytes.copy_from_slice(chunk);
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

    pub(crate) fn prepare_write(&self, offset: usize, length: usize) -> Result<Write, Error> {
        let end = offset.checked_add(length).ok_or(Error::FileTooLarge)?;
        let resize = self.prepare_resize(self.length.max(end))?;
        let mut added = Vec::new();
        let mut guards = BTreeMap::new();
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
                        guards.insert(position, guard);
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
            guards,
            resize,
        } = prepared;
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
                Storage::Frames { .. } => guards[&(position & !(PAGE_SIZE - 1))]
                    .write(position % PAGE_SIZE, &input[done..done + count])
                    .expect("validated file page"),
            }
            block.dirty |= 1 << (position % BLOCK_SIZE / PAGE_SIZE);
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
        Ok(Resize { size, zero, guard })
    }

    pub(crate) fn apply_resize(&mut self, resize: Resize) -> Vec<Page> {
        let mut discarded = Vec::new();
        if let Some((position, offset, length)) = resize.zero
            && let Some(block) = self.blocks.get_mut(&(position & !(BLOCK_SIZE - 1)))
            && let Some(page) = block.pages[position % BLOCK_SIZE / PAGE_SIZE].as_mut()
        {
            if let Some(guard) = resize.guard {
                guard
                    .zero(offset, length)
                    .expect("validated file page tail");
            } else if let Storage::Bytes(bytes) = &mut page.storage {
                bytes[offset..offset + length].fill(0);
            }
        }
        if resize.size < self.length {
            let first = resize.size.div_ceil(PAGE_SIZE) * PAGE_SIZE;
            for (&base, block) in self.blocks.range_mut((first & !(BLOCK_SIZE - 1))..) {
                for (index, page) in block.pages.iter_mut().enumerate() {
                    if base + index * PAGE_SIZE >= first {
                        if let Some(page) = page.take() {
                            discarded.push(page);
                        }
                        block.dirty &= !(1 << index);
                        block.writable &= !(1 << index);
                    }
                }
            }
            self.blocks.retain(|base, _| *base < resize.size);
        }
        self.length = resize.size;
        discarded
    }

    pub(crate) fn resize(&mut self, size: usize) -> Result<Vec<Page>, Error> {
        let resize = self.prepare_resize(size)?;
        Ok(self.apply_resize(resize))
    }
}

pub(crate) struct Resize {
    size: usize,
    zero: Option<(usize, usize, usize)>,
    guard: Option<MappedPages>,
}

pub(crate) struct Write {
    offset: usize,
    added: Vec<(usize, usize, Page)>,
    guards: BTreeMap<usize, MappedPages>,
    resize: Resize,
}
