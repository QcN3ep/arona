// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Authorization and dispatch of object calls.

mod device;
mod dma;
mod entropy;
mod error;
mod info;
mod ipc;
mod logger;
mod memory;
mod object;
mod register;
mod restricted;
mod task;
mod thread;
mod trap;

use self::error::CallError;
use crate::{
    task::{Object, ObjectReference},
    thread::Thread,
    trap::TrapOutcome,
};
use abi::{Error, Handle, Return, Rights, method};

pub(crate) fn dispatch(
    current: &Thread,
    handle: usize,
    arguments: [usize; 6],
    successor: usize,
) -> TrapOutcome {
    match invoke(
        current,
        Handle::from_raw(handle as u64),
        arguments.map(|value| value as u64),
        successor,
    ) {
        Ok(None) => TrapOutcome::Resume,
        Ok(Some(result)) => TrapOutcome::Return {
            status: result.status as usize,
            values: result.values.map(|value| value as usize),
        },
        Err(error) => {
            let result = Return::failure(error.code, error.values);
            TrapOutcome::Return {
                status: result.status as usize,
                values: result.values.map(|value| value as usize),
            }
        }
    }
}

fn invoke(
    current: &Thread,
    handle: Handle,
    arguments: [u64; 6],
    successor: usize,
) -> Result<Option<Return>, CallError> {
    let caller = current.task_ref().ok_or(Error::InvalidState)?;
    let self_rights = Rights::DUPLICATE
        | Rights::TRANSFER
        | Rights::WAIT
        | Rights::TERMINATE
        | Rights::SET_STATE
        | Rights::READ;
    let (object, rights) = if handle == Handle::CURRENT_THREAD {
        (ObjectReference::Thread(current.clone()), self_rights)
    } else {
        caller.with_handles(|table| table.lookup(handle))??
    };
    let required = method::required_rights(object.kind(), arguments[0], arguments[1])
        .ok_or(Error::Unsupported)?;
    if !rights.contains(required) {
        return Err(Error::Denied.into());
    }
    let count = method::argument_count(object.kind(), arguments[0]).ok_or(Error::Unsupported)?;
    if arguments[count + 1..].iter().any(|value| *value != 0) {
        return Err(Error::InvalidArgument.into());
    }
    let values = match arguments[0] {
        method::INFO => info::invoke(caller, &object, rights, arguments[1..].try_into().unwrap())?,
        method::CLOSE => {
            if handle == Handle::CURRENT_THREAD {
                return Err(Error::InvalidArgument.into());
            }
            caller.close(handle)?;
            [0; 2]
        }
        method::DUPLICATE => {
            let rights = Rights::from_bits(arguments[1]).ok_or(Error::InvalidArgument)?;
            let duplicate = if handle == Handle::CURRENT_THREAD {
                if !self_rights.contains(rights) {
                    return Err(Error::Denied.into());
                }
                caller.insert(Object::Thread(current.clone()), rights)?
            } else {
                caller.duplicate(handle, rights)?
            };
            [duplicate.raw(), 0]
        }
        _ => {
            let args = arguments[1..].try_into().unwrap();
            match object {
                ObjectReference::Entropy(_) => entropy::generate(caller, args)?,
                ObjectReference::DeviceSet(target) => {
                    device::catalog(caller, &target, arguments[0], args)?
                }
                ObjectReference::Device(target) => {
                    device::invoke(caller, &target, arguments[0], args)?
                }
                ObjectReference::DmaDomain(target) => {
                    dma::invoke(caller, &target, arguments[0], args)?
                }
                ObjectReference::Task(target) => {
                    task::invoke(caller, current, &target, rights, arguments[0], args)?
                }
                ObjectReference::Thread(target) => thread::invoke(
                    caller,
                    &target,
                    current.same(&target),
                    rights,
                    arguments[0],
                    args,
                )?,
                ObjectReference::TrapPort(target) => {
                    return trap::invoke(caller, &target, arguments[0], args).map(Some);
                }
                ObjectReference::Restricted(target) => {
                    return restricted::invoke(
                        caller,
                        current,
                        &target,
                        arguments[0],
                        args,
                        successor,
                    );
                }
                ObjectReference::FrameAllocation(allocation) => {
                    memory::frames(caller, &allocation, arguments[0], args)?
                }
                ObjectReference::KernelLog(target) => logger::read(caller, &target, args)?,
                object => {
                    return ipc::invoke(caller, handle, object, arguments[0], args).map(Some);
                }
            }
        }
    };
    Ok(Some(Return::success(values)))
}
