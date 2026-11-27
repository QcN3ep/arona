// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Syscall dispatch for trap port creation, binding, delivery, and resumption.

use super::error::CallError;
use crate::{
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
            caller.check_user_memory(args[0] as usize, TrapFrame::SIZE, true)?;
            let delivery = port.receive(super::ipc::mode(args[1]))?;
            caller.write_user(args[0] as usize, &delivery.frame().encode())?;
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
            caller.check_user_memory(args[2] as usize, TrapFrame::SIZE, true)?;
            port.reply(args[0], args[1])?;
            receive_after_resume(caller, port, args[2], args[3])
        }
        method::trap_port::DROP => {
            port.cancel(args[0])?;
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
    caller.check_user_memory(args[2] as usize, TrapFrame::SIZE, true)?;
    if args[1] != 0 {
        resume_general(caller, port, args[0], args[1])?;
    } else {
        port.resume_registers(args[0], &[])?;
    }
    receive_after_resume(caller, port, args[2], args[3])
}

fn receive_after_resume(
    caller: &Task,
    port: &TrapPortReference,
    address: u64,
    deadline: u64,
) -> Result<Return, CallError> {
    match port.receive(super::ipc::mode(deadline)) {
        Ok(delivery) => {
            if let Err(error) = caller.write_user(address as usize, &delivery.frame().encode()) {
                let failure = CallError::from(error);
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
