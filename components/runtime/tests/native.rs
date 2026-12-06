// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Native completed thread termination scenarios.

use runtime::{
    Error, ObjectType, Rights,
    memory::Permissions,
    process::{self, SupervisedTask},
    thread::{self, UserEntry},
};

pub fn run() {
    terminate_with_snapshot();
}

fn terminate_with_snapshot() {
    let child = SupervisedTask::new_restricted(process::task()).unwrap();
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
    while worker.snapshot().unwrap().cpu_ns == 0 {
        thread::yield_now().unwrap();
    }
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
/// Encoded buffers must remain valid and exclusively borrowed for each call.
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
