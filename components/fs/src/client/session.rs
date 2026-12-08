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

    pub(crate) fn same_channel_id(&self, client: &Client<'_>) -> Result<u64, Error> {
        if self.id != 0 && Rc::ptr_eq(&self.channel, &client.channel) {
            Ok(self.id)
        } else {
            Err(Error::InvalidRequest)
        }
    }

    pub(super) fn address(&self, request: &mut Message) {
        request.tag = (self.id << 8) | (request.tag & 0xff);
    }

    /// Reads the opened or current name of a retained directory entry.
    pub fn dentry(
        &self,
        original: bool,
        deadline: u64,
    ) -> Result<Option<(super::NamedEntry, bool)>, Error> {
        let mut request = Message::new(protocol::SESSION_DENTRY, &[u64::from(original)])?;
        let response = protocol::call_with_reply(self, &mut request, deadline)?;
        decode_dentry(response)
    }

    /// Applies attributes and observes the held name in the same service request.
    pub fn start_observed_attributes(
        &self,
        attributes: crate::Attributes,
    ) -> Result<super::Pending<Option<(super::NamedEntry, bool)>>, Error> {
        let attributes = super::request::attributes_request(attributes)?;
        let mut words = [0; 7];
        words[..6].copy_from_slice(attributes.words());
        words[6] = 1;
        let mut request = Message::new(protocol::SET_ATTRIBUTES, &words)?;
        Ok(super::Pending::new(
            self.start_call(&mut request)?,
            (),
            |(), response| decode_dentry(response),
        ))
    }

    pub fn start_metadata(&self) -> Result<super::PendingMetadata, Error> {
        super::pending::metadata_call(
            self,
            Message::new(protocol::METADATA, &[])?,
            super::ScratchHold::default(),
        )
    }

    pub fn call(
        &self,
        request: &mut Message,
        deadline: Option<u64>,
    ) -> Result<ReceivedMessage, CallError> {
        self.address(request);
        self.channel.call(request, deadline)
    }

    pub(super) fn start_path_request<T, S>(
        &self,
        mut request: Message,
        state: S,
        decode: fn(S, ReceivedMessage) -> Result<T, Error>,
    ) -> Result<super::PathRequest<T, S>, Error> {
        self.address(&mut request);
        super::PathRequest::start(&self.channel, request, state, decode)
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

fn decode_dentry(response: ReceivedMessage) -> Result<Option<(super::NamedEntry, bool)>, Error> {
    let mut response = protocol::response_status(response)?;
    let (parent, length, unlinked, inline) = match response.words() {
        [] if response.handles().is_empty() => return Ok(None),
        &[device, inode, size, ref inline @ ..] if size >> 32 <= 1 => (
            (device, inode),
            size as u32 as usize,
            size >> 32 != 0,
            inline,
        ),
        _ => return Err(Error::InvalidData),
    };
    if !(1..=255).contains(&length) {
        return Err(Error::InvalidData);
    }
    let name = if response.handles().is_empty() {
        protocol::unpack_inline(inline, length)?
    } else if inline.is_empty() && response.handles().len() == 1 {
        let frame = super::response::complete_frame(&mut response)?;
        let mut name = alloc::vec![0; length];
        frame.read(0, &mut name)?;
        name
    } else {
        return Err(Error::InvalidData);
    };
    Ok(Some((super::NamedEntry { parent, name }, unlinked)))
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
