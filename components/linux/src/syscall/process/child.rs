// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Process image copying, vfork sharing, and child process registration.

use super::thread::{CHILD_CLEARTID, CHILD_SETTID, DETACHED};
use crate::{
    fast_filter::FastFilter,
    process::{EnterMode, Process, Thread, Vfork},
    syscall::{
        Context, Outcome,
        abi::{EFAULT, EINVAL, ENOMEM, EOPNOTSUPP, Errno},
    },
};
use alloc::{boxed::Box, rc::Rc};
use core::cell::Cell;
use runtime::thread::UserEntry;

const VM: usize = 0x100;
const VFORK: usize = 0x4000;
const PARENT_SETTID: usize = 0x100000;
const SIGCHLD: usize = 17;

pub(super) fn fork<'a>(
    process: &mut Process<'a>,
    index: usize,
    context: &Context,
    args: [usize; 6],
) -> Outcome<'a> {
    match spawn(process, index, context, args) {
        Ok((_, Some(wait))) => Outcome::Vfork { wait },
        Ok((pid, None)) => Outcome::Complete(Ok(pid)),
        Err(error) => Outcome::Complete(Err(error)),
    }
}

// REFERENCE: https://man7.org/linux/man-pages/man2/vfork.2.html
/// Create a child process and return its identifier and, for vfork, its shared wait state.
fn spawn<'a>(
    process: &mut Process<'a>,
    index: usize,
    context: &Context,
    args: [usize; 6],
) -> Result<(usize, Option<Rc<Vfork>>), Errno> {
    let [flags, stack, parent_tid, _, child_tid] = super::thread::arguments(process.machine, args);
    let vfork = validate(flags)?;
    if stack != 0 && !stack.is_multiple_of(size_of::<usize>()) {
        // The entry stack must be word-aligned, as in the thread clone path.
        return Err(EINVAL);
    }
    let (group, session) = process.namespace.identity(process.pid)?;
    process.children.try_reserve(1).map_err(|_| ENOMEM)?;
    let pid = process.namespace.allocate().ok_or(ENOMEM)?;
    let address_space = if vfork {
        process.address_space.fork_shared(process.supervisor)
    } else {
        process.address_space.fork(process.supervisor)
    }
    .map_err(super::error)?;
    let mut state = context.state.clone();
    process.threads[index]
        .load_floating(&mut state, &context.info)
        .map_err(super::error)?;
    process
        .machine
        .complete(&mut state, context.info.successor as usize, Ok(0));
    if stack != 0 {
        // REFERENCE: https://man7.org/linux/man-pages/man2/clone.2.html
        // clone(2) starts the child on the caller-supplied stack top.
        process.machine.thread_state(&mut state, stack, None);
    }

    let restricted = address_space
        .create_restricted(entry(process.machine, &state))
        .map_err(super::error)?;
    let fast_filter = FastFilter::new(process.supervisor, &address_space).map_err(|_| ENOMEM)?;
    if flags & PARENT_SETTID != 0 {
        process
            .address_space
            .write(parent_tid, &(pid as u32).to_le_bytes())
            .map_err(|_| EFAULT)?;
    }
    // A child TID store may fail without failing process creation.
    // REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/sched/core.c?h=v6.12
    if flags & CHILD_SETTID != 0 {
        let _ = address_space.write(child_tid, &(pid as u32).to_le_bytes());
    }
    Ok(publish(
        process,
        index,
        address_space,
        fast_filter,
        restricted,
        state,
        [pid, group, session, flags, child_tid],
    ))
}

fn publish<'a>(
    process: &mut Process<'a>,
    index: usize,
    address_space: crate::memory::AddressSpace,
    fast_filter: FastFilter,
    restricted: runtime::Handle<runtime::Restricted>,
    state: runtime::trap::UserState,
    [pid, group, session, flags, child_tid]: [usize; 5],
) -> (usize, Option<Rc<Vfork>>) {
    let (policy, nice, priority) = (
        process.threads[index].policy,
        process.threads[index].nice,
        process.threads[index].priority,
    );
    let vfork = flags & VFORK != 0;
    let signals = Rc::new(core::cell::RefCell::new(process.signals.borrow().fork()));
    let thread_signals = Rc::new(core::cell::RefCell::new(
        crate::process::signal::ThreadSignals {
            mask: process.threads[index].signals.borrow().mask,
            altstack: process.threads[index].signals.borrow().altstack,
            ..Default::default()
        },
    ));
    let cpu_ns = Rc::new(Cell::new(0));
    process.namespace.register(
        pid,
        process.pid,
        group,
        session,
        &signals,
        &process.program,
        &process.argv,
        runtime::thread::now_ns().unwrap_or(0),
    );
    process
        .namespace
        .register_thread(pid, pid, &cpu_ns, &thread_signals);
    let waiting = vfork.then(|| Vfork::new(process.pid, pid, &process.namespace.woken));
    let mut child = Process {
        namespace: Rc::clone(&process.namespace),
        pid,
        signals,
        signal_return: process.signal_return,
        children: alloc::vec::Vec::new(),
        supervisor: process.supervisor,
        address_space,
        fast_filter,
        threads: alloc::vec![Thread {
            restricted,
            tid: pid,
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
            signals: thread_signals,
            held: None,
            next_enter: Some(EnterMode::Full(Box::new(state))),
            last_info: None,
            vfork: None,
            yielded: false,
            exited: false,
            exit_status: 0,
        }],
        restricted_pool: alloc::vec::Vec::new(),
        has_exited_threads: false,
        waits_dirty: true,
        files: process.files.fork(),
        terminal: Rc::clone(&process.terminal),
        cwd: process.cwd.clone(),
        group_status: None,
        program: process.program.clone(),
        argv: process.argv.clone(),
        max_rss: 0,
        machine: process.machine,
        vfork: waiting.clone(),
        umask: process.umask,
        credentials: process.credentials.clone(),
        limits: process.limits,
        cpu_limited: false,
        shm: Rc::clone(&process.shm),
        executables: Rc::clone(&process.executables),
        vdso: Rc::clone(&process.vdso),
        stat_cache: Rc::clone(&process.stat_cache),
        loopback: Rc::clone(&process.loopback),
        attaches: {
            // A plain fork gives the child its own attachment record, which Linux
            // counts in `nattch`. A vfork child shares the address space, so it
            // inherits the mapping without another count.
            let counted = waiting.is_none();
            let now = runtime::thread::now_ns().unwrap_or(0);
            process
                .attaches
                .iter()
                .map(|(address, attach)| {
                    if counted {
                        process.shm.borrow_mut().attach(attach.id, pid, now);
                    }
                    (
                        *address,
                        crate::shm::Attach {
                            id: attach.id,
                            mapped_length: attach.mapped_length,
                            counted,
                        },
                    )
                })
                .collect()
        },
        membarrier: process.membarrier,
        mount: process.mount,
        cpu_ns: 0,
        timers: crate::process::timer::Timers::default(),
        status: crate::ExitStatus { code: 0, signal: 0 },
    };
    child.refresh_record();
    process.children.push(child);
    (pid, waiting)
}

/// Check the fork flags and report whether they request vfork.
fn validate(flags: usize) -> Result<bool, Errno> {
    let requested = flags & (VM | VFORK);
    let vfork = requested == VM | VFORK;
    if requested != 0 && !vfork {
        // A shared address space without vfork needs its own clone semantics.
        return Err(EOPNOTSUPP);
    }
    let supported = PARENT_SETTID
        | CHILD_SETTID
        | CHILD_CLEARTID
        | DETACHED
        | 0xff
        | if vfork { VM | VFORK } else { 0 };
    if flags & !supported != 0 || !matches!(flags & 255, 0 | SIGCHLD) {
        // TODO: Support the remaining clone flags.
        return Err(EOPNOTSUPP);
    }
    Ok(vfork)
}

fn entry(machine: crate::elf::Machine, state: &runtime::trap::UserState) -> UserEntry {
    UserEntry {
        pc: state.pc as u64,
        stack_pointer: machine.stack_pointer(state) as u64,
        thread_pointer: machine.thread_pointer(state) as u64,
        argument: 0,
    }
}
