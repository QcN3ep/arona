// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

mod child;
mod clone;
pub(super) mod exec;
pub(super) mod futex;
mod identity;
mod membarrier;
pub(super) mod pidfd;
mod rlimit;
mod scheduler;
mod thread;
pub(super) mod wait;

use super::{
    Context, Outcome,
    abi::{self, EFAULT, EINVAL, EIO, ENOMEM, ESRCH, Errno, SyscallResult},
};

pub(super) fn dispatch<'a>(
    process: &mut Process<'a>,
    index: usize,
    context: &Context,
    number: usize,
    args: [usize; 6],
    services: &crate::Services<'_>,
) -> Option<Outcome<'a>> {
    if matches!(number, abi::CLONE | abi::CLONE3) {
        return Some(clone::start(process, index, context, number, args));
    }
    if number == abi::FUTEX {
        return Some(futex::start(process, index, services, args));
    }
    if number == abi::FUTEX_WAITV {
        return Some(match futex::wait_vector(process, services, args) {
            Ok(pending) => Outcome::Pending(super::Operation::Futex(pending)),
            Err(error) => Outcome::Complete(Err(error)),
        });
    }
    if matches!(number, abi::WAIT4 | abi::WAITID) {
        return Some(wait::start(process, number, args));
    }
    if number == abi::PRLIMIT64 {
        return Some(rlimit::start(process, args));
    }
    let result = match number {
        // REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/arch/riscv/kernel/Makefile.syscalls?h=v6.12
        abi::GETRLIMIT if process.machine == crate::elf::Machine::Riscv64 => {
            rlimit::get(process, args[0] as u32, args[1])
        }
        abi::SETRLIMIT if process.machine == crate::elf::Machine::Riscv64 => {
            rlimit::set(process, args[0] as u32, args[1])
        }
        abi::GETPID => Ok(process.pid),
        abi::GETPPID => Ok(process.namespace.parent(process.pid)),
        abi::GETTID => Ok(process.threads[index].tid),
        abi::PERSONALITY => personality(process, index, args[0] as u32),
        abi::PRCTL => prctl(process, index, args),
        abi::SET_TID_ADDRESS => {
            process.threads[index].clear_tid = args[0];
            Ok(process.threads[index].tid)
        }
        abi::SET_ROBUST_LIST => set_robust_list(process, index, args),
        abi::GET_ROBUST_LIST => get_robust_list(process, index, args),
        abi::SCHED_YIELD => {
            process.threads[index].yielded = true;
            Ok(0)
        }
        abi::SCHED_SETPARAM
        | abi::SCHED_SETSCHEDULER
        | abi::SCHED_GETSCHEDULER
        | abi::SCHED_GETPARAM
        | abi::SCHED_SETAFFINITY
        | abi::SCHED_GET_PRIORITY_MAX
        | abi::SCHED_GET_PRIORITY_MIN
        | abi::SCHED_RR_GET_INTERVAL
        | abi::SCHED_GETAFFINITY
        | abi::SETPRIORITY
        | abi::GETPRIORITY => scheduler::dispatch(process, index, number, args),
        abi::PIDFD_OPEN => pidfd::open(process, args[0], args[1]),
        abi::PIDFD_SEND_SIGNAL => pidfd::send_signal(process, index, args),
        abi::MEMBARRIER => membarrier::dispatch(process, args),
        _ => identity::dispatch(process, number, args)?,
    };
    Some(Outcome::Complete(result))
}

pub(super) const STICKY_TIMEOUTS: u32 = 0x0400_0000;

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/exec_domain.c?h=v6.12
fn personality(process: &mut Process<'_>, index: usize, requested: u32) -> SyscallResult {
    let current = &mut process.threads[index].personality;
    let previous = *current;
    if requested != u32::MAX {
        // Both guest architectures use PER_LINUX. STICKY_TIMEOUTS is a supported flag.
        if requested & !STICKY_TIMEOUTS != 0 {
            return Err(EINVAL);
        }
        *current = requested;
    }
    Ok(previous as usize)
}

fn prctl(
    process: &mut Process<'_>,
    index: usize,
    [option, mut address, arg3, arg4, arg5, _]: [usize; 6],
) -> SyscallResult {
    use crate::{elf::PAGE_SIZE, process::namespace::TASK_COMM_LEN};

    // REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/sys.c?h=v6.12
    const PR_SET_NAME: i32 = 15;
    const PR_GET_NAME: i32 = 16;
    const PR_SET_NO_NEW_PRIVS: i32 = 38;
    const PR_GET_NO_NEW_PRIVS: i32 = 39;
    let tid = process.threads[index].tid;
    match option as i32 {
        PR_SET_NAME => {
            let mut name = [0; TASK_COMM_LEN];
            let mut used = 0;
            while used < TASK_COMM_LEN - 1 {
                let length = (TASK_COMM_LEN - 1 - used).min(PAGE_SIZE - address % PAGE_SIZE);
                let bytes = &mut name[used..used + length];
                process
                    .address_space
                    .read(address, bytes)
                    .map_err(|_| EFAULT)?;
                if let Some(end) = bytes.iter().position(|byte| *byte == 0) {
                    bytes[end..].fill(0);
                    break;
                }
                used += length;
                address = address.checked_add(length).ok_or(EFAULT)?;
            }
            process
                .namespace
                .set_thread_name(process.pid, tid, name)
                .ok_or(ESRCH)?;
        }
        PR_GET_NAME => {
            let name = process
                .namespace
                .thread_name(process.pid, tid)
                .ok_or(ESRCH)?;
            process
                .address_space
                .write(address, &name)
                .map_err(|_| EFAULT)?;
        }
        PR_SET_NO_NEW_PRIVS if [address, arg3, arg4, arg5] == [1, 0, 0, 0] => {
            process.threads[index].no_new_privs = true;
        }
        PR_GET_NO_NEW_PRIVS if [address, arg3, arg4, arg5] == [0, 0, 0, 0] => {
            return Ok(usize::from(process.threads[index].no_new_privs));
        }
        _ => return Err(EINVAL),
    }
    Ok(0)
}

/// Register the calling thread's `struct robust_list_head`.
fn set_robust_list(process: &mut Process<'_>, index: usize, args: [usize; 6]) -> SyscallResult {
    let [head, length, ..] = args;
    if length != ROBUST_LIST_HEAD_SIZE {
        return Err(EINVAL);
    }
    if head != 0 {
        let mut header = [0; ROBUST_LIST_HEAD_SIZE];
        process
            .address_space
            .read(head, &mut header)
            .map_err(|_| EFAULT)?;
    }
    process.threads[index].robust_list = head;
    Ok(0)
}

/// Report a thread's robust list head and length.
fn get_robust_list(process: &Process<'_>, index: usize, args: [usize; 6]) -> SyscallResult {
    let [pid, head_ptr, length_ptr, ..] = args;
    let pid = pid as i32;
    let thread = if pid == 0 {
        &process.threads[index]
    } else if pid > 0 {
        process
            .threads
            .iter()
            .find(|thread| thread.tid == pid as usize)
            .ok_or(ESRCH)?
    } else {
        return Err(ESRCH);
    };
    process
        .address_space
        .write(length_ptr, &(ROBUST_LIST_HEAD_SIZE as u64).to_le_bytes())
        .map_err(|_| EFAULT)?;
    process
        .address_space
        .write(head_ptr, &(thread.robust_list as u64).to_le_bytes())
        .map_err(|_| EFAULT)?;
    Ok(0)
}

fn error(error: runtime::Error) -> Errno {
    match error {
        runtime::Error::Kernel(runtime::KernelError::NoMemory) => ENOMEM,
        _ => EIO,
    }
}
use crate::{
    Error, ExitStatus,
    process::{Process, futex::ROBUST_LIST_HEAD_SIZE},
};

pub(super) fn exit<'a>(
    process: &mut Process<'a>,
    index: usize,
    code: usize,
) -> Result<Outcome<'a>, Error> {
    process.terminate_thread(
        index,
        ExitStatus {
            code: code as u8,
            signal: 0,
        }
        .encode(),
    )?;
    Ok(Outcome::Terminated)
}

pub(super) fn exit_group<'a>(process: &mut Process<'a>, code: usize) -> Result<Outcome<'a>, Error> {
    let status = ExitStatus {
        code: code as u8,
        signal: 0,
    }
    .encode();
    process.terminate_threads(status)?;
    process.group_status = Some(ExitStatus::decode(status));
    Ok(Outcome::Terminated)
}
