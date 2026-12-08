// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Filesystem requests that can await space on their native channel before submission.

use crate::Error;
use alloc::{boxed::Box, rc::Rc};
use runtime::{
    Call, Channel, Handle, KernelError,
    ipc::{self, Message, PEER_CLOSED, READABLE, ReceivedMessage, WRITABLE, WaitItem, WaitMode},
};

enum Submission {
    Waiting(Rc<Handle<Channel>>, Box<Message>),
    Sent(Handle<Call>),
    Canceled,
}

/// Retains request buffers and transferred handles while a path request awaits capacity or a reply.
#[must_use = "Dropping the request abandons its result"]
pub struct PathRequest<T, S> {
    submission: Submission,
    state: Option<S>,
    decode: fn(S, ReceivedMessage) -> Result<T, Error>,
}

impl<T, S> PathRequest<T, S> {
    pub(super) fn start(
        channel: &Rc<Handle<Channel>>,
        mut message: Message,
        state: S,
        decode: fn(S, ReceivedMessage) -> Result<T, Error>,
    ) -> Result<Self, Error> {
        let submission = match channel.start_call(&mut message) {
            Ok(call) => Submission::Sent(call),
            Err(runtime::Error::Kernel(KernelError::WouldBlock)) => {
                Submission::Waiting(Rc::clone(channel), Box::new(message))
            }
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            submission,
            state: Some(state),
            decode,
        })
    }

    pub fn wait_item(&self) -> Option<WaitItem<'_>> {
        match &self.submission {
            Submission::Waiting(channel, _) => Some(WaitItem::new(channel, WRITABLE | PEER_CLOSED)),
            Submission::Sent(call) => Some(WaitItem::new(call, READABLE)),
            Submission::Canceled => None,
        }
    }

    pub fn try_complete(&mut self) -> Result<T, Error> {
        if let Submission::Waiting(channel, message) = &mut self.submission {
            self.submission = Submission::Sent(channel.start_call(message)?);
        }
        let Submission::Sent(call) = &self.submission else {
            return Err(runtime::Error::Kernel(KernelError::InvalidState).into());
        };
        let reply = call.try_receive()?;
        let state = self
            .state
            .take()
            .ok_or(runtime::Error::Kernel(KernelError::InvalidState))?;
        (self.decode)(state, reply)
    }

    pub fn wait(&mut self, mode: WaitMode) -> Result<T, Error> {
        loop {
            match self.try_complete() {
                Err(Error::Runtime(runtime::Error::Kernel(KernelError::WouldBlock))) => {
                    let item = self
                        .wait_item()
                        .ok_or(runtime::Error::Kernel(KernelError::InvalidState))?;
                    ipc::wait_many(&[item], mode)?;
                }
                result => return result,
            }
        }
    }

    pub fn cancel(&mut self) -> Result<(), Error> {
        if let Submission::Sent(call) = &self.submission {
            call.cancel()?;
        }
        self.submission = Submission::Canceled;
        self.state = None;
        Ok(())
    }
}
