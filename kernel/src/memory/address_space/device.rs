// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use super::{
    AddressSpace, MappingJournal, MappingKind, MappingRecord, MappingRights, MemoryError, MmuError,
    PAGE_SIZE, PageAttributes, PageMapping, PagePermissions, PageTable, PageTableEntry,
    PageTableState, PhysRange, VirtRange, hardware, pages,
};

impl AddressSpace {
    pub(super) fn protect_device(
        &self,
        record: MappingRecord,
        range: VirtRange,
        permissions: PagePermissions,
    ) -> Result<(), MemoryError> {
        if !record.maximum.allows(permissions) {
            return Err(MemoryError::AccessConflict);
        }
        if record.range != range {
            return Err(MemoryError::Unsupported);
        }
        self.table.edit(|table| {
            let PageTableEntry::Mapping(first) = table.walk(range.start)?.entry else {
                return Err(MmuError::InvalidTable.into());
            };
            let mut written = range.start;
            let result = (|| {
                for address in pages(range) {
                    let walk = table.walk(address)?;
                    let PageTableEntry::Mapping(mut mapping) = walk.entry else {
                        return Err(MmuError::InvalidTable.into());
                    };
                    mapping.attributes.permissions = permissions;
                    mapping.attributes.global =
                        !self.table.is_user() && permissions != PagePermissions::NoAccess;
                    PageTableState::write_leaf(address, walk.tables[0].unwrap(), Some(mapping))?;
                    written = address + PAGE_SIZE;
                }
                Ok(())
            })();
            if result.is_err() {
                for address in (range.start..written).step_by(PAGE_SIZE) {
                    let walk = table
                        .walk(address)
                        .expect("lost device page during rollback");
                    let original = PageMapping {
                        physical_address: first.physical_address + (address - range.start) as u64,
                        attributes: first.attributes,
                    };
                    PageTableState::write_leaf(address, walk.tables[0].unwrap(), Some(original))
                        .expect("failed to restore device permissions");
                }
            }
            self.table.invalidate_range(range, 0, false);
            result
        })
    }

    pub(in super::super) fn map_device(
        &self,
        physical: PhysRange,
    ) -> Result<(VirtRange, u64), MemoryError> {
        let mmu = hardware::mmu();
        let bits = mmu.physical_address_bits();
        if physical.start >= physical.end
            || !physical.start.is_multiple_of(PAGE_SIZE as u64)
            || !physical.end.is_multiple_of(PAGE_SIZE as u64)
            || bits < 64 && physical.end > 1u64 << bits
        {
            return Err(MemoryError::InvalidRequest);
        }
        let length = usize::try_from(physical.end - physical.start)
            .map_err(|_| MemoryError::InvalidRequest)?;
        let attributes = PageAttributes {
            permissions: PagePermissions::ReadWrite,
            memory_type: mmu.device_memory_type(),
            user_accessible: self.table.is_user(),
            global: !self.table.is_user(),
        };
        let mut state = self.state.lock();
        if state.mappings.any(|record| {
            let (MappingKind::Device { physical_start }
            | MappingKind::Permanent { physical_start }) = record.kind
            else {
                return false;
            };
            PhysRange {
                start: physical_start,
                end: physical_start.saturating_add((record.range.end - record.range.start) as u64),
            }
            .overlaps(physical)
        }) {
            return Err(MemoryError::InUse);
        }
        let bounds = state.bounds;
        let range = state
            .mappings
            .gap(bounds, length, PAGE_SIZE)
            .ok_or(MemoryError::NoMemory)?;
        let generation = state.next_generation()?;
        state.mappings.insert(MappingRecord {
            range,
            maximum: MappingRights::READ | MappingRights::WRITE,
            generation,
            kind: MappingKind::Device {
                physical_start: physical.start,
            },
            journal: MappingJournal::default(),
        })?;
        self.table.edit(|table| {
            let mut attempted_end = range.start;
            let mut branched = false;
            let result: Result<(), MemoryError> = (|| {
                for address in pages(range) {
                    attempted_end = address + PAGE_SIZE;
                    let (walk, created_branch) = table.prepare(address)?;
                    branched |= created_branch;
                    PageTableState::write_leaf(
                        address,
                        walk.tables[0].unwrap(),
                        Some(PageMapping {
                            physical_address: physical.start + (address - range.start) as u64,
                            attributes,
                        }),
                    )?;
                }
                Ok(())
            })();
            self.table.invalidate_range(range, 0, branched);
            if result.is_err() {
                if let Err(error) = clear_device_pages(
                    table,
                    &self.table,
                    VirtRange {
                        start: range.start,
                        end: attempted_end,
                    },
                ) {
                    // Residual device mappings must not outlive the grant.
                    log::error!("Failed to roll back device mapping: {error:?}");
                    hardware::cpu().halt();
                }
                state.mappings.remove(range.start);
            }
            result
        })?;
        Ok((range, generation))
    }

    pub(in super::super) fn unmap_device(
        &self,
        pages: VirtRange,
        generation: u64,
    ) -> Result<(), MemoryError> {
        let mut state = self.state.lock();
        let record = state
            .mappings
            .get(pages.start)
            .ok_or(MemoryError::NotMapped)?;
        if !matches!(record.kind, MappingKind::Device { .. } | MappingKind::Guard)
            || record.range != pages
            || record.generation != generation
        {
            return Err(MemoryError::InvalidRequest);
        }
        self.table
            .edit(|table| clear_device_pages(table, &self.table, record.range))?;
        state.mappings.remove(record.range.start);
        Ok(())
    }

    pub(in super::super) fn revoke_device(
        &self,
        pages: VirtRange,
        generation: u64,
    ) -> Result<(), MemoryError> {
        let mut state = self.state.lock();
        let mut record = state
            .mappings
            .get(pages.start)
            .ok_or(MemoryError::NotMapped)?;
        if !matches!(record.kind, MappingKind::Device { .. } | MappingKind::Guard)
            || record.range != pages
            || record.generation != generation
        {
            return Err(MemoryError::InvalidRequest);
        }
        self.table
            .edit(|table| clear_device_pages(table, &self.table, record.range))?;
        // Keep the address reserved until the mapping holder releases it, preventing stale accesses from hitting a new mapping.
        record.kind = MappingKind::Guard;
        state.mappings.set(record);
        Ok(())
    }
}

fn clear_device_pages(
    table: &mut PageTableState,
    page_table: &PageTable,
    range: VirtRange,
) -> Result<(), MemoryError> {
    let result: Result<(), MemoryError> = (|| {
        for address in pages(range) {
            let walk = table.walk(address)?;
            if matches!(walk.entry, PageTableEntry::Mapping(_)) {
                PageTableState::write_leaf(address, walk.tables[0].unwrap(), None)?;
            }
        }
        Ok(())
    })();
    page_table.invalidate_range(range, 0, false);
    result?;
    let block_bits = PAGE_SIZE.trailing_zeros() + hardware::mmu().layout().index_bits;
    let mut previous = None;
    for address in pages(range) {
        let block = address >> block_bits;
        if previous != Some(block) {
            table.prune_empty(address, page_table.invalidation_tag())?;
            previous = Some(block);
        }
    }
    Ok(())
}
