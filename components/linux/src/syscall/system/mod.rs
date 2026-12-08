// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Clocks, entropy sources, and system information.

mod clock;
mod posix_timer;
mod random;
mod syslog;
mod timer;
mod usage;

use super::{
    Operation, Outcome,
    abi::{self, EFAULT, EINVAL, EPERM, Errno, SyscallResult},
};
use crate::{Services, elf::Machine, process::Process, uts::FIELD_SIZE};
use alloc::vec::Vec;
use runtime::ipc::WaitItem;

pub(super) enum Pending {
    Sleep(clock::Sleep),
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
        abi::SETHOSTNAME | abi::SETDOMAINNAME => Outcome::Complete(set_uts_name(
            process,
            args[0],
            args[1] as i32,
            number == abi::SETDOMAINNAME,
        )),
        abi::CLOCK_GETTIME
        | abi::CLOCK_GETRES
        | abi::GETTIMEOFDAY
        | abi::NANOSLEEP
        | abi::CLOCK_NANOSLEEP => clock::dispatch(process, index, services, number, args),
        abi::ADJTIMEX => Outcome::Complete(clock::adjtimex(process, services, args[0])),
        abi::GETITIMER | abi::SETITIMER => {
            process.waits_dirty |= number == abi::SETITIMER;
            Outcome::Complete(timer::dispatch(process, number, args))
        }
        abi::TIMER_CREATE
        | abi::TIMER_GETTIME
        | abi::TIMER_GETOVERRUN
        | abi::TIMER_SETTIME
        | abi::TIMER_DELETE => Outcome::Complete(posix_timer::dispatch(
            process, index, services, number, args,
        )),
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
    let mut bytes = [0; 6 * FIELD_SIZE];
    let machine: &[u8] = match process.machine {
        Machine::Riscv64 => b"riscv64",
        Machine::LoongArch64 => b"loongarch64",
    };
    let uts = process.uts.borrow();
    for (field, value) in bytes.as_chunks_mut::<FIELD_SIZE>().0.iter_mut().zip([
        b"Linux".as_slice(),
        &uts.hostname,
        crate::KERNEL_RELEASE.as_bytes(),
        b"Arona",
        machine,
        &uts.domainname,
    ]) {
        field[..value.len()].copy_from_slice(value);
    }
    process
        .address_space
        .write(address, &bytes)
        .map_err(|_| EFAULT)?;
    Ok(0)
}

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/sys.c?h=v6.12
fn set_uts_name(process: &Process<'_>, address: usize, length: i32, domain: bool) -> SyscallResult {
    if process.credentials.euid != 0 {
        return Err(EPERM);
    }
    let length = usize::try_from(length).map_err(|_| EINVAL)?;
    if length >= FIELD_SIZE {
        return Err(EINVAL);
    }
    let mut name = [0; FIELD_SIZE];
    if length != 0 {
        process
            .address_space
            .read(address, &mut name[..length])
            .map_err(|_| EFAULT)?;
    }
    let mut uts = process.uts.borrow_mut();
    if domain {
        uts.domainname = name;
    } else {
        uts.hostname = name;
    }
    Ok(0)
}

impl Pending {
    pub fn deadline(&self) -> Option<u64> {
        match self {
            Self::Sleep(sleep) => Some(sleep.deadline()),
            Self::Random(_) => None,
        }
    }

    pub fn interrupt(&self, process: &Process<'_>) -> Option<SyscallResult> {
        match self {
            Self::Sleep(sleep) => Some(sleep.interrupt(process)),
            Self::Random(random) => random.interrupt(),
        }
    }

    pub fn waits<'a>(&'a self, items: &mut Vec<WaitItem<'a>>) {
        match self {
            Self::Random(random) => {
                items.push(WaitItem::new(random.call(), runtime::ipc::READABLE));
            }
            Self::Sleep(_) => {}
        }
    }
    pub fn poll(
        &mut self,
        process: &Process<'_>,
        services: &Services<'_>,
    ) -> Option<SyscallResult> {
        match self {
            Self::Random(random) => random.poll(process, services),
            Self::Sleep(sleep) => sleep.poll(),
        }
    }
}
