// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use crate::{BorrowedHandle, Error, FrameAllocation, Handle, Rights, Task};
pub use abi::memory::{
    HUGE_PAGE_SIZE, MAX_BATCH, MapMode, MapRequest, Permissions, ProtectRequest,
};
use abi::method::{memory, task};
use core::ops::Range;

#[must_use = "Dropping the mapping unmaps its address range"]
pub struct Mapping<'a> {
    task: BorrowedHandle<'a, Task>,
    range: Option<Range<usize>>,
}
#[must_use = "Dropping the reservation releases its address range"]
pub struct Reservation<'a> {
    task: BorrowedHandle<'a, Task>,
    range: Option<Range<usize>>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MappingInfo {
    pub range: Range<usize>,
    pub permissions: Option<Permissions>,
    pub leaf_level: u64,
}

/// Convenience access checks for native mapping permissions.
pub trait PermissionsExt {
    fn writable(self) -> bool;
    fn executable(self) -> bool;
}
impl PermissionsExt for Permissions {
    fn writable(self) -> bool {
        matches!(self, Self::ReadWrite | Self::ReadWriteExecute)
    }
    fn executable(self) -> bool {
        matches!(
            self,
            Self::ExecuteOnly | Self::ReadExecute | Self::ReadWriteExecute
        )
    }
}

impl Handle<Task> {
    pub fn address_range(&self) -> Result<Range<usize>, Error> {
        let region = self
            .address_space_query(abi::memory::AddressMode::Bounds, 0)?
            .ok_or(Error::Protocol)?;
        if region.kind != abi::memory::RegionKind::Bounds {
            return Err(Error::Protocol);
        }
        decode_range(region.start, region.end - region.start)
    }

    pub fn read_memory(&self, address: usize, output: &mut [u8]) -> Result<(), Error> {
        // SAFETY: The output slice is exclusively borrowed for the synchronous copy from the target Task.
        unsafe {
            self.borrow().invoke(
                task::READ_MEMORY,
                [
                    address as u64,
                    output.as_mut_ptr() as u64,
                    output.len() as u64,
                    0,
                    0,
                ],
            )
        }?;
        Ok(())
    }

    /// Write to another Task's user memory.
    pub fn write_memory(&self, address: usize, input: &[u8]) -> Result<(), Error> {
        // SAFETY: The input slice remains borrowed for the synchronous copy to the target Task.
        unsafe {
            self.borrow().invoke(
                task::WRITE_MEMORY,
                [
                    address as u64,
                    input.as_ptr() as u64,
                    input.len() as u64,
                    0,
                    0,
                ],
            )
        }?;
        Ok(())
    }

    /// Atomically compares and exchanges one aligned user word in another Task.
    ///
    /// Returns the previous word when the exchange happened, `None` when the
    /// current value differed from `expected`, and an error only when the word
    /// is not mapped or not writable.
    pub fn compare_exchange_memory(
        &self,
        address: usize,
        expected: u32,
        new: u32,
    ) -> Result<Option<u32>, Error> {
        // SAFETY: The address is checked in the target Task; this request passes no local buffer.
        let [old, swapped] = unsafe {
            self.borrow().invoke(
                task::ATOMIC_COMPARE_EXCHANGE,
                [address as u64, u64::from(expected), u64::from(new), 0, 0],
            )
        }?;
        Ok((swapped != 0).then_some(old as u32))
    }

    pub fn allocate(&self, frames: u64, rights: Rights) -> Result<Handle<FrameAllocation>, Error> {
        // SAFETY: ALLOCATE takes only handles and scalar values, with no local buffers.
        let [raw, _] = unsafe {
            self.borrow()
                .invoke(task::ALLOCATE, [frames, rights.bits(), 0, 0, 0])
        }?;
        // SAFETY: A successful ALLOCATE must deliver an exclusive page frame allocation handle.
        Ok(unsafe { Handle::from_raw(abi::Handle::from_raw(raw)) })
    }

    /// Allocates physically contiguous frames aligned to `alignment` bytes.
    pub fn allocate_contiguous(
        &self,
        frames: u64,
        alignment: usize,
        rights: Rights,
    ) -> Result<Handle<FrameAllocation>, Error> {
        // SAFETY: ALLOCATE takes only handles and scalar values, with no local buffers.
        let [raw, _] = unsafe {
            self.borrow().invoke(
                task::ALLOCATE,
                [frames, rights.bits(), alignment as u64, 0, 0],
            )
        }?;
        // SAFETY: A successful ALLOCATE must deliver an exclusive page frame allocation handle.
        Ok(unsafe { Handle::from_raw(abi::Handle::from_raw(raw)) })
    }

    pub fn clone_frames(
        &self,
        source: &Handle<FrameAllocation>,
        source_offset: u64,
        frames: u64,
        rights: Rights,
        alignment: usize,
    ) -> Result<Handle<FrameAllocation>, Error> {
        // SAFETY: CLONE_FRAMES takes only handles and scalar values, with no local buffers.
        let [raw, _] = unsafe {
            self.borrow().invoke(
                task::CLONE_FRAMES,
                [
                    source.borrow().raw().raw(),
                    source_offset,
                    frames,
                    rights.bits(),
                    alignment as u64,
                ],
            )
        }?;
        // SAFETY: A successful CLONE_FRAMES must deliver an exclusive page frame allocation handle.
        Ok(unsafe { Handle::from_raw(abi::Handle::from_raw(raw)) })
    }

    pub fn map(
        &self,
        frames: &Handle<FrameAllocation>,
        offset: u64,
        count: u64,
        address: Option<usize>,
        permissions: Permissions,
    ) -> Result<Mapping<'_>, Error> {
        self.map_at_level(frames, offset, count, address, permissions, 0)
    }

    /// Maps frames using leaf level one, with the layout's alignment and contiguity requirements.
    pub fn map_huge(
        &self,
        frames: &Handle<FrameAllocation>,
        offset: u64,
        count: u64,
        address: Option<usize>,
        permissions: Permissions,
    ) -> Result<Mapping<'_>, Error> {
        self.map_at_level(frames, offset, count, address, permissions, 1)
    }

    fn map_at_level(
        &self,
        frames: &Handle<FrameAllocation>,
        offset: u64,
        count: u64,
        address: Option<usize>,
        permissions: Permissions,
        level: u64,
    ) -> Result<Mapping<'_>, Error> {
        let mode = MapMode {
            permissions,
            leaf_level: u8::try_from(level)
                .map_err(|_| Error::Kernel(abi::Error::InvalidArgument))?,
        };
        // SAFETY: MAP takes only handles and scalar values, with no local buffers.
        let [start, length] = unsafe {
            self.borrow().invoke(
                task::MAP,
                [
                    frames.borrow().raw().raw(),
                    offset,
                    count,
                    address.unwrap_or(0) as u64,
                    mode.encode(),
                ],
            )
        }?;
        Ok(Mapping {
            task: self.borrow(),
            range: Some(decode_range(start, length)?),
        })
    }

    pub fn reserve(
        &self,
        length: usize,
        alignment: usize,
        address: Option<usize>,
    ) -> Result<Reservation<'_>, Error> {
        // SAFETY: RESERVE takes only handles and scalar values, with no local buffers.
        let [start, size] = unsafe {
            self.borrow().invoke(
                task::RESERVE,
                [
                    length as u64,
                    alignment as u64,
                    address.unwrap_or(0) as u64,
                    0,
                    0,
                ],
            )
        }?;
        Ok(Reservation {
            task: self.borrow(),
            range: Some(decode_range(start, size)?),
        })
    }
    pub fn query(&self, address: usize) -> Result<Option<MappingInfo>, Error> {
        self.query_mapping(address, abi::memory::AddressMode::Containing)
    }

    /// Query the region covering address or the first region after it.
    pub fn query_next(&self, address: usize) -> Result<Option<MappingInfo>, Error> {
        self.query_mapping(address, abi::memory::AddressMode::AtOrAfter)
    }

    fn query_mapping(
        &self,
        address: usize,
        mode: abi::memory::AddressMode,
    ) -> Result<Option<MappingInfo>, Error> {
        let Some(region) = self.address_space_query(mode, address as u64)? else {
            return Ok(None);
        };
        if region.kind == abi::memory::RegionKind::Bounds {
            return Err(Error::Protocol);
        }
        Ok(Some(MappingInfo {
            range: decode_range(region.start, region.end - region.start)?,
            permissions: region.permissions,
            leaf_level: region.leaf_level,
        }))
    }

    fn address_space_query(
        &self,
        mode: abi::memory::AddressMode,
        address: u64,
    ) -> Result<Option<abi::memory::AddressRegion>, Error> {
        let query = abi::memory::AddressQuery { mode, address }.encode();
        let mut output = [0; abi::memory::AddressRegion::SIZE];
        // SAFETY: The query stays borrowed and the output buffer stays exclusively borrowed for the call.
        let [written, _] = unsafe {
            self.borrow().invoke(
                abi::method::INFO,
                [
                    abi::info::task::ADDRESS_SPACE,
                    query.as_ptr() as u64,
                    query.len() as u64,
                    output.as_mut_ptr() as u64,
                    output.len() as u64,
                ],
            )
        }?;
        if written == 0 {
            return Ok(None);
        }
        if written != output.len() as u64 {
            return Err(Error::Protocol);
        }
        abi::memory::AddressRegion::decode(&output)
            .map(Some)
            .map_err(|_| Error::Protocol)
    }
}
impl BorrowedHandle<'_, Task> {
    pub(crate) fn unmap(&self, range: &Range<usize>) -> Result<(), Error> {
        let length = range_length(range)?;
        // SAFETY: UNMAP describes an address range and accesses no local buffer.
        unsafe { self.invoke(task::UNMAP, [range.start as u64, length as u64, 0, 0, 0]) }?;
        Ok(())
    }

    pub(crate) fn unreserve(&self, range: &Range<usize>) -> Result<(), Error> {
        let length = range_length(range)?;
        // SAFETY: UNRESERVE describes an address range and accesses no local buffer.
        unsafe {
            self.invoke(
                task::UNRESERVE,
                [range.start as u64, length as u64, 0, 0, 0],
            )
        }?;
        Ok(())
    }

    pub(crate) fn protect(
        &self,
        range: &Range<usize>,
        permissions: Permissions,
    ) -> Result<(), Error> {
        let length = range_length(range)?;
        // SAFETY: PROTECT describes an address range and accesses no local buffer.
        unsafe {
            self.invoke(
                task::PROTECT,
                [range.start as u64, length as u64, permissions as u64, 0, 0],
            )
        }?;
        Ok(())
    }
}

/// Live references to a frame allocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AllocationState {
    /// Kernel mapping references that keep the frames installed in page tables.
    pub mappings: u64,
    /// Owned capabilities, including in-flight transfers and excluding temporary borrows.
    pub handle_owners: u64,
}

impl Handle<FrameAllocation> {
    pub fn frames(&self) -> Result<u64, Error> {
        Ok(self.borrow().query(abi::info::memory::SIZE)?[0])
    }

    pub fn state(&self) -> Result<AllocationState, Error> {
        let [mappings, handle_owners] = self.borrow().query(abi::info::memory::USAGE)?;
        Ok(AllocationState {
            mappings,
            handle_owners,
        })
    }
    pub fn read(&self, offset: usize, output: &mut [u8]) -> Result<(), Error> {
        // SAFETY: The output buffer remains exclusively borrowed until the call returns.
        unsafe {
            self.borrow().invoke(
                memory::READ,
                [
                    offset as u64,
                    output.as_mut_ptr() as u64,
                    output.len() as u64,
                    0,
                    0,
                ],
            )
        }?;
        Ok(())
    }
    pub fn write(&mut self, offset: usize, input: &[u8]) -> Result<(), Error> {
        self.borrow().write(offset, input)
    }
}

impl BorrowedHandle<'_, FrameAllocation> {
    /// Copies bytes into the allocation without taking ownership of its handle.
    pub fn write(&mut self, offset: usize, input: &[u8]) -> Result<(), Error> {
        // SAFETY: The input buffer remains borrowed until the call returns.
        unsafe {
            self.invoke(
                memory::WRITE,
                [
                    offset as u64,
                    input.as_ptr() as u64,
                    input.len() as u64,
                    0,
                    0,
                ],
            )
        }?;
        Ok(())
    }
}
impl Mapping<'_> {
    pub(crate) fn into_range(mut self) -> Result<Range<usize>, Error> {
        self.range
            .take()
            .ok_or(Error::Kernel(abi::Error::InvalidState))
    }

    pub fn range(&self) -> Option<Range<usize>> {
        self.range.clone()
    }
    pub fn protect(&mut self, permissions: Permissions) -> Result<(), Error> {
        let range = self
            .range
            .as_ref()
            .ok_or(Error::Kernel(abi::Error::InvalidState))?;
        self.task.protect(range, permissions)
    }
    pub fn unmap(&mut self) -> Result<(), Error> {
        if let Some(range) = &self.range {
            self.task.unmap(range)?;
            self.range = None;
        }
        Ok(())
    }
}
impl Drop for Mapping<'_> {
    fn drop(&mut self) {
        let _ = self.unmap();
    }
}
impl Reservation<'_> {
    pub(crate) fn into_range(mut self) -> Result<Range<usize>, Error> {
        self.range
            .take()
            .ok_or(Error::Kernel(abi::Error::InvalidState))
    }

    pub fn range(&self) -> Option<Range<usize>> {
        self.range.clone()
    }
    pub fn release(&mut self) -> Result<(), Error> {
        if let Some(range) = &self.range {
            self.task.unreserve(range)?;
            self.range = None;
        }
        Ok(())
    }
}
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

fn range_length(range: &Range<usize>) -> Result<usize, Error> {
    range
        .end
        .checked_sub(range.start)
        .ok_or(Error::Kernel(abi::Error::InvalidArgument))
}

fn decode_range(start: u64, length: u64) -> Result<Range<usize>, Error> {
    let end = start.checked_add(length).ok_or(Error::Protocol)?;
    if start == 0 || length == 0 || start & 0xfff != 0 || end & 0xfff != 0 {
        return Err(Error::Protocol);
    }
    Ok(usize::try_from(start).map_err(|_| Error::Protocol)?
        ..usize::try_from(end).map_err(|_| Error::Protocol)?)
}

/// Persistent mapping of a frame range in the current Task accessed via volatile pointer operations.
///
/// Using raw pointer reads and writes avoids forming Rust slice references over frames that may
/// simultaneously be mapped in another Task or accessible to a DMA device.
pub struct MappedPages {
    inner: MappedInner,
}

#[cfg(all(feature = "program", target_os = "none"))]
struct MappedInner {
    mapping: Mapping<'static>,
    writable: bool,
}

#[cfg(not(all(feature = "program", target_os = "none")))]
enum MappedInner {}

impl MappedPages {
    /// Changes permissions through this mapping's retained authority.
    pub fn protect(&mut self, permissions: Permissions) -> Result<(), Error> {
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            self.inner.mapping.protect(permissions)?;
            self.inner.writable = permissions == Permissions::ReadWrite;
            Ok(())
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            let _ = permissions;
            match self.inner {}
        }
    }

    /// Atomically compares and exchanges an aligned u32 within a writable mapping.
    pub fn compare_exchange_u32(
        &self,
        offset: usize,
        expected: u32,
        value: u32,
    ) -> Result<u32, Error> {
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            if !self.inner.writable
                || !offset.is_multiple_of(4)
                || offset.checked_add(4).is_none_or(|end| end > self.len())
            {
                return Err(Error::Kernel(abi::Error::InvalidArgument));
            }
            let start = self
                .inner
                .mapping
                .range
                .as_ref()
                .ok_or(Error::Protocol)?
                .start;
            let word = (start + offset) as *const core::sync::atomic::AtomicU32;
            // SAFETY: The live writable mapping retains this aligned, bounds-checked word; shared accesses are atomic.
            Ok(unsafe {
                (*word)
                    .compare_exchange(
                        expected,
                        value,
                        core::sync::atomic::Ordering::AcqRel,
                        core::sync::atomic::Ordering::Acquire,
                    )
                    .unwrap_or_else(|previous| previous)
            })
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            let _ = (offset, expected, value);
            match self.inner {}
        }
    }

    /// Maps `count` pages starting at `offset` of `frames` into the current Task.
    pub fn map(
        frames: &Handle<FrameAllocation>,
        offset: u64,
        count: u64,
        permissions: Permissions,
    ) -> Result<Self, Error> {
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            let expected = count
                .checked_mul(4096)
                .filter(|bytes| *bytes != 0)
                .and_then(|bytes| usize::try_from(bytes).ok())
                .ok_or(Error::Kernel(abi::Error::InvalidArgument))?;
            let mapping = crate::process::task().map(frames, offset, count, None, permissions)?;
            let range = mapping.range().ok_or(Error::Protocol)?;
            if range.len() != expected {
                return Err(Error::Protocol);
            }
            Ok(Self {
                inner: MappedInner {
                    mapping,
                    writable: permissions.writable(),
                },
            })
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            let _ = (frames, offset, count, permissions);
            Err(Error::Kernel(abi::Error::Unsupported))
        }
    }

    /// Byte length of the active mapping, or zero after [`Self::unmap`].
    pub fn len(&self) -> usize {
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            self.inner.mapping.range.as_ref().map_or(0, Range::len)
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            match self.inner {}
        }
    }

    /// Returns whether the mapping has zero active bytes.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns whether the mapping is writable.
    pub fn is_writable(&self) -> bool {
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            self.inner.writable
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            match self.inner {}
        }
    }

    /// Copies bytes from `offset` of this mapping to `destination_offset` of `destination` mapping.
    pub fn copy_to(
        &self,
        offset: usize,
        destination: &Self,
        destination_offset: usize,
        length: usize,
    ) -> Result<(), Error> {
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            if !destination.inner.writable {
                return Err(Error::Kernel(abi::Error::Denied));
            }
            let src_range = self
                .inner
                .mapping
                .range
                .as_ref()
                .ok_or(Error::Kernel(abi::Error::InvalidArgument))?;
            let dst_range = destination
                .inner
                .mapping
                .range
                .as_ref()
                .ok_or(Error::Kernel(abi::Error::InvalidArgument))?;
            if offset
                .checked_add(length)
                .is_none_or(|end| end > src_range.len())
                || destination_offset
                    .checked_add(length)
                    .is_none_or(|end| end > dst_range.len())
            {
                return Err(Error::Kernel(abi::Error::InvalidArgument));
            }
            if length == 0 {
                return Ok(());
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
            let src = src_range.start + offset;
            let dst = dst_range.start + destination_offset;
            // SAFETY: Both source and destination ranges are bounds-checked against valid mapped pages,
            // destination is verified writable, and ordering fences enforce memory visibility.
            unsafe {
                core::ptr::copy(src as *const u8, dst as *mut u8, length);
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            let _ = (offset, destination, destination_offset, length);
            match self.inner {}
        }
    }

    /// Explicitly removes the mapping from the current Task.
    pub fn unmap(&mut self) -> Result<(), Error> {
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            self.inner.mapping.unmap()?;
            self.inner.writable = false;
            Ok(())
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            match self.inner {}
        }
    }

    /// Copies bytes from `offset` of the mapped pages into `output` using volatile loads.
    pub fn read(&self, offset: usize, output: &mut [u8]) -> Result<(), Error> {
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            let Some(range) = self.inner.mapping.range.as_ref() else {
                return Err(Error::Kernel(abi::Error::InvalidArgument));
            };
            let end = offset
                .checked_add(output.len())
                .ok_or(Error::Kernel(abi::Error::InvalidArgument))?;
            if end > range.len() {
                return Err(Error::Kernel(abi::Error::InvalidArgument));
            }
            if output.is_empty() {
                return Ok(());
            }
            let addr = range.start + offset;
            let rest = output;
            if rest.len() == 2 && addr.is_multiple_of(2) {
                // SAFETY: The checked range contains one aligned u16. A single load
                // preserves the access width of shared device queue indices.
                let word = unsafe { core::ptr::read_volatile(addr as *const u16) };
                rest.copy_from_slice(&word.to_ne_bytes());
                core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
                return Ok(());
            }
            if rest.len() == 4 && addr.is_multiple_of(4) {
                // SAFETY: The checked range contains one aligned u32.
                let word = unsafe { core::ptr::read_volatile(addr as *const u32) };
                rest.copy_from_slice(&word.to_ne_bytes());
                core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
                return Ok(());
            }
            // SAFETY: `mapping` keeps `range.start..range.end` readable in the current Task,
            // `end <= range.len()` bounds the read, and `output: &mut [u8]` cannot overlap
            // shared mapped pages.
            unsafe {
                core::ptr::copy_nonoverlapping(addr as *const u8, rest.as_mut_ptr(), rest.len());
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
            Ok(())
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            let _ = (offset, output);
            match self.inner {}
        }
    }

    /// Copies `input` into `offset` of the mapped pages using volatile stores.
    pub fn write(&self, offset: usize, input: &[u8]) -> Result<(), Error> {
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            if !self.inner.writable {
                return Err(Error::Kernel(abi::Error::Denied));
            }
            let Some(range) = self.inner.mapping.range.as_ref() else {
                return Err(Error::Kernel(abi::Error::InvalidArgument));
            };
            let end = offset
                .checked_add(input.len())
                .ok_or(Error::Kernel(abi::Error::InvalidArgument))?;
            if end > range.len() {
                return Err(Error::Kernel(abi::Error::InvalidArgument));
            }
            if input.is_empty() {
                return Ok(());
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
            let addr = range.start + offset;
            let rest = input;
            if rest.len() == 2 && addr.is_multiple_of(2) {
                let word = u16::from_ne_bytes(rest.try_into().unwrap());
                // SAFETY: The checked writable range contains one aligned u16.
                unsafe { core::ptr::write_volatile(addr as *mut u16, word) };
                return Ok(());
            }
            if rest.len() == 4 && addr.is_multiple_of(4) {
                let word = u32::from_ne_bytes(rest.try_into().unwrap());
                // SAFETY: The checked writable range contains one aligned u32.
                unsafe { core::ptr::write_volatile(addr as *mut u32, word) };
                return Ok(());
            }
            // SAFETY: `mapping` keeps `range.start..range.end` writable in the current Task,
            // `end <= range.len()` bounds the write, and `input: &[u8]` cannot overlap
            // shared mapped pages.
            unsafe {
                core::ptr::copy_nonoverlapping(rest.as_ptr(), addr as *mut u8, rest.len());
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
            Ok(())
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            let _ = (offset, input);
            match self.inner {}
        }
    }

    /// Copies mapped bytes directly to another Task through its checked memory interface.
    pub fn write_to_task(
        &self,
        offset: usize,
        target: &Handle<Task>,
        address: usize,
        length: usize,
    ) -> Result<(), Error> {
        self.copy_task(offset, target, address, length, false)
    }

    /// Copies another Task's memory directly into the writable mapping.
    pub fn read_from_task(
        &self,
        offset: usize,
        target: &Handle<Task>,
        address: usize,
        length: usize,
    ) -> Result<(), Error> {
        self.copy_task(offset, target, address, length, true)
    }

    fn copy_task(
        &self,
        offset: usize,
        target: &Handle<Task>,
        address: usize,
        length: usize,
        into_mapping: bool,
    ) -> Result<(), Error> {
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            let range = self
                .inner
                .mapping
                .range
                .as_ref()
                .ok_or(Error::Kernel(abi::Error::InvalidState))?;
            if offset
                .checked_add(length)
                .is_none_or(|end| end > range.len())
            {
                return Err(Error::Kernel(abi::Error::InvalidArgument));
            }
            if into_mapping && !self.inner.writable {
                return Err(Error::Kernel(abi::Error::Denied));
            }
            // SAFETY: The mapping retains the checked local range throughout this synchronous copy.
            // The kernel validates target addresses and accesses backing frames without creating references.
            unsafe {
                target.borrow().invoke(
                    if into_mapping {
                        task::READ_MEMORY
                    } else {
                        task::WRITE_MEMORY
                    },
                    [
                        address as u64,
                        (range.start + offset) as u64,
                        length as u64,
                        0,
                        0,
                    ],
                )
            }?;
            Ok(())
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            let _ = (offset, target, address, length, into_mapping);
            match self.inner {}
        }
    }

    pub fn copy_to_attached_guest(
        &self,
        offset: usize,
        guest_address: usize,
        length: usize,
    ) -> Result<(), Error> {
        if length == 0 {
            return Ok(());
        }
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            let range = self
                .inner
                .mapping
                .range
                .as_ref()
                .ok_or(Error::Kernel(abi::Error::InvalidState))?;
            if offset
                .checked_add(length)
                .is_none_or(|end| end > range.len())
            {
                return Err(Error::Kernel(abi::Error::InvalidArgument));
            }
            let end = guest_address
                .checked_add(length)
                .ok_or(Error::Kernel(abi::Error::BadAddress))?;
            if guest_address < 0x1000 || end > abi::restricted::RESTRICTED_END as usize {
                return Err(Error::Kernel(abi::Error::BadAddress));
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
            // SAFETY: The local mapping range and guest virtual address bounds are verified,
            // and Release fences ensure visibility across guest/supervisor spaces.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    (range.start + offset) as *const u8,
                    guest_address as *mut u8,
                    length,
                );
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
            Ok(())
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            let _ = (offset, guest_address, length);
            Err(Error::Kernel(abi::Error::Unsupported))
        }
    }

    pub fn copy_from_attached_guest(
        &self,
        offset: usize,
        guest_address: usize,
        length: usize,
    ) -> Result<(), Error> {
        if length == 0 {
            return Ok(());
        }
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            if !self.inner.writable {
                return Err(Error::Kernel(abi::Error::Denied));
            }
            let range = self
                .inner
                .mapping
                .range
                .as_ref()
                .ok_or(Error::Kernel(abi::Error::InvalidState))?;
            if offset
                .checked_add(length)
                .is_none_or(|end| end > range.len())
            {
                return Err(Error::Kernel(abi::Error::InvalidArgument));
            }
            let end = guest_address
                .checked_add(length)
                .ok_or(Error::Kernel(abi::Error::BadAddress))?;
            if guest_address < 0x1000 || end > abi::restricted::RESTRICTED_END as usize {
                return Err(Error::Kernel(abi::Error::BadAddress));
            }
            // SAFETY: The local writable mapping range and guest virtual address bounds are verified.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    guest_address as *const u8,
                    (range.start + offset) as *mut u8,
                    length,
                );
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
            Ok(())
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            let _ = (offset, guest_address, length);
            Err(Error::Kernel(abi::Error::Unsupported))
        }
    }

    /// Writes `length` zero bytes starting at `offset` using volatile stores.
    pub fn zero(&self, offset: usize, length: usize) -> Result<(), Error> {
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            if !self.inner.writable {
                return Err(Error::Kernel(abi::Error::Denied));
            }
            let Some(range) = self.inner.mapping.range.as_ref() else {
                return Err(Error::Kernel(abi::Error::InvalidArgument));
            };
            let end = offset
                .checked_add(length)
                .ok_or(Error::Kernel(abi::Error::InvalidArgument))?;
            if end > range.len() {
                return Err(Error::Kernel(abi::Error::InvalidArgument));
            }
            if length == 0 {
                return Ok(());
            }
            let mut addr = range.start + offset;
            let mut remaining = length;
            while remaining > 0 && addr & 7 != 0 {
                // SAFETY: `addr < base + len` lies within the active writable mapping.
                unsafe { core::ptr::write_volatile(addr as *mut u8, 0) };
                addr += 1;
                remaining -= 1;
            }
            while remaining >= 8 {
                // SAFETY: `addr` is 8-byte aligned and `addr + 8 <= base + len` lies within
                // the active writable mapping in the current Task.
                unsafe { core::ptr::write_volatile(addr as *mut u64, 0) };
                addr += 8;
                remaining -= 8;
            }
            while remaining > 0 {
                // SAFETY: `addr < base + len` lies within the active writable mapping.
                unsafe { core::ptr::write_volatile(addr as *mut u8, 0) };
                addr += 1;
                remaining -= 1;
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
            Ok(())
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            let _ = (offset, length);
            match self.inner {}
        }
    }
}

/// Writable mapped page backed by aligned 64-bit atomic words.
pub struct AtomicPageWriter {
    inner: AtomicWriterInner,
}

/// Read-only mapped view of one page accessed through aligned 64-bit loads.
pub struct AtomicPageReader {
    inner: AtomicReaderInner,
}

#[cfg(all(feature = "program", target_os = "none"))]
struct AtomicWriterInner {
    _mapping: Mapping<'static>,
    base: usize,
}

#[cfg(not(all(feature = "program", target_os = "none")))]
enum AtomicWriterInner {}

#[cfg(all(feature = "program", target_os = "none"))]
struct AtomicReaderInner {
    _mapping: Mapping<'static>,
    base: usize,
}

#[cfg(not(all(feature = "program", target_os = "none")))]
enum AtomicReaderInner {}

impl AtomicPageWriter {
    /// Allocates one page and returns a writable mapping and transferable handle.
    pub fn new() -> Result<(Self, Handle<FrameAllocation>), Error> {
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            let task = crate::process::task();
            let raw = task.allocate(
                1,
                Rights::READ_WRITE
                    .union(Rights::MAP)
                    .union(Rights::TRANSFER)
                    .union(Rights::DUPLICATE),
            )?;
            let mapping = task.map(&raw, 0, 1, None, Permissions::ReadWrite)?;
            let range = mapping.range().ok_or(Error::Protocol)?;
            if range.len() != 4096 {
                return Err(Error::Protocol);
            }
            let shared = raw;
            Ok((
                Self {
                    inner: AtomicWriterInner {
                        _mapping: mapping,
                        base: range.start,
                    },
                },
                shared,
            ))
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            Err(Error::Kernel(abi::Error::Unsupported))
        }
    }

    /// Maps the first page of `frames` writable for atomic access.
    pub fn map(frames: &Handle<FrameAllocation>) -> Result<Self, Error> {
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            let mapping = crate::process::task().map(frames, 0, 1, None, Permissions::ReadWrite)?;
            let range = mapping.range().ok_or(Error::Protocol)?;
            Ok(Self {
                inner: AtomicWriterInner {
                    _mapping: mapping,
                    base: range.start,
                },
            })
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            let _ = frames;
            Err(Error::Kernel(abi::Error::Unsupported))
        }
    }

    /// Exchanges an aligned word only if it still equals `expected`, returning the observed word.
    pub fn compare_exchange_u64(&self, index: usize, expected: u64, value: u64) -> Option<u64> {
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            if index >= 512 {
                return None;
            }
            let ptr = (self.inner.base + index * 8) as *const core::sync::atomic::AtomicU64;
            // SAFETY: The writable mapping retains the aligned word, and index bounds its address.
            Some(unsafe {
                (*ptr)
                    .compare_exchange(
                        expected,
                        value,
                        core::sync::atomic::Ordering::AcqRel,
                        core::sync::atomic::Ordering::Acquire,
                    )
                    .unwrap_or_else(|observed| observed)
            })
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            let _ = (index, expected, value);
            match self.inner {}
        }
    }

    /// Reads the 64-bit word at `index` (`0..512`).
    pub fn load_u64(&self, index: usize) -> Option<u64> {
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            if index >= 512 {
                return None;
            }
            let ptr = (self.inner.base + index * 8) as *const core::sync::atomic::AtomicU64;
            // SAFETY: _mapping keeps one 4 KiB page mapped ReadWrite in the current Task,
            // and all access through this interface uses aligned atomic words.
            Some(unsafe { (*ptr).load(core::sync::atomic::Ordering::Acquire) })
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            let _ = index;
            match self.inner {}
        }
    }

    /// Writes `value` to the 64-bit word at `index` (`0..512`).
    pub fn store_u64(&self, index: usize, value: u64) -> bool {
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            if index >= 512 {
                return false;
            }
            let ptr = (self.inner.base + index * 8) as *const core::sync::atomic::AtomicU64;
            // SAFETY: Same as load_u64; index < 512 keeps the 8-byte-aligned word in bounds.
            unsafe { (*ptr).store(value, core::sync::atomic::Ordering::Release) };
            true
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            let _ = (index, value);
            match self.inner {}
        }
    }
}

impl AtomicPageReader {
    /// Maps the first page of `frames` read-only in the current Task.
    pub fn new(frames: &Handle<FrameAllocation>) -> Result<Self, Error> {
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            if frames.frames()? == 0 {
                return Err(Error::Kernel(abi::Error::InvalidArgument));
            }
            let mapping = crate::process::task().map(frames, 0, 1, None, Permissions::ReadOnly)?;
            let range = mapping.range().ok_or(Error::Protocol)?;
            if range.len() != 4096 {
                return Err(Error::Protocol);
            }
            Ok(Self {
                inner: AtomicReaderInner {
                    _mapping: mapping,
                    base: range.start,
                },
            })
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            let _ = frames;
            Err(Error::Kernel(abi::Error::Unsupported))
        }
    }

    /// Performs an acquire-ordered 64-bit load of the word at `index` (`0..512`).
    pub fn load_u64(&self, index: usize) -> Option<u64> {
        #[cfg(all(feature = "program", target_os = "none"))]
        {
            if index >= 512 {
                return None;
            }
            let address = self.inner.base + index * 8;
            let value: u64;
            #[cfg(target_arch = "riscv64")]
            // SAFETY: _mapping keeps one 4 KiB page mapped ReadOnly in the current Task,
            // and index < 512 selects an 8-byte-aligned u64 within that page.
            unsafe {
                core::arch::asm!(
                    "ld {out}, 0({addr})",
                    addr = in(reg) address,
                    out = lateout(reg) value,
                    options(nostack, preserves_flags),
                );
            }
            #[cfg(target_arch = "loongarch64")]
            // SAFETY: _mapping keeps one 4 KiB page mapped ReadOnly in the current Task,
            // and index < 512 selects an 8-byte-aligned u64 within that page.
            unsafe {
                core::arch::asm!(
                    "ld.d {out}, {addr}, 0",
                    addr = in(reg) address,
                    out = lateout(reg) value,
                    options(nostack, preserves_flags),
                );
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
            Some(value)
        }
        #[cfg(not(all(feature = "program", target_os = "none")))]
        {
            let _ = index;
            match self.inner {}
        }
    }
}

/// A batch stops at its first error; the preceding operations remain committed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BatchError {
    pub error: Error,
    pub completed: usize,
}

impl crate::process::SupervisedTask {
    /// Maps fixed-address ranges. Successful mappings live until explicitly unmapped.
    pub fn map_batch(&self, requests: &[MapRequest]) -> Result<(), BatchError> {
        invoke_batch(
            self.task(),
            task::MAP_BATCH,
            requests.iter().map(|request| request.encode()),
        )
    }

    pub fn protect_batch(&self, requests: &[ProtectRequest]) -> Result<(), BatchError> {
        invoke_batch(
            self.task(),
            task::PROTECT_BATCH,
            requests.iter().map(|request| request.encode()),
        )
    }
}

fn invoke_batch<const SIZE: usize>(
    target: &Handle<Task>,
    method: u64,
    requests: impl ExactSizeIterator<Item = [u8; SIZE]>,
) -> Result<(), BatchError> {
    let count = requests.len();
    if count > MAX_BATCH {
        return Err(BatchError {
            error: Error::Kernel(abi::Error::InvalidArgument),
            completed: 0,
        });
    }
    let mut bytes = [[0; SIZE]; MAX_BATCH];
    for (output, request) in bytes.iter_mut().zip(requests) {
        *output = request;
    }
    // SAFETY: The encoded input stays borrowed throughout the synchronous batch call.
    let result = unsafe {
        crate::call::invoke_return(
            target.borrow().raw(),
            method,
            [
                if count == 0 { 0 } else { bytes.as_ptr() as u64 },
                count as u64,
                0,
                0,
                0,
            ],
        )
    };
    let completed = usize::try_from(result.values[0]).unwrap_or(usize::MAX);
    if completed > count || result.values[1] != 0 || result.status == 0 && completed != count {
        return Err(BatchError {
            error: Error::Protocol,
            completed: 0,
        });
    }
    crate::call::check(result)
        .map(|_| ())
        .map_err(|error| BatchError { error, completed })
}
