// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Process image copying, vfork sharing, and child process registration.

use super::thread::{CHILD_CLEARTID, CHILD_SETTID, DETACHED};
use crate::{
    process::{Process, Thread, Vfork},
    syscall::{
        Context, Outcome,
        abi::{EFAULT, EINVAL, ENOMEM, EOPNOTSUPP, Errno},
    },
};
use alloc::rc::Rc;
use runtime::{Rights, thread::UserEntry};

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
    if stack != 0 && !stack.is_multiple_of(core::mem::size_of::<usize>()) {
        // The entry stack must be word-aligned, as in the thread clone path.
        return Err(EINVAL);
    }
    let (group, session) = process.namespace.identity(process.pid)?;
    process.children.try_reserve(1).map_err(|_| ENOMEM)?;
    let pid = process.namespace.allocate().ok_or(ENOMEM)?;
    let address_space = if vfork {
        process
            .address_space
            .fork_shared(process.supervisor, &process.port)
    } else {
        process
            .address_space
            .fork(process.supervisor, &process.port)
    }
    .map_err(super::error)?;
    let mut state = context.state.clone();
    context
        .trap
        .load_floating(&mut state)
        .map_err(super::error)?;
    process
        .machine
        .complete(&mut state, context.trap.info.successor as usize, Ok(0));
    if stack != 0 {
        // REFERENCE: https://man7.org/linux/man-pages/man2/clone.2.html
        // clone(2) starts the child on the caller-supplied stack top.
        process.machine.thread_state(&mut state, stack, None);
    }

    let (native, native_id) = start(
        process,
        index,
        &address_space,
        &state,
        pid,
        [
            (flags & PARENT_SETTID != 0).then_some(parent_tid),
            (flags & CHILD_SETTID != 0).then_some(child_tid),
        ],
    )?;
    Ok(publish(
        process,
        index,
        address_space,
        (native, native_id),
        [pid, group, session, flags, child_tid],
    ))
}

fn publish<'a>(
    process: &mut Process<'a>,
    index: usize,
    address_space: crate::memory::AddressSpace,
    (native, native_id): (runtime::Handle<runtime::Thread>, u64),
    [pid, group, session, flags, child_tid]: [usize; 5],
) -> (usize, Option<Rc<Vfork>>) {
    let (policy, nice, priority) = (
        process.threads[index].policy,
        process.threads[index].nice,
        process.threads[index].priority,
    );
    let vfork = flags & VFORK != 0;
    let native = Rc::new(native);
    let signals = Rc::new(core::cell::RefCell::new(process.signals.borrow().fork()));
    let thread_signals = Rc::new(core::cell::RefCell::new(
        crate::process::signal::ThreadSignals {
            mask: process.threads[index].signals.borrow().mask,
            altstack: process.threads[index].signals.borrow().altstack,
            ..Default::default()
        },
    ));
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
        .register_thread(pid, pid, native_id, 0, &native, &thread_signals);
    let waiting = vfork.then(|| Vfork::new(process.pid, pid, &process.namespace.woken));
    let mut child = Process {
        namespace: Rc::clone(&process.namespace),
        pid,
        signals,
        signal_return: process.signal_return,
        children: alloc::vec::Vec::new(),
        port: Rc::clone(&process.port),
        supervisor: process.supervisor,
        address_space,
        threads: alloc::vec![Thread {
            native,
            native_id,
            tid: pid,
            policy,
            nice,
            priority,
            clear_tid: if flags & CHILD_CLEARTID != 0 {
                child_tid
            } else {
                0
            },
            robust_list: 0,
            pending: None,
            signals: thread_signals,
            held: None,
            vfork: None,
            interrupt_requested: false,
            exited: false,
            final_snapshot: None,
        }],
        deferred_resume: None,
        allow_deferred_resume: false,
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

fn start(
    process: &Process<'_>,
    index: usize,
    child: &crate::memory::AddressSpace,
    state: &runtime::trap::UserState,
    pid: usize,
    [parent_tid, child_tid]: [Option<usize>; 2],
) -> Result<(runtime::Handle<runtime::Thread>, u64), Errno> {
    let child_previous = child_tid.and_then(|address| {
        let mut bytes = [0; 4];
        child
            .read(address, &mut bytes)
            .ok()
            .map(|()| (address, bytes))
    });
    let parent_previous = parent_tid
        .map(|address| {
            let mut bytes = [0; 4];
            process
                .address_space
                .read(address, &mut bytes)
                .map_err(|_| EFAULT)?;
            Ok((address, bytes))
        })
        .transpose()?;
    let mut words = arrayvec::ArrayVec::<_, 2>::new();
    if let Some(address) = parent_tid
        && let Some(word) = process
            .address_space
            .spawn_word(address, pid as u32, true)
            .map_err(|_| EFAULT)?
    {
        words.push(word);
    }
    // A child TID store may fail without failing process creation.
    // REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/sched/core.c?h=v6.12
    if let Some(address) = child_tid
        && let Some(word) = child
            .spawn_word(address, pid as u32, false)
            .map_err(super::error)?
    {
        words.push(word);
    }
    child
        .spawn_thread(
            entry(process.machine, state),
            state,
            process.threads[index].scheduling(),
            Rights::READ_WAIT | Rights::SET_STATE | Rights::TERMINATE | Rights::INTERRUPT,
            &words,
        )
        .and_then(|(native, id)| {
            if let Err(error) = process.namespace.watch_thread(id, &native) {
                native.terminate_with_snapshot(0)?;
                if let Some((address, bytes)) = child_previous {
                    let _ = child.write(address, &bytes);
                }
                if let Some((address, bytes)) = parent_previous {
                    let _ = process.address_space.write(address, &bytes);
                }
                return Err(error);
            }
            Ok((native, id))
        })
        .map_err(super::error)
}
