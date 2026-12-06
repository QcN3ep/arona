// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

mod buddy;
pub(in crate::memory) mod metadata;

use core::marker::PhantomData;

use super::{MemoryError, manager};
use crate::hardware::{
    self,
    mmu::{PAGE_SIZE, PagePermissions},
};

pub(in crate::memory) use buddy::FrameAllocator;
pub use buddy::{MemoryStats, PoolStats};
pub(in crate::memory) use metadata::has_dual_wx_frames;

pub const MAX_MEMORY_REGIONS: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryRegion {
    pub range: PhysRange,
    pub state: MemoryRegionState,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum MemoryRegionState {
    Available,
    /// Reserved during boot; reclaimable once confirmed unused.
    BootReserved,
    /// Always reserved.
    Reserved,
    /// Always reserved and must never be mapped.
    NoMap,
}

/// Interval `[start, end)` of physical byte addresses; a valid interval must satisfy `start < end`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PhysRange {
    pub start: u64,
    pub end: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VirtRange {
    pub start: usize,
    pub end: usize,
}

impl VirtRange {
    pub fn contains(self, other: Self) -> bool {
        self.start <= other.start && other.end <= self.end
    }

    pub fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }
}

impl PhysRange {
    /// Returns the 4 KiB page envelope covering the entire range.
    pub fn page_envelope(self) -> Result<Self, &'static str> {
        if self.start >= self.end {
            return Err("physical range is empty");
        }
        Ok(Self {
            start: self.start & !4095,
            end: self.end.checked_add(4095).ok_or("page envelope overflow")? & !4095,
        })
    }

    pub fn contains(self, other: Self) -> bool {
        self.start <= other.start && other.end <= self.end
    }

    pub fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }
}

/// Address identifier of a physical page frame; does not guarantee that the backing memory is alive.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Frame(u64);

impl Frame {
    pub const fn new(address: u64) -> Option<Self> {
        if address.is_multiple_of(PAGE_SIZE as u64) {
            Some(Self(address))
        } else {
            None
        }
    }

    pub const fn address(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FramePool {
    Kernel,
    User,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameOwner {
    Kernel,
    User(u64),
}

impl FrameOwner {
    pub const fn pool(self) -> FramePool {
        match self {
            Self::Kernel => FramePool::Kernel,
            Self::User(_) => FramePool::User,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FramePurpose {
    Data,
    PageTable,
    Stack,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReferenceKind {
    Mapping,
    Dma,
    Temporary,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameAccess {
    Read,
    Write,
    Execute,
    WriteExecute,
}

impl FrameAccess {
    pub const fn writable(self) -> bool {
        matches!(self, Self::Write | Self::WriteExecute)
    }

    pub const fn executable(self) -> bool {
        matches!(self, Self::Execute | Self::WriteExecute)
    }
}

impl From<PagePermissions> for FrameAccess {
    fn from(permissions: PagePermissions) -> Self {
        match permissions {
            PagePermissions::NoAccess | PagePermissions::ReadOnly => Self::Read,
            PagePermissions::ReadWrite => Self::Write,
            PagePermissions::ReadWriteExecute => Self::WriteExecute,
            PagePermissions::ReadExecute | PagePermissions::ExecuteOnly => Self::Execute,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameAllocationInfo {
    pub owner: FrameOwner,
    pub purpose: FramePurpose,
    pub frames: u64,
    pub mappings: u64,
    pub dma: u64,
    pub temporary: u64,
}

#[must_use]
pub(crate) struct OwnedFrames {
    pub(in crate::memory) head: u64,
}

/// The allocation is returned to the pool only after the owner and all references are released.
#[must_use]
pub struct FrameAllocationReference {
    pub(in crate::memory) head: u64,
    pub(in crate::memory) kind: ReferenceKind,
}

#[must_use]
/// # Safety
///
/// DMA access must be stopped and drained before the reference is released.
pub struct FrameAccessReference {
    allocation: FrameAllocationReference,
    frame: Frame,
    access: FrameAccess,
}

pub struct Frames<'frame> {
    next: u64,
    remaining: u64,
    address: u64,
    run_remaining: u64,
    _frame: PhantomData<&'frame u64>,
}

#[must_use]
pub struct ReservedRangeReference {
    pub(in crate::memory) range: PhysRange,
}

impl OwnedFrames {
    pub(in crate::memory) const fn new(head: u64) -> Self {
        Self { head }
    }

    pub(in crate::memory) fn merge(&mut self, other: Self) {
        manager().allocator().lock().merge(self.head, other.head);
        core::mem::forget(other);
    }

    pub(in crate::memory) fn detach(&mut self, frame: Frame) -> Self {
        let (remaining, head) = manager().allocator().lock().detach(self.head, frame);
        self.head = remaining;
        Self::new(head)
    }

    pub fn info(&self) -> FrameAllocationInfo {
        manager().info(self.head)
    }

    pub fn frames(&self) -> Frames<'_> {
        Frames::new(&self.head)
    }

    pub fn contains(&self, frame: Frame) -> bool {
        manager().contains(self.head, frame)
    }

    pub fn reference(&self, kind: ReferenceKind) -> Result<FrameAllocationReference, MemoryError> {
        manager().reference(self.head, kind)
    }

    pub fn access(
        &self,
        frame: Frame,
        kind: ReferenceKind,
        access: FrameAccess,
    ) -> Result<FrameAccessReference, MemoryError> {
        manager().access_allocation(self.head, frame, kind, access)
    }
}

impl Drop for OwnedFrames {
    fn drop(&mut self) {
        manager().release_owner(self.head);
    }
}

impl FrameAllocationReference {
    pub fn info(&self) -> FrameAllocationInfo {
        manager().info(self.head)
    }

    pub fn frames(&self) -> Frames<'_> {
        Frames::new(&self.head)
    }

    pub fn contains(&self, frame: Frame) -> bool {
        manager().contains(self.head, frame)
    }

    pub fn reference(&self, kind: ReferenceKind) -> Result<Self, MemoryError> {
        manager().reference(self.head, kind)
    }

    pub fn access(
        self,
        frame: Frame,
        access: FrameAccess,
    ) -> Result<FrameAccessReference, MemoryError> {
        let allocator = manager().allocator().lock();
        let head = self.head;
        let kind = self.kind;
        let result = manager().finish_access(allocator, head, frame, kind, access, false);
        if result.is_ok() {
            core::mem::forget(self);
        }
        result
    }
}

impl FrameAccessReference {
    pub(in crate::memory) const fn from_parts(
        allocation: FrameAllocationReference,
        frame: Frame,
        access: FrameAccess,
    ) -> Self {
        Self {
            allocation,
            frame,
            access,
        }
    }

    pub fn frame(&self) -> Frame {
        self.frame
    }

    pub fn virtual_address(&self) -> Option<usize> {
        manager().direct_map.active_address(self.frame)
    }

    pub(in crate::memory) fn writable(&self) -> bool {
        self.access.writable()
    }

    pub fn read(&self, word_offset: usize, words: &mut [u64]) -> Result<(), MemoryError> {
        if let Some(address) = self.virtual_address() {
            hardware::mmu().read_mapped_frame(address, word_offset, words)?;
        } else {
            hardware::mmu().read_frame(self.frame.address(), word_offset, words)?;
        }
        Ok(())
    }

    pub fn write(&self, word_offset: usize, words: &[u64]) -> Result<(), MemoryError> {
        if !self.access.writable() {
            return Err(MemoryError::AccessConflict);
        }
        if let Some(address) = self.virtual_address() {
            hardware::mmu().write_mapped_frame(address, word_offset, words)?;
        } else {
            hardware::mmu().write_frame(self.frame.address(), word_offset, words)?;
        }
        self.synchronize_written_code()
    }

    pub(crate) fn read_bytes(&self, offset: usize, bytes: &mut [u8]) -> Result<(), MemoryError> {
        if let Some(address) = self.virtual_address() {
            hardware::mmu().read_mapped_bytes(address, offset, bytes)?;
        } else {
            hardware::mmu().read_frame_bytes(self.frame.address(), offset, bytes)?;
        }
        Ok(())
    }

    pub(crate) fn write_bytes(&self, offset: usize, bytes: &[u8]) -> Result<(), MemoryError> {
        if !self.access.writable() {
            return Err(MemoryError::AccessConflict);
        }
        if let Some(address) = self.virtual_address() {
            hardware::mmu().write_mapped_bytes(address, offset, bytes)?;
        } else {
            hardware::mmu().write_frame_bytes(self.frame.address(), offset, bytes)?;
        }
        self.synchronize_written_code()
    }

    /// Atomically compares and exchanges one aligned 32-bit word in this frame.
    ///
    /// The operation needs the direct map, so it reports `InvalidRequest` when
    /// the frame has no kernel virtual address.
    pub fn compare_exchange_u32(
        &self,
        byte_offset: usize,
        expected: u32,
        new: u32,
    ) -> Result<Option<u32>, MemoryError> {
        if !self.access.writable() {
            return Err(MemoryError::AccessConflict);
        }
        if !byte_offset.is_multiple_of(4) || byte_offset > PAGE_SIZE - 4 {
            return Err(MemoryError::InvalidRequest);
        }
        let address = self.virtual_address().ok_or(MemoryError::InvalidRequest)?;
        let previous = hardware::mmu().compare_exchange_u32(address, byte_offset, expected, new)?;
        if previous.is_some() {
            self.synchronize_written_code()?;
        }
        Ok(previous)
    }

    pub(in crate::memory) fn synchronize_written_code(&self) -> Result<(), MemoryError> {
        if manager().allocator().lock().has_executors(self.frame) {
            hardware::mmu().synchronize_frame(self.frame)?;
        }
        Ok(())
    }
}

impl Clone for FrameAccessReference {
    fn clone(&self) -> Self {
        let mut allocator = manager().allocator().lock();
        allocator
            .reference(self.allocation.head, self.allocation.kind)
            .expect("frame allocation reference overflow during clone");
        if self.access != FrameAccess::Read {
            allocator
                .reserve_access(
                    self.allocation.head,
                    self.frame,
                    self.allocation.kind,
                    self.access,
                )
                .expect("frame access conflict during clone");
        }
        drop(allocator);
        Self::from_parts(
            FrameAllocationReference {
                head: self.allocation.head,
                kind: self.allocation.kind,
            },
            self.frame,
            self.access,
        )
    }
}

impl Drop for FrameAccessReference {
    fn drop(&mut self) {
        if self.access != FrameAccess::Read {
            manager().allocator().lock().release_access(
                self.frame,
                self.allocation.kind,
                self.access,
            );
        }
    }
}

impl Drop for FrameAllocationReference {
    fn drop(&mut self) {
        manager().release_reference(self.head, self.kind);
    }
}

impl<'frame> Frames<'frame> {
    fn new(head: &'frame u64) -> Self {
        Frames {
            next: *head,
            remaining: manager().frame_count(*head),
            address: 0,
            run_remaining: 0,
            _frame: PhantomData,
        }
    }
}

impl Iterator for Frames<'_> {
    type Item = Frame;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        if self.run_remaining == 0 {
            let (address, length, next) = manager().frame_run(self.next);
            self.address = address;
            self.run_remaining = length;
            self.next = next;
        }
        let address = self.address;
        self.address += PAGE_SIZE as u64;
        self.run_remaining -= 1;
        self.remaining -= 1;
        Some(Frame::new(address).expect("unaligned allocated frame"))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = usize::try_from(self.remaining).unwrap_or(usize::MAX);
        (remaining, usize::try_from(self.remaining).ok())
    }
}

impl core::iter::FusedIterator for Frames<'_> {}

impl Drop for ReservedRangeReference {
    fn drop(&mut self) {
        manager().release_reserved_reference(self.range);
    }
}
