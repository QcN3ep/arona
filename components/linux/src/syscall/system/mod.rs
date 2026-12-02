// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Clocks, entropy sources, and system information.

mod clock;
mod random;
mod syslog;
mod timer;
mod usage;

use super::{
    Operation, Outcome,
    abi::{self, EFAULT, Errno, SyscallResult},
    wait::Deadline,
};
use crate::{Services, elf::Machine, process::Process};
use alloc::vec::Vec;
use runtime::ipc::WaitItem;

pub(super) enum Pending {
    Sleep {
        deadline: Deadline,
        remaining: usize,
    },
    Random(random::Pending),
}

pub(super) fn dispatch<'a>(
    process: &mut Process<'a>,
    index: usize,
    services: &Services<'_>,
    number: usize,
    args: [usize; 6],
) -> Option<Outcome<'a>> {
    Some(match number {
        abi::UNAME => Outcome::Complete(uname(process, args[0])),
        abi::CLOCK_GETTIME
        | abi::CLOCK_GETRES
        | abi::GETTIMEOFDAY
        | abi::NANOSLEEP
        | abi::CLOCK_NANOSLEEP => clock::dispatch(process, services, number, args),
        abi::GETITIMER | abi::SETITIMER => {
            process.waits_dirty |= number == abi::SETITIMER;
            Outcome::Complete(timer::dispatch(process, number, args))
        }
        abi::GETRANDOM => random::start(process, services, args),
        abi::SYSINFO => Outcome::Complete(usage::sysinfo(process, services, args[0])),
        abi::TIMES => Outcome::Complete(usage::times(process, args[0])),
        abi::GETRUSAGE => Outcome::Complete(usage::getrusage(process, index, args[0], args[1])),
        abi::SYSLOG => return syslog::dispatch(process, services, args),
        _ => return None,
    })
}

fn outcome<'a>(pending: Result<Pending, Errno>) -> Outcome<'a> {
    match pending {
        Ok(pending) => Outcome::Pending(Operation::System(pending)),
        Err(error) => Outcome::Complete(Err(error)),
    }
}

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/linux/utsname.h?h=v6.12
fn uname(process: &Process<'_>, address: usize) -> SyscallResult {
    let mut bytes = [0; 6 * 65];
    let machine: &[u8] = match process.machine {
        Machine::Riscv64 => b"riscv64",
        Machine::LoongArch64 => b"loongarch64",
    };
    for (field, value) in bytes.as_chunks_mut::<65>().0.iter_mut().zip([
        b"Linux".as_slice(),
        b"arona",
        crate::KERNEL_RELEASE.as_bytes(),
        b"Arona",
        machine,
        b"(none)",
    ]) {
        field[..value.len()].copy_from_slice(value);
    }
    process
        .address_space
        .write(address, &bytes)
        .map_err(|_| EFAULT)?;
    Ok(0)
}

impl Pending {
    pub fn interrupt(&self, process: &Process<'_>) -> Option<SyscallResult> {
        match self {
            Self::Sleep {
                deadline,
                remaining,
            } => Some((|| {
                if *remaining != 0 {
                    super::wait::write_duration(
                        process,
                        *remaining,
                        deadline.remaining()?.unwrap(),
                    )?;
                }
                Err(abi::EINTR)
            })()),
            Self::Random(random) => random.interrupt(),
        }
    }

    pub fn deadline(&self) -> Option<u64> {
        match self {
            Self::Sleep { deadline, .. } => deadline.deadline(),
            Self::Random(_) => None,
        }
    }

    pub fn waits<'a>(&'a self, items: &mut Vec<WaitItem<'a>>) {
        match self {
            Self::Random(random) => {
                items.push(WaitItem::new(random.call(), runtime::ipc::READABLE));
            }
            Self::Sleep { deadline, .. } => deadline.waits(items),
        }
    }
    pub fn poll(
        &mut self,
        process: &Process<'_>,
        services: &Services<'_>,
    ) -> Option<SyscallResult> {
        match self {
            Self::Random(random) => random.poll(process, services),
            Self::Sleep { deadline, .. } => match deadline.expired() {
                Ok(true) => Some(Ok(0)),
                Ok(false) => None,
                Err(error) => Some(Err(error)),
            },
        }
    }
}
