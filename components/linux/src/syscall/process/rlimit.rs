// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Resource limit queries and updates.

use super::super::{
    Outcome,
    abi::{EFAULT, EINVAL, EPERM, ESRCH, Errno, SyscallResult},
};
use crate::{limits, limits::Rlimit, process::Process};

pub(super) fn start<'a>(process: &mut Process<'a>, arguments: [usize; 6]) -> Outcome<'a> {
    Outcome::Complete(change(process, arguments))
}

fn change(process: &mut Process<'_>, arguments: [usize; 6]) -> SyscallResult {
    // TODO: Address every visible process once the namespace exposes foreign limits.
    let pid = arguments[0] as i32;
    if pid != 0 && pid != process.pid as i32 {
        return Err(ESRCH);
    }
    let resource = arguments[1] as u32 as usize;
    let previous = process.limits.get(resource).ok_or(EINVAL)?;
    let requested = if arguments[2] == 0 {
        None
    } else {
        let value = read_limit(process, arguments[2])?;
        validate_limit(process, resource, previous, value)?;
        Some(value)
    };
    if arguments[3] != 0 {
        write_limit(process, arguments[3], previous)?;
    }
    if let Some(value) = requested {
        apply_limit(process, resource, value);
    }
    Ok(0)
}

pub(super) fn get(process: &Process<'_>, resource: u32, address: usize) -> SyscallResult {
    let value = process.limits.get(resource as usize).ok_or(EINVAL)?;
    write_limit(process, address, value)?;
    Ok(0)
}

pub(super) fn set(process: &mut Process<'_>, resource: u32, address: usize) -> SyscallResult {
    let value = read_limit(process, address)?;
    let resource = resource as usize;
    let previous = process.limits.get(resource).ok_or(EINVAL)?;
    validate_limit(process, resource, previous, value)?;
    apply_limit(process, resource, value);
    Ok(0)
}

fn read_limit(process: &Process<'_>, address: usize) -> Result<Rlimit, Errno> {
    let mut bytes = [0; 16];
    process
        .address_space
        .read(address, &mut bytes)
        .map_err(|_| EFAULT)?;
    Ok(Rlimit {
        current: u64::from_le_bytes(bytes[..8].try_into().unwrap()),
        maximum: u64::from_le_bytes(bytes[8..].try_into().unwrap()),
    })
}

fn write_limit(process: &Process<'_>, address: usize, value: Rlimit) -> Result<(), Errno> {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&value.current.to_le_bytes());
    bytes[8..].copy_from_slice(&value.maximum.to_le_bytes());
    process
        .address_space
        .write(address, &bytes)
        .map_err(|_| EFAULT)
}

fn validate_limit(
    process: &Process<'_>,
    resource: usize,
    previous: Rlimit,
    value: Rlimit,
) -> Result<(), Errno> {
    if value.current > value.maximum {
        return Err(EINVAL);
    }
    if resource == limits::NOFILE && value.maximum > limits::NR_OPEN
        || value.maximum > previous.maximum && process.credentials.euid != 0
    {
        return Err(EPERM);
    }
    Ok(())
}

fn apply_limit(process: &mut Process<'_>, resource: usize, value: Rlimit) {
    process.limits.set(resource, value);
    if let Some(record) = process
        .namespace
        .processes
        .borrow_mut()
        .get_mut(&process.pid)
    {
        match resource {
            limits::SIGPENDING => record.signal_limit = value.current,
            limits::NICE => record.scheduling_limits.nice = value.current,
            limits::RTPRIO => record.scheduling_limits.realtime = value.current,
            _ => {}
        }
    }
    process.waits_dirty = true;
    if resource == limits::STACK {
        process
            .address_space
            .set_stack_limit(process.limits.stack());
    }
    if resource == limits::AS {
        process
            .address_space
            .set_address_space_limit(process.limits.address_space());
    }
    if resource == limits::NOFILE {
        process.files.set_maximum(process.limits.file_descriptors());
    }
}
