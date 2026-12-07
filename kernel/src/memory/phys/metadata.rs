// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Word access to allocator and mapping metadata retained by the owning subsystem.

use core::cell::Cell;
use core::sync::atomic::{AtomicUsize, Ordering};

use super::{
    Frame, FramePool, FramePurpose, MAX_MEMORY_REGIONS, MemoryRegion, MemoryRegionState, PhysRange,
};
use crate::hardware::{self, mmu::PAGE_SIZE};
use crate::memory::{MEMORY_MANAGER, MemoryError};

pub(super) static DUAL_WX_FRAMES: AtomicUsize = AtomicUsize::new(0);

pub(in crate::memory) fn has_dual_wx_frames() -> bool {
    DUAL_WX_FRAMES.load(Ordering::Acquire) != 0
}

pub(super) fn is_dual_wx(writers_word: u64, executors: u64) -> bool {
    writers_word != 0 && executors != 0
}

pub(super) const KERNEL_POOL_FRAMES: u64 = 32 * 1024 * 1024 / PAGE_SIZE as u64;

pub(super) const END: u64 = u64::MAX;
pub(super) const WORDS: usize = 8;
pub(super) const FLAGS_WORD: usize = 2;
pub(super) const DIRECT_WRITABLE: u64 = 1 << 32;
pub(super) const BORROWED: u64 = 1 << 33;
pub(super) const RUN_LENGTH_WORD: usize = 1;
pub(super) const ALLOC_FRAMES_WORD: usize = 3;
pub(super) const REFS_01_WORD: usize = 4;
pub(super) const REF2_EXEC_WORD: usize = 5;
pub(super) const WRITERS_WORD: usize = 6;
pub(super) const OWNER_TAG_WORD: usize = 7;
pub(super) const MAX_WRITERS: u64 = 0x1f_ffff;
const REGION_WORDS: usize = 6;
const REGIONS_PER_FRAME: usize = PAGE_SIZE / (REGION_WORDS * size_of::<u64>());
const DIRECTORY_FRAMES: usize = MAX_MEMORY_REGIONS.div_ceil(REGIONS_PER_FRAME);
const RECORDS_PER_FRAME: u64 = 64;
pub(super) const PAGE_BITS: usize = PAGE_SIZE.trailing_zeros() as usize;
pub(super) const ORDERS: usize = u64::BITS as usize - PAGE_BITS;
pub(super) const POOLS: usize = 2;
pub(super) const LIST_WORDS: usize = POOLS * ORDERS;

#[inline(always)]
fn mapped_address(address: u64) -> Result<Option<usize>, MemoryError> {
    if address > isize::MAX as u64 {
        return Ok(Some(address as usize));
    }
    let frame = Frame::new(address).ok_or(MemoryError::InvalidFrame)?;
    let direct_map = &MEMORY_MANAGER.direct_map;
    let mapped = direct_map.active_address(frame);
    if mapped.is_none() && direct_map.is_active() {
        return Err(MemoryError::NotMapped);
    }
    Ok(mapped)
}

/// The owner retains writable metadata storage and serializes access with its state lock.
#[inline(always)]
pub(in crate::memory) fn read(
    address: u64,
    offset: usize,
    words: &mut [u64],
) -> Result<(), MemoryError> {
    if let Some(address) = mapped_address(address)? {
        // SAFETY: The caller retains the metadata page and serializes access to its words.
        let mapped = hardware::memory().mapped_atomic_words(address)?;
        let source = &mapped[offset..offset + words.len()];
        for (word, source) in words.iter_mut().zip(source) {
            *word = source.load(Ordering::Relaxed);
        }
    } else {
        // Direct-map construction needs metadata before the new page table is active.
        hardware::mmu().read_frame(address, offset, words)?;
    }
    Ok(())
}

/// The owner retains writable metadata storage and serializes access with its state lock.
#[inline(always)]
pub(in crate::memory) fn write(
    address: u64,
    offset: usize,
    words: &[u64],
) -> Result<(), MemoryError> {
    if let Some(address) = mapped_address(address)? {
        // SAFETY: The caller retains writable metadata and serializes access to its words.
        let mapped = hardware::memory().mapped_atomic_words(address)?;
        for (target, word) in mapped[offset..offset + words.len()].iter().zip(words) {
            target.store(*word, Ordering::Relaxed);
        }
    } else {
        hardware::mmu().write_frame(address, offset, words)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) struct ManagedRegion {
    pub range: PhysRange,
    pub state: MemoryRegionState,
    pub first: u64,
    pub available_first: u64,
    pub lists: u64,
}

impl ManagedRegion {
    pub fn frame_count(&self) -> u64 {
        (self.range.end - self.range.start) / PAGE_SIZE as u64
    }
}

pub(super) struct FrameMetadata {
    directory: [u64; DIRECTORY_FRAMES],
    // Region descriptors only change during initialization; the allocator lock protects this cache.
    cached_region: Cell<Option<(usize, ManagedRegion)>>,
    cached_metadata_region: Cell<Option<ManagedRegion>>,
    cached_page: Cell<Option<(u64, u64)>>,
    pub region_count: usize,
    directory_frames: u64,
    list_frames: u64,
    pub frames: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FrameState {
    /// Interior page of a free buddy block; only block heads are linked into free lists.
    Interior = 0,
    Free = 1,
    Owned = 2,
    Referenced = 3,
    Reserved = 4,
    Metadata = 5,
}

impl FrameState {
    pub fn from_word(word: u64) -> Self {
        match word & 0xff {
            0 => Self::Interior,
            1 => Self::Free,
            2 => Self::Owned,
            3 => Self::Referenced,
            4 => Self::Reserved,
            5 => Self::Metadata,
            _ => panic!("invalid frame state"),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct FrameRecord {
    pub next: u64,
    // Free-list backlink while free, remaining contiguous run length while allocated.
    pub previous: u64,
    pub allocation: u64,
    pub owner: u64,
    pub state: FrameState,
    pub pool: FramePool,
    pub borrowed: bool,
    pub purpose: FramePurpose,
    pub frames: u64,
    pub order: u64,
    pub references: [u64; 3],
    pub writers: [u64; 3],
    pub executors: u64,
    pub heap_tag: u64,
}

impl FrameRecord {
    pub fn new(state: FrameState, pool: FramePool) -> Self {
        Self {
            next: END,
            previous: END,
            allocation: END,
            owner: 0,
            state,
            pool,
            borrowed: false,
            purpose: FramePurpose::Data,
            frames: 0,
            order: 0,
            references: [0; 3],
            writers: [0; 3],
            executors: 0,
            heap_tag: 0,
        }
    }

    pub fn is_referenced(self) -> bool {
        self.references.iter().any(|count| *count != 0)
    }

    pub fn allocation_head(self) -> Result<u64, MemoryError> {
        if matches!(self.state, FrameState::Owned | FrameState::Referenced) {
            Ok(self.allocation)
        } else {
            Err(MemoryError::InvalidFrame)
        }
    }

    #[inline(always)]
    fn words(self) -> [u64; WORDS] {
        let alloc32 = if self.allocation == END {
            0xffff_ffff
        } else {
            assert!(self.allocation < u32::MAX as u64);
            self.allocation as u32
        };
        assert!(self.frames <= u32::MAX as u64);
        let frames32 = self.frames as u32;
        assert!(self.references[0] <= u32::MAX as u64);
        assert!(self.references[1] <= u32::MAX as u64);
        assert!(self.references[2] <= u32::MAX as u64);
        assert!(self.executors <= u32::MAX as u64);
        assert!(self.writers[0] <= MAX_WRITERS);
        assert!(self.writers[1] <= MAX_WRITERS);
        assert!(self.writers[2] <= MAX_WRITERS);
        let owner_tag = match self.pool {
            FramePool::Kernel => self.heap_tag,
            FramePool::User => self.owner,
        };
        [
            self.next,
            self.previous,
            self.state as u64
                | (self.pool as u64) << 8
                | (self.purpose as u64) << 16
                | (self.order & 0xff) << 24
                | if self.borrowed { BORROWED } else { 0 },
            (alloc32 as u64) | ((frames32 as u64) << 32),
            self.references[0] | (self.references[1] << 32),
            self.references[2] | (self.executors << 32),
            (self.writers[0] & 0x1f_ffff)
                | ((self.writers[1] & 0x1f_ffff) << 21)
                | ((self.writers[2] & 0x1f_ffff) << 42),
            owner_tag,
        ]
    }

    #[inline(always)]
    fn from_words(words: [u64; WORDS]) -> Self {
        let flags = words[2];
        let state = FrameState::from_word(flags);
        let pool = match (flags >> 8) & 0xff {
            0 => FramePool::Kernel,
            1 => FramePool::User,
            _ => panic!("invalid frame pool"),
        };
        let purpose = match (flags >> 16) & 0xff {
            0 => FramePurpose::Data,
            1 => FramePurpose::PageTable,
            2 => FramePurpose::Stack,
            _ => panic!("invalid frame purpose"),
        };
        let alloc32 = words[3] & 0xffff_ffff;
        let allocation = if alloc32 == 0xffff_ffff { END } else { alloc32 };
        let frames = words[3] >> 32;
        let references = [
            words[4] & 0xffff_ffff,
            words[4] >> 32,
            words[5] & 0xffff_ffff,
        ];
        let executors = words[5] >> 32;
        let w0 = words[6] & 0x1f_ffff;
        let w1 = (words[6] >> 21) & 0x1f_ffff;
        let w2 = (words[6] >> 42) & 0x1f_ffff;
        let writers = [w0, w1, w2];
        let owner_tag = words[7];
        let (owner, heap_tag) = match pool {
            FramePool::Kernel => (0, owner_tag),
            FramePool::User => (owner_tag, 0),
        };
        Self {
            next: words[0],
            previous: words[1],
            allocation,
            owner,
            state,
            pool,
            borrowed: flags & BORROWED != 0,
            purpose,
            frames,
            order: (flags >> 24) & 0xff,
            references,
            writers,
            executors,
            heap_tag,
        }
    }
}

impl FrameMetadata {
    pub fn new(regions: &[MemoryRegion]) -> Result<Self, MemoryError> {
        if regions.len() > MAX_MEMORY_REGIONS {
            return Err(MemoryError::InvalidRequest);
        }
        Self::validate(regions)?;
        let (region_count, count, available) = Self::usage(regions)?;
        let directory_frames = region_count.div_ceil(REGIONS_PER_FRAME) as u64;
        let list_frames = region_count as u64;
        let frames = directory_frames
            .checked_add(list_frames)
            .and_then(|frames| frames.checked_add(count.div_ceil(RECORDS_PER_FRAME)))
            .ok_or(MemoryError::InvalidRequest)?;
        if available.saturating_sub(frames) < KERNEL_POOL_FRAMES {
            return Err(MemoryError::NoMemory);
        }
        let mut metadata = Self {
            directory: [0; DIRECTORY_FRAMES],
            cached_region: Cell::new(None),
            cached_metadata_region: Cell::new(None),
            cached_page: Cell::new(None),
            region_count,
            directory_frames,
            list_frames,
            frames,
        };
        metadata.initialize(regions)?;
        Ok(metadata)
    }

    fn validate(regions: &[MemoryRegion]) -> Result<(), MemoryError> {
        let mut previous_end = 0;
        for region in regions {
            let range = region.range;
            if range.start >= range.end
                || !range.start.is_multiple_of(PAGE_SIZE as u64)
                || !range.end.is_multiple_of(PAGE_SIZE as u64)
                || range.start < previous_end
            {
                return Err(MemoryError::InvalidRequest);
            }
            previous_end = range.end;
        }
        Ok(())
    }

    fn usage(regions: &[MemoryRegion]) -> Result<(usize, u64, u64), MemoryError> {
        let mut region_count = 0usize;
        let mut count = 0u64;
        let mut available = 0u64;
        for region in Self::input_regions(regions) {
            region_count += 1;
            count = count
                .checked_add(region.frame_count())
                .ok_or(MemoryError::InvalidRequest)?;
            if region.state == MemoryRegionState::Available {
                available += region.frame_count();
            }
        }
        Ok((region_count, count, available))
    }

    fn initialize(&mut self, regions: &[MemoryRegion]) -> Result<(), MemoryError> {
        self.zero(regions)?;
        self.write_regions(regions)?;
        self.initialize_lists()
    }

    fn zero(&mut self, regions: &[MemoryRegion]) -> Result<(), MemoryError> {
        let mut remaining = self.frames;
        let mut first = 0;
        for region in Self::input_regions(regions) {
            if region.state != MemoryRegionState::Available {
                continue;
            }
            let prefix = remaining.min(region.frame_count());
            for offset in 0..prefix {
                let address = region.range.start + offset * PAGE_SIZE as u64;
                if first < self.directory_frames {
                    self.directory[first as usize] = address;
                }
                hardware::mmu().zero_frame(address)?;
                first += 1;
            }
            remaining -= prefix;
        }
        Ok(())
    }

    fn write_regions(&self, regions: &[MemoryRegion]) -> Result<(), MemoryError> {
        let mut first = 0;
        let mut available_first = 0;
        for (index, mut region) in Self::input_regions(regions).enumerate() {
            region.first = first;
            region.available_first = available_first;
            region.lists = 0;
            first += region.frame_count();
            if region.state == MemoryRegionState::Available {
                available_first += region.frame_count();
            }
            self.write_region(index, region)?;
        }
        Ok(())
    }

    fn initialize_lists(&self) -> Result<(), MemoryError> {
        for index in 0..self.region_count {
            let lists = self.metadata_address(self.directory_frames + index as u64);
            let mut region = self.region(index);
            region.lists = lists;
            self.write_region(index, region)?;
            write(lists, 0, &[END; LIST_WORDS])?;
        }
        Ok(())
    }

    fn input_regions(regions: &[MemoryRegion]) -> impl Iterator<Item = ManagedRegion> + '_ {
        let limit = 1u64
            .checked_shl(hardware::mmu().physical_address_bits())
            .unwrap_or(!(PAGE_SIZE as u64 - 1));
        regions.iter().filter_map(move |region| {
            if matches!(
                region.state,
                MemoryRegionState::Reserved | MemoryRegionState::NoMap
            ) {
                return None;
            }
            let range = PhysRange {
                start: region.range.start,
                end: region.range.end.min(limit),
            };
            (range.start < range.end).then_some(ManagedRegion {
                range,
                state: region.state,
                first: 0,
                available_first: 0,
                lists: 0,
            })
        })
    }

    fn write_region(&self, index: usize, region: ManagedRegion) -> Result<(), MemoryError> {
        write(
            self.directory[index / REGIONS_PER_FRAME],
            (index % REGIONS_PER_FRAME) * REGION_WORDS,
            &[
                region.range.start,
                region.range.end,
                region.first,
                u64::from(region.state == MemoryRegionState::BootReserved),
                region.available_first,
                region.lists,
            ],
        )?;
        self.cached_region.set(Some((index, region)));
        Ok(())
    }

    pub fn region(&self, index: usize) -> ManagedRegion {
        if let Some((cached_index, region)) = self.cached_region.get()
            && cached_index == index
        {
            return region;
        }
        let mut words = [0; REGION_WORDS];
        read(
            self.directory[index / REGIONS_PER_FRAME],
            (index % REGIONS_PER_FRAME) * REGION_WORDS,
            &mut words,
        )
        .expect("failed to read memory region");
        let region = ManagedRegion {
            range: PhysRange {
                start: words[0],
                end: words[1],
            },
            first: words[2],
            available_first: words[4],
            lists: words[5],
            state: if words[3] == 0 {
                MemoryRegionState::Available
            } else {
                MemoryRegionState::BootReserved
            },
        };
        self.cached_region.set(Some((index, region)));
        region
    }

    fn find_region(
        &self,
        before: impl Fn(ManagedRegion) -> bool,
    ) -> Option<(usize, ManagedRegion)> {
        let mut start = 0;
        let mut end = self.region_count;
        while start < end {
            let middle = start + (end - start) / 2;
            let region = self.region(middle);
            if before(region) {
                start = middle + 1;
            } else {
                end = middle;
            }
        }
        (start < self.region_count).then(|| (start, self.region(start)))
    }

    pub fn index(&self, address: u64) -> Result<u64, MemoryError> {
        if !address.is_multiple_of(PAGE_SIZE as u64) {
            return Err(MemoryError::InvalidFrame);
        }
        if let Some((_, region)) = self.cached_region.get()
            && region.range.start <= address
            && address < region.range.end
        {
            return Ok(region.first + (address - region.range.start) / PAGE_SIZE as u64);
        }
        self.find_region(|region| region.range.end <= address)
            .filter(|(_, region)| region.range.start <= address)
            .map(|(_, region)| region.first + (address - region.range.start) / PAGE_SIZE as u64)
            .ok_or(MemoryError::InvalidFrame)
    }

    pub fn physical_address(&self, index: u64) -> u64 {
        let region = self.region_of(index);
        region.range.start + (index - region.first) * PAGE_SIZE as u64
    }

    pub fn region_of(&self, index: u64) -> ManagedRegion {
        if let Some((_, region)) = self.cached_region.get()
            && region.first <= index
            && index - region.first < region.frame_count()
        {
            return region;
        }
        self.find_region(|region| region.first + region.frame_count() <= index)
            .map(|(_, region)| region)
            .expect("frame index is outside managed memory")
    }

    fn metadata_address(&self, frame: u64) -> u64 {
        if let Some(region) = self.cached_metadata_region.get()
            && region.available_first <= frame
            && frame - region.available_first < region.frame_count()
        {
            return region.range.start + (frame - region.available_first) * PAGE_SIZE as u64;
        }
        let (_, region) = self
            .find_region(|region| {
                let available = if region.state == MemoryRegionState::Available {
                    region.frame_count()
                } else {
                    0
                };
                region.available_first + available <= frame
            })
            .expect("metadata frame is missing");
        self.cached_metadata_region.set(Some(region));
        region.range.start + (frame - region.available_first) * PAGE_SIZE as u64
    }

    pub fn location(&self, index: u64) -> (u64, usize) {
        let frame = self.directory_frames + self.list_frames + (index >> 6);
        let offset = ((index & 63) as usize) << 3;
        if let Some((cached_frame, address)) = self.cached_page.get()
            && cached_frame == frame
        {
            return (address, offset);
        }
        let physical = self.metadata_address(frame);
        let page = Frame::new(physical).expect("unaligned metadata page");
        if let Some(address) = MEMORY_MANAGER.direct_map.active_address(page) {
            // Metadata pages remain reserved and writable after direct-map activation.
            self.cached_page.set(Some((frame, address as u64)));
            (address as u64, offset)
        } else {
            (physical, offset)
        }
    }

    #[inline(always)]
    pub fn read(&self, index: u64) -> FrameRecord {
        FrameRecord::from_words(self.read_words(index, 0))
    }

    #[inline(always)]
    pub fn write(&self, index: u64, record: FrameRecord) {
        self.write_words(index, 0, &record.words());
    }

    #[inline(always)]
    pub fn read_words<const N: usize>(&self, index: u64, field: usize) -> [u64; N] {
        let (address, offset) = self.location(index);
        let mut words = [0; N];
        read(address, offset + field, &mut words).expect("failed to read frame metadata");
        words
    }

    #[inline(always)]
    pub fn write_words(&self, index: u64, field: usize, words: &[u64]) {
        let (address, offset) = self.location(index);
        // Allocation records and buddy links never change the retained hardware mapping.
        // Keep its permission bit even when replacing all allocation-specific fields.
        let flag = FLAGS_WORD.wrapping_sub(field);
        if flag < words.len() {
            let retained = self.read_words::<1>(index, FLAGS_WORD)[0] & DIRECT_WRITABLE;
            let mut updated = [0; WORDS];
            updated[..words.len()].copy_from_slice(words);
            updated[flag] = (updated[flag] & !DIRECT_WRITABLE) | retained;
            write(address, offset + field, &updated[..words.len()])
                .expect("failed to write frame metadata");
            return;
        }
        write(address, offset + field, words).expect("failed to write frame metadata");
    }
}
