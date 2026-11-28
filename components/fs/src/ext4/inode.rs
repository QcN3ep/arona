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
    pub fn parse(number: u32, bytes: &[u8]) -> Result<Self, Error> {
        let size = u64::from(word(bytes, 4)) | u64::from(word(bytes, 108)) << 32;
        let mode = half(bytes, 0);
        if !matches!(mode & 0xf000, 0x8000 | 0x4000 | 0xa000) {
            return Err(Error::Unsupported);
        }
        let fast_link = mode & 0xf000 == 0xa000 && word(bytes, 28) == 0 && size < 60;
        if word(bytes, 32) & !0x41000 != if fast_link { 0 } else { 0x80000 }
            || word(bytes, 32) & 0x1000 != 0 && mode & 0xf000 != 0x4000
            || word(bytes, 32) & 0x40000 != 0 && fast_link
            || word(bytes, 20) != 0 && half(bytes, 26) != 0
            || word(bytes, 104) != 0
            || half(bytes, 118) != 0
            || size > 2 * 1024 * 1024 * 1024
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
            sectors: u64::from(word(bytes, 28)) | u64::from(half(bytes, 116)) << 32,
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

    pub fn symlink(&self) -> bool {
        self.mode & 0xf000 == 0xa000
    }

    pub fn file_type(&self) -> u8 {
        if self.directory() {
            2
        } else if self.symlink() {
            7
        } else {
            1
        }
    }

    pub fn metadata(&self, device: u64, mount: u64) -> crate::Metadata {
        crate::Metadata {
            device,
            mount,
            rdev: 0,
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
        if inode.symlink() && inode.flags == 0 {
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
