// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Volume capacity held for delayed file allocation.

use super::{extent::Extent, inode::Inode, volume::Volume};
use crate::Error;
use alloc::collections::BTreeSet;

#[derive(Default)]
pub(super) struct Reservation {
    blocks: BTreeSet<u32>,
    charge: u32,
}

impl Volume {
    pub fn prepare_write(
        &mut self,
        number: u32,
        offset: usize,
        length: usize,
    ) -> Result<(), Error> {
        self.check_writable()?;
        let end = offset
            .checked_add(length)
            .filter(|end| *end <= (u32::MAX as usize) * self.block_size)
            .ok_or(Error::FileTooLarge)?;
        let inode = self.inode(number)?;
        if inode.directory() {
            return Err(Error::IsDirectory);
        }
        if inode.symlink() {
            return Err(Error::InvalidRequest);
        }
        let extents = self.extents(&inode)?;
        let free = self.superblock_word(12)?;
        let mut reservation = self.take_reservation(number);
        let added: BTreeSet<_> = ((offset / self.block_size) as u32
            ..end.div_ceil(self.block_size) as u32)
            .filter(|logical| !reservation.blocks.contains(logical) && pending(&extents, *logical))
            .collect();
        reservation.blocks.extend(added.iter().copied());
        let charge = self.reservation_charge(&inode, &extents, &reservation.blocks);
        if charge > free.saturating_sub(self.reserved_capacity) {
            for logical in added {
                reservation.blocks.remove(&logical);
            }
            self.put_reservation(number, reservation);
            return Err(Error::NoSpace);
        }
        reservation.charge = charge;
        self.put_reservation(number, reservation);
        Ok(())
    }

    pub fn take_reservation(&mut self, number: u32) -> Reservation {
        let reservation = self.reservations.remove(&number).unwrap_or_default();
        self.reserved_capacity -= reservation.charge;
        reservation
    }

    pub fn put_reservation(&mut self, number: u32, reservation: Reservation) {
        if reservation.charge != 0 {
            self.reserved_capacity += reservation.charge;
            self.reservations.insert(number, reservation);
        }
    }

    pub fn reconcile_reservation(
        &mut self,
        number: u32,
        mut reservation: Reservation,
        trim: Option<usize>,
    ) -> Result<(), Error> {
        let inode = self.inode(number)?;
        let extents = self.extents(&inode)?;
        reservation.blocks.retain(|logical| {
            pending(&extents, *logical)
                && trim.is_none_or(|size| (*logical as usize) < size.div_ceil(self.block_size))
        });
        reservation.charge = self.reservation_charge(&inode, &extents, &reservation.blocks);
        self.put_reservation(number, reservation);
        Ok(())
    }

    fn reservation_charge(&self, inode: &Inode, extents: &[Extent], blocks: &BTreeSet<u32>) -> u32 {
        if blocks.is_empty() {
            return 0;
        }
        let entries = (self.block_size - 12 - usize::from(self.checksum.enabled) * 4) / 12;
        let mut count = extents.len() + blocks.len() * 2;
        let mut nodes = 0;
        while count > 4 {
            count = count.div_ceil(entries);
            nodes += count;
        }
        let allocated: u64 = extents.iter().map(|extent| u64::from(extent.length)).sum();
        let old_nodes = ((inode.sectors - inode.attribute_sectors(self.block_size))
            / (self.block_size as u64 / 512))
            .saturating_sub(allocated);
        let missing = blocks
            .iter()
            .filter(|logical| {
                !extents.iter().any(|extent| {
                    (extent.logical..extent.logical + extent.length).contains(logical)
                })
            })
            .count();
        missing as u32 + (nodes as u32).saturating_sub(old_nodes as u32)
    }
}

fn pending(extents: &[Extent], logical: u32) -> bool {
    extents
        .iter()
        .find(|extent| (extent.logical..extent.logical + extent.length).contains(&logical))
        .is_none_or(|extent| extent.unwritten)
}
