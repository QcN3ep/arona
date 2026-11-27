// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Inode caches shared by ordinary I/O and mapped files, with writeback at synchronization boundaries.

use crate::{
    Attributes, DirEntry, Error, Metadata, ReadAt, Statistics, backend,
    content::{BLOCK_SIZE, Content},
};
use alloc::{boxed::Box, collections::BTreeMap, rc::Rc, vec::Vec};
use core::cell::{Cell, RefCell};
use runtime::{FrameAllocation, Handle, Rights, Task};

const MAX_BLOCKS: usize = 16;

#[derive(Default)]
pub(crate) struct Cache {
    files: RefCell<BTreeMap<(u64, u64), Rc<Cached>>>,
    next_revision: Rc<Cell<u64>>,
}

pub(crate) struct Cached {
    file: Box<dyn backend::File>,
    content: Rc<RefCell<Content>>,
    shared: bool,
    state: RefCell<State>,
    next_revision: Rc<Cell<u64>>,
}

#[derive(Default)]
struct State {
    status: Option<(runtime::memory::AtomicPageWriter, Handle<FrameAllocation>)>,
    generation: u64,
    window_epoch: u64,
    revision: u64,
    writable_mapped: bool,
}

// REFERENCE: https://docs.kernel.org/locking/seqlock.html
fn write_status(
    writer: &runtime::memory::AtomicPageWriter,
    length: u64,
    generation: u64,
    window_epoch: u64,
) {
    let sequence = writer.load_u64(0).unwrap_or(0);
    writer.store_u64(0, sequence.wrapping_add(1));
    core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
    writer.store_u64(1, length);
    writer.store_u64(2, generation);
    writer.store_u64(3, window_epoch);
    writer.store_u64(0, sequence.wrapping_add(2));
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
        self.reclaim()?;
        let metadata = file.metadata()?;
        if crate::FileType::from_mode(metadata.mode) != crate::FileType::Regular {
            return Ok(file);
        }
        let key = (metadata.device, metadata.inode);
        if let Some(entry) = self.files.borrow().get(&key) {
            return Ok(Box::new(Rc::clone(entry)));
        }
        let shared = file.shared_content();
        let content = match shared.as_ref() {
            Some(content) => Rc::clone(content),
            None => {
                let mut content = Content::default();
                content.resize(file.len())?;
                Rc::new(RefCell::new(content))
            }
        };
        let entry = Rc::new(Cached {
            file,
            content,
            shared: shared.is_some(),
            state: RefCell::new(State {
                revision: next_revision(&self.next_revision),
                ..State::default()
            }),
            next_revision: Rc::clone(&self.next_revision),
        });
        self.files.borrow_mut().insert(key, Rc::clone(&entry));
        Ok(Box::new(entry))
    }

    pub(crate) fn reclaim(&self) -> Result<(), Error> {
        let mut files = self.files.borrow_mut();
        let keys: Vec<_> = files
            .iter()
            .filter(|(_, file)| Rc::strong_count(file) == 1)
            .map(|(key, _)| *key)
            .collect();
        for key in keys {
            // Retain dirty files after a failed close-time writeback. Explicit sync
            // reports the error without preventing access to unrelated files.
            if files[&key].flush().is_ok() {
                files.remove(&key);
            }
        }
        Ok(())
    }

    pub(crate) fn sync(&self) -> Result<(), Error> {
        for file in self.files.borrow().values() {
            file.flush()?;
        }
        self.reclaim()
    }
}

impl Cached {
    fn publish(&self, truncated: bool) -> Result<(), Error> {
        let mut state = self.state.borrow_mut();
        state.revision = next_revision(&self.next_revision);
        if truncated {
            state.generation = state.generation.checked_add(1).ok_or(Error::Unavailable)?;
        }
        if let Some((writer, _)) = &state.status {
            write_status(
                writer,
                self.file.len() as u64,
                state.generation,
                state.window_epoch,
            );
        }
        Ok(())
    }

    fn invalidate_windows(&self) -> Result<(), Error> {
        let mut state = self.state.borrow_mut();
        state.window_epoch = state
            .window_epoch
            .checked_add(1)
            .ok_or(Error::Unavailable)?;
        if let Some((writer, _)) = &state.status {
            write_status(
                writer,
                self.file.len() as u64,
                state.generation,
                state.window_epoch,
            );
        }
        Ok(())
    }

    fn ensure(&self, base: usize) -> Result<(), Error> {
        if self.content.borrow().blocks.contains_key(&base) {
            return Ok(());
        }
        if !self.shared && self.content.borrow().blocks.len() >= MAX_BLOCKS {
            let mut victim = None;
            for (&offset, block) in &self.content.borrow().blocks {
                if block.evictable()? {
                    victim = Some(offset);
                    break;
                }
            }
            if let Some(victim) = victim {
                self.flush()?;
                self.content.borrow_mut().blocks.remove(&victim);
            }
        }
        if self.shared {
            self.content.borrow_mut().blocks.entry(base).or_default();
            return Ok(());
        }
        self.content.borrow_mut().ensure(base, |bytes| {
            if !self.shared {
                let count = bytes.len().min(self.file.len().saturating_sub(base));
                self.file.read_exact_at(base, &mut bytes[..count])?;
            }
            Ok(())
        })
    }

    fn flush(&self) -> Result<(), Error> {
        if !self.shared {
            let content = self.content.borrow();
            for (&offset, block) in &content.blocks {
                for range in block.writeback_ranges() {
                    if offset + range.start >= self.file.len() {
                        continue;
                    }
                    let count = range.len().min(self.file.len() - offset - range.start);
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
        }
        self.file.fsync()?;
        for block in self.content.borrow_mut().blocks.values_mut() {
            block.dirty = 0;
        }
        Ok(())
    }

    fn write(&self, offset: usize, bytes: &[u8]) -> Result<usize, Error> {
        if bytes.is_empty() {
            return Ok(0);
        }
        offset
            .checked_add(bytes.len())
            .filter(|end| *end <= 2 * 1024 * 1024 * 1024)
            .ok_or(Error::FileTooLarge)?;
        self.file.check_writable()?;
        if self.shared {
            let count = self.file.write_at(offset, bytes)?;
            self.publish(false)?;
            return Ok(count);
        }
        let mut done = 0;
        while done < bytes.len() {
            let position = offset + done;
            let base = position & !(BLOCK_SIZE - 1);
            let count = (BLOCK_SIZE - position % BLOCK_SIZE).min(bytes.len() - done);
            let result = self.ensure(base).and_then(|()| {
                let prepared = self.content.borrow().prepare_write(position, count)?;
                let reserve_start = position & !4095;
                let reserve_end = (position + count)
                    .next_multiple_of(4096)
                    .min(self.file.len().max(position + count));
                self.file
                    .prepare_write(reserve_start, reserve_end - reserve_start)?;
                self.content
                    .borrow_mut()
                    .apply_write(prepared, &bytes[done..done + count]);
                Ok(())
            });
            if let Err(error) = result {
                if done == 0 {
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
        self.file.len()
    }
    fn read_at(&self, offset: usize, output: &mut [u8]) -> Result<usize, Error> {
        if self.file.hugepage_size() != 0 {
            return self.file.read_at(offset, output);
        }
        let count = output.len().min(self.file.len().saturating_sub(offset));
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
        self.file.metadata()
    }
    fn parent_metadata(&self) -> Result<Option<Metadata>, Error> {
        self.file.parent_metadata()
    }
    fn set_attributes(&self, attributes: Attributes) -> Result<(), Error> {
        self.invalidate_windows()?;
        self.flush()?;
        self.file.set_attributes(attributes)
    }
    fn append(&self, bytes: &[u8]) -> Result<(usize, usize), Error> {
        if self.file.hugepage_size() != 0 {
            let result = self.file.append(bytes)?;
            self.publish(false)?;
            return Ok(result);
        }
        let offset = self.file.len();
        self.write(offset, bytes).map(|count| (offset, count))
    }
    fn fsync(&self) -> Result<(), Error> {
        self.flush()
    }
    fn write_at(&self, offset: usize, bytes: &[u8]) -> Result<usize, Error> {
        if self.file.hugepage_size() != 0 {
            let count = self.file.write_at(offset, bytes)?;
            self.publish(false)?;
            return Ok(count);
        }
        self.write(offset, bytes)
    }
    fn truncate(&self, size: usize) -> Result<(), Error> {
        self.invalidate_windows()?;
        self.flush()?;
        let resize = self.content.borrow().prepare_resize(size)?;
        self.file.truncate(size)?;
        self.content.borrow_mut().apply_resize(resize);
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
    fn map_huge(&self, offset: usize) -> Result<Handle<FrameAllocation>, Error> {
        self.file.map_huge(offset)
    }
    fn window_epoch(&self) -> u64 {
        self.state.borrow().window_epoch
    }
    fn mapping_state(
        &self,
        _task: &'static Handle<Task>,
    ) -> Result<Handle<FrameAllocation>, Error> {
        let mut state = self.state.borrow_mut();
        if state.status.is_none() {
            let (writer, status) = runtime::memory::AtomicPageWriter::new()?;
            write_status(
                &writer,
                self.file.len() as u64,
                state.generation,
                state.window_epoch,
            );
            state.status = Some((writer, status));
        }
        Ok(state
            .status
            .as_ref()
            .unwrap()
            .1
            .try_clone(Rights::READ | Rights::MAP | Rights::TRANSFER)?)
    }
    fn map_page(
        &self,
        task: &'static Handle<Task>,
        offset: usize,
        writable: bool,
    ) -> Result<Handle<FrameAllocation>, Error> {
        if !offset.is_multiple_of(4096) || offset >= self.file.len() {
            return Err(Error::InvalidRequest);
        }
        if writable {
            self.file.check_writable()?;
            if !self.shared {
                self.file
                    .prepare_write(offset, 4096.min(self.file.len() - offset))?;
            }
        }
        let base = offset & !(BLOCK_SIZE - 1);
        self.ensure(base)?;
        let frames = self
            .content
            .borrow_mut()
            .blocks
            .get_mut(&base)
            .unwrap()
            .map(task, (offset - base) / 4096, writable)?;
        if writable {
            self.state.borrow_mut().writable_mapped = true;
            self.publish(false)?;
        }
        Ok(frames)
    }
}
