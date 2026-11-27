// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use super::error::CallError;
use crate::{
    hardware::execution::UserEntry,
    task::{Object, ObjectType, Task, TransferRequest},
};
use abi::{Error, Rights, method::task};

const CREATION_RIGHTS: Rights = Rights::CREATE_TASK
    .union(Rights::CREATE_THREAD)
    .union(Rights::FRAME_ALLOCATE)
    .union(Rights::MAP_MEMORY)
    .union(Rights::INSTALL_HANDLE)
    .union(Rights::CREATE_CHANNEL)
    .union(Rights::CREATE_EVENT)
    .union(Rights::CREATE_TIMER);

pub(super) fn invoke(
    caller: &Task,
    target: &Task,
    authority: Rights,
    method: u64,
    args: [u64; 5],
) -> Result<[u64; 2], CallError> {
    match method {
        task::CREATE => {
            let rights = Rights::from_bits(args[0]).ok_or(Error::InvalidArgument)?;
            if !ObjectType::Task.supported_rights().contains(rights) {
                return Err(Error::InvalidArgument.into());
            }
            if rights.bits() & CREATION_RIGHTS.bits() & !authority.bits() != 0 {
                return Err(Error::Denied.into());
            }
            let [handle] = super::object::create(caller, [rights], || {
                Ok([Object::Task(target.create_child()?)])
            })?;
            Ok([handle.raw(), 0])
        }
        task::CREATE_THREAD => create_thread(caller, target, args),
        task::SPAWN_THREAD => spawn_thread(caller, target, args[0]),
        task::TRAP_PORT | task::SET_TRAP => super::trap::task(caller, target, method, args),
        task::INSTALL => Ok([
            target
                .install_handle(
                    caller,
                    TransferRequest {
                        handle: abi::Handle::from_raw(args[0]),
                        rights: Rights::from_bits(args[1]).ok_or(Error::InvalidArgument)?,
                    },
                )?
                .raw(),
            0,
        ]),
        task::TERMINATE => {
            target.terminate(args[0] as usize);
            Ok([0; 2])
        }
        task::CHANNEL | task::EVENT | task::TIMER | task::PORT => {
            super::ipc::create(caller, target, method, args)
        }
        _ => super::memory::task(caller, target, method, args),
    }
}

fn create_thread(caller: &Task, target: &Task, args: [u64; 5]) -> Result<[u64; 2], CallError> {
    let rights = Rights::from_bits(args[1]).ok_or(Error::InvalidArgument)?;
    if !ObjectType::Thread.supported_rights().contains(rights) {
        return Err(Error::InvalidArgument.into());
    }
    let input = caller.pin_user_memory(args[0] as usize, abi::thread::UserEntry::SIZE, false)?;
    let mut bytes = [0; abi::thread::UserEntry::SIZE];
    input.read(0, &mut bytes)?;
    let entry = abi::thread::UserEntry::decode(&bytes);
    let [handle] = super::object::create(caller, [rights], || {
        Ok([Object::Thread(target.create_thread(UserEntry {
            pc: entry.pc as usize,
            stack_pointer: entry.stack_pointer as usize,
            thread_pointer: entry.thread_pointer as usize,
            argument: entry.argument as usize,
        })?)])
    })?;
    Ok([handle.raw(), 0])
}

fn spawn_thread(caller: &Task, target: &Task, address: u64) -> Result<[u64; 2], CallError> {
    let mut bytes = [0; abi::thread::SpawnThread::SIZE];
    caller
        .pin_user_memory(address as usize, bytes.len(), false)?
        .read(0, &mut bytes)?;
    let request = abi::thread::SpawnThread::decode(&bytes)?;
    let mut id = 0;
    let [handle] = super::object::create(caller, [request.rights], || {
        let thread = target.create_thread(UserEntry {
            pc: request.entry.pc as usize,
            stack_pointer: request.entry.stack_pointer as usize,
            thread_pointer: request.entry.thread_pointer as usize,
            argument: request.entry.argument as usize,
        })?;
        let setup = || -> Result<(), CallError> {
            super::register::apply(
                caller,
                [request.groups_address, request.groups_count, 0, 0, 0],
                |group| thread.register_size(group),
                |groups| thread.set_registers(groups),
            )?;
            thread.set_weight(request.weight)?;
            thread.start()?;
            Ok(())
        };
        if let Err(error) = setup() {
            let _ = thread.terminate(0);
            return Err(error);
        }
        id = thread.id();
        Ok([Object::Thread(thread)])
    })?;
    Ok([handle.raw(), id])
}
