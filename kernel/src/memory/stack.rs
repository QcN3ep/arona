// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Kernel stack with an unmapped guard page.

use super::{FrameOwner, FramePurpose, MemoryError, VirtRange, manager, virt::OwnedMapping};
use arrayvec::ArrayVec;
use spin::Mutex;

const THREAD_STACK_FRAMES: u64 = 16;
const CACHE_CAPACITY: usize = 24;
static CACHE: Mutex<ArrayVec<StackMapping, CACHE_CAPACITY>> = Mutex::new(ArrayVec::new_const());

#[must_use]
pub struct KernelStack {
    mapping: Option<StackMapping>,
}

struct StackMapping {
    guard: VirtRange,
    mapping: OwnedMapping,
}

impl KernelStack {
    pub fn new(frames: u64) -> Result<Self, MemoryError> {
        if frames == THREAD_STACK_FRAMES
            && let Some(mapping) = CACHE.lock().pop()
        {
            return Ok(Self {
                mapping: Some(mapping),
            });
        }
        let backing = manager().allocate_frames(FrameOwner::Kernel, FramePurpose::Stack, frames)?;
        let (guard, mapping) = manager().kernel_address_space().map_stack(&backing)?;
        Ok(Self {
            mapping: Some(StackMapping { guard, mapping }),
        })
    }

    pub fn range(&self) -> VirtRange {
        self.mapping.as_ref().unwrap().mapping.range
    }
}

impl Drop for KernelStack {
    fn drop(&mut self) {
        let mapping = self.mapping.take().unwrap();
        // ThreadResources releases stacks only after switching to the dispatcher.
        // Cached mappings remain privileged and retain their unmapped guard page.
        if mapping.mapping.range.end - mapping.mapping.range.start
            == THREAD_STACK_FRAMES as usize * crate::hardware::mmu::PAGE_SIZE
        {
            let mut cache = CACHE.lock();
            if !cache.is_full() {
                cache.push(mapping);
                return;
            }
        }
        release(mapping);
    }
}

fn release(mapping: StackMapping) {
    manager()
        .kernel_address_space()
        .unmap_stack(mapping.guard, &mapping.mapping)
        .expect("failed to unmap kernel stack");
}

pub(super) fn reclaim() -> usize {
    // Release the cache lock before unmapping: mapping storage can itself free heap slabs.
    let cached = core::mem::replace(&mut *CACHE.lock(), ArrayVec::new_const());
    if cached.is_empty() {
        return 0;
    }
    let before = manager().stats().kernel.free_frames;
    for mapping in cached {
        release(mapping);
    }
    (manager().stats().kernel.free_frames - before) as usize
}
