// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

mod buffer;
mod direct_map;
mod heap;
mod paging;
mod phys;
mod stack;
mod virt;
mod vmo;

use core::alloc::Layout;
use core::pin::Pin;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::{Mutex, Once};

use crate::hardware::mmu::MmuError;
use direct_map::DirectMap;
use heap::HeapAllocator;
use phys::FrameAllocator;

pub(crate) use buffer::{MemoryBuffer, UserMemoryError};

pub use heap::{HeapAllocation, HeapArc, HeapBox, HeapStats};
pub(crate) use phys::OwnedFrames;
pub use phys::{
    Frame, FrameAccess, FrameAccessReference, FrameAllocationInfo, FrameAllocationReference,
    FrameOwner, FramePool, FramePurpose, Frames, MAX_MEMORY_REGIONS, MemoryRegion,
    MemoryRegionState, MemoryStats, PhysRange, PoolStats, ReferenceKind, ReservedRangeReference,
    VirtRange,
};
pub use stack::KernelStack;
pub(crate) use virt::UserDeviceMapping;
pub use virt::{
    AddressSpace, DeviceMapping, MappingInfo, MappingOptions, MappingRights, USER_ADDRESS_RANGE,
    allocated_address_spaces,
};
pub use vmo::Vmo;
pub use vmo::Vmo as FrameAllocation;

pub use abi::memory::HUGE_PAGE_SIZE;

pub const HUGE_PAGE_FRAMES: u64 = (HUGE_PAGE_SIZE / crate::hardware::mmu::PAGE_SIZE) as u64;

const NO_ACTIVE_ROOT: u64 = u64::MAX;

static MEMORY_MANAGER: MemoryManager = MemoryManager {
    allocator: Once::new(),
    kernel_space: Once::new(),
    active_root: AtomicU64::new(NO_ACTIVE_ROOT),
    direct_map: DirectMap::new(),
    heap_allocator: HeapAllocator::new(),
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MemoryError {
    AccessConflict,
    AlreadyInitialized,
    AlreadyMapped,
    NotMapped,
    NotInitialized,
    InvalidFrame,
    InvalidRequest,
    InUse,
    NoMemory,
    ReferenceOverflow,
    Unsupported,
    Mmu(MmuError),
}

impl From<MmuError> for MemoryError {
    fn from(error: MmuError) -> Self {
        Self::Mmu(error)
    }
}

/// # Safety
///
/// Local interrupts must be disabled and the physical access window retained during operations and handle drop.
/// After enabling the direct map, the current page table must retain the shared kernel mapping.
/// Before modifying mappings, other processors must stop accessing the affected range and clear their TLB entries.
pub struct MemoryManager {
    allocator: Once<Mutex<FrameAllocator>>,
    kernel_space: Once<AddressSpace>,
    active_root: AtomicU64,
    direct_map: DirectMap,
    heap_allocator: HeapAllocator,
}

impl MemoryManager {
    fn allocator(&self) -> &Mutex<FrameAllocator> {
        self.allocator.get().expect("memory is not initialized")
    }

    /// # Safety
    ///
    /// Other processors must stop using the memory manager during initialization.
    pub fn initialize_direct_map(&self) -> Result<(), MemoryError> {
        let space = self.kernel_space.get().ok_or(MemoryError::NotInitialized)?;
        self.direct_map.initialize(space)
    }

    pub fn direct_map_range(&self) -> Option<VirtRange> {
        self.direct_map.range()
    }

    pub fn initialize_kernel_address_space(&self) -> Result<(), MemoryError> {
        let mut initialized = false;
        self.kernel_space.try_call_once(|| {
            let space = AddressSpace::kernel()?;
            initialized = true;
            Ok::<_, MemoryError>(space)
        })?;
        if initialized {
            Ok(())
        } else {
            Err(MemoryError::AlreadyInitialized)
        }
    }

    pub fn kernel_address_space(&self) -> &AddressSpace {
        self.kernel_space
            .get()
            .expect("kernel address space is not initialized")
    }

    pub(crate) fn active_root(&self) -> Option<Frame> {
        let raw = self.active_root.load(Ordering::Acquire);
        (raw != NO_ACTIVE_ROOT).then(|| Frame::new(raw).expect("unaligned active root"))
    }

    pub(super) fn set_active_root(&self, root: Frame) {
        self.active_root.store(root.address(), Ordering::Release);
    }

    pub fn stats(&self) -> MemoryStats {
        self.allocator().lock().stats()
    }

    pub fn allocate_raw_heap(&self, layout: Layout) -> Result<usize, MemoryError> {
        self.heap_allocator.allocate_raw(layout)
    }

    pub fn deallocate_raw_heap(&self, address: usize, layout: Layout) {
        self.heap_allocator.deallocate_raw(address, layout);
    }

    pub fn allocate_heap(&self, layout: Layout) -> Result<HeapAllocation, MemoryError> {
        self.heap_allocator.allocate(layout)
    }

    pub fn allocate_box<T>(&self, value: T) -> Result<HeapBox<T>, MemoryError> {
        HeapBox::try_new(value).map_err(|_| MemoryError::NoMemory)
    }

    pub fn allocate_arc<T>(&self, value: T) -> Result<HeapArc<T>, MemoryError> {
        HeapArc::try_new(value).map_err(|_| MemoryError::NoMemory)
    }

    pub fn allocate_pinned<T>(&self, value: T) -> Result<Pin<HeapBox<T>>, MemoryError> {
        self.allocate_box(value).map(HeapBox::into_pin)
    }

    pub fn heap_stats(&self) -> HeapStats {
        self.heap_allocator.stats()
    }

    /// Reclaims idle kernel stacks and heap caches, returning the page frames reclaimed.
    pub fn reclaim_heap(&self) -> usize {
        stack::reclaim() + self.heap_allocator.reclaim()
    }

    pub(super) fn allocate_frames(
        &self,
        owner: FrameOwner,
        purpose: FramePurpose,
        frames: u64,
    ) -> Result<OwnedFrames, MemoryError> {
        let head = self.allocator().lock().allocate(owner, purpose, frames)?;
        let allocation = OwnedFrames::new(head);
        self.zero_frames(&allocation)?;
        Ok(allocation)
    }

    pub fn allocate(
        &self,
        owner: FrameOwner,
        purpose: FramePurpose,
        frames: u64,
    ) -> Result<Vmo, MemoryError> {
        Ok(Vmo::from_frames(
            self.allocate_frames(owner, purpose, frames)?,
        ))
    }

    /// Allocates a physically contiguous block of `frames` page frames aligned to `alignment` bytes.
    ///
    /// `frames` and `alignment` must be powers of two, and `alignment` must be a multiple of the
    /// page size. The returned block is aligned to at least its own size, and every page frame is
    /// zeroed before it is returned.
    pub(super) fn allocate_contiguous_frames(
        &self,
        owner: FrameOwner,
        purpose: FramePurpose,
        frames: u64,
        alignment: u64,
    ) -> Result<OwnedFrames, MemoryError> {
        let head = self
            .allocator()
            .lock()
            .allocate_contiguous(owner, purpose, frames, alignment)?;
        let allocation = OwnedFrames::new(head);
        self.zero_frames(&allocation)?;
        Ok(allocation)
    }

    pub fn allocate_contiguous(
        &self,
        owner: FrameOwner,
        purpose: FramePurpose,
        frames: u64,
        alignment: u64,
    ) -> Result<Vmo, MemoryError> {
        Ok(Vmo::from_frames(self.allocate_contiguous_frames(
            owner, purpose, frames, alignment,
        )?))
    }

    pub fn clone_frames(
        &self,
        owner: FrameOwner,
        source: &Vmo,
        source_offset: u64,
        frames: u64,
        alignment: u64,
    ) -> Result<Vmo, MemoryError> {
        if frames == 0
            || source_offset
                .checked_add(frames)
                .is_none_or(|end| end > source.info().frames)
        {
            return Err(MemoryError::InvalidRequest);
        }
        let head = if alignment == 0 {
            self.allocator()
                .lock()
                .allocate(owner, FramePurpose::Data, frames)?
        } else {
            self.allocator().lock().allocate_contiguous(
                owner,
                FramePurpose::Data,
                frames,
                alignment,
            )?
        };
        let destination = OwnedFrames::new(head);
        let mmu = crate::hardware::mmu();
        let src_frames = source
            .frames()
            .skip(source_offset as usize)
            .take(frames as usize);
        let dst_frames = destination.frames();
        for (src_frame, dst_frame) in src_frames.zip(dst_frames) {
            let _reader = source.access(src_frame, ReferenceKind::Temporary, FrameAccess::Read)?;
            if self.direct_map.is_active() {
                let dst_kva = {
                    let alloc = self.allocator().lock();
                    self.direct_map.set_writable(&alloc, dst_frame, true)?;
                    self.direct_map
                        .active_address(dst_frame)
                        .ok_or(MemoryError::InvalidFrame)?
                };
                let src_kva = self
                    .direct_map
                    .active_address(src_frame)
                    .ok_or(MemoryError::InvalidFrame)?;
                mmu.copy_mapped_bytes(src_kva, 0, dst_kva, 0, crate::hardware::mmu::PAGE_SIZE)?;
            } else {
                let mut bytes = [0; crate::hardware::mmu::PAGE_SIZE];
                mmu.read_frame_bytes(src_frame.address(), 0, &mut bytes)?;
                mmu.write_frame_bytes(dst_frame.address(), 0, &bytes)?;
            }
        }
        Ok(Vmo::from_frames(destination))
    }

    fn zero_frames(&self, allocation: &OwnedFrames) -> Result<(), MemoryError> {
        let mmu = crate::hardware::mmu();
        if self.direct_map.is_active() {
            let allocator = self.allocator().lock();
            let mut remaining = allocator.frame_count(allocation.head);
            let mut next = allocation.head;
            while remaining != 0 {
                let (base, length, after) = allocator.frame_run(next);
                let count = length.min(remaining);
                for offset in 0..count {
                    let frame = Frame::new(base + offset * crate::hardware::mmu::PAGE_SIZE as u64)
                        .expect("allocated frame must be valid");
                    self.direct_map.set_writable(&allocator, frame, true)?;
                    let address = self
                        .direct_map
                        .active_address(frame)
                        .expect("direct map must cover allocated frame");
                    mmu.zero_mapped_frame(address)?;
                }
                remaining -= count;
                next = after;
            }
        } else {
            for frame in allocation.frames() {
                mmu.zero_frame(frame.address())?;
            }
        }
        Ok(())
    }

    fn reference(
        &self,
        head: u64,
        kind: ReferenceKind,
    ) -> Result<FrameAllocationReference, MemoryError> {
        self.allocator().lock().reference(head, kind)?;
        Ok(FrameAllocationReference { head, kind })
    }

    fn finish_access(
        &self,
        mut allocator: spin::MutexGuard<'_, FrameAllocator>,
        head: u64,
        frame: Frame,
        kind: ReferenceKind,
        access: FrameAccess,
        release_ref_on_error: bool,
    ) -> Result<FrameAccessReference, MemoryError> {
        let direct_was_writable =
            match self.reserve_access(&mut allocator, head, frame, kind, access) {
                Ok(previous) => previous,
                Err(error) => {
                    if release_ref_on_error {
                        allocator.release_reference(head, kind);
                    }
                    return Err(error);
                }
            };
        if access.executable()
            && let Err(error) = crate::hardware::mmu().synchronize_frame(frame)
        {
            allocator.release_access(frame, kind, access);
            self.restore_direct_access(&allocator, frame, direct_was_writable);
            if release_ref_on_error {
                allocator.release_reference(head, kind);
            }
            return Err(error.into());
        }
        drop(allocator);
        Ok(FrameAccessReference::from_parts(
            FrameAllocationReference { head, kind },
            frame,
            access,
        ))
    }

    pub(super) fn access_allocation(
        &self,
        head: u64,
        frame: Frame,
        kind: ReferenceKind,
        access: FrameAccess,
    ) -> Result<FrameAccessReference, MemoryError> {
        let mut allocator = self.allocator().lock();
        allocator.reference(head, kind)?;
        self.finish_access(allocator, head, frame, kind, access, true)
    }

    pub(super) fn pin_temporary(
        &self,
        frame: Frame,
        access: FrameAccess,
    ) -> Result<FrameAccessReference, MemoryError> {
        let mut allocator = self.allocator().lock();
        let head = allocator.allocation_of(frame)?;
        allocator.reference(head, ReferenceKind::Temporary)?;
        self.finish_access(
            allocator,
            head,
            frame,
            ReferenceKind::Temporary,
            access,
            true,
        )
    }

    pub fn borrow_reserved(&self, range: PhysRange) -> Result<ReservedRangeReference, MemoryError> {
        self.allocator().lock().borrow_reserved(range)?;
        Ok(ReservedRangeReference { range })
    }

    /// # Safety
    ///
    /// Reserved pages must no longer be accessed by code outside the manager or by hardware.
    pub fn reclaim_reserved(&self, range: PhysRange, pool: FramePool) -> Result<(), MemoryError> {
        self.allocator().lock().reclaim_reserved(range, pool)
    }

    fn info(&self, head: u64) -> FrameAllocationInfo {
        self.allocator().lock().info(head)
    }

    fn contains(&self, head: u64, frame: Frame) -> bool {
        self.allocator().lock().allocation_of(frame) == Ok(head)
    }

    fn is_managed(&self, address: u64) -> bool {
        self.allocator().lock().is_managed(address)
    }

    fn reserve_access(
        &self,
        allocator: &mut FrameAllocator,
        head: u64,
        frame: Frame,
        kind: ReferenceKind,
        access: FrameAccess,
    ) -> Result<bool, MemoryError> {
        allocator.reserve_access(head, frame, kind, access)?;
        if access == FrameAccess::Read {
            return Ok(false);
        }
        match self.direct_map.set_writable(
            allocator,
            frame,
            access.writable() || allocator.has_writers(frame),
        ) {
            Ok(previous) => Ok(previous),
            Err(error) => {
                allocator.release_access(frame, kind, access);
                Err(error)
            }
        }
    }

    fn restore_direct_access(&self, allocator: &FrameAllocator, frame: Frame, writable: bool) {
        let writable = allocator.has_writers(frame) || writable && !allocator.has_executors(frame);
        self.direct_map
            .set_writable(allocator, frame, writable)
            .expect("failed to restore direct map permissions");
    }

    fn release_mapping(&self, frame: Frame, access: FrameAccess) -> Result<(), MemoryError> {
        let mut allocator = self.allocator().lock();
        let head = allocator.allocation_of(frame)?;
        allocator.release_access(frame, ReferenceKind::Mapping, access);
        allocator.release_reference(head, ReferenceKind::Mapping);
        Ok(())
    }

    fn release_mapping_range(
        &self,
        start: u64,
        pages: u64,
        access: FrameAccess,
    ) -> Result<(), MemoryError> {
        let mut allocator = self.allocator().lock();
        for index in 0..pages {
            let frame = Frame::new(start + index * crate::hardware::mmu::PAGE_SIZE as u64)
                .ok_or(MemoryError::InvalidFrame)?;
            if allocator.is_managed(frame.address()) {
                let head = allocator.allocation_of(frame)?;
                allocator.release_access(frame, ReferenceKind::Mapping, access);
                allocator.release_reference(head, ReferenceKind::Mapping);
            }
        }
        Ok(())
    }

    fn release_mappings_batch(&self, entries: &[(Frame, FrameAccess)]) -> Result<(), MemoryError> {
        let mut allocator = self.allocator().lock();
        for &(frame, access) in entries {
            if allocator.is_managed(frame.address()) {
                let head = allocator.allocation_of(frame)?;
                allocator.release_access(frame, ReferenceKind::Mapping, access);
                allocator.release_reference(head, ReferenceKind::Mapping);
            }
        }
        Ok(())
    }

    fn frame_run(&self, index: u64) -> (u64, u64, u64) {
        self.allocator().lock().frame_run(index)
    }

    fn frame_count(&self, head: u64) -> u64 {
        self.allocator().lock().frame_count(head)
    }

    fn release_owner(&self, head: u64) {
        self.allocator().lock().release_owner(head);
    }

    fn release_reference(&self, head: u64, kind: ReferenceKind) {
        self.allocator().lock().release_reference(head, kind);
    }

    fn release_reserved_reference(&self, range: PhysRange) {
        self.allocator().lock().release_reserved_reference(range);
    }
}

pub fn manager() -> &'static MemoryManager {
    try_manager().expect("memory is not initialized")
}

pub fn try_manager() -> Option<&'static MemoryManager> {
    MEMORY_MANAGER.allocator.get().map(|_| &MEMORY_MANAGER)
}

/// # Safety
///
/// Local interrupts must be disabled, the physical access window must be available, and the handed-over RAM must no longer be in external use.
pub fn initialize(regions: &[MemoryRegion]) -> Result<(), MemoryError> {
    let mut initialized = false;
    MEMORY_MANAGER
        .allocator
        .try_call_once(|| -> Result<_, MemoryError> {
            let allocator = FrameAllocator::new(regions)?;
            MEMORY_MANAGER.direct_map.set_regions(regions);
            initialized = true;
            Ok(Mutex::new(allocator))
        })?;
    if initialized {
        Ok(())
    } else {
        Err(MemoryError::AlreadyInitialized)
    }
}
