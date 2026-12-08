// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Inode and external-block extended attributes in ext-family transactions.

use super::{half, inode::Inode, journal::crc32c, volume::Volume, word};
use crate::{CreateOwner, Error, Timestamp, Xattr, XattrMode, block::MAX_BLOCK_SIZE};
use alloc::{rc::Rc, vec::Vec};

// REFERENCE: https://www.kernel.org/doc/html/v6.12/filesystems/ext4/attributes.html
const MAGIC: u32 = 0xea02_0000;
const EXT_ATTR: u32 = 0x0008;
const ENTRY_SIZE: usize = 16;
const BLOCK_HEADER: usize = 32;
const MAX_REFERENCES: u32 = 1024;
const USER: u8 = 1;
const TRUSTED: u8 = 4;

struct Attribute<'a> {
    index: u8,
    name: &'a [u8],
    value: &'a [u8],
    hash: u32,
}

impl Attribute<'_> {
    fn matches(&self, index: u8, name: &[u8]) -> bool {
        self.index == index && self.name == name
    }

    fn charge(&self) -> usize {
        (ENTRY_SIZE + self.name.len()).next_multiple_of(4) + self.value.len().next_multiple_of(4)
    }

    fn prefix(&self, owner: CreateOwner<'_>) -> Option<&'static [u8]> {
        match self.index {
            USER => Some(b"user."),
            TRUSTED if owner.uid == 0 => Some(b"trusted."),
            _ => None,
        }
    }
}

impl Volume {
    pub fn xattr(
        &mut self,
        number: u32,
        owner: CreateOwner<'_>,
        operation: Xattr<'_>,
        changed: Option<Timestamp>,
    ) -> Result<Vec<u8>, Error> {
        operation.validate()?;
        if operation.mutates() {
            self.check_writable()?;
        }
        let mut inode = self.inode(number)?;
        crate::xattr::permit(operation, owner, inode.metadata(self.device, self.mount))?;

        let (block, offset) = self.inode_location(number);
        let bytes = self.block(block)?;
        let bytes = &bytes[offset..offset + self.inode_size];
        let start = area_start(bytes)?;
        let area = &bytes[start..];
        let external = self.read_attribute_block(inode.attribute_block)?;
        let mut attributes = AttributeLists::read(area, external.as_ref(), self.block_size)?;
        let Some(name) = operation.name() else {
            return Ok(list(
                attributes.inline.iter().chain(&attributes.external),
                owner,
            ));
        };
        let (index, name) = match name.strip_prefix(b"user.") {
            Some(name) => (USER, name),
            None => (
                TRUSTED,
                name.strip_prefix(b"trusted.").ok_or(Error::Unsupported)?,
            ),
        };
        let position = attributes.position(index, name);
        if matches!(operation, Xattr::Get(_)) {
            return position
                .map(|position| match position {
                    Position::Inline(slot) => attributes.inline[slot].value.to_vec(),
                    Position::External(slot) => attributes.external[slot].value.to_vec(),
                })
                .ok_or(Error::NoAttribute);
        }

        let change = attributes.update(operation, index, name, position)?;
        let inline_bytes = change
            .inline
            .then(|| encode(&attributes.inline, area.len(), 0))
            .transpose()?;
        let block_bytes = if !change.external {
            BlockUpdate::Keep
        } else if attributes.external.is_empty() {
            BlockUpdate::Remove
        } else {
            BlockUpdate::Write(encode_block(&mut attributes.external, self.block_size)?)
        };
        let feature = (!attributes.inline.is_empty() || !attributes.external.is_empty())
            && self.superblock_word(92)? & EXT_ATTR == 0;
        self.transaction(|volume| {
            if feature {
                volume.edit_superblock(|bytes| {
                    let flags = word(bytes, 92) | EXT_ATTR;
                    bytes[92..96].copy_from_slice(&flags.to_le_bytes());
                    Ok(())
                })?;
            }
            inode.sectors -= inode.attribute_sectors(volume.block_size);
            inode.attribute_block =
                volume.update_attribute_block(external.as_ref(), block_bytes)?;
            inode.sectors += inode.attribute_sectors(volume.block_size);
            if let Some(changed) = changed {
                inode.changed = changed;
            }
            if let Some(inline_bytes) = inline_bytes {
                volume.edit_inode(number, |bytes| {
                    bytes[start..].copy_from_slice(&inline_bytes);
                    Ok(())
                })?;
            }
            volume.store_inode(&inode)
        })?;
        Ok(Vec::new())
    }

    pub fn check_inode_attributes(&mut self, inode: &Inode) -> Result<(), Error> {
        if let Some(block) = self.read_attribute_block(inode.attribute_block)? {
            parse(&block.bytes[BLOCK_HEADER..self.block_size], BLOCK_HEADER)?;
        }
        Ok(())
    }

    pub fn release_inode_attributes(&mut self, inode: &Inode) -> Result<(), Error> {
        if let Some(block) = self.read_attribute_block(inode.attribute_block)? {
            parse(&block.bytes[BLOCK_HEADER..self.block_size], BLOCK_HEADER)?;
            self.release_attribute_block(&block)?;
        }
        Ok(())
    }

    fn read_attribute_block(&mut self, number: u32) -> Result<Option<AttributeBlock>, Error> {
        if number == 0 {
            return Ok(None);
        }
        if !self.allocated_block(number)? {
            return Err(Error::InvalidData);
        }
        let bytes = self.block(number)?;
        let data = &bytes[..self.block_size];
        let references = word(data, 4);
        if word(data, 0) != MAGIC || word(data, 8) != 1 || data[20..32] != [0; 12] {
            return Err(Error::Unsupported);
        }
        if !(1..=MAX_REFERENCES).contains(&references)
            || self.checksum.enabled
                && word(data, 16) != block_checksum(self.checksum.seed, number, data)
        {
            return Err(Error::InvalidData);
        }
        Ok(Some(AttributeBlock {
            number,
            references,
            bytes,
        }))
    }

    fn release_attribute_block(&mut self, block: &AttributeBlock) -> Result<(), Error> {
        if block.references == 1 {
            return self.free_block(block.number);
        }
        let checksum = self.checksum;
        let size = self.block_size;
        self.edit(block.number, |bytes| {
            bytes[4..8].copy_from_slice(&(block.references - 1).to_le_bytes());
            if checksum.enabled {
                let sum = block_checksum(checksum.seed, block.number, &bytes[..size]);
                bytes[16..20].copy_from_slice(&sum.to_le_bytes());
            }
            Ok(())
        })
    }

    fn update_attribute_block(
        &mut self,
        existing: Option<&AttributeBlock>,
        update: BlockUpdate,
    ) -> Result<u32, Error> {
        match update {
            BlockUpdate::Keep => Ok(existing.map_or(0, |block| block.number)),
            BlockUpdate::Remove => {
                if let Some(existing) = existing {
                    self.release_attribute_block(existing)?;
                }
                Ok(0)
            }
            BlockUpdate::Write(mut bytes) => {
                let number = match existing {
                    Some(block) if block.references == 1 => block.number,
                    _ => {
                        let number = self.allocate_block()?;
                        if let Some(existing) = existing {
                            self.release_attribute_block(existing)?;
                        }
                        number
                    }
                };
                if self.checksum.enabled {
                    let sum = block_checksum(self.checksum.seed, number, &bytes[..self.block_size]);
                    Rc::make_mut(&mut bytes)[16..20].copy_from_slice(&sum.to_le_bytes());
                }
                self.stage(number, bytes);
                Ok(number)
            }
        }
    }
}

struct AttributeBlock {
    number: u32,
    references: u32,
    bytes: Rc<[u8; MAX_BLOCK_SIZE]>,
}

enum BlockUpdate {
    Keep,
    Remove,
    Write(Rc<[u8; MAX_BLOCK_SIZE]>),
}

struct AttributeChange {
    inline: bool,
    external: bool,
}

#[derive(Clone, Copy)]
enum Position {
    Inline(usize),
    External(usize),
}

struct AttributeLists<'a> {
    inline: Vec<Attribute<'a>>,
    external: Vec<Attribute<'a>>,
    inline_size: usize,
}

impl<'a> AttributeLists<'a> {
    fn read(
        area: &'a [u8],
        external: Option<&'a AttributeBlock>,
        block_size: usize,
    ) -> Result<Self, Error> {
        let inline = if area.is_empty() || word(area, 0) == 0 {
            Vec::new()
        } else if word(area, 0) == MAGIC {
            parse(&area[4..], 0)?
        } else {
            return Err(Error::InvalidData);
        };
        let external = match external {
            Some(block) => parse(&block.bytes[BLOCK_HEADER..block_size], BLOCK_HEADER)?,
            None => Vec::new(),
        };
        if inline.iter().any(|attr| {
            external
                .iter()
                .any(|other| other.matches(attr.index, attr.name))
        }) {
            return Err(Error::InvalidData);
        }
        Ok(Self {
            inline,
            external,
            inline_size: area.len(),
        })
    }

    fn position(&self, index: u8, name: &[u8]) -> Option<Position> {
        self.inline
            .iter()
            .position(|attr| attr.matches(index, name))
            .map(Position::Inline)
            .or_else(|| {
                self.external
                    .iter()
                    .position(|attr| attr.matches(index, name))
                    .map(Position::External)
            })
    }

    fn update(
        &mut self,
        operation: Xattr<'a>,
        index: u8,
        name: &'a [u8],
        position: Option<Position>,
    ) -> Result<AttributeChange, Error> {
        match operation {
            Xattr::Set { value, mode, .. } => {
                match (mode, position) {
                    (XattrMode::Create, Some(_)) => return Err(Error::AlreadyExists),
                    (XattrMode::Replace, None) => return Err(Error::NoAttribute),
                    _ => {}
                }
                let attribute = Attribute {
                    index,
                    name,
                    value,
                    hash: 0,
                };
                if let Some(Position::External(slot)) = position {
                    self.external[slot] = attribute;
                    return Ok(AttributeChange {
                        inline: false,
                        external: true,
                    });
                }
                if let Some(Position::Inline(slot)) = position {
                    self.inline.remove(slot);
                }
                let charge = 8
                    + attribute.charge()
                    + self.inline.iter().map(Attribute::charge).sum::<usize>();
                if self.inline_size >= charge {
                    self.inline.push(attribute);
                    Ok(AttributeChange {
                        inline: true,
                        external: false,
                    })
                } else {
                    self.external.push(attribute);
                    Ok(AttributeChange {
                        inline: position.is_some(),
                        external: true,
                    })
                }
            }
            Xattr::Remove(_) => match position.ok_or(Error::NoAttribute)? {
                Position::Inline(slot) => {
                    self.inline.remove(slot);
                    Ok(AttributeChange {
                        inline: true,
                        external: false,
                    })
                }
                Position::External(slot) => {
                    self.external.remove(slot);
                    Ok(AttributeChange {
                        inline: false,
                        external: true,
                    })
                }
            },
            _ => unreachable!(),
        }
    }
}

fn block_checksum(seed: u32, number: u32, bytes: &[u8]) -> u32 {
    let sum = crc32c(seed, &u64::from(number).to_le_bytes());
    let sum = crc32c(sum, &bytes[..16]);
    crc32c(crc32c(sum, &[0; 4]), &bytes[20..])
}

fn area_start(bytes: &[u8]) -> Result<usize, Error> {
    if bytes.len() == 128 || half(bytes, 128) == 0 {
        return Ok(bytes.len());
    }
    let extra = usize::from(half(bytes, 128));
    let start = 128 + extra;
    if !extra.is_multiple_of(4) || start > bytes.len() {
        return Err(Error::InvalidData);
    }
    Ok(start)
}

fn parse(entries: &[u8], value_base: usize) -> Result<Vec<Attribute<'_>>, Error> {
    let mut attributes = Vec::new();
    let mut cursor = 0;
    let mut values = entries.len();
    loop {
        if cursor + 4 > values {
            return Err(Error::InvalidData);
        }
        if word(entries, cursor) == 0 {
            return Ok(attributes);
        }
        let entry = entries
            .get(cursor..cursor + ENTRY_SIZE)
            .ok_or(Error::InvalidData)?;
        let length = usize::from(entry[0]);
        let index = entry[1];
        let value_offset = usize::from(half(entry, 2));
        let value_length = word(entry, 8) as usize;
        let end = cursor + (ENTRY_SIZE + length).next_multiple_of(4);
        if index == 0 || end + 4 > values || value_length > entries.len() {
            return Err(Error::InvalidData);
        }
        if word(entry, 4) != 0 {
            return Err(Error::Unsupported);
        }
        let name = &entries[cursor + ENTRY_SIZE..cursor + ENTRY_SIZE + length];
        if name.contains(&0) || attributes.iter().any(|attr| attr.matches(index, name)) {
            return Err(Error::InvalidData);
        }
        let value = if value_length == 0 {
            &[]
        } else {
            let value_offset = value_offset
                .checked_sub(value_base)
                .ok_or(Error::InvalidData)?;
            let next = value_offset
                .checked_add(value_length.next_multiple_of(4))
                .ok_or(Error::InvalidData)?;
            if value_offset < end + 4 || !value_offset.is_multiple_of(4) || next > entries.len() {
                return Err(Error::InvalidData);
            }
            values = values.min(value_offset);
            &entries[value_offset..value_offset + value_length]
        };
        attributes.push(Attribute {
            index,
            name,
            value,
            hash: word(entry, 12),
        });
        cursor = end;
    }
}

fn list<'a>(
    attributes: impl Iterator<Item = &'a Attribute<'a>>,
    owner: CreateOwner<'_>,
) -> Vec<u8> {
    let mut names = Vec::new();
    for attr in attributes {
        if let Some(prefix) = attr.prefix(owner) {
            names.extend_from_slice(prefix);
            names.extend_from_slice(attr.name);
            names.push(0);
        }
    }
    names
}

fn encode(
    attributes: &[Attribute<'_>],
    size: usize,
    block_header: usize,
) -> Result<Vec<u8>, Error> {
    let mut area = alloc::vec![0; size];
    if attributes.is_empty() {
        return Ok(area);
    }
    let header = if block_header == 0 { 4 } else { block_header };
    if size < header + 4 {
        return Err(Error::NoSpace);
    }
    area[..4].copy_from_slice(&MAGIC.to_le_bytes());
    let entries = &mut area[header..];
    let mut cursor = 0;
    let mut values = entries.len();
    for attr in attributes {
        let end = cursor + (ENTRY_SIZE + attr.name.len()).next_multiple_of(4);
        values = values
            .checked_sub(attr.value.len().next_multiple_of(4))
            .filter(|&values| values >= end + 4)
            .ok_or(Error::NoSpace)?;
        let entry = &mut entries[cursor..end];
        entry[0] = attr.name.len() as u8;
        entry[1] = attr.index;
        if !attr.value.is_empty() {
            entry[2..4].copy_from_slice(&((values + block_header) as u16).to_le_bytes());
        }
        entry[8..12].copy_from_slice(&(attr.value.len() as u32).to_le_bytes());
        entry[12..16].copy_from_slice(&attr.hash.to_le_bytes());
        entry[ENTRY_SIZE..ENTRY_SIZE + attr.name.len()].copy_from_slice(attr.name);
        entries[values..values + attr.value.len()].copy_from_slice(attr.value);
        cursor = end;
    }
    Ok(area)
}

fn encode_block(
    attributes: &mut [Attribute<'_>],
    size: usize,
) -> Result<Rc<[u8; MAX_BLOCK_SIZE]>, Error> {
    attributes.sort_unstable_by(|a, b| {
        (a.index, a.name.len(), a.name).cmp(&(b.index, b.name.len(), b.name))
    });
    for attr in &mut *attributes {
        let mut hash = attr
            .name
            .iter()
            .fold(0u32, |hash, &byte| hash.rotate_left(5) ^ u32::from(byte));
        for chunk in attr.value.chunks(4) {
            let mut word = [0; 4];
            word[..chunk.len()].copy_from_slice(chunk);
            hash = hash.rotate_left(16) ^ u32::from_le_bytes(word);
        }
        attr.hash = hash;
    }
    let hash = if attributes.iter().any(|attr| attr.hash == 0) {
        0
    } else {
        attributes
            .iter()
            .fold(0u32, |hash, attr| hash.rotate_left(16) ^ attr.hash)
    };
    let area = encode(attributes, size, BLOCK_HEADER)?;
    let mut block = [0; MAX_BLOCK_SIZE];
    block[..size].copy_from_slice(&area);
    block[4..8].copy_from_slice(&1u32.to_le_bytes());
    block[8..12].copy_from_slice(&1u32.to_le_bytes());
    block[12..16].copy_from_slice(&hash.to_le_bytes());
    Ok(Rc::new(block))
}
