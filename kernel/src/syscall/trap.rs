// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Syscall dispatch for trap port creation, binding, delivery, and resumption.

use super::error::CallError;
use crate::{
    memory::MemoryBuffer,
    task::{Object, ObjectReference, Task},
    trap::port::TrapPortReference,
};
use abi::{
    Error, Handle, ObjectType, Return, Rights, method,
    register::{General, Write},
    trap::TrapFrame,
};

pub(super) fn task(
    caller: &Task,
    target: &Task,
    method: u64,
    args: [u64; 5],
) -> Result<[u64; 2], CallError> {
    match method {
        method::task::TRAP_PORT => {
            let rights = Rights::from_bits(args[0]).ok_or(Error::InvalidArgument)?;
            if !ObjectType::TrapPort.supported_rights().contains(rights) {
                return Err(Error::InvalidArgument.into());
            }
            let [handle] = super::object::create(caller, [rights], || {
                Ok([Object::TrapPort(target.create_trap_port()?)])
            })?;
            Ok([handle.raw(), 0])
        }
        method::task::SET_TRAP => {
            let ObjectReference::TrapPort(port) = caller.get(
                Handle::from_raw(args[0]),
                ObjectType::TrapPort,
                Rights::READ,
            )?
            else {
                unreachable!()
            };
            target.bind_trap(&port)?;
            Ok([0; 2])
        }
        _ => Err(Error::Unsupported.into()),
    }
}

pub(super) fn invoke(
    caller: &Task,
    port: &TrapPortReference,
    method: u64,
    args: [u64; 5],
) -> Result<Return, CallError> {
    match method {
        method::trap_port::RECEIVE => {
            let output = Output::new(caller, port, args[0])?;
            let delivery = port.receive(super::ipc::mode(args[1]))?;
            output.write(port, &delivery.frame().encode())?;
            delivery.commit();
            Ok(Return::success([TrapFrame::SIZE as u64, 0]))
        }
        method::trap_port::RESUME => {
            let token = args[0];
            if args[1] != 0 {
                if args[2] != 0 || args[3] != 0 {
                    return Err(Error::InvalidArgument.into());
                }
                resume_general(caller, port, token, args[1])?;
            } else {
                super::register::apply(
                    caller,
                    [args[2], args[3], 0, 0, 0],
                    |group| port.register_size(token, group),
                    |groups| port.resume_registers(token, groups),
                )?;
            }
            Ok(Return::success([0; 2]))
        }
        method::trap_port::RESUME_WAIT => resume_wait(caller, port, args),
        method::trap_port::REPLY => {
            port.reply(args[0], args[1])?;
            Ok(Return::success([0; 2]))
        }
        method::trap_port::REPLY_WAIT => {
            let output = Output::new(caller, port, args[2])?;
            let notify = port.reply_for_receive(args[0], args[1])?;
            receive_after_resume(port, output, args[3], notify)
        }
        method::trap_port::DROP => {
            port.cancel(args[0])?;
            Ok(Return::success([0; 2]))
        }
        method::trap_port::BUFFER => {
            let buffer = if args[0] == 0 && args[1] == 0 {
                None
            } else {
                if args[0] == 0 || args[1] != TrapFrame::SIZE as u64 {
                    return Err(Error::InvalidArgument.into());
                }
                Some(caller.pin_user_memory(args[0] as usize, TrapFrame::SIZE, true)?)
            };
            port.bind_buffer(caller, buffer)?;
            Ok(Return::success([0; 2]))
        }
        _ => Err(Error::Unsupported.into()),
    }
}

fn resume_wait(
    caller: &Task,
    port: &TrapPortReference,
    args: [u64; 5],
) -> Result<Return, CallError> {
    let output = Output::new(caller, port, args[2])?;
    let mut notify = None;
    if args[4] != 0 {
        super::register::apply(
            caller,
            [args[1], args[4], 0, 0, 0],
            |group| port.register_size(args[0], group),
            |groups| {
                notify = port.resume_for_receive(args[0], groups)?;
                Ok(())
            },
        )?;
    } else if args[1] != 0 {
        let mut bytes = [0; General::SIZE];
        caller.read_user(args[1] as usize, &mut bytes)?;
        notify = port.resume_for_receive(
            args[0],
            &[Write {
                group: abi::register::GENERAL,
                bytes: &bytes,
            }],
        )?;
    } else {
        notify = port.resume_for_receive(args[0], &[])?;
    }
    receive_after_resume(port, output, args[3], notify)
}

fn receive_after_resume(
    port: &TrapPortReference,
    output: Output,
    deadline: u64,
    notify: Option<crate::thread::Handoff>,
) -> Result<Return, CallError> {
    match port.receive_notifying(super::ipc::mode(deadline), notify) {
        Ok(delivery) => {
            if let Err(failure) = output.write(port, &delivery.frame().encode()) {
                return Ok(Return::failure(failure.code, [0, 1]));
            }
            delivery.commit();
            Ok(Return::success([TrapFrame::SIZE as u64, 1]))
        }
        Err(error) => {
            let failure = CallError::from(error);
            Ok(Return::failure(failure.code, [0, 1]))
        }
    }
}

enum Output {
    Retained,
    Local(MemoryBuffer),
}

impl Output {
    fn new(caller: &Task, port: &TrapPortReference, address: u64) -> Result<Self, CallError> {
        if address == 0 {
            port.bound_output(None)?;
            Ok(Self::Retained)
        } else {
            Ok(Self::Local(caller.pin_user_memory(
                address as usize,
                TrapFrame::SIZE,
                true,
            )?))
        }
    }

    fn write(&self, port: &TrapPortReference, bytes: &[u8]) -> Result<(), CallError> {
        match self {
            Self::Retained => Ok(port.bound_output(Some(bytes))?),
            Self::Local(buffer) => Ok(buffer.write(0, bytes)?),
        }
    }
}

fn resume_general(
    caller: &Task,
    port: &TrapPortReference,
    token: u64,
    address: u64,
) -> Result<(), CallError> {
    let mut bytes = [0; General::SIZE];
    caller.read_user(address as usize, &mut bytes)?;
    port.resume_registers(
        token,
        &[Write {
            group: abi::register::GENERAL,
            bytes: &bytes,
        }],
    )?;
    Ok(())
}
