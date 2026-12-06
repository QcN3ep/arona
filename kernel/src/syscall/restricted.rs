// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Restricted Mode object creation, fast-filter page binding, and entry dispatch.

use super::error::CallError;
use crate::{
    hardware::mmu::PAGE_SIZE,
    memory::VirtRange,
    task::{FastWindow, Object, ObjectReference, ObjectType, Task},
    thread::{EnterRequest, Thread},
    trap::restricted::Restricted,
};
use abi::{
    Error, Handle, Return, Rights,
    method::{restricted, task},
    register::General,
    restricted::{ENTER_FULL, ENTER_REPLY, ENTER_RESUME, RestrictedState},
};

pub(super) fn invoke(
    caller: &Task,
    current: &Thread,
    target: &Restricted,
    method: u64,
    args: [u64; 5],
    successor: usize,
) -> Result<Option<Return>, CallError> {
    match method {
        restricted::SET_REGISTERS => {
            super::register::apply(
                caller,
                args,
                |group| target.register_size(group),
                |groups| target.set_registers(groups),
            )?;
            Ok(Some(Return::success([0; 2])))
        }
        restricted::ENTER => enter(caller, current, target, args, successor),
        _ => Err(Error::Unsupported.into()),
    }
}

fn enter(
    caller: &Task,
    current: &Thread,
    target: &Restricted,
    args: [u64; 5],
    successor: usize,
) -> Result<Option<Return>, CallError> {
    let flags = args[0];
    let mut general = [0u8; General::SIZE];
    let (general_bytes, reply_value) = match flags {
        ENTER_FULL => {
            if args[1] != 0 {
                caller.read_user(args[1] as usize, &mut general)?;
                (Some(&general), 0)
            } else {
                (None, 0)
            }
        }
        ENTER_REPLY => (None, args[1]),
        ENTER_RESUME => {
            if args[1] != 0 {
                return Err(Error::InvalidArgument.into());
            }
            (None, 0)
        }
        _ => return Err(Error::InvalidArgument.into()),
    };
    let output_address = args[2] as usize;
    caller.check_user_memory(output_address, RestrictedState::SIZE, true)?;
    let deadline = (args[3] != u64::MAX).then_some(args[3]);
    let wake_port = if args[4] != 0 {
        let (object, rights) =
            caller.with_handles(|table| table.lookup(Handle::from_raw(args[4])))??;
        if !rights.contains(Rights::WAIT) {
            return Err(Error::Denied.into());
        }
        let ObjectReference::Port(port) = object else {
            return Err(Error::WrongType.into());
        };
        Some(port)
    } else {
        None
    };
    let early = current.enter_restricted(EnterRequest {
        supervisor: caller,
        restricted: target,
        flags,
        general_bytes,
        reply_value,
        output_address,
        deadline,
        wake_port,
        successor,
    })?;
    Ok(early.map(Return::success))
}

pub(super) fn task(
    caller: &Task,
    current: &Thread,
    target: &Task,
    method: u64,
    args: [u64; 5],
) -> Result<[u64; 2], CallError> {
    match method {
        task::RESTRICT_BOUNDS => {
            let range = VirtRange {
                start: usize::try_from(args[0]).map_err(|_| Error::InvalidArgument)?,
                end: usize::try_from(args[1]).map_err(|_| Error::InvalidArgument)?,
            };
            target.restrict_bounds(range)?;
            Ok([0; 2])
        }
        task::CREATE_RESTRICTED => {
            let rights = Rights::from_bits(args[0]).ok_or(Error::InvalidArgument)?;
            if !ObjectType::Restricted.supported_rights().contains(rights) {
                return Err(Error::InvalidArgument.into());
            }
            let [handle] = super::object::create(caller, [rights], || {
                Ok([Object::Restricted(target.create_restricted()?)])
            })?;
            Ok([handle.raw(), 0])
        }
        task::BIND_FAST_PAGE => {
            if args[0] == 0 {
                target.bind_fast_page(None)?;
            } else {
                let (object, rights) =
                    caller.with_handles(|table| table.lookup(Handle::from_raw(args[0])))??;
                if !rights.contains(Rights::READ | Rights::WRITE) {
                    return Err(Error::Denied.into());
                }
                let ObjectReference::FrameAllocation(allocation) = object else {
                    return Err(Error::WrongType.into());
                };
                target.bind_fast_page(Some(&allocation))?;
            }
            Ok([0; 2])
        }
        task::BIND_FAST_WINDOW => bind_fast_window(caller, target, args),
        task::DETACH_RESTRICTED => {
            if !caller.same(target) {
                return Err(Error::Denied.into());
            }
            current.detach_restricted()?;
            Ok([0; 2])
        }
        _ => Err(Error::Unsupported.into()),
    }
}

fn bind_fast_window(caller: &Task, target: &Task, args: [u64; 5]) -> Result<[u64; 2], CallError> {
    if args[0] & 0xfe00 != 0 {
        return Err(Error::InvalidArgument.into());
    }
    let slot = (args[0] & 0xff) as usize;
    let writable = (args[0] & (1 << 8)) != 0;
    let tag = args[0] >> 16;
    if args[1] == 0 {
        target.bind_fast_window(slot, None)?;
        return Ok([0; 2]);
    }
    let (object, rights) =
        caller.with_handles(|table| table.lookup(Handle::from_raw(args[1])))??;
    let ObjectReference::FrameAllocation(alloc) = object else {
        return Err(Error::WrongType.into());
    };
    if !rights.contains(Rights::READ) || (writable && !rights.contains(Rights::WRITE)) {
        return Err(Error::Denied.into());
    }
    let first_page = usize::try_from(args[2]).map_err(|_| Error::InvalidArgument)?;
    let byte_len = usize::try_from(args[3]).map_err(|_| Error::InvalidArgument)?;
    let base_offset = args[4];
    let alloc_frames = usize::try_from(alloc.info().frames).map_err(|_| Error::InvalidArgument)?;
    let alloc_byte_len = alloc_frames
        .checked_mul(PAGE_SIZE)
        .ok_or(Error::InvalidArgument)?;
    let byte_offset = first_page
        .checked_mul(PAGE_SIZE)
        .ok_or(Error::InvalidArgument)?;
    if byte_len == 0
        || byte_offset
            .checked_add(byte_len)
            .ok_or(Error::InvalidArgument)?
            > alloc_byte_len
    {
        return Err(Error::InvalidArgument.into());
    }
    target.bind_fast_window(
        slot,
        Some(FastWindow {
            allocation: alloc,
            byte_offset,
            byte_len,
            base_offset,
            writable,
            tag,
        }),
    )?;
    Ok([0; 2])
}
