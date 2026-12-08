// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! File content, length, and extent tree updates.

use super::{extent::Extent, inode::Inode, volume::Volume};
use crate::{Error, block::MAX_BLOCK_SIZE};
use alloc::{rc::Rc, vec::Vec};

fn split_unwritten_extent(
    extents: &mut Vec<Extent>,
    pos: usize,
    extent: &Extent,
    logical: u32,
    physical: u32,
) {
    extents.remove(pos);
    let mut insert_pos = pos;
    if logical > extent.logical {
        extents.insert(
            insert_pos,
            Extent {
                length: logical - extent.logical,
                ..extent.clone()
            },
        );
        insert_pos += 1;
    }
    let remaining = extent.logical + extent.length - logical - 1;
    if remaining != 0 {
        extents.insert(
            insert_pos,
            Extent {
                logical: logical + 1,
                physical: physical + 1,
                length: remaining,
                ..extent.clone()
            },
        );
    }
    extents.insert(
        insert_pos,
        Extent {
            logical,
            physical,
            length: 1,
            unwritten: false,
        },
    );
}

impl Volume {
    fn max_file_size(&self) -> usize {
        let blocks = if self.indirect {
            self.indirect_capacity()
        } else {
            u32::MAX
        };
        blocks as usize * self.block_size
    }

    pub fn allocate_range(
        &mut self,
        number: u32,
        offset: usize,
        end: usize,
        keep_size: bool,
    ) -> Result<(), Error> {
        self.check_writable()?;
        if offset >= end || end > self.max_file_size() {
            return Err(Error::FileTooLarge);
        }
        let mut inode = self.inode(number)?;
        if inode.directory() {
            return Err(Error::IsDirectory);
        }
        if inode.symlink() || inode.special() {
            return Err(Error::InvalidRequest);
        }
        let mut extents = self.extents(&inode)?;
        let reservation = self.take_reservation(number);
        let result = self.check_space(&extents, offset, end).and_then(|()| {
            self.transaction(|volume| {
                let first = (offset / volume.block_size) as u32;
                let last = end.div_ceil(volume.block_size) as u32;
                volume.allocate_holes(&mut extents, first, last)?;
                if !keep_size && end as u64 > inode.size {
                    volume.zero_tail(&inode, end)?;
                    inode.size = end as u64;
                }
                volume.replace_extents(&mut inode, extents)?;
                volume.store_inode(&inode)
            })
        });
        if result.is_ok() {
            self.reconcile_reservation(number, reservation, None)?;
        } else {
            self.put_reservation(number, reservation);
        }
        result
    }

    pub fn write(&mut self, number: u32, offset: usize, input: &[u8]) -> Result<usize, Error> {
        let end = offset
            .checked_add(input.len())
            .filter(|end| *end <= self.max_file_size())
            .ok_or(Error::FileTooLarge)?;
        let inode = self.inode(number)?;
        if inode.directory() {
            return Err(Error::IsDirectory);
        }
        if inode.symlink() {
            return Err(Error::InvalidRequest);
        }
        if input.is_empty() {
            return Ok(0);
        }
        let extents = self.extents(&inode)?;
        let reservation = self.take_reservation(number);
        if let Err(error) = self.check_space(&extents, offset, end) {
            self.put_reservation(number, reservation);
            return Err(error);
        }
        let mut length = input.len();
        let result = loop {
            match self.write_blocks(&inode, offset, &input[..length], &extents) {
                Err(Error::NoSpace) if length > self.block_size => length /= 2,
                result => break result,
            }
        };
        if result.is_ok() {
            self.reconcile_reservation(number, reservation, None)?;
        } else {
            self.put_reservation(number, reservation);
        }
        result
    }

    fn write_blocks(
        &mut self,
        inode: &Inode,
        offset: usize,
        input: &[u8],
        extents: &[Extent],
    ) -> Result<usize, Error> {
        self.transaction(|volume| {
            let mut inode = inode.clone();
            let mut extents = extents.to_vec();
            let mut extents_changed = volume.allocate_holes(
                &mut extents,
                (offset / volume.block_size) as u32,
                (offset + input.len()).div_ceil(volume.block_size) as u32,
            )?;
            if offset as u64 > inode.size {
                volume.zero_tail(&inode, offset)?;
            }
            let mut done = 0;
            while done < input.len() {
                let position = offset + done;
                let logical = (position / volume.block_size) as u32;
                let inside = position % volume.block_size;
                let length = (volume.block_size - inside).min(input.len() - done);
                let pos = extents.partition_point(|e| e.logical + e.length <= logical);
                if pos >= extents.len() || extents[pos].logical > logical {
                    return Err(Error::InvalidData);
                }
                let extent = extents[pos].clone();
                let physical = extent.physical + logical - extent.logical;
                if extent.unwritten {
                    extents_changed = true;
                    split_unwritten_extent(&mut extents, pos, &extent, logical, physical);
                    if !(inside == 0 && length == volume.block_size) {
                        volume.stage(physical, volume.empty_block());
                    }
                }
                if inside == 0 && length == volume.block_size {
                    let mut full = [0u8; MAX_BLOCK_SIZE];
                    full[..length].copy_from_slice(&input[done..done + length]);
                    volume.stage(physical, Rc::new(full));
                } else {
                    volume.edit(physical, |bytes| {
                        bytes[inside..inside + length].copy_from_slice(&input[done..done + length]);
                        Ok(())
                    })?;
                }
                done += length;
            }
            let old_size = inode.size;
            inode.size = inode.size.max((offset + input.len()) as u64);
            if extents_changed {
                volume.replace_extents(&mut inode, extents)?;
            } else {
                volume
                    .extent_cache
                    .insert(inode.number, (inode.root, extents));
            }
            if extents_changed || inode.size != old_size {
                volume.store_inode(&inode)?;
            }
            Ok(input.len())
        })
    }

    fn allocate_holes(
        &mut self,
        extents: &mut Vec<Extent>,
        mut logical: u32,
        last: u32,
    ) -> Result<bool, Error> {
        let mut changed = false;
        while logical < last {
            let pos = extents.partition_point(|e| e.logical + e.length <= logical);
            if pos < extents.len() && extents[pos].logical <= logical {
                logical = (extents[pos].logical + extents[pos].length).min(last);
                continue;
            }
            let next_logical = extents.get(pos).map_or(last, |e| e.logical.min(last));
            let run = self.allocate_run(next_logical - logical)?;
            let length = run.end - run.start;
            extents.insert(
                pos,
                Extent {
                    logical,
                    physical: run.start,
                    length,
                    unwritten: true,
                },
            );
            changed = true;
            logical += length;
        }
        Ok(changed)
    }

    fn check_space(&mut self, extents: &[Extent], offset: usize, end: usize) -> Result<(), Error> {
        let first = (offset / self.block_size) as u32;
        let last = end.div_ceil(self.block_size) as u32;
        let allocated: u32 = extents
            .iter()
            .map(|extent| {
                (extent.logical + extent.length)
                    .min(last)
                    .saturating_sub(extent.logical.max(first))
            })
            .sum();
        let free = self
            .superblock_word(12)?
            .saturating_sub(self.reserved_capacity);
        if last - first - allocated > free {
            return Err(Error::NoSpace);
        }
        Ok(())
    }

    fn zero_tail(&mut self, inode: &Inode, end: usize) -> Result<(), Error> {
        let start = inode.size as usize;
        if start.is_multiple_of(self.block_size) {
            return Ok(());
        }
        let logical = (start / self.block_size) as u32;
        if let Some(extent) = self.extents(inode)?.into_iter().find(|extent| {
            !extent.unwritten && (extent.logical..extent.logical + extent.length).contains(&logical)
        }) {
            let block_size = self.block_size;
            self.edit(extent.physical + logical - extent.logical, |bytes| {
                bytes[start % block_size..(end - logical as usize * block_size).min(block_size)]
                    .fill(0);
                Ok(())
            })?;
        }
        Ok(())
    }

    pub fn truncate(&mut self, number: u32, size: usize) -> Result<(), Error> {
        if size > self.max_file_size() {
            return Err(Error::FileTooLarge);
        }
        let mut inode = self.inode(number)?;
        if inode.directory() {
            return Err(Error::IsDirectory);
        }
        if inode.symlink() {
            return Err(Error::InvalidRequest);
        }
        let reservation = self.take_reservation(number);
        let result = self.transaction(|volume| volume.resize(&mut inode, size));
        if result.is_ok() {
            self.reconcile_reservation(number, reservation, Some(size))?;
        } else {
            self.put_reservation(number, reservation);
        }
        result
    }

    pub fn resize(&mut self, inode: &mut Inode, size: usize) -> Result<(), Error> {
        let mut extents = self.extents(inode)?;
        let block_size = self.block_size;
        let keep = size.div_ceil(block_size) as u32;
        let mut released = Vec::new();
        if size as u64 <= inode.size
            || extents
                .iter()
                .any(|extent| extent.logical + extent.length > keep)
        {
            for extent in &mut extents {
                let remaining = keep.saturating_sub(extent.logical).min(extent.length);
                if remaining < extent.length {
                    released.push(extent.physical + remaining..extent.physical + extent.length);
                }
                extent.length = remaining;
            }
            extents.retain(|extent| extent.length != 0);
            if !size.is_multiple_of(block_size)
                && let Some(extent) = extents.iter().find(|extent| {
                    !extent.unwritten
                        && (extent.logical..extent.logical + extent.length).contains(&(keep - 1))
                })
            {
                self.edit(extent.physical + keep - 1 - extent.logical, |bytes| {
                    bytes[size % block_size..block_size].fill(0);
                    Ok(())
                })?;
            }
        }
        if size as u64 > inode.size {
            self.zero_tail(inode, size)?;
        }
        inode.size = size as u64;
        // Replacing an indirect tree validates its old pointers. The data blocks
        // must stay allocated until the replacement no longer references them.
        self.replace_extents(inode, extents)?;
        for blocks in released {
            self.free_run(blocks)?;
        }
        self.store_inode(inode)
    }

    pub fn replace_extents(
        &mut self,
        inode: &mut Inode,
        mut extents: Vec<Extent>,
    ) -> Result<(), Error> {
        if self.indirect {
            return self.replace_indirect(inode, extents);
        }
        let old_nodes = self.extent_blocks(inode)?;
        for number in old_nodes {
            self.free_block(number)?;
        }
        extents.sort_unstable_by_key(|extent| extent.logical);
        let mut merged: Vec<Extent> = Vec::new();
        for extent in extents {
            if let Some(last) = merged.last_mut().filter(|last| {
                last.logical + last.length == extent.logical
                    && last.physical + last.length == extent.physical
                    && last.unwritten == extent.unwritten
                    && last.length + extent.length < 32768
            }) {
                last.length += extent.length;
            } else {
                merged.push(extent);
            }
        }
        let data_blocks: u64 = merged.iter().map(|extent| u64::from(extent.length)).sum();
        let entries = (self.block_size - 12 - if self.checksum.enabled { 4 } else { 0 }) / 12;
        let seed = self.checksum.inode_seed(inode.number, inode.generation);
        let mut leaves = Vec::new();
        let mut depth = 0;
        let mut tree_blocks = 0;
        if merged.len() > 4 {
            for chunk in merged.chunks(entries) {
                let number = self.allocate_block()?;
                let mut bytes = Rc::new([0; MAX_BLOCK_SIZE]);
                extent_header(&mut Rc::make_mut(&mut bytes)[..], chunk.len(), entries, 0);
                for (index, extent) in chunk.iter().enumerate() {
                    extent_entry(&mut Rc::make_mut(&mut bytes)[..], 12 + index * 12, extent);
                }
                self.stage(number, bytes);
                self.mark_seal(number, 0, super::seal::Seal::Extent(seed));
                leaves.push((chunk[0].logical, number));
                tree_blocks += 1;
            }
            depth = 1;
            while leaves.len() > 4 {
                let mut parents = Vec::new();
                for chunk in leaves.chunks(entries) {
                    let number = self.allocate_block()?;
                    let mut bytes = Rc::new([0; MAX_BLOCK_SIZE]);
                    extent_header(
                        &mut Rc::make_mut(&mut bytes)[..],
                        chunk.len(),
                        entries,
                        depth,
                    );
                    for (index, &(logical, child)) in chunk.iter().enumerate() {
                        extent_index(
                            &mut Rc::make_mut(&mut bytes)[..],
                            12 + index * 12,
                            logical,
                            child,
                        );
                    }
                    self.stage(number, bytes);
                    self.mark_seal(number, 0, super::seal::Seal::Extent(seed));
                    parents.push((chunk[0].0, number));
                    tree_blocks += 1;
                }
                leaves = parents;
                depth += 1;
            }
        }
        inode.root.fill(0);
        if depth == 0 {
            extent_header(&mut inode.root, merged.len(), 4, 0);
            for (index, extent) in merged.iter().enumerate() {
                extent_entry(&mut inode.root, 12 + index * 12, extent);
            }
        } else {
            extent_header(&mut inode.root, leaves.len(), 4, depth);
            for (index, &(logical, child)) in leaves.iter().enumerate() {
                extent_index(&mut inode.root, 12 + index * 12, logical, child);
            }
        }
        inode.flags &= !0x40000;
        inode.sectors = (data_blocks + tree_blocks) * (self.block_size as u64 / 512)
            + inode.attribute_sectors(self.block_size);
        Ok(())
    }

    pub fn store_inode(&mut self, inode: &Inode) -> Result<(), Error> {
        let mut inode = inode.clone();
        let sectors = if inode.flags & 0x40000 != 0 {
            inode.sectors / (self.block_size as u64 / 512)
        } else {
            inode.sectors
        };
        self.edit_inode(inode.number, |bytes| {
            bytes[0..2].copy_from_slice(&inode.mode.to_le_bytes());
            bytes[2..4].copy_from_slice(&(inode.uid as u16).to_le_bytes());
            bytes[24..26].copy_from_slice(&(inode.gid as u16).to_le_bytes());
            bytes[120..122].copy_from_slice(&((inode.uid >> 16) as u16).to_le_bytes());
            bytes[122..124].copy_from_slice(&((inode.gid >> 16) as u16).to_le_bytes());
            store_timestamp(bytes, 8, 140, &mut inode.accessed)?;
            store_timestamp(bytes, 16, 136, &mut inode.modified)?;
            store_timestamp(bytes, 12, 132, &mut inode.changed)?;
            store_timestamp(bytes, 144, 148, &mut inode.birth)?;
            bytes[4..8].copy_from_slice(&(inode.size as u32).to_le_bytes());
            bytes[26..28].copy_from_slice(&inode.links.to_le_bytes());
            bytes[28..32].copy_from_slice(&(sectors as u32).to_le_bytes());
            bytes[116..118].copy_from_slice(&((sectors >> 32) as u16).to_le_bytes());
            bytes[32..36].copy_from_slice(&inode.flags.to_le_bytes());
            bytes[40..100].copy_from_slice(&inode.root);
            bytes[104..108].copy_from_slice(&inode.attribute_block.to_le_bytes());
            bytes[108..112].copy_from_slice(&((inode.size >> 32) as u32).to_le_bytes());
            Ok(())
        })?;
        if self.inode_cache.len() >= 256 {
            self.inode_cache.pop_first();
        }
        self.inode_cache.insert(inode.number, inode);
        Ok(())
    }
}

fn store_timestamp(
    bytes: &mut [u8],
    offset: usize,
    extra: usize,
    time: &mut crate::Timestamp,
) -> Result<(), Error> {
    let base = time.seconds as i32;
    let epoch = time
        .seconds
        .checked_sub(i64::from(base))
        .ok_or(Error::Unsupported)?
        >> 32;
    let extended =
        bytes.len() >= extra + 4 && usize::from(super::half(bytes, 128)) >= extra + 4 - 128;
    if time.nanoseconds >= 1_000_000_000 || !(0..=3).contains(&epoch) || !extended && epoch != 0 {
        return Err(Error::Unsupported);
    }
    if offset >= 128
        && (bytes.len() < offset + 4 || usize::from(super::half(bytes, 128)) < offset + 4 - 128)
    {
        *time = crate::Timestamp::default();
        return Ok(());
    }
    bytes[offset..offset + 4].copy_from_slice(&base.to_le_bytes());
    if extended {
        bytes[extra..extra + 4]
            .copy_from_slice(&((time.nanoseconds << 2) | epoch as u32).to_le_bytes());
    } else {
        time.nanoseconds = 0;
    }
    Ok(())
}

fn extent_header(bytes: &mut [u8], count: usize, max: usize, depth: u16) {
    bytes[..2].copy_from_slice(&0xf30au16.to_le_bytes());
    bytes[2..4].copy_from_slice(&(count as u16).to_le_bytes());
    bytes[4..6].copy_from_slice(&(max as u16).to_le_bytes());
    bytes[6..8].copy_from_slice(&depth.to_le_bytes());
}
fn extent_entry(bytes: &mut [u8], offset: usize, extent: &Extent) {
    bytes[offset..offset + 4].copy_from_slice(&extent.logical.to_le_bytes());
    let length = extent.length as u16 + if extent.unwritten { 32768 } else { 0 };
    bytes[offset + 4..offset + 6].copy_from_slice(&length.to_le_bytes());
    bytes[offset + 8..offset + 12].copy_from_slice(&extent.physical.to_le_bytes());
}
fn extent_index(bytes: &mut [u8], offset: usize, logical: u32, child: u32) {
    bytes[offset..offset + 4].copy_from_slice(&logical.to_le_bytes());
    bytes[offset + 4..offset + 8].copy_from_slice(&child.to_le_bytes());
}
