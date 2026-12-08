// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux memory locking and residency queries.

use crate::{
    elf::PAGE_SIZE,
    memory::{LockError, LockMode, MappingLock},
    process::Process,
    syscall::abi::{self, EAGAIN, EFAULT, EINVAL, ENOMEM, EPERM, Errno, SyscallResult},
};

const MCL_CURRENT: u32 = 1;
const MCL_FUTURE: u32 = 2;
const MCL_ONFAULT: u32 = 4;
const MLOCK_ONFAULT: u32 = 1;

// REFERENCE: https://github.com/torvalds/linux/blob/v6.12/mm/mlock.c
pub(in crate::syscall) fn dispatch(
    process: &Process<'_>,
    number: usize,
    [address, length, flags, ..]: [usize; 6],
) -> SyscallResult {
    let space = &process.address_space;
    let limit = limit(process);
    let check_limit = || if limit == 0 { Err(EPERM) } else { Ok(()) };
    match number {
        abi::MLOCK | abi::MLOCK2 | abi::MUNLOCK => {
            let flags = if number == abi::MLOCK2 {
                flags as u32
            } else {
                0
            };
            if flags & !MLOCK_ONFAULT != 0 {
                return Err(EINVAL);
            }
            let mode = if number == abi::MUNLOCK {
                LockMode::None
            } else {
                check_limit()?;
                if flags == MLOCK_ONFAULT {
                    LockMode::OnFault
                } else {
                    LockMode::Eager
                }
            };
            let start = address & !(PAGE_SIZE - 1);
            let end = address
                .checked_add(length)
                .and_then(|end| end.checked_next_multiple_of(PAGE_SIZE))
                .ok_or(EINVAL)?;
            space.lock_range(start..end, mode, limit).map_err(error)?;
        }
        abi::MLOCKALL => {
            let flags = address as u32;
            if flags & !(MCL_CURRENT | MCL_FUTURE | MCL_ONFAULT) != 0
                || flags & (MCL_CURRENT | MCL_FUTURE) == 0
            {
                return Err(EINVAL);
            }
            check_limit()?;
            let mode = if flags & MCL_ONFAULT == 0 {
                LockMode::Eager
            } else {
                LockMode::OnFault
            };
            space
                .lock_all(
                    flags & MCL_CURRENT != 0,
                    flags & MCL_FUTURE != 0,
                    mode,
                    limit,
                )
                .map_err(error)?;
        }
        abi::MUNLOCKALL => space
            .lock_all(true, false, LockMode::None, limit)
            .map_err(error)?,
        abi::MINCORE => {
            let range = super::range(address, length)?;
            if range.end > space.bounds().end {
                return Err(ENOMEM);
            }
            let pages = space.residency(range).map_err(error)?;
            if !pages.is_empty() {
                space.write(flags, &pages).map_err(|_| EFAULT)?;
            }
        }
        _ => unreachable!(),
    }
    Ok(0)
}

pub(super) fn mapping_lock(process: &Process<'_>, explicit: bool) -> Result<MappingLock, Errno> {
    let limit = limit(process);
    let mode = if explicit {
        if limit == 0 {
            return Err(EPERM);
        }
        LockMode::Eager
    } else {
        process.address_space.future_lock()
    };
    Ok(MappingLock { mode, limit })
}

pub(in crate::syscall) fn limit(process: &Process<'_>) -> usize {
    if process.credentials.euid == 0 {
        usize::MAX
    } else {
        process.limits.memory_lock()
    }
}

fn error(error: LockError) -> Errno {
    match error {
        LockError::Unmapped | LockError::Limit => ENOMEM,
        LockError::Populate(runtime::Error::Kernel(runtime::KernelError::BadAddress)) => ENOMEM,
        LockError::Populate(_) => EAGAIN,
    }
}
