// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux time structure encoding and sleep.

use super::{Pending as Operation, outcome};
use crate::{
    Services,
    process::Process,
    syscall::{
        Outcome,
        abi::{self, EFAULT, EINVAL, SyscallResult},
        wait::{self, Deadline},
    },
};

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/time/posix-stubs.c?h=v6.12
pub(super) fn dispatch<'a>(
    process: &Process<'a>,
    services: &Services<'_>,
    number: usize,
    args: [usize; 6],
) -> Outcome<'a> {
    let [clock, address, ..] = args;
    if number == abi::NANOSLEEP || number == abi::CLOCK_NANOSLEEP {
        return sleep(process, services, number, args);
    }
    if number == abi::GETTIMEOFDAY {
        return Outcome::Complete(gettimeofday(process, services, clock, address));
    }
    if !matches!(clock as i32, 0 | 1 | 4 | 5 | 6 | 7) {
        return Outcome::Complete(Err(EINVAL));
    }
    let realtime_clock = matches!(clock as i32, 0 | 5);
    if number == abi::CLOCK_GETRES {
        return Outcome::Complete(if address == 0 {
            Ok(0)
        } else {
            write_time(process, address, 1, false)
        });
    }
    Outcome::Complete(if realtime_clock {
        services
            .realtime()
            .and_then(|(timestamp, _)| write_timestamp(process, address, timestamp, false))
    } else {
        wait::now().and_then(|time| write_time(process, address, time, false))
    })
}

fn gettimeofday(
    process: &Process<'_>,
    services: &Services<'_>,
    address: usize,
    zone: usize,
) -> SyscallResult {
    let (timestamp, _) = services.realtime()?;
    if address != 0 {
        write_timestamp(process, address, timestamp, true)?;
    }
    if zone != 0 {
        process
            .address_space
            .write(zone, &[0; 8])
            .map_err(|_| EFAULT)?;
    }
    Ok(0)
}

fn sleep<'a>(
    process: &Process<'a>,
    services: &Services<'_>,
    number: usize,
    args: [usize; 6],
) -> Outcome<'a> {
    let (clock, flags, address) = if number == abi::NANOSLEEP {
        (1, 0, args[0])
    } else {
        (args[0] as i32, args[1] as i32, args[2])
    };
    if !matches!(clock, 0 | 1 | 7) || flags & !1 != 0 {
        return Outcome::Complete(Err(EINVAL));
    }
    let duration = match wait::duration(process, address) {
        Ok(Some(duration)) => duration,
        Ok(None) => return Outcome::Complete(Err(EFAULT)),
        Err(error) => return Outcome::Complete(Err(error)),
    };
    outcome((|| {
        let relative = match (clock, flags == 1) {
            (0, true) => {
                let (timestamp, _) = services.realtime()?;
                let now = i128::from(timestamp.seconds) * 1_000_000_000
                    + i128::from(timestamp.nanoseconds);
                u64::try_from((i128::from(duration) - now).max(0)).unwrap_or(u64::MAX)
            }
            (0, false) => {
                services.realtime()?;
                duration
            }
            (_, true) => duration.saturating_sub(wait::now()?),
            (_, false) => duration,
        };
        let deadline = Deadline::new(process.supervisor, Some(relative))?;
        Ok(Operation::Sleep {
            deadline,
            remaining: if flags == 1 {
                0
            } else if number == abi::NANOSLEEP {
                args[1]
            } else {
                args[3]
            },
        })
    })())
}

fn write_time(process: &Process<'_>, address: usize, time: u64, timeval: bool) -> SyscallResult {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&(time / 1_000_000_000).to_le_bytes());
    bytes[8..]
        .copy_from_slice(&(time % 1_000_000_000 / if timeval { 1000 } else { 1 }).to_le_bytes());
    process
        .address_space
        .write(address, &bytes)
        .map_err(|_| EFAULT)?;
    Ok(0)
}

fn write_timestamp(
    process: &Process<'_>,
    address: usize,
    timestamp: devmgr::rtc::Timestamp,
    timeval: bool,
) -> SyscallResult {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&timestamp.seconds.to_le_bytes());
    let fraction = u64::from(timestamp.nanoseconds) / if timeval { 1000 } else { 1 };
    bytes[8..].copy_from_slice(&fraction.to_le_bytes());
    process
        .address_space
        .write(address, &bytes)
        .map_err(|_| EFAULT)?;
    Ok(0)
}
