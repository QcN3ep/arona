// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Authorized contiguous frame slices of a mapped file.

use crate::Error;
use alloc::rc::Rc;
use runtime::{FrameAllocation, Handle};

#[derive(Clone)]
pub struct FrameSlice {
    pub base: usize,
    pub frames: Rc<Handle<FrameAllocation>>,
    pub first: u64,
    pub pages: u64,
}

impl FrameSlice {
    pub(crate) fn new(
        frames: Handle<FrameAllocation>,
        first: u64,
        pages: u64,
    ) -> Result<Self, Error> {
        let count = frames.frames()?;
        if pages == 0 || first.checked_add(pages).is_none_or(|end| end > count) {
            return Err(Error::InvalidData);
        }
        Ok(Self {
            base: 0,
            frames: Rc::new(frames),
            first,
            pages,
        })
    }

    pub fn read(&self, offset: usize, bytes: &mut [u8]) -> Result<(), Error> {
        self.bounds(offset, bytes.len())?;
        Ok(self
            .frames
            .read(self.first as usize * 4096 + offset, bytes)?)
    }

    pub fn write(&mut self, offset: usize, bytes: &[u8]) -> Result<(), Error> {
        self.bounds(offset, bytes.len())?;
        Ok(self
            .frames
            .borrow()
            .write(self.first as usize * 4096 + offset, bytes)?)
    }

    fn bounds(&self, offset: usize, length: usize) -> Result<(), Error> {
        if offset
            .checked_add(length)
            .is_none_or(|end| end > self.pages as usize * 4096)
        {
            return Err(Error::InvalidRequest);
        }
        Ok(())
    }
}
