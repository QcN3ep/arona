// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Route Rust global allocation requests to the kernel heap.

use core::alloc::{GlobalAlloc, Layout};
use core::ptr;

use kernel::memory;

#[global_allocator]
static ALLOCATOR: KernelAllocator = KernelAllocator;

struct KernelAllocator;

// SAFETY: The allocator returns exclusive storage satisfying the requested size and alignment and releases it only in `dealloc`.
unsafe impl GlobalAlloc for KernelAllocator {
    /// # Safety
    ///
    /// The MemoryManager execution environment requirements must be met during the call.
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let Some(manager) = memory::try_manager() else {
            return ptr::null_mut();
        };
        let Ok(address) = manager.allocate_raw_heap(layout) else {
            return ptr::null_mut();
        };
        address as *mut u8
    }

    /// # Safety
    ///
    /// The GlobalAlloc deallocation contract and the MemoryManager execution environment requirements must be met.
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        memory::manager().deallocate_raw_heap(pointer as usize, layout);
    }
}
