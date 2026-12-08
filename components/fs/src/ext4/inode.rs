// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use super::{half, volume::Volume, word};
use crate::Error;
use alloc::vec::Vec;

#[derive(Clone)]
pub(super) struct Inode {
    pub number: u32,
    pub generation: u32,
    pub size: u64,
    pub mode: u16,
    pub links: u16,
    pub sectors: u64,
    pub attribute_block: u32,
    pub orphan_next: u32,
    pub root: [u8; 60],
    pub uid: u32,
    pub gid: u32,
    pub accessed: crate::Timestamp,
    pub modified: crate::Timestamp,
    pub changed: crate::Timestamp,
    pub birth: crate::Timestamp,
    pub flags: u32,
}

#[derive(Clone)]
pub(super) struct Entry {
    pub inode: u32,
    pub name: Vec<u8>,
    pub file_type: u8,
}

impl Inode {
    pub fn parse(
        number: u32,
        bytes: &[u8],
        indirect: bool,
        block_size: usize,
    ) -> Result<Self, Error> {
        let size = u64::from(word(bytes, 4)) | u64::from(word(bytes, 108)) << 32;
        let mode = half(bytes, 0);
        if !matches!(
            mode & 0xf000,
            0x1000 | 0x2000 | 0x4000 | 0x6000 | 0x8000 | 0xa000 | 0xc000
        ) {
            return Err(Error::Unsupported);
        }
        let attribute_block = word(bytes, 104);
        let attribute_sectors = u64::from(attribute_block != 0) * (block_size as u64 / 512);
        let flags = word(bytes, 32);
        let mut sectors = u64::from(word(bytes, 28)) | u64::from(half(bytes, 116)) << 32;
        if flags & 0x40000 != 0 {
            sectors *= block_size as u64 / 512;
        }
        let data_sectors = sectors
            .checked_sub(attribute_sectors)
            .ok_or(Error::InvalidData)?;
        let fast_link = mode & 0xf000 == 0xa000 && data_sectors == 0 && size < 60;
        let special = matches!(mode & 0xf000, 0x1000 | 0x2000 | 0x6000 | 0xc000);
        if flags & !0x41000
            != if indirect || fast_link || special {
                0
            } else {
                0x80000
            }
            || flags & 0x1000 != 0 && mode & 0xf000 != 0x4000
            || flags & 0x40000 != 0 && (fast_link || special)
            || special && (size != 0 || data_sectors != 0)
            || word(bytes, 20) != 0 && half(bytes, 26) != 0
            || half(bytes, 118) != 0
            || size > i64::MAX as u64
            || bytes.len() == 256 && half(bytes, 128) > 128
        {
            return Err(Error::InvalidData);
        }
        let inode = Self {
            number,
            generation: word(bytes, 100),
            size,
            mode,
            links: half(bytes, 26),
            sectors,
            attribute_block,
            orphan_next: word(bytes, 20),
            root: bytes[40..100].try_into().unwrap(),
            uid: u32::from(half(bytes, 2)) | (u32::from(half(bytes, 120)) << 16),
            gid: u32::from(half(bytes, 24)) | (u32::from(half(bytes, 122)) << 16),
            accessed: timestamp(bytes, 8, 140),
            modified: timestamp(bytes, 16, 136),
            changed: timestamp(bytes, 12, 132),
            birth: timestamp(bytes, 144, 148),
            flags: word(bytes, 32),
        };
        inode
            .metadata(0, 0)
            .validate()
            .map_err(|_| Error::InvalidData)?;
        Ok(inode)
    }

    pub fn change_subdirectories(&mut self, change: i32) -> Result<(), Error> {
        if self.links != 1 {
            self.links = i32::from(self.links)
                .checked_add(change)
                .and_then(|links| u16::try_from(links).ok())
                .ok_or(Error::NoSpace)?;
        }
        Ok(())
    }

    pub fn directory(&self) -> bool {
        self.mode & 0xf000 == 0x4000
    }

    pub fn inline_symlink(&self, block_size: usize) -> bool {
        self.symlink()
            && self.sectors == self.attribute_sectors(block_size)
            && self.size < self.root.len() as u64
    }

    pub fn attribute_sectors(&self, block_size: usize) -> u64 {
        u64::from(self.attribute_block != 0) * (block_size as u64 / 512)
    }

    pub fn symlink(&self) -> bool {
        self.mode & 0xf000 == 0xa000
    }

    pub fn special(&self) -> bool {
        matches!(self.mode & 0xf000, 0x1000 | 0x2000 | 0x6000 | 0xc000)
    }

    pub fn device_node(&self) -> bool {
        matches!(self.mode & 0xf000, 0x2000 | 0x6000)
    }

    pub fn file_type(&self) -> u8 {
        if self.directory() {
            2
        } else if self.symlink() {
            7
        } else if self.mode & 0xf000 == 0x2000 {
            3
        } else if self.mode & 0xf000 == 0x6000 {
            4
        } else if self.mode & 0xf000 == 0x1000 {
            5
        } else if self.mode & 0xf000 == 0xc000 {
            6
        } else {
            1
        }
    }

    pub fn metadata(&self, device: u64, mount: u64) -> crate::Metadata {
        crate::Metadata {
            device,
            mount,
            rdev: if self.device_node() {
                // Ext4 stores old 8:8 and Linux's expanded device encodings in separate words.
                let old = word(&self.root, 0);
                u64::from(if old != 0 { old } else { word(&self.root, 4) })
            } else {
                0
            },
            inode: u64::from(self.number),
            size: self.size,
            blocks: self.sectors,
            links: u32::from(self.links),
            mode: u32::from(self.mode),
            uid: self.uid,
            gid: self.gid,
            accessed: self.accessed,
            modified: self.modified,
            changed: self.changed,
            birth: self.birth,
        }
    }
}

// REFERENCE: https://www.kernel.org/doc/html/v6.12/filesystems/ext4/inodes.html
fn timestamp(bytes: &[u8], offset: usize, extra: usize) -> crate::Timestamp {
    if offset >= 128
        && (bytes.len() < offset + 4 || usize::from(half(bytes, 128)) < offset + 4 - 128)
    {
        return crate::Timestamp::default();
    }
    let extended = if bytes.len() >= extra + 4 && usize::from(half(bytes, 128)) >= extra + 4 - 128 {
        word(bytes, extra)
    } else {
        0
    };
    crate::Timestamp {
        seconds: i64::from(word(bytes, offset) as i32) + (i64::from(extended & 3) << 32),
        nanoseconds: extended >> 2,
    }
}

impl Volume {
    pub fn read(
        &mut self,
        inode: &Inode,
        offset: usize,
        output: &mut [u8],
    ) -> Result<usize, Error> {
        let count = output
            .len()
            .min((inode.size as usize).saturating_sub(offset));
        if inode.inline_symlink(self.block_size) {
            let start = offset.min(inode.size as usize);
            output[..count].copy_from_slice(&inode.root[start..start + count]);
            return Ok(count);
        }
        let extents = self.extents(inode)?;
        let mut done = 0;
        while done < count {
            let position = offset + done;
            let logical = (position / self.block_size) as u32;
            let inside = position % self.block_size;
            let length = (self.block_size - inside).min(count - done);
            let extent = extents
                .iter()
                .find(|extent| (extent.logical..extent.logical + extent.length).contains(&logical));
            if let Some(extent) = extent.filter(|extent| !extent.unwritten) {
                let bytes = self.block(extent.physical + logical - extent.logical)?;
                output[done..done + length].copy_from_slice(&bytes[inside..inside + length]);
            } else {
                output[done..done + length].fill(0);
            }
            done += length;
        }
        Ok(count)
    }
}
