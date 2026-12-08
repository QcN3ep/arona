// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Process image copying, vfork sharing, and child process registration.

use super::{
    clone::{Arguments, CLEAR_SIGHAND, PARENT_SETTID, PIDFD, SETTLS, VM},
    thread::{CHILD_CLEARTID, CHILD_SETTID, DETACHED},
};
use crate::{
    fast_filter::FastFilter,
    process::{EnterMode, Process, Thread, Vfork, pidfd::Pidfd},
    syscall::{
        Context, Outcome,
        abi::{EFAULT, EINVAL, EMFILE, ENOMEM, EOPNOTSUPP, Errno},
    },
};
use alloc::{boxed::Box, rc::Rc};
use core::cell::Cell;
use runtime::thread::UserEntry;

const VFORK: usize = 0x4000;
pub(super) const CLONE_PARENT: usize = 0x8000;

pub(super) fn fork<'a>(
    process: &mut Process<'a>,
    index: usize,
    context: &Context,
    args: &Arguments,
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
    args: &Arguments,
) -> Result<(usize, Option<Rc<Vfork>>), Errno> {
    let &Arguments {
        flags,
        stack,
        parent_tid,
        child_tid,
        tls,
        ..
    } = args;
    if args.exit_signal > 64 || flags & (PIDFD | DETACHED) == PIDFD | DETACHED {
        return Err(EINVAL);
    }
    if flags & CLONE_PARENT != 0 && process.pid == 1 {
        return Err(EINVAL);
    }
    let vfork = validate(flags)?;
    let parent = if flags & CLONE_PARENT != 0 {
        process.namespace.parent_and_exit_signal(process.pid)
    } else {
        (process.pid, args.exit_signal)
    };
    if stack != 0 && !stack.is_multiple_of(size_of::<usize>()) {
        // The entry stack must be word-aligned, as in the thread clone path.
        return Err(EINVAL);
    }
    let (group, session) = process.namespace.identity(process.pid)?;
    process.children.try_reserve(1).map_err(|_| ENOMEM)?;
    let pid = process.namespace.allocate().ok_or(ENOMEM)?;
    let pidfd = if flags & PIDFD != 0 {
        let fd = process.files.available(0).ok_or(EMFILE)?;
        let target = Rc::new(Pidfd::new(process.supervisor, pid, false).map_err(super::error)?);
        Some((fd, target))
    } else {
        None
    };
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
    if stack != 0 || flags & SETTLS != 0 {
        // REFERENCE: https://man7.org/linux/man-pages/man2/clone.2.html
        // clone(2) starts the child on the caller-supplied stack top.
        let stack = if stack == 0 {
            process.machine.stack_pointer(&state)
        } else {
            stack
        };
        process
            .machine
            .thread_state(&mut state, stack, (flags & SETTLS != 0).then_some(tls));
    }

    let restricted = address_space
        .create_restricted(entry(process.machine, &state))
        .map_err(super::error)?;
    let fast_filter = FastFilter::new(process.supervisor, &address_space).map_err(|_| ENOMEM)?;
    if let Some((fd, _)) = &pidfd {
        process
            .address_space
            .write(args.pidfd, &(*fd as u32).to_le_bytes())
            .map_err(|_| EFAULT)?;
    }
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
    let result = publish(
        process,
        index,
        address_space,
        fast_filter,
        restricted,
        state,
        parent,
        [pid, group, session, flags, child_tid],
    );
    if let Some((fd, target)) = pidfd {
        process
            .namespace
            .processes
            .borrow_mut()
            .get_mut(&pid)
            .unwrap()
            .pidfd = Some(Rc::clone(&target));
        // Publish into the parent after copying the file table into the child.
        process
            .files
            .replace(fd, super::pidfd::descriptor(target, 0));
    }
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
fn publish<'a>(
    process: &mut Process<'a>,
    index: usize,
    address_space: crate::memory::AddressSpace,
    fast_filter: FastFilter,
    restricted: runtime::Handle<runtime::Restricted>,
    state: runtime::trap::UserState,
    parent: (usize, u8),
    [pid, group, session, flags, child_tid]: [usize; 5],
) -> (usize, Option<Rc<Vfork>>) {
    let scheduling = Rc::new(Cell::new(process.threads[index].scheduling.get()));
    let vfork = flags & VFORK != 0;
    let mut signals = process.signals.borrow().fork();
    if flags & CLEAR_SIGHAND != 0 {
        signals.exec();
    }
    let signals = Rc::new(core::cell::RefCell::new(signals));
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
        parent,
        group,
        session,
        &signals,
        &process.program,
        &process.argv,
        runtime::thread::now_ns().unwrap_or(0),
    );
    process.namespace.register_thread(
        pid,
        pid,
        &cpu_ns,
        &thread_signals,
        &scheduling,
        process
            .namespace
            .thread_name(process.pid, process.threads[index].tid)
            .expect("calling thread is registered"),
    );
    let waiting = vfork.then(|| Vfork::new(process.pid, pid, &process.namespace.woken));
    let attaches = process
        .attaches
        .iter()
        .filter_map(|(address, attach)| {
            let end = address.saturating_add(attach.mapped_length);
            if !address_space.has_system_v(*address..end, attach.id) {
                return None;
            }
            // A vfork child shares the parent's existing attachment count.
            let counted = !vfork;
            if counted {
                process.shm.borrow_mut().attach(attach.id, pid);
            }
            Some((*address, crate::shm::Attach { counted, ..*attach }))
        })
        .collect();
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
            personality: process.threads[index].personality,
            no_new_privs: process.threads[index].no_new_privs,
            cpu_ns,
            perf_clock: core::cell::RefCell::default(),
            scheduling,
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
        loops: Rc::clone(&process.loops),
        uts: Rc::clone(&process.uts),
        attaches,
        membarrier: process.membarrier,
        mount: process.mount,
        cpu_ns: 0,
        timers: crate::process::timer::Timers::default(),
        status: crate::ExitStatus { code: 0, signal: 0 },
    };
    if let Some(record) = child.namespace.processes.borrow_mut().get_mut(&pid) {
        record.proc_fds = Rc::downgrade(&child.files.proc_fds);
    }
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
        | CLONE_PARENT
        | CLEAR_SIGHAND
        | PIDFD
        | SETTLS
        | if vfork { VM | VFORK } else { 0 };
    if flags & !supported != 0 {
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
