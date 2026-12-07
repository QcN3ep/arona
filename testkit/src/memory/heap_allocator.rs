// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Check heap allocation and measure cached, growing, mapped, and mixed workloads.

use alloc::boxed::Box;
use core::{alloc::Layout, hint::black_box};

use kernel::memory::{FrameAllocation, FrameOwner, FramePurpose, HeapAllocation};

use super::*;
use crate::perf::Perf;

pub(super) fn run() {
    layouts();
    live_allocations();
    pressure();
    fragmented();
}

/// Allocate and release one object per iteration after warming its slab cache.
pub fn perf_cached(perf: &mut Perf, size: usize) {
    let manager = memory::manager();
    manager.reclaim_heap();
    let initial = manager.stats();
    let heap = manager.heap_stats();
    let layout = Layout::from_size_align(size, 8).unwrap();
    let sample = manager.allocate_heap(layout).unwrap();
    write(&sample, 73);
    assert_eq!(read(&sample), 73);
    drop(sample);
    let warmed = manager.stats();
    let cached = manager.heap_stats();
    perf.iter(|| manager.allocate_heap(layout).unwrap());
    assert_eq!(manager.stats(), warmed);
    assert_eq!(manager.heap_stats(), cached);
    manager.reclaim_heap();
    assert_eq!(manager.stats(), initial);
    assert_eq!(manager.heap_stats(), heap);
}

/// Allocate 128 simultaneous 64-byte objects, release them, and reclaim caches per iteration.
pub fn perf_grow_reclaim(perf: &mut Perf) {
    let manager = memory::manager();
    manager.reclaim_heap();
    let initial = manager.stats();
    let heap = manager.heap_stats();
    let layout = Layout::from_size_align(64, 8).unwrap();
    let mut allocations: [Option<HeapAllocation>; 128] = core::array::from_fn(|_| None);
    perf.iter(|| {
        for slot in &mut allocations {
            *slot = Some(manager.allocate_heap(layout).unwrap());
        }
        black_box(&allocations);
        for slot in &mut allocations {
            drop(slot.take());
        }
        manager.reclaim_heap();
    });
    assert!(allocations.iter().all(Option::is_none));
    assert_eq!(manager.heap_stats(), heap);
    assert_eq!(manager.stats(), initial);
}

/// Allocate and release one page-aligned heap object per iteration.
pub fn perf_large(perf: &mut Perf, size: usize) {
    let manager = memory::manager();
    manager.reclaim_heap();
    let initial = manager.stats();
    let heap = manager.heap_stats();
    let layout = Layout::from_size_align(size, PAGE_SIZE).unwrap();
    let sample = manager.allocate_heap(layout).unwrap();
    assert_eq!(sample.capacity(), size);
    write(&sample, 91);
    assert_eq!(read(&sample), 91);
    drop(sample);
    let warmed = manager.stats();
    let cached = manager.heap_stats();
    perf.iter(|| manager.allocate_heap(layout).unwrap());
    assert_eq!(manager.heap_stats(), cached);
    assert_eq!(manager.stats(), warmed);
    manager.reclaim_heap();
    assert_eq!(manager.heap_stats(), heap);
    assert_eq!(manager.stats(), initial);
}

/// Allocate 48 objects cycling through 16, 64, 256, 2048, 4096, and 16384 bytes.
/// Replace every third object, then release everything and reclaim caches per iteration.
pub fn perf_mixed(perf: &mut Perf) {
    let manager = memory::manager();
    manager.reclaim_heap();
    let initial = manager.stats();
    let heap = manager.heap_stats();
    let layouts =
        [16, 64, 256, 2048, 4096, 16384].map(|size| Layout::from_size_align(size, 8).unwrap());
    let mut allocations: [Option<HeapAllocation>; 48] = core::array::from_fn(|_| None);
    perf.iter(|| {
        for (index, slot) in allocations.iter_mut().enumerate() {
            *slot = Some(
                manager
                    .allocate_heap(layouts[index % layouts.len()])
                    .unwrap(),
            );
        }
        black_box(&allocations);
        for index in (0..allocations.len()).step_by(3) {
            drop(allocations[index].take());
        }
        for index in (0..allocations.len()).step_by(3) {
            allocations[index] = Some(
                manager
                    .allocate_heap(layouts[(index + 1) % layouts.len()])
                    .unwrap(),
            );
        }
        black_box(&allocations);
        for slot in &mut allocations {
            drop(slot.take());
        }
        manager.reclaim_heap();
    });
    assert!(allocations.iter().all(Option::is_none));
    assert_eq!(manager.heap_stats(), heap);
    assert_eq!(manager.stats(), initial);
}

/// Allocate, initialize, and release one global Box per iteration after warming its allocator path.
pub fn perf_box<const SIZE: usize>(perf: &mut Perf) {
    let manager = memory::manager();
    manager.reclaim_heap();
    let initial = manager.stats();
    let heap = manager.heap_stats();
    let sample = black_box(Box::new([black_box(0xa5u8); SIZE]));
    assert!(sample.iter().all(|&value| value == 0xa5));
    drop(sample);
    let warmed = manager.stats();
    let cached = manager.heap_stats();
    perf.iter(|| Box::new([black_box(0xa5u8); SIZE]));
    assert_eq!(manager.stats(), warmed);
    assert_eq!(manager.heap_stats(), cached);
    manager.reclaim_heap();
    assert_eq!(manager.stats(), initial);
    assert_eq!(manager.heap_stats(), heap);
}

fn layouts() {
    let manager = memory::manager();
    manager.reclaim_heap();
    let initial = manager.stats();
    let heap = manager.heap_stats();
    for (size, alignment) in [
        (0, 16 * PAGE_SIZE),
        (8, 8),
        (24, 16),
        (2048, 2048),
        (2049, 8),
        (PAGE_SIZE - 1, PAGE_SIZE),
        (PAGE_SIZE, PAGE_SIZE),
        (PAGE_SIZE + 1, 8),
        (PAGE_SIZE + 17, 4 * PAGE_SIZE),
        (8, 16 * PAGE_SIZE),
    ] {
        let layout = Layout::from_size_align(size, alignment).unwrap();
        let allocation = manager.allocate_heap(layout).unwrap();
        assert!(allocation.address().is_multiple_of(alignment));
        assert_eq!(allocation.layout(), layout);
        assert!(allocation.capacity() >= size);
        if size != 0 {
            let stats = manager.heap_stats();
            assert_eq!(stats.allocations, heap.allocations + 1);
            assert_eq!(stats.requested_bytes, heap.requested_bytes + size);
            assert_eq!(
                stats.allocated_bytes,
                heap.allocated_bytes + allocation.capacity()
            );
            for offset in (0..size.saturating_sub(7)).step_by(PAGE_SIZE) {
                let address = allocation.address() + offset;
                let page = address & !(PAGE_SIZE - 1);
                let word = address % PAGE_SIZE / size_of::<u64>();
                hardware::memory()
                    .write_mapped_frame(page, word, &[offset as u64 + 1])
                    .unwrap();
                let mut value = [0];
                hardware::memory()
                    .read_mapped_frame(page, word, &mut value)
                    .unwrap();
                assert_eq!(value, [offset as u64 + 1]);
            }
        }
        drop(allocation);
        manager.reclaim_heap();
        assert_eq!(manager.heap_stats(), heap);
        assert_eq!(manager.stats(), initial);
    }
}

fn live_allocations() {
    let manager = memory::manager();
    let initial = manager.stats();
    let heap = manager.heap_stats();
    let mut allocations: [Option<HeapAllocation>; 64] = core::array::from_fn(|index| {
        let alignment = 16 << (index % 9);
        let layout = Layout::from_size_align(alignment - 3, alignment).unwrap();
        let allocation = manager.allocate_heap(layout).unwrap();
        assert!(allocation.address().is_multiple_of(alignment));
        assert!(allocation.capacity() >= layout.size());
        write(&allocation, index as u64);
        Some(allocation)
    });
    for index in (0..allocations.len()).step_by(3) {
        let allocation = allocations[index].take().unwrap();
        let layout = allocation.layout();
        drop(allocation);
        let replacement = manager.allocate_heap(layout).unwrap();
        write(&replacement, index as u64);
        allocations[index] = Some(replacement);
    }
    manager.reclaim_heap();
    for (index, allocation) in allocations.iter().enumerate() {
        let allocation = allocation.as_ref().unwrap();
        assert_eq!(read(allocation), index as u64);
        for other in &allocations[..index] {
            let other = other.as_ref().unwrap();
            assert!(
                allocation.address() + allocation.capacity() <= other.address()
                    || other.address() + other.capacity() <= allocation.address()
            );
        }
    }
    assert_eq!(manager.stats().user, initial.user);
    drop(allocations);
    manager.reclaim_heap();
    assert_eq!(manager.heap_stats(), heap);
    assert_eq!(manager.stats(), initial);
}

fn pressure() {
    let manager = memory::manager();
    let initial = manager.stats();
    let heap = manager.heap_stats();
    let live = manager.allocate_heap(Layout::new::<u64>()).unwrap();
    write(&live, 73);
    let held = manager
        .allocate(
            FrameOwner::Kernel,
            FramePurpose::Data,
            manager.stats().kernel.free_frames + manager.stats().user.free_frames,
        )
        .unwrap();
    let before = manager.heap_stats();
    let held_memory = manager.stats();
    let layout = Layout::from_size_align(8 * PAGE_SIZE, PAGE_SIZE).unwrap();
    assert!(matches!(
        manager.allocate_heap(layout),
        Err(MemoryError::NoMemory)
    ));
    assert_eq!(manager.heap_stats(), before);
    assert_eq!(read(&live), 73);
    assert_eq!(manager.stats(), held_memory);
    drop(held);
    let recovered = manager.allocate_heap(layout).unwrap();
    write(&recovered, 91);
    assert_eq!(read(&recovered), 91);
    assert_eq!(read(&live), 73);
    drop((recovered, live));
    manager.reclaim_heap();
    assert_eq!(manager.heap_stats(), heap);
    assert_eq!(manager.stats(), initial);
}

fn fragmented() {
    let manager = memory::manager();
    manager.reclaim_heap();
    let initial = manager.stats();
    let heap = manager.heap_stats();
    let held = manager
        .allocate(
            FrameOwner::Kernel,
            FramePurpose::Data,
            initial.kernel.free_frames - 64,
        )
        .unwrap();
    let mut background: [Option<FrameAllocation>; 64] = core::array::from_fn(|_| {
        Some(
            manager
                .allocate(FrameOwner::Kernel, FramePurpose::Data, 1)
                .unwrap(),
        )
    });
    background.sort_unstable_by_key(|allocation| first_frame(allocation.as_ref().unwrap()));
    for index in (0..background.len()).step_by(2) {
        background[index] = None;
    }
    let allocation = manager
        .allocate_heap(Layout::from_size_align(4 * PAGE_SIZE, PAGE_SIZE).unwrap())
        .unwrap();
    for index in 0..4 {
        hardware::memory()
            .write_mapped_frame(
                allocation.address() + index * PAGE_SIZE,
                0,
                &[index as u64 + 1],
            )
            .unwrap();
    }
    for index in 0..4 {
        let mut value = [0];
        hardware::memory()
            .read_mapped_frame(allocation.address() + index * PAGE_SIZE, 0, &mut value)
            .unwrap();
        assert_eq!(value, [index as u64 + 1]);
    }
    drop((allocation, background, held));
    manager.reclaim_heap();
    assert_eq!(manager.heap_stats(), heap);
    assert_eq!(manager.stats(), initial);
}

fn write(allocation: &HeapAllocation, value: u64) {
    let page = allocation.address() & !(PAGE_SIZE - 1);
    let offset = allocation.address() % PAGE_SIZE / size_of::<u64>();
    hardware::memory()
        .write_mapped_frame(page, offset, &[value])
        .unwrap();
}

fn read(allocation: &HeapAllocation) -> u64 {
    let page = allocation.address() & !(PAGE_SIZE - 1);
    let offset = allocation.address() % PAGE_SIZE / size_of::<u64>();
    let mut words = [0];
    hardware::memory()
        .read_mapped_frame(page, offset, &mut words)
        .unwrap();
    words[0]
}
