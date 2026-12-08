// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Request encoding and buffers shared by blocking and asynchronous sessions.

use super::{
    Client, File, PAGE_SIZE,
    scratch::{ScratchBuffer, ScratchHold, ScratchPool},
};
use crate::{
    Error,
    protocol::{self, message_with_inline, transfer},
};
use alloc::rc::Rc;
use runtime::{Handle, Rights, Task, ipc::Message};

impl Client<'_> {
    pub(super) fn open_message(
        &self,
        method: u64,
        path: &[u8],
        _rights: Rights,
    ) -> Result<(Message, Rc<super::FileConnection>, ScratchHold), Error> {
        crate::path::components(path)?;
        let channel = self.file_connection()?;
        let (mut request, hold) =
            encode_path_request(&self.scratch, self.task, method, &[path.len() as u64], path)?;
        channel.address(&mut request);
        Ok((request, channel, hold))
    }

    pub(super) fn path_message(
        &self,
        method: u64,
        path: &[u8],
    ) -> Result<(Message, ScratchHold), Error> {
        crate::path::components(path)?;
        encode_path_request(&self.scratch, self.task, method, &[path.len() as u64], path)
    }

    pub(super) fn pair_message(
        &self,
        method: u64,
        source: &[u8],
        target: &[u8],
    ) -> Result<(Message, ScratchHold), Error> {
        crate::path::components(source)?;
        crate::path::components(target)?;
        let (first_buf, first_handle) = self.scratch.input(self.task, source)?;
        let (second_buf, second_handle) = self.scratch.input(self.task, target)?;
        let mut request = Message::new(method, &[source.len() as u64, target.len() as u64])?;
        transfer(&mut request, first_handle, Rights::READ)?;
        transfer(&mut request, second_handle, Rights::READ)?;
        let mut hold = ScratchHold::default();
        hold.push(first_buf);
        hold.push(second_buf);
        Ok((request, hold))
    }

    pub(super) fn symlink_message(
        &self,
        target: &[u8],
        path: &[u8],
    ) -> Result<(Message, ScratchHold), Error> {
        if target.is_empty() || target.len() >= PAGE_SIZE || target.contains(&0) {
            return Err(Error::InvalidRequest);
        }
        crate::path::components(path)?;
        let (target_buf, target_handle) = self.scratch.input(self.task, target)?;
        let (path_buf, path_handle) = self.scratch.input(self.task, path)?;
        let mut request =
            Message::new(protocol::SYMLINK, &[target.len() as u64, path.len() as u64])?;
        transfer(&mut request, target_handle, Rights::READ)?;
        transfer(&mut request, path_handle, Rights::READ)?;
        let mut hold = ScratchHold::default();
        hold.push(target_buf);
        hold.push(path_buf);
        Ok((request, hold))
    }
}

impl File<'_> {
    pub(super) fn write_message(
        &self,
        method: u64,
        offset: usize,
        input: &[u8],
        maximum: Option<usize>,
    ) -> Result<(Message, ScratchBuffer), Error> {
        let (buffer, handle) = self.scratch.input(self.task, input)?;
        let words = [
            offset as u64,
            input.len() as u64,
            maximum.unwrap_or(0) as u64,
        ];
        let mut request = Message::new(
            method,
            if maximum.is_some() {
                &words
            } else {
                &words[..2]
            },
        )?;
        transfer(&mut request, handle, Rights::READ)?;
        Ok((request, buffer))
    }
}

pub(super) fn encode_path_request(
    scratch: &Rc<ScratchPool>,
    task: &Handle<Task>,
    tag: u64,
    header: &[u64],
    path: &[u8],
) -> Result<(Message, ScratchHold), Error> {
    if let Some(message) = message_with_inline(tag, header, path) {
        return Ok((message, ScratchHold::default()));
    }
    let (buffer, handle) = scratch.input(task, path)?;
    let mut message = Message::new(tag, header)?;
    transfer(&mut message, handle, Rights::READ)?;
    let mut hold = ScratchHold::default();
    hold.push(buffer);
    Ok((message, hold))
}

pub(super) fn output_request(
    scratch: &Rc<ScratchPool>,
    task: &Handle<Task>,
    mut request: Message,
    length: usize,
) -> Result<(Message, ScratchBuffer), Error> {
    let (buffer, handle) = scratch.output(task, length)?;
    transfer(&mut request, handle, Rights::WRITE)?;
    Ok((request, buffer))
}

pub(super) fn attributes_request(attributes: crate::Attributes) -> Result<Message, Error> {
    attributes.validate()?;
    let encoded = attributes.encode();
    let mut words = [0u64; 6];
    for (word, chunk) in words.iter_mut().zip(encoded.as_chunks::<8>().0) {
        *word = u64::from_le_bytes(*chunk);
    }
    Ok(Message::new(protocol::SET_ATTRIBUTES, &words)?)
}
