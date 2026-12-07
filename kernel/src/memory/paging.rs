// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

// TODO: Support cross-processor TLB invalidation and completion acknowledgment.

use arrayvec::ArrayVec;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

use super::{Frame, FrameOwner, FramePurpose, MemoryError, OwnedFrames, VirtRange, manager};
use crate::hardware::{
    self,
    mmu::{
        MAX_PAGE_TABLE_LEVELS, MmuError, PAGE_SIZE, PageMapping, PagePermissions, PageTableEntry,
        PageTableLayout, PageWalk, TlbTag,
    },
};

const MAX_LEVELS: usize = MAX_PAGE_TABLE_LEVELS;
const INVALIDATE_PAGE_LIMIT: usize = 32;
const SUPERVISOR_L2_START: usize = 192;

/// # Safety
///
/// Operations and drop must satisfy the execution environment requirements of [`Mmu`](crate::hardware::mmu::Mmu).
/// Before modification, other processors must stop using the page table and clear their TLB entries; all processors must switch away from the page table before drop.
pub(super) struct PageTable {
    tlb_tag: TlbTag,
    is_user: bool,
    is_supervisor: AtomicBool,
    state: Mutex<PageTableState>,
}

pub(super) struct PageTableState {
    root: Frame,
    backing: OwnedFrames,
    shared_kernel: Option<&'static PageTable>,
    supervisor_slots: Option<[Frame; 2]>,
    borrowed_supervisor: bool,
}

impl PageTable {
    pub(super) fn kernel() -> Result<Self, MemoryError> {
        Self::create(None)
    }

    pub(super) fn user(kernel: &'static Self) -> Result<Self, MemoryError> {
        if kernel.is_user() {
            return Err(MemoryError::InvalidRequest);
        }
        Self::create(Some(kernel))
    }

    fn create(shared_kernel: Option<&'static Self>) -> Result<Self, MemoryError> {
        let layout = hardware::mmu().layout();
        if !(2..=MAX_LEVELS).contains(&layout.levels)
            || !(1..=9).contains(&layout.index_bits)
            || layout.window.level == 0
            || layout.window.level >= layout.levels
            || PAGE_SIZE.trailing_zeros() + layout.index_bits * layout.levels as u32 >= usize::BITS
        {
            return Err(MmuError::Unsupported.into());
        }
        let first_shared = 1 << (layout.index_bits - 1);
        let frames = (1 + if shared_kernel.is_none() {
            first_shared
        } else {
            0
        }) as u64;
        let backing =
            manager().allocate_frames(FrameOwner::Kernel, FramePurpose::PageTable, frames)?;
        let root = backing.frames().next().expect("empty root allocation");
        let mut state = PageTableState {
            root,
            backing,
            shared_kernel,
            supervisor_slots: None,
            borrowed_supervisor: false,
        };
        if let Some(kernel) = shared_kernel {
            let kernel = kernel.state.lock();
            copy_kernel_root(kernel.root, root)?;
        } else {
            // Shared branches are all established before the user root is created and do not participate in runtime pruning.
            let mut branches = state.backing.frames().skip(1);
            for slot in first_shared..2 * first_shared {
                let frame = branches.next().expect("missing shared kernel branch");
                write_table_entry(root, slot, layout.levels - 1, PageTableEntry::Table(frame))?;
            }
            state.install_window(layout)?;
        }
        Ok(Self {
            tlb_tag: TlbTag::new(),
            is_user: shared_kernel.is_some(),
            is_supervisor: AtomicBool::new(false),
            state: Mutex::new(state),
        })
    }

    pub(super) fn is_user(&self) -> bool {
        self.is_user
    }

    pub(super) fn tlb_tag(&self) -> Option<&TlbTag> {
        self.is_user.then_some(&self.tlb_tag)
    }

    pub(super) fn invalidation_tag(&self) -> Option<&TlbTag> {
        if self.is_supervisor.load(Ordering::Acquire) {
            None
        } else {
            self.tlb_tag()
        }
    }

    pub(super) fn root(&self) -> Frame {
        self.state.lock().root
    }

    pub(super) fn edit<R>(&self, operation: impl FnOnce(&mut PageTableState) -> R) -> R {
        operation(&mut self.state.lock())
    }

    pub(super) fn invalidate_page(&self, address: usize) {
        let mmu = hardware::mmu();
        if self.is_supervisor.load(Ordering::Acquire) {
            if mmu.invalidate_page(address, None).is_err() {
                mmu.invalidate_address_space(None);
                return;
            }
            if let Some(tag) = self.tlb_tag()
                && mmu.invalidate_page(address, Some(tag)).is_err()
            {
                mmu.invalidate_address_space(Some(tag));
            }
            return;
        }
        let tag = self.tlb_tag();
        if mmu.invalidate_page(address, tag).is_err() {
            mmu.invalidate_address_space(tag);
        }
    }

    pub(super) fn invalidate_range(&self, range: VirtRange, leaf_level: usize, detached: bool) {
        let pages = (range.end - range.start) / PAGE_SIZE;
        let tag = self.invalidation_tag();
        if detached || leaf_level > 0 || pages > INVALIDATE_PAGE_LIMIT {
            hardware::mmu().invalidate_address_space(tag);
            return;
        }
        for address in (range.start..range.end).step_by(PAGE_SIZE) {
            self.invalidate_page(address);
        }
    }

    pub(super) fn pin_supervisor_slots(&self) -> Result<(), MemoryError> {
        let mut state = self.state.lock();
        if state.supervisor_slots.is_some() {
            return Ok(());
        }
        let l2 = state.l2_table(true)?.unwrap();
        let alloc = manager().allocate_frames(FrameOwner::Kernel, FramePurpose::PageTable, 2)?;
        let mut frames = alloc.frames();
        let f0 = frames.next().expect("supervisor slot 0");
        let f1 = frames.next().expect("supervisor slot 1");
        write_table_entry(l2, SUPERVISOR_L2_START, 2, PageTableEntry::Table(f0))?;
        if let Err(error) =
            write_table_entry(l2, SUPERVISOR_L2_START + 1, 2, PageTableEntry::Table(f1))
        {
            let _ = write_table_entry(l2, SUPERVISOR_L2_START, 2, PageTableEntry::Empty);
            return Err(error);
        }
        state.backing.merge(alloc);
        state.supervisor_slots = Some([f0, f1]);
        self.is_supervisor.store(true, Ordering::Release);
        Ok(())
    }

    pub(super) fn supervisor_slots(&self) -> Option<[Frame; 2]> {
        self.state.lock().supervisor_slots
    }

    pub(super) fn attach_supervisor_slots(&self, slots: [Frame; 2]) -> Result<(), MemoryError> {
        let mut state = self.state.lock();
        if state.supervisor_slots.is_some() {
            return Err(MemoryError::InvalidRequest);
        }
        let l2 = state.l2_table(true)?.unwrap();
        write_table_entry(l2, SUPERVISOR_L2_START, 2, PageTableEntry::Table(slots[0]))?;
        if let Err(error) = write_table_entry(
            l2,
            SUPERVISOR_L2_START + 1,
            2,
            PageTableEntry::Table(slots[1]),
        ) {
            let _ = write_table_entry(l2, SUPERVISOR_L2_START, 2, PageTableEntry::Empty);
            return Err(error);
        }
        state.borrowed_supervisor = true;
        hardware::mmu().invalidate_address_space(self.tlb_tag());
        Ok(())
    }

    pub(super) fn detach_supervisor_slots(&self) -> Result<(), MemoryError> {
        let mut state = self.state.lock();
        if !state.borrowed_supervisor {
            return Ok(());
        }
        if let Some(l2) = state.l2_table(false)? {
            write_table_entry(l2, SUPERVISOR_L2_START, 2, PageTableEntry::Empty)?;
            write_table_entry(l2, SUPERVISOR_L2_START + 1, 2, PageTableEntry::Empty)?;
        }
        state.borrowed_supervisor = false;
        hardware::mmu().invalidate_address_space(self.tlb_tag());
        Ok(())
    }

    #[inline(always)]
    pub(super) fn query(&self, address: usize) -> Result<Option<PageMapping>, MemoryError> {
        validate_address(address, false)?;
        match self.state.lock().walk(address)?.entry {
            PageTableEntry::Empty => Ok(None),
            PageTableEntry::Mapping(mapping) => Ok(Some(mapping)),
            PageTableEntry::Table(_) => Err(MmuError::InvalidTable.into()),
        }
    }

    /// # Safety
    ///
    /// While the page table exists, backing storage must remain valid and must not be reclaimed.
    pub(super) fn map_permanent(
        &self,
        virtual_address: usize,
        mut mapping: PageMapping,
    ) -> Result<(), MemoryError> {
        if self.is_user()
            || mapping.attributes.user_accessible
            || manager().is_managed(mapping.physical_address)
        {
            return Err(MmuError::InvalidAttributes.into());
        }
        mapping.attributes.global = mapping.attributes.permissions != PagePermissions::NoAccess;
        self.state.lock().map(virtual_address, mapping)
    }
}

impl PageTableState {
    fn install_window(&mut self, layout: PageTableLayout) -> Result<(), MemoryError> {
        let mut table = self.root;
        for level in ((layout.window.level + 1)..layout.levels).rev() {
            if let PageTableEntry::Table(next) = read_table_entry(
                table,
                index(layout, layout.window.virtual_address, level),
                level,
            )? {
                table = next;
                continue;
            }
            let next = manager().allocate_frames(FrameOwner::Kernel, FramePurpose::PageTable, 1)?;
            let frame = next.frames().next().expect("empty table allocation");
            write_table_entry(
                table,
                index(layout, layout.window.virtual_address, level),
                level,
                PageTableEntry::Table(frame),
            )?;
            self.backing.merge(next);
            table = frame;
        }
        write_table_entry(
            table,
            index(layout, layout.window.virtual_address, layout.window.level),
            layout.window.level,
            PageTableEntry::Table(layout.window.table),
        )
    }

    fn l2_table(&mut self, allocate: bool) -> Result<Option<Frame>, MemoryError> {
        let layout = hardware::mmu().layout();
        if layout.levels == 3 {
            return Ok(Some(self.root));
        }
        if layout.levels == 4 {
            match read_table_entry(self.root, 0, 3)? {
                PageTableEntry::Table(frame) => return Ok(Some(frame)),
                PageTableEntry::Empty if allocate => {
                    let alloc = manager().allocate_frames(
                        FrameOwner::Kernel,
                        FramePurpose::PageTable,
                        1,
                    )?;
                    let frame = alloc.frames().next().expect("empty l2 table allocation");
                    write_table_entry(self.root, 0, 3, PageTableEntry::Table(frame))?;
                    self.backing.merge(alloc);
                    return Ok(Some(frame));
                }
                _ => return Ok(None),
            }
        }
        Err(MmuError::Unsupported.into())
    }

    pub(super) fn walk(&self, address: usize) -> Result<PageWalk, MemoryError> {
        Self::walk_from(self.root, address)
    }

    pub(super) fn walk_from(root: Frame, address: usize) -> Result<PageWalk, MemoryError> {
        let mmu = hardware::mmu();
        if let Some((physical_start, mapping)) = super::MEMORY_MANAGER.direct_map.active_mapping() {
            // SAFETY: Direct-map page tables stay mapped, and callers hold the page-table or allocator lock.
            return Ok(mmu.walk_mapped(root, address, physical_start, mapping)?);
        }
        let layout = mmu.layout();
        let mut walk = PageWalk {
            tables: [None; MAX_LEVELS],
            level: layout.levels - 1,
            entry: PageTableEntry::Empty,
        };
        let mut table = root;
        loop {
            walk.tables[walk.level] = Some(table);
            walk.entry = read_table_entry(table, index(layout, address, walk.level), walk.level)?;
            match walk.entry {
                PageTableEntry::Table(next) if walk.level > 0 => {
                    table = next;
                    walk.level -= 1;
                }
                _ => return Ok(walk),
            }
        }
    }

    fn map(&mut self, address: usize, mapping: PageMapping) -> Result<(), MemoryError> {
        let (walk, branched) = self.prepare(address)?;
        if let Err(error) = Self::write_leaf(address, walk.tables[0].unwrap(), Some(mapping)) {
            self.prune_empty(address, None)
                .expect("failed to discard empty page tables");
            return Err(error);
        }
        if branched || hardware::mmu().invalidate_page(address, None).is_err() {
            hardware::mmu().invalidate_all();
        }
        Ok(())
    }

    pub(super) fn prepare(&mut self, address: usize) -> Result<(PageWalk, bool), MemoryError> {
        self.prepare_leaf(address, 0)
    }

    /// Prepares the tables needed for a leaf at `leaf_level` without installing the leaf, returning whether any non-leaf branch entry was written.
    pub(super) fn prepare_leaf(
        &mut self,
        address: usize,
        leaf_level: usize,
    ) -> Result<(PageWalk, bool), MemoryError> {
        let layout = hardware::mmu().layout();
        if leaf_level >= layout.levels {
            return Err(MemoryError::InvalidRequest);
        }
        validate_address(address, true)?;
        self.validate_edit(address)?;
        let mut walk = self.walk(address)?;
        if walk.entry != PageTableEntry::Empty || walk.level < leaf_level {
            return Err(MemoryError::AlreadyMapped);
        }
        let branched = walk.level != leaf_level;
        if branched {
            let allocation = manager().allocate_frames(
                FrameOwner::Kernel,
                FramePurpose::PageTable,
                (walk.level - leaf_level) as u64,
            )?;
            let frames: ArrayVec<Frame, MAX_LEVELS> = allocation.frames().collect();
            for slot in 1..frames.len() {
                let level = leaf_level + slot;
                write_table_entry(
                    frames[slot],
                    index(layout, address, level),
                    level,
                    PageTableEntry::Table(frames[slot - 1]),
                )?;
            }
            write_table_entry(
                walk.tables[walk.level].expect("missing parent table"),
                index(layout, address, walk.level),
                walk.level,
                PageTableEntry::Table(*frames.last().unwrap()),
            )?;
            for (slot, frame) in walk.tables.iter_mut().skip(leaf_level).zip(frames) {
                *slot = Some(frame);
            }
            walk.level = leaf_level;
            self.backing.merge(allocation);
        }
        Ok((walk, branched))
    }

    /// # Safety
    ///
    /// `table` must be a retained base-level page table frame, with accesses to `address`'s slot serialized by `PageTable::state`, `AddressSpace::state`, or the frame allocator lock for permanent direct-map leaves.
    pub(super) fn write_leaf(
        address: usize,
        table: Frame,
        mapping: Option<PageMapping>,
    ) -> Result<(), MemoryError> {
        Self::write_leaf_at(address, 0, table, mapping)
    }

    pub(super) fn verify_empty_leaf(
        &self,
        address: usize,
        leaf_level: usize,
        table: Frame,
    ) -> Result<(), MemoryError> {
        validate_address(address, true)?;
        self.validate_edit(address)?;
        let slot = index(hardware::mmu().layout(), address, leaf_level);
        if read_table_entry(table, slot, leaf_level)? != PageTableEntry::Empty {
            return Err(MemoryError::AlreadyMapped);
        }
        Ok(())
    }

    /// # Safety
    ///
    /// `table` must be a retained page table frame at `level`, with accesses to `address`'s slot serialized by `PageTable::state`, `AddressSpace::state`, or the frame allocator lock for permanent direct-map leaves.
    pub(super) fn write_leaf_at(
        address: usize,
        level: usize,
        table: Frame,
        mapping: Option<PageMapping>,
    ) -> Result<(), MemoryError> {
        write_table_entry(
            table,
            index(hardware::mmu().layout(), address, level),
            level,
            mapping.map_or(PageTableEntry::Empty, PageTableEntry::Mapping),
        )
    }

    fn validate_edit(&self, address: usize) -> Result<(), MemoryError> {
        if self.shared_kernel.is_some() && address > isize::MAX as usize {
            return Err(MemoryError::InvalidRequest);
        }
        Ok(())
    }

    fn owned_levels(&self, address: usize) -> usize {
        hardware::mmu().layout().levels
            - usize::from(self.shared_kernel.is_none() && address > isize::MAX as usize)
    }

    pub(super) fn detach_empty(
        &mut self,
        address: usize,
        tables: &[Option<Frame>; MAX_LEVELS],
        mut detached: impl FnMut(usize),
    ) -> Result<(), MemoryError> {
        let layout = hardware::mmu().layout();
        for level in 0..self.owned_levels(address) - 1 {
            let Some(table) = tables[level] else { continue };
            let parent = tables[level + 1].expect("missing parent table");
            let slot = index(layout, address, level + 1);
            if level == 1
                && (slot == SUPERVISOR_L2_START || slot == SUPERVISOR_L2_START + 1)
                && (self.supervisor_slots.is_some() || self.borrowed_supervisor)
            {
                continue;
            }
            if level == 2
                && slot == 0
                && layout.levels == 4
                && (self.supervisor_slots.is_some() || self.borrowed_supervisor)
            {
                continue;
            }
            if read_table_entry(parent, slot, level + 1)? != PageTableEntry::Table(table) {
                continue;
            }
            if !is_table_empty(table, level)? {
                return Ok(());
            }
            write_table_entry(parent, slot, level + 1, PageTableEntry::Empty)?;
            detached(level);
        }
        Ok(())
    }

    /// # Safety
    ///
    /// Every frame referenced by `detached` in `tables` must remain retained in `PageTable::state` while the caller holds the page table lock.
    pub(super) fn restore_tables(
        address: usize,
        tables: &[Option<Frame>; MAX_LEVELS],
        detached: u64,
    ) {
        let layout = hardware::mmu().layout();
        for level in (0..layout.levels - 1).rev() {
            if detached & (1 << level) != 0 {
                write_table_entry(
                    tables[level + 1].unwrap(),
                    index(layout, address, level + 1),
                    level + 1,
                    PageTableEntry::Table(tables[level].unwrap()),
                )
                .expect("failed to restore page table branch");
            }
        }
    }

    pub(super) fn release_tables(&mut self, tables: &[Option<Frame>; MAX_LEVELS], detached: u64) {
        for (level, table) in tables.iter().enumerate() {
            if detached & (1 << level) != 0 {
                drop(self.backing.detach(table.unwrap()));
            }
        }
    }

    pub(super) fn prune_empty(
        &mut self,
        address: usize,
        tag: Option<&TlbTag>,
    ) -> Result<(), MemoryError> {
        let walk = self.walk(address)?;
        let mut detached = 0;
        let result = self.detach_empty(address, &walk.tables, |level| detached |= 1 << level);
        if result.is_err() {
            Self::restore_tables(address, &walk.tables, detached);
        }
        if detached != 0 {
            hardware::mmu().invalidate_address_space(tag);
        }
        if result.is_ok() {
            self.release_tables(&walk.tables, detached);
        }
        result
    }

    fn release_entry(
        &self,
        entry: PageTableEntry,
        level: usize,
        layout: PageTableLayout,
    ) -> Result<(), MemoryError> {
        match entry {
            PageTableEntry::Empty => {}
            PageTableEntry::Table(next) if next == layout.window.table => {}
            PageTableEntry::Table(next) => self.release_mappings(next, level - 1)?,
            PageTableEntry::Mapping(mapping) => {
                let pages = 1u64 << (layout.index_bits * level as u32);
                manager().release_mapping_range(
                    mapping.physical_address,
                    pages,
                    mapping.attributes.permissions.into(),
                )?;
            }
        }
        Ok(())
    }

    fn release_mappings(&self, table: Frame, level: usize) -> Result<(), MemoryError> {
        let mmu = hardware::mmu();
        let layout = mmu.layout();
        let limit = if level == layout.levels - 1 && self.shared_kernel.is_some() {
            1 << (layout.index_bits - 1)
        } else {
            1 << layout.index_bits
        };
        if let Some(mapped) = super::MEMORY_MANAGER.direct_map.active_address(table) {
            let mut words = [0; 64];
            for base in (0..limit).step_by(words.len()) {
                let count = words.len().min(limit - base);
                // SAFETY: Allocated page table frames remain mapped in the direct map until `PageTableState` drops `backing`.
                hardware::memory().read_mapped_frame(mapped, base, &mut words[..count])?;
                if level == 0 {
                    let mut batch = ArrayVec::<(Frame, super::FrameAccess), 64>::new();
                    for (offset, &raw) in words[..count].iter().enumerate() {
                        if raw != 0
                            && let PageTableEntry::Mapping(mapping) =
                                mmu.read_mapped_entry(mapped, base + offset, 0)?
                        {
                            let frame = Frame::new(mapping.physical_address)
                                .ok_or(MemoryError::InvalidFrame)?;
                            batch.push((frame, mapping.attributes.permissions.into()));
                        }
                    }
                    if !batch.is_empty() {
                        manager().release_mappings_batch(&batch)?;
                    }
                } else {
                    for (offset, &raw) in words[..count].iter().enumerate() {
                        if raw != 0 {
                            let entry = mmu.read_mapped_entry(mapped, base + offset, level)?;
                            self.release_entry(entry, level, layout)?;
                        }
                    }
                }
            }
            return Ok(());
        }
        for slot in 0..limit {
            let entry = mmu.read_entry(table, slot, level)?;
            self.release_entry(entry, level, layout)?;
        }
        Ok(())
    }
}

fn read_table_entry(
    table: Frame,
    index: usize,
    level: usize,
) -> Result<PageTableEntry, MemoryError> {
    let mmu = hardware::mmu();
    if let Some(mapped) = super::MEMORY_MANAGER.direct_map.active_address(table) {
        // SAFETY: Retained page table frames stay mapped in the direct map while `PageTable::state`, `AddressSpace::state`, or the allocator lock serializes access to the entry.
        Ok(mmu.read_mapped_entry(mapped, index, level)?)
    } else {
        Ok(mmu.read_entry(table, index, level)?)
    }
}

fn write_table_entry(
    table: Frame,
    index: usize,
    level: usize,
    entry: PageTableEntry,
) -> Result<(), MemoryError> {
    let mmu = hardware::mmu();
    if let Some(mapped) = super::MEMORY_MANAGER.direct_map.active_address(table) {
        // SAFETY: Kernel page table frames have no executors so their direct-map page stays writable, and `PageTable::state`, `AddressSpace::state`, or the allocator lock retains `table` and serializes this slot.
        Ok(mmu.write_mapped_entry(mapped, index, level, entry)?)
    } else {
        Ok(mmu.write_entry(table, index, level, entry)?)
    }
}

fn is_table_empty(table: Frame, level: usize) -> Result<bool, MemoryError> {
    let mmu = hardware::mmu();
    if let Some(mapped) = super::MEMORY_MANAGER.direct_map.active_address(table) {
        // SAFETY: Retained page table frames stay mapped in the direct map while `PageTable::state` serializes access to the table.
        Ok(mmu.mapped_table_is_empty(mapped, level)?)
    } else {
        Ok(mmu.table_is_empty(table, level)?)
    }
}

fn copy_kernel_root(source: Frame, destination: Frame) -> Result<(), MemoryError> {
    let mmu = hardware::mmu();
    let direct_map = &super::MEMORY_MANAGER.direct_map;
    if let (Some(src), Some(dst)) = (
        direct_map.active_address(source),
        direct_map.active_address(destination),
    ) {
        // SAFETY: Both root tables are allocated kernel frames mapped in the direct map, and the kernel root lock serializes reads.
        Ok(mmu.copy_mapped_kernel_entries(src, dst)?)
    } else {
        Ok(mmu.copy_kernel_entries(source, destination)?)
    }
}

fn index(layout: PageTableLayout, address: usize, level: usize) -> usize {
    (address >> (PAGE_SIZE.trailing_zeros() + layout.index_bits * level as u32))
        & ((1 << layout.index_bits) - 1)
}

pub(super) fn validate_address(address: usize, aligned: bool) -> Result<(), MemoryError> {
    let mmu = hardware::mmu();
    let layout = mmu.layout();
    let window_bits = PAGE_SIZE.trailing_zeros() + layout.index_bits * layout.window.level as u32;
    let mask = !((1usize << window_bits) - 1);
    if !mmu.is_valid_virtual_address(address)
        || address & mask == layout.window.virtual_address & mask
    {
        return Err(MmuError::InvalidAddress.into());
    }
    if aligned && !address.is_multiple_of(PAGE_SIZE) {
        return Err(MmuError::InvalidAlignment.into());
    }
    Ok(())
}

impl Drop for PageTableState {
    fn drop(&mut self) {
        if self.borrowed_supervisor
            && let Some(l2) = self.l2_table(false).ok().flatten()
        {
            let _ = write_table_entry(l2, SUPERVISOR_L2_START, 2, PageTableEntry::Empty);
            let _ = write_table_entry(l2, SUPERVISOR_L2_START + 1, 2, PageTableEntry::Empty);
        }
        let mmu = hardware::mmu();
        self.release_mappings(self.root, mmu.layout().levels - 1)
            .expect("failed to release page table mappings");
    }
}

impl Drop for PageTable {
    fn drop(&mut self) {
        hardware::mmu().invalidate_address_space(self.tlb_tag());
    }
}
