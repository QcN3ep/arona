// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use core::sync::atomic::{AtomicBool, Ordering};
use kernel::{
    hardware::{
        execution::UserEntry,
        mmu::{PAGE_SIZE, PagePermissions},
    },
    ipc::{WaitItem, WaitManyError},
    memory::{
        self, FrameAccess, FrameOwner, FramePurpose, MappingOptions, ReferenceKind, VirtRange,
    },
    task::{Handle, HandleError, Object, Rights, Task, TaskError, TaskState},
    thread::{self, ThreadState},
    trap::port::{ForwardError, TrapPort},
};
use spin::{Mutex, Once};

static WAITING: Mutex<Option<(Task, Handle)>> = Mutex::new(None);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static CODE: Once<[u64; PAGE_SIZE / 8]> = Once::new();
static RETURN: Once<fn(&mut crate::register::UserState, [usize; 3])> = Once::new();

pub fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

pub fn run<P: crate::Platform>() {
    CODE.call_once(|| P::user_code().try_into().unwrap());
    RETURN.call_once(|| P::return_values);
    let manager = memory::manager();
    manager.reclaim_heap();
    let before = manager.stats();
    let heap = manager.heap_stats();
    ACTIVE.store(true, Ordering::Relaxed);
    crate::run_thread(scenario);
    ACTIVE.store(false, Ordering::Relaxed);
    manager.reclaim_heap();
    assert_eq!(manager.stats(), before);
    assert_eq!(manager.heap_stats(), heap);
}

fn scenario(_: usize) -> usize {
    let owner = Task::new().unwrap();
    let port = owner.create_trap_port().unwrap();
    let handle = owner
        .insert(
            Object::TrapPort(port.clone()),
            Rights::READ | Rights::WAIT | Rights::SET_STATE,
        )
        .unwrap();
    let child = owner.create_child().unwrap();
    child.bind_trap(&port).unwrap();
    assert_eq!(child.bind_trap(&port), Err(ForwardError::InvalidState));
    let (user, pc) = create_user(&child);
    user.start().unwrap();
    user.interrupt().unwrap();
    assert_eq!(user.state(), ThreadState::Blocked);
    let interrupted = port.try_receive().unwrap();
    assert_eq!(interrupted.info().kind, abi::trap::TrapInfo::INTERRUPTED);
    assert_eq!(
        interrupted.info().active_groups,
        abi::register::GENERAL_ACTIVE
    );
    assert_eq!(interrupted.frame().general.pc, pc as u64);
    let token = interrupted.commit();
    assert_eq!(port.reply(token, 0), Err(ForwardError::InvalidState));
    let mut initial = crate::register::read_trap(&port, token).unwrap();
    assert_eq!(initial.pc, pc);
    let floating = initial.floating.as_ref().unwrap();
    assert_eq!(floating.registers, [0; 32]);
    assert_eq!(floating.control, 0);
    assert_eq!(floating.conditions, [0; 8]);
    let stack = crate::register::state_entry(&initial).stack_pointer;
    // Resume GENERAL alone so the supervised program first acquires its zeroed FPU state lazily.
    initial.floating = None;
    crate::register::resume_trap(&port, token, &initial).unwrap();
    forward_syscalls(&owner, &child, &user, &port, handle);
    owner
        .wait_many(&[WaitItem {
            handle,
            condition_mask: 1,
        }])
        .unwrap();
    let fault = port.try_receive().unwrap();
    assert_eq!(fault.info().kind, abi::trap::TrapInfo::PAGE_FAULT);
    assert_eq!(fault.info().address, (stack - 8) as u64);
    let fault_token = fault.commit();
    assert_eq!(port.reply(fault_token, 0), Err(ForwardError::InvalidState));
    port.cancel(fault_token).unwrap();
    assert_eq!(port.cancel(fault_token), Err(ForwardError::InvalidState));
    assert_eq!(user.wait().unwrap(), usize::MAX);
    assert_eq!(child.state(), TaskState::Dead(usize::MAX));
    owner.close(handle).unwrap();
    drop(port);
    queue_readiness(&owner);
    close_ports(&owner);
    super::restricted::verify();
    0
}

fn create_user(child: &Task) -> (thread::Thread, usize) {
    let code = child.allocate_frames(1).unwrap();
    code.access(
        code.frames().next().unwrap(),
        ReferenceKind::Temporary,
        FrameAccess::Write,
    )
    .unwrap()
    .write(0, CODE.get().unwrap())
    .unwrap();
    let text = child
        .map(
            &code,
            0..1,
            MappingOptions::new(PagePermissions::ReadExecute),
        )
        .unwrap();
    let stack = memory::manager()
        .allocate(FrameOwner::User(1), FramePurpose::Stack, 2)
        .unwrap();
    stack
        .access(
            stack.frames().next().unwrap(),
            ReferenceKind::Temporary,
            FrameAccess::Write,
        )
        .unwrap()
        .write(0, &[2])
        .unwrap();
    let range = child
        .map(
            &stack,
            0..2,
            MappingOptions::new(PagePermissions::ReadWrite),
        )
        .unwrap();
    let user = child
        .create_thread(UserEntry {
            pc: text.start,
            stack_pointer: range.end,
            thread_pointer: range.start,
            argument: 73,
        })
        .unwrap();
    (user, text.start)
}

fn forward_syscalls(
    owner: &Task,
    child: &Task,
    user: &thread::Thread,
    port: &TrapPort,
    handle: Handle,
) {
    for remaining in [2, 1] {
        let ready = owner
            .wait_many(&[WaitItem {
                handle,
                condition_mask: 1,
            }])
            .unwrap();
        assert_eq!(ready.index, 0);
        assert_eq!(user.state(), ThreadState::Blocked);
        let items = [WaitItem {
            handle,
            condition_mask: 1,
        }];
        assert_eq!(owner.try_wait_many(&items).unwrap(), ready);
        assert_eq!(owner.try_wait_many(&items).unwrap(), ready);
        let delivery = port.try_receive().unwrap();
        assert_eq!(
            owner.try_wait_many(&items),
            Err(TaskError::Wait(WaitManyError::WouldBlock))
        );
        let info = delivery.info();
        assert_eq!(info.thread, user.id());
        assert_eq!(info.kind, abi::trap::TrapInfo::SYSCALL);
        assert_eq!(
            info.active_groups,
            abi::register::GENERAL_ACTIVE | abi::register::FLOAT_ACTIVE
        );
        drop(delivery);
        assert_eq!(owner.try_wait_many(&items).unwrap(), ready);
        let token = port.try_receive().unwrap().commit();
        let mut state = crate::register::read_trap(port, token).unwrap();
        let floating = state.floating.as_ref().unwrap();
        assert_eq!(floating.registers[0], 73);
        assert_eq!(floating.registers[31], 73);
        assert_ne!(floating.control, 0);
        let mut invalid = state.clone();
        invalid.pc = usize::MAX;
        assert!(crate::register::resume_trap(port, token, &invalid).is_err());
        assert_eq!(crate::register::read_trap(port, token).unwrap(), state);
        state.pc = info.successor as usize;
        RETURN.get().unwrap()(&mut state, [0, 73, remaining]);
        if remaining == 1 {
            let entry = crate::register::state_entry(&state);
            child
                .unmap(VirtRange {
                    start: entry.thread_pointer,
                    end: entry.stack_pointer,
                })
                .unwrap();
        } else {
            // Leave the resident scalar registers untouched across a GENERAL-only resume.
            state.floating = None;
        }
        crate::register::resume_trap(port, token, &state).unwrap();
        assert_eq!(
            crate::register::resume_trap(port, token, &state),
            Err(ForwardError::InvalidState)
        );
        thread::yield_now().unwrap();
    }
}

fn queue_readiness(owner: &Task) {
    let port = owner.create_trap_port().unwrap();
    let handle = owner
        .insert(Object::TrapPort(port.clone()), Rights::WAIT)
        .unwrap();
    let items = [WaitItem {
        handle,
        condition_mask: 1,
    }];
    let children = [owner.create_child().unwrap(), owner.create_child().unwrap()];
    let users = children.each_ref().map(|child| {
        child.bind_trap(&port).unwrap();
        let (user, _) = create_user(child);
        user.start().unwrap();
        user.interrupt().unwrap();
        user
    });
    assert_eq!(owner.try_wait_many(&items).unwrap().ready, 1);
    let first = port.try_receive().unwrap().commit();
    assert_eq!(owner.try_wait_many(&items).unwrap().ready, 1);
    let second = port.try_receive().unwrap();
    assert_eq!(
        owner.try_wait_many(&items),
        Err(TaskError::Wait(WaitManyError::WouldBlock))
    );
    drop(second);
    assert_eq!(owner.try_wait_many(&items).unwrap().ready, 1);
    let second = port.try_receive().unwrap().commit();
    assert_eq!(
        owner.try_wait_many(&items),
        Err(TaskError::Wait(WaitManyError::WouldBlock))
    );
    for child in &children {
        child.terminate(0);
    }
    port.cancel(first).unwrap();
    port.cancel(second).unwrap();
    for user in users {
        assert_eq!(user.wait().unwrap(), 0);
    }
    *WAITING.lock() = Some((owner.clone(), handle));
    let waiter = thread::Thread::new(
        |_| {
            let (owner, handle) = WAITING.lock().as_ref().unwrap().clone();
            assert_eq!(
                owner.wait_many(&[WaitItem {
                    handle,
                    condition_mask: 1
                }]),
                Err(TaskError::Wait(WaitManyError::Closed))
            );
            0
        },
        0,
    )
    .unwrap();
    waiter.start().unwrap();
    while waiter.state() == ThreadState::Ready {
        thread::yield_now().unwrap();
    }
    assert_eq!(waiter.state(), ThreadState::Blocked);
    owner.close(handle).unwrap();
    drop(port);
    assert_eq!(waiter.wait().unwrap(), 0);
    WAITING.lock().take();
    cancel_unexecuted_trap(owner);
}

fn cancel_unexecuted_trap(owner: &Task) {
    let port = owner.create_trap_port().unwrap();
    let child = owner.create_child().unwrap();
    child.bind_trap(&port).unwrap();
    let before_threads = thread::allocated_threads();
    let (user, _) = create_user(&child);
    user.start().unwrap();
    user.interrupt().unwrap();
    let token = port.try_receive().unwrap().commit();
    port.cancel(token).unwrap();
    assert_eq!(user.state(), ThreadState::Dead(usize::MAX));
    assert_eq!(child.state(), TaskState::Dead(usize::MAX));
    drop(user);
    assert_eq!(thread::allocated_threads(), before_threads);

    let child = owner.create_child().unwrap();
    child.bind_trap(&port).unwrap();
    let (user, _) = create_user(&child);
    user.start().unwrap();
    user.interrupt().unwrap();
    let token = port.try_receive().unwrap().commit();
    drop(user);
    child.terminate(0);
    assert_eq!(thread::allocated_threads(), before_threads);
    port.cancel(token).unwrap();
}

fn close_ports(owner: &Task) {
    for rights in [Rights::READ, Rights::WRITE] {
        let child = Task::new().unwrap();
        let port = owner.create_trap_port().unwrap();
        child.bind_trap(&port).unwrap();
        let result = owner.insert(Object::TrapPort(port), rights);
        if rights == Rights::READ {
            owner.close(result.unwrap()).unwrap();
        } else {
            assert_eq!(result, Err(TaskError::Handle(HandleError::InvalidArgument)));
        }
        assert_eq!(child.state(), TaskState::Dead(usize::MAX));
    }
    let mut other = owner.create_child().unwrap();
    let exclusive = owner.create_trap_port().unwrap();
    other.bind_trap(&exclusive).unwrap();
    drop(exclusive);
    assert_eq!(other.state(), TaskState::Dead(usize::MAX));
    let new_owner = Task::new().unwrap();
    let final_port = new_owner.create_trap_port().unwrap();
    other = Task::new().unwrap();
    let closed = other.create_trap_port().unwrap();
    drop(closed);
    other.bind_trap(&final_port).unwrap();
    drop(final_port);
    assert_eq!(other.state(), TaskState::Dead(usize::MAX));
    new_owner.terminate(0);
    let supervised = Task::new().unwrap();
    let inherited = owner.create_trap_port().unwrap();
    supervised.bind_trap(&inherited).unwrap();
    owner.terminate(0);
    assert_eq!(supervised.state(), TaskState::Dead(usize::MAX));
    assert!(matches!(inherited.try_receive(), Err(ForwardError::Closed)));
}
