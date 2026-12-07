// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Raw accessors for retained normal-memory mappings.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use kernel::hardware::{
    memory::MemoryAccess,
    mmu::{MmuError, PAGE_SIZE, PAGE_WORDS},
};

crate::declare_hardware!(
    static MEMORY_ACCESS: ArchMemoryAccess = ArchMemoryAccess => kernel::hardware::memory::bind
);

struct ArchMemoryAccess;

fn check_bytes(offset: usize, length: usize) -> Result<(), MmuError> {
    if offset > PAGE_SIZE || length > PAGE_SIZE - offset {
        Err(MmuError::InvalidRange)
    } else {
        Ok(())
    }
}

fn validate_mapped_frame(address: usize, offset: usize, length: usize) -> Result<(), MmuError> {
    if !kernel::hardware::mmu().is_valid_virtual_address(address) {
        return Err(MmuError::InvalidAddress);
    }
    if !address.is_multiple_of(PAGE_SIZE) {
        return Err(MmuError::InvalidAlignment);
    }
    if offset > PAGE_WORDS || length > PAGE_WORDS - offset {
        return Err(MmuError::InvalidRange);
    }
    Ok(())
}

pub(crate) fn zero_page(address: usize) {
    for offset in (0..PAGE_SIZE).step_by(size_of::<[u64; 8]>()) {
        // SAFETY: The caller owns the writable page exclusively; each store covers eight aligned words within it.
        unsafe { ((address + offset) as *mut [u64; 8]).write([0; 8]) };
    }
}

impl MemoryAccess for ArchMemoryAccess {
    fn read_mapped_bytes(
        &self,
        address: usize,
        offset: usize,
        bytes: &mut [u8],
    ) -> Result<(), MmuError> {
        validate_mapped_frame(address, 0, 0)?;
        check_bytes(offset, bytes.len())?;
        if bytes.is_empty() {
            return Ok(());
        }
        // SAFETY: The caller retains readable normal memory and excludes conflicting references. The destination is an exclusive, disjoint kernel buffer.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (address + offset) as *const u8,
                bytes.as_mut_ptr(),
                bytes.len(),
            );
        }
        Ok(())
    }

    fn write_mapped_bytes(
        &self,
        address: usize,
        offset: usize,
        bytes: &[u8],
    ) -> Result<(), MmuError> {
        validate_mapped_frame(address, 0, 0)?;
        check_bytes(offset, bytes.len())?;
        if bytes.is_empty() {
            return Ok(());
        }
        // SAFETY: The caller retains writable normal memory and excludes conflicting references. The source is a disjoint kernel buffer.
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                (address + offset) as *mut u8,
                bytes.len(),
            );
        }
        Ok(())
    }

    fn copy_mapped_bytes(
        &self,
        source: usize,
        source_offset: usize,
        destination: usize,
        destination_offset: usize,
        length: usize,
    ) -> Result<(), MmuError> {
        validate_mapped_frame(source, 0, 0)?;
        validate_mapped_frame(destination, 0, 0)?;
        check_bytes(source_offset, length)?;
        check_bytes(destination_offset, length)?;
        if length == 0 || (source == destination && source_offset == destination_offset) {
            return Ok(());
        }
        let src = (source + source_offset) as *const u8;
        let dst = (destination + destination_offset) as *mut u8;
        if source == destination {
            // SAFETY: Both ranges lie within the same retained writable normal-memory page, and `ptr::copy` permits overlap.
            unsafe { core::ptr::copy(src, dst, length) };
        } else {
            // SAFETY: Distinct direct-mapped page frames do not overlap, and the caller retains readable source and writable destination mappings.
            unsafe { core::ptr::copy_nonoverlapping(src, dst, length) };
        }
        Ok(())
    }

    fn zero_mapped_frame(&self, address: usize) -> Result<(), MmuError> {
        validate_mapped_frame(address, 0, PAGE_WORDS)?;
        zero_page(address);
        Ok(())
    }

    fn mapped_atomic_words(&self, address: usize) -> Result<&[AtomicU64; PAGE_WORDS], MmuError> {
        validate_mapped_frame(address, 0, PAGE_WORDS)?;
        // SAFETY: The caller retains the writable normal memory mapping and excludes conflicting references and non-atomic accesses for the borrow.
        Ok(unsafe { &*(address as *const [AtomicU64; PAGE_WORDS]) })
    }

    fn read_mapped_frame(
        &self,
        address: usize,
        offset: usize,
        words: &mut [u64],
    ) -> Result<(), MmuError> {
        validate_mapped_frame(address, offset, words.len())?;
        let mut index = 0;
        while index < words.len() {
            let pointer = (address + (offset + index) * size_of::<u64>()) as *const u64;
            // SAFETY: The mapping must remain readable, and the access must not conflict with an active write reference.
            words[index] = unsafe { pointer.read_volatile() };
            index += 1;
        }
        Ok(())
    }

    fn write_mapped_frame(
        &self,
        address: usize,
        offset: usize,
        words: &[u64],
    ) -> Result<(), MmuError> {
        validate_mapped_frame(address, offset, words.len())?;
        let mut index = 0;
        while index < words.len() {
            let pointer = (address + (offset + index) * size_of::<u64>()) as *mut u64;
            // SAFETY: The mapping must remain writable, and the access must not conflict with an active Rust reference.
            unsafe { pointer.write_volatile(words[index]) };
            index += 1;
        }
        Ok(())
    }

    fn compare_exchange_u32(
        &self,
        address: usize,
        byte_offset: usize,
        expected: u32,
        new: u32,
    ) -> Result<Option<u32>, MmuError> {
        if !byte_offset.is_multiple_of(4) || byte_offset > PAGE_SIZE - 4 {
            return Err(MmuError::InvalidAlignment);
        }
        validate_mapped_frame(address, byte_offset / size_of::<u64>(), 1)?;
        let pointer = (address + byte_offset) as *const AtomicU32;
        // SAFETY: The direct-mapped normal page stays valid while the frame access
        // reference is held, and the offset is checked to be one aligned word.
        let result = unsafe { &*pointer }.compare_exchange(
            expected,
            new,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        Ok(result.ok())
    }
}
