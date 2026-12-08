// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! ext4 update staging and write failure state.

use super::{checksum::Checksum, inode::Inode, volume::Volume};
use crate::{Error, block::MAX_BLOCK_SIZE};
use alloc::rc::Rc;

impl Volume {
    pub fn check_writable(&self) -> Result<(), Error> {
        if self.closed {
            return Err(Error::Unavailable);
        }
        if let Some(error) = self.failure {
            return Err(error);
        }
        if self.disk.read_only() || !self.indirect && self.journal.is_none() {
            return Err(Error::ReadOnly);
        }
        if !self.disk.supports_flush() {
            return Err(Error::Unsupported);
        }
        Ok(())
    }

    pub fn transaction<T>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<T, Error> {
        self.check_writable()?;
        if self.undo.is_some() {
            return Err(Error::InvalidRequest);
        }
        let hints = (self.allocation_hint, self.inode_hint);
        self.undo = Some(alloc::collections::BTreeMap::new());
        let result = operation(self);
        let undo = self.undo.take().unwrap();
        let seal_undo = core::mem::take(&mut self.seal_undo);
        let value = match result {
            Ok(value) => value,
            Err(error) => {
                self.restore(undo);
                self.restore_seals(seal_undo);
                (self.allocation_hint, self.inode_hint) = hints;
                return Err(error);
            }
        };
        if self
            .journal
            .as_ref()
            .is_some_and(|journal| journal.check_capacity(self.pending.len()).is_err())
        {
            let changed = undo
                .keys()
                .map(|number| (*number, self.pending.remove(number).unwrap()))
                .collect::<alloc::collections::BTreeMap<_, _>>();
            let seals = self
                .seals
                .iter()
                .filter(|((block, _), seal)| {
                    changed.contains_key(block) || matches!(seal, super::seal::Seal::Bitmap(index, _) if changed.contains_key(&(self.first_data_block + 1 + *index as u32 / self.descriptors_per_block)))
                })
                .map(|(key, seal)| (*key, *seal))
                .collect::<super::seal::Seals>();
            self.restore(undo);
            self.restore_seals(seal_undo);
            self.journal
                .as_ref()
                .unwrap()
                .check_capacity(changed.len())?;
            self.commit_pending()?;
            self.pending.extend(changed);
            self.seals.extend(seals);
        }
        if self.journal.is_none() && self.pending.len() >= 1024 {
            self.commit_pending()?;
        }
        Ok(value)
    }

    pub(super) fn submit_writeback(&mut self) -> Result<(), Error> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        if self.closed {
            return Err(Error::Unavailable);
        }
        self.commit_pending_inner(true)
    }

    fn commit_pending(&mut self) -> Result<(), Error> {
        self.commit_pending_inner(false)
    }

    fn commit_pending_inner(&mut self, writeback: bool) -> Result<(), Error> {
        if self.pending.is_empty() {
            return Ok(());
        }
        self.begin_update()?;
        self.seal_pending()?;
        let pending = core::mem::take(&mut self.pending);
        let result = if let Some(journal) = self.journal.as_mut() {
            journal.commit(&self.disk, self.start, &pending)
        } else {
            let address = |number| self.start + u64::from(number) * self.block_size as u64;
            pending
                .iter()
                .try_for_each(|(&number, bytes)| {
                    self.disk.write(address(number), &bytes[..self.block_size])
                })
                .and_then(|()| {
                    if writeback {
                        self.disk.writeback_image(
                            pending
                                .keys()
                                .map(|&number| (address(number), self.block_size)),
                        )
                    } else {
                        Ok(())
                    }
                })
        };
        if let Err(error) = result {
            self.failure = Some(error);
            self.clear_cache();
            return Err(error);
        }
        self.seals.clear();
        for (number, bytes) in pending {
            self.cache_block(number, bytes);
        }
        Ok(())
    }

    fn begin_update(&mut self) -> Result<(), Error> {
        if !self.disk.supports_flush() {
            return Err(Error::Unsupported);
        }
        if !self.dirty {
            let superblock = self.first_data_block;
            let staged = self.pending.remove(&superblock);
            let original = self.block(superblock);
            if let Some(bytes) = staged {
                self.pending.insert(superblock, bytes);
            }
            let mut bytes = original?;
            update_superblock_state(&mut bytes, self.superblock_offset(), false, self.checksum);
            let result = self
                .disk
                .write(
                    self.start + u64::from(superblock) * self.block_size as u64,
                    &bytes[..self.block_size],
                )
                .and_then(|_| self.disk.flush());
            if let Err(error) = result {
                self.failure = Some(error);
                return Err(error);
            }
            self.cache_block(superblock, bytes);
            self.dirty = true;
        }
        let superblock = self.first_data_block;
        let offset = self.superblock_offset();
        if let Some(bytes) = self.pending.get_mut(&superblock) {
            update_superblock_state(bytes, offset, false, self.checksum);
        }
        Ok(())
    }

    pub fn sync(&mut self) -> Result<(), Error> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        if self.closed {
            return Err(Error::Unavailable);
        }
        let had_pending = !self.pending.is_empty();
        self.commit_pending()?;
        if !had_pending
            && self.dirty
            && let Err(error) = self.disk.flush()
        {
            self.failure = Some(error);
            return Err(error);
        }
        Ok(())
    }

    pub fn unmount(&mut self) -> Result<(), Error> {
        self.sync()?;
        self.mark_clean()?;
        self.disk.release(self.start);
        self.closed = true;
        Ok(())
    }

    pub fn mark_clean(&mut self) -> Result<(), Error> {
        if self.dirty {
            let superblock = self.first_data_block;
            let mut bytes = self.block(superblock)?;
            update_superblock_state(&mut bytes, self.superblock_offset(), true, self.checksum);
            if let Err(error) = self
                .disk
                .write(
                    self.start + u64::from(superblock) * self.block_size as u64,
                    &bytes[..self.block_size],
                )
                .and_then(|_| self.disk.flush())
            {
                self.failure = Some(error);
                return Err(error);
            }
            self.dirty = false;
            self.cache_block(superblock, bytes);
        }
        Ok(())
    }

    fn restore(
        &mut self,
        undo: alloc::collections::BTreeMap<u32, Option<Rc<[u8; MAX_BLOCK_SIZE]>>>,
    ) {
        for (number, previous) in undo {
            match previous {
                Some(bytes) => {
                    self.pending.insert(number, bytes);
                }
                None => {
                    self.pending.remove(&number);
                }
            }
        }
        self.clear_cache();
    }

    fn remember(&mut self, number: u32) {
        if let Some(undo) = &mut self.undo {
            undo.entry(number)
                .or_insert_with(|| self.pending.get(&number).cloned());
        }
        self.verified_bitmaps.remove(&number);
    }

    pub fn stage(&mut self, number: u32, bytes: Rc<[u8; MAX_BLOCK_SIZE]>) {
        self.remember(number);
        self.clear_seals(number);
        self.pending.insert(number, bytes);
    }

    pub fn edit(
        &mut self,
        number: u32,
        operation: impl FnOnce(&mut [u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.remember(number);
        if !self.pending.contains_key(&number) {
            let bytes = self.block(number)?;
            self.pending.insert(number, bytes);
        }
        operation(&mut Rc::make_mut(self.pending.get_mut(&number).unwrap())[..])
    }

    pub fn edit_inode(
        &mut self,
        number: u32,
        operation: impl FnOnce(&mut [u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let (block, offset) = self.inode_location(number);
        let size = self.inode_size;
        self.inode_cache.remove(&number);
        self.extent_cache.remove(&number);
        self.mark_seal(block, offset, super::seal::Seal::Inode(number));
        self.edit(block, |bytes| {
            let inode = &mut bytes[offset..offset + size];
            operation(inode)?;
            Ok(())
        })
    }

    pub fn is_open(&self, number: u32) -> bool {
        self.open
            .get(&number)
            .and_then(alloc::rc::Weak::upgrade)
            .is_some()
    }

    pub fn close(&mut self, number: u32) {
        self.open.remove(&number);
        self.take_reservation(number);
        if self.failure.is_some() {
            return;
        }
        let result = self.inode(number).and_then(|mut inode: Inode| {
            if inode.links == 0 {
                self.transaction(|volume| {
                    volume.remove_orphan(&inode)?;
                    volume.destroy_inode(&mut inode)
                })
            } else {
                Ok(())
            }
        });
        if let Err(error) = result {
            self.failure = Some(error);
        }
    }
}

fn update_superblock_state(
    bytes: &mut Rc<[u8; MAX_BLOCK_SIZE]>,
    offset: usize,
    clean: bool,
    checksum: Checksum,
) {
    let state = if clean { 1u16 } else { 0u16 };
    Rc::make_mut(bytes)[offset + 58..offset + 60].copy_from_slice(&state.to_le_bytes());
    let incompat = super::word(&bytes[..], offset + 96);
    let incompat = if clean { incompat & !4 } else { incompat | 4 };
    Rc::make_mut(bytes)[offset + 96..offset + 100].copy_from_slice(&incompat.to_le_bytes());
    checksum.superblock(&mut Rc::make_mut(bytes)[offset..offset + 1024]);
}
