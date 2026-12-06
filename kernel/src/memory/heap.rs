// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Kernel heap allocation, usage accounting, and free cache reclamation.

use core::alloc::Layout;
use spin::Mutex;

pub use allocator_api2::boxed::Box as HeapBox;
pub use triomphe::Arc as HeapArc;

use super::{
    Frame, FrameAccess, FrameOwner, FramePurpose, MappingOptions, MemoryError, OwnedFrames,
    ReferenceKind, manager, virt::OwnedMapping,
};
use crate::hardware::mmu::{PAGE_SIZE, PagePermissions};

const NIL: u64 = u64::MAX;
const MIN_SIZE: usize = 16;
const CLASSES: usize = 9;
const BITMAP_WORDS: usize = PAGE_SIZE / MIN_SIZE / u64::BITS as usize;
const HEADER_WORDS: usize = 4;
const SLOT_WORDS: usize = 3 + BITMAP_WORDS;
const RECORD_WORDS: usize = SLOT_WORDS + 4;
const RECORDS: usize = (PAGE_SIZE / size_of::<u64>() - HEADER_WORDS) / RECORD_WORDS;
const FULL: u64 = (1 << RECORDS) - 1;

pub(super) struct HeapAllocator {
    state: Mutex<HeapAllocatorState>,
}

struct HeapAllocatorState {
    slabs: SlabAllocator,
    allocations: usize,
    requested_bytes: usize,
    allocated_bytes: usize,
    mapped_frames: usize,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HeapStats {
    pub allocations: usize,
    pub requested_bytes: usize,
    pub allocated_bytes: usize,
    pub backing_frames: usize,
    pub metadata_frames: usize,
    pub cached_frames: usize,
}

/// Exclusive heap storage, released on drop.
#[must_use]
pub struct HeapAllocation {
    layout: Layout,
    address: usize,
    storage: HeapStorage,
}

enum HeapStorage {
    Empty,
    Slab(u64),
    Mapped(u64),
    Direct(u64),
}

struct SlabAllocator {
    partial: [u64; CLASSES],
    empty: [u64; CLASSES],
    cached_slots: [Option<(u64, SlabSlots)>; CLASSES],
    page_cache: [(usize, u8, u64); 512],
    free_records: u64,
    frames: usize,
    metadata_frames: usize,
}

struct SlabAllocation {
    address: usize,
    record: u64,
}

struct Slab {
    backing: u64,
    frame: Frame,
    previous: u64,
    next: u64,
    slots: SlabSlots,
}

#[derive(Clone, Copy)]
struct SlabSlots {
    address: usize,
    class: usize,
    used: usize,
    bitmap: [u64; BITMAP_WORDS],
}

struct SlabMetadata {
    backing: u64,
    previous: u64,
    next: u64,
    occupied: u64,
}

impl HeapAllocator {
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(HeapAllocatorState {
                slabs: SlabAllocator::new(),
                allocations: 0,
                requested_bytes: 0,
                allocated_bytes: 0,
                mapped_frames: 0,
            }),
        }
    }

    pub fn allocate(&self, layout: Layout) -> Result<HeapAllocation, MemoryError> {
        if layout.size() == 0 {
            return Ok(HeapAllocation {
                layout,
                address: layout.align(),
                storage: HeapStorage::Empty,
            });
        }
        if !manager().direct_map.is_active() {
            return Err(MemoryError::NotInitialized);
        }
        let mut state = self.state.lock();
        let (address, storage) = match state.allocate(layout) {
            Err(MemoryError::NoMemory) if state.slabs.reclaim() != 0 => state.allocate(layout)?,
            result => result?,
        };
        let allocation = HeapAllocation {
            layout,
            address,
            storage,
        };
        state.allocations += 1;
        state.requested_bytes += layout.size();
        state.allocated_bytes += allocation.capacity();
        Ok(allocation)
    }

    pub fn allocate_raw(&self, layout: Layout) -> Result<usize, MemoryError> {
        self.allocate(layout).map(|a| {
            let addr = a.address;
            core::mem::forget(a);
            addr
        })
    }

    pub fn deallocate_raw(&self, address: usize, layout: Layout) {
        if layout.size() == 0 {
            return;
        }
        let capacity = if let Some(class) = size_class(layout) {
            let page_addr = address & !(PAGE_SIZE - 1);
            let cache_idx = cache_index(page_addr);
            let mut state = self.state.lock();
            let record = if state.slabs.page_cache[cache_idx].0 == page_addr
                && state.slabs.page_cache[cache_idx].2 != NIL
            {
                state.slabs.page_cache[cache_idx].2
            } else {
                drop(state);
                let frame = manager()
                    .direct_map
                    .frame_for_address(page_addr)
                    .expect("invalid slab address");
                let tag = manager().allocator().lock().heap_tag(frame);
                state = self.state.lock();
                state.slabs.page_cache[cache_idx] = (page_addr, class as u8, tag);
                tag
            };
            state.release_storage(
                address,
                layout.size(),
                class_size(class),
                ReleaseStorage::Slab(class, record),
            );
            return;
        } else {
            layout.size().next_multiple_of(PAGE_SIZE)
        };
        let storage = if let Some(frame) = manager().direct_map.frame_for_address(address) {
            let head = manager()
                .allocator()
                .lock()
                .allocation_head(frame)
                .expect("missing direct heap backing");
            ReleaseStorage::Direct(head)
        } else {
            ReleaseStorage::Mapped(None)
        };
        self.state
            .lock()
            .release_storage(address, layout.size(), capacity, storage);
    }

    pub fn stats(&self) -> HeapStats {
        let state = self.state.lock();
        HeapStats {
            allocations: state.allocations,
            requested_bytes: state.requested_bytes,
            allocated_bytes: state.allocated_bytes,
            backing_frames: state.slabs.frames + state.mapped_frames,
            metadata_frames: state.slabs.metadata_frames,
            cached_frames: state
                .slabs
                .empty
                .iter()
                .filter(|&&record| record != NIL)
                .count(),
        }
    }

    pub fn reclaim(&self) -> usize {
        self.state.lock().slabs.reclaim()
    }

    fn release(&self, allocation: &HeapAllocation) {
        let storage = match &allocation.storage {
            HeapStorage::Empty => return,
            HeapStorage::Slab(record) => {
                ReleaseStorage::Slab(size_class(allocation.layout).unwrap(), *record)
            }
            HeapStorage::Direct(head) => ReleaseStorage::Direct(*head),
            HeapStorage::Mapped(generation) => ReleaseStorage::Mapped(Some(*generation)),
        };
        self.state.lock().release_storage(
            allocation.address,
            allocation.layout.size(),
            allocation.capacity(),
            storage,
        );
    }
}

enum ReleaseStorage {
    Slab(usize, u64),
    Direct(u64),
    Mapped(Option<u64>),
}

impl HeapAllocatorState {
    fn release_storage(
        &mut self,
        address: usize,
        requested: usize,
        capacity: usize,
        storage: ReleaseStorage,
    ) {
        match storage {
            ReleaseStorage::Slab(class, record) => {
                self.slabs.release_in_class(class, address, record);
            }
            ReleaseStorage::Direct(head) => {
                release_direct_backing(head);
                self.mapped_frames -= capacity / PAGE_SIZE;
            }
            ReleaseStorage::Mapped(generation) => {
                let range = super::VirtRange {
                    start: address,
                    end: address + capacity,
                };
                match generation {
                    Some(generation) => manager()
                        .kernel_address_space()
                        .unmap_owned(&OwnedMapping { range, generation }),
                    None => manager().kernel_address_space().unmap_owned_range(range),
                }
                .expect("failed to unmap heap allocation");
                self.mapped_frames -= capacity / PAGE_SIZE;
            }
        }
        self.allocations -= 1;
        self.requested_bytes -= requested;
        self.allocated_bytes -= capacity;
    }
    fn allocate(&mut self, layout: Layout) -> Result<(usize, HeapStorage), MemoryError> {
        if let Some(class) = size_class(layout) {
            return self
                .slabs
                .allocate(class)
                .map(|slab| (slab.address, HeapStorage::Slab(slab.record)));
        }
        let length = layout
            .size()
            .checked_add(PAGE_SIZE - 1)
            .map(|size| size & !(PAGE_SIZE - 1))
            .ok_or(MemoryError::NoMemory)?;
        let frames = length / PAGE_SIZE;
        let backing =
            manager().allocate_frames(FrameOwner::Kernel, FramePurpose::Data, frames as u64)?;
        let mut start = u64::MAX;
        let mut end = 0;
        for frame in backing.frames() {
            start = start.min(frame.address());
            end = end.max(frame.address() + PAGE_SIZE as u64);
        }
        let address = manager()
            .direct_map
            .active_address(Frame::new(start).unwrap())
            .unwrap();
        // The allocation chain may visit a physically contiguous interval in either order.
        let contiguous = end - start == length as u64 && address.is_multiple_of(layout.align());
        if contiguous {
            let mut allocator = manager().allocator().lock();
            for index in 0..frames {
                let frame = Frame::new(start + (index * PAGE_SIZE) as u64).unwrap();
                // Allocation zeroing made these unpublished pages writable in the direct map.
                if let Err(error) = allocator.reserve_access(
                    backing.head,
                    frame,
                    ReferenceKind::Temporary,
                    FrameAccess::Write,
                ) {
                    for previous in 0..index {
                        allocator.release_access(
                            Frame::new(start + (previous * PAGE_SIZE) as u64).unwrap(),
                            ReferenceKind::Temporary,
                            FrameAccess::Write,
                        );
                    }
                    return Err(error);
                }
            }
            self.mapped_frames += frames;
            let head = backing.head;
            core::mem::forget(backing);
            return Ok((address, HeapStorage::Direct(head)));
        }
        let mapping = manager().kernel_address_space().map_owned(
            &backing,
            0..frames as u64,
            MappingOptions {
                alignment: layout.align().max(PAGE_SIZE),
                ..MappingOptions::new(PagePermissions::ReadWrite)
            },
        )?;
        self.mapped_frames += frames;
        Ok((mapping.range.start, HeapStorage::Mapped(mapping.generation)))
    }
}

impl HeapAllocation {
    pub fn address(&self) -> usize {
        self.address
    }

    pub fn layout(&self) -> Layout {
        self.layout
    }

    pub fn capacity(&self) -> usize {
        match &self.storage {
            HeapStorage::Empty => 0,
            HeapStorage::Slab(_) => class_size(size_class(self.layout).unwrap()),
            HeapStorage::Direct(_) | HeapStorage::Mapped(_) => {
                self.layout.size().next_multiple_of(PAGE_SIZE)
            }
        }
    }
}

impl Drop for HeapAllocation {
    fn drop(&mut self) {
        manager().heap_allocator.release(self);
    }
}

impl SlabAllocator {
    const fn new() -> Self {
        Self {
            partial: [NIL; CLASSES],
            empty: [NIL; CLASSES],
            cached_slots: [None; CLASSES],
            page_cache: [(0, 0, NIL); 512],
            free_records: NIL,
            frames: 0,
            metadata_frames: 0,
        }
    }

    fn allocate(&mut self, class: usize) -> Result<SlabAllocation, MemoryError> {
        let record = if self.partial[class] == NIL {
            self.create(class)?
        } else {
            self.partial[class]
        };
        let mut slab = self.slots(class, record);
        let word = slab
            .bitmap
            .iter()
            .position(|word| *word != u64::MAX)
            .unwrap();
        let bit = slab.bitmap[word].trailing_ones() as usize;
        let slot = word * u64::BITS as usize + bit;
        slab.bitmap[word] |= 1 << bit;
        slab.used += 1;
        let address = slab.address + slot * class_size(class);
        self.cached_slots[class] = Some((record, slab));
        if self.empty[class] == record {
            self.empty[class] = NIL;
        }
        if slab.used == PAGE_SIZE / class_size(class) {
            self.unlink_partial(class, record);
        }
        Ok(SlabAllocation { address, record })
    }

    fn create(&mut self, class: usize) -> Result<u64, MemoryError> {
        let backing = manager().allocate_frames(FrameOwner::Kernel, FramePurpose::Data, 1)?;
        let frame = backing.frames().next().unwrap();
        let access = backing.access(frame, ReferenceKind::Temporary, FrameAccess::Write)?;
        let address = access
            .virtual_address()
            .ok_or(MemoryError::NotInitialized)?;
        let record = self.allocate_record()?;
        let slots = PAGE_SIZE / class_size(class);
        let bitmap = core::array::from_fn(|word| {
            let free = slots.saturating_sub(word * u64::BITS as usize).min(64);
            u64::MAX.checked_shl(free as u32).unwrap_or(0)
        });
        Slab {
            backing: backing.head,
            frame,
            previous: NIL,
            next: NIL,
            slots: SlabSlots {
                address,
                class,
                used: 0,
                bitmap,
            },
        }
        .write(record);
        // The record retains the page owner and one write reference until the slab is released.
        core::mem::forget((backing, access));
        self.frames += 1;
        manager().allocator().lock().set_heap_tag(frame, record);
        self.page_cache[cache_index(address)] = (address, class as u8, record);
        self.link_partial(class, record);
        Ok(record)
    }

    fn release_in_class(&mut self, class: usize, address: usize, record: u64) {
        let mut slab = self.slots(class, record);
        let size = class_size(class);
        let slot = (address - slab.address) / size;
        let was_full = slab.used == PAGE_SIZE / size;
        slab.bitmap[slot / 64] &= !(1 << (slot % 64));
        slab.used -= 1;
        self.cached_slots[class] = Some((record, slab));
        if was_full {
            self.link_partial(class, record);
        }
        if slab.used == 0 {
            if self.empty[class] == NIL {
                self.empty[class] = record;
            } else {
                self.release_slab(record);
            }
        }
    }

    fn reclaim(&mut self) -> usize {
        let before = self.frames + self.metadata_frames;
        for class in 0..CLASSES {
            if self.empty[class] != NIL {
                self.release_slab(self.empty[class]);
            }
        }
        before - self.frames - self.metadata_frames
    }

    fn slots(&mut self, class: usize, record: u64) -> SlabSlots {
        if let Some((cached, slots)) = self.cached_slots[class].take() {
            if cached == record {
                return slots;
            }
            slots.write_usage(cached);
        }
        SlabSlots::read(record)
    }

    fn flush_class(&mut self, class: usize) {
        if let Some((record, slots)) = self.cached_slots[class].take() {
            slots.write_usage(record);
        }
    }

    fn release_slab(&mut self, record: u64) {
        let slab = Slab::read(record);
        let class = slab.slots.class;
        if self.cached_slots[class].is_some_and(|(cached, _)| cached == record) {
            self.cached_slots[class] = None;
        }
        self.unlink_partial(class, record);
        if self.empty[class] == record {
            self.empty[class] = NIL;
        }
        if self.page_cache[cache_index(slab.slots.address)].0 == slab.slots.address {
            self.page_cache[cache_index(slab.slots.address)] = (0, 0, NIL);
        }
        {
            let mut allocator = manager().allocator().lock();
            allocator.release_access(slab.frame, ReferenceKind::Temporary, FrameAccess::Write);
            allocator.release_reference(slab.backing, ReferenceKind::Temporary);
            allocator.release_owner(slab.backing);
        }
        self.frames -= 1;
        self.release_record(record);
    }

    fn link_partial(&mut self, class: usize, record: u64) {
        self.flush_class(class);
        let mut slab = Slab::read(record);
        slab.previous = NIL;
        slab.next = self.partial[class];
        if slab.next != NIL {
            let mut next = Slab::read(slab.next);
            next.previous = record;
            next.write(slab.next);
        }
        self.partial[class] = record;
        slab.write(record);
    }

    fn unlink_partial(&mut self, class: usize, record: u64) {
        self.flush_class(class);
        let mut slab = Slab::read(record);
        if slab.previous == NIL {
            self.partial[class] = slab.next;
        } else {
            let mut previous = Slab::read(slab.previous);
            previous.next = slab.next;
            previous.write(slab.previous);
        }
        if slab.next != NIL {
            let mut next = Slab::read(slab.next);
            next.previous = slab.previous;
            next.write(slab.next);
        }
        slab.previous = NIL;
        slab.next = NIL;
        slab.write(record);
    }

    fn allocate_record(&mut self) -> Result<u64, MemoryError> {
        if self.free_records == NIL {
            let backing = manager().allocate_frames(FrameOwner::Kernel, FramePurpose::Data, 1)?;
            let frame = backing.frames().next().unwrap();
            {
                let allocator = manager().allocator().lock();
                // Reclaimed boot pages and former executable pages may still be read-only in the direct map.
                manager().direct_map.set_writable(&allocator, frame, true)?;
            }
            let frame = frame.address();
            SlabMetadata {
                backing: backing.head,
                previous: NIL,
                next: NIL,
                occupied: 0,
            }
            .write(frame);
            core::mem::forget(backing);
            self.free_records = frame;
            self.metadata_frames += 1;
        }
        let page = self.free_records;
        let mut header = SlabMetadata::read(page);
        let slot = ((!header.occupied) & FULL).trailing_zeros() as usize;
        header.occupied |= 1 << slot;
        header.write(page);
        if header.occupied == FULL {
            self.unlink_free_metadata(page);
        }
        Ok(page + ((HEADER_WORDS + slot * RECORD_WORDS) * size_of::<u64>()) as u64)
    }

    fn release_record(&mut self, record: u64) {
        let page = record & !(PAGE_SIZE as u64 - 1);
        let slot = (record as usize % PAGE_SIZE / size_of::<u64>() - HEADER_WORDS) / RECORD_WORDS;
        let mut header = SlabMetadata::read(page);
        let was_full = header.occupied == FULL;
        header.occupied &= !(1 << slot);
        header.write(page);
        if was_full {
            header.previous = NIL;
            header.next = self.free_records;
            if self.free_records != NIL {
                let mut next = SlabMetadata::read(self.free_records);
                next.previous = page;
                next.write(self.free_records);
            }
            self.free_records = page;
            header.write(page);
        }
        if header.occupied == 0 {
            self.unlink_free_metadata(page);
            drop(OwnedFrames::new(header.backing));
            self.metadata_frames -= 1;
        }
    }

    fn unlink_free_metadata(&mut self, page: u64) {
        let mut header = SlabMetadata::read(page);
        if header.previous == NIL {
            self.free_records = header.next;
        } else {
            let mut previous = SlabMetadata::read(header.previous);
            previous.next = header.next;
            previous.write(header.previous);
        }
        if header.next != NIL {
            let mut next = SlabMetadata::read(header.next);
            next.previous = header.previous;
            next.write(header.next);
        }
        header.previous = NIL;
        header.next = NIL;
        header.write(page);
    }
}

impl SlabSlots {
    fn from_words(words: &[u64]) -> Self {
        Self {
            address: words[0] as usize,
            class: words[1] as usize,
            used: words[2] as usize,
            bitmap: words[3..SLOT_WORDS].try_into().unwrap(),
        }
    }

    fn read(address: u64) -> Self {
        Self::from_words(&read::<SLOT_WORDS>(address))
    }

    fn write_usage(&self, address: u64) {
        let mut words = [0; 1 + BITMAP_WORDS];
        words[0] = self.used as u64;
        words[1..].copy_from_slice(&self.bitmap);
        write(address + 2 * size_of::<u64>() as u64, &words);
    }
}

impl Slab {
    fn read(address: u64) -> Self {
        let words = read::<RECORD_WORDS>(address);
        Self {
            slots: SlabSlots::from_words(&words),
            backing: words[SLOT_WORDS],
            frame: Frame::new(words[SLOT_WORDS + 1]).unwrap(),
            previous: words[SLOT_WORDS + 2],
            next: words[SLOT_WORDS + 3],
        }
    }

    fn write(&self, address: u64) {
        let mut words = [0; RECORD_WORDS];
        words[..3].copy_from_slice(&[
            self.slots.address as u64,
            self.slots.class as u64,
            self.slots.used as u64,
        ]);
        words[3..SLOT_WORDS].copy_from_slice(&self.slots.bitmap);
        words[SLOT_WORDS..].copy_from_slice(&[
            self.backing,
            self.frame.address(),
            self.previous,
            self.next,
        ]);
        write(address, &words);
    }
}

impl SlabMetadata {
    fn read(address: u64) -> Self {
        let words = read::<HEADER_WORDS>(address);
        Self {
            backing: words[0],
            previous: words[1],
            next: words[2],
            occupied: words[3],
        }
    }

    fn write(&self, address: u64) {
        write(
            address,
            &[self.backing, self.previous, self.next, self.occupied],
        );
    }
}

#[inline(always)]
fn read<const N: usize>(address: u64) -> [u64; N] {
    let base = address & !(PAGE_SIZE as u64 - 1);
    let offset = address as usize % PAGE_SIZE / size_of::<u64>();
    let mut words = [0; N];
    super::phys::metadata::read(base, offset, &mut words).expect("failed to read slab metadata");
    words
}

#[inline(always)]
fn write(address: u64, words: &[u64]) {
    let base = address & !(PAGE_SIZE as u64 - 1);
    let offset = address as usize % PAGE_SIZE / size_of::<u64>();
    super::phys::metadata::write(base, offset, words).expect("failed to write slab metadata");
}

fn size_class(layout: Layout) -> Option<usize> {
    let size = layout.size().max(layout.align()).max(MIN_SIZE);
    let class = size.checked_next_power_of_two()?.trailing_zeros() as usize
        - MIN_SIZE.trailing_zeros() as usize;
    (class < CLASSES).then_some(class)
}

const fn class_size(class: usize) -> usize {
    MIN_SIZE << class
}

#[inline(always)]
const fn cache_index(page_addr: usize) -> usize {
    (((page_addr >> 12) as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) as usize) & 511
}

fn release_direct_backing(head: u64) {
    let backing = OwnedFrames::new(head);
    for frame in backing.frames() {
        manager().allocator().lock().release_access(
            frame,
            ReferenceKind::Temporary,
            FrameAccess::Write,
        );
    }
    drop(backing);
}
