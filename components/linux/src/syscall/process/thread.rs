// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux thread creation and thread identifiers.

use crate::{
    process::{EnterMode, Process, Thread},
    syscall::{
        Context,
        abi::{EFAULT, EINVAL, ENOMEM, EOPNOTSUPP, SyscallResult},
    },
};
use alloc::{boxed::Box, rc::Rc};
use core::cell::{Cell, RefCell};
use runtime::thread::UserEntry;

const VM: usize = 0x100;
const FS: usize = 0x200;
const FILES: usize = 0x400;
const SIGHAND: usize = 0x800;
const THREAD: usize = 0x10000;
const SYSVSEM: usize = 0x40000;
const SETTLS: usize = 0x80000;
const PARENT_SETTID: usize = 0x100000;
pub(super) const CHILD_CLEARTID: usize = 0x200000;
pub(super) const DETACHED: usize = 0x400000;
pub(super) const CHILD_SETTID: usize = 0x1000000;

// REFERENCE: https://man7.org/linux/man-pages/man2/clone.2.html
pub(super) fn clone(
    process: &mut Process<'_>,
    index: usize,
    context: &Context,
    args: [usize; 6],
) -> SyscallResult {
    let [flags, stack, parent_tid, tls, child_tid] = arguments(process.machine, args);
    let required = VM | FS | FILES | SIGHAND | THREAD;
    // CLONE_DETACHED is ignored by Linux and does not change join or exit handling.
    let supported =
        required | SYSVSEM | SETTLS | PARENT_SETTID | CHILD_CLEARTID | CHILD_SETTID | DETACHED;
    if flags & required != required || flags & !supported != 0 {
        return Err(EOPNOTSUPP);
    }
    // REFERENCE: https://git.musl-libc.org/cgit/musl/tree/src/thread/pthread_create.c?h=v1.2.2#n289
    // musl 1.2.x aligns the initial thread stack to `sizeof(uintptr_t)` rather than 16 bytes.
    if stack == 0 || !stack.is_multiple_of(size_of::<usize>()) {
        return Err(EINVAL);
    }
    process.threads.try_reserve(1).map_err(|_| ENOMEM)?;
    let tid = process.namespace.allocate().ok_or(ENOMEM)?;
    let mut state = context.state.clone();
    process.threads[index]
        .load_floating(&mut state, &context.info)
        .map_err(super::error)?;
    process
        .machine
        .complete(&mut state, context.info.successor as usize, Ok(0));
    process
        .machine
        .thread_state(&mut state, stack, (flags & SETTLS != 0).then_some(tls));
    let entry = UserEntry {
        pc: state.pc as u64,
        stack_pointer: stack as u64,
        thread_pointer: process.machine.thread_pointer(&state) as u64,
        argument: 0,
    };
    let (policy, nice, priority) = (
        process.threads[index].policy,
        process.threads[index].nice,
        process.threads[index].priority,
    );
    let restricted = match process.restricted_pool.pop() {
        Some(restricted) => restricted,
        None => process
            .address_space
            .create_restricted(entry)
            .map_err(super::error)?,
    };
    let mut previous = arrayvec::ArrayVec::<(usize, [u8; 4]), 2>::new();
    for address in [
        (flags & PARENT_SETTID != 0).then_some(parent_tid),
        (flags & CHILD_SETTID != 0).then_some(child_tid),
    ]
    .into_iter()
    .flatten()
    {
        let mut old = [0; 4];
        if process.address_space.read(address, &mut old).is_err()
            || process
                .address_space
                .write(address, &(tid as u32).to_le_bytes())
                .is_err()
        {
            for (addr, bytes) in previous.iter().rev() {
                let _ = process.address_space.write(*addr, bytes);
            }
            return Err(EFAULT);
        }
        previous.push((address, old));
    }
    let cpu_ns = Rc::new(Cell::new(0));
    let signals = Rc::new(RefCell::new(crate::process::signal::ThreadSignals {
        mask: process.threads[index].signals.borrow().mask,
        ..Default::default()
    }));
    process
        .namespace
        .register_thread(process.pid, tid, &cpu_ns, &signals);
    process.threads.push(Thread {
        restricted,
        tid,
        policy,
        nice,
        priority,
        cpu_ns,
        clear_tid: if flags & CHILD_CLEARTID != 0 {
            child_tid
        } else {
            0
        },
        robust_list: 0,
        pending: None,
        signals,
        held: None,
        next_enter: Some(EnterMode::Full(Box::new(state))),
        last_info: None,
        vfork: None,
        yielded: false,
        exited: false,
        exit_status: 0,
    });
    process.refresh_record();
    Ok(tid)
}

pub(super) fn arguments(machine: crate::elf::Machine, args: [usize; 6]) -> [usize; 5] {
    // REFERENCE: https://git.musl-libc.org/cgit/musl/tree/src/thread/loongarch64/clone.s
    let [flags, stack, parent_tid, fourth, fifth, _] = args;
    let (tls, child_tid) = match machine {
        crate::elf::Machine::Riscv64 => (fourth, fifth),
        crate::elf::Machine::LoongArch64 => (fifth, fourth),
    };
    [flags, stack, parent_tid, tls, child_tid]
}
