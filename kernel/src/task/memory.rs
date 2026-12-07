// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Task-level frame allocation, virtual address space mapping, and user memory access.

use core::ops::Range;

use super::{Task, TaskError};
use crate::{
    hardware::{self, cpu::InterruptGuard, mmu::PagePermissions},
    memory::{
        self, AddressSpace, FrameAllocation, HeapArc, MappingInfo, MappingOptions, MemoryError,
        VirtRange,
    },
};

impl Task {
    pub fn allocate_frames(&self, frames: u64) -> Result<FrameAllocation, TaskError> {
        let _interrupts = InterruptGuard::new();
        self.ensure_live()?;
        Ok(memory::manager().allocate(
            memory::FrameOwner::User(self.0.id),
            memory::FramePurpose::Data,
            frames,
        )?)
    }

    /// Allocates `frames` contiguous frames aligned to `alignment` bytes.
    pub fn allocate_frames_aligned(
        &self,
        frames: u64,
        alignment: u64,
    ) -> Result<FrameAllocation, TaskError> {
        if alignment < hardware::mmu::PAGE_SIZE as u64 || !alignment.is_power_of_two() {
            return Err(MemoryError::InvalidRequest.into());
        }
        let _interrupts = InterruptGuard::new();
        self.ensure_live()?;
        Ok(memory::manager().allocate_contiguous(
            memory::FrameOwner::User(self.0.id),
            memory::FramePurpose::Data,
            frames,
            alignment,
        )?)
    }

    pub fn clone_frames(
        &self,
        source: &FrameAllocation,
        source_offset: u64,
        frames: u64,
        alignment: u64,
    ) -> Result<FrameAllocation, TaskError> {
        if alignment != 0
            && (alignment < hardware::mmu::PAGE_SIZE as u64 || !alignment.is_power_of_two())
        {
            return Err(MemoryError::InvalidRequest.into());
        }
        let _interrupts = InterruptGuard::new();
        self.ensure_live()?;
        Ok(memory::manager().clone_frames(
            memory::FrameOwner::User(self.0.id),
            source,
            source_offset,
            frames,
            alignment,
        )?)
    }

    pub fn map(
        &self,
        allocation: &FrameAllocation,
        frames: Range<u64>,
        options: MappingOptions,
    ) -> Result<VirtRange, TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self.active_space()?.map(allocation, frames, options)?)
    }

    pub fn address_space(&self) -> Result<HeapArc<AddressSpace>, TaskError> {
        let _interrupts = InterruptGuard::new();
        self.active_space()
    }

    pub(crate) fn pin_user_memory(
        &self,
        address: usize,
        length: usize,
        write: bool,
    ) -> Result<memory::MemoryBuffer, memory::UserMemoryError> {
        let _interrupts = InterruptGuard::new();
        let space = self
            .active_space()
            .map_err(|_| memory::UserMemoryError(MemoryError::NotMapped))?;
        space.pin_user_memory(address, length, write)
    }

    pub(crate) fn user_address_space(
        &self,
    ) -> Result<HeapArc<AddressSpace>, memory::UserMemoryError> {
        self.address_space()
            .map_err(|_| memory::UserMemoryError(MemoryError::NotMapped))
    }

    pub(crate) fn read_user(
        &self,
        address: usize,
        bytes: &mut [u8],
    ) -> Result<(), memory::UserMemoryError> {
        self.user_address_space()?.read_user(address, bytes)
    }

    pub(crate) fn write_user(
        &self,
        address: usize,
        bytes: &[u8],
    ) -> Result<(), memory::UserMemoryError> {
        self.user_address_space()?.write_user(address, bytes)
    }

    pub fn restrict_bounds(&self, range: VirtRange) -> Result<(), TaskError> {
        let _interrupts = InterruptGuard::new();
        self.active_space()?.restrict_bounds(range)?;
        Ok(())
    }

    pub(crate) fn check_user_memory(
        &self,
        address: usize,
        length: usize,
        write: bool,
    ) -> Result<(), memory::UserMemoryError> {
        self.user_address_space()?
            .with_user_memory(address, length, write, |_| Ok(()))
    }

    pub fn map_at(
        &self,
        address: usize,
        allocation: &FrameAllocation,
        frames: Range<u64>,
        options: MappingOptions,
    ) -> Result<VirtRange, TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self
            .active_space()?
            .map_at(address, allocation, frames, options)?)
    }

    pub fn map_huge(
        &self,
        allocation: &FrameAllocation,
        frames: Range<u64>,
        options: MappingOptions,
    ) -> Result<VirtRange, TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self.active_space()?.map_huge(allocation, frames, options)?)
    }

    pub fn map_huge_at(
        &self,
        address: usize,
        allocation: &FrameAllocation,
        frames: Range<u64>,
        options: MappingOptions,
    ) -> Result<VirtRange, TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self
            .active_space()?
            .map_huge_at(address, allocation, frames, options)?)
    }

    pub fn protect(&self, range: VirtRange, permissions: PagePermissions) -> Result<(), TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self.active_space()?.protect(range, permissions)?)
    }

    pub fn reserve(
        &self,
        length: usize,
        alignment: usize,
        address: Option<usize>,
    ) -> Result<VirtRange, TaskError> {
        if alignment < hardware::mmu::PAGE_SIZE
            || !alignment.is_power_of_two()
            || address.is_some_and(|address| !address.is_multiple_of(alignment))
        {
            return Err(MemoryError::InvalidRequest.into());
        }
        let _interrupts = InterruptGuard::new();
        let space = self.active_space()?;
        if let Some(start) = address {
            let range = VirtRange {
                start,
                end: start
                    .checked_add(length)
                    .ok_or(MemoryError::InvalidRequest)?,
            };
            space.reserve_at(range)?;
            Ok(range)
        } else {
            Ok(space.reserve(length, alignment)?)
        }
    }

    pub fn unreserve(&self, range: VirtRange) -> Result<(), TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self.active_space()?.unreserve(range)?)
    }

    pub fn unmap(&self, range: VirtRange) -> Result<(), TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self.active_space()?.unmap(range)?)
    }

    pub fn query(&self, address: usize) -> Result<Option<MappingInfo>, TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self.active_space()?.query(address)?)
    }

    pub fn query_next(&self, address: usize) -> Result<Option<MappingInfo>, TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self.active_space()?.query_next(address)?)
    }
}
