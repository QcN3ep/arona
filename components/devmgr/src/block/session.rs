// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Request submission, cancellation, and completion acknowledgement for block device sessions.

use crate::protocol::call as response;
use runtime::{
    Channel, FrameAllocation, Handle, Rights, Task,
    ipc::{Message, ReceivedMessage, Transfer},
};

use super::{CancelResult, Completion, Info, Status};
use crate::protocol::{empty, response_result};
use crate::{Error, device::Pending};

pub(super) const INFO: u64 = 2;
pub(super) const READ: u64 = 3;
pub(super) const WRITE: u64 = 4;
pub(super) const FLUSH: u64 = 5;
pub(super) const CANCEL: u64 = 6;
pub(super) const ACK: u64 = 7;
pub(super) const REGISTER_BUFFER: u64 = 8;
pub(super) const READ_SYNC: u64 = 9;
pub(super) const WRITE_SYNC: u64 = 10;
pub(super) const FLUSH_SYNC: u64 = 11;
pub(super) const WRITE_BATCH_SYNC: u64 = 12;

pub struct Session {
    channel: Handle<Channel>,
}

impl Session {
    pub fn channel(&self) -> &Handle<Channel> {
        &self.channel
    }

    pub fn from_channel(channel: Handle<Channel>) -> Result<Self, Error> {
        let session = Self { channel };
        session.info()?;
        Ok(session)
    }

    pub fn into_channel(self) -> Handle<Channel> {
        self.channel
    }

    pub fn open(
        task: &Handle<Task>,
        service: &Handle<Channel>,
        device: u32,
    ) -> Result<Self, Error> {
        Self::open_partition(task, service, device, 0)
    }

    /// Opens the whole disk (`partition == 0`) or one MBR primary partition.
    pub fn open_partition(
        task: &Handle<Task>,
        service: &Handle<Channel>,
        device: u32,
        partition: u32,
    ) -> Result<Self, Error> {
        Ok(Self {
            channel: crate::device::open(task, service, device, partition, None)?,
        })
    }

    pub fn start_open(
        task: &Handle<Task>,
        service: &Handle<Channel>,
        device: u32,
    ) -> Result<Pending<Self, Handle<Channel>>, Error> {
        Self::start_open_partition(task, service, device, 0)
    }

    pub fn start_open_partition(
        task: &Handle<Task>,
        service: &Handle<Channel>,
        device: u32,
        partition: u32,
    ) -> Result<Pending<Self, Handle<Channel>>, Error> {
        let (call, channel) = crate::device::open_call_partition(task, service, device, partition)?;
        Ok(Pending::new(call, channel, |channel, response| {
            Ok(Self {
                channel: crate::device::complete_open(channel, response)?,
            })
        }))
    }

    pub fn start_info(&self) -> Result<Pending<Info>, Error> {
        Ok(Pending::new(
            self.channel.start_call(&mut Message::new(INFO, &[])?)?,
            (),
            |(), response| info(response_result(response)?),
        ))
    }

    pub fn start_read(
        &self,
        id: u64,
        offset: u64,
        output: &Handle<FrameAllocation>,
        buffer_offset: usize,
        length: usize,
    ) -> Result<Pending<()>, Error> {
        self.start_transfer(READ, id, offset, output, buffer_offset, length)
    }

    pub fn start_write(
        &self,
        id: u64,
        offset: u64,
        input: &Handle<FrameAllocation>,
        buffer_offset: usize,
        length: usize,
    ) -> Result<Pending<()>, Error> {
        self.start_transfer(WRITE, id, offset, input, buffer_offset, length)
    }

    pub fn start_flush(&self, id: u64) -> Result<Pending<()>, Error> {
        self.start_empty(&mut Message::new(FLUSH, &[id])?)
    }

    pub fn start_cancel(&self, id: u64) -> Result<Pending<CancelResult>, Error> {
        Ok(Pending::new(
            self.channel.start_call(&mut Message::new(CANCEL, &[id])?)?,
            (),
            |(), response| cancellation(response_result(response)?),
        ))
    }

    pub fn start_acknowledge(&self, id: u64) -> Result<Pending<Completion>, Error> {
        Ok(Pending::new(
            self.channel.start_call(&mut Message::new(ACK, &[id, 1])?)?,
            (),
            |(), response| completion(response_result(response)?),
        ))
    }

    fn start_empty(&self, request: &mut Message) -> Result<Pending<()>, Error> {
        Ok(Pending::new(
            self.channel.start_call(request)?,
            (),
            |(), response| empty(response_result(response)?),
        ))
    }

    fn start_transfer(
        &self,
        method: u64,
        id: u64,
        offset: u64,
        frames: &Handle<FrameAllocation>,
        buffer_offset: usize,
        length: usize,
    ) -> Result<Pending<()>, Error> {
        self.start_empty(&mut transfer_request(
            method,
            id,
            offset,
            frames,
            buffer_offset,
            length,
        )?)
    }

    pub fn info(&self) -> Result<Info, Error> {
        let response = response(&self.channel, &mut Message::new(INFO, &[])?, None)?;
        info(response)
    }

    pub fn read(
        &self,
        id: u64,
        offset: u64,
        output: &Handle<FrameAllocation>,
        buffer_offset: usize,
        length: usize,
    ) -> Result<(), Error> {
        self.transfer(READ, id, offset, output, buffer_offset, length)
    }

    pub fn write(
        &self,
        id: u64,
        offset: u64,
        input: &Handle<FrameAllocation>,
        buffer_offset: usize,
        length: usize,
    ) -> Result<(), Error> {
        self.transfer(WRITE, id, offset, input, buffer_offset, length)
    }

    pub fn flush(&self, id: u64) -> Result<(), Error> {
        empty(response(
            &self.channel,
            &mut Message::new(FLUSH, &[id])?,
            None,
        )?)
    }

    pub fn cancel(&self, id: u64) -> Result<CancelResult, Error> {
        let response = response(&self.channel, &mut Message::new(CANCEL, &[id])?, None)?;
        cancellation(response)
    }

    pub fn register_buffer(
        &self,
        buffer: &Handle<FrameAllocation>,
        stride: usize,
    ) -> Result<(), Error> {
        let mut request = Message::new(REGISTER_BUFFER, &[stride as u64])?;
        request
            .push(Transfer {
                handle: buffer
                    .try_clone(Rights::READ_WRITE | Rights::MAP | Rights::TRANSFER)?
                    .into(),
                rights: Rights::READ_WRITE | Rights::MAP,
            })
            .map_err(|_| runtime::Error::Protocol)?;
        empty(response(&self.channel, &mut request, None)?)
    }

    pub fn read_sync(
        &self,
        id: u64,
        offset: u64,
        buffer_offset: usize,
        length: usize,
    ) -> Result<Completion, Error> {
        let response = response(
            &self.channel,
            &mut Message::new(
                READ_SYNC,
                &[id, offset, buffer_offset as u64, length as u64],
            )?,
            None,
        )?;
        completion(response)
    }

    pub fn write_sync(
        &self,
        id: u64,
        offset: u64,
        buffer_offset: usize,
        length: usize,
    ) -> Result<Completion, Error> {
        let response = response(
            &self.channel,
            &mut Message::new(
                WRITE_SYNC,
                &[id, offset, buffer_offset as u64, length as u64],
            )?,
            None,
        )?;
        completion(response)
    }

    pub fn flush_sync(&self, id: u64) -> Result<Completion, Error> {
        let response = response(&self.channel, &mut Message::new(FLUSH_SYNC, &[id])?, None)?;
        completion(response)
    }

    pub fn write_batch_sync(
        &self,
        base_id: u64,
        batch: &[(u64, usize)],
    ) -> Result<alloc::vec::Vec<Completion>, Error> {
        let count = batch.len();
        if count == 0 || count > 4 {
            return Err(Error::InvalidRequest);
        }
        let mut lens = [0usize; 4];
        let mut offsets = [0u64; 4];
        for (i, &(offset, len)) in batch.iter().enumerate() {
            offsets[i] = offset;
            lens[i] = len;
        }
        let len01 = (lens[0] as u64) | ((lens[1] as u64) << 32);
        let len23 = (lens[2] as u64) | ((lens[3] as u64) << 32);
        let reply = response(
            &self.channel,
            &mut Message::new(
                WRITE_BATCH_SYNC,
                &[
                    base_id,
                    count as u64,
                    len01,
                    len23,
                    offsets[0],
                    offsets[1],
                    offsets[2],
                    offsets[3],
                ],
            )?,
            None,
        )?;
        if reply.words().len() != count * 2 {
            return Err(runtime::Error::Protocol.into());
        }
        reply
            .words()
            .chunks_exact(2)
            .map(|words| decode_completion(words[0], words[1]))
            .collect()
    }

    pub fn acknowledge(&self, id: u64, deadline: Option<u64>) -> Result<Completion, Error> {
        self.acknowledge_mode(id, true, deadline)
    }

    pub fn try_acknowledge(&self, id: u64) -> Result<Completion, Error> {
        self.acknowledge_mode(id, false, None)
    }

    /// Acknowledges up to four completed requests in submission-independent order.
    /// No request is consumed unless the complete reply is delivered.
    pub fn acknowledge_many(
        &self,
        ids: &[u64],
        deadline: Option<u64>,
    ) -> Result<alloc::vec::Vec<Completion>, Error> {
        if ids.is_empty()
            || ids.len() > super::MAX_ACKNOWLEDGEMENTS
            || ids
                .iter()
                .enumerate()
                .any(|(index, id)| *id > u64::from(u32::MAX) || ids[..index].contains(id))
        {
            return Err(Error::InvalidRequest);
        }
        let mut words = [0; super::MAX_ACKNOWLEDGEMENTS + 1];
        words[..ids.len()].copy_from_slice(ids);
        words[ids.len()] = 1;
        let reply = response(
            &self.channel,
            &mut Message::new(ACK, &words[..ids.len() + 1])?,
            deadline,
        )?;
        if reply.words().len() != ids.len() * 2 {
            return Err(runtime::Error::Protocol.into());
        }
        reply
            .words()
            .chunks_exact(2)
            .map(|words| decode_completion(words[0], words[1]))
            .collect()
    }

    fn acknowledge_mode(
        &self,
        id: u64,
        wait: bool,
        deadline: Option<u64>,
    ) -> Result<Completion, Error> {
        let response = response(
            &self.channel,
            &mut Message::new(ACK, &[id, u64::from(wait)])?,
            deadline,
        )?;
        completion(response)
    }

    fn transfer(
        &self,
        method: u64,
        id: u64,
        offset: u64,
        frames: &Handle<FrameAllocation>,
        buffer_offset: usize,
        length: usize,
    ) -> Result<(), Error> {
        let mut request = transfer_request(method, id, offset, frames, buffer_offset, length)?;
        empty(response(&self.channel, &mut request, None)?)
    }
}

fn info(response: ReceivedMessage) -> Result<Info, Error> {
    let [
        capacity,
        origin,
        block_size,
        flags,
        max_transfer,
        max_requests,
    ] = *response.words()
    else {
        return Err(runtime::Error::Protocol.into());
    };
    if flags & !3 != 0
        || !block_size.is_power_of_two()
        || !(512..=4096).contains(&block_size)
        || capacity == 0
        || !capacity.is_multiple_of(block_size)
        || !origin.is_multiple_of(block_size)
        || origin.checked_add(capacity).is_none()
        || max_transfer < block_size
        || max_transfer > super::MAX_TRANSFER as u64
        || max_requests == 0
        || max_requests > super::MAX_REQUESTS as u64
    {
        return Err(runtime::Error::Protocol.into());
    }
    Ok(Info {
        capacity,
        origin,
        block_size: block_size as u32,
        read_only: flags & 1 != 0,
        flush: flags & 2 != 0,
        max_transfer: max_transfer as usize,
        max_requests: max_requests as usize,
    })
}

fn cancellation(response: ReceivedMessage) -> Result<CancelResult, Error> {
    match response.words() {
        [0] => Ok(CancelResult::Cancelled),
        [1] => Ok(CancelResult::Submitted),
        [2] => Ok(CancelResult::Completed),
        _ => Err(runtime::Error::Protocol.into()),
    }
}

fn completion(response: ReceivedMessage) -> Result<Completion, Error> {
    let [status, bytes] = *response.words() else {
        return Err(runtime::Error::Protocol.into());
    };
    decode_completion(status, bytes)
}

fn decode_completion(status: u64, bytes: u64) -> Result<Completion, Error> {
    let status = match status {
        0 => Status::Success,
        1 => Status::Io,
        2 => Status::Unsupported,
        3 => Status::Cancelled,
        _ => return Err(runtime::Error::Protocol.into()),
    };
    if bytes > super::MAX_TRANSFER as u64 {
        return Err(runtime::Error::Protocol.into());
    }
    Ok(Completion {
        status,
        bytes: bytes as usize,
    })
}

fn transfer_request(
    method: u64,
    id: u64,
    offset: u64,
    frames: &Handle<FrameAllocation>,
    buffer_offset: usize,
    length: usize,
) -> Result<Message, Error> {
    let rights = if method == READ {
        Rights::WRITE
    } else {
        Rights::READ
    };
    let mut request = Message::new(method, &[id, offset, buffer_offset as u64, length as u64])?;
    request
        .push(Transfer {
            handle: frames.try_clone(rights.union(Rights::TRANSFER))?.into(),
            rights,
        })
        .map_err(|_| runtime::Error::Protocol)?;
    Ok(request)
}
