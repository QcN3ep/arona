// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux non-PI futex waiting and wakeup.

// TODO: Complete the remaining futex operations.

use crate::{
    Services,
    process::{Process, futex::Registration},
    syscall::{
        Operation, Outcome,
        abi::{EAGAIN, EFAULT, EINVAL, ENOSYS, EOPNOTSUPP, ETIMEDOUT, Errno, SyscallResult},
        wait::{self, Deadline},
    },
};
use runtime::ipc::WaitItem;

pub(in crate::syscall) struct Pending {
    registration: Registration,
    deadline: Deadline,
    realtime: Option<u64>,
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

fn wait_deadline(
    process: &Process<'_>,
    services: &Services<'_>,
    command: usize,
    timeout: usize,
    realtime: bool,
    restart: Option<(u64, bool)>,
) -> Result<(Deadline, Option<u64>), Errno> {
    let target = match restart {
        Some((saved, saved_realtime)) if saved_realtime == realtime => Some(saved),
        _ => wait::duration(process, timeout)?,
    };
    if realtime {
        let (timestamp, _) = services.realtime()?;
        let Some(target) = target else {
            return Ok((Deadline::new(process.supervisor, None)?, None));
        };
        let now = i128::from(timestamp.seconds) * 1_000_000_000 + i128::from(timestamp.nanoseconds);
        let remaining = u64::try_from((i128::from(target) - now).max(0)).unwrap_or(u64::MAX);
        return Ok((
            Deadline::new(process.supervisor, Some(remaining))?,
            Some(target),
        ));
    }
    let duration = match (target, command == 9 || restart.is_some()) {
        (Some(absolute), true) => Some(absolute.saturating_sub(wait::now()?)),
        (relative, false) => relative,
        (None, true) => None,
    };
    Ok((Deadline::new(process.supervisor, duration)?, None))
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
        self.deadline.deadline()
    }

    pub fn restart_info(&self) -> Option<(u64, bool)> {
        self.realtime
            .map(|deadline| (deadline, true))
            .or_else(|| self.deadline.deadline().map(|deadline| (deadline, false)))
    }

    pub fn waits<'a>(&'a self, items: &mut alloc::vec::Vec<WaitItem<'a>>) {
        self.deadline.waits(items);
    }

    pub fn poll(&mut self, _process: &Process<'_>) -> Option<SyscallResult> {
        if self.registration.ready() {
            // A robust owner marked this wait as owner-died. Return zero and let
            // userspace inspect the futex word, as Linux does.
            return Some(Ok(0));
        }
        match self.deadline.expired() {
            Ok(true) => Some(Err(ETIMEDOUT)),
            Ok(false) => None,
            Err(error) => Some(Err(error)),
        }
    }
}
