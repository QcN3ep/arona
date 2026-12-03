// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use super::{CallReference, ChannelError, Message};
use crate::{
    task::{HandleEntry, Task},
    thread::Waker,
};
use arrayvec::ArrayVec;

/// # Safety
///
/// Operations and drop must retain the kernel mappings required by the memory manager.
pub struct Reply {
    reference: ReplyReference,
}

/// # Safety
///
/// Operations and drop must retain the kernel mappings required by the memory manager.
#[derive(Clone)]
pub struct ReplyReference(CallReference);

pub fn active_replies() -> usize {
    super::call::active_calls()
}

impl Reply {
    pub(crate) fn new(reference: CallReference) -> Self {
        Self {
            reference: ReplyReference(reference),
        }
    }

    pub(crate) fn reference(&self) -> ReplyReference {
        self.reference.clone()
    }
}

impl ReplyReference {
    pub(crate) fn destination(&self) -> Result<Task, ChannelError> {
        self.0
            .destination_task()
            .map_err(|_| ChannelError::InvalidState)
    }

    pub(crate) fn complete_handoff(
        &self,
        commit: impl FnOnce(&mut ArrayVec<HandleEntry, { super::MESSAGE_HANDLES }>) -> Message,
    ) -> Result<Option<Waker>, ChannelError> {
        self.0.complete_handoff(commit)
    }

    pub(crate) fn notify(&self) {
        self.0.notify();
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        self.reference.0.fail(ChannelError::ServerGone);
    }
}
