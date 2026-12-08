// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux timer_create, timer_settime, timer_gettime, timer_getoverrun, and timer_delete.

use crate::{
    Services,
    process::{
        Process, signal,
        timer::posix::{Clock, Notify, Settings},
    },
    syscall::{
        abi::{self, EAGAIN, EFAULT, EINVAL, EOPNOTSUPP, Errno, SyscallResult},
        wait,
    },
};

pub(super) fn dispatch(
    process: &mut Process<'_>,
    index: usize,
    services: &Services<'_>,
    number: usize,
    arguments: [usize; 6],
) -> SyscallResult {
    let [argument, second, third, fourth, ..] = arguments;
    let id = argument as i32;
    match number {
        abi::TIMER_CREATE => create(process, services, index, id, second, third),
        abi::TIMER_GETTIME => {
            let value = process
                .timers
                .posix
                .get(id)?
                .remaining(process)
                .map_err(wait::error)?;
            write_setting(process, second, value)
        }
        abi::TIMER_SETTIME => set(process, services, id, second as i32, third, fourth),
        abi::TIMER_GETOVERRUN => Ok(process.timers.posix.get(id)?.overrun()),
        abi::TIMER_DELETE => {
            process.timers.posix.remove(id)?.discard(process);
            process.waits_dirty = true;
            Ok(0)
        }
        _ => unreachable!(),
    }
}

// REFERENCE: https://man7.org/linux/man-pages/man2/timer_create.2.html
fn create(
    process: &mut Process<'_>,
    services: &Services<'_>,
    index: usize,
    clock: i32,
    event: usize,
    output: usize,
) -> SyscallResult {
    let clock = timer_clock(process, index, clock)?;
    if matches!(clock, Clock::Tai) {
        services.realtime.tai_offset()?;
    }
    let id = process.timers.posix.next_id().ok_or(EAGAIN)?;
    let notify = if event == 0 {
        Some(Notify {
            signal: signal::ALRM,
            value: id as u64,
            tid: None,
        })
    } else {
        read_notification(process, event)?
    };
    let charge = process
        .namespace
        .signal_charges
        .acquire(process.credentials.uid, process.limits.pending_signals())?;
    process
        .address_space
        .write(output, &id.to_le_bytes())
        .map_err(|_| EFAULT)?;
    process.timers.posix.insert(id, clock, notify, charge);
    Ok(0)
}

fn timer_clock(process: &Process<'_>, index: usize, clock: i32) -> Result<Clock, Errno> {
    match clock {
        0 => Ok(Clock::Realtime),
        1 | 7 => Ok(Clock::Monotonic),
        2 => Ok(Clock::Process),
        3 => Ok(Clock::Thread(process.threads[index].tid)),
        super::clock::CLOCK_TAI => Ok(Clock::Tai),
        8 | 9 => Err(EOPNOTSUPP),
        encoded => {
            let (target, per_thread) = super::clock::cpu_clock_target(encoded).ok_or(EINVAL)?;
            if !per_thread {
                if target == 0 || target == process.pid {
                    Ok(Clock::Process)
                } else {
                    Err(EOPNOTSUPP)
                }
            } else if target == 0 {
                Ok(Clock::Thread(process.threads[index].tid))
            } else if process
                .threads
                .iter()
                .any(|thread| thread.tid == target && !thread.exited)
            {
                Ok(Clock::Thread(target))
            } else {
                Err(EINVAL)
            }
        }
    }
}

fn read_notification(process: &Process<'_>, address: usize) -> Result<Option<Notify>, Errno> {
    let mut bytes = [0; 64];
    process
        .address_space
        .read(address, &mut bytes)
        .map_err(|_| EFAULT)?;
    let kind = i32::from_le_bytes(bytes[12..16].try_into().unwrap());
    let tid = match kind {
        // The raw kernel ABI delivers mode 2 as a process signal. Libc implements
        // callback threads by registering its own signal recipient with mode 4.
        0 | 2 => None,
        1 => return Ok(None),
        4 => {
            let tid = i32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
            if !process
                .threads
                .iter()
                .any(|thread| thread.tid == tid && !thread.exited)
            {
                return Err(EINVAL);
            }
            Some(tid)
        }
        _ => return Err(EINVAL),
    };
    let signal = i32::from_le_bytes(bytes[8..12].try_into().unwrap());
    if !(1..=64).contains(&signal) {
        return Err(EINVAL);
    }
    Ok(Some(Notify {
        signal: signal as u8,
        value: u64::from_le_bytes(bytes[..8].try_into().unwrap()),
        tid,
    }))
}

fn set(
    process: &mut Process<'_>,
    services: &Services<'_>,
    id: i32,
    flags: i32,
    input: usize,
    output: usize,
) -> SyscallResult {
    if input == 0 || flags & !1 != 0 {
        return Err(EINVAL);
    }
    let mut bytes = [0; 32];
    process
        .address_space
        .read(input, &mut bytes)
        .map_err(|_| EFAULT)?;
    let interval = duration(&bytes[..16])?;
    let value = duration(&bytes[16..])?;
    let timer = process.timers.posix.get(id)?;
    let settings = Settings::new(
        process,
        services,
        timer.clock(),
        value,
        interval,
        flags == 1,
    )?;
    let previous = if output == 0 {
        None
    } else {
        Some(timer.remaining(process).map_err(wait::error)?)
    };
    process
        .timers
        .posix
        .get_mut(id)?
        .set(process.supervisor, settings)
        .map_err(wait::error)?;
    process.waits_dirty = true;
    match previous {
        Some(previous) => write_setting(process, output, previous),
        None => Ok(0),
    }
}

fn duration(bytes: &[u8]) -> Result<u64, Errno> {
    let seconds = i64::from_le_bytes(bytes[..8].try_into().unwrap());
    let nanoseconds = i64::from_le_bytes(bytes[8..].try_into().unwrap());
    if seconds < 0 || !(0..1_000_000_000).contains(&nanoseconds) {
        return Err(EINVAL);
    }
    Ok((seconds as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(nanoseconds as u64))
}

fn write_setting(process: &Process<'_>, address: usize, value: (u64, u64)) -> SyscallResult {
    let mut bytes = [0; 32];
    for (offset, duration) in [(0, value.1), (16, value.0)] {
        bytes[offset..offset + 8].copy_from_slice(&(duration / 1_000_000_000).to_le_bytes());
        bytes[offset + 8..offset + 16].copy_from_slice(&(duration % 1_000_000_000).to_le_bytes());
    }
    process
        .address_space
        .write(address, &bytes)
        .map_err(|_| EFAULT)?;
    Ok(0)
}
