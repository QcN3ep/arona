// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use super::address_space::UserMemory;
use super::{FrameAccess, FrameAccessReference, FrameAllocation, MemoryError, ReferenceKind};
use crate::hardware::mmu::PAGE_SIZE;
use alloc::vec::Vec;
use arrayvec::ArrayVec;

const INLINE_FRAMES: usize = 4;

enum BufferFrames {
    Inline(ArrayVec<FrameAccessReference, INLINE_FRAMES>),
    Heap(Vec<FrameAccessReference>),
}

impl BufferFrames {
    fn as_slice(&self) -> &[FrameAccessReference] {
        match self {
            Self::Inline(frames) => frames.as_slice(),
            Self::Heap(frames) => frames.as_slice(),
        }
    }
}

pub(crate) struct MemoryBuffer {
    frames: BufferFrames,
    offset: usize,
    length: usize,
}

pub(crate) struct UserMemoryError(pub(crate) MemoryError);

impl UserMemoryError {
    pub(crate) fn into_memory_error(self) -> MemoryError {
        match self.0 {
            error @ (MemoryError::NoMemory
            | MemoryError::ReferenceOverflow
            | MemoryError::Mmu(_)) => error,
            _ => MemoryError::NotMapped,
        }
    }
}

impl MemoryBuffer {
    pub(super) fn new(offset: usize, length: usize) -> Result<Self, MemoryError> {
        let count = offset
            .checked_add(length)
            .ok_or(MemoryError::InvalidRequest)?
            .div_ceil(PAGE_SIZE);
        let frames = if count <= INLINE_FRAMES {
            BufferFrames::Inline(ArrayVec::new())
        } else {
            let mut frames = Vec::new();
            frames
                .try_reserve_exact(count)
                .map_err(|_| MemoryError::NoMemory)?;
            BufferFrames::Heap(frames)
        };
        Ok(Self {
            frames,
            offset,
            length,
        })
    }

    pub(super) fn push(&mut self, frame: FrameAccessReference) {
        match &mut self.frames {
            BufferFrames::Inline(frames) => frames.push(frame),
            BufferFrames::Heap(frames) => frames.push(frame),
        }
    }

    pub(crate) fn allocation(
        allocation: &FrameAllocation,
        offset: usize,
        length: usize,
        write: bool,
    ) -> Result<Self, MemoryError> {
        let end = offset
            .checked_add(length)
            .ok_or(MemoryError::InvalidRequest)?;
        if end as u64
            > allocation
                .info()
                .frames
                .checked_mul(PAGE_SIZE as u64)
                .ok_or(MemoryError::InvalidRequest)?
        {
            return Err(MemoryError::InvalidRequest);
        }
        let mut buffer = Self::new(offset % PAGE_SIZE, length)?;
        if length != 0 {
            let access = if write {
                FrameAccess::Write
            } else {
                FrameAccess::Read
            };
            for frame in allocation
                .frames()
                .skip(offset / PAGE_SIZE)
                .take((end - 1) / PAGE_SIZE + 1 - offset / PAGE_SIZE)
            {
                buffer.push(allocation.access(frame, ReferenceKind::Temporary, access)?);
            }
        }
        Ok(buffer)
    }

    pub(crate) fn read(&self, offset: usize, bytes: &mut [u8]) -> Result<(), MemoryError> {
        self.check(offset, bytes.len())?;
        let frames = self.frames.as_slice();
        let mut done = 0;
        while done < bytes.len() {
            let position = self.offset + offset + done;
            let inside = position % PAGE_SIZE;
            let count = (bytes.len() - done).min(PAGE_SIZE - inside);
            frames[position / PAGE_SIZE].read_bytes(inside, &mut bytes[done..done + count])?;
            done += count;
        }
        Ok(())
    }

    pub(crate) fn write(&self, offset: usize, bytes: &[u8]) -> Result<(), MemoryError> {
        self.check(offset, bytes.len())?;
        let frames = self.frames.as_slice();
        let mut done = 0;
        while done < bytes.len() {
            let position = self.offset + offset + done;
            let inside = position % PAGE_SIZE;
            let count = (bytes.len() - done).min(PAGE_SIZE - inside);
            frames[position / PAGE_SIZE].write_bytes(inside, &bytes[done..done + count])?;
            done += count;
        }
        Ok(())
    }

    /// Transfers a prevalidated user range of the same length while its mapping lock is held.
    pub(crate) fn copy_user(
        &self,
        user: &UserMemory<'_>,
        to_buffer: bool,
    ) -> Result<(), MemoryError> {
        let transfer = |offset, scratch: &mut [u8]| {
            if to_buffer {
                user.read(offset, scratch)?;
                self.write(offset, scratch)
            } else {
                self.read(offset, scratch)?;
                user.write(offset, scratch)
            }
        };
        if self.length > 256 {
            let frames = self.frames.as_slice();
            if user.overlaps_frames(frames.iter().map(FrameAccessReference::frame))? {
                let mut scratch = Vec::new();
                scratch
                    .try_reserve_exact(self.length)
                    .map_err(|_| MemoryError::NoMemory)?;
                scratch.resize(self.length, 0);
                return transfer(0, &mut scratch);
            }
            if frames.iter().all(|frame| frame.virtual_address().is_some()) {
                return user.copy_disjoint_frames(self.offset, self.length, frames, to_buffer);
            }
        }
        let mut scratch = [0; 256];
        let mut done = 0;
        while done < self.length {
            let count = (self.length - done).min(scratch.len());
            transfer(done, &mut scratch[..count])?;
            done += count;
        }
        Ok(())
    }

    fn check(&self, offset: usize, length: usize) -> Result<(), MemoryError> {
        if offset
            .checked_add(length)
            .is_none_or(|end| end > self.length)
        {
            Err(MemoryError::InvalidRequest)
        } else {
            Ok(())
        }
    }
}
