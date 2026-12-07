// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use core::ops::Range;

use super::{
    AddressSpace, AddressSpaceState, Frame, FrameAccess, FrameAllocation, FrameAllocationReference,
    FrameAllocator, HUGE_PAGE_FRAMES, HUGE_PAGE_SIZE, MappingJournal, MappingKind, MappingOptions,
    MappingRecord, MappingRights, MemoryError, MemoryType, MmuError, OwnedFrames, OwnedMapping,
    PAGE_SIZE, PageAttributes, PageMapping, PagePermissions, PageTable, PageTableEntry,
    PageTableState, ReferenceKind, VirtRange, hardware, leaf_size, manager, pages,
    validate_alignment, write_record_leaves,
};

#[derive(Clone, Copy)]
struct LeafLayout {
    level: usize,
    kind: MappingKind,
}

impl AddressSpace {
    pub fn map(
        &self,
        allocation: &FrameAllocation,
        frames: Range<u64>,
        options: MappingOptions,
    ) -> Result<VirtRange, MemoryError> {
        self.map_reference(
            allocation.reference(ReferenceKind::Mapping)?,
            frames,
            options,
        )
    }

    pub fn map_reference(
        &self,
        reference: FrameAllocationReference,
        frames: Range<u64>,
        options: MappingOptions,
    ) -> Result<VirtRange, MemoryError> {
        let length = self.validate_source(&reference, &frames, options)?;
        let mut state = self.state.lock();
        let bounds = state.bounds;
        let range = state
            .mappings
            .gap(bounds, length, options.alignment)
            .ok_or(MemoryError::NoMemory)?;
        self.map_locked(
            &mut state,
            range,
            &reference,
            frames,
            options,
            MappingKind::Mapped,
        )?;
        Ok(range)
    }

    pub(in super::super) fn map_owned(
        &self,
        allocation: &OwnedFrames,
        frames: Range<u64>,
        options: MappingOptions,
    ) -> Result<OwnedMapping, MemoryError> {
        if self.table.is_user() {
            return Err(MemoryError::InvalidRequest);
        }
        let reference = allocation.reference(ReferenceKind::Mapping)?;
        let length = self.validate_source(&reference, &frames, options)?;
        let mut state = self.state.lock();
        let bounds = state.bounds;
        let range = state
            .mappings
            .gap(bounds, length, options.alignment)
            .ok_or(MemoryError::NoMemory)?;
        self.map_locked(
            &mut state,
            range,
            &reference,
            frames,
            options,
            MappingKind::Owned,
        )?;
        Ok(OwnedMapping {
            range,
            generation: state.record(range.start).generation,
        })
    }

    pub(in super::super) fn map_stack(
        &self,
        allocation: &OwnedFrames,
    ) -> Result<(VirtRange, OwnedMapping), MemoryError> {
        if self.table.is_user() {
            return Err(MemoryError::InvalidRequest);
        }
        let reference = allocation.reference(ReferenceKind::Mapping)?;
        let frames = 0..reference.info().frames;
        let options = MappingOptions::new(PagePermissions::ReadWrite);
        let length = self.validate_source(&reference, &frames, options)?;
        let mut state = self.state.lock();
        let bounds = state.bounds;
        let full = state
            .mappings
            .gap(
                bounds,
                length.checked_add(PAGE_SIZE).ok_or(MemoryError::NoMemory)?,
                PAGE_SIZE,
            )
            .ok_or(MemoryError::NoMemory)?;
        let guard = VirtRange {
            start: full.start,
            end: full.start + PAGE_SIZE,
        };
        let generation = state.next_generation()?;
        state.mappings.insert(MappingRecord {
            range: guard,
            generation,
            maximum: MappingRights(0),
            kind: MappingKind::Guard,
            journal: MappingJournal::default(),
        })?;
        let range = VirtRange {
            start: guard.end,
            end: full.end,
        };
        if let Err(error) = self.map_locked(
            &mut state,
            range,
            &reference,
            frames,
            options,
            MappingKind::Owned,
        ) {
            state.mappings.remove(guard.start);
            return Err(error);
        }
        Ok((
            guard,
            OwnedMapping {
                range,
                generation: state.record(range.start).generation,
            },
        ))
    }

    pub(in super::super) fn unmap_stack(
        &self,
        guard: VirtRange,
        mapping: &OwnedMapping,
    ) -> Result<(), MemoryError> {
        self.unmap_owned(mapping)?;
        self.state.lock().mappings.remove(guard.start);
        Ok(())
    }

    pub fn map_at(
        &self,
        address: usize,
        allocation: &FrameAllocation,
        frames: Range<u64>,
        options: MappingOptions,
    ) -> Result<VirtRange, MemoryError> {
        self.map_reference_at(
            address,
            allocation.reference(ReferenceKind::Mapping)?,
            frames,
            options,
        )
    }

    pub fn map_reference_at(
        &self,
        address: usize,
        reference: FrameAllocationReference,
        frames: Range<u64>,
        options: MappingOptions,
    ) -> Result<VirtRange, MemoryError> {
        let length = self.validate_source(&reference, &frames, options)?;
        let range = VirtRange {
            start: address,
            end: address
                .checked_add(length)
                .ok_or(MemoryError::InvalidRequest)?,
        };
        self.validate_range(range)?;
        if !address.is_multiple_of(options.alignment) {
            return Err(MemoryError::InvalidRequest);
        }
        self.map_locked(
            &mut self.state.lock(),
            range,
            &reference,
            frames,
            options,
            MappingKind::Mapped,
        )?;
        Ok(range)
    }

    /// Maps `frames` as large leaves into the first suitably aligned gap.
    pub fn map_huge(
        &self,
        allocation: &FrameAllocation,
        frames: Range<u64>,
        options: MappingOptions,
    ) -> Result<VirtRange, MemoryError> {
        self.map_huge_reference(
            allocation.reference(ReferenceKind::Mapping)?,
            frames,
            None,
            options,
        )
    }

    /// Maps `frames` as large leaves at the requested address.
    pub fn map_huge_at(
        &self,
        address: usize,
        allocation: &FrameAllocation,
        frames: Range<u64>,
        options: MappingOptions,
    ) -> Result<VirtRange, MemoryError> {
        self.map_huge_reference(
            allocation.reference(ReferenceKind::Mapping)?,
            frames,
            Some(address),
            options,
        )
    }

    fn map_huge_reference(
        &self,
        reference: FrameAllocationReference,
        frames: Range<u64>,
        address: Option<usize>,
        options: MappingOptions,
    ) -> Result<VirtRange, MemoryError> {
        let count = frames
            .end
            .checked_sub(frames.start)
            .ok_or(MemoryError::InvalidRequest)?;
        if frames.start >= frames.end
            || !frames.start.is_multiple_of(HUGE_PAGE_FRAMES)
            || !count.is_multiple_of(HUGE_PAGE_FRAMES)
        {
            return Err(MemoryError::InvalidRequest);
        }
        let length = self.validate_source(&reference, &frames, options)?;
        if !length.is_multiple_of(HUGE_PAGE_SIZE) {
            return Err(MemoryError::InvalidRequest);
        }
        self.validate_huge_source(&reference, &frames)?;
        let mut state = self.state.lock();
        let range = match address {
            Some(address) => {
                if !address.is_multiple_of(HUGE_PAGE_SIZE) {
                    return Err(MemoryError::InvalidRequest);
                }
                let range = VirtRange {
                    start: address,
                    end: address
                        .checked_add(length)
                        .ok_or(MemoryError::InvalidRequest)?,
                };
                Self::validate_range_in(state.bounds, range)?;
                range
            }
            None => {
                let bounds = state.bounds;
                state
                    .mappings
                    .gap(bounds, length, HUGE_PAGE_SIZE)
                    .ok_or(MemoryError::NoMemory)?
            }
        };
        self.map_leaves_locked(
            &mut state,
            range,
            &reference,
            frames,
            options,
            LeafLayout {
                level: 1,
                kind: MappingKind::Huge,
            },
        )?;
        Ok(range)
    }

    fn validate_source(
        &self,
        reference: &FrameAllocationReference,
        frames: &Range<u64>,
        options: MappingOptions,
    ) -> Result<usize, MemoryError> {
        let info = reference.info();
        if frames.start >= frames.end
            || frames.end > info.frames
            || info.purpose == super::super::FramePurpose::PageTable
            || (self.table.is_user() && info.owner == super::super::FrameOwner::Kernel)
            || !options.maximum.allows(options.permissions)
        {
            return Err(MemoryError::InvalidRequest);
        }
        validate_alignment(options.alignment)?;
        usize::try_from(frames.end - frames.start)
            .ok()
            .and_then(|count| count.checked_mul(PAGE_SIZE))
            .ok_or(MemoryError::InvalidRequest)
    }

    /// Checks that `frames` covers one physically contiguous, large-leaf aligned range.
    ///
    /// A large leaf maps `base .. base + leaf size` directly, so the underlying
    /// allocation must cover exactly those frames in physical order. Rejecting the
    /// request here keeps a later per-frame reservation failure from leaving the
    /// allocation head referenced.
    fn validate_huge_source(
        &self,
        reference: &FrameAllocationReference,
        frames: &Range<u64>,
    ) -> Result<(), MemoryError> {
        let start = usize::try_from(frames.start).map_err(|_| MemoryError::InvalidRequest)?;
        let count =
            usize::try_from(frames.end - frames.start).map_err(|_| MemoryError::InvalidRequest)?;
        let mut addresses = reference.frames().skip(start);
        let base = addresses.next().ok_or(MemoryError::InvalidFrame)?.address();
        if !base.is_multiple_of(HUGE_PAGE_SIZE as u64) {
            return Err(MemoryError::InvalidRequest);
        }
        let mut expected = base;
        for frame in addresses.take(count - 1) {
            expected += PAGE_SIZE as u64;
            if frame.address() != expected {
                return Err(MemoryError::InvalidRequest);
            }
        }
        Ok(())
    }

    fn map_locked(
        &self,
        state: &mut AddressSpaceState,
        range: VirtRange,
        reference: &FrameAllocationReference,
        frames: Range<u64>,
        options: MappingOptions,
        kind: MappingKind,
    ) -> Result<(), MemoryError> {
        self.map_leaves_locked(
            state,
            range,
            reference,
            frames,
            options,
            LeafLayout { level: 0, kind },
        )
    }

    /// A record covers physically contiguous leaves in one leaf-table page.
    /// Every frame retains its own mapping access reference and rollback bit.
    fn map_leaves_locked(
        &self,
        state: &mut AddressSpaceState,
        range: VirtRange,
        reference: &FrameAllocationReference,
        frames: Range<u64>,
        options: MappingOptions,
        leaf: LeafLayout,
    ) -> Result<(), MemoryError> {
        let size = leaf_size(leaf.level);
        let length = range.end - range.start;
        if length == 0
            || !length.is_multiple_of(size)
            || frames.end - frames.start != (length / PAGE_SIZE) as u64
        {
            return Err(MemoryError::InvalidRequest);
        }
        if state.mappings.overlaps(range) {
            return Err(MemoryError::AlreadyMapped);
        }
        let generation = state.next_generation()?;
        let user = self.table.is_user();
        let attributes = PageAttributes {
            permissions: options.permissions,
            memory_type: MemoryType::Normal,
            user_accessible: user,
            global: !user && options.permissions != PagePermissions::NoAccess,
        };
        let mut branched = false;
        let result = self.map_leaves_in_table(
            state,
            range,
            reference,
            frames,
            options,
            leaf,
            generation,
            attributes,
            &mut branched,
        );
        if result.is_err() {
            self.table
                .edit(|table| state.rollback_map(table, &self.table, range, leaf.level))?;
            return result;
        }
        self.table.invalidate_range(range, leaf.level, branched);
        state.mappings.update_range(range, |record| {
            record.kind = leaf.kind;
            record.journal = MappingJournal::default();
            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn map_leaves_in_table(
        &self,
        state: &mut AddressSpaceState,
        range: VirtRange,
        reference: &FrameAllocationReference,
        frames: Range<u64>,
        options: MappingOptions,
        leaf: LeafLayout,
        generation: u64,
        attributes: PageAttributes,
        branched: &mut bool,
    ) -> Result<(), MemoryError> {
        let size = leaf_size(leaf.level);
        let length = range.end - range.start;
        let start = usize::try_from(frames.start).map_err(|_| MemoryError::InvalidRequest)?;
        let mut source = reference
            .frames()
            .skip(start)
            .take(length / PAGE_SIZE)
            .peekable();
        self.table.edit(|table| {
            let table_size = PAGE_SIZE << hardware::mmu().layout().index_bits;
            let mut cached: Option<(usize, [Option<Frame>; 4])> = None;
            let mut address = range.start;
            while address < range.end {
                let frame = source.next().ok_or(MemoryError::InvalidFrame)?;
                let mut end = address + size;
                if leaf.level == 0 {
                    while end < range.end
                        && end % table_size != 0
                        && source.peek().is_some_and(|next| {
                            frame.address().checked_add((end - address) as u64)
                                == Some(next.address())
                        })
                    {
                        source.next();
                        end += PAGE_SIZE;
                    }
                } else {
                    source
                        .nth(size / PAGE_SIZE - 2)
                        .ok_or(MemoryError::InvalidFrame)?;
                }
                let record = MappingRecord {
                    range: VirtRange {
                        start: address,
                        end,
                    },
                    maximum: options.maximum,
                    generation,
                    kind: MappingKind::Preparing,
                    journal: MappingJournal {
                        mapping: Some(PageMapping {
                            physical_address: frame.address(),
                            attributes,
                        }),
                        ..MappingJournal::default()
                    },
                };
                state.mappings.insert_with(record, |record| {
                    prepare_record_tables(table, record, leaf, &mut cached, branched)?;
                    reserve_record_frames(record, reference, options.permissions)?;
                    record.journal.written = true;
                    write_record_leaves(record, record.journal.mapping)
                })?;
                address = end;
            }
            Ok::<_, MemoryError>(())
        })
    }

    pub fn reserve(&self, length: usize, alignment: usize) -> Result<VirtRange, MemoryError> {
        validate_alignment(alignment)?;
        if length == 0 || !length.is_multiple_of(PAGE_SIZE) {
            return Err(MemoryError::InvalidRequest);
        }
        let mut state = self.state.lock();
        let bounds = state.bounds;
        let range = state
            .mappings
            .gap(bounds, length, alignment)
            .ok_or(MemoryError::NoMemory)?;
        self.reserve_locked(&mut state, range)?;
        Ok(range)
    }

    pub fn reserve_at(&self, range: VirtRange) -> Result<(), MemoryError> {
        self.validate_range(range)?;
        self.reserve_locked(&mut self.state.lock(), range)
    }

    fn reserve_locked(
        &self,
        state: &mut AddressSpaceState,
        range: VirtRange,
    ) -> Result<(), MemoryError> {
        if state.mappings.overlaps(range) {
            return Err(MemoryError::AlreadyMapped);
        }
        state.reserve(range)?;
        Ok(())
    }

    pub fn unreserve(&self, range: VirtRange) -> Result<(), MemoryError> {
        self.validate_range(range)?;
        let mut state = self.state.lock();
        state.invalidate_soft_tlb();
        let record = state
            .mappings
            .get(range.start)
            .ok_or(MemoryError::NotMapped)?;
        if record.kind != MappingKind::Reserved || record.range != range {
            return Err(MemoryError::InUse);
        }
        state.mappings.remove(range.start);
        Ok(())
    }

    pub fn unmap(&self, range: VirtRange) -> Result<(), MemoryError> {
        self.unmap_inner(range, None)
    }

    pub(in super::super) fn unmap_owned(&self, mapping: &OwnedMapping) -> Result<(), MemoryError> {
        self.unmap_inner(mapping.range, Some(mapping.generation))
    }

    pub(in super::super) fn unmap_owned_range(&self, range: VirtRange) -> Result<(), MemoryError> {
        self.validate_range(range)?;
        let generation = {
            let state = self.state.lock();
            let record = state
                .mappings
                .get(range.start)
                .ok_or(MemoryError::NotMapped)?;
            if record.kind != MappingKind::Owned {
                return Err(MemoryError::InUse);
            }
            record.generation
        };
        self.unmap_inner(range, Some(generation))
    }

    fn unmap_inner(&self, range: VirtRange, owner: Option<u64>) -> Result<(), MemoryError> {
        self.validate_range(range)?;
        let mut state = self.state.lock();
        state.invalidate_soft_tlb();
        let mut cursor = range.start;
        while cursor < range.end {
            let record = state.mappings.get(cursor).ok_or(MemoryError::NotMapped)?;
            if record.kind == MappingKind::Huge
                && (record.range.start < range.start || record.range.end > range.end)
            {
                return Err(MemoryError::InUse);
            }
            cursor = record.range.end;
        }
        let split = state.mappings.split_boundaries(range)?;
        let staged = self
            .table
            .edit(|table| state.stage(table, range, None, owner));
        if let Err(error) = staged {
            state.clear_journals(range);
            state.mappings.undo_splits(split);
            return Err(error);
        }
        let (huge, detached) = match self.clear_and_detach_tables(&mut state, range) {
            Ok(flags) => flags,
            Err(error) => {
                state.restore_entries(&self.table, range);
                state.clear_journals(range);
                state.mappings.undo_splits(split);
                return Err(error);
            }
        };
        self.table
            .invalidate_range(range, usize::from(huge), detached);
        self.release_unmapped_resources(&mut state, range);
        Ok(())
    }

    fn clear_and_detach_tables(
        &self,
        state: &mut AddressSpaceState,
        range: VirtRange,
    ) -> Result<(bool, bool), MemoryError> {
        let mut detached = false;
        let mut huge = false;
        self.table.edit(|table| {
            let mut cursor = range.start;
            while cursor < range.end {
                let record = state.record(cursor);
                let end = record.range.end;
                huge |= record.kind == MappingKind::Huge;
                state.update_record(cursor, |record| {
                    record.journal.written = true;
                    write_record_leaves(record, None)
                })?;
                cursor = end;
            }
            let index_bits = hardware::mmu().layout().index_bits;
            let block_bits = PAGE_SIZE.trailing_zeros() + index_bits;
            let mut previous_block = None;
            let mut cursor = range.start;
            while cursor < range.end {
                let record = state.record(cursor);
                let end = record.range.end;
                let is_huge = record.kind == MappingKind::Huge;
                let block = cursor >> (block_bits + u32::from(is_huge) * index_bits);
                if previous_block != Some((is_huge, block)) {
                    let mut record = record;
                    let tables = record.journal.tables;
                    table.detach_empty(cursor, &tables, |level| {
                        detached = true;
                        record.journal.detached |= 1 << level;
                        state.mappings.set(record);
                    })?;
                    previous_block = Some((is_huge, block));
                }
                cursor = end;
            }
            Ok((huge, detached))
        })
    }

    fn release_unmapped_resources(&self, state: &mut AddressSpaceState, range: VirtRange) {
        self.table.edit(|table| {
            let mut cursor = range.start;
            while cursor < range.end {
                let record = state.record(cursor);
                table.release_tables(&record.journal.tables, record.journal.detached);
                let mut allocator = manager().allocator().lock();
                for address in pages(record.range) {
                    let frame = record.frame_at(address);
                    let head = allocator
                        .allocation_of(frame)
                        .expect("lost mapping allocation");
                    allocator.release_access(
                        frame,
                        ReferenceKind::Mapping,
                        record.journal.permissions().into(),
                    );
                    allocator.release_reference(head, ReferenceKind::Mapping);
                }
                cursor = record.range.end;
            }
        });
        let mut cursor = range.start;
        while cursor < range.end {
            let record = state.record(cursor);
            let end = record.range.end;
            state.mappings.remove(record.range.start);
            cursor = end;
        }
    }

    pub fn protect(
        &self,
        range: VirtRange,
        permissions: PagePermissions,
    ) -> Result<(), MemoryError> {
        self.validate_range(range)?;
        let mut state = self.state.lock();
        state.invalidate_soft_tlb();
        if let Some(record) = state.mappings.get(range.start)
            && matches!(record.kind, MappingKind::Device { .. })
        {
            return self.protect_device(record, range, permissions);
        }
        let mut huge = false;
        let mut cursor = range.start;
        while cursor < range.end {
            let record = state.mappings.get(cursor).ok_or(MemoryError::NotMapped)?;
            if record.kind == MappingKind::Huge
                && (record.range.start != cursor || record.range.end > range.end)
            {
                return Err(MemoryError::InvalidRequest);
            }
            huge |= record.kind == MappingKind::Huge;
            cursor = record.range.end;
        }
        let generation = state.next_generation()?;
        let split = state.mappings.split_boundaries(range)?;
        let staged = self
            .table
            .edit(|table| state.stage(table, range, Some(permissions), None));
        if let Err(error) = staged {
            state.clear_journals(range);
            state.mappings.undo_splits(split);
            return Err(error);
        }
        if let Err(error) = state.withdraw_entries(&self.table, range, huge) {
            state.restore_entries(&self.table, range);
            state.clear_journals(range);
            state.mappings.undo_splits(split);
            return Err(error);
        }
        let mut allocator = manager().allocator().lock();
        // Multiple aliases of the same page frame must revoke the old access counts together so that their permissions can be switched together.
        let mut cursor = range.start;
        while cursor < range.end {
            let record = state.record(cursor);
            for address in pages(record.range) {
                allocator.release_access(
                    record.frame_at(address),
                    ReferenceKind::Mapping,
                    record.journal.permissions().into(),
                );
            }
            cursor = record.range.end;
        }
        let result = self.apply_protect_access(&mut state, &mut allocator, range, permissions);
        if result.is_err() {
            state
                .withdraw_entries(&self.table, range, huge)
                .expect("failed to withdraw changed mappings");
            state.restore_access(&mut allocator, range, permissions);
            state.restore_entries(&self.table, range);
        } else {
            self.table.invalidate_range(range, usize::from(huge), false);
            state.mappings.update_range(range, |record| {
                record.generation = generation;
                Ok(())
            })?;
        }
        state.clear_journals(range);
        if result.is_err() {
            state.mappings.undo_splits(split);
        }
        result
    }

    fn apply_protect_access(
        &self,
        state: &mut AddressSpaceState,
        allocator: &mut FrameAllocator,
        range: VirtRange,
        permissions: PagePermissions,
    ) -> Result<(), MemoryError> {
        state.mappings.update_range(range, |record| {
            for address in pages(record.range) {
                let frame = record.frame_at(address);
                let head = allocator.allocation_of(frame)?;
                manager().reserve_access(
                    allocator,
                    head,
                    frame,
                    ReferenceKind::Mapping,
                    permissions.into(),
                )?;
                record.journal.reserved += 1;
            }
            Ok(())
        })?;
        let mut cursor = range.start;
        while cursor < range.end {
            let record = state.record(cursor);
            let mut mapping = record.journal.mapping.unwrap();
            if permissions.executable() && !mapping.attributes.permissions.executable() {
                for address in pages(record.range) {
                    hardware::mmu().synchronize_frame(record.frame_at(address))?;
                }
            }
            mapping.attributes.permissions = permissions;
            mapping.attributes.global =
                !self.table.is_user() && permissions != PagePermissions::NoAccess;
            write_record_leaves(&record, Some(mapping))?;
            cursor = record.range.end;
        }
        Ok(())
    }
}

impl AddressSpaceState {
    pub(super) fn next_generation(&mut self) -> Result<u64, MemoryError> {
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or(MemoryError::ReferenceOverflow)?;
        Ok(self.generation)
    }

    pub(super) fn record(&self, address: usize) -> MappingRecord {
        self.mappings.get(address).expect("missing mapping record")
    }

    fn update_record<R>(
        &mut self,
        address: usize,
        update: impl FnOnce(&mut MappingRecord) -> R,
    ) -> R {
        self.mappings
            .update(address, update)
            .expect("missing mapping record")
    }

    fn reserve(&mut self, range: VirtRange) -> Result<(), MemoryError> {
        let generation = self.next_generation()?;
        self.mappings.insert(MappingRecord {
            range,
            generation,
            maximum: MappingRights(0),
            kind: MappingKind::Reserved,
            journal: MappingJournal::default(),
        })
    }

    fn stage(
        &mut self,
        table: &PageTableState,
        range: VirtRange,
        permissions: Option<PagePermissions>,
        owner: Option<u64>,
    ) -> Result<(), MemoryError> {
        let mut cursor = range.start;
        while cursor < range.end {
            let mut record = self.mappings.get(cursor).ok_or(MemoryError::NotMapped)?;
            let owned = owner.is_some_and(|generation| {
                record.kind == MappingKind::Owned && record.generation == generation
            });
            let mapped = matches!(record.kind, MappingKind::Mapped | MappingKind::Huge);
            if !(owned || owner.is_none() && mapped) {
                return Err(MemoryError::InUse);
            }
            if permissions.is_some_and(|permissions| !record.maximum.allows(permissions)) {
                return Err(MemoryError::AccessConflict);
            }
            let walk = table.walk(cursor)?;
            let PageTableEntry::Mapping(mapping) = walk.entry else {
                return Err(MmuError::InvalidTable.into());
            };
            record.journal = MappingJournal {
                tables: walk.tables,
                mapping: Some(mapping),
                ..MappingJournal::default()
            };
            self.mappings.set(record);
            cursor = record.range.end;
        }
        Ok(())
    }

    fn clear_journals(&mut self, range: VirtRange) {
        self.mappings
            .update_range(range, |record| {
                record.journal = MappingJournal::default();
                Ok(())
            })
            .expect("failed to clear extent journals");
    }

    fn withdraw_entries(
        &mut self,
        table: &PageTable,
        range: VirtRange,
        huge: bool,
    ) -> Result<(), MemoryError> {
        table.edit(|_| {
            let mut cursor = range.start;
            while cursor < range.end {
                let record = self.record(cursor);
                self.update_record(cursor, |record| {
                    record.journal.written = true;
                    write_record_leaves(record, None)
                })?;
                cursor = record.range.end;
            }
            table.invalidate_range(range, usize::from(huge), false);
            Ok(())
        })
    }

    fn restore_entries(&self, table: &PageTable, range: VirtRange) {
        table.edit(|_| {
            let mut detached = false;
            let mut huge = false;
            let mut cursor = range.end;
            while cursor > range.start {
                let Some(record) = self.mappings.get(cursor - 1) else {
                    break;
                };
                detached |= record.journal.detached != 0;
                huge |= record.kind == MappingKind::Huge;
                PageTableState::restore_tables(
                    record.range.start,
                    &record.journal.tables,
                    record.journal.detached,
                );
                cursor = record.range.start;
            }
            let mut cursor = range.start;
            while cursor < range.end {
                let Some(record) = self.mappings.get(cursor) else {
                    break;
                };
                if record.journal.written {
                    write_record_leaves(&record, record.journal.mapping)
                        .expect("failed to restore page mapping");
                }
                cursor = record.range.end;
            }
            table.invalidate_range(range, usize::from(huge), detached);
        });
    }

    fn rollback_map(
        &mut self,
        table: &mut PageTableState,
        page_table: &PageTable,
        range: VirtRange,
        leaf_level: usize,
    ) -> Result<(), MemoryError> {
        let mut cursor = range.start;
        while cursor < range.end {
            let Some(record) = self.mappings.get(cursor) else {
                break;
            };
            if record.journal.written {
                write_record_leaves(&record, None)?;
            }
            cursor = record.range.end;
        }
        page_table.invalidate_range(range, leaf_level, false);
        let mut cursor = range.start;
        while cursor < range.end {
            let Some(record) = self.mappings.get(cursor) else {
                break;
            };
            for index in 0..record.journal.reserved {
                manager().release_mapping(
                    record.frame_at(cursor + index as usize * PAGE_SIZE),
                    record.journal.permissions().into(),
                )?;
            }
            cursor = record.range.end;
        }
        let allocator = manager().allocator().lock();
        let mut cursor = range.start;
        while cursor < range.end {
            let Some(record) = self.mappings.get(cursor) else {
                break;
            };
            if record.journal.mapping.is_some()
                && FrameAccess::from(record.journal.permissions()) != FrameAccess::Read
            {
                for index in 0..record.journal.reserved as usize {
                    manager().restore_direct_access(
                        &allocator,
                        record.frame_at(cursor + index * PAGE_SIZE),
                        record.journal.previous_writable(index),
                    );
                }
            }
            cursor = record.range.end;
        }
        drop(allocator);
        let mut cursor = range.start;
        while cursor < range.end {
            let Some(record) = self.mappings.get(cursor) else {
                break;
            };
            table.prune_empty(cursor, page_table.invalidation_tag())?;
            self.mappings.remove(cursor);
            cursor = record.range.end;
        }
        Ok(())
    }

    fn restore_access(
        &self,
        allocator: &mut FrameAllocator,
        range: VirtRange,
        permissions: PagePermissions,
    ) {
        let mut cursor = range.start;
        while cursor < range.end {
            let record = self.record(cursor);
            for index in 0..record.journal.reserved as usize {
                allocator.release_access(
                    record.frame_at(cursor + index * PAGE_SIZE),
                    ReferenceKind::Mapping,
                    permissions.into(),
                );
            }
            cursor = record.range.end;
        }
        let mut cursor = range.start;
        while cursor < range.end {
            let record = self.record(cursor);
            for address in pages(record.range) {
                let frame = record.frame_at(address);
                let head = allocator
                    .allocation_of(frame)
                    .expect("lost mapping allocation");
                manager()
                    .reserve_access(
                        allocator,
                        head,
                        frame,
                        ReferenceKind::Mapping,
                        record.journal.permissions().into(),
                    )
                    .expect("failed to restore frame access");
            }
            cursor = record.range.end;
        }
        // Recompute direct-map permissions after all original aliases have been restored.
        let mut cursor = range.start;
        while cursor < range.end {
            let record = self.record(cursor);
            for address in pages(record.range) {
                manager().restore_direct_access(allocator, record.frame_at(address), true);
            }
            cursor = record.range.end;
        }
    }
}

fn prepare_record_tables(
    table: &mut PageTableState,
    record: &mut MappingRecord,
    leaf: LeafLayout,
    cached: &mut Option<(usize, [Option<Frame>; 4])>,
    branched: &mut bool,
) -> Result<(), MemoryError> {
    let size = leaf_size(leaf.level);
    let address = record.range.start;
    let end = record.range.end;
    let block = address / (size << hardware::mmu().layout().index_bits);
    record.journal.tables = if let Some((_, tables)) = cached.filter(|(old, _)| *old == block) {
        table.verify_empty_leaf(address, leaf.level, tables[leaf.level].unwrap())?;
        tables
    } else {
        let (walk, created) = table.prepare_leaf(address, leaf.level)?;
        *branched |= created;
        *cached = Some((block, walk.tables));
        walk.tables
    };
    for page in (address + size..end).step_by(size) {
        table.verify_empty_leaf(page, leaf.level, record.journal.tables[leaf.level].unwrap())?;
    }
    Ok(())
}

fn reserve_record_frames(
    record: &mut MappingRecord,
    reference: &FrameAllocationReference,
    permissions: PagePermissions,
) -> Result<(), MemoryError> {
    let mut allocator = manager().allocator().lock();
    for page in pages(record.range) {
        let frame = record.frame_at(page);
        allocator.reference(reference.head, ReferenceKind::Mapping)?;
        let previous = match manager().reserve_access(
            &mut allocator,
            reference.head,
            frame,
            ReferenceKind::Mapping,
            permissions.into(),
        ) {
            Ok(previous) => previous,
            Err(error) => {
                allocator.release_reference(reference.head, ReferenceKind::Mapping);
                return Err(error);
            }
        };
        // The journal now owns this frame's reference and access until commit or rollback.
        record
            .journal
            .set_previous_writable(record.journal.reserved as usize, previous);
        record.journal.reserved += 1;
        if permissions.executable() {
            hardware::mmu().synchronize_frame(frame)?;
        }
    }
    Ok(())
}
