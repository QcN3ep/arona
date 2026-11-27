// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Reusable mapped scratch pages for client IPC payloads.

use super::PAGE_SIZE;
use crate::Error;
use alloc::{boxed::Box, rc::Rc, vec::Vec};
use core::cell::RefCell;
use runtime::{
    FrameAllocation, Handle, Rights, Task,
    memory::{MappedPages, Permissions},
};

const MAX_POOLED_PAGES: usize = 16;
const POOL_RIGHTS: Rights = Rights::READ_WRITE
    .union(Rights::MAP)
    .union(Rights::TRANSFER)
    .union(Rights::DUPLICATE);

/// Shared pool of reusable mapped scratch pages owned by a [`super::Client`].
pub struct ScratchPool {
    pages: RefCell<[Option<Box<ScratchPage>>; MAX_POOLED_PAGES]>,
}

struct ScratchPage {
    frames: Handle<FrameAllocation>,
    mapping: Option<MappedPages>,
}

/// Leased scratch buffer backed by a reusable mapped page or a multi-page allocation.
///
/// Buffers are returned to [`ScratchPool`] only via [`Self::recycle`] after the server
/// replies, so an abandoned in-flight request never aliases a pooled page.
pub struct ScratchBuffer {
    pool: Option<Rc<ScratchPool>>,
    page: Box<ScratchPage>,
}

/// Retains leased input scratch buffers until an asynchronous RPC completes.
#[derive(Default)]
pub struct ScratchHold(Vec<ScratchBuffer>);

impl ScratchPool {
    pub(super) fn new() -> Rc<Self> {
        Rc::new(Self {
            pages: RefCell::new([const { None }; MAX_POOLED_PAGES]),
        })
    }

    pub(super) fn lease(
        self: &Rc<Self>,
        task: &Handle<Task>,
        length: usize,
    ) -> Result<ScratchBuffer, Error> {
        let count = length.div_ceil(PAGE_SIZE).max(1);
        if count == 1
            && let Some(page) = self.pages.borrow_mut().iter_mut().find_map(Option::take)
        {
            return Ok(ScratchBuffer {
                pool: Some(Rc::clone(self)),
                page,
            });
        }
        let frames = task.allocate(count as u64, POOL_RIGHTS)?;
        let mapping = MappedPages::map(&frames, 0, count as u64, Permissions::ReadWrite).ok();
        Ok(ScratchBuffer {
            pool: (count == 1).then(|| Rc::clone(self)),
            page: Box::new(ScratchPage { frames, mapping }),
        })
    }

    pub(super) fn input(
        self: &Rc<Self>,
        task: &Handle<Task>,
        bytes: &[u8],
    ) -> Result<(ScratchBuffer, Handle<FrameAllocation>), Error> {
        let mut buffer = self.lease(task, bytes.len())?;
        buffer.write(0, bytes)?;
        let handle = buffer.clone_handle(Rights::READ | Rights::TRANSFER)?;
        Ok((buffer, handle))
    }

    pub(super) fn output(
        self: &Rc<Self>,
        task: &Handle<Task>,
        length: usize,
    ) -> Result<(ScratchBuffer, Handle<FrameAllocation>), Error> {
        let buffer = self.lease(task, length)?;
        let handle = buffer.clone_handle(Rights::WRITE | Rights::TRANSFER)?;
        Ok((buffer, handle))
    }
}

impl ScratchBuffer {
    pub(super) fn read(&self, offset: usize, output: &mut [u8]) -> Result<(), Error> {
        if let Some(mapping) = &self.page.mapping {
            mapping.read(offset, output)?;
        } else {
            self.page.frames.read(offset, output)?;
        }
        Ok(())
    }

    pub(super) fn write(&mut self, offset: usize, input: &[u8]) -> Result<(), Error> {
        if let Some(mapping) = &self.page.mapping {
            mapping.write(offset, input)?;
        } else {
            self.page.frames.write(offset, input)?;
        }
        Ok(())
    }

    pub(super) fn clone_handle(&self, rights: Rights) -> Result<Handle<FrameAllocation>, Error> {
        Ok(self.page.frames.try_clone(rights)?)
    }

    pub(super) fn recycle(self) {
        if let Some(pool) = self.pool
            && let Some(slot) = pool
                .pages
                .borrow_mut()
                .iter_mut()
                .find(|slot| slot.is_none())
        {
            *slot = Some(self.page);
        }
    }
}

impl ScratchHold {
    pub(super) fn push(&mut self, buffer: ScratchBuffer) {
        self.0.push(buffer);
    }

    pub(super) fn recycle(self) {
        for buffer in self.0 {
            buffer.recycle();
        }
    }
}
