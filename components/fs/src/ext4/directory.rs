// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! ext4 paths, directory entries, and naming operations.

use super::{
    components,
    extent::Extent,
    inode::{Entry, Inode},
    volume::Volume,
};
use crate::{Error, block::MAX_BLOCK_SIZE};
use alloc::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    rc::Rc,
    vec::Vec,
};

impl Volume {
    pub fn directory_path(&mut self, mut number: u32) -> Result<Vec<u8>, Error> {
        let mut parts = Vec::new();
        let mut visited = BTreeSet::new();
        while number != 2 {
            if !visited.insert(number) {
                return Err(Error::InvalidData);
            }
            let inode = self.inode(number)?;
            if !inode.directory() {
                return Err(Error::NotDirectory);
            }
            let parent = self.entry(&inode, b"..")?.ok_or(Error::InvalidData)?.inode;
            let parent_inode = self.inode(parent)?;
            let entry = self
                .entries(&parent_inode)?
                .into_iter()
                .find(|entry| entry.inode == number && entry.name != b"." && entry.name != b"..")
                .ok_or(Error::NotFound)?;
            parts.push(entry.name);
            number = parent;
        }
        parts.reverse();
        Ok(parts.join(&b'/'))
    }

    pub fn lookup(&mut self, path: &[u8]) -> Result<Inode, Error> {
        let mut inode = self.inode(2)?;
        for name in components(path)? {
            if !inode.directory() {
                return Err(Error::NotDirectory);
            }
            let number = self.entry(&inode, name)?.ok_or(Error::NotFound)?.inode;
            inode = self.inode(number)?;
        }
        Ok(inode)
    }

    pub(super) fn parent(&mut self, path: &[u8]) -> Result<(Inode, Vec<u8>), Error> {
        let parts = components(path)?;
        let (name, parents) = parts.split_last().ok_or(Error::InvalidRequest)?;
        let mut inode = self.inode(2)?;
        for part in parents {
            if !inode.directory() {
                return Err(Error::NotDirectory);
            }
            let number = self.entry(&inode, part)?.ok_or(Error::NotFound)?.inode;
            inode = self.inode(number)?;
        }
        if !inode.directory() {
            return Err(Error::NotDirectory);
        }
        Ok((inode, name.to_vec()))
    }

    pub fn create(
        &mut self,
        path: &[u8],
        kind: crate::FileType,
        permissions: u16,
        owner: Option<crate::CreateOwner<'_>>,
    ) -> Result<u32, Error> {
        self.create_with_device(path, kind, permissions, owner, 0, None)
    }

    pub fn create_with_device(
        &mut self,
        path: &[u8],
        kind: crate::FileType,
        permissions: u16,
        owner: Option<crate::CreateOwner<'_>>,
        rdev: u32,
        timestamp: Option<crate::Timestamp>,
    ) -> Result<u32, Error> {
        let mode = match kind {
            crate::FileType::Directory => 0x4000,
            crate::FileType::Regular => 0x8000,
            crate::FileType::Socket => 0xc000,
            crate::FileType::Fifo => 0x1000,
            crate::FileType::CharacterDevice => 0x2000,
            crate::FileType::BlockDevice => 0x6000,
            _ => return Err(Error::InvalidRequest),
        };
        let directory = kind == crate::FileType::Directory;
        let (mut parent, name) = self.parent(path)?;
        if self.entry(&parent, &name)?.is_some() {
            return Err(Error::AlreadyExists);
        }
        let (permissions, uid, gid) =
            crate::open::creation_metadata(permissions, directory, owner, parent.mode, parent.gid);
        self.transaction(|volume| {
            let number = volume.allocate_inode(directory)?;
            let mut time = timestamp.unwrap_or_default();
            let mut birth = crate::Timestamp::default();
            volume.edit_inode(number, |bytes| {
                bytes.fill(0);
                let min = i64::from(i32::MIN);
                let max = i64::from(i32::MAX);
                if bytes.len() >= 160 {
                    bytes[128..130].copy_from_slice(&32u16.to_le_bytes());
                    time.seconds = time.seconds.clamp(min, max + (3_i64 << 32));
                    birth = time;
                } else {
                    time.seconds = time.seconds.clamp(min, max);
                    time.nanoseconds = 0;
                }
                Ok(())
            })?;
            let mut inode = Inode {
                number,
                generation: 0,
                mode: mode | permissions,
                size: 0,
                sectors: 0,
                attribute_block: 0,
                orphan_next: 0,
                links: if directory { 2 } else { 1 },
                root: [0; 60],
                uid,
                gid,
                accessed: time,
                modified: time,
                changed: time,
                birth,
                flags: 0,
            };
            if inode.device_node() {
                inode.root[4..8].copy_from_slice(&rdev.to_le_bytes());
            } else if !inode.special() && !volume.indirect {
                inode.flags = 0x80000;
                inode.root[..2].copy_from_slice(&0xf30au16.to_le_bytes());
                inode.root[4..6].copy_from_slice(&4u16.to_le_bytes());
            }
            if directory {
                volume.rebuild_directory(
                    &mut inode,
                    &[
                        Entry {
                            inode: number,
                            name: b".".to_vec(),
                            file_type: 2,
                        },
                        Entry {
                            inode: parent.number,
                            name: b"..".to_vec(),
                            file_type: 2,
                        },
                    ],
                )?;
                parent.change_subdirectories(1)?;
            } else {
                volume.store_inode(&inode)?;
            }
            volume.insert_entry(
                &mut parent,
                Entry {
                    inode: number,
                    name,
                    file_type: inode.file_type(),
                },
            )?;
            Ok(number)
        })
    }

    pub fn unlink(&mut self, path: &[u8]) -> Result<(), Error> {
        let (mut parent, name) = self.parent(path)?;
        let entry = self.entry(&parent, &name)?.ok_or(Error::NotFound)?;
        let mut inode = self.inode(entry.inode)?;
        if inode.directory() && !self.empty_directory(&inode)? {
            return Err(Error::NotEmpty);
        }
        self.transaction(|volume| {
            volume.delete_entry(&mut parent, &name)?;
            if inode.directory() {
                parent.change_subdirectories(-1)?;
                volume.store_inode(&parent)?;
            }
            volume.remove_link(&mut inode)
        })
    }

    pub fn rename(&mut self, source: &[u8], target: &[u8]) -> Result<(), Error> {
        let (mut old_parent, old_name) = self.parent(source)?;
        let (mut new_parent, new_name) = self.parent(target)?;
        let old = self.entry(&old_parent, &old_name)?.ok_or(Error::NotFound)?;
        let mut inode = self.inode(old.inode)?;
        let same = old_parent.number == new_parent.number;
        if same && old_name == new_name {
            return Ok(());
        }
        let replacement = self
            .entry(&new_parent, &new_name)?
            .map(|entry| self.inode(entry.inode))
            .transpose()?;
        if replacement
            .as_ref()
            .is_some_and(|other| other.number == inode.number)
        {
            return Ok(());
        }
        if let Some(other) = &replacement {
            if other.directory() != inode.directory() {
                return Err(if other.directory() {
                    Error::IsDirectory
                } else {
                    Error::NotDirectory
                });
            }
            if other.directory() && !self.empty_directory(other)? {
                return Err(Error::NotEmpty);
            }
        }
        if inode.directory() {
            self.check_ancestry(inode.number, new_parent.number)?;
        }
        self.transaction(|volume| {
            volume.delete_entry(&mut old_parent, &old_name)?;
            if same {
                new_parent = old_parent.clone();
            }
            if let Some(mut other) = replacement {
                volume.delete_entry(&mut new_parent, &new_name)?;
                if other.directory() {
                    new_parent.change_subdirectories(-1)?;
                }
                volume.remove_link(&mut other)?;
            }
            volume.insert_entry(
                &mut new_parent,
                Entry {
                    inode: inode.number,
                    name: new_name,
                    file_type: inode.file_type(),
                },
            )?;
            if inode.directory() && !same {
                volume.replace_entry(&mut inode, b"..", new_parent.number)?;
                old_parent.change_subdirectories(-1)?;
                new_parent.change_subdirectories(1)?;
                volume.store_inode(&old_parent)?;
            }
            volume.store_inode(&new_parent)
        })
    }

    fn check_ancestry(&mut self, source: u32, mut parent: u32) -> Result<(), Error> {
        let mut visited = BTreeSet::new();
        loop {
            if source == parent {
                return Err(Error::InvalidRequest);
            }
            if parent == 2 {
                return Ok(());
            }
            if !visited.insert(parent) {
                return Err(Error::InvalidData);
            }
            let inode = self.inode(parent)?;
            parent = self.entry(&inode, b"..")?.ok_or(Error::InvalidData)?.inode;
        }
    }

    pub fn remove_link(&mut self, inode: &mut Inode) -> Result<(), Error> {
        inode.links = if inode.directory() {
            0
        } else {
            inode.links.checked_sub(1).ok_or(Error::InvalidData)?
        };
        self.store_inode(inode)?;
        if inode.links == 0 {
            if self.is_open(inode.number) {
                self.check_inode_attributes(inode)?;
                self.add_orphan(inode)?;
            } else {
                self.destroy_inode(inode)?;
            }
        }
        Ok(())
    }

    pub fn destroy_inode(&mut self, inode: &mut Inode) -> Result<(), Error> {
        if inode.inline_symlink(self.block_size) {
            inode.size = 0;
            inode.root.fill(0);
        } else if !inode.special() {
            self.resize(inode, 0)?;
        }
        self.release_inode_attributes(inode)?;
        self.take_reservation(inode.number);
        self.directories.remove(inode.number);
        self.free_inode(inode.number, inode.directory())
    }

    fn rebuild_directory(&mut self, inode: &mut Inode, entries: &[Entry]) -> Result<(), Error> {
        self.directories.remove(inode.number);
        let old_extents = self.extents(inode)?;
        let limit = self.block_size - if self.checksum.enabled { 12 } else { 0 };
        let mut blocks: Vec<Rc<[u8; MAX_BLOCK_SIZE]>> = Vec::new();
        let mut inside = limit;
        let mut previous = 0;
        for entry in entries {
            let size = (8 + entry.name.len()).next_multiple_of(4);
            if inside + size > limit {
                blocks.push(Rc::new([0; MAX_BLOCK_SIZE]));
                inside = 0;
            } else if inside != 0 {
                let bytes = Rc::make_mut(blocks.last_mut().unwrap());
                bytes[previous + 4..previous + 6]
                    .copy_from_slice(&((inside - previous) as u16).to_le_bytes());
            }
            let bytes = Rc::make_mut(blocks.last_mut().unwrap());
            bytes[inside..inside + 4].copy_from_slice(&entry.inode.to_le_bytes());
            bytes[inside + 4..inside + 6].copy_from_slice(&((limit - inside) as u16).to_le_bytes());
            bytes[inside + 6] = entry.name.len() as u8;
            bytes[inside + 7] = entry.file_type;
            bytes[inside + 8..inside + 8 + entry.name.len()].copy_from_slice(&entry.name);
            previous = inside;
            inside += size;
        }
        let mut old_blocks = old_extents
            .iter()
            .flat_map(|extent| extent.physical..extent.physical + extent.length);
        let mut extents = Vec::new();
        for (logical, bytes) in blocks.into_iter().enumerate() {
            let physical = match old_blocks.next() {
                Some(number) => number,
                None => self.allocate_block()?,
            };
            self.stage(physical, bytes);
            self.mark_seal(
                physical,
                0,
                super::seal::Seal::Directory(inode.number, inode.generation),
            );
            extents.push(Extent {
                logical: logical as u32,
                physical,
                length: 1,
                unwritten: false,
            });
        }
        inode.flags &= !0x1000;
        inode.size = extents.len() as u64 * self.block_size as u64;
        self.replace_extents(inode, extents)?;
        self.store_inode(inode)?;
        for number in old_blocks {
            self.free_block(number)?;
        }
        Ok(())
    }
}

/// Reconstructible directory indexes, bounded independently of staged disk updates.
#[derive(Default)]
pub(super) struct Directories {
    entries: BTreeMap<u32, Directory>,
    recent: VecDeque<u32>,
    names: usize,
}

#[derive(Default)]
struct Directory {
    names: BTreeMap<Rc<[u8]>, Slot>,
    blocks: BTreeMap<u32, Slots>,
    spaces: BTreeSet<(usize, u32, usize)>,
}

#[derive(Default)]
struct Slots {
    names: Vec<Rc<[u8]>>,
    spaces: Vec<(usize, usize)>,
}

#[derive(Clone, Copy)]
struct Slot {
    inode: u32,
    file_type: u8,
    block: u32,
    offset: usize,
}

impl Directories {
    pub fn clear(&mut self) {
        self.entries.clear();
        self.recent.clear();
        self.names = 0;
    }

    fn take(&mut self, number: u32) -> Option<Directory> {
        let directory = self.entries.remove(&number)?;
        self.names -= directory.cost();
        self.recent.retain(|cached| *cached != number);
        Some(directory)
    }

    pub fn remove(&mut self, number: u32) {
        self.take(number);
    }

    fn put(&mut self, number: u32, directory: Directory) {
        const MAX_NAMES: usize = 16384;
        self.remove(number);
        if directory.cost() > MAX_NAMES {
            return;
        }
        while self.entries.len() >= 64 || self.names + directory.cost() > MAX_NAMES {
            let oldest = self.recent.front().copied().unwrap();
            self.remove(oldest);
        }
        self.names += directory.cost();
        self.entries.insert(number, directory);
        self.recent.push_back(number);
    }
}

impl Directory {
    fn cost(&self) -> usize {
        self.names.len() + self.blocks.len() * 16
    }

    fn forget_block(&mut self, physical: u32) {
        if let Some(slots) = self.blocks.remove(&physical) {
            for name in slots.names {
                self.names.remove(&name);
            }
            for (size, offset) in slots.spaces {
                self.spaces.remove(&(size, physical, offset));
            }
        }
    }

    fn parse_block(
        &mut self,
        volume: &Volume,
        inode: &Inode,
        physical: u32,
        logical: u32,
        bytes: &[u8],
    ) -> Result<(), Error> {
        let indexed = inode.flags & 0x1000 != 0;
        let index = if indexed && logical == 0 {
            Some(32)
        } else if indexed
            && super::word(bytes, 0) == 0
            && usize::from(super::half(bytes, 4)) == volume.block_size
        {
            Some(8)
        } else {
            None
        };
        let limit = if volume.seals.contains_key(&(physical, 0)) {
            bytes.len() - usize::from(volume.checksum.enabled) * 12
        } else {
            volume
                .checksum
                .directory(inode.number, inode.generation, bytes, index)?
        };
        let mut inside = 0;
        let mut slots = Slots::default();
        while inside < limit {
            if limit - inside < 8 {
                return Err(Error::InvalidData);
            }
            let number = super::word(bytes, inside);
            let length = usize::from(super::half(bytes, inside + 4));
            let name_length = usize::from(bytes[inside + 6]);
            if length < 8
                || !length.is_multiple_of(4)
                || inside + length > limit
                || name_length > length - 8
                || number > volume.inodes
                || bytes[inside + 7] > 7
            {
                return Err(Error::InvalidData);
            }
            if number != 0 {
                let name = &bytes[inside + 8..inside + 8 + name_length];
                if name.is_empty()
                    || name.contains(&0)
                    || name.contains(&b'/')
                    || self.names.contains_key(name)
                    || name == b"." && number != inode.number
                {
                    return Err(Error::InvalidData);
                }
                let shared_name: Rc<[u8]> = Rc::from(name);
                self.names.insert(
                    Rc::clone(&shared_name),
                    Slot {
                        inode: number,
                        file_type: bytes[inside + 7],
                        block: physical,
                        offset: inside,
                    },
                );
                slots.names.push(shared_name);
            }
            let used = if number == 0 {
                0
            } else {
                (8 + name_length).next_multiple_of(4)
            };
            if !indexed && length - used >= 8 {
                slots.spaces.push((length - used, inside));
                self.spaces.insert((length - used, physical, inside));
            }
            inside += length;
        }
        self.blocks.insert(physical, slots);
        Ok(())
    }
}

impl Volume {
    fn directory(&mut self, inode: &Inode) -> Result<Directory, Error> {
        if let Some(directory) = self.directories.take(inode.number) {
            return Ok(directory);
        }
        if !inode.directory() || !inode.size.is_multiple_of(self.block_size as u64) {
            return Err(Error::InvalidData);
        }
        let extents = self.extents(inode)?;
        let mut directory = Directory::default();
        for logical in 0..(inode.size / self.block_size as u64) as u32 {
            let extent = extents
                .iter()
                .find(|extent| {
                    !extent.unwritten
                        && (extent.logical..extent.logical + extent.length).contains(&logical)
                })
                .ok_or(Error::InvalidData)?;
            let physical = extent.physical + logical - extent.logical;
            let bytes = self.block(physical)?;
            directory.parse_block(self, inode, physical, logical, &bytes[..self.block_size])?;
        }
        if !directory.names.contains_key(b".".as_slice())
            || !directory.names.contains_key(b"..".as_slice())
        {
            return Err(Error::InvalidData);
        }
        Ok(directory)
    }

    pub fn entry(&mut self, inode: &Inode, name: &[u8]) -> Result<Option<Entry>, Error> {
        let directory = self.directory(inode)?;
        let entry = directory.names.get(name).map(|slot| Entry {
            inode: slot.inode,
            name: name.to_vec(),
            file_type: slot.file_type,
        });
        self.directories.put(inode.number, directory);
        Ok(entry)
    }

    fn empty_directory(&mut self, inode: &Inode) -> Result<bool, Error> {
        let directory = self.directory(inode)?;
        let empty = directory.names.len() == 2;
        self.directories.put(inode.number, directory);
        Ok(empty)
    }

    pub fn entries(&mut self, inode: &Inode) -> Result<Vec<Entry>, Error> {
        let directory = self.directory(inode)?;
        let result = directory
            .names
            .iter()
            .map(|(name, slot)| Entry {
                name: name.to_vec(),
                inode: slot.inode,
                file_type: slot.file_type,
            })
            .collect();
        self.directories.put(inode.number, directory);
        Ok(result)
    }

    fn linear_directory(&mut self, inode: &mut Inode) -> Result<Directory, Error> {
        if inode.flags & 0x1000 != 0 {
            let entries = self.entries(inode)?;
            self.rebuild_directory(inode, &entries)?;
        }
        self.directory(inode)
    }

    fn refresh_directory_block(
        &mut self,
        directory: &mut Directory,
        inode: &Inode,
        physical: u32,
    ) -> Result<(), Error> {
        directory.forget_block(physical);
        let bytes = self.block(physical)?;
        directory.parse_block(self, inode, physical, 0, &bytes[..self.block_size])
    }

    pub fn insert_entry(&mut self, inode: &mut Inode, entry: Entry) -> Result<(), Error> {
        let mut directory = self.linear_directory(inode)?;
        if directory.names.contains_key(entry.name.as_slice()) {
            self.directories.put(inode.number, directory);
            return Err(Error::AlreadyExists);
        }
        let needed = (8 + entry.name.len()).next_multiple_of(4);
        let (physical, offset) = match directory.spaces.range((needed, 0, 0)..).next().copied() {
            Some((_, block, offset)) => (block, offset),
            None => {
                let physical = self.allocate_block()?;
                let logical = (inode.size / self.block_size as u64) as u32;
                let mut extents = self.extents(inode)?;
                extents.push(Extent {
                    logical,
                    physical,
                    length: 1,
                    unwritten: false,
                });
                inode.size += self.block_size as u64;
                self.replace_extents(inode, extents)?;
                let mut bytes = [0; MAX_BLOCK_SIZE];
                let limit = self.block_size - if self.checksum.enabled { 12 } else { 0 };
                bytes[4..6].copy_from_slice(&(limit as u16).to_le_bytes());
                self.stage(physical, Rc::new(bytes));
                (physical, 0)
            }
        };
        self.mark_seal(
            physical,
            0,
            super::seal::Seal::Directory(inode.number, inode.generation),
        );
        self.edit(physical, |bytes| {
            let length = usize::from(super::half(bytes, offset + 4));
            let used = if super::word(bytes, offset) == 0 {
                0
            } else {
                (8 + usize::from(bytes[offset + 6])).next_multiple_of(4)
            };
            let inside = offset + used;
            if used != 0 {
                bytes[offset + 4..offset + 6].copy_from_slice(&(used as u16).to_le_bytes());
            }
            bytes[inside..inside + 4].copy_from_slice(&entry.inode.to_le_bytes());
            bytes[inside + 4..inside + 6].copy_from_slice(&((length - used) as u16).to_le_bytes());
            bytes[inside + 6] = entry.name.len() as u8;
            bytes[inside + 7] = entry.file_type;
            bytes[inside + 8..inside + 8 + entry.name.len()].copy_from_slice(&entry.name);
            Ok(())
        })?;
        self.refresh_directory_block(&mut directory, inode, physical)?;
        self.directories.put(inode.number, directory);
        self.store_inode(inode)
    }

    fn delete_entry(&mut self, inode: &mut Inode, name: &[u8]) -> Result<(), Error> {
        let mut directory = self.linear_directory(inode)?;
        let slot = *directory.names.get(name).ok_or(Error::NotFound)?;
        self.mark_seal(
            slot.block,
            0,
            super::seal::Seal::Directory(inode.number, inode.generation),
        );
        self.edit(slot.block, |bytes| {
            let mut inside = 0;
            let mut previous = None;
            while inside < slot.offset {
                previous = Some(inside);
                inside += usize::from(super::half(bytes, inside + 4));
            }
            let length = usize::from(super::half(bytes, slot.offset + 4));
            if let Some(previous) = previous {
                bytes[previous + 4..previous + 6]
                    .copy_from_slice(&((slot.offset + length - previous) as u16).to_le_bytes());
            } else {
                bytes[slot.offset..slot.offset + 4].fill(0);
            }
            Ok(())
        })?;
        self.refresh_directory_block(&mut directory, inode, slot.block)?;
        self.directories.put(inode.number, directory);
        Ok(())
    }

    fn replace_entry(&mut self, inode: &mut Inode, name: &[u8], number: u32) -> Result<(), Error> {
        let mut directory = self.linear_directory(inode)?;
        let slot = *directory.names.get(name).ok_or(Error::NotFound)?;
        self.mark_seal(
            slot.block,
            0,
            super::seal::Seal::Directory(inode.number, inode.generation),
        );
        self.edit(slot.block, |bytes| {
            bytes[slot.offset..slot.offset + 4].copy_from_slice(&number.to_le_bytes());
            Ok(())
        })?;
        self.refresh_directory_block(&mut directory, inode, slot.block)?;
        self.directories.put(inode.number, directory);
        Ok(())
    }
}
