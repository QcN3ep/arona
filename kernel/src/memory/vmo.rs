// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use core::sync::atomic::{AtomicU64, Ordering};

use super::{
    Frame, FrameAccess, FrameAccessReference, FrameAllocationInfo, FrameAllocationReference,
    Frames, MemoryError, OwnedFrames, ReferenceKind,
};

#[must_use]
pub struct Vmo {
    frames: OwnedFrames,
    handle_owners: AtomicU64,
}

impl Vmo {
    pub(crate) const fn from_frames(frames: OwnedFrames) -> Self {
        Self {
            frames,
            handle_owners: AtomicU64::new(0),
        }
    }

    #[allow(dead_code)]
    pub(crate) fn into_frames(self) -> OwnedFrames {
        self.frames
    }

    pub(crate) fn as_frames(&self) -> &OwnedFrames {
        &self.frames
    }

    pub(crate) fn retain_handle(&self) -> Result<(), MemoryError> {
        self.handle_owners
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                count.checked_add(1)
            })
            .map(|_| ())
            .map_err(|_| MemoryError::ReferenceOverflow)
    }

    pub(crate) fn release_handle(&self) {
        let previous = self.handle_owners.fetch_sub(1, Ordering::Relaxed);
        assert!(previous != 0, "frame handle ownership underflow");
    }

    pub(crate) fn handle_owners(&self) -> u64 {
        self.handle_owners.load(Ordering::Relaxed)
    }

    pub fn info(&self) -> FrameAllocationInfo {
        self.frames.info()
    }

    pub fn frames(&self) -> Frames<'_> {
        self.frames.frames()
    }

    pub fn contains(&self, frame: Frame) -> bool {
        self.frames.contains(frame)
    }

    pub fn reference(&self, kind: ReferenceKind) -> Result<FrameAllocationReference, MemoryError> {
        self.frames.reference(kind)
    }

    pub fn access(
        &self,
        frame: Frame,
        kind: ReferenceKind,
        access: FrameAccess,
    ) -> Result<FrameAccessReference, MemoryError> {
        self.frames.access(frame, kind, access)
    }
}
