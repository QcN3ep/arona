// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

mod device;
mod index;
mod ops;
mod user;

use core::{
    ops::Range,
    sync::atomic::{AtomicUsize, Ordering},
};
use spin::Mutex;

pub use device::DeviceMapping;
pub(crate) use device::UserDeviceMapping;
pub(in crate::memory) use index::OwnedMapping;
pub use index::{MappingInfo, MappingOptions, MappingRights};
pub(crate) use user::UserMemory;

use super::{
    Frame, FrameAccess, FrameAccessReference, FrameAllocation, FrameAllocationReference,
    HUGE_PAGE_FRAMES, HUGE_PAGE_SIZE, MemoryBuffer, MemoryError, OwnedFrames, PhysRange,
    ReferenceKind, UserMemoryError, VirtRange,
    direct_map::{DirectMap, DirectMapLayout},
    manager,
    paging::{PageTable, PageTableState},
    phys::FrameAllocator,
};
use crate::hardware::{
    self,
    cpu::InterruptGuard,
    execution::{ExecutionError, UserEntry},
    mmu::{
        MemoryType, MmuError, PAGE_SIZE, PageAttributes, PageMapping, PagePermissions,
        PageTableEntry,
    },
};
use index::{MappingIndex, MappingJournal, MappingKind, MappingRecord};

pub const USER_ADDRESS_RANGE: VirtRange = VirtRange {
    start: 0x1_0000,
    end: 0x40_0000_0000,
};

/// # Safety
///
/// Operations and drop must satisfy the execution environment requirements of `Mmu`; all processors must switch away from the address space before drop.
pub struct AddressSpace {
    table: PageTable,
    state: Mutex<AddressSpaceState>,
}

static ADDRESS_SPACES: AtomicUsize = AtomicUsize::new(0);

pub fn allocated_address_spaces() -> usize {
    ADDRESS_SPACES.load(Ordering::Relaxed)
}

#[derive(Clone, Copy, Default)]
struct SoftTlbEntry {
    generation: u64,
    vpn: usize,
    mapped: usize,
    frame: u64,
    writable: bool,
}

struct AddressSpaceState {
    mappings: MappingIndex,
    generation: u64,
    tlb_generation: u64,
    soft_tlb: Option<super::HeapBox<[SoftTlbEntry; 64]>>,
    bounds: VirtRange,
}

impl AddressSpaceState {
    fn invalidate_soft_tlb(&mut self) {
        self.tlb_generation = self.tlb_generation.wrapping_add(1).max(1);
    }
}

impl AddressSpace {
    pub fn new() -> Result<Self, MemoryError> {
        let kernel = manager()
            .kernel_space
            .get()
            .ok_or(MemoryError::NotInitialized)?;
        Ok(Self::create(
            PageTable::user(&kernel.table)?,
            USER_ADDRESS_RANGE,
        ))
    }

    pub(super) fn kernel() -> Result<Self, MemoryError> {
        let table = PageTable::kernel()?;
        let layout = hardware::mmu().layout();
        let bits = PAGE_SIZE.trailing_zeros() + layout.index_bits * layout.levels as u32;
        let window_bits =
            PAGE_SIZE.trailing_zeros() + layout.index_bits * layout.window.level as u32;
        Ok(Self::create(
            table,
            VirtRange {
                start: usize::MAX << (bits - 1),
                end: layout.window.virtual_address & !((1 << window_bits) - 1),
            },
        ))
    }

    fn create(table: PageTable, bounds: VirtRange) -> Self {
        ADDRESS_SPACES.fetch_add(1, Ordering::Relaxed);
        Self {
            table,
            state: Mutex::new(AddressSpaceState {
                mappings: MappingIndex::new(),
                generation: 0,
                tlb_generation: 1,
                soft_tlb: None,
                bounds,
            }),
        }
    }

    pub(crate) fn validate_user_entry(&self, entry: UserEntry) -> Result<(), ExecutionError> {
        let permissions = |address| -> Result<Option<PagePermissions>, ExecutionError> {
            Ok(self
                .query(address)
                .map_err(ExecutionError::Memory)?
                .and_then(|info| info.mapping)
                .map(|mapping| mapping.attributes.permissions))
        };
        if !matches!(
            permissions(entry.pc)?,
            Some(
                PagePermissions::ReadExecute
                    | PagePermissions::ReadWriteExecute
                    | PagePermissions::ExecuteOnly
            )
        ) {
            return Err(ExecutionError::InvalidEntry);
        }
        let stack = entry
            .stack_pointer
            .checked_sub(1)
            .ok_or(ExecutionError::InvalidStack)?;
        if !entry.stack_pointer.is_multiple_of(size_of::<usize>())
            || !permissions(stack)?.is_some_and(PagePermissions::writable)
        {
            return Err(ExecutionError::InvalidStack);
        }
        if entry.thread_pointer != 0
            && !matches!(
                permissions(entry.thread_pointer)?,
                Some(
                    PagePermissions::ReadOnly
                        | PagePermissions::ReadWrite
                        | PagePermissions::ReadWriteExecute
                )
            )
        {
            return Err(ExecutionError::InvalidEntry);
        }
        Ok(())
    }

    pub fn root(&self) -> Frame {
        self.table.root()
    }

    pub fn activate(&self) -> Result<(), MemoryError> {
        let root = self.root();
        if manager().active_root() != Some(root) {
            hardware::mmu().switch_root(root, self.table.tlb_tag())?;
            manager().set_active_root(root);
        }
        manager().direct_map.activate();
        Ok(())
    }

    pub(super) fn install_direct_map(
        &self,
        direct_map: &DirectMap,
    ) -> Result<DirectMapLayout, MemoryError> {
        let physical = direct_map.physical_range()?;
        let length =
            usize::try_from(physical.end - physical.start).map_err(|_| MemoryError::NoMemory)?;
        let mut state = self.state.lock();
        state.invalidate_soft_tlb();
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
            kind: MappingKind::DirectMap,
            journal: MappingJournal::default(),
        })?;
        match direct_map.populate(&self.table, range) {
            Ok(layout) => Ok(layout),
            Err(error) => {
                state.mappings.remove(range.start);
                Err(error)
            }
        }
    }

    pub(crate) fn bounds(&self) -> VirtRange {
        self.state.lock().bounds
    }

    pub fn restrict_bounds(&self, range: VirtRange) -> Result<(), MemoryError> {
        if !self.table.is_user() {
            return Err(MemoryError::InvalidRequest);
        }
        if range.start >= range.end
            || range.start < USER_ADDRESS_RANGE.start
            || range.end > USER_ADDRESS_RANGE.end
            || !range.start.is_multiple_of(PAGE_SIZE)
            || !range.end.is_multiple_of(PAGE_SIZE)
        {
            return Err(MemoryError::InvalidRequest);
        }
        let mut state = self.state.lock();
        if !state.mappings.is_empty() {
            return Err(MemoryError::InvalidRequest);
        }
        state.bounds = range;
        drop(state);
        if range.start == abi::restricted::SUPERVISOR_BASE as usize
            && range.end == abi::restricted::SUPERVISOR_END as usize
        {
            self.table.pin_supervisor_slots()?;
        }
        Ok(())
    }

    pub(crate) fn supervisor_slots(&self) -> Option<[Frame; 2]> {
        self.table.supervisor_slots()
    }

    pub(crate) fn attach_supervisor(&self, slots: [Frame; 2]) -> Result<(), MemoryError> {
        self.table.attach_supervisor_slots(slots)
    }

    pub(crate) fn detach_supervisor(&self) -> Result<(), MemoryError> {
        self.table.detach_supervisor_slots()
    }

    pub fn query(&self, address: usize) -> Result<Option<MappingInfo>, MemoryError> {
        self.query_inner(address, false)
    }

    pub fn query_next(&self, address: usize) -> Result<Option<MappingInfo>, MemoryError> {
        self.query_inner(address, true)
    }

    fn query_inner(&self, address: usize, next: bool) -> Result<Option<MappingInfo>, MemoryError> {
        let bounds = self.bounds();
        if address < bounds.start || address >= bounds.end {
            return Err(MemoryError::InvalidRequest);
        }
        super::paging::validate_address(address, false)?;
        let state = self.state.lock();
        let Some((mut info, kind)) = state.mappings.query(address, next) else {
            return Ok(None);
        };
        if kind.mapped() {
            let page = address.max(info.range.start);
            info.mapping = self.table.query(page)?;
            if matches!(
                kind,
                MappingKind::Mapped | MappingKind::Huge | MappingKind::Owned
            ) {
                let size = leaf_size(info.leaf_level);
                info.range = VirtRange {
                    start: page & !(size - 1),
                    end: (page & !(size - 1)) + size,
                };
            }
        }
        Ok(Some(info))
    }

    /// # Safety
    ///
    /// Backing storage must remain valid for the entire kernel runtime.
    pub(crate) fn map_permanent(
        &self,
        address: usize,
        mapping: PageMapping,
    ) -> Result<(), MemoryError> {
        let range = VirtRange {
            start: address,
            end: address
                .checked_add(PAGE_SIZE)
                .ok_or(MemoryError::InvalidRequest)?,
        };
        self.validate_range(range)?;
        if self.table.is_user() {
            return Err(MemoryError::InvalidRequest);
        }
        let mut state = self.state.lock();
        let generation = state.next_generation()?;
        state.mappings.insert(MappingRecord {
            range,
            maximum: mapping.attributes.permissions.into(),
            generation,
            kind: MappingKind::Permanent {
                physical_start: mapping.physical_address,
            },
            journal: MappingJournal::default(),
        })?;
        if let Err(error) = self.table.map_permanent(address, mapping) {
            state.mappings.remove(address);
            return Err(error);
        }
        Ok(())
    }

    fn validate_range(&self, range: VirtRange) -> Result<(), MemoryError> {
        Self::validate_range_in(self.bounds(), range)
    }

    fn validate_range_in(bounds: VirtRange, range: VirtRange) -> Result<(), MemoryError> {
        if range.start >= range.end
            || !bounds.contains(range)
            || !range.start.is_multiple_of(PAGE_SIZE)
            || !range.end.is_multiple_of(PAGE_SIZE)
        {
            return Err(MemoryError::InvalidRequest);
        }
        super::paging::validate_address(range.start, true)?;
        super::paging::validate_address(range.end - 1, false)
    }
}

impl Drop for AddressSpace {
    fn drop(&mut self) {
        if self.table.is_user() && manager().active_root() == Some(self.root()) {
            manager()
                .kernel_address_space()
                .activate()
                .expect("failed to restore kernel address space");
        }
        ADDRESS_SPACES.fetch_sub(1, Ordering::Relaxed);
    }
}

fn leaf_size(leaf_level: usize) -> usize {
    PAGE_SIZE << (hardware::mmu().layout().index_bits * leaf_level as u32)
}

fn pages(range: VirtRange) -> core::iter::StepBy<Range<usize>> {
    (range.start..range.end).step_by(PAGE_SIZE)
}

/// Writes each actual leaf of an extent using its retained leaf table.
fn write_record_leaves(
    record: &MappingRecord,
    mapping: Option<PageMapping>,
) -> Result<(), MemoryError> {
    let level = record.journal.level();
    let table = record.journal.tables[level].ok_or(MemoryError::InvalidRequest)?;
    for address in (record.range.start..record.range.end).step_by(leaf_size(level)) {
        let mapping = mapping.map(|mut mapping| {
            mapping.physical_address += (address - record.range.start) as u64;
            mapping
        });
        PageTableState::write_leaf_at(address, level, table, mapping)?;
    }
    Ok(())
}

fn validate_alignment(alignment: usize) -> Result<(), MemoryError> {
    if alignment < PAGE_SIZE || !alignment.is_power_of_two() {
        return Err(MemoryError::InvalidRequest);
    }
    Ok(())
}
