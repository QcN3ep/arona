// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use super::error::CallError;
use crate::{
    ipc::{
        Channel, Event, MESSAGE_HANDLES, Message, Port, PortReference, ReceivedMessage, Timer,
        WaitItem, WaitMode,
    },
    memory::AddressSpace,
    task::{Object, ObjectReference, Task, TaskError, TaskState, TransferRequest},
};
use abi::{Error, Handle, ObjectType, Return, Rights, method};
use arrayvec::ArrayVec;

pub(super) fn create(
    caller: &Task,
    target: &Task,
    method: u64,
    args: [u64; 5],
) -> Result<[u64; 2], CallError> {
    if !matches!(target.state(), TaskState::Created | TaskState::Active) {
        return Err(Error::InvalidState.into());
    }
    match method {
        method::task::CHANNEL => {
            let first = rights(args[0], ObjectType::Channel)?;
            let second = rights(args[1], ObjectType::Channel)?;
            let [first, second] = super::object::create(caller, [first, second], || {
                let (first, second) = Channel::pair()?;
                Ok([Object::Channel(first), Object::Channel(second)])
            })?;
            Ok([first.raw(), second.raw()])
        }
        method::task::EVENT => {
            let rights = rights(args[0], ObjectType::Event)?;
            let [event] =
                super::object::create(caller, [rights], || Ok([Object::Event(Event::new()?)]))?;
            Ok([event.raw(), 0])
        }
        method::task::TIMER => {
            let rights = rights(args[2], ObjectType::Timer)?;
            let ObjectReference::Event(event) =
                caller.get(Handle::from_raw(args[0]), ObjectType::Event, Rights::SIGNAL)?
            else {
                unreachable!()
            };
            let [timer] = super::object::create(caller, [rights], || {
                Ok([Object::Timer(Timer::new(event, args[1])?)])
            })?;
            Ok([timer.raw(), 0])
        }
        method::task::PORT => {
            let rights = rights(args[0], ObjectType::Port)?;
            let [port] =
                super::object::create(caller, [rights], || Ok([Object::Port(Port::new()?)]))?;
            Ok([port.raw(), 0])
        }
        _ => Err(Error::Unsupported.into()),
    }
}
fn rights(raw: u64, kind: ObjectType) -> Result<Rights, CallError> {
    let rights = Rights::from_bits(raw).ok_or(Error::InvalidArgument)?;
    if !kind.supported_rights().contains(rights) {
        return Err(Error::InvalidArgument.into());
    }
    Ok(rights)
}

pub(super) fn invoke(
    caller: &Task,
    handle: Handle,
    object: ObjectReference,
    method: u64,
    args: [u64; 5],
) -> Result<Return, CallError> {
    match object {
        ObjectReference::Channel(_) => match method {
            method::channel::SEND => {
                let (message, transfers) = read_message(caller, args[0])?;
                caller.send_with(handle, message, &transfers, mode(args[1]))?;
            }
            method::channel::RECEIVE => return receive(caller, handle, args),
            method::channel::CALL => return request(caller, handle, args),
            method::channel::START_CALL => {
                let (message, transfers) = read_message(caller, args[0])?;
                let [pending] =
                    super::object::create(caller, [ObjectType::Call.supported_rights()], || {
                        Ok([Object::Call(
                            caller.start_call(handle, message, &transfers)?,
                        )])
                    })?;
                return Ok(Return::success([pending.raw(), 0]));
            }
            method::channel::REPLY_RECEIVE => return reply_receive(caller, handle, args),
            _ => return Err(Error::Unsupported.into()),
        },
        ObjectReference::Call(pending) => match method {
            method::call::RECEIVE => {
                caller.check_user_memory(args[0] as usize, abi::ipc::Message::SIZE, true)?;
                let output = caller.user_address_space()?;
                caller.receive_call_deliver(&pending, |response, entries| {
                    write_message(&output, args[0] as usize, response, |index| {
                        Ok((entries[index].object.kind(), entries[index].rights))
                    })
                })?;
                return Ok(Return::success([abi::ipc::Message::SIZE as u64, 0]));
            }
            method::call::CANCEL => pending.cancel()?,
            _ => return Err(Error::Unsupported.into()),
        },
        ObjectReference::Reply(_) => {
            let (message, transfers) = read_message(caller, args[0])?;
            caller.reply(handle, message, &transfers)?;
        }
        ObjectReference::Event(event) => event.signal(args[0])?,
        ObjectReference::Port(port) => match method {
            method::port::BIND => {
                port.bind(caller, Handle::from_raw(args[0]), args[1], args[2], args[3])?;
            }
            method::port::UNBIND => port.unbind(args[0])?,
            method::port::QUEUE => port.queue(args[0], args[1])?,
            method::port::WAIT => return port_wait(caller, &port, args),
            _ => return Err(Error::Unsupported.into()),
        },
        ObjectReference::Timer(timer) => match method {
            method::timer::ARM => timer.arm(args[0])?,
            method::timer::CANCEL => timer.cancel()?,
            _ => return Err(Error::Unsupported.into()),
        },
        _ => return Err(Error::Unsupported.into()),
    }
    Ok(Return::success([0; 2]))
}
fn read_message(
    caller: &Task,
    address: u64,
) -> Result<(Message, ArrayVec<TransferRequest, MESSAGE_HANDLES>), CallError> {
    let mut bytes = [0; abi::ipc::Message::SIZE];
    caller.read_user(address as usize, &mut bytes)?;
    let wire = abi::ipc::Message::decode(&bytes)?;
    if wire.has_reply {
        return Err(Error::InvalidArgument.into());
    }
    let mut transfers = ArrayVec::new();
    for descriptor in wire.handles[..wire.handle_count].iter().flatten() {
        let (kind, _) = caller.handle_info(descriptor.handle)?;
        if ObjectType::from_raw(descriptor.kind) != Some(kind) {
            return Err(Error::WrongType.into());
        }
        transfers.push(TransferRequest {
            handle: descriptor.handle,
            rights: descriptor.rights,
        });
    }
    Ok((
        Message::new(wire.tag, &wire.words[..wire.word_count])?,
        transfers,
    ))
}
fn reply_receive(caller: &Task, handle: Handle, args: [u64; 5]) -> Result<Return, CallError> {
    if args[3] > MESSAGE_HANDLES as u64 {
        return Err(Error::InvalidArgument.into());
    }
    caller.check_user_memory(args[2] as usize, abi::ipc::Message::SIZE, true)?;
    let output = caller.user_address_space()?;
    let mut replied = false;
    let mut handoff = None;
    if args[0] != 0 {
        let (reply_msg, reply_transfers) = read_message(caller, args[1])?;
        handoff = caller.reply_handoff(Handle::from_raw(args[0]), reply_msg, &reply_transfers)?;
        replied = true;
    }
    let result = caller.receive_deliver_handoff(
        handle,
        args[3] as usize,
        mode(args[4]),
        handoff,
        |response, entries| {
            write_message(&output, args[2] as usize, response, |index| {
                Ok((entries[index].object.kind(), entries[index].rights))
            })
        },
    );
    Ok(match result {
        Ok(_) => Return::success([abi::ipc::Message::SIZE as u64, u64::from(replied)]),
        Err(TaskError::Channel(crate::ipc::ChannelError::BufferTooSmall(needed))) => Return {
            values: [needed as u64, u64::from(replied)],
            ..Return::failure(Error::BufferTooSmall, [0; 2])
        },
        Err(error) => Return {
            values: [0, u64::from(replied)],
            ..Return::failure(error.into(), [0; 2])
        },
    })
}
fn receive(caller: &Task, handle: Handle, args: [u64; 5]) -> Result<Return, CallError> {
    if args[1] > MESSAGE_HANDLES as u64 {
        return Err(Error::InvalidArgument.into());
    }
    caller.check_user_memory(args[0] as usize, abi::ipc::Message::SIZE, true)?;
    let output = caller.user_address_space()?;
    caller.receive_deliver(
        handle,
        args[1] as usize,
        mode(args[2]),
        |response, entries| {
            write_message(&output, args[0] as usize, response, |index| {
                Ok((entries[index].object.kind(), entries[index].rights))
            })
        },
    )?;
    Ok(Return::success([abi::ipc::Message::SIZE as u64, 0]))
}
fn request(caller: &Task, handle: Handle, args: [u64; 5]) -> Result<Return, CallError> {
    let (message, transfers) = read_message(caller, args[0])?;
    caller.check_user_memory(args[1] as usize, abi::ipc::Message::SIZE, true)?;
    let output = caller.user_address_space()?;
    let mut committed = false;
    let result = caller.call_deliver(
        handle,
        message,
        &transfers,
        (args[2] != u64::MAX).then_some(args[2]),
        &mut committed,
        |response, entries| {
            write_message(&output, args[1] as usize, response, |index| {
                Ok((entries[index].object.kind(), entries[index].rights))
            })
        },
    );
    Ok(match result {
        Ok(_) => Return::success([abi::ipc::Message::SIZE as u64, 1]),
        Err(error) => Return {
            values: [0, u64::from(committed)],
            ..Return::failure(error.into(), [0; 2])
        },
    })
}
fn write_message(
    output: &AddressSpace,
    address: usize,
    response: &ReceivedMessage,
    mut descriptor: impl FnMut(usize) -> Result<(ObjectType, Rights), TaskError>,
) -> Result<(), TaskError> {
    let mut wire = abi::ipc::Message::new(response.message.tag);
    wire.word_count = response.message.words().len();
    wire.words[..wire.word_count].copy_from_slice(response.message.words());
    wire.handle_count = response.handles().len();
    wire.has_reply = response.has_reply();
    for (index, handle) in response.handles().iter().enumerate() {
        let (kind, rights) = descriptor(index)?;
        wire.handles[index] = Some(abi::ipc::HandleDescriptor {
            handle: *handle,
            kind: kind as u64,
            rights,
        });
    }
    if response.has_reply()
        && wire.handles[0].is_none_or(|handle| handle.kind != ObjectType::Reply as u64)
    {
        return Err(crate::ipc::ChannelError::InvalidMessage.into());
    }
    let bytes = wire
        .encode()
        .map_err(|_| crate::ipc::ChannelError::InvalidMessage)?;
    Ok(output
        .write_user(address, &bytes)
        .map_err(crate::memory::UserMemoryError::into_memory_error)?)
}
pub(super) fn mode(deadline: u64) -> WaitMode {
    match deadline {
        0 => WaitMode::NonBlocking,
        u64::MAX => WaitMode::Blocking,
        deadline => WaitMode::Deadline(deadline),
    }
}

fn port_wait(caller: &Task, port: &PortReference, args: [u64; 5]) -> Result<Return, CallError> {
    let capacity = usize::try_from(args[1]).map_err(|_| Error::InvalidArgument)?;
    if capacity == 0 {
        return Err(Error::InvalidArgument.into());
    }
    let bytes = capacity
        .checked_mul(abi::ipc::PortPacket::SIZE)
        .ok_or(Error::InvalidArgument)?;
    caller.check_user_memory(args[0] as usize, bytes, true)?;
    let space = caller.user_address_space()?;
    let written = port.wait_deliver(capacity, mode(args[2]), |first, second| {
        space
            .with_user_memory(args[0] as usize, bytes, true, |output| {
                for (index, packet) in first.iter().chain(second).enumerate() {
                    output.write(index * abi::ipc::PortPacket::SIZE, &packet.encode())?;
                }
                Ok(())
            })
            .map_err(|error| crate::ipc::PortError::Memory(error.into_memory_error()))
    })?;
    Ok(Return::success([written as u64, 0]))
}

pub(super) fn wait_many(caller: &Task, args: [u64; 5]) -> Result<[u64; 2], CallError> {
    if args[3..] != [0; 2] {
        return Err(Error::InvalidArgument.into());
    }
    let count = usize::try_from(args[1]).map_err(|_| Error::InvalidArgument)?;
    if count == 0 {
        if args[0] != 0 {
            return Err(Error::InvalidArgument.into());
        }
        match mode(args[2]) {
            WaitMode::NonBlocking => return Err(Error::WouldBlock.into()),
            WaitMode::Deadline(deadline) => {
                crate::thread::sleep_until(deadline)?;
                return Err(Error::TimedOut.into());
            }
            WaitMode::Blocking => {
                crate::thread::prepare_wait()?.wait()?;
                return Err(Error::InvalidState.into());
            }
        }
    }
    if count > caller.with_handles(|table| table.handle_count())? + 1 {
        return Err(Error::InvalidArgument.into());
    }
    let length = count
        .checked_mul(abi::ipc::WaitItem::SIZE)
        .ok_or(Error::InvalidArgument)?;
    caller.check_user_memory(args[0] as usize, length, false)?;
    const CHUNK_ITEMS: usize = 64;
    let mut chunk = [0u8; CHUNK_ITEMS * abi::ipc::WaitItem::SIZE];
    let mut chunk_base = usize::MAX;
    let read = |index: usize| {
        let aligned = index & !(CHUNK_ITEMS - 1);
        if aligned != chunk_base {
            let items = CHUNK_ITEMS.min(count - aligned);
            let bytes = items * abi::ipc::WaitItem::SIZE;
            caller
                .read_user(
                    args[0] as usize + aligned * abi::ipc::WaitItem::SIZE,
                    &mut chunk[..bytes],
                )
                .map_err(crate::memory::UserMemoryError::into_memory_error)?;
            chunk_base = aligned;
        }
        let offset = (index - chunk_base) * abi::ipc::WaitItem::SIZE;
        let raw: &[u8; abi::ipc::WaitItem::SIZE] = chunk[offset..offset + abi::ipc::WaitItem::SIZE]
            .try_into()
            .unwrap();
        let wire = abi::ipc::WaitItem::decode(raw);
        Ok(WaitItem {
            handle: wire.handle,
            condition_mask: wire.conditions,
        })
    };
    let result = crate::ipc::wait::wait_many(caller, count, read, mode(args[2]))?;
    Ok([result.index as u64, result.ready])
}
