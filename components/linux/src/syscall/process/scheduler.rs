// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux scheduling policy, nice value, and CPU affinity calls.

use crate::{
    process::{Process, SCHED_BATCH, SCHED_IDLE, SCHED_OTHER},
    syscall::abi::{self, EFAULT, EINVAL, EIO, EPERM, ESRCH, Errno, SyscallResult},
};

const PRIO_PROCESS: i32 = 0;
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
            Ok(process.threads[target].policy as usize)
        }
        abi::SCHED_GETPARAM => get_param(process, index, args),
        abi::SCHED_SETPARAM => set_param(process, index, args),
        abi::SCHED_GET_PRIORITY_MAX | abi::SCHED_GET_PRIORITY_MIN => {
            priority_range(args[0] as i32, number == abi::SCHED_GET_PRIORITY_MAX)
        }
        abi::SCHED_RR_GET_INTERVAL => {
            let target = sched_target(process, index, args[0])?;
            let mut bytes = [0; 16];
            if process.threads[target].policy == 2 {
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
    let target = sched_target(process, index, args[0])?;
    let policy = args[1] as i32;
    let requested = read_param(process, args[2])?;
    check_priority(process, target, policy, requested)?;
    let nice = process.threads[target].nice;
    process.threads[target]
        .set_scheduling(policy, nice, requested as u8)
        .map_err(error)?;
    Ok(0)
}

// REFERENCE: https://man7.org/linux/man-pages/man2/sched_getparam.2.html
fn get_param(process: &Process<'_>, index: usize, args: [usize; 6]) -> SyscallResult {
    let target = sched_target(process, index, args[0])?;
    write_param(
        process,
        args[1],
        i32::from(process.threads[target].priority),
    )?;
    Ok(0)
}

// REFERENCE: https://man7.org/linux/man-pages/man2/sched_setparam.2.html
fn set_param(process: &mut Process<'_>, index: usize, args: [usize; 6]) -> SyscallResult {
    let target = sched_target(process, index, args[0])?;
    let requested = read_param(process, args[1])?;
    let policy = process.threads[target].policy;
    check_priority(process, target, policy, requested)?;
    let nice = process.threads[target].nice;
    process.threads[target]
        .set_scheduling(policy, nice, requested as u8)
        .map_err(error)?;
    Ok(0)
}

fn priority_range(policy: i32, maximum: bool) -> SyscallResult {
    match policy {
        1 | 2 => Ok(if maximum { 99 } else { 1 }),
        SCHED_OTHER | SCHED_BATCH | SCHED_IDLE => Ok(0),
        _ => Err(EINVAL),
    }
}

fn check_priority(
    process: &Process<'_>,
    target: usize,
    policy: i32,
    priority: i32,
) -> Result<(), Errno> {
    let maximum = priority_range(policy, true)?;
    let minimum = priority_range(policy, false)?;
    if priority < minimum as i32 || priority > maximum as i32 {
        return Err(EINVAL);
    }
    if priority != 0 && process.credentials.euid != 0 {
        let limit = process.limits.get(crate::limits::RTPRIO).unwrap().current;
        if priority as u64 > limit.max(u64::from(process.threads[target].priority)) {
            return Err(EPERM);
        }
    }
    Ok(())
}

// REFERENCE: https://man7.org/linux/man-pages/man2/setpriority.2.html
fn set_priority(process: &mut Process<'_>, index: usize, args: [usize; 6]) -> SyscallResult {
    if args[0] as i32 != PRIO_PROCESS {
        return Err(EINVAL);
    }
    let target = target(process, index, args[1])?;
    // Linux clamps a nice value outside the supported range instead of failing.
    let nice = (args[2] as i32).clamp(-20, 19) as i8;
    if process.credentials.euid != 0 && nice < process.threads[target].nice {
        return Err(EPERM);
    }
    let policy = process.threads[target].policy;
    let priority = process.threads[target].priority;
    process.threads[target]
        .set_scheduling(policy, nice, priority)
        .map_err(error)?;
    Ok(0)
}

// REFERENCE: https://man7.org/linux/man-pages/man2/getpriority.2.html
fn get_priority(process: &Process<'_>, index: usize, args: [usize; 6]) -> SyscallResult {
    if args[0] as i32 != PRIO_PROCESS {
        return Err(EINVAL);
    }
    let target = target(process, index, args[1])?;
    let nice = i32::from(process.threads[target].nice);
    Ok((NICE_BIAS - nice) as usize)
}

// REFERENCE: https://man7.org/linux/man-pages/man2/sched_setaffinity.2.html
fn set_affinity(process: &Process<'_>, index: usize, args: [usize; 6]) -> SyscallResult {
    sched_target(process, index, args[0])?;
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
fn sched_target(process: &Process<'_>, index: usize, raw: usize) -> Result<usize, Errno> {
    if (raw as i32) < 0 {
        return Err(EINVAL);
    }
    target(process, index, raw)
}

fn target(process: &Process<'_>, index: usize, raw: usize) -> Result<usize, Errno> {
    let tid = raw as i32;
    if tid == 0 {
        return Ok(index);
    }
    if tid < 0 {
        return Err(ESRCH);
    }
    process
        .threads
        .iter()
        .position(|thread| thread.tid == tid as usize)
        .ok_or(ESRCH)
}

fn read_param(process: &Process<'_>, address: usize) -> Result<i32, Errno> {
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
        _ => EIO,
    }
}
