// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Task-level IPC operations (channel send/receive/call/reply and multi-wait).

use super::{
    Handle, HandleEntry, HandleError, ObjectReference, ObjectType, Rights, Task, TaskError,
    TransferRequest,
};
use crate::{
    hardware::{self, cpu::InterruptGuard},
    ipc::{
        Call, CallReference, ChannelError, ChannelReference, MESSAGE_HANDLES, Message,
        ReceivedMessage, WaitItem, WaitManyResult, WaitMode,
    },
    thread::{self, ThreadError},
};

impl Task {
    pub fn try_send(
        &self,
        channel: Handle,
        message: Message,
        transfers: &[TransferRequest],
    ) -> Result<(), TaskError> {
        self.send_with(channel, message, transfers, WaitMode::NonBlocking)
    }

    pub fn send(
        &self,
        channel: Handle,
        message: Message,
        transfers: &[TransferRequest],
    ) -> Result<(), TaskError> {
        self.send_with(channel, message, transfers, WaitMode::Blocking)
    }

    pub fn send_until(
        &self,
        channel: Handle,
        message: Message,
        transfers: &[TransferRequest],
        deadline_ns: u64,
    ) -> Result<(), TaskError> {
        self.send_with(channel, message, transfers, WaitMode::Deadline(deadline_ns))
    }

    pub fn try_receive(
        &self,
        channel: Handle,
        handle_capacity: usize,
    ) -> Result<ReceivedMessage, TaskError> {
        self.receive_with(channel, handle_capacity, WaitMode::NonBlocking)
    }

    pub fn receive(
        &self,
        channel: Handle,
        handle_capacity: usize,
    ) -> Result<ReceivedMessage, TaskError> {
        self.receive_with(channel, handle_capacity, WaitMode::Blocking)
    }

    pub fn receive_until(
        &self,
        channel: Handle,
        handle_capacity: usize,
        deadline_ns: u64,
    ) -> Result<ReceivedMessage, TaskError> {
        self.receive_with(channel, handle_capacity, WaitMode::Deadline(deadline_ns))
    }

    pub fn call(
        &self,
        channel: Handle,
        message: Message,
        transfers: &[TransferRequest],
    ) -> Result<ReceivedMessage, TaskError> {
        self.call_with(channel, message, transfers, None)
    }

    pub fn call_until(
        &self,
        channel: Handle,
        message: Message,
        transfers: &[TransferRequest],
        deadline_ns: u64,
    ) -> Result<ReceivedMessage, TaskError> {
        self.call_with(
            channel,
            message,
            transfers,
            (deadline_ns != u64::MAX).then_some(deadline_ns),
        )
    }

    fn call_with(
        &self,
        handle: Handle,
        message: Message,
        transfers: &[TransferRequest],
        deadline: Option<u64>,
    ) -> Result<ReceivedMessage, TaskError> {
        self.call_deliver(handle, message, transfers, deadline, &mut false, |_, _| {
            Ok(())
        })
    }

    pub(crate) fn call_deliver(
        &self,
        handle: Handle,
        message: Message,
        transfers: &[TransferRequest],
        deadline: Option<u64>,
        committed: &mut bool,
        deliver: impl FnOnce(&ReceivedMessage, &[HandleEntry]) -> Result<(), TaskError>,
    ) -> Result<ReceivedMessage, TaskError> {
        let mode = deadline.map_or(WaitMode::Blocking, WaitMode::Deadline);
        let (call, handoff) = self.submit_call_handoff(handle, message, transfers, mode)?;
        *committed = true;
        call.wait_with_handoff(handoff, deliver)
    }

    pub fn start_call(
        &self,
        handle: Handle,
        message: Message,
        transfers: &[TransferRequest],
    ) -> Result<Call, TaskError> {
        let (call, handoff) =
            self.submit_call_handoff(handle, message, transfers, WaitMode::NonBlocking)?;
        if let Some(waker) = handoff {
            waker.wake();
        }
        Ok(call)
    }

    fn submit_call_handoff(
        &self,
        handle: Handle,
        message: Message,
        transfers: &[TransferRequest],
        mode: WaitMode,
    ) -> Result<(Call, Option<thread::Waker>), TaskError> {
        let deadline = mode.deadline();
        let channel = self.channel(handle, Rights::READ | Rights::WRITE)?;
        let (call, reply) = {
            let _interrupts = InterruptGuard::new();
            self.active_resources()?
                .as_ref()
                .unwrap()
                .handles
                .validate_transfer::<{ MESSAGE_HANDLES - 1 }>(transfers)?;
            Call::new(self, deadline)?
        };
        let mut reply = Some(reply);
        let handoff = channel.send_with_handoff(message, mode, true, || {
            let guard = self.active_resources()?;
            let table = &guard.as_ref().unwrap().handles;
            table.get(handle, ObjectType::Channel, Rights::READ | Rights::WRITE)?;
            if let Some(deadline) = deadline
                && hardware::timer().now_ns().map_err(ThreadError::from)? >= deadline
            {
                return Err(ChannelError::TimedOut.into());
            }
            table.transfer_out::<{ MESSAGE_HANDLES - 1 }, TaskError>(
                transfers,
                Some(HandleEntry::reply(reply.take().unwrap())),
                |objects| channel.check_transfer(objects).map_err(Into::into),
            )
        })?;
        Ok((call, handoff))
    }

    pub(crate) fn receive_call_deliver(
        &self,
        call: &CallReference,
        deliver: impl FnOnce(&ReceivedMessage, &[HandleEntry]) -> Result<(), TaskError>,
    ) -> Result<ReceivedMessage, TaskError> {
        let _interrupts = InterruptGuard::new();
        if !call.destination_task()?.same(self) {
            return Err(HandleError::Denied.into());
        }
        let result = {
            let guard = self.active_resources()?;
            call.receive_with(&guard.as_ref().unwrap().handles, deliver)
        };
        call.notify();
        result
    }

    pub(crate) fn reply_handoff(
        &self,
        handle: Handle,
        message: Message,
        transfers: &[TransferRequest],
    ) -> Result<Option<thread::Waker>, TaskError> {
        let _interrupts = InterruptGuard::new();
        let ObjectReference::Reply(reply) = self.get(handle, ObjectType::Reply, Rights::WRITE)?
        else {
            unreachable!("invalid reply handle type");
        };
        let result = {
            let target = reply.destination()?;
            target.ensure_live()?;
            self.active_resources()?
                .as_ref()
                .unwrap()
                .handles
                .reply_to_handoff(handle, &reply, message, transfers)
        };
        reply.notify();
        result
    }

    pub fn reply(
        &self,
        handle: Handle,
        message: Message,
        transfers: &[TransferRequest],
    ) -> Result<(), TaskError> {
        if let Some(waker) = self.reply_handoff(handle, message, transfers)? {
            waker.wake();
        }
        Ok(())
    }

    pub fn try_wait_many(&self, items: &[WaitItem]) -> Result<WaitManyResult, TaskError> {
        self.wait_many_with(items, WaitMode::NonBlocking)
    }

    pub fn wait_many(&self, items: &[WaitItem]) -> Result<WaitManyResult, TaskError> {
        self.wait_many_with(items, WaitMode::Blocking)
    }

    pub fn wait_many_until(
        &self,
        items: &[WaitItem],
        deadline_ns: u64,
    ) -> Result<WaitManyResult, TaskError> {
        self.wait_many_with(items, WaitMode::Deadline(deadline_ns))
    }

    fn wait_many_with(
        &self,
        items: &[WaitItem],
        mode: WaitMode,
    ) -> Result<WaitManyResult, TaskError> {
        Ok(crate::ipc::wait::wait_many(
            self,
            items.len(),
            |index| Ok(items[index]),
            mode,
        )?)
    }

    pub(crate) fn send_with(
        &self,
        handle: Handle,
        message: Message,
        transfers: &[TransferRequest],
        mode: WaitMode,
    ) -> Result<(), TaskError> {
        let channel = self.channel(handle, Rights::WRITE)?;
        {
            let _interrupts = InterruptGuard::new();
            self.active_resources()?
                .as_ref()
                .unwrap()
                .handles
                .validate_transfer::<MESSAGE_HANDLES>(transfers)?;
        }
        channel.send_with(message, mode, false, || {
            let guard = self.active_resources()?;
            let table = &guard.as_ref().unwrap().handles;
            table.get(handle, ObjectType::Channel, Rights::WRITE)?;
            table.transfer_out::<MESSAGE_HANDLES, _>(transfers, None, |objects| {
                channel.check_transfer(objects).map_err(Into::into)
            })
        })
    }

    fn receive_with(
        &self,
        handle: Handle,
        capacity: usize,
        mode: WaitMode,
    ) -> Result<ReceivedMessage, TaskError> {
        self.receive_deliver(handle, capacity, mode, |_, _| Ok(()))
    }

    pub(crate) fn receive_deliver(
        &self,
        handle: Handle,
        capacity: usize,
        mode: WaitMode,
        mut deliver: impl FnMut(&ReceivedMessage, &[HandleEntry]) -> Result<(), TaskError>,
    ) -> Result<ReceivedMessage, TaskError> {
        let channel = self.channel(handle, Rights::READ)?;
        channel.receive_with(mode, capacity, |message, has_reply, entries| {
            self.get(handle, ObjectType::Channel, Rights::READ)?;
            let mut reservation = self.reserve_handles(entries.len())?;
            let response = ReceivedMessage::new(*message, reservation.handles.clone(), has_reply);
            deliver(&response, entries)?;
            reservation.publish_received(entries)?;
            Ok(response.handles().iter().copied().collect())
        })
    }

    fn channel(&self, handle: Handle, rights: Rights) -> Result<ChannelReference, TaskError> {
        let ObjectReference::Channel(channel) = self.get(handle, ObjectType::Channel, rights)?
        else {
            unreachable!("invalid channel handle type");
        };
        Ok(channel)
    }
}
