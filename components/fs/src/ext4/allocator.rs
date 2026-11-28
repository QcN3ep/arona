// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! ext4 bitmap and free count updates.

use super::{half, volume::Volume, word};
use crate::Error;

impl Volume {
    pub fn allocate_block(&mut self) -> Result<u32, Error> {
        Ok(self.allocate_run(1)?.start)
    }

    pub fn allocate_run(&mut self, count: u32) -> Result<core::ops::Range<u32>, Error> {
        if self.superblock_word(12)? <= self.reserved_capacity {
            return Err(Error::NoSpace);
        }
        let hint_group = (self.allocation_hint.saturating_sub(self.first_data_block)
            / self.blocks_per_group) as usize
            % self.groups.len();
        for offset in 0..self.groups.len() {
            let group = (hint_group + offset) % self.groups.len();
            let first = self.group_start(group as u32);
            let end = first.saturating_add(self.blocks_per_group).min(self.blocks);
            let bitmap = self.group_bitmap(group, false)?;
            let hint = self.allocation_hint.clamp(first, end);
            for range in [hint..end, first..hint] {
                if let Some(start) = range.clone().find(|number| {
                    bitmap[(*number - first) as usize / 8] & (1 << ((*number - first) % 8)) == 0
                        && self.data_block(*number)
                }) {
                    let limit = range.end.min(start.saturating_add(count));
                    let mut stop = start + 1;
                    while stop < limit
                        && bitmap[(stop - first) as usize / 8] & (1 << ((stop - first) % 8)) == 0
                        && self.data_block(stop)
                    {
                        stop += 1;
                    }
                    drop(bitmap);
                    let available = self
                        .superblock_word(12)?
                        .saturating_sub(self.reserved_capacity);
                    stop = stop.min(start + available);
                    self.update_bitmap(
                        group,
                        false,
                        (start - first) as usize..(stop - first) as usize,
                        true,
                    )?;
                    self.count(group, 12, 12, -((stop - start) as i32))?;
                    self.allocation_hint = stop % self.blocks;
                    for number in start..stop {
                        self.stage(number, self.empty_block());
                    }
                    return Ok(start..stop);
                }
            }
        }
        Err(Error::NoSpace)
    }

    pub fn free_block(&mut self, number: u32) -> Result<(), Error> {
        self.free_run(number..number + 1)
    }

    pub fn free_run(&mut self, range: core::ops::Range<u32>) -> Result<(), Error> {
        let mut start = range.start;
        while start < range.end {
            if !self.data_block(start) {
                return Err(Error::InvalidData);
            }
            let group = self.group_index(start)? as usize;
            let first = self.group_start(group as u32);
            let end = range.end.min(first.saturating_add(self.blocks_per_group));
            self.update_bitmap(
                group,
                false,
                (start - first) as usize..(end - first) as usize,
                false,
            )?;
            self.count(group, 12, 12, (end - start) as i32)?;
            start = end;
        }
        Ok(())
    }

    pub fn allocate_inode(&mut self, directory: bool) -> Result<u32, Error> {
        let first_inode = self.superblock_word(84)?.max(11);
        let hint = self.inode_hint.max(first_inode).min(self.inodes);
        let first_group = ((hint - 1) / self.inodes_per_group) as usize;
        for offset in 0..=self.groups.len() {
            let group = (first_group + offset) % self.groups.len();
            let bitmap = self.group_bitmap(group, true)?;
            let start = if offset == 0 {
                (hint - 1) % self.inodes_per_group
            } else {
                0
            };
            let end = if offset == self.groups.len() {
                (hint - 1) % self.inodes_per_group
            } else {
                self.inodes_per_group
            };
            for bit in start..end {
                let number = group as u32 * self.inodes_per_group + bit + 1;
                if number > self.inodes {
                    break;
                }
                if number >= first_inode && bitmap[bit as usize / 8] & (1 << (bit % 8)) == 0 {
                    drop(bitmap);
                    self.update_bitmap(group, true, bit as usize..bit as usize + 1, true)?;
                    self.count(group, 14, 16, -1)?;
                    if directory {
                        self.directory_count(group, 1)?;
                    }
                    self.inode_hint = number.saturating_add(1).min(self.inodes);
                    return Ok(number);
                }
            }
        }
        Err(Error::NoSpace)
    }

    pub fn free_inode(&mut self, number: u32, directory: bool) -> Result<(), Error> {
        let group = ((number - 1) / self.inodes_per_group) as usize;
        self.update_bitmap(
            group,
            true,
            ((number - 1) % self.inodes_per_group) as usize
                ..((number - 1) % self.inodes_per_group) as usize + 1,
            false,
        )?;
        self.inode_hint = self.inode_hint.min(number);
        self.count(group, 14, 16, 1)?;
        if directory {
            self.directory_count(group, -1)?;
        }
        self.edit_inode(number, |bytes| {
            bytes.fill(0);
            Ok(())
        })
    }

    fn count(
        &mut self,
        group: usize,
        field: usize,
        sb_field: usize,
        change: i32,
    ) -> Result<(), Error> {
        self.edit_group(group, |bytes| {
            let offset = field;
            let value = i32::from(half(bytes, offset))
                .checked_add(change)
                .and_then(|v| u16::try_from(v).ok())
                .ok_or(Error::InvalidData)?;
            bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
            Ok(())
        })?;
        self.edit_superblock(|bytes| {
            let value = i64::from(word(bytes, sb_field))
                .checked_add(i64::from(change))
                .and_then(|v| u32::try_from(v).ok())
                .ok_or(Error::InvalidData)?;
            bytes[sb_field..sb_field + 4].copy_from_slice(&value.to_le_bytes());
            Ok(())
        })
    }

    fn directory_count(&mut self, group: usize, change: i32) -> Result<(), Error> {
        self.edit_group(group, |bytes| {
            let offset = 16;
            let count = i32::from(half(bytes, offset))
                .checked_add(change)
                .and_then(|n| u16::try_from(n).ok())
                .ok_or(Error::InvalidData)?;
            bytes[offset..offset + 2].copy_from_slice(&count.to_le_bytes());
            Ok(())
        })
    }
}
