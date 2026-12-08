// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Direct and indirect block maps for ext2 and ext3 inodes.

use super::{extent::Extent, inode::Inode, volume::Volume, word};
use crate::Error;
use alloc::{collections::BTreeSet, vec::Vec};

impl Volume {
    pub(super) fn indirect_capacity(&self) -> u32 {
        let stride = (self.block_size / 4) as u32;
        12 + stride + stride.pow(2) + stride.pow(3)
    }

    pub(super) fn indirect_map(&mut self, inode: &Inode) -> Result<(Vec<Extent>, Vec<u32>), Error> {
        let mut extents = Vec::new();
        let mut nodes = Vec::new();
        let mut seen = BTreeSet::new();
        let stride = (self.block_size / 4) as u32;
        let mut logical = 0;
        for index in 0..15 {
            let depth = (index as u32).saturating_sub(11);
            let block = word(&inode.root, index * 4);
            self.read_indirect(block, depth, logical, &mut seen, &mut extents, &mut nodes)?;
            logical += stride.pow(depth);
        }
        Ok((extents, nodes))
    }

    fn read_indirect(
        &mut self,
        block: u32,
        depth: u32,
        logical: u32,
        seen: &mut BTreeSet<u32>,
        extents: &mut Vec<Extent>,
        nodes: &mut Vec<u32>,
    ) -> Result<(), Error> {
        if block == 0 {
            return Ok(());
        }
        if !self.allocated_block(block)? || !seen.insert(block) {
            return Err(Error::InvalidData);
        }
        if depth == 0 {
            if let Some(last) = extents.last_mut()
                && last.logical + last.length == logical
                && last.physical + last.length == block
            {
                last.length += 1;
            } else {
                extents.push(Extent {
                    logical,
                    physical: block,
                    length: 1,
                    unwritten: false,
                });
            }
            return Ok(());
        }
        nodes.push(block);
        let pointers = self.block(block)?;
        let stride = (self.block_size / 4) as u32;
        let span = stride.pow(depth - 1);
        for index in 0..stride {
            self.read_indirect(
                word(&pointers[..], index as usize * 4),
                depth - 1,
                logical + index * span,
                seen,
                extents,
                nodes,
            )?;
        }
        Ok(())
    }

    pub(super) fn replace_indirect(
        &mut self,
        inode: &mut Inode,
        mut extents: Vec<Extent>,
    ) -> Result<(), Error> {
        for block in self.indirect_map(inode)?.1 {
            self.free_block(block)?;
        }
        extents.sort_unstable_by_key(|extent| extent.logical);
        let capacity = self.indirect_capacity();
        let mut data = 0u64;
        let mut nodes = 0u64;
        inode.root.fill(0);
        for extent in extents {
            let end = extent
                .logical
                .checked_add(extent.length)
                .filter(|&end| end <= capacity)
                .ok_or(Error::FileTooLarge)?;
            for logical in extent.logical..end {
                let block = extent.physical + logical - extent.logical;
                if extent.unwritten {
                    self.stage(block, self.empty_block());
                }
                self.write_indirect(&mut inode.root, logical, block, &mut nodes)?;
                data += 1;
            }
        }
        inode.sectors = (data + nodes) * (self.block_size as u64 / 512)
            + inode.attribute_sectors(self.block_size);
        Ok(())
    }

    fn write_indirect(
        &mut self,
        root: &mut [u8],
        logical: u32,
        block: u32,
        nodes: &mut u64,
    ) -> Result<(), Error> {
        if logical < 12 {
            put_pointer(root, logical as usize, block);
            return Ok(());
        }
        let stride = (self.block_size / 4) as u32;
        let mut index = logical - 12;
        let mut depth = 1;
        while index >= stride.pow(depth) {
            index -= stride.pow(depth);
            depth += 1;
        }
        let root_slot = 11 + depth as usize;
        let mut indirect = word(root, root_slot * 4);
        if indirect == 0 {
            indirect = self.new_indirect(nodes)?;
            put_pointer(root, root_slot, indirect);
        }
        for level in (0..depth).rev() {
            let span = stride.pow(level);
            let slot = (index / span) as usize;
            index %= span;
            let next = if level == 0 {
                block
            } else {
                let bytes = self.block(indirect)?;
                let child = word(&bytes[..], slot * 4);
                if child == 0 {
                    self.new_indirect(nodes)?
                } else {
                    child
                }
            };
            self.edit(indirect, |bytes| {
                put_pointer(bytes, slot, next);
                Ok(())
            })?;
            indirect = next;
        }
        Ok(())
    }

    fn new_indirect(&mut self, nodes: &mut u64) -> Result<u32, Error> {
        let pointer = self.allocate_block()?;
        self.stage(pointer, self.empty_block());
        *nodes += 1;
        Ok(pointer)
    }
}

fn put_pointer(bytes: &mut [u8], index: usize, number: u32) {
    bytes[index * 4..index * 4 + 4].copy_from_slice(&number.to_le_bytes());
}
