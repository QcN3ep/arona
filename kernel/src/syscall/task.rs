// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use super::error::CallError;
use crate::{
    hardware::execution::UserEntry,
    task::{Object, ObjectReference, ObjectType, Task, TransferRequest},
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
    current: &crate::thread::Thread,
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
        task::SPAWN_THREAD => spawn_thread(caller, target, args),
        task::TRAP_PORT | task::SET_TRAP => super::trap::task(caller, target, method, args),
        task::RESTRICT_BOUNDS
        | task::CREATE_RESTRICTED
        | task::BIND_FAST_PAGE
        | task::BIND_FAST_WINDOW
        | task::DETACH_RESTRICTED => super::restricted::task(caller, current, target, method, args),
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

fn spawn_thread(caller: &Task, target: &Task, args: [u64; 5]) -> Result<[u64; 2], CallError> {
    let mut bytes = [0; abi::thread::SpawnThread::SIZE];
    caller
        .pin_user_memory(args[0] as usize, bytes.len(), false)?
        .read(0, &mut bytes)?;
    let request = abi::thread::SpawnThread::decode(&bytes)?;
    let words = spawn_words(caller, args[1], args[2])?;
    let mut id = 0;
    let result = super::object::create(caller, [request.rights], || {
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
            thread.set_scheduling(request.scheduling)?;
            for (buffer, _, value) in &words {
                buffer.write(0, &value.to_le_bytes())?;
            }
            thread.start()?;
            Ok(())
        };
        if let Err(error) = setup() {
            let _ = thread.terminate(0);
            return Err(error);
        }
        id = thread.id();
        Ok([Object::Thread(thread)])
    });
    if result.is_err() {
        for (buffer, previous, _) in words.iter().rev() {
            buffer.write(0, previous)?;
        }
    }
    let [handle] = result?;
    Ok([handle.raw(), id])
}

type SpawnWords = arrayvec::ArrayVec<
    (crate::memory::MemoryBuffer, [u8; 4], u32),
    { abi::thread::MAX_SPAWN_WORDS },
>;

fn spawn_words(caller: &Task, address: u64, count: u64) -> Result<SpawnWords, CallError> {
    let count = usize::try_from(count).map_err(|_| Error::InvalidArgument)?;
    if count > abi::thread::MAX_SPAWN_WORDS || count == 0 && address != 0 {
        return Err(Error::InvalidArgument.into());
    }
    let mut result = SpawnWords::new();
    if count == 0 {
        return Ok(result);
    }
    let mut bytes = [0; abi::thread::MAX_SPAWN_WORDS * abi::thread::SpawnWord::SIZE];
    caller
        .pin_user_memory(
            address as usize,
            count * abi::thread::SpawnWord::SIZE,
            false,
        )?
        .read(0, &mut bytes[..count * abi::thread::SpawnWord::SIZE])?;
    for record in bytes[..count * abi::thread::SpawnWord::SIZE]
        .as_chunks::<{ abi::thread::SpawnWord::SIZE }>()
        .0
    {
        let word = abi::thread::SpawnWord::decode(record)?;
        let (object, rights) = caller.with_handles(|table| table.lookup(word.task))??;
        if !rights.contains(Rights::WRITE_MEMORY) {
            return Err(Error::Denied.into());
        }
        let ObjectReference::Task(target) = object else {
            return Err(Error::InvalidArgument.into());
        };
        if caller.same(&target) {
            return Err(Error::Denied.into());
        }
        let buffer = match target
            .pin_user_memory(word.address as usize, 4, true)
            .map_err(Error::from)
        {
            Ok(buffer) => buffer,
            Err(Error::BadAddress) if !word.required => continue,
            Err(error) => return Err(error.into()),
        };
        let mut previous = [0; 4];
        buffer.read(0, &mut previous)?;
        result.push((buffer, previous, word.value));
    }
    Ok(result)
}
