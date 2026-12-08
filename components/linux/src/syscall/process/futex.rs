// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux non-PI futex waiting and wakeup.

// TODO: Complete the remaining futex operations.

use alloc::vec::Vec;
use core::cell::Cell;

use crate::{
    Services,
    process::{Process, futex::Registration},
    syscall::{
        Operation, Outcome,
        abi::{EAGAIN, EFAULT, EINVAL, ENOSYS, EOPNOTSUPP, ETIMEDOUT, Errno, SyscallResult},
        wait,
    },
};

pub(in crate::syscall) struct Pending {
    registration: Registration,
    pub(in crate::syscall) deadline: Option<u64>,
    realtime: Option<u64>,
    save_deadline: bool,
}

// REFERENCE: https://man7.org/linux/man-pages/man2/futex.2.html
pub(super) fn start<'a>(
    process: &mut Process<'a>,
    index: usize,
    services: &Services<'_>,
    args: [usize; 6],
) -> Outcome<'a> {
    let restart = process.threads[index]
        .signals
        .borrow_mut()
        .restart
        .take()
        .filter(|restart| restart.arguments == args)
        .map(|restart| restart.deadline);
    let result = (|| {
        let [address, operation, value, timeout, second, bits] = args;
        let operation = operation as u32 as usize;
        let value = value as u32 as usize;
        let private = operation & 128 != 0;
        let command = operation & 127;
        let realtime = operation & 256 != 0;
        if operation & !511 != 0 || realtime && command != 9 {
            return Err(EOPNOTSUPP);
        }
        let (key, word) = process.address_space.futex_key(address, private)?;
        match command {
            0 | 9 => {
                let mask = if command == 9 { bits as u32 } else { u32::MAX };
                if mask == 0 {
                    return Err(EINVAL);
                }
                if word != value as u32 {
                    return Err(EAGAIN);
                }
                let (deadline, realtime_deadline) =
                    wait_deadline(process, services, command, timeout, realtime, restart)?;
                let registration = process.namespace.futexes.register(process.pid, key, mask);
                Ok(Outcome::Pending(Operation::Futex(Pending {
                    registration,
                    deadline,
                    realtime: realtime_deadline,
                    save_deadline: true,
                })))
            }
            1 | 10 => {
                let mask = if command == 10 { bits as u32 } else { u32::MAX };
                if mask == 0 || (value as i32) < 0 {
                    return Err(EINVAL);
                }
                Ok(Outcome::Complete(Ok(process
                    .namespace
                    .futexes
                    .wake(key, value, mask))))
            }
            3 | 4 => {
                let timeout = timeout as u32 as usize;
                if (value as i32) < 0 || (timeout as i32) < 0 {
                    return Err(EINVAL);
                }
                if command == 4 && word != bits as u32 {
                    return Err(EAGAIN);
                }
                let (target, _) = process.address_space.futex_key(second, private)?;
                if key == target {
                    return Err(EINVAL);
                }
                let count = process.namespace.futexes.wake(key, value, u32::MAX);
                Ok(Outcome::Complete(Ok(
                    count + process.namespace.futexes.requeue(key, target, timeout)
                )))
            }
            5 => {
                let count = wake_op(process, key, private, args)?;
                Ok(Outcome::Complete(Ok(count)))
            }
            _ => Err(EOPNOTSUPP),
        }
    })();
    result.unwrap_or_else(|error| Outcome::Complete(Err(error)))
}

// REFERENCE: https://docs.kernel.org/userspace-api/futex2.html
pub(super) fn wait_vector(
    process: &Process<'_>,
    services: &Services<'_>,
    [address, count, flags, timeout, clock, _]: [usize; 6],
) -> Result<Pending, Errno> {
    let count = count as u32 as usize;
    if address == 0 || !(1..=128).contains(&count) || flags as u32 != 0 {
        return Err(EINVAL);
    }
    if timeout != 0 && !matches!(clock as i32, 0 | 1) {
        return Err(EINVAL);
    }
    let (deadline, realtime) =
        wait_deadline(process, services, 9, timeout, clock as i32 == 0, None)?;
    let mut entries = Vec::with_capacity(count);
    for index in 0..count {
        let mut entry = [0; 24];
        process
            .address_space
            .read(
                address.checked_add(index * entry.len()).ok_or(EFAULT)?,
                &mut entry,
            )
            .map_err(|_| EFAULT)?;
        let value = u64::from_le_bytes(entry[..8].try_into().unwrap());
        let address = usize::from_le_bytes(entry[8..16].try_into().unwrap());
        let flags = u32::from_le_bytes(entry[16..20].try_into().unwrap());
        if flags & !128 != 2 || entry[20..] != [0; 4] || value > u64::from(u32::MAX) {
            return Err(EINVAL);
        }
        entries.push((address, flags & 128 != 0, value as u32));
    }
    let mut keys = Vec::with_capacity(count);
    let mut matches = true;
    for (address, private, expected) in entries {
        let (key, value) = process.address_space.futex_key(address, private)?;
        keys.push(Cell::new(key));
        matches &= value == expected;
    }
    if !matches {
        return Err(EAGAIN);
    }
    // The Linux service serializes wake, requeue, and registration for all guest processes.
    let registration = process.namespace.futexes.register_vector(process.pid, keys);
    Ok(Pending {
        registration,
        deadline,
        realtime,
        save_deadline: false,
    })
}

fn realtime_deadline(services: &Services<'_>, target: u64) -> Result<u64, Errno> {
    let (timestamp, monotonic) = services.realtime()?;
    let wall = i128::from(timestamp.seconds) * 1_000_000_000 + i128::from(timestamp.nanoseconds);
    Ok((i128::from(monotonic) + i128::from(target) - wall).clamp(0, i128::from(u64::MAX)) as u64)
}

fn wait_deadline(
    process: &Process<'_>,
    services: &Services<'_>,
    command: usize,
    timeout: usize,
    realtime: bool,
    restart: Option<(u64, bool)>,
) -> Result<(Option<u64>, Option<u64>), Errno> {
    let target = match restart {
        Some((saved, saved_realtime)) if saved_realtime == realtime => Some(saved),
        _ => wait::duration(process, timeout)?,
    };
    if realtime {
        let Some(target) = target else {
            return Ok((None, None));
        };
        return Ok((Some(realtime_deadline(services, target)?), Some(target)));
    }
    let deadline = match target {
        Some(absolute) if command == 9 || restart.is_some() => Some(absolute),
        Some(relative) => Some(wait::now()?.saturating_add(relative)),
        None => None,
    };
    Ok((deadline, None))
}

/// Applies `FUTEX_WAKE_OP`: optionally updates the second futex word and wakes
/// both keys when the comparison succeeds.
fn wake_op(
    process: &Process<'_>,
    key: crate::process::futex::Key,
    private: bool,
    args: [usize; 6],
) -> Result<usize, Errno> {
    let [_, _, value, timeout, second, bits] = args;
    let value = value as u32 as usize;
    let val2 = timeout as u32 as usize;
    let encoded = bits as u32;
    if (value as i32) < 0 || (val2 as i32) < 0 {
        return Err(EINVAL);
    }
    // Validate the operation and comparison codes before touching user memory.
    let (op, cmp) = ((encoded >> 28) & 0x7, (encoded >> 24) & 0xf);
    if op > 4 || cmp > 5 {
        return Err(ENOSYS);
    }
    let (target, old) = process.address_space.futex_key(second, private)?;
    let (updated, wake_second) = apply_op(old, encoded)?;
    write_word(process, second, updated)?;
    let mut total = process.namespace.futexes.wake(key, value, u32::MAX);
    if wake_second {
        total += process.namespace.futexes.wake(target, val2, u32::MAX);
    }
    Ok(total)
}

fn apply_op(old: u32, encoded: u32) -> Result<(u32, bool), Errno> {
    let op = (encoded >> 28) & 0x7;
    let shift = (encoded >> 28) & 0x8 != 0;
    let cmp = (encoded >> 24) & 0xf;
    let oparg = (((encoded >> 12) & 0xfff) as i32) << 20 >> 20;
    let cmparg = ((encoded & 0xfff) as i32) << 20 >> 20;
    let operand = if shift {
        1u32 << (oparg as u32 & 31)
    } else {
        oparg as u32
    };
    let updated = match op {
        0 => operand,
        1 => old.wrapping_add(operand),
        2 => old | operand,
        3 => old & !operand,
        4 => old ^ operand,
        _ => return Err(ENOSYS),
    };
    let old_signed = old as i32;
    let wake = match cmp {
        0 => old_signed == cmparg,
        1 => old_signed != cmparg,
        2 => old_signed < cmparg,
        3 => old_signed <= cmparg,
        4 => old_signed > cmparg,
        5 => old_signed >= cmparg,
        _ => return Err(ENOSYS),
    };
    Ok((updated, wake))
}

fn write_word(process: &Process<'_>, address: usize, value: u32) -> Result<(), Errno> {
    process
        .address_space
        .write(address, &value.to_le_bytes())
        .map_err(|_| EFAULT)
}

impl Pending {
    pub fn deadline(&self) -> Option<u64> {
        self.deadline
    }

    pub fn restart_info(&self) -> Option<(u64, bool)> {
        self.deadline
            .filter(|_| self.save_deadline)
            .map(|end| (end, false))
    }

    pub fn poll(&mut self, services: &Services<'_>) -> Option<SyscallResult> {
        if let Some(index) = self.registration.woken_index() {
            return Some(Ok(index));
        }
        if let Some(target) = self.realtime {
            match realtime_deadline(services, target) {
                Ok(end) => self.deadline = Some(end),
                Err(error) => return Some(Err(error)),
            }
        }
        let end = self.deadline?;
        match wait::now() {
            Ok(now) => (now >= end).then_some(Err(ETIMEDOUT)),
            Err(error) => Some(Err(error)),
        }
    }
}
