// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use core::{
    ops::Range,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
use kernel::{
    hardware::mmu::{
        MAX_PAGE_TABLE_LEVELS, MemoryType, Mmu, MmuError, PAGE_SIZE, PAGE_WORDS, PageAttributes,
        PageMapping, PagePermissions, PageTableEntry, PageTableLayout, PageWalk, TableWindow,
        TlbTag,
    },
    memory::Frame,
};

mod bytes;

const ENTRIES: usize = PAGE_SIZE / size_of::<u64>();
pub(crate) const WINDOW_INDEX: usize = ENTRIES - 1;
pub(crate) const PAGE_TABLE_WINDOW: usize = usize::MAX & !(PAGE_SIZE - 1);

unsafe extern "C" {
    static _kernel_window_table: u64;
}

pub(crate) trait Format: Sync + Sized {
    const VIRTUAL_BITS: u32;
    const DEVICE_MEMORY_TYPE: MemoryType;
    const LEVELS: usize;
    const PHYSICAL_BITS: u32;

    fn encode_table(&self, address: u64) -> u64;
    fn decode_table(&self, entry: u64) -> Result<u64, MmuError>;
    fn encode_mapping(&self, mapping: PageMapping, level: usize) -> Result<u64, MmuError>;
    fn decode_mapping(&self, entry: u64, level: usize) -> Result<PageMapping, MmuError>;
    /// Reports whether a nonzero entry above the base level is a leaf mapping rather than a table.
    fn is_mapping(entry: u64, level: usize) -> bool;
    fn switch_root(&self, root: Frame, tag: Option<&TlbTag>) -> Result<(), MmuError>;
    fn invalidate_address(&self, address: usize, tag: Option<&TlbTag>);
    fn invalidate_address_space(&self, tag: Option<&TlbTag>);
    fn invalidate_all(&self);
    fn synchronize_code(&self, range: Range<usize>) -> Result<(), MmuError>;
    fn synchronize_frame(&self, frame: Frame) -> Result<(), MmuError>;
    fn with_table<T>(
        &self,
        address: u64,
        operation: impl FnOnce(&mut PageTable) -> T,
    ) -> Result<T, MmuError> {
        self.with_frame(address, PagePermissions::ReadWrite, |address| {
            // SAFETY: The window must exclusively map the complete writable page frame.
            operation(unsafe { &mut *(address as *mut PageTable) })
        })
    }
    #[inline(always)]
    fn with_frame<T>(
        &self,
        address: u64,
        permissions: PagePermissions,
        operation: impl FnOnce(usize) -> T,
    ) -> Result<T, MmuError> {
        validate_physical::<Self>(address)?;
        let _access = lock_memory();
        let entry = self.encode_mapping(
            PageMapping {
                physical_address: address,
                attributes: PageAttributes {
                    permissions,
                    memory_type: MemoryType::Normal,
                    user_accessible: false,
                    global: false,
                },
            },
            0,
        )?;
        let table = core::ptr::addr_of_mut!(PAGE_TABLE_WINDOW_TABLE);
        // SAFETY: The physical access window lock must be held.
        unsafe {
            if (*table).read(WINDOW_INDEX) != 0 {
                return Err(MmuError::InvalidTable);
            }
            (*table).write(WINDOW_INDEX, entry);
        }
        self.invalidate_address(PAGE_TABLE_WINDOW, None);
        let result = operation(PAGE_TABLE_WINDOW);
        // SAFETY: The physical access window lock must be held.
        unsafe { (*table).write(WINDOW_INDEX, 0) };
        self.invalidate_address(PAGE_TABLE_WINDOW, None);
        Ok(result)
    }
}

#[repr(C, align(4096))]
pub(crate) struct PageTable {
    entries: [u64; ENTRIES],
}

#[used]
#[unsafe(link_section = ".boot_tables.window")]
pub(crate) static mut PAGE_TABLE_WINDOW_TABLE: PageTable = PageTable::new();

static MEMORY_ACCESS_LOCK: AtomicBool = AtomicBool::new(false);

pub(crate) struct AsidState {
    pub initialized: bool,
    pub max_asid: u16,
    generation: u64,
    next_asid: u16,
}

pub(crate) enum TlbFlush {
    None,
    AddressSpace,
    NonGlobal,
    All,
}

impl AsidState {
    pub const fn new() -> Self {
        Self {
            initialized: false,
            max_asid: 0,
            generation: 1,
            next_asid: 1,
        }
    }

    pub fn current(&self, tag: &TlbTag) -> Option<u16> {
        let raw = tag.load();
        let asid = raw as u16;
        (raw >> 16 == self.generation && asid != 0 && asid <= self.max_asid).then_some(asid)
    }

    pub fn assign(&mut self, tag: Option<&TlbTag>) -> (u16, TlbFlush) {
        if self.max_asid == 0 {
            return (0, TlbFlush::All);
        }
        let Some(tag) = tag else {
            return (0, TlbFlush::AddressSpace);
        };
        if let Some(asid) = self.current(tag) {
            return (asid, TlbFlush::None);
        }
        let (asid, flush) = if self.next_asid != 0 && self.next_asid <= self.max_asid {
            let asid = self.next_asid;
            // Zero represents exhaustion when every 16-bit ASID is implemented.
            self.next_asid = asid.checked_add(1).unwrap_or(0);
            (asid, TlbFlush::AddressSpace)
        } else {
            self.generation += 1;
            self.next_asid = 2;
            (1, TlbFlush::NonGlobal)
        };
        tag.store((self.generation << 16) | u64::from(asid));
        (asid, flush)
    }
}

pub(crate) struct MemoryAccessGuard;

pub(crate) fn lock_memory() -> MemoryAccessGuard {
    while MEMORY_ACCESS_LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    MemoryAccessGuard
}

impl Drop for MemoryAccessGuard {
    fn drop(&mut self) {
        MEMORY_ACCESS_LOCK.store(false, Ordering::Release);
    }
}

impl PageTable {
    const fn new() -> Self {
        Self {
            entries: [0; ENTRIES],
        }
    }

    pub(crate) fn read(&self, index: usize) -> u64 {
        // SAFETY: index must be within the page table, and hardware and other processors must not modify the entry concurrently.
        unsafe { (&raw const self.entries[index]).read_volatile() }
    }

    pub(crate) fn write(&mut self, index: usize, entry: u64) {
        // SAFETY: index must be within the exclusive page table; the entry is committed as an aligned, full 64-bit store.
        unsafe { (&raw mut self.entries[index]).write_volatile(entry) }
    }
}

pub(crate) fn window_table_physical() -> u64 {
    // SAFETY: The linker emits this physical address as one immutable word in kernel rodata.
    unsafe { _kernel_window_table }
}

pub(crate) fn read_frame<F: Format>(
    format: &F,
    address: u64,
    offset: usize,
    words: &mut [u64],
) -> Result<(), MmuError> {
    if offset > ENTRIES || words.len() > ENTRIES - offset {
        return Err(MmuError::InvalidRange);
    }
    format.with_frame(address, PagePermissions::ReadOnly, |address| {
        // SAFETY: The window must map the complete page frame read-only, and no write reference may conflict during access.
        let page = unsafe { &*(address as *const PageTable) };
        for (index, word) in words.iter_mut().enumerate() {
            *word = page.read(offset + index);
        }
    })
}

pub(crate) fn write_frame<F: Format>(
    format: &F,
    address: u64,
    offset: usize,
    words: &[u64],
) -> Result<(), MmuError> {
    if offset > ENTRIES || words.len() > ENTRIES - offset {
        return Err(MmuError::InvalidRange);
    }
    format.with_table(address, |page| {
        for (index, word) in words.iter().enumerate() {
            page.write(offset + index, *word);
        }
    })
}

fn validate_mapped_frame(
    mmu: &dyn Mmu,
    address: usize,
    offset: usize,
    length: usize,
) -> Result<(), MmuError> {
    if !mmu.is_valid_virtual_address(address) {
        return Err(MmuError::InvalidAddress);
    }
    if !address.is_multiple_of(PAGE_SIZE) {
        return Err(MmuError::InvalidAlignment);
    }
    if offset > ENTRIES || length > ENTRIES - offset {
        return Err(MmuError::InvalidRange);
    }
    Ok(())
}

pub(crate) fn read_mapped_frame(
    mmu: &dyn Mmu,
    address: usize,
    offset: usize,
    words: &mut [u64],
) -> Result<(), MmuError> {
    validate_mapped_frame(mmu, address, offset, words.len())?;
    let _access = lock_memory();
    let mut index = 0;
    while index < words.len() {
        let pointer = (address + (offset + index) * size_of::<u64>()) as *const u64;
        // SAFETY: The mapping must remain readable, and the access must not conflict with an active write reference.
        words[index] = unsafe { pointer.read_volatile() };
        index += 1;
    }
    Ok(())
}

pub(crate) fn write_mapped_frame(
    mmu: &dyn Mmu,
    address: usize,
    offset: usize,
    words: &[u64],
) -> Result<(), MmuError> {
    validate_mapped_frame(mmu, address, offset, words.len())?;
    let _access = lock_memory();
    let mut index = 0;
    while index < words.len() {
        let pointer = (address + (offset + index) * size_of::<u64>()) as *mut u64;
        // SAFETY: The mapping must remain writable, and the access must not conflict with an active Rust reference.
        unsafe { pointer.write_volatile(words[index]) };
        index += 1;
    }
    Ok(())
}

pub(crate) fn zero_mapped_frame(mmu: &dyn Mmu, address: usize) -> Result<(), MmuError> {
    validate_mapped_frame(mmu, address, 0, ENTRIES)?;
    let _access = lock_memory();
    zero_page(address);
    Ok(())
}

pub(crate) fn mapped_atomic_words(
    mmu: &dyn Mmu,
    address: usize,
) -> Result<&[AtomicU64; PAGE_WORDS], MmuError> {
    validate_mapped_frame(mmu, address, 0, PAGE_WORDS)?;
    // SAFETY: The caller retains the writable normal memory mapping and excludes conflicting references and non-atomic accesses for the borrow.
    Ok(unsafe { &*(address as *const [AtomicU64; PAGE_WORDS]) })
}

pub(crate) fn zero_page(address: usize) {
    for offset in (0..PAGE_SIZE).step_by(size_of::<[u64; 8]>()) {
        // SAFETY: The caller owns the writable page exclusively; each store covers eight aligned words within it.
        unsafe { ((address + offset) as *mut [u64; 8]).write([0; 8]) };
    }
}

pub(crate) fn compare_exchange_u32(
    mmu: &dyn Mmu,
    address: usize,
    byte_offset: usize,
    expected: u32,
    new: u32,
) -> Result<Option<u32>, MmuError> {
    if !byte_offset.is_multiple_of(4) || byte_offset > PAGE_SIZE - 4 {
        return Err(MmuError::InvalidAlignment);
    }
    validate_mapped_frame(mmu, address, byte_offset / size_of::<u64>(), 1)?;
    let _access = lock_memory();
    let pointer = (address + byte_offset) as *const core::sync::atomic::AtomicU32;
    // SAFETY: The direct-mapped normal page stays valid while the frame access
    // reference is held, and the offset is checked to be one aligned word.
    let result = unsafe { &*pointer }.compare_exchange(
        expected,
        new,
        core::sync::atomic::Ordering::AcqRel,
        core::sync::atomic::Ordering::Acquire,
    );
    Ok(result.ok())
}

pub(crate) fn validate_physical<F: Format>(address: u64) -> Result<(), MmuError> {
    if address >= 1 << F::PHYSICAL_BITS {
        return Err(MmuError::InvalidAddress);
    }
    if !address.is_multiple_of(PAGE_SIZE as u64) {
        return Err(MmuError::InvalidAlignment);
    }
    Ok(())
}

pub(crate) fn is_canonical(address: usize, bits: u32) -> bool {
    (((address as i64) << (64 - bits)) >> (64 - bits)) as usize == address
}

pub(crate) fn validate_code_range(
    range: &core::ops::Range<usize>,
    bits: u32,
) -> Result<(), MmuError> {
    if range.start > range.end {
        return Err(MmuError::InvalidRange);
    }
    if range.is_empty() {
        return Ok(());
    }
    if !is_canonical(range.start, bits)
        || !is_canonical(range.end - 1, bits)
        || (range.start >> (bits - 1)) != ((range.end - 1) >> (bits - 1))
    {
        return Err(MmuError::InvalidAddress);
    }
    Ok(())
}

pub(crate) fn layout<F: Format>() -> PageTableLayout {
    PageTableLayout {
        levels: F::LEVELS,
        index_bits: 9,
        window: TableWindow {
            virtual_address: PAGE_TABLE_WINDOW,
            table: Frame::new(window_table_physical()).expect("unaligned table window"),
            level: 1,
        },
    }
}

fn validate_entry<F: Format>(index: usize, level: usize) -> Result<(), MmuError> {
    if index >= ENTRIES || level >= F::LEVELS {
        return Err(MmuError::InvalidRange);
    }
    Ok(())
}

pub(crate) fn read_entry<F: Format>(
    format: &F,
    table: Frame,
    index: usize,
    level: usize,
) -> Result<PageTableEntry, MmuError> {
    validate_entry::<F>(index, level)?;
    let mut words = [0];
    read_frame(format, table.address(), index, &mut words)?;
    decode_entry(format, words[0], level)
}

fn validate_mapped_table<F: Format>(
    address: usize,
    offset: usize,
    length: usize,
) -> Result<(), MmuError> {
    if !is_canonical(address, F::VIRTUAL_BITS) {
        return Err(MmuError::InvalidAddress);
    }
    if !address.is_multiple_of(PAGE_SIZE) {
        return Err(MmuError::InvalidAlignment);
    }
    if offset > ENTRIES || length > ENTRIES - offset {
        return Err(MmuError::InvalidRange);
    }
    Ok(())
}

pub(crate) fn read_mapped_entry<F: Format>(
    format: &F,
    table: usize,
    index: usize,
    level: usize,
) -> Result<PageTableEntry, MmuError> {
    validate_entry::<F>(index, level)?;
    validate_mapped_table::<F>(table, index, 1)?;
    let _access = lock_memory();
    // SAFETY: The caller retains the readable mapped table frame and serializes page table access.
    let entry = unsafe { ((table + index * size_of::<u64>()) as *const u64).read_volatile() };
    decode_entry(format, entry, level)
}

fn verify_kernel_entries<F: Format>(
    format: &F,
    entries: &[u64; ENTRIES / 2],
) -> Result<(), MmuError> {
    for &entry in entries {
        if !matches!(
            decode_entry(format, entry, F::LEVELS - 1)?,
            PageTableEntry::Table(_)
        ) {
            return Err(MmuError::InvalidTable);
        }
    }
    Ok(())
}

pub(crate) fn copy_kernel_entries<F: Format>(
    format: &F,
    source: Frame,
    destination: Frame,
) -> Result<(), MmuError> {
    let mut entries = [0; ENTRIES / 2];
    read_frame(format, source.address(), ENTRIES / 2, &mut entries)?;
    verify_kernel_entries(format, &entries)?;
    write_frame(format, destination.address(), ENTRIES / 2, &entries)
}

pub(crate) fn copy_mapped_kernel_entries<F: Format>(
    format: &F,
    source: usize,
    destination: usize,
) -> Result<(), MmuError> {
    validate_mapped_table::<F>(source, ENTRIES / 2, ENTRIES / 2)?;
    validate_mapped_table::<F>(destination, ENTRIES / 2, ENTRIES / 2)?;
    let mut entries = [0; ENTRIES / 2];
    {
        let _access = lock_memory();
        // SAFETY: The caller retains the readable source root table mapping.
        let src = unsafe { &*(source as *const PageTable) };
        for (index, slot) in entries.iter_mut().enumerate() {
            *slot = src.read(ENTRIES / 2 + index);
        }
    }
    verify_kernel_entries(format, &entries)?;
    let _access = lock_memory();
    // SAFETY: The caller retains the writable destination root table mapping exclusively.
    let dst = unsafe { &mut *(destination as *mut PageTable) };
    for (index, &entry) in entries.iter().enumerate() {
        dst.write(ENTRIES / 2 + index, entry);
    }
    Ok(())
}

fn decode_entry<F: Format>(
    format: &F,
    entry: u64,
    level: usize,
) -> Result<PageTableEntry, MmuError> {
    if entry == 0 {
        Ok(PageTableEntry::Empty)
    } else if level == 0 || F::is_mapping(entry, level) {
        format
            .decode_mapping(entry, level)
            .map(PageTableEntry::Mapping)
    } else {
        let address = format.decode_table(entry)?;
        validate_physical::<F>(address)?;
        Ok(PageTableEntry::Table(
            Frame::new(address).ok_or(MmuError::InvalidAlignment)?,
        ))
    }
}

pub(crate) fn walk_mapped<F: Format>(
    format: &F,
    root: Frame,
    address: usize,
    physical_start: u64,
    mapping: Range<usize>,
) -> Result<PageWalk, MmuError> {
    validate_physical::<F>(root.address())?;
    if !is_canonical(address, F::VIRTUAL_BITS) {
        return Err(MmuError::InvalidAddress);
    }
    let _access = lock_memory();
    let mut walk = PageWalk {
        tables: [None; MAX_PAGE_TABLE_LEVELS],
        level: F::LEVELS - 1,
        entry: PageTableEntry::Empty,
    };
    let mut table = root;
    loop {
        walk.tables[walk.level] = Some(table);
        let slot =
            (address >> (PAGE_SIZE.trailing_zeros() as usize + 9 * walk.level)) & (ENTRIES - 1);
        let offset = table
            .address()
            .checked_sub(physical_start)
            .and_then(|offset| usize::try_from(offset).ok())
            .ok_or(MmuError::InvalidAddress)?;
        let mapped = mapping
            .start
            .checked_add(offset)
            .filter(|mapped| {
                mapped
                    .checked_add(PAGE_SIZE)
                    .is_some_and(|end| end <= mapping.end)
            })
            .ok_or(MmuError::InvalidAddress)?;
        // SAFETY: The supplied mapping covers the validated table page; the access lock excludes software writes.
        let entry = unsafe { ((mapped + slot * size_of::<u64>()) as *const u64).read_volatile() };
        walk.entry = decode_entry(format, entry, walk.level)?;
        match walk.entry {
            PageTableEntry::Table(next) if walk.level > 0 => {
                table = next;
                walk.level -= 1;
            }
            _ => return Ok(walk),
        }
    }
}

fn check_table_empty<F: Format>(
    format: &F,
    page: &PageTable,
    level: usize,
) -> Result<bool, MmuError> {
    for first in (0..ENTRIES).step_by(8) {
        let occupied = page.read(first)
            | page.read(first + 1)
            | page.read(first + 2)
            | page.read(first + 3)
            | page.read(first + 4)
            | page.read(first + 5)
            | page.read(first + 6)
            | page.read(first + 7);
        if occupied != 0 {
            for index in first..first + 8 {
                let entry = page.read(index);
                if entry != 0 {
                    decode_entry(format, entry, level)?;
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

pub(crate) fn table_is_empty<F: Format>(
    format: &F,
    table: Frame,
    level: usize,
) -> Result<bool, MmuError> {
    validate_entry::<F>(0, level)?;
    format.with_frame(table.address(), PagePermissions::ReadOnly, |address| {
        // SAFETY: The window maps the complete table read-only, and page table access is serialized by the caller.
        let page = unsafe { &*(address as *const PageTable) };
        check_table_empty(format, page, level)
    })?
}

pub(crate) fn mapped_table_is_empty<F: Format>(
    format: &F,
    table: usize,
    level: usize,
) -> Result<bool, MmuError> {
    validate_entry::<F>(0, level)?;
    validate_mapped_table::<F>(table, 0, ENTRIES)?;
    let _access = lock_memory();
    // SAFETY: The caller retains the readable mapped table frame and serializes page table access.
    let page = unsafe { &*(table as *const PageTable) };
    check_table_empty(format, page, level)
}

fn encode_entry<F: Format>(
    format: &F,
    level: usize,
    entry: PageTableEntry,
) -> Result<u64, MmuError> {
    match entry {
        PageTableEntry::Empty => Ok(0),
        PageTableEntry::Table(next) if level > 0 => {
            validate_physical::<F>(next.address())?;
            let encoded = format.encode_table(next.address());
            if encoded == 0 {
                return Err(MmuError::InvalidTable);
            }
            Ok(encoded)
        }
        PageTableEntry::Mapping(mapping) if level <= 1 => {
            validate_physical::<F>(mapping.physical_address)?;
            let page_size = PAGE_SIZE << (level * ENTRIES.trailing_zeros() as usize);
            if !mapping.physical_address.is_multiple_of(page_size as u64) {
                return Err(MmuError::InvalidAlignment);
            }
            format.encode_mapping(mapping, level)
        }
        _ => Err(MmuError::InvalidTable),
    }
}

pub(crate) fn write_entry<F: Format>(
    format: &F,
    table: Frame,
    index: usize,
    level: usize,
    entry: PageTableEntry,
) -> Result<(), MmuError> {
    validate_entry::<F>(index, level)?;
    let encoded = encode_entry(format, level, entry)?;
    format.with_table(table.address(), |table| table.write(index, encoded))
}

pub(crate) fn write_mapped_entry<F: Format>(
    format: &F,
    table: usize,
    index: usize,
    level: usize,
    entry: PageTableEntry,
) -> Result<(), MmuError> {
    validate_entry::<F>(index, level)?;
    validate_mapped_table::<F>(table, index, 1)?;
    let encoded = encode_entry(format, level, entry)?;
    let _access = lock_memory();
    // SAFETY: The caller retains the writable mapped table frame and serializes page table access.
    let page = unsafe { &mut *(table as *mut PageTable) };
    page.write(index, encoded);
    Ok(())
}

pub(crate) struct MmuBackend<F>(pub F);

impl<F: Format> Mmu for MmuBackend<F> {
    fn layout(&self) -> PageTableLayout {
        crate::paging::layout::<F>()
    }

    fn read_entry(
        &self,
        table: Frame,
        index: usize,
        level: usize,
    ) -> Result<PageTableEntry, MmuError> {
        crate::paging::read_entry(&self.0, table, index, level)
    }

    fn copy_kernel_entries(&self, source: Frame, destination: Frame) -> Result<(), MmuError> {
        crate::paging::copy_kernel_entries(&self.0, source, destination)
    }

    fn walk_mapped(
        &self,
        root: Frame,
        address: usize,
        physical_start: u64,
        mapping: Range<usize>,
    ) -> Result<PageWalk, MmuError> {
        crate::paging::walk_mapped(&self.0, root, address, physical_start, mapping)
    }

    fn write_entry(
        &self,
        table: Frame,
        index: usize,
        level: usize,
        entry: PageTableEntry,
    ) -> Result<(), MmuError> {
        crate::paging::write_entry(&self.0, table, index, level, entry)
    }

    fn table_is_empty(&self, table: Frame, level: usize) -> Result<bool, MmuError> {
        crate::paging::table_is_empty(&self.0, table, level)
    }

    fn read_mapped_entry(
        &self,
        table: usize,
        index: usize,
        level: usize,
    ) -> Result<PageTableEntry, MmuError> {
        crate::paging::read_mapped_entry(&self.0, table, index, level)
    }

    fn write_mapped_entry(
        &self,
        table: usize,
        index: usize,
        level: usize,
        entry: PageTableEntry,
    ) -> Result<(), MmuError> {
        crate::paging::write_mapped_entry(&self.0, table, index, level, entry)
    }

    fn mapped_table_is_empty(&self, table: usize, level: usize) -> Result<bool, MmuError> {
        crate::paging::mapped_table_is_empty(&self.0, table, level)
    }

    fn copy_mapped_kernel_entries(
        &self,
        source: usize,
        destination: usize,
    ) -> Result<(), MmuError> {
        crate::paging::copy_mapped_kernel_entries(&self.0, source, destination)
    }

    fn read_frame(
        &self,
        physical_address: u64,
        offset: usize,
        words: &mut [u64],
    ) -> Result<(), MmuError> {
        crate::paging::read_frame(&self.0, physical_address, offset, words)
    }

    fn write_frame(
        &self,
        physical_address: u64,
        offset: usize,
        words: &[u64],
    ) -> Result<(), MmuError> {
        crate::paging::write_frame(&self.0, physical_address, offset, words)
    }

    fn read_frame_bytes(
        &self,
        physical: u64,
        offset: usize,
        bytes: &mut [u8],
    ) -> Result<(), MmuError> {
        crate::paging::bytes::read_frame(&self.0, physical, offset, bytes)
    }

    fn write_frame_bytes(
        &self,
        physical: u64,
        offset: usize,
        bytes: &[u8],
    ) -> Result<(), MmuError> {
        crate::paging::bytes::write_frame(&self.0, physical, offset, bytes)
    }

    fn read_mapped_bytes(
        &self,
        address: usize,
        offset: usize,
        bytes: &mut [u8],
    ) -> Result<(), MmuError> {
        crate::paging::bytes::read_mapped(self, address, offset, bytes)
    }

    fn write_mapped_bytes(
        &self,
        address: usize,
        offset: usize,
        bytes: &[u8],
    ) -> Result<(), MmuError> {
        crate::paging::bytes::write_mapped(self, address, offset, bytes)
    }

    fn copy_mapped_bytes(
        &self,
        source: usize,
        source_offset: usize,
        destination: usize,
        destination_offset: usize,
        length: usize,
    ) -> Result<(), MmuError> {
        crate::paging::bytes::copy_mapped(
            self,
            source,
            source_offset,
            destination,
            destination_offset,
            length,
        )
    }

    fn zero_frame(&self, physical_address: u64) -> Result<(), MmuError> {
        self.0.with_frame(
            physical_address,
            PagePermissions::ReadWrite,
            crate::paging::zero_page,
        )
    }

    fn zero_mapped_frame(&self, address: usize) -> Result<(), MmuError> {
        crate::paging::zero_mapped_frame(self, address)
    }

    fn mapped_atomic_words(&self, address: usize) -> Result<&[AtomicU64; PAGE_WORDS], MmuError> {
        crate::paging::mapped_atomic_words(self, address)
    }

    fn read_mapped_frame(
        &self,
        address: usize,
        offset: usize,
        words: &mut [u64],
    ) -> Result<(), MmuError> {
        crate::paging::read_mapped_frame(self, address, offset, words)
    }

    fn write_mapped_frame(
        &self,
        address: usize,
        offset: usize,
        words: &[u64],
    ) -> Result<(), MmuError> {
        crate::paging::write_mapped_frame(self, address, offset, words)
    }

    fn compare_exchange_u32(
        &self,
        address: usize,
        byte_offset: usize,
        expected: u32,
        new: u32,
    ) -> Result<Option<u32>, MmuError> {
        crate::paging::compare_exchange_u32(self, address, byte_offset, expected, new)
    }

    fn device_memory_type(&self) -> MemoryType {
        F::DEVICE_MEMORY_TYPE
    }
    fn is_valid_virtual_address(&self, address: usize) -> bool {
        is_canonical(address, F::VIRTUAL_BITS)
    }
    fn physical_address_bits(&self) -> u32 {
        F::PHYSICAL_BITS
    }
    fn switch_root(&self, root: Frame, tag: Option<&TlbTag>) -> Result<(), MmuError> {
        self.0.switch_root(root, tag)
    }
    fn invalidate_page(&self, address: usize, tag: Option<&TlbTag>) -> Result<(), MmuError> {
        if !self.is_valid_virtual_address(address) {
            return Err(MmuError::InvalidAddress);
        }
        self.0.invalidate_address(address, tag);
        Ok(())
    }
    fn invalidate_address_space(&self, tag: Option<&TlbTag>) {
        self.0.invalidate_address_space(tag);
    }
    fn invalidate_all(&self) {
        self.0.invalidate_all();
    }
    fn synchronize_code(&self, range: Range<usize>) -> Result<(), MmuError> {
        self.0.synchronize_code(range)
    }
    fn synchronize_frame(&self, frame: Frame) -> Result<(), MmuError> {
        self.0.synchronize_frame(frame)
    }
}
