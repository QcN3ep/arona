// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Native retained trap output, spawn initialization, and completed termination scenarios.

use runtime::{
    Error, ObjectType, Rights,
    ipc::WaitMode,
    memory::Permissions,
    process::{self, SupervisedTask},
    thread::{self, SpawnWord, UserEntry},
};

pub fn run() {
    retained_output();
    initialized_spawn();
    interrupted_resume();
}

fn interrupted_resume() {
    let port = process::task()
        .trap_port(ObjectType::TrapPort.supported_rights())
        .unwrap();
    let child = SupervisedTask::new(process::task(), &port).unwrap();
    let mut frames = process::task()
        .allocate(3, Rights::READ_WRITE | Rights::MAP | Rights::EXECUTE)
        .unwrap();
    #[cfg(target_arch = "riscv64")]
    let branch = 0x0000_006fu32;
    #[cfg(target_arch = "loongarch64")]
    let branch = 0x5000_0000u32;
    frames.write(0, &branch.to_le_bytes()).unwrap();
    let text = child
        .map(&frames, 0, 1, None, Permissions::ReadExecute)
        .unwrap();
    let stack = child
        .map(&frames, 1, 2, None, Permissions::ReadWrite)
        .unwrap();
    let worker = child
        .create_thread(
            UserEntry {
                pc: text.start as u64,
                stack_pointer: stack.end as u64,
                thread_pointer: 0,
                argument: 0,
            },
            ObjectType::Thread.supported_rights(),
        )
        .unwrap();
    worker.start().unwrap();
    worker.interrupt().unwrap();
    let mut receiver = runtime::trap::Receiver::new(&port).unwrap();
    let mut interrupted = receiver.receive(WaitMode::Forever).unwrap();
    assert_eq!(interrupted.info.kind, runtime::trap::TrapInfo::INTERRUPTED);
    let mut state = interrupted.general_state().unwrap();
    state.pc = text.start + 4;
    state.floating = Some(runtime::register::ScalarFloat::default());
    let trap = receiver
        .resume_and_wait(
            &mut interrupted,
            &state,
            WaitMode::Until(thread::now_ns().unwrap() + 2_000_000_000),
        )
        .unwrap();
    assert_eq!(trap.info.kind, runtime::trap::TrapInfo::ILLEGAL_INSTRUCTION);
    assert_eq!(trap.state().unwrap(), state);
    drop(trap);
    assert_eq!(worker.wait(u64::MAX).unwrap(), usize::MAX);
}

fn retained_output() {
    use abi::{method::trap_port, trap::TrapFrame};
    let port = process::task()
        .trap_port(ObjectType::TrapPort.supported_rights())
        .unwrap();
    let output = process::task()
        .allocate(1, Rights::READ_WRITE | Rights::MAP)
        .unwrap();
    let mut mapping = process::task()
        .map(&output, 0, 1, None, Permissions::ReadWrite)
        .unwrap();
    let address = mapping.range().unwrap().start;
    // SAFETY: The mapped frame remains owned until explicit unbinding below.
    unsafe {
        invoke(
            port.borrow().raw(),
            trap_port::BUFFER,
            [address as u64, TrapFrame::SIZE as u64, 0, 0, 0],
        )
    }
    .unwrap();
    let other = port.try_clone(Rights::READ).unwrap();
    thread::spawn(move || {
        assert_eq!(
            // SAFETY: A different registrar is rejected before its nonexistent output is accessed.
            unsafe { invoke(other.borrow().raw(), trap_port::RECEIVE, [0; 5]) },
            Err(Error::Kernel(abi::Error::InvalidState))
        );
        assert_eq!(
            // SAFETY: Unbinding takes no local buffers; the registrar identity must remain unchanged.
            unsafe { invoke(other.borrow().raw(), trap_port::BUFFER, [0; 5]) },
            Err(Error::Kernel(abi::Error::InvalidState))
        );
    })
    .unwrap()
    .join()
    .unwrap();
    mapping.unmap().unwrap();
    let replacement = process::task()
        .allocate(1, Rights::READ_WRITE | Rights::MAP)
        .unwrap();
    let replacement_mapping = process::task()
        .map(&replacement, 0, 1, Some(address), Permissions::ReadWrite)
        .unwrap();
    let child = SupervisedTask::new(process::task(), &port).unwrap();
    let frames = process::task()
        .allocate(3, Rights::READ_WRITE | Rights::MAP | Rights::EXECUTE)
        .unwrap();
    let text = child
        .map(&frames, 0, 1, None, Permissions::ReadExecute)
        .unwrap();
    let stack = child
        .map(&frames, 1, 2, None, Permissions::ReadWrite)
        .unwrap();
    let worker = child
        .create_thread(
            UserEntry {
                pc: text.start as u64,
                stack_pointer: stack.end as u64,
                thread_pointer: 0,
                argument: 0,
            },
            ObjectType::Thread.supported_rights(),
        )
        .unwrap();
    worker.start().unwrap();
    // SAFETY: The retained allocation remains live; virtual replacement does not revoke its binding.
    let received = unsafe {
        invoke(
            port.borrow().raw(),
            trap_port::RECEIVE,
            [0, u64::MAX, 0, 0, 0],
        )
    }
    .unwrap();
    assert_eq!(received[0], TrapFrame::SIZE as u64);
    let mut bytes = [0; TrapFrame::SIZE];
    output.read(0, &mut bytes).unwrap();
    let frame = TrapFrame::decode(&bytes).unwrap();
    assert_eq!(frame.info.thread, worker.id().unwrap());
    assert_eq!(
        frame.info.kind,
        runtime::trap::TrapInfo::ILLEGAL_INSTRUCTION
    );
    replacement.read(0, &mut bytes).unwrap();
    assert_eq!(bytes, [0; TrapFrame::SIZE]);
    // SAFETY: Explicit unbinding releases the retained output before its storage is dropped.
    unsafe { invoke(port.borrow().raw(), trap_port::BUFFER, [0; 5]) }.unwrap();
    // SAFETY: The already delivered token is owned by this scenario and cancellation accesses no buffer.
    unsafe {
        invoke(
            port.borrow().raw(),
            trap_port::DROP,
            [frame.token, 0, 0, 0, 0],
        )
    }
    .unwrap();
    assert_eq!(worker.wait(u64::MAX).unwrap(), usize::MAX);
    drop(replacement_mapping);
    drop(runtime::trap::Receiver::new(&port).unwrap());
    assert_eq!(
        // SAFETY: Missing retained output is rejected without consuming an event.
        unsafe { invoke(port.borrow().raw(), trap_port::RECEIVE, [0; 5]) },
        Err(Error::Kernel(abi::Error::InvalidState))
    );
}

fn initialized_spawn() {
    let port = process::task()
        .trap_port(ObjectType::TrapPort.supported_rights())
        .unwrap();
    let child = SupervisedTask::new(process::task(), &port).unwrap();
    let frames = process::task()
        .allocate(3, Rights::READ_WRITE | Rights::MAP | Rights::EXECUTE)
        .unwrap();
    let text = child
        .map(&frames, 0, 1, None, Permissions::ReadExecute)
        .unwrap();
    let stack = child
        .map(&frames, 1, 2, None, Permissions::ReadWrite)
        .unwrap();
    let entry = UserEntry {
        pc: text.start as u64,
        stack_pointer: stack.end as u64,
        thread_pointer: 0,
        argument: 0,
    };
    let mut state = runtime::trap::UserState {
        pc: text.start,
        ..Default::default()
    };
    #[cfg(target_arch = "riscv64")]
    {
        state.registers[2] = stack.end;
    }
    #[cfg(target_arch = "loongarch64")]
    {
        state.registers[3] = stack.end;
    }
    let first = SpawnWord {
        task: child.task().borrow().raw(),
        address: stack.start as u64,
        value: 73,
        required: true,
    };
    let invalid = SpawnWord {
        address: 1,
        ..first
    };
    let rights = ObjectType::Thread.supported_rights();
    for words in [
        [first, invalid],
        [
            first,
            SpawnWord {
                task: process::task().borrow().raw(),
                ..first
            },
        ],
    ] {
        assert!(
            child
                .spawn_thread_initialized(entry, &state, 37, rights, &words)
                .is_err()
        );
        let mut actual = [0; 4];
        frames.read(4096, &mut actual).unwrap();
        assert_eq!(actual, [0; 4]);
        assert!(matches!(
            port.receive(WaitMode::Poll),
            Err(Error::Kernel(abi::Error::WouldBlock))
        ));
    }
    assert!(
        child
            .spawn_thread_initialized(entry, &state, 0, rights, &[first])
            .is_err()
    );
    let mut nonexecutable = state.clone();
    nonexecutable.pc = stack.start;
    assert!(
        child
            .spawn_thread_initialized(entry, &nonexecutable, 37, rights, &[first])
            .is_err()
    );
    let mut actual = [0; 4];
    frames.read(4096, &mut actual).unwrap();
    assert_eq!(actual, [0; 4]);
    let (worker, id) = child
        .spawn_thread_initialized(
            entry,
            &state,
            37,
            rights,
            &[
                first,
                SpawnWord {
                    required: false,
                    ..invalid
                },
            ],
        )
        .unwrap();
    let trap = port.receive(WaitMode::Forever).unwrap();
    assert_eq!(trap.info.thread, id);
    frames.read(4096, &mut actual).unwrap();
    assert_eq!(u32::from_le_bytes(actual), 73);
    for rights in [
        Rights::TERMINATE,
        Rights::TERMINATE | Rights::READ,
        Rights::TERMINATE | Rights::WAIT,
    ] {
        assert_eq!(
            worker.try_clone(rights).unwrap().terminate_with_snapshot(7),
            Err(Error::Kernel(abi::Error::Denied))
        );
        assert_eq!(worker.state().unwrap().0, thread::Lifecycle::Live);
    }
    assert_eq!(
        // SAFETY: The invalid output must be rejected before termination mutates the target.
        unsafe {
            invoke(
                worker.borrow().raw(),
                abi::method::thread::TERMINATE,
                [7, 1, 0, 0, 0],
            )
        },
        Err(Error::Kernel(abi::Error::BadAddress))
    );
    assert_eq!(worker.state().unwrap().0, thread::Lifecycle::Live);
    let final_snapshot = worker.terminate_with_snapshot(7).unwrap();
    assert_eq!(final_snapshot.lifecycle, thread::Lifecycle::Exited);
    assert_eq!(final_snapshot.status, 7);
    assert!(final_snapshot.cpu_ns > 0);
    assert_eq!(worker.snapshot().unwrap(), final_snapshot);
    assert_eq!(worker.terminate_with_snapshot(8).unwrap(), final_snapshot);
    drop(trap);
    let current = thread::current()
        .try_clone(Rights::READ_WAIT | Rights::TERMINATE)
        .unwrap();
    assert_eq!(
        current.terminate_with_snapshot(7),
        Err(Error::Kernel(abi::Error::InvalidState))
    );
    assert_eq!(current.state().unwrap().0, thread::Lifecycle::Live);
}

/// # Safety
///
/// Encoded buffers must remain valid and exclusively borrowed for each call;
/// retained bindings must remain owned until explicit unbinding.
unsafe fn invoke(handle: abi::Handle, mut method: u64, args: [u64; 5]) -> Result<[u64; 2], Error> {
    let mut first = args[0];
    let mut second = args[1];
    #[cfg(target_arch = "riscv64")]
    // SAFETY: The scenario retains encoded buffers and the native trap preserves other registers.
    unsafe {
        core::arch::asm!("ecall", in("a7") handle.raw(), inlateout("a0") method, inlateout("a1") first, inlateout("a2") second, in("a3") args[2], in("a4") args[3], in("a5") args[4], options(nostack));
    }
    #[cfg(target_arch = "loongarch64")]
    // SAFETY: The scenario retains encoded buffers and the native trap preserves other registers.
    unsafe {
        core::arch::asm!("syscall 0", in("$a7") handle.raw(), inlateout("$a0") method, inlateout("$a1") first, inlateout("$a2") second, in("$a3") args[2], in("$a4") args[3], in("$a5") args[4], options(nostack));
    }
    if method == 0 {
        Ok([first, second])
    } else {
        Err(Error::Kernel(abi::Error::from_raw(method).unwrap()))
    }
}
