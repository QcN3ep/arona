// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux scheduling policy, nice value, and CPU affinity calls.

use crate::{
    process::{Process, SCHED_BATCH, SCHED_IDLE, SCHED_OTHER, scheduling::Target},
    syscall::abi::{self, EACCES, EFAULT, EINVAL, EIO, EPERM, ESRCH, Errno, SyscallResult},
};

const PRIO_PROCESS: i32 = 0;
const PRIO_PGRP: i32 = 1;
const PRIO_USER: i32 = 2;
const CPU_MASK_BYTES: usize = 8;
const NICE_BIAS: i32 = 20;

// REFERENCE: https://man7.org/linux/man-pages/man2/sched_setscheduler.2.html
pub(super) fn dispatch(
    process: &mut Process<'_>,
    index: usize,
    number: usize,
    args: [usize; 6],
) -> SyscallResult {
    match number {
        abi::SCHED_SETSCHEDULER => set_scheduler(process, index, args),
        abi::SCHED_GETSCHEDULER => {
            let target = sched_target(process, index, args[0])?;
            Ok(target.scheduling.get().policy as usize)
        }
        abi::SCHED_GETPARAM => get_param(process, index, args),
        abi::SCHED_SETPARAM => set_param(process, index, args),
        abi::SCHED_GET_PRIORITY_MAX | abi::SCHED_GET_PRIORITY_MIN => {
            priority_range(args[0] as i32, number == abi::SCHED_GET_PRIORITY_MAX)
        }
        abi::SCHED_RR_GET_INTERVAL => {
            let target = sched_target(process, index, args[0])?;
            let mut bytes = [0; 16];
            if target.scheduling.get().policy == 2 {
                bytes[8..].copy_from_slice(&runtime::thread::ROUND_ROBIN_QUANTUM_NS.to_le_bytes());
            }
            process
                .address_space
                .write(args[1], &bytes)
                .map_err(|_| EFAULT)?;
            Ok(0)
        }
        abi::SCHED_SETAFFINITY => set_affinity(process, index, args),
        abi::SCHED_GETAFFINITY => get_affinity(process, index, args),
        abi::SETPRIORITY => set_priority(process, index, args),
        abi::GETPRIORITY => get_priority(process, index, args),
        _ => unreachable!(),
    }
}

// REFERENCE: https://man7.org/linux/man-pages/man2/sched_setscheduler.2.html
fn set_scheduler(process: &mut Process<'_>, index: usize, args: [usize; 6]) -> SyscallResult {
    let policy = args[1] as i32;
    if policy < 0 || (args[0] as i32) < 0 {
        return Err(EINVAL);
    }
    let requested = read_param(process, args[2])?;
    let target = sched_target(process, index, args[0])?;
    apply_policy(process, &target, policy, requested)
}

// REFERENCE: https://man7.org/linux/man-pages/man2/sched_getparam.2.html
fn get_param(process: &Process<'_>, index: usize, args: [usize; 6]) -> SyscallResult {
    if args[1] == 0 {
        return Err(EINVAL);
    }
    let target = sched_target(process, index, args[0])?;
    write_param(
        process,
        args[1],
        i32::from(target.scheduling.get().priority),
    )?;
    Ok(0)
}

// REFERENCE: https://man7.org/linux/man-pages/man2/sched_setparam.2.html
fn set_param(process: &Process<'_>, index: usize, args: [usize; 6]) -> SyscallResult {
    if (args[0] as i32) < 0 {
        return Err(EINVAL);
    }
    let requested = read_param(process, args[1])?;
    let target = sched_target(process, index, args[0])?;
    apply_policy(process, &target, target.scheduling.get().policy, requested)
}

fn priority_range(policy: i32, maximum: bool) -> SyscallResult {
    match policy {
        1 | 2 => Ok(if maximum { 99 } else { 1 }),
        SCHED_OTHER | SCHED_BATCH | SCHED_IDLE => Ok(0),
        _ => Err(EINVAL),
    }
}

fn apply_policy(
    process: &Process<'_>,
    target: &Target,
    policy: i32,
    priority: i32,
) -> SyscallResult {
    let maximum = priority_range(policy, true)? as i32;
    let minimum = priority_range(policy, false)? as i32;
    if !(minimum..=maximum).contains(&priority) {
        return Err(EINVAL);
    }
    let mut scheduling = target.scheduling.get();
    let uid = process.credentials.euid;
    if !target.permits(uid) {
        return Err(EPERM);
    }
    if uid != 0 {
        if matches!(policy, 1 | 2) {
            let limit = target.limits.realtime;
            if policy != scheduling.policy && limit == 0
                || priority as u64 > limit.max(u64::from(scheduling.priority))
            {
                return Err(EPERM);
            }
        }
        if scheduling.policy == SCHED_IDLE
            && policy != SCHED_IDLE
            && nice_limit(scheduling.nice) > target.limits.nice
        {
            return Err(EPERM);
        }
    }
    scheduling.policy = policy;
    scheduling.priority = priority as u8;
    target.set(scheduling).map_err(error)?;
    Ok(0)
}

fn nice_limit(nice: i8) -> u64 {
    (NICE_BIAS - i32::from(nice)) as u64
}

// REFERENCE: https://man7.org/linux/man-pages/man2/setpriority.2.html
fn set_priority(process: &Process<'_>, index: usize, args: [usize; 6]) -> SyscallResult {
    let nice = (args[2] as i32).clamp(-20, 19) as i8;
    let uid = process.credentials.euid;
    let mut result = Err(ESRCH);
    priority_targets(process, index, args, |target| {
        let mut scheduling = target.scheduling.get();
        let update = if !target.permits(uid) {
            Err(EPERM)
        } else if uid != 0 && nice < scheduling.nice && nice_limit(nice) > target.limits.nice {
            Err(EACCES)
        } else {
            scheduling.nice = nice;
            target.set(scheduling).map_err(error)
        };
        match update {
            Err(error) => result = Err(error),
            Ok(()) if result == Err(ESRCH) => result = Ok(0),
            Ok(()) => {}
        }
    })?;
    result
}

// REFERENCE: https://man7.org/linux/man-pages/man2/getpriority.2.html
fn get_priority(process: &Process<'_>, index: usize, args: [usize; 6]) -> SyscallResult {
    let mut greatest = None;
    priority_targets(process, index, args, |target| {
        let encoded = nice_limit(target.scheduling.get().nice);
        greatest = Some(greatest.map_or(encoded, |previous: u64| previous.max(encoded)));
    })?;
    greatest.map(|value| value as usize).ok_or(ESRCH)
}

fn priority_targets(
    process: &Process<'_>,
    index: usize,
    args: [usize; 6],
    mut visit: impl FnMut(Target),
) -> Result<(), Errno> {
    let who = args[1] as u32;
    match args[0] as i32 {
        PRIO_PROCESS => visit(target(process, index, args[1])?),
        PRIO_PGRP => {
            let group = if who == 0 {
                process.namespace.group(process.pid)
            } else {
                who as usize
            };
            process
                .namespace
                .for_scheduling_threads(|record| record.group == group, visit);
        }
        PRIO_USER => {
            let uid = if who == 0 {
                process.credentials.uid
            } else {
                who
            };
            process
                .namespace
                .for_scheduling_threads(|record| record.uid == uid, visit);
        }
        _ => return Err(EINVAL),
    }
    Ok(())
}

// REFERENCE: https://man7.org/linux/man-pages/man2/sched_setaffinity.2.html
fn set_affinity(process: &Process<'_>, index: usize, args: [usize; 6]) -> SyscallResult {
    let target = sched_target(process, index, args[0])?;
    if !target.permits(process.credentials.euid) {
        return Err(EPERM);
    }
    if args[1] == 0 {
        return Err(EINVAL);
    }
    let mut bytes = [0; CPU_MASK_BYTES];
    let count = args[1].min(CPU_MASK_BYTES);
    process
        .address_space
        .read(args[2], &mut bytes[..count])
        .map_err(|_| EFAULT)?;
    let mask = u64::from_le_bytes(bytes);
    // Arona currently has one processor, so CPU 0 is the only valid member.
    if mask & 1 == 0 {
        return Err(EINVAL);
    }
    Ok(0)
}

// REFERENCE: https://man7.org/linux/man-pages/man2/sched_getaffinity.2.html
fn get_affinity(process: &Process<'_>, index: usize, args: [usize; 6]) -> SyscallResult {
    sched_target(process, index, args[0])?;
    if args[1] < CPU_MASK_BYTES || !args[1].is_multiple_of(CPU_MASK_BYTES) {
        return Err(EINVAL);
    }
    process
        .address_space
        .write(args[2], &1u64.to_le_bytes())
        .map_err(|_| EFAULT)?;
    // The raw syscall reports the number of bytes written; only the C library
    // wrapper turns this into zero.
    Ok(CPU_MASK_BYTES)
}

/// Resolves a scheduler call target; Linux rejects negative thread IDs here.
fn sched_target(process: &Process<'_>, index: usize, raw: usize) -> Result<Target, Errno> {
    if (raw as i32) < 0 {
        return Err(EINVAL);
    }
    target(process, index, raw)
}

fn target(process: &Process<'_>, index: usize, raw: usize) -> Result<Target, Errno> {
    let tid = raw as i32;
    let tid = if tid == 0 {
        process.threads[index].tid
    } else {
        usize::try_from(tid).map_err(|_| ESRCH)?
    };
    process.namespace.scheduling_thread(tid).ok_or(ESRCH)
}

fn read_param(process: &Process<'_>, address: usize) -> Result<i32, Errno> {
    if address == 0 {
        return Err(EINVAL);
    }
    let mut bytes = [0; 4];
    process
        .address_space
        .read(address, &mut bytes)
        .map_err(|_| EFAULT)?;
    Ok(i32::from_le_bytes(bytes))
}

fn write_param(process: &Process<'_>, address: usize, value: i32) -> Result<(), Errno> {
    process
        .address_space
        .write(address, &value.to_le_bytes())
        .map_err(|_| EFAULT)
}

fn error(error: runtime::Error) -> Errno {
    match error {
        runtime::Error::Kernel(runtime::KernelError::InvalidArgument) => EINVAL,
        runtime::Error::Kernel(runtime::KernelError::Denied) => EPERM,
        runtime::Error::Kernel(runtime::KernelError::InvalidState) => ESRCH,
        _ => EIO,
    }
}
