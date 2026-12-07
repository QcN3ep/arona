// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Primitive hardware address/error types and raw mapped virtual-memory access.

use core::sync::atomic::AtomicU64;

use super::mmu::{MmuError, PAGE_SIZE, PAGE_WORDS};
use super::{BindError, Slot};

static SLOT: Slot<&'static dyn MemoryAccess> = Slot::new();

pub fn bind(memory: &'static dyn MemoryAccess) -> Result<(), BindError> {
    SLOT.bind(memory)
}

pub fn memory() -> &'static dyn MemoryAccess {
    SLOT.get()
}

/// Interval `[start, end)` of physical byte addresses; a valid interval must satisfy `start < end`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PhysRange {
    pub start: u64,
    pub end: u64,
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
pub enum MemoryError {
    AccessConflict,
    AlreadyInitialized,
    AlreadyMapped,
    NotMapped,
    NotInitialized,
    InvalidFrame,
    InvalidRequest,
    InUse,
    NoMemory,
    ReferenceOverflow,
    Unsupported,
    Mmu(MmuError),
}

impl From<MmuError> for MemoryError {
    fn from(error: MmuError) -> Self {
        Self::Mmu(error)
    }
}

/// Raw accessors for already-mapped virtual normal-memory pages.
///
/// # Safety
///
/// Callers must retain valid normal-memory mappings covering the accessed ranges and exclude conflicting Rust references or concurrent non-atomic accesses.
pub trait MemoryAccess: Sync {
    /// # Safety
    ///
    /// Retain the readable normal-memory mapping and exclude conflicting references during access.
    fn read_mapped_bytes(
        &self,
        address: usize,
        offset: usize,
        bytes: &mut [u8],
    ) -> Result<(), MmuError>;

    /// # Safety
    ///
    /// Retain the writable normal-memory mapping and exclude conflicting references during access.
    fn write_mapped_bytes(
        &self,
        address: usize,
        offset: usize,
        bytes: &[u8],
    ) -> Result<(), MmuError>;

    /// Copies bytes between retained normal-memory page mappings.
    ///
    /// # Safety
    ///
    /// Retain the readable source and writable destination normal-memory mappings, ensure distinct `source` and `destination` page addresses do not map overlapping physical memory, and exclude conflicting references during access.
    fn copy_mapped_bytes(
        &self,
        source: usize,
        source_offset: usize,
        destination: usize,
        destination_offset: usize,
        length: usize,
    ) -> Result<(), MmuError>;

    /// # Safety
    ///
    /// The caller must exclusively own the complete, writable normal memory page.
    fn zero_mapped_frame(&self, address: usize) -> Result<(), MmuError>;

    /// Borrows the atomic words of a mapped normal memory page.
    ///
    /// # Safety
    ///
    /// The page must remain mapped and writable for the borrow. Its contents must not
    /// overlap other Rust references or concurrent non-atomic memory accesses.
    fn mapped_atomic_words(&self, address: usize) -> Result<&[AtomicU64; PAGE_WORDS], MmuError>;

    /// # Safety
    ///
    /// The full normal memory page must remain readable during access.
    fn read_mapped_frame(
        &self,
        address: usize,
        offset: usize,
        words: &mut [u64],
    ) -> Result<(), MmuError>;

    /// # Safety
    ///
    /// The full normal memory page must remain writable during access.
    fn write_mapped_frame(
        &self,
        address: usize,
        offset: usize,
        words: &[u64],
    ) -> Result<(), MmuError>;

    /// Atomically compares and exchanges one aligned 32-bit word at a byte
    /// offset within a mapped normal-memory page.
    ///
    /// Returns `Ok(None)` when the current word differs from `expected`; the
    /// full normal memory page must remain writable during the access.
    ///
    /// # Safety
    ///
    /// Retain the normal-memory mapping and exclude conflicting non-atomic
    /// accesses to the word for the duration of this operation.
    fn compare_exchange_u32(
        &self,
        address: usize,
        byte_offset: usize,
        expected: u32,
        new: u32,
    ) -> Result<Option<u32>, MmuError>;
}
