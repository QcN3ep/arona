// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Deferred checksums for staged metadata, with transaction undo for their identities.

use super::{journal::crc32c, volume::Volume};
use crate::Error;
use alloc::{collections::BTreeMap, rc::Rc, vec::Vec};

pub(super) type Key = (u32, usize);
pub(super) type Seals = BTreeMap<Key, Seal>;
pub(super) type Undo = BTreeMap<Key, Option<Seal>>;

#[derive(Clone, Copy)]
pub(super) enum Seal {
    Super,
    Group(u32),
    Bitmap(usize, bool),
    Inode(u32),
    Directory(u32, u32),
    Extent(u32),
}

impl Volume {
    pub fn mark_seal(&mut self, block: u32, offset: usize, seal: Seal) {
        if self.checksum.enabled {
            let key = (block, offset);
            if self.undo.is_some() {
                self.seal_undo
                    .entry(key)
                    .or_insert_with(|| self.seals.get(&key).copied());
            }
            self.seals.insert(key, seal);
        }
    }

    pub fn clear_seals(&mut self, block: u32) {
        let keys: Vec<_> = self
            .seals
            .range((block, 0)..=(block, usize::MAX))
            .map(|(key, _)| *key)
            .collect();
        for key in keys {
            if self.undo.is_some() {
                self.seal_undo
                    .entry(key)
                    .or_insert_with(|| self.seals.get(&key).copied());
            }
            self.seals.remove(&key);
        }
    }

    pub fn restore_seals(&mut self, undo: Undo) {
        for (key, seal) in undo {
            match seal {
                Some(seal) => {
                    self.seals.insert(key, seal);
                }
                None => {
                    self.seals.remove(&key);
                }
            }
        }
    }

    pub fn seal_pending(&mut self) -> Result<(), Error> {
        let bitmaps: Vec<_> = self
            .seals
            .iter()
            .filter_map(|(&(block, _), seal)| {
                if let Seal::Bitmap(index, inode) = *seal {
                    Some((block, index, inode))
                } else {
                    None
                }
            })
            .collect();
        for (block, index, inode) in bitmaps {
            let count = if inode {
                self.inodes_per_group
            } else {
                self.blocks_per_group
            };
            // A spill can retain a descriptor edit after its bitmap was already committed.
            let bitmap = self.block(block)?;
            let sum = crc32c(self.checksum.seed, &bitmap[..count as usize / 8]);
            self.edit_group(index, |bytes| {
                let low = if inode { 26 } else { 24 };
                bytes[low..low + 2].copy_from_slice(&(sum as u16).to_le_bytes());
                if bytes.len() == 64 {
                    let high = if inode { 58 } else { 56 };
                    bytes[high..high + 2].copy_from_slice(&((sum >> 16) as u16).to_le_bytes());
                }
                Ok(())
            })?;
        }
        let checksum = self.checksum;
        for (&(block, offset), seal) in &self.seals {
            if matches!(seal, Seal::Bitmap(..)) {
                continue;
            }
            let bytes = Rc::make_mut(self.pending.get_mut(&block).unwrap());
            match *seal {
                Seal::Super => checksum.superblock(&mut bytes[offset..offset + 1024]),
                Seal::Group(index) => {
                    let bytes = &mut bytes[offset..offset + self.descriptor_size];
                    let sum = checksum.group(index, bytes);
                    bytes[30..32].copy_from_slice(&sum.to_le_bytes());
                }
                Seal::Inode(number) => {
                    checksum.seal_inode(number, &mut bytes[offset..offset + self.inode_size]);
                }
                Seal::Directory(number, generation) => {
                    checksum.seal_directory(number, generation, &mut bytes[..self.block_size]);
                }
                Seal::Extent(seed) => checksum.seal_extent(seed, &mut bytes[..self.block_size]),
                Seal::Bitmap(..) => {}
            }
        }
        Ok(())
    }
}
