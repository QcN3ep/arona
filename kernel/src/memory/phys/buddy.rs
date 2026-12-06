// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use core::sync::atomic::Ordering;

use super::metadata::{
    ALLOC_FRAMES_WORD, DIRECT_WRITABLE, DUAL_WX_FRAMES, END, FLAGS_WORD, FrameMetadata,
    FrameRecord, FrameState, KERNEL_POOL_FRAMES, MAX_WRITERS, ManagedRegion, ORDERS,
    OWNER_TAG_WORD, PAGE_BITS, POOLS, REF2_EXEC_WORD, REFS_01_WORD, RUN_LENGTH_WORD, WRITERS_WORD,
    is_dual_wx, read as read_metadata, write as write_metadata,
};
use super::{
    Frame, FrameAccess, FrameAllocationInfo, FrameOwner, FramePool, FramePurpose, MemoryRegion,
    MemoryRegionState, PhysRange, ReferenceKind,
};
use crate::hardware::mmu::PAGE_SIZE;
use crate::memory::MemoryError;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PoolStats {
    pub total_frames: u64,
    pub free_frames: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MemoryStats {
    pub kernel: PoolStats,
    pub user: PoolStats,
    pub reserved_frames: u64,
    pub metadata_frames: u64,
}

/// Free page frames are grouped into buddy blocks per managed region, pool, and order.
/// A block of order `n` covers `1 << n` contiguous, naturally aligned page frames.
pub(in crate::memory) struct FrameAllocator {
    metadata: FrameMetadata,
    pools: [PoolStats; 2],
    free_orders: [u64; POOLS],
    reserved_frames: u64,
}

impl FrameAllocator {
    pub fn new(regions: &[MemoryRegion]) -> Result<Self, MemoryError> {
        let metadata = FrameMetadata::new(regions)?;
        DUAL_WX_FRAMES.store(0, Ordering::Release);
        let mut allocator = Self {
            metadata,
            pools: [PoolStats::default(); 2],
            free_orders: [0; POOLS],
            reserved_frames: 0,
        };
        let mut kernel_frames = KERNEL_POOL_FRAMES;
        for region_index in 0..allocator.metadata.region_count {
            let region = allocator.metadata.region(region_index);
            if region.state == MemoryRegionState::BootReserved {
                for offset in 0..region.frame_count() {
                    allocator.reserved_frames += 1;
                    allocator.metadata.write(
                        region.first + offset,
                        FrameRecord::new(FrameState::Reserved, FramePool::Kernel),
                    );
                }
                continue;
            }
            let metadata_frames = allocator
                .metadata
                .frames
                .saturating_sub(region.available_first)
                .min(region.frame_count());
            for offset in 0..metadata_frames {
                allocator.metadata.write(
                    region.first + offset,
                    FrameRecord::new(FrameState::Metadata, FramePool::Kernel),
                );
            }
            let mut offset = metadata_frames;
            while offset < region.frame_count() {
                let address = region.range.start + offset * PAGE_SIZE as u64;
                let remaining = region.frame_count() - offset;
                let mut order = block_order(address, remaining);
                let pool = if kernel_frames == 0 {
                    FramePool::User
                } else {
                    let limit = kernel_frames.trailing_zeros() as usize;
                    order = order.min(limit);
                    FramePool::Kernel
                };
                let frames = 1u64 << order;
                if pool == FramePool::Kernel {
                    kernel_frames -= frames;
                }
                allocator.pools[pool as usize].total_frames += frames;
                allocator.pools[pool as usize].free_frames += frames;
                allocator.insert_free(region, pool, order, region.first + offset);
                offset += frames;
            }
        }
        Ok(allocator)
    }

    pub fn stats(&self) -> MemoryStats {
        MemoryStats {
            kernel: self.pools[FramePool::Kernel as usize],
            user: self.pools[FramePool::User as usize],
            reserved_frames: self.reserved_frames,
            metadata_frames: self.metadata.frames,
        }
    }

    pub fn allocate(
        &mut self,
        owner: FrameOwner,
        purpose: FramePurpose,
        frames: u64,
    ) -> Result<u64, MemoryError> {
        if frames == 0
            || frames.checked_mul(PAGE_SIZE as u64).is_none()
            || (purpose == FramePurpose::PageTable && owner != FrameOwner::Kernel)
        {
            return Err(MemoryError::InvalidRequest);
        }
        let pool = owner.pool();
        if frames > self.available(pool) {
            return Err(MemoryError::NoMemory);
        }
        let mut head = END;
        let mut tail = END;
        let mut remaining = frames;
        while remaining != 0 {
            let source = if pool == FramePool::Kernel && self.pools[pool as usize].free_frames == 0
            {
                FramePool::User
            } else {
                pool
            };
            let Some((block, order)) = self.take_frames(source, remaining) else {
                self.free_chain(head);
                return Err(MemoryError::NoMemory);
            };
            let count = 1u64 << order;
            // Consume available blocks without splitting them into single-page allocations.
            if head == END {
                head = block;
            } else {
                self.metadata.write_words(tail, 0, &[block]);
            }
            for offset in 0..count {
                let index = block + offset;
                let mut record = FrameRecord::new(FrameState::Owned, pool);
                record.next = if offset + 1 < count { index + 1 } else { END };
                record.allocation = head;
                record.owner = match owner {
                    FrameOwner::Kernel => 0,
                    FrameOwner::User(id) => id,
                };
                record.purpose = purpose;
                record.borrowed = source != pool;
                record.previous = count - offset;
                if index == head {
                    record.frames = frames;
                    record.order = if count == frames { order as u64 } else { 0 };
                }
                self.metadata.write(index, record);
            }
            self.charge(pool, source, count);
            tail = block + count - 1;
            remaining -= count;
        }
        Ok(head)
    }

    /// Allocates `frames` physically contiguous page frames aligned to `alignment` bytes.
    ///
    /// `frames` and `alignment` must be powers of two, and `alignment` must be a multiple of
    /// the page size. The returned allocation is aligned to at least its own size.
    pub fn allocate_contiguous(
        &mut self,
        owner: FrameOwner,
        purpose: FramePurpose,
        frames: u64,
        alignment: u64,
    ) -> Result<u64, MemoryError> {
        if frames == 0
            || !frames.is_power_of_two()
            || frames.checked_mul(PAGE_SIZE as u64).is_none()
            || alignment < PAGE_SIZE as u64
            || !alignment.is_power_of_two()
            || (purpose == FramePurpose::PageTable && owner != FrameOwner::Kernel)
        {
            return Err(MemoryError::InvalidRequest);
        }
        let order = frames.trailing_zeros() as usize;
        let alignment_order = (alignment / PAGE_SIZE as u64).trailing_zeros() as usize;
        let required = order.max(alignment_order);
        if required >= ORDERS {
            return Err(MemoryError::InvalidRequest);
        }
        let pool = owner.pool();
        if frames > self.available(pool) {
            return Err(MemoryError::NoMemory);
        }
        let mut block = None;
        for source in [pool, FramePool::User] {
            for candidate in required..ORDERS {
                if let Some((region, head)) = self.take_block(source, candidate) {
                    block = Some((region, head, candidate, source));
                    break;
                }
            }
            if block.is_some() || pool == FramePool::User {
                break;
            }
        }
        let Some((region, head, mut current, source)) = block else {
            return Err(MemoryError::NoMemory);
        };
        while current > order {
            current -= 1;
            self.insert_free(region, source, current, head + (1u64 << current));
        }
        for offset in 0..frames {
            let mut record = FrameRecord::new(FrameState::Owned, pool);
            record.next = if offset + 1 < frames {
                head + offset + 1
            } else {
                END
            };
            record.allocation = head;
            record.owner = match owner {
                FrameOwner::Kernel => 0,
                FrameOwner::User(id) => id,
            };
            record.purpose = purpose;
            record.borrowed = source != pool;
            record.previous = frames - offset;
            record.frames = if offset == 0 { frames } else { 0 };
            record.order = if offset == 0 { order as u64 } else { 0 };
            self.metadata.write(head + offset, record);
        }
        self.charge(pool, source, frames);
        Ok(head)
    }

    pub fn info(&self, head: u64) -> FrameAllocationInfo {
        let record = self.metadata.read(head);
        FrameAllocationInfo {
            owner: match record.pool {
                FramePool::Kernel => FrameOwner::Kernel,
                FramePool::User => FrameOwner::User(record.owner),
            },
            purpose: record.purpose,
            frames: record.frames,
            mappings: record.references[ReferenceKind::Mapping as usize],
            dma: record.references[ReferenceKind::Dma as usize],
            temporary: record.references[ReferenceKind::Temporary as usize],
        }
    }

    pub fn frame_run(&self, index: u64) -> (u64, u64, u64) {
        let [mut next, length] = self.metadata.read_words::<2>(index, 0);
        assert!(length != 0 && length != END, "missing allocated frame run");
        if length > 1 {
            next = self.metadata.read_words::<1>(index + length - 1, 0)[0];
        }
        (self.metadata.physical_address(index), length, next)
    }

    pub fn frame_count(&self, head: u64) -> u64 {
        self.metadata.read_words::<1>(head, ALLOC_FRAMES_WORD)[0] >> 32
    }

    pub fn reference(&mut self, head: u64, kind: ReferenceKind) -> Result<(), MemoryError> {
        let k = kind as usize;
        if k < 2 {
            let word = self.metadata.read_words::<1>(head, REFS_01_WORD)[0];
            let mut r0 = word & 0xffff_ffff;
            let mut r1 = word >> 32;
            if k == 0 {
                r0 = r0.checked_add(1).ok_or(MemoryError::ReferenceOverflow)?;
            } else {
                r1 = r1.checked_add(1).ok_or(MemoryError::ReferenceOverflow)?;
            }
            if r0 > u32::MAX as u64 || r1 > u32::MAX as u64 {
                return Err(MemoryError::ReferenceOverflow);
            }
            self.metadata
                .write_words(head, REFS_01_WORD, &[r0 | (r1 << 32)]);
        } else {
            let word = self.metadata.read_words::<1>(head, REF2_EXEC_WORD)[0];
            let mut r2 = word & 0xffff_ffff;
            let executors = word >> 32;
            r2 = r2.checked_add(1).ok_or(MemoryError::ReferenceOverflow)?;
            if r2 > u32::MAX as u64 {
                return Err(MemoryError::ReferenceOverflow);
            }
            self.metadata
                .write_words(head, REF2_EXEC_WORD, &[r2 | (executors << 32)]);
        }
        Ok(())
    }

    pub fn reserve_access(
        &mut self,
        head: u64,
        frame: Frame,
        kind: ReferenceKind,
        access: FrameAccess,
    ) -> Result<(), MemoryError> {
        let index = self.metadata.index(frame.address())?;
        let flags = self.metadata.read_words::<1>(index, FLAGS_WORD)[0];
        let state = FrameState::from_word(flags);
        let word3 = self.metadata.read_words::<1>(index, ALLOC_FRAMES_WORD)[0];
        let alloc = word3 & 0xffff_ffff;
        let alloc_head = if alloc == 0xffff_ffff { END } else { alloc };
        if !matches!(state, FrameState::Owned | FrameState::Referenced) || alloc_head != head {
            return Err(MemoryError::InvalidFrame);
        }
        if access == FrameAccess::Read {
            return Ok(());
        }
        let data = FramePurpose::Data as u64 == (flags >> 16) & 0xff;
        let user_data = data && FramePool::User as u64 == (flags >> 8) & 0xff;
        let word5 = self.metadata.read_words::<1>(index, REF2_EXEC_WORD)[0];
        let word6 = self.metadata.read_words::<1>(index, WRITERS_WORD)[0];
        let executors = word5 >> 32;
        let w0 = word6 & 0x1f_ffff;
        let w1 = (word6 >> 21) & 0x1f_ffff;
        let w2 = (word6 >> 42) & 0x1f_ffff;
        if access.writable() && executors != 0 && (!user_data || kind == ReferenceKind::Dma)
            || access.executable()
                && (kind != ReferenceKind::Mapping
                    || !data
                    || w1 != 0
                    || !user_data && (access.writable() || (w0 != 0 || w1 != 0 || w2 != 0)))
        {
            return Err(MemoryError::AccessConflict);
        }
        self.apply_access_reservation(index, kind, access, (w0, w1, w2), executors)
    }

    fn apply_access_reservation(
        &mut self,
        index: u64,
        kind: ReferenceKind,
        access: FrameAccess,
        writers: (u64, u64, u64),
        executors: u64,
    ) -> Result<(), MemoryError> {
        let (w0, w1, w2) = writers;
        let writer = access
            .writable()
            .then(|| {
                let w = match kind {
                    ReferenceKind::Mapping => w0,
                    ReferenceKind::Dma => w1,
                    ReferenceKind::Temporary => w2,
                };
                let next_w = w.checked_add(1).ok_or(MemoryError::ReferenceOverflow)?;
                if next_w > MAX_WRITERS {
                    return Err(MemoryError::ReferenceOverflow);
                }
                Ok(next_w)
            })
            .transpose()?;
        let executor = access
            .executable()
            .then(|| {
                let next_e = executors
                    .checked_add(1)
                    .ok_or(MemoryError::ReferenceOverflow)?;
                if next_e > u32::MAX as u64 {
                    return Err(MemoryError::ReferenceOverflow);
                }
                Ok(next_e)
            })
            .transpose()?;
        let mut nw0 = w0;
        let mut nw1 = w1;
        let mut nw2 = w2;
        if let Some(w) = writer {
            match kind {
                ReferenceKind::Mapping => nw0 = w,
                ReferenceKind::Dma => nw1 = w,
                ReferenceKind::Temporary => nw2 = w,
            }
            self.metadata.write_words(
                index,
                WRITERS_WORD,
                &[(nw0 & 0x1f_ffff) | ((nw1 & 0x1f_ffff) << 21) | ((nw2 & 0x1f_ffff) << 42)],
            );
        }
        let next_executors = executor.unwrap_or(executors);
        if let Some(e) = executor {
            let word5 = self.metadata.read_words::<1>(index, REF2_EXEC_WORD)[0];
            let r2 = word5 & 0xffff_ffff;
            self.metadata
                .write_words(index, REF2_EXEC_WORD, &[r2 | (e << 32)]);
        }
        let old_dual = is_dual_wx(w0 | w1 | w2, executors);
        let new_dual = is_dual_wx(nw0 | nw1 | nw2, next_executors);
        if !old_dual && new_dual {
            DUAL_WX_FRAMES.fetch_add(1, Ordering::Release);
        } else if old_dual && !new_dual {
            DUAL_WX_FRAMES.fetch_sub(1, Ordering::Release);
        }
        Ok(())
    }

    pub fn set_heap_tag(&mut self, frame: Frame, tag: u64) {
        let index = self
            .metadata
            .index(frame.address())
            .expect("unmanaged heap tag frame");
        self.metadata.write_words(index, OWNER_TAG_WORD, &[tag]);
    }

    pub fn heap_tag(&self, frame: Frame) -> u64 {
        let index = self
            .metadata
            .index(frame.address())
            .expect("unmanaged heap tag frame");
        self.metadata.read_words::<1>(index, OWNER_TAG_WORD)[0]
    }

    pub fn allocation_head(&self, frame: Frame) -> Option<u64> {
        let index = self.metadata.index(frame.address()).ok()?;
        let word3 = self.metadata.read_words::<1>(index, ALLOC_FRAMES_WORD)[0];
        let alloc = word3 & 0xffff_ffff;
        if alloc == 0xffff_ffff {
            Some(END)
        } else {
            Some(alloc)
        }
    }

    /// The direct-map PTE state survives ownership, free-list, and pool transitions.
    pub fn direct_writable(&self, frame: Frame) -> Result<bool, MemoryError> {
        let index = self.metadata.index(frame.address())?;
        Ok(self.metadata.read_words::<1>(index, FLAGS_WORD)[0] & DIRECT_WRITABLE != 0)
    }

    /// Records a committed hardware permission change while holding the allocator lock.
    pub fn set_direct_writable(&self, frame: Frame, writable: bool) {
        let index = self
            .metadata
            .index(frame.address())
            .expect("unmanaged direct-map frame");
        let flags = self.metadata.read_words::<1>(index, FLAGS_WORD)[0];
        let flags = (flags & !DIRECT_WRITABLE) | if writable { DIRECT_WRITABLE } else { 0 };
        let (address, offset) = self.metadata.location(index);
        write_metadata(address, offset + FLAGS_WORD, &[flags])
            .expect("failed to record direct-map permissions");
    }

    pub fn has_executors(&self, frame: Frame) -> bool {
        self.metadata
            .index(frame.address())
            .is_ok_and(|index| (self.metadata.read_words::<1>(index, REF2_EXEC_WORD)[0] >> 32) != 0)
    }

    pub fn has_writers(&self, frame: Frame) -> bool {
        self.metadata
            .index(frame.address())
            .is_ok_and(|index| self.metadata.read_words::<1>(index, WRITERS_WORD)[0] != 0)
    }

    pub fn release_access(&mut self, frame: Frame, kind: ReferenceKind, access: FrameAccess) {
        if access == FrameAccess::Read {
            return;
        }
        let index = self
            .metadata
            .index(frame.address())
            .expect("unmanaged frame access");
        let word6 = self.metadata.read_words::<1>(index, WRITERS_WORD)[0];
        let w0 = word6 & 0x1f_ffff;
        let w1 = (word6 >> 21) & 0x1f_ffff;
        let w2 = (word6 >> 42) & 0x1f_ffff;
        let word5 = self.metadata.read_words::<1>(index, REF2_EXEC_WORD)[0];
        let executors = word5 >> 32;
        let old_dual = is_dual_wx(w0 | w1 | w2, executors);

        let mut next_w0 = w0;
        let mut next_w1 = w1;
        let mut next_w2 = w2;
        let mut next_executors = executors;

        if access.writable() {
            match kind {
                ReferenceKind::Mapping => {
                    next_w0 = w0.checked_sub(1).expect("writer count underflow");
                }
                ReferenceKind::Dma => next_w1 = w1.checked_sub(1).expect("writer count underflow"),
                ReferenceKind::Temporary => {
                    next_w2 = w2.checked_sub(1).expect("writer count underflow");
                }
            }
            self.metadata.write_words(
                index,
                WRITERS_WORD,
                &[(next_w0 & 0x1f_ffff)
                    | ((next_w1 & 0x1f_ffff) << 21)
                    | ((next_w2 & 0x1f_ffff) << 42)],
            );
        }
        if access.executable() {
            let r2 = word5 & 0xffff_ffff;
            next_executors = executors.checked_sub(1).expect("executor count underflow");
            self.metadata
                .write_words(index, REF2_EXEC_WORD, &[r2 | (next_executors << 32)]);
        }
        let new_dual = is_dual_wx(next_w0 | next_w1 | next_w2, next_executors);
        if !old_dual && new_dual {
            DUAL_WX_FRAMES.fetch_add(1, Ordering::Release);
        } else if old_dual && !new_dual {
            DUAL_WX_FRAMES.fetch_sub(1, Ordering::Release);
        }
    }

    pub fn release_owner(&mut self, head: u64) {
        let mut record = self.metadata.read(head);
        assert_eq!(
            record.state,
            FrameState::Owned,
            "frame owner was already released"
        );
        if record.is_referenced() {
            record.state = FrameState::Referenced;
            self.metadata.write(head, record);
        } else {
            self.recycle(head);
        }
    }

    pub fn release_reference(&mut self, head: u64, kind: ReferenceKind) {
        let k = kind as usize;
        let word4 = self.metadata.read_words::<1>(head, REFS_01_WORD)[0];
        let word5 = self.metadata.read_words::<1>(head, REF2_EXEC_WORD)[0];
        let mut refs = [word4 & 0xffff_ffff, word4 >> 32, word5 & 0xffff_ffff];
        let executors = word5 >> 32;
        refs[k] = refs[k]
            .checked_sub(1)
            .expect("frame reference count underflow");
        self.metadata
            .write_words(head, REFS_01_WORD, &[refs[0] | (refs[1] << 32)]);
        self.metadata
            .write_words(head, REF2_EXEC_WORD, &[refs[2] | (executors << 32)]);

        let flags = self.metadata.read_words::<1>(head, FLAGS_WORD)[0];
        if FrameState::from_word(flags) == FrameState::Referenced && refs == [0; 3] {
            self.recycle(head);
        }
    }

    fn available(&self, pool: FramePool) -> u64 {
        self.pools[pool as usize].free_frames
            + if pool == FramePool::Kernel {
                self.pools[FramePool::User as usize].free_frames
            } else {
                0
            }
    }

    fn charge(&mut self, pool: FramePool, source: FramePool, frames: u64) {
        self.pools[source as usize].free_frames -= frames;
        if source != pool {
            self.pools[source as usize].total_frames -= frames;
            self.pools[pool as usize].total_frames += frames;
        }
    }

    fn return_frames(&mut self, record: FrameRecord, frames: u64) -> FramePool {
        let pool = if record.borrowed {
            self.pools[FramePool::Kernel as usize].total_frames -= frames;
            self.pools[FramePool::User as usize].total_frames += frames;
            FramePool::User
        } else {
            record.pool
        };
        self.pools[pool as usize].free_frames += frames;
        pool
    }

    fn recycle(&mut self, head: u64) {
        let record = self.metadata.read(head);
        if record.order != 0 {
            let frames = 1u64 << record.order;
            let pool = self.return_frames(record, frames);
            for offset in 0..frames {
                self.metadata
                    .write(head + offset, FrameRecord::new(FrameState::Interior, pool));
            }
            self.free_block(head, record.order as usize, pool);
        } else {
            self.free_chain(head);
        }
    }

    fn free_chain(&mut self, mut index: u64) {
        while index != END {
            let record = self.metadata.read(index);
            let pool = if record.borrowed {
                FramePool::User
            } else {
                record.pool
            };
            let mut next = record.next;
            let mut count = 1;
            if next == index + 1 {
                let region = self.metadata.region_of(index);
                let end = region.first + region.frame_count();
                while next == index + count && next < end {
                    let current = next;
                    let following = self.metadata.read(current);
                    if following.borrowed != record.borrowed {
                        break;
                    }
                    next = following.next;
                    self.metadata
                        .write(current, FrameRecord::new(FrameState::Interior, pool));
                    count += 1;
                }
            }
            self.return_frames(record, count);
            // Return contiguous runs as aligned blocks, including chains changed by merge or detach.
            let mut remaining = count;
            while remaining != 0 {
                let order = if remaining == 1 {
                    0
                } else {
                    block_order(self.metadata.physical_address(index), remaining)
                };
                self.free_block(index, order, pool);
                let frames = 1u64 << order;
                index += frames;
                remaining -= frames;
            }
            index = next;
        }
    }

    fn take_frames(&mut self, pool: FramePool, maximum: u64) -> Option<(u64, usize)> {
        let target = (u64::BITS - maximum.leading_zeros() - 1) as usize;
        while self.free_orders[pool as usize] != 0 {
            let available = self.free_orders[pool as usize];
            let sufficient = available & (u64::MAX << target);
            let order = if sufficient != 0 {
                sufficient.trailing_zeros() as usize
            } else {
                (u64::BITS - available.leading_zeros() - 1) as usize
            };
            let Some((region, head)) = self.take_block(pool, order) else {
                continue;
            };
            let mut current = order;
            while current > target {
                current -= 1;
                self.insert_free(region, pool, current, head + (1u64 << current));
            }
            return Some((head, current));
        }
        None
    }

    fn take_block(&mut self, pool: FramePool, order: usize) -> Option<(ManagedRegion, u64)> {
        if self.free_orders[pool as usize] & (1 << order) == 0 {
            return None;
        }
        for region_index in 0..self.metadata.region_count {
            let region = self.metadata.region(region_index);
            let head = self.list_head(region, pool, order);
            if head == END {
                continue;
            }
            let next = self.metadata.read_words::<1>(head, 0)[0];
            self.set_list_head(region, pool, order, next);
            if next != END {
                self.metadata.write_words(next, 1, &[END]);
            }
            return Some((region, head));
        }
        // A bit may remain set after the last block is removed from one of several regions.
        self.free_orders[pool as usize] &= !(1 << order);
        None
    }

    fn insert_free(&mut self, region: ManagedRegion, pool: FramePool, order: usize, index: u64) {
        let head = self.list_head(region, pool, order);
        if head != END {
            self.metadata.write_words(head, 1, &[index]);
        }
        // Free blocks use only links, state, pool, and order; allocation fields are initialized on reuse.
        self.metadata.write_words(
            index,
            0,
            &[
                head,
                END,
                FrameState::Free as u64 | (pool as u64) << 8 | (order as u64) << 24,
            ],
        );
        self.set_list_head(region, pool, order, index);
    }

    fn free_block(&mut self, index: u64, order: usize, pool: FramePool) {
        let region = self.metadata.region_of(index);
        let mut address = region.range.start + (index - region.first) * PAGE_SIZE as u64;
        let mut head = index;
        let mut current = order;
        loop {
            if current + 1 >= ORDERS {
                break;
            }
            let block = 1u64 << (current + PAGE_BITS);
            if !address.is_multiple_of(block) {
                break;
            }
            let buddy = address ^ block;
            let end = buddy.checked_add(block);
            if buddy < region.range.start || end.is_none_or(|end| end > region.range.end) {
                break;
            }
            let buddy_index = region.first + (buddy - region.range.start) / PAGE_SIZE as u64;
            let [next, previous, flags] = self.metadata.read_words::<3>(buddy_index, 0);
            if FrameState::from_word(flags) != FrameState::Free
                || (flags >> 24) & 0xff != current as u64
                || (flags >> 8) & 0xff != pool as u64
            {
                break;
            }
            self.unlink_free(region, pool, current, next, previous);
            let (next_head, next_address) = if buddy < address {
                (buddy_index, buddy)
            } else {
                (head, address)
            };
            self.metadata.write_words(
                if buddy < address { head } else { buddy_index },
                FLAGS_WORD,
                &[FrameState::Interior as u64 | (pool as u64) << 8],
            );
            head = next_head;
            address = next_address;
            current += 1;
        }
        self.insert_free(region, pool, current, head);
    }

    fn unlink_free(
        &mut self,
        region: ManagedRegion,
        pool: FramePool,
        order: usize,
        next: u64,
        previous: u64,
    ) {
        if previous != END {
            self.metadata.write_words(previous, 0, &[next]);
        } else {
            self.set_list_head(region, pool, order, next);
        }
        if next != END {
            self.metadata.write_words(next, 1, &[previous]);
        }
    }

    fn list_head(&self, region: ManagedRegion, pool: FramePool, order: usize) -> u64 {
        let mut words = [0];
        read_metadata(region.lists, pool as usize * ORDERS + order, &mut words)
            .expect("failed to read free list");
        words[0]
    }

    fn set_list_head(&mut self, region: ManagedRegion, pool: FramePool, order: usize, head: u64) {
        write_metadata(region.lists, pool as usize * ORDERS + order, &[head])
            .expect("failed to write free list");
        if head != END {
            self.free_orders[pool as usize] |= 1 << order;
        }
    }

    pub fn allocation_of(&self, frame: Frame) -> Result<u64, MemoryError> {
        let index = self.metadata.index(frame.address())?;
        self.metadata.read(index).allocation_head()
    }

    pub fn is_managed(&self, address: u64) -> bool {
        self.metadata.index(address).is_ok()
    }

    pub fn merge(&mut self, head: u64, other: u64) {
        let mut record = self.metadata.read(head);
        let source = self.metadata.read(other);
        assert!(
            head != other
                && record.state == FrameState::Owned
                && source.state == FrameState::Owned
                && record.owner == source.owner
                && record.pool == source.pool
                && record.purpose == source.purpose
                && !record.is_referenced()
                && !source.is_referenced(),
            "cannot merge these allocations"
        );
        let mut tail = other;
        loop {
            let mut last = self.metadata.read(tail);
            last.allocation = head;
            self.metadata.write(tail, last);
            if last.next == END {
                last.next = record.next;
                self.metadata.write(tail, last);
                break;
            }
            tail = last.next;
        }
        record.next = other;
        record.previous = 1;
        record.frames += source.frames;
        record.order = 0;
        self.metadata.write(head, record);
    }

    pub fn detach(&mut self, head: u64, frame: Frame) -> (u64, u64) {
        let index = self
            .metadata
            .index(frame.address())
            .expect("unmanaged frame");
        let allocation = self.metadata.read(head);
        assert!(
            !allocation.is_referenced(),
            "cannot detach a referenced frame"
        );
        if head == index {
            assert!(allocation.frames > 1, "cannot detach the only frame");
            return (self.detach_head(head, allocation), head);
        }
        let mut previous = head;
        let mut run = head;
        loop {
            let mut record = self.metadata.read(previous);
            assert_ne!(record.next, END, "frame is outside allocation");
            if record.next == index {
                let mut detached = self.metadata.read(index);
                if record.previous > 1 {
                    for offset in 0..previous - run {
                        self.metadata.write_words(
                            run + offset,
                            RUN_LENGTH_WORD,
                            &[index - run - offset],
                        );
                    }
                    record.previous = 1;
                }
                record.next = detached.next;
                record.order = 0;
                self.metadata.write(previous, record);
                let mut allocation = self.metadata.read(head);
                allocation.frames -= 1;
                allocation.order = 0;
                self.metadata.write(head, allocation);
                detached.next = END;
                detached.allocation = index;
                detached.frames = 1;
                detached.order = 0;
                detached.previous = 1;
                self.metadata.write(index, detached);
                return (head, index);
            }
            if record.previous == 1 {
                run = record.next;
            }
            previous = record.next;
        }
    }

    fn detach_head(&mut self, head: u64, mut allocation: FrameRecord) -> u64 {
        let next = allocation.next;
        let mut current = next;
        while current != END {
            let mut record = self.metadata.read(current);
            record.allocation = next;
            if current == next {
                record.frames = allocation.frames - 1;
                record.order = 0;
            }
            self.metadata.write(current, record);
            current = record.next;
        }
        allocation.next = END;
        allocation.previous = 1;
        allocation.frames = 1;
        allocation.order = 0;
        self.metadata.write(head, allocation);
        next
    }

    fn range_frames(range: PhysRange) -> Result<impl Iterator<Item = u64>, MemoryError> {
        if range.start >= range.end
            || !range.start.is_multiple_of(PAGE_SIZE as u64)
            || !range.end.is_multiple_of(PAGE_SIZE as u64)
        {
            return Err(MemoryError::InvalidRequest);
        }
        Ok((range.start..range.end).step_by(PAGE_SIZE))
    }

    pub fn borrow_reserved(&mut self, range: PhysRange) -> Result<(), MemoryError> {
        for address in Self::range_frames(range)? {
            let index = self.metadata.index(address)?;
            let record = self.metadata.read(index);
            if record.state != FrameState::Reserved {
                return Err(MemoryError::InvalidFrame);
            }
            let word5 = self.metadata.read_words::<1>(index, REF2_EXEC_WORD)[0];
            let r2 = word5 & 0xffff_ffff;
            if r2 == u32::MAX as u64 {
                return Err(MemoryError::ReferenceOverflow);
            }
        }
        for address in Self::range_frames(range)? {
            let index = self.metadata.index(address)?;
            self.reference(index, ReferenceKind::Temporary)?;
        }
        Ok(())
    }

    pub fn release_reserved_reference(&mut self, range: PhysRange) {
        for address in Self::range_frames(range).expect("invalid reserved frame reference") {
            let index = self
                .metadata
                .index(address)
                .expect("reserved frame is missing");
            self.release_reference(index, ReferenceKind::Temporary);
        }
    }

    pub fn reclaim_reserved(
        &mut self,
        range: PhysRange,
        pool: FramePool,
    ) -> Result<(), MemoryError> {
        for address in Self::range_frames(range)? {
            let index = self.metadata.index(address)?;
            let record = self.metadata.read(index);
            if record.state != FrameState::Reserved {
                return Err(MemoryError::InvalidFrame);
            }
            if record.is_referenced() {
                return Err(MemoryError::InUse);
            }
        }
        for address in Self::range_frames(range)? {
            let index = self.metadata.index(address)?;
            self.free_block(index, 0, pool);
            self.pools[pool as usize].total_frames += 1;
            self.pools[pool as usize].free_frames += 1;
            self.reserved_frames -= 1;
        }
        Ok(())
    }
}

fn block_order(address: u64, maximum: u64) -> usize {
    let alignment = (address.trailing_zeros() as usize).saturating_sub(PAGE_BITS);
    let capacity = (u64::BITS - maximum.leading_zeros()) as usize - 1;
    alignment.min(capacity).min(ORDERS - 1)
}
