// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use alloc::vec::Vec;
use arrayvec::ArrayVec;

use super::{
    AddressSpace, AddressSpaceState, Frame, FrameAccess, FrameAccessReference, InterruptGuard,
    MappingKind, MappingRecord, MemoryBuffer, MemoryError, MemoryType, MmuError, PAGE_SIZE,
    PagePermissions, PageTableEntry, SoftTlbEntry, UserMemoryError, VirtRange, hardware, manager,
};

/// A validated user range borrowed while its address-space lock is held.
pub(crate) struct UserMemory<'a> {
    _state: &'a AddressSpaceState,
    pages: UserPages,
    range: VirtRange,
    write: bool,
}

#[derive(Clone, Copy)]
struct UserPage {
    frame: Frame,
    mapped: usize,
}

struct UserPages {
    inline: ArrayVec<UserPage, 16>,
    heap: Vec<UserPage>,
}

impl UserPages {
    fn new(count: usize) -> Result<Self, MemoryError> {
        let mut heap = Vec::new();
        if count > 16 {
            heap.try_reserve_exact(count)
                .map_err(|_| MemoryError::NoMemory)?;
        }
        Ok(Self {
            inline: ArrayVec::new(),
            heap,
        })
    }

    fn push(&mut self, page: UserPage) {
        if self.heap.capacity() == 0 {
            self.inline.push(page);
        } else {
            self.heap.push(page);
        }
    }

    fn as_slice(&self) -> &[UserPage] {
        if self.heap.capacity() == 0 {
            &self.inline
        } else {
            &self.heap
        }
    }
}

impl AddressSpace {
    pub(crate) fn read_user(
        &self,
        address: usize,
        bytes: &mut [u8],
    ) -> Result<(), UserMemoryError> {
        self.with_user_memory(address, bytes.len(), false, |memory| memory.read(0, bytes))
    }

    pub(crate) fn write_user(&self, address: usize, bytes: &[u8]) -> Result<(), UserMemoryError> {
        self.with_user_memory(address, bytes.len(), true, |memory| memory.write(0, bytes))
    }

    /// Validates the entire range before invoking a nonblocking operation under its mapping lock.
    /// The operation must not acquire another user address-space lock or switch contexts.
    pub(crate) fn with_user_memory<R>(
        &self,
        address: usize,
        length: usize,
        write: bool,
        operation: impl FnOnce(&UserMemory<'_>) -> Result<R, MemoryError>,
    ) -> Result<R, UserMemoryError> {
        let _interrupts = InterruptGuard::new();
        let mut state = self.state.lock();
        let memory =
            UserMemory::new(self, &mut state, address, length, write).map_err(UserMemoryError)?;
        operation(&memory).map_err(UserMemoryError)
    }

    /// Copies a complete user range, preserving the source when physical frames overlap.
    pub(crate) fn copy_user(
        &self,
        address: usize,
        output: &Self,
        output_address: usize,
        length: usize,
    ) -> Result<(), UserMemoryError> {
        let _interrupts = InterruptGuard::new();
        let copy = |source_state: &mut AddressSpaceState, output_state: &mut AddressSpaceState| {
            let source = UserMemory::new(self, source_state, address, length, false)?;
            let destination = UserMemory::new(output, output_state, output_address, length, true)?;
            source.copy_to(&destination)
        };
        // The same space needs one guard; distinct spaces always use address order.
        let result = if core::ptr::eq(self, output) {
            let mut state = self.state.lock();
            let range1 = VirtRange {
                start: address,
                end: address + length,
            };
            let range2 = VirtRange {
                start: output_address,
                end: output_address + length,
            };
            let source_pages = UserMemory::new(self, &mut state, address, length, false)
                .map_err(UserMemoryError)?
                .pages;
            let dest_pages = UserMemory::new(output, &mut state, output_address, length, true)
                .map_err(UserMemoryError)?
                .pages;
            let source = UserMemory {
                _state: &state,
                pages: source_pages,
                range: range1,
                write: false,
            };
            let destination = UserMemory {
                _state: &state,
                pages: dest_pages,
                range: range2,
                write: true,
            };
            source.copy_to(&destination)
        } else if core::ptr::from_ref(self).addr() < core::ptr::from_ref(output).addr() {
            let mut source_state = self.state.lock();
            let mut output_state = output.state.lock();
            copy(&mut source_state, &mut output_state)
        } else {
            let mut output_state = output.state.lock();
            let mut source_state = self.state.lock();
            copy(&mut source_state, &mut output_state)
        };
        result.map_err(UserMemoryError)
    }

    pub(crate) fn pin_user_memory(
        &self,
        address: usize,
        length: usize,
        write: bool,
    ) -> Result<MemoryBuffer, UserMemoryError> {
        if length == 0 {
            return MemoryBuffer::new(0, 0).map_err(UserMemoryError);
        }
        let end = address
            .checked_add(length)
            .ok_or(UserMemoryError(MemoryError::InvalidRequest))?;
        let bounds = self.bounds();
        if !self.table.is_user() || address < bounds.start || end > bounds.end {
            return Err(UserMemoryError(MemoryError::InvalidRequest));
        }
        let mut buffer = MemoryBuffer::new(address % PAGE_SIZE, length).map_err(UserMemoryError)?;
        let access = if write {
            FrameAccess::Write
        } else {
            FrameAccess::Read
        };
        let state = self.state.lock();
        self.table
            .edit(|table| {
                let mut cached: Option<MappingRecord> = None;
                for page in (address & !(PAGE_SIZE - 1)..end).step_by(PAGE_SIZE) {
                    if cached.is_none_or(|record| page >= record.range.end) {
                        let record = state.mappings.get(page).ok_or(MemoryError::NotMapped)?;
                        if !matches!(record.kind, MappingKind::Mapped | MappingKind::Huge) {
                            return Err(MemoryError::InvalidRequest);
                        }
                        cached = Some(record);
                    }
                    let walk = table.walk(page)?;
                    let mapping = match walk.entry {
                        PageTableEntry::Empty => return Err(MemoryError::NotMapped),
                        PageTableEntry::Mapping(mapping) => mapping,
                        PageTableEntry::Table(_) => return Err(MmuError::InvalidTable.into()),
                    };
                    let permissions = mapping.attributes.permissions;
                    if !mapping.attributes.user_accessible
                        || mapping.attributes.memory_type != MemoryType::Normal
                        || (write && !permissions.writable())
                        || (!write
                            && matches!(
                                permissions,
                                PagePermissions::NoAccess | PagePermissions::ExecuteOnly
                            ))
                    {
                        return Err(MemoryError::AccessConflict);
                    }
                    let leaf_size =
                        PAGE_SIZE << (hardware::mmu().layout().index_bits * walk.level as u32);
                    let frame = Frame::new(mapping.physical_address + (page % leaf_size) as u64)
                        .ok_or(MemoryError::InvalidFrame)?;
                    buffer.push(manager().pin_temporary(frame, access)?);
                }
                Ok(())
            })
            .map_err(UserMemoryError)?;
        Ok(buffer)
    }
}

impl<'a> UserMemory<'a> {
    fn try_soft_tlb(
        state: &AddressSpaceState,
        range: VirtRange,
        first: usize,
        write: bool,
    ) -> Option<UserPages> {
        if range.end == range.start {
            return UserPages::new(0).ok();
        }
        let tlb = state.soft_tlb.as_ref()?;
        let mut temp_pages = UserPages::new((range.end - first).div_ceil(PAGE_SIZE)).ok()?;
        let page_shift = PAGE_SIZE.trailing_zeros();
        for page in (first..range.end).step_by(PAGE_SIZE) {
            let vpn = page >> page_shift;
            let idx = ((vpn as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58) as usize;
            let entry = tlb[idx];
            if entry.generation == state.tlb_generation
                && entry.vpn == vpn
                && (!write || entry.writable)
            {
                temp_pages.push(UserPage {
                    frame: Frame::new(entry.frame)?,
                    mapped: entry.mapped,
                });
            } else {
                return None;
            }
        }
        Some(temp_pages)
    }

    fn new(
        space: &'a AddressSpace,
        state: &'a mut AddressSpaceState,
        address: usize,
        length: usize,
        write: bool,
    ) -> Result<Self, MemoryError> {
        let end = address
            .checked_add(length)
            .ok_or(MemoryError::InvalidRequest)?;
        let range = if length == 0 {
            VirtRange { start: 0, end: 0 }
        } else {
            if !space.table.is_user() || address < state.bounds.start || end > state.bounds.end {
                return Err(MemoryError::InvalidRequest);
            }
            VirtRange {
                start: address,
                end,
            }
        };
        let first = range.start & !(PAGE_SIZE - 1);
        let pages = if let Some(p) = Self::try_soft_tlb(state, range, first, write) {
            p
        } else {
            Self::resolve_pages(space, state, range, first, write)?
        };
        Ok(Self {
            _state: state,
            pages,
            range,
            write,
        })
    }

    fn resolve_pages(
        space: &AddressSpace,
        state: &mut AddressSpaceState,
        range: VirtRange,
        first: usize,
        write: bool,
    ) -> Result<UserPages, MemoryError> {
        if state.soft_tlb.is_none() && manager().direct_map.is_active() {
            state.soft_tlb = manager().allocate_box([SoftTlbEntry::default(); 64]).ok();
        }
        let mut pages = UserPages::new((range.end - first).div_ceil(PAGE_SIZE))?;
        let page_shift = PAGE_SIZE.trailing_zeros();
        space.table.edit(|table| {
            let mut cached: Option<MappingRecord> = None;
            for page in (first..range.end).step_by(PAGE_SIZE) {
                let record = match cached.filter(|record| page < record.range.end) {
                    Some(record) => record,
                    None => state.mappings.get(page).ok_or(MemoryError::NotMapped)?,
                };
                if !matches!(record.kind, MappingKind::Mapped | MappingKind::Huge) {
                    return Err(MemoryError::InvalidRequest);
                }
                cached = Some(record);
                let walk = table.walk(page)?;
                let PageTableEntry::Mapping(mapping) = walk.entry else {
                    return Err(MemoryError::NotMapped);
                };
                let permissions = mapping.attributes.permissions;
                if !mapping.attributes.user_accessible
                    || mapping.attributes.memory_type != MemoryType::Normal
                    || (write && !permissions.writable())
                    || (!write
                        && matches!(
                            permissions,
                            PagePermissions::NoAccess | PagePermissions::ExecuteOnly
                        ))
                {
                    return Err(MemoryError::AccessConflict);
                }
                let leaf_size =
                    PAGE_SIZE << (hardware::mmu().layout().index_bits * walk.level as u32);
                let frame = Frame::new(mapping.physical_address + (page % leaf_size) as u64)
                    .ok_or(MemoryError::InvalidFrame)?;
                let mapped = manager()
                    .direct_map
                    .active_address(frame)
                    .ok_or(MemoryError::NotInitialized)?;
                if let Some(tlb) = state.soft_tlb.as_mut() {
                    let vpn = page >> page_shift;
                    let idx = ((vpn as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58) as usize;
                    tlb[idx] = SoftTlbEntry {
                        generation: state.tlb_generation,
                        vpn,
                        mapped,
                        frame: frame.address(),
                        writable: permissions.writable(),
                    };
                }
                pages.push(UserPage { frame, mapped });
            }
            Ok::<_, MemoryError>(())
        })?;
        Ok(pages)
    }

    fn page(&self, address: usize) -> UserPage {
        self.pages.as_slice()[(address - (self.range.start & !(PAGE_SIZE - 1))) / PAGE_SIZE]
    }

    fn check(&self, offset: usize, length: usize) -> Result<(), MemoryError> {
        if offset
            .checked_add(length)
            .is_none_or(|end| end > self.range.end - self.range.start)
        {
            return Err(MemoryError::InvalidRequest);
        }
        Ok(())
    }

    pub(crate) fn read(&self, offset: usize, bytes: &mut [u8]) -> Result<(), MemoryError> {
        self.check(offset, bytes.len())?;
        let mut done = 0;
        while done < bytes.len() {
            let position = self.range.start + offset + done;
            let page = self.page(position);
            let inside = position % PAGE_SIZE;
            let count = (bytes.len() - done).min(PAGE_SIZE - inside);
            // SAFETY: The address-space guard retains the validated readable normal-memory frames; the kernel output is disjoint.
            hardware::memory().read_mapped_bytes(
                page.mapped,
                inside,
                &mut bytes[done..done + count],
            )?;
            done += count;
        }
        Ok(())
    }

    pub(crate) fn write(&self, offset: usize, bytes: &[u8]) -> Result<(), MemoryError> {
        self.check(offset, bytes.len())?;
        if !self.write {
            return Err(MemoryError::AccessConflict);
        }
        let mut done = 0;
        while done < bytes.len() {
            let position = self.range.start + offset + done;
            let page = self.page(position);
            let inside = position % PAGE_SIZE;
            let count = (bytes.len() - done).min(PAGE_SIZE - inside);
            // SAFETY: The address-space guard retains writable normal-memory references; the kernel input is disjoint.
            if let Err(error) = hardware::memory().write_mapped_bytes(
                page.mapped,
                inside,
                &bytes[done..done + count],
            ) {
                self.synchronize(offset, done + count)?;
                return Err(error.into());
            }
            done += count;
        }
        self.synchronize(offset, bytes.len())
    }

    fn synchronize(&self, offset: usize, length: usize) -> Result<(), MemoryError> {
        if length == 0 || !super::super::phys::has_dual_wx_frames() {
            return Ok(());
        }
        let start = (self.range.start % PAGE_SIZE + offset) / PAGE_SIZE;
        let end = (self.range.start % PAGE_SIZE + offset + length).div_ceil(PAGE_SIZE);
        let allocator = manager().allocator().lock();
        for page in &self.pages.as_slice()[start..end] {
            if allocator.has_executors(page.frame) {
                hardware::mmu().synchronize_frame(page.frame)?;
            }
        }
        Ok(())
    }

    pub(crate) fn compare_exchange_u32(
        &self,
        expected: u32,
        new: u32,
    ) -> Result<Option<u32>, MemoryError> {
        self.check(0, 4)?;
        if !self.write || !self.range.start.is_multiple_of(4) {
            return Err(MemoryError::InvalidRequest);
        }
        let page = self.page(self.range.start);
        // SAFETY: The guard retains writable normal memory, the aligned word lies within one page, and the architecture serializes its accesses.
        let previous = hardware::memory().compare_exchange_u32(
            page.mapped,
            self.range.start % PAGE_SIZE,
            expected,
            new,
        )?;
        if previous.is_some() {
            self.synchronize(0, 4)?;
        }
        Ok(previous)
    }

    pub(in super::super) fn overlaps_frames(
        &self,
        other: impl Iterator<Item = Frame>,
    ) -> Result<bool, MemoryError> {
        let mut inline = ArrayVec::<u64, 16>::new();
        let mut heap = Vec::new();
        let frames = if self.pages.as_slice().len() <= inline.capacity() {
            inline.extend(
                self.pages
                    .as_slice()
                    .iter()
                    .map(|page| page.frame.address()),
            );
            inline.as_mut_slice()
        } else {
            heap.try_reserve_exact(self.pages.as_slice().len())
                .map_err(|_| MemoryError::NoMemory)?;
            heap.extend(
                self.pages
                    .as_slice()
                    .iter()
                    .map(|page| page.frame.address()),
            );
            heap.as_mut_slice()
        };
        frames.sort_unstable();
        Ok(other
            .into_iter()
            .any(|frame| frames.binary_search(&frame.address()).is_ok()))
    }

    /// Copies between this user range and direct-mapped frames verified to be physically disjoint.
    pub(in super::super) fn copy_disjoint_frames(
        &self,
        offset: usize,
        length: usize,
        frames: &[FrameAccessReference],
        to_frames: bool,
    ) -> Result<(), MemoryError> {
        self.check(0, length)?;
        if !to_frames && !self.write {
            return Err(MemoryError::AccessConflict);
        }
        let mut done = 0;
        while done < length {
            let user_address = self.range.start + done;
            let user_offset = user_address % PAGE_SIZE;
            let frame_position = offset + done;
            let frame_offset = frame_position % PAGE_SIZE;
            let frame = &frames[frame_position / PAGE_SIZE];
            let user_mapped = self.page(user_address).mapped;
            let frame_mapped = frame.virtual_address().ok_or(MemoryError::NotInitialized)?;
            let count = (length - done)
                .min(PAGE_SIZE - user_offset)
                .min(PAGE_SIZE - frame_offset);
            // SAFETY: The address-space guard and frame references retain the validated
            // readable and writable mappings. The caller checked the frame sets for aliases.
            if to_frames {
                if !frame.writable() {
                    return Err(MemoryError::AccessConflict);
                }
                hardware::memory().copy_mapped_bytes(
                    user_mapped,
                    user_offset,
                    frame_mapped,
                    frame_offset,
                    count,
                )?;
                frame.synchronize_written_code()?;
            } else {
                let result = hardware::memory().copy_mapped_bytes(
                    frame_mapped,
                    frame_offset,
                    user_mapped,
                    user_offset,
                    count,
                );
                self.synchronize(done, count)?;
                result?;
            }
            done += count;
        }
        Ok(())
    }

    fn copy_to(&self, output: &Self) -> Result<(), MemoryError> {
        let length = self.range.end - self.range.start;
        if length <= 256 {
            let mut scratch = [0; 256];
            self.read(0, &mut scratch[..length])?;
            return output.write(0, &scratch[..length]);
        }
        if self.overlaps_frames(output.pages.as_slice().iter().map(|page| page.frame))? {
            // Aliases can reorder frames across either task, so snapshot the complete source.
            let mut scratch = Vec::new();
            scratch
                .try_reserve_exact(length)
                .map_err(|_| MemoryError::NoMemory)?;
            scratch.resize(length, 0);
            self.read(0, &mut scratch)?;
            return output.write(0, &scratch);
        }
        let mut done = 0;
        while done < length {
            let source = self.range.start + done;
            let destination = output.range.start + done;
            let count = (length - done)
                .min(PAGE_SIZE - source % PAGE_SIZE)
                .min(PAGE_SIZE - destination % PAGE_SIZE);
            // SAFETY: Both guards retain the prevalidated permissions and frames; the physical frame sets are disjoint.
            if let Err(error) = hardware::memory().copy_mapped_bytes(
                self.page(source).mapped,
                source % PAGE_SIZE,
                output.page(destination).mapped,
                destination % PAGE_SIZE,
                count,
            ) {
                output.synchronize(0, done + count)?;
                return Err(error.into());
            }
            done += count;
        }
        output.synchronize(0, length)
    }
}
