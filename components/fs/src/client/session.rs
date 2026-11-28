// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Retained identities multiplexed on their owning native connection.

use super::Client;
use crate::{Error, protocol};
use alloc::rc::Rc;
use runtime::{
    Call, Channel, Handle, Rights, Task,
    ipc::{CallError, Message, ReceivedMessage, WaitMode},
};

/// A file identity whose requests retain the authority of its original connection.
pub struct FileConnection {
    channel: Rc<Handle<Channel>>,
    id: u64,
}

impl Client<'_> {
    pub(super) fn file_connection(&self) -> Result<Rc<FileConnection>, Error> {
        let id = self.next_file.get();
        if id >= (1 << 56) - 1 {
            return Err(Error::NoSpace);
        }
        self.next_file.set(id + 1);
        Ok(Rc::new(FileConnection {
            channel: Rc::clone(&self.channel),
            id,
        }))
    }
}

impl FileConnection {
    pub(super) fn restricted(channel: Handle<Channel>) -> Self {
        Self {
            channel: Rc::new(channel),
            id: 0,
        }
    }

    pub(super) fn address(&self, request: &mut Message) {
        request.tag = (self.id << 8) | (request.tag & 0xff);
    }

    pub fn call(
        &self,
        request: &mut Message,
        deadline: Option<u64>,
    ) -> Result<ReceivedMessage, CallError> {
        self.address(request);
        self.channel.call(request, deadline)
    }

    pub fn start_call(&self, request: &mut Message) -> Result<Handle<Call>, runtime::Error> {
        self.address(request);
        self.channel.start_call(request)
    }

    pub(super) fn try_clone(self: &Rc<Self>, _rights: Rights) -> Result<Rc<Self>, Error> {
        Ok(Rc::clone(self))
    }

    pub(super) fn export(&self, task: &Handle<Task>) -> Result<Handle<Channel>, Error> {
        if self.id == 0 {
            return Ok(self
                .channel
                .try_clone(protocol::CHANNEL_RIGHTS | Rights::TRANSFER | Rights::DUPLICATE)?);
        }
        let (channel, server) = task.channel(
            protocol::CHANNEL_RIGHTS | Rights::TRANSFER | Rights::DUPLICATE,
            Rights::READ | Rights::WAIT | Rights::TRANSFER,
        )?;
        let mut request = Message::new(protocol::EXPORT, &[])?;
        protocol::transfer(&mut request, server, Rights::READ | Rights::WAIT)?;
        let deadline = runtime::thread::now_ns()?
            .checked_add(super::READ_TIMEOUT_NS)
            .ok_or(Error::Unavailable)?;
        protocol::response_result(protocol::call_with_reply(self, &mut request, deadline)?)?;
        Ok(channel)
    }
}

impl protocol::RequestChannel for FileConnection {
    fn start_call(&self, request: &mut Message) -> Result<Handle<Call>, runtime::Error> {
        self.start_call(request)
    }
    fn call(
        &self,
        request: &mut Message,
        deadline: Option<u64>,
    ) -> Result<ReceivedMessage, CallError> {
        self.call(request, deadline)
    }
}

impl Drop for FileConnection {
    fn drop(&mut self) {
        if self.id != 0
            && let Ok(mut request) = Message::new((self.id << 8) | protocol::CLOSE, &[])
        {
            // Queue the close after every submitted request, including an abandoned open.
            let _ = self.channel.send(&mut request, WaitMode::Forever);
        }
    }
}
