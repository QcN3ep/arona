// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Asynchronous inode and path requests for extended attributes.

use super::{Client, Directory, File, PathRequest, ScratchBuffer, ScratchHold, ScratchPool};
use crate::{CreateOwner, Error, MAX_XATTR_SIZE, Timestamp, Xattr, protocol};
use alloc::{rc::Rc, vec, vec::Vec};
use runtime::{
    Handle, Rights, Task,
    ipc::{Message, ReceivedMessage},
};

/// One extended attribute operation and the caller's filesystem credentials.
#[derive(Clone, Copy)]
pub struct XattrRequest<'a> {
    pub owner: CreateOwner<'a>,
    pub operation: Xattr<'a>,
    pub capacity: usize,
    pub changed: Option<Timestamp>,
}

type ReplyState = (ScratchHold, Option<ScratchBuffer>, usize);
pub type PendingXattr = PathRequest<(usize, Vec<u8>), ReplyState>;

impl Client<'_> {
    pub fn start_xattr_at(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        follow: bool,
        request: XattrRequest<'_>,
    ) -> Result<PendingXattr, Error> {
        let payload = request.payload()?;
        let words = request.words(payload.len());
        let (message, hold) =
            self.relative_path(protocol::XATTR, directory, u64::from(follow), path, &words)?;
        let (message, state) = attach(
            &self.scratch,
            self.task,
            message,
            hold,
            &payload,
            request.capacity,
        )?;
        PathRequest::start(&self.channel, message, state, complete)
    }
}

impl File<'_> {
    pub fn start_xattr(&self, request: XattrRequest<'_>) -> Result<PendingXattr, Error> {
        let payload = request.payload()?;
        let message = Message::new(protocol::XATTR, &request.words(payload.len()))?;
        let (message, state) = attach(
            &self.scratch,
            self.task,
            message,
            ScratchHold::default(),
            &payload,
            request.capacity,
        )?;
        self.channel.start_path_request(message, state, complete)
    }
}

impl Directory<'_> {
    pub fn start_xattr(&self, request: XattrRequest<'_>) -> Result<PendingXattr, Error> {
        self.file.start_xattr(request)
    }
}

impl XattrRequest<'_> {
    fn words(self, length: usize) -> [u64; 3] {
        [self.operation.code(), self.capacity as u64, length as u64]
    }

    fn payload(self) -> Result<Vec<u8>, Error> {
        self.operation.validate()?;
        if self.owner.groups.len() > protocol::MAX_CREATE_GROUPS
            || self.capacity > MAX_XATTR_SIZE
            || self.operation.mutates() && self.capacity != 0
            || self
                .changed
                .is_some_and(|time| !self.operation.mutates() || time.nanoseconds >= 1_000_000_000)
        {
            return Err(Error::InvalidRequest);
        }
        let name = self.operation.name().unwrap_or_default();
        let value = match self.operation {
            Xattr::Set { value, .. } => value,
            _ => &[],
        };
        let mut bytes = Vec::with_capacity(
            crate::xattr::HEADER_SIZE + self.owner.groups.len() * 4 + name.len() + value.len(),
        );
        for word in [
            u64::from(self.owner.uid) | (u64::from(self.owner.gid) << 32),
            self.owner.groups.len() as u64,
            name.len() as u64,
            self.changed.map_or(0, |time| time.seconds as u64),
            self.changed
                .map_or(u64::MAX, |time| u64::from(time.nanoseconds)),
        ] {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        for gid in self.owner.groups {
            bytes.extend_from_slice(&gid.to_le_bytes());
        }
        bytes.extend_from_slice(name);
        bytes.extend_from_slice(value);
        Ok(bytes)
    }
}

fn attach(
    scratch: &Rc<ScratchPool>,
    task: &Handle<Task>,
    mut message: Message,
    mut hold: ScratchHold,
    payload: &[u8],
    capacity: usize,
) -> Result<(Message, ReplyState), Error> {
    let (input, handle) = scratch.input(task, payload)?;
    protocol::transfer(&mut message, handle, Rights::READ)?;
    hold.push(input);
    let output = if capacity == 0 {
        None
    } else {
        let (output, handle) = scratch.output(task, capacity)?;
        protocol::transfer(&mut message, handle, Rights::WRITE)?;
        Some(output)
    };
    Ok((message, (hold, output, capacity)))
}

fn complete(
    (hold, output, capacity): ReplyState,
    response: ReceivedMessage,
) -> Result<(usize, Vec<u8>), Error> {
    hold.recycle();
    let response = protocol::response_status(response)?;
    let [length] = *response.words() else {
        return Err(Error::InvalidData);
    };
    if length > MAX_XATTR_SIZE as u64 || !response.handles().is_empty() {
        return Err(Error::InvalidData);
    }
    let length = length as usize;
    let bytes = if let Some(output) = output {
        if length > capacity {
            return Err(Error::InvalidData);
        }
        let mut bytes = vec![0; length];
        if !bytes.is_empty() {
            output.read(0, &mut bytes)?;
        }
        output.recycle();
        bytes
    } else {
        Vec::new()
    };
    Ok((length, bytes))
}
