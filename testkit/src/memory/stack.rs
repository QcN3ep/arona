// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Measure kernel stack allocation, mapping, and release.

use kernel::{
    hardware::mmu::PAGE_SIZE,
    memory::{self, KernelStack},
};

use crate::perf::Perf;

pub(super) fn run() {
    let manager = memory::manager();
    manager.reclaim_heap();
    let initial = manager.stats();
    let space = manager.kernel_address_space();
    let stack = KernelStack::new(16).unwrap();
    let range = stack.range();
    let other = KernelStack::new(16).unwrap();
    assert_ne!(range, other.range());
    drop(stack);
    let reused = KernelStack::new(16).unwrap();
    assert_eq!(reused.range(), range);
    assert!(
        !space
            .query(range.start)
            .unwrap()
            .unwrap()
            .mapping
            .unwrap()
            .attributes
            .user_accessible
    );
    assert!(
        space
            .query(range.start - PAGE_SIZE)
            .unwrap()
            .unwrap()
            .mapping
            .is_none()
    );
    drop((other, reused));
    let small = KernelStack::new(4).unwrap();
    let small_range = small.range();
    drop(small);
    assert_eq!(space.query(small_range.start).unwrap(), None);
    assert_eq!(space.query(small_range.start - PAGE_SIZE).unwrap(), None);
    manager.reclaim_heap();
    assert_eq!(space.query(range.start).unwrap(), None);
    assert_eq!(space.query(range.start - PAGE_SIZE).unwrap(), None);
    assert_eq!(manager.stats(), initial);
}

/// Create and release a four-page kernel stack with its guard page per iteration.
pub fn perf_create_drop(perf: &mut Perf) {
    let manager = memory::manager();
    manager.reclaim_heap();
    let initial = manager.stats();
    let stack = KernelStack::new(4).unwrap();
    let range = stack.range();
    assert_eq!(range.end - range.start, 4 * PAGE_SIZE);
    drop(stack);
    let warmed = manager.stats();
    let heap = manager.heap_stats();
    perf.iter(|| KernelStack::new(4).unwrap());
    assert_eq!(manager.stats(), warmed);
    assert_eq!(manager.heap_stats(), heap);
    assert_eq!(
        manager.kernel_address_space().query(range.start).unwrap(),
        None
    );
    assert_eq!(
        manager
            .kernel_address_space()
            .query(range.start - PAGE_SIZE)
            .unwrap(),
        None
    );
    manager.reclaim_heap();
    assert_eq!(manager.stats(), initial);
}

/// Create and release the sixteen-page stack used by native threads.
pub fn perf_thread_stack(perf: &mut Perf) {
    let manager = memory::manager();
    let stack = KernelStack::new(16).unwrap();
    assert_eq!(stack.range().end - stack.range().start, 16 * PAGE_SIZE);
    assert!(
        manager
            .kernel_address_space()
            .query(stack.range().start - PAGE_SIZE)
            .unwrap()
            .is_some_and(|region| region.mapping.is_none())
    );
    drop(stack);
    let warmed = manager.stats();
    perf.iter(|| KernelStack::new(16).unwrap());
    assert_eq!(manager.stats(), warmed);
}
