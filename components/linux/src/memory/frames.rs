// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Reference-counted frame slices and materialized native mapping spans.

use alloc::{rc::Rc, vec::Vec};
use core::{cell::RefCell, ops::Range};
use runtime::{FrameAllocation, Handle, Rights, memory::Permissions};

use crate::elf::PAGE_SIZE;

pub(crate) const FRAME_RIGHTS: Rights =
    Rights::READ_WRITE.union(Rights::MAP).union(Rights::EXECUTE);

struct Backing {
    handle: Rc<Handle<FrameAllocation>>,
    base: u64,
    refs: RefCell<Vec<u32>>,
    external: bool,
}

/// Reference-counted subrange of a [`FrameAllocation`] tracking per-page CoW sharing.
pub(crate) struct SpanFrames {
    backing: Rc<Backing>,
    offset: u64,
    count: u64,
}

impl SpanFrames {
    pub fn new(handle: Rc<Handle<FrameAllocation>>, offset: u64, count: u64) -> Self {
        Self::with_backing(handle, offset, count, false)
    }

    /// Retains file cache frames whose owners are outside this address space.
    pub fn external(handle: Rc<Handle<FrameAllocation>>, offset: u64, count: u64) -> Self {
        Self::with_backing(handle, offset, count, true)
    }

    fn with_backing(
        handle: Rc<Handle<FrameAllocation>>,
        offset: u64,
        count: u64,
        external: bool,
    ) -> Self {
        Self {
            backing: Rc::new(Backing {
                handle,
                base: offset,
                refs: RefCell::new(alloc::vec![1; count as usize]),
                external,
            }),
            offset,
            count,
        }
    }

    pub fn handle(&self) -> &Rc<Handle<FrameAllocation>> {
        &self.backing.handle
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    fn range_indices(&self, rel_start: u64, len: u64) -> Range<usize> {
        let start = (self.offset + rel_start - self.backing.base) as usize;
        start..start + len as usize
    }

    /// Splits `[0..count)` at `rel_frames` without changing per-page reference counts.
    pub fn split_at(&mut self, rel_frames: u64) -> Self {
        assert!(rel_frames > 0 && rel_frames < self.count);
        let right = Self {
            backing: Rc::clone(&self.backing),
            offset: self.offset + rel_frames,
            count: self.count - rel_frames,
        };
        self.count = rel_frames;
        right
    }

    /// Clones a subrange `[rel_start .. rel_start + len)`, incrementing its CoW counts.
    pub fn slice_clone(&self, rel_start: u64, len: u64) -> Self {
        assert!(len > 0 && rel_start + len <= self.count);
        let indices = self.range_indices(rel_start, len);
        for count in &mut self.backing.refs.borrow_mut()[indices] {
            *count += 1;
        }
        Self {
            backing: Rc::clone(&self.backing),
            offset: self.offset + rel_start,
            count: len,
        }
    }

    pub fn is_unique(&self, rel_frame: usize) -> bool {
        let index = (self.offset - self.backing.base) as usize + rel_frame;
        // The filesystem and other mappings retain cache pages outside these CoW counts.
        !self.backing.external && self.backing.refs.borrow()[index] == 1
    }

    pub fn is_external(&self) -> bool {
        self.backing.external
    }
}

impl Clone for SpanFrames {
    fn clone(&self) -> Self {
        self.slice_clone(0, self.count)
    }
}

impl Drop for SpanFrames {
    fn drop(&mut self) {
        let indices = self.range_indices(0, self.count);
        for count in &mut self.backing.refs.borrow_mut()[indices] {
            *count -= 1;
        }
    }
}

/// A contiguous materialized run of frames currently installed in the native Task.
#[derive(Clone)]
pub(super) struct Span {
    pub start: usize,
    pub end: usize,
    pub frames: SpanFrames,
    pub mapped_permissions: Permissions,
    pub cow: bool,
    pub huge: bool,
}

impl Span {
    pub fn split_at(&mut self, address: usize) -> Self {
        let rel_frames = ((address - self.start) / PAGE_SIZE) as u64;
        let right_frames = self.frames.split_at(rel_frames);
        let right = Self {
            start: address,
            end: self.end,
            frames: right_frames,
            mapped_permissions: self.mapped_permissions,
            cow: self.cow,
            huge: self.huge,
        };
        self.end = address;
        right
    }

    pub fn slice_clone(&self, range: Range<usize>) -> Self {
        let rel_start = ((range.start - self.start) / PAGE_SIZE) as u64;
        let len = (range.len() / PAGE_SIZE) as u64;
        Self {
            start: range.start,
            end: range.end,
            frames: self.frames.slice_clone(rel_start, len),
            mapped_permissions: self.mapped_permissions,
            cow: self.cow,
            huge: self.huge,
        }
    }
}

pub(super) fn strip_write(permissions: Permissions) -> Permissions {
    match permissions {
        Permissions::ReadWrite => Permissions::ReadOnly,
        Permissions::ReadWriteExecute => Permissions::ReadExecute,
        other => other,
    }
}
