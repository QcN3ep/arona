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

use super::clone::{Arguments, PARENT_SETTID, SETTLS, SIGHAND, THREAD, VM};
pub(super) const FS: usize = 0x200;
const FILES: usize = 0x400;
const SYSVSEM: usize = 0x40000;
pub(super) const CHILD_CLEARTID: usize = 0x200000;
pub(super) const DETACHED: usize = 0x400000;
pub(super) const CHILD_SETTID: usize = 0x1000000;

// REFERENCE: https://man7.org/linux/man-pages/man2/clone.2.html
pub(super) fn clone(
    process: &mut Process<'_>,
    index: usize,
    context: &Context,
    args: &Arguments,
) -> SyscallResult {
    let &Arguments {
        flags,
        stack,
        parent_tid,
        tls,
        child_tid,
        ..
    } = args;
    let required = VM | FS | FILES | SIGHAND | THREAD;
    let parent = super::child::CLONE_PARENT;
    if flags & parent != 0 && process.pid == 1 {
        return Err(EINVAL);
    }
    // CLONE_DETACHED is ignored by Linux and does not change join or exit handling.
    let supported = required
        | SYSVSEM
        | SETTLS
        | PARENT_SETTID
        | CHILD_CLEARTID
        | CHILD_SETTID
        | DETACHED
        | parent
        | 0xff;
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
    let scheduling = Rc::new(Cell::new(process.threads[index].scheduling.get()));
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
    process.namespace.register_thread(
        process.pid,
        tid,
        &cpu_ns,
        &signals,
        &scheduling,
        process
            .namespace
            .thread_name(process.pid, process.threads[index].tid)
            .expect("calling thread is registered"),
    );
    process.threads.push(Thread {
        restricted,
        tid,
        personality: process.threads[index].personality,
        no_new_privs: process.threads[index].no_new_privs,
        cpu_ns,
        perf_clock: RefCell::default(),
        scheduling,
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
