// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux time structure encoding and sleep.

use super::{Pending as Operation, outcome};
use crate::{
    Services,
    process::Process,
    syscall::{
        Outcome,
        abi::{self, EFAULT, EINVAL, EOPNOTSUPP, SyscallResult},
        wait,
    },
};

const CLOCK_PROCESS_CPUTIME_ID: i32 = 2;
const CLOCK_THREAD_CPUTIME_ID: i32 = 3;
pub(super) const CLOCK_TAI: i32 = 11;

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/linux/posix-timers.h?h=v6.12
pub(super) fn cpu_clock_target(clock: i32) -> Option<(usize, bool)> {
    let target = (!(clock >> 3)) as usize;
    (clock < 0 && clock & 3 != 3).then_some((target, clock & 4 != 0))
}

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/time/posix-stubs.c?h=v6.12
pub(super) fn dispatch<'a>(
    process: &Process<'a>,
    index: usize,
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
    let clock = clock as i32;
    if let Some((id, per_thread)) = cpu_clock_target(clock)
        && clock & 3 == 2
    {
        return Outcome::Complete(scheduler_clock(
            process, index, id, per_thread, number, address,
        ));
    }
    if !matches!(clock, 0..=7 | CLOCK_TAI) {
        return Outcome::Complete(Err(EINVAL));
    }
    if clock == CLOCK_TAI {
        let result = if number == abi::CLOCK_GETRES {
            services.realtime.tai_offset().and_then(|_| {
                if address == 0 {
                    Ok(0)
                } else {
                    write_time(process, address, 1, false)
                }
            })
        } else {
            services
                .realtime
                .tai_now()
                .and_then(|timestamp| write_timestamp(process, address, timestamp, false))
        };
        return Outcome::Complete(result);
    }
    if number == abi::CLOCK_GETRES {
        return Outcome::Complete(if address == 0 {
            Ok(0)
        } else {
            write_time(process, address, 1, false)
        });
    }
    if matches!(clock, 0 | 5) {
        return Outcome::Complete(
            services
                .realtime()
                .and_then(|(timestamp, _)| write_timestamp(process, address, timestamp, false)),
        );
    }
    let time = match clock {
        CLOCK_PROCESS_CPUTIME_ID => Ok(process.cpu_time_ns()),
        CLOCK_THREAD_CPUTIME_ID => Ok(process.threads[index].cpu_ns.get()),
        _ => wait::now(),
    };
    Outcome::Complete(time.and_then(|time| write_time(process, address, time, false)))
}

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/time/posix-cpu-timers.c?h=v6.12
fn scheduler_clock(
    process: &Process<'_>,
    index: usize,
    id: usize,
    per_thread: bool,
    number: usize,
    address: usize,
) -> SyscallResult {
    let read_time = number == abi::CLOCK_GETTIME;
    let caller = process.threads[index].tid;
    let pid = if per_thread || id == 0 || (read_time && id == caller) {
        process.pid
    } else {
        id
    };
    let processes = process.namespace.processes.borrow();
    let record = processes.get(&pid).ok_or(EINVAL)?;
    let task = if per_thread {
        let tid = if id == 0 { caller } else { id };
        Some(record.tasks.get(&tid).ok_or(EINVAL)?)
    } else {
        None
    };
    if read_time {
        let ns = task.map_or_else(|| record.cpu_ns(), |task| task.cpu_ns());
        write_time(process, address, ns, false)
    } else if address != 0 {
        write_time(process, address, 1, false)
    } else {
        Ok(0)
    }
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
    // REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/time/posix-timers.c?h=v6.12
    if matches!(clock, CLOCK_THREAD_CPUTIME_ID | 4 | 5 | 6) {
        return Outcome::Complete(Err(EOPNOTSUPP));
    }
    if !matches!(clock, 0 | 1 | 7 | CLOCK_TAI) || flags & !1 != 0 {
        return Outcome::Complete(Err(EINVAL));
    }
    let duration = match wait::duration(process, address) {
        Ok(Some(duration)) => duration,
        Ok(None) => return Outcome::Complete(Err(EFAULT)),
        Err(error) => return Outcome::Complete(Err(error)),
    };
    outcome((|| {
        if clock == CLOCK_TAI {
            services.realtime.tai_offset()?;
        }
        let wall = if flags == 1 && matches!(clock, 0 | CLOCK_TAI) {
            Some((services.realtime.clone(), clock == CLOCK_TAI))
        } else {
            None
        };
        if clock == 0 && wall.is_some() {
            services.realtime.offset()?;
        }
        let deadline = match (clock, flags == 1) {
            (_, true) => duration,
            // REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/time/hrtimer.c?h=v6.12
            (_, false) => wait::now()?.saturating_add(duration),
        };
        Ok(Operation::Sleep(Sleep {
            deadline,
            wall,
            remaining: if flags == 1 {
                0
            } else if number == abi::NANOSLEEP {
                args[1]
            } else {
                args[3]
            },
        }))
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

pub(in crate::syscall) struct Sleep {
    deadline: u64,
    wall: Option<(crate::client::RealtimeClock, bool)>,
    remaining: usize,
}

impl Sleep {
    pub(super) fn deadline(&self) -> u64 {
        let offset = self.wall.as_ref().map_or(0, |(clock, tai)| {
            if *tai {
                clock.tai_offset()
            } else {
                clock.offset()
            }
            .unwrap_or(0)
        });
        (i128::from(self.deadline) - offset).clamp(0, i128::from(u64::MAX)) as u64
    }

    pub(super) fn poll(&self) -> Option<SyscallResult> {
        match wait::now() {
            Ok(now) => (now >= self.deadline()).then_some(Ok(0)),
            Err(error) => Some(Err(error)),
        }
    }

    pub(super) fn interrupt(&self, process: &Process<'_>) -> SyscallResult {
        if self.remaining != 0 {
            wait::write_duration(
                process,
                self.remaining,
                self.deadline().saturating_sub(wait::now()?),
            )?;
        }
        Err(abi::EINTR)
    }
}

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/linux/timex.h?h=v6.12
pub(super) fn adjtimex(
    process: &Process<'_>,
    services: &Services<'_>,
    address: usize,
) -> SyscallResult {
    const ADJ_TAI: u32 = 0x0080;
    const TIME_ERROR: usize = 5;
    const STA_UNSYNC: u32 = 0x0040;
    let mut bytes = [0; 208];
    process
        .address_space
        .read(address, &mut bytes)
        .map_err(|_| EFAULT)?;
    let modes = u32::from_le_bytes(bytes[..4].try_into().unwrap());
    if modes != 0 && process.credentials.euid != 0 {
        return Err(abi::EPERM);
    }
    if !matches!(modes, 0 | ADJ_TAI) {
        return Err(EOPNOTSUPP);
    }
    let (time, _) = services.realtime()?;
    let constant = i64::from_le_bytes(bytes[48..56].try_into().unwrap());
    let old = services.realtime.tai_seconds();
    let tai = if modes == ADJ_TAI && (0..=100_000).contains(&constant) {
        constant as i32
    } else {
        old
    };
    bytes.fill(0);
    bytes[..4].copy_from_slice(&modes.to_le_bytes());
    bytes[40..44].copy_from_slice(&STA_UNSYNC.to_le_bytes());
    bytes[56..64].copy_from_slice(&1_i64.to_le_bytes());
    bytes[72..80].copy_from_slice(&time.seconds.to_le_bytes());
    bytes[80..88].copy_from_slice(&i64::from(time.nanoseconds / 1000).to_le_bytes());
    bytes[160..164].copy_from_slice(&tai.to_le_bytes());
    process
        .address_space
        .write(address, &bytes)
        .map_err(|_| EFAULT)?;
    if tai != old {
        services.realtime.set_tai_seconds(tai);
        process.namespace.wake_wall_clock_waiters();
    }
    Ok(TIME_ERROR)
}
