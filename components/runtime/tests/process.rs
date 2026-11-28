// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use runtime::{
    Error, FrameAllocation, Handle, ObjectType, Rights,
    ipc::{Message, ReceivedMessage, WaitMode},
    memory::{HUGE_PAGE_SIZE, Permissions},
    process::{self, ChildTask},
    thread,
};

#[path = "../../../kernel/tests/syscall/mod.rs"]
mod syscall;

const PAGE_SIZE: usize = 4096;
const STACK_SIZE: usize = 64 * 1024;

pub fn run(mut startup: ReceivedMessage) {
    let image = startup
        .take_handle(0)
        .unwrap()
        .downcast::<FrameAllocation>()
        .unwrap();
    let system = startup
        .take_handle(0)
        .unwrap()
        .downcast::<runtime::SystemInfo>()
        .unwrap();
    let entropy = startup
        .take_handle(0)
        .unwrap()
        .downcast::<runtime::Entropy>()
        .unwrap();
    let sample = system.runnable_integral().unwrap();
    assert!(sample.runnable_count > 0);
    assert!(sample.integral > 0);
    let next = system.runnable_integral().unwrap();
    assert!(next.sample_ns >= sample.sample_ns);
    assert!(next.integral >= sample.integral);
    let (total, free) = system.memory_stats().unwrap();
    assert!(total > free && free > 0);
    assert_eq!(
        system.try_clone(Rights::NONE).unwrap().memory_stats(),
        Err(Error::Kernel(abi::Error::Denied))
    );
    let mut random = [0x5a; 600];
    assert_eq!(
        entropy.random(&mut random),
        Err(Error::Kernel(abi::Error::InvalidState))
    );
    assert_eq!(random, [0x5a; 600]);
    assert_eq!(
        process::clock()
            .unwrap()
            .try_clone(Rights::NONE)
            .unwrap()
            .now_ns(),
        Err(Error::Kernel(abi::Error::Denied))
    );
    let mut header = [0; 64];
    image.read(0, &mut header).unwrap();
    let entry = word(&header, 24) as usize;
    syscall::run();
    super::native::run();
    frame_io();
    remote_memory();
    rollback();
    supervised();
    syscall_replies();
    let mut child = ChildTask::new(process::task(), process::REQUIRED_RIGHTS).unwrap();
    let count = u16::from_le_bytes(header[56..58].try_into().unwrap());
    for index in 0..count {
        load(
            &mut child,
            &image,
            word(&header, 32) as usize + index as usize * 56,
        );
    }
    let reservation = child.reserve(PAGE_SIZE, PAGE_SIZE, None).unwrap();
    let (sender, receiver) = process::task()
        .channel(
            ObjectType::Channel.supported_rights(),
            ObjectType::Channel.supported_rights(),
        )
        .unwrap();
    sender
        .send(
            &mut Message::new(8, &[reservation.start as u64]).unwrap(),
            WaitMode::Forever,
        )
        .unwrap();
    let task = child
        .start(
            entry,
            STACK_SIZE,
            Some((receiver, Rights::READ_WRITE)),
            process::clock().map(|clock| {
                clock
                    .try_clone(ObjectType::Clock.supported_rights())
                    .unwrap()
            }),
        )
        .unwrap();
    let deadline = thread::now_ns().unwrap() + 2_000_000_000;
    let report = sender.receive(WaitMode::Until(deadline)).unwrap();
    assert_eq!(report.tag, 73);
    assert_eq!(report.words(), &[37, 41]);
    assert_eq!(task.wait(deadline).unwrap(), 0);
    assert_eq!(super::INITIALIZED.get(), 37);
    assert_eq!(super::ZERO.get(), 41);
}

fn supervised() {
    let port = process::task()
        .trap_port(ObjectType::TrapPort.supported_rights())
        .unwrap();
    let child = process::SupervisedTask::new(process::task(), &port).unwrap();
    let code = process::task()
        .allocate(1, Rights::READ_WRITE | Rights::MAP | Rights::EXECUTE)
        .unwrap();
    let stack = process::task()
        .allocate(2, Rights::READ_WRITE | Rights::MAP)
        .unwrap();
    let text = child
        .task()
        .map(&code, 0, 1, None, Permissions::ReadExecute)
        .unwrap();
    let stack = child
        .task()
        .map(&stack, 0, 2, None, Permissions::ReadWrite)
        .unwrap();
    let text_range = text.range().unwrap();
    let stack_range = stack.range().unwrap();
    let thread = child
        .create_thread(
            thread::UserEntry {
                pc: text_range.start as u64,
                stack_pointer: stack_range.end as u64,
                thread_pointer: 0,
                argument: 0,
            },
            ObjectType::Thread.supported_rights(),
        )
        .unwrap();
    let id = thread.id().unwrap();
    let created = thread.snapshot().unwrap();
    assert_eq!(created.lifecycle, thread::Lifecycle::Live);
    assert_eq!(created.status, 0);
    assert_eq!(created.cpu_ns, 0);
    for rights in [Rights::READ, Rights::WAIT] {
        assert_eq!(
            thread.try_clone(rights).unwrap().snapshot(),
            Err(Error::Kernel(abi::Error::Denied))
        );
    }
    thread.start().unwrap();
    runtime::ipc::wait_many(
        &[runtime::ipc::WaitItem::new(&port, runtime::ipc::READABLE)],
        WaitMode::Until(thread::now_ns().unwrap() + 2_000_000_000),
    )
    .unwrap();
    for invalid in [0, u64::MAX] {
        assert!(matches!(
            port.receive(WaitMode::Until(invalid)),
            Err(Error::Kernel(abi::Error::InvalidArgument))
        ));
    }
    let mut trap = port
        .receive(WaitMode::Until(thread::now_ns().unwrap() + 2_000_000_000))
        .unwrap();
    assert_eq!(trap.info.thread, id);
    assert_eq!(trap.info.kind, runtime::trap::TrapInfo::ILLEGAL_INSTRUCTION);
    check_trap_resumption(&port, &mut trap, text_range.start, id);
    assert_eq!(
        thread
            .wait(thread::now_ns().unwrap() + 2_000_000_000)
            .unwrap(),
        usize::MAX
    );
    let exited = thread.snapshot().unwrap();
    assert_eq!(exited.lifecycle, thread::Lifecycle::Exited);
    assert_eq!(exited.status, usize::MAX as u64);
    assert!(exited.cpu_ns > 0);
    assert_eq!(thread.snapshot().unwrap(), exited);
    assert_eq!(
        child
            .task()
            .wait(thread::now_ns().unwrap() + 2_000_000_000)
            .unwrap(),
        usize::MAX
    );
}

fn check_trap_resumption(
    port: &runtime::Handle<runtime::TrapPort>,
    trap: &mut runtime::trap::Trap,
    entry: usize,
    id: u64,
) {
    let state = trap.state().unwrap();
    assert_eq!(trap.reply(0), Err(Error::Kernel(abi::Error::InvalidState)));
    assert!(matches!(
        trap.reply_and_wait(0, WaitMode::Poll),
        Err(Error::Kernel(abi::Error::InvalidState))
    ));
    assert!(trap.is_pending());
    assert_eq!(state.pc, entry);
    #[cfg(target_arch = "riscv64")]
    {
        let mut invalid = state.clone();
        invalid.floating.get_or_insert_default().conditions[0] = 1;
        assert_eq!(
            trap.resume(&invalid),
            Err(Error::Kernel(abi::Error::InvalidArgument))
        );
        assert_eq!(trap.state().unwrap(), state);
    }
    let mut invalid = state.clone();
    invalid.floating = None;
    invalid.pc = usize::MAX;
    assert!(matches!(
        trap.resume_and_wait(&invalid, WaitMode::Poll),
        Err(Error::Kernel(abi::Error::InvalidArgument))
    ));
    assert!(trap.is_pending());
    let mut invalid = state.clone();
    invalid.registers[12] ^= 73;
    invalid.floating.get_or_insert_default().control = u32::MAX;
    assert!(matches!(
        trap.resume_and_wait(&invalid, WaitMode::Poll),
        Err(Error::Kernel(abi::Error::InvalidArgument))
    ));
    assert!(trap.is_pending());
    assert_eq!(trap.state().unwrap(), state);
    trap.resume_registers(&[]).unwrap();
    assert!(!trap.is_pending());
    let mut resumed = port
        .receive(WaitMode::Until(thread::now_ns().unwrap() + 2_000_000_000))
        .unwrap();
    assert_eq!(resumed.state().unwrap(), state);
    let mut integer = state;
    integer.floating = None;
    assert!(matches!(
        resumed.resume_and_wait(&integer, WaitMode::Poll),
        Err(Error::Kernel(abi::Error::WouldBlock))
    ));
    assert!(!resumed.is_pending());
    let mut next = port
        .receive(WaitMode::Until(thread::now_ns().unwrap() + 2_000_000_000))
        .unwrap();
    let mut floating = integer;
    floating.floating = Some(runtime::register::ScalarFloat::default());
    let final_trap = next
        .resume_and_wait(
            &floating,
            WaitMode::Until(thread::now_ns().unwrap() + 2_000_000_000),
        )
        .unwrap();
    assert!(!next.is_pending());
    assert_eq!(final_trap.info.thread, id);
}

fn syscall_replies() {
    for rights in [Rights::READ, ObjectType::TrapPort.supported_rights()] {
        let port = process::task().trap_port(rights).unwrap();
        let child = process::SupervisedTask::new(process::task(), &port).unwrap();
        let mut code = process::task()
            .allocate(1, Rights::READ_WRITE | Rights::MAP | Rights::EXECUTE)
            .unwrap();
        #[cfg(target_arch = "riscv64")]
        let instruction = 0x0000_0073u32;
        #[cfg(target_arch = "loongarch64")]
        let instruction = 0x002b_0000u32;
        for offset in [0, 4, 8, 12] {
            code.write(offset, &instruction.to_le_bytes()).unwrap();
        }
        let stack = process::task()
            .allocate(2, Rights::READ_WRITE | Rights::MAP)
            .unwrap();
        let entry = child
            .map(&code, 0, 1, None, Permissions::ReadExecute)
            .unwrap()
            .start;
        let stack = child
            .map(&stack, 0, 2, None, Permissions::ReadWrite)
            .unwrap();
        let worker = child
            .create_thread(
                thread::UserEntry {
                    pc: entry as u64,
                    stack_pointer: stack.end as u64,
                    thread_pointer: 0,
                    argument: 0,
                },
                ObjectType::Thread.supported_rights(),
            )
            .unwrap();
        worker.start().unwrap();
        if rights.contains(Rights::SET_STATE) {
            let mut receiver = runtime::trap::Receiver::new(&port).unwrap();
            assert!(matches!(
                runtime::trap::Receiver::new(&port),
                Err(Error::Kernel(abi::Error::InvalidState))
            ));
            check_syscall_replies(&mut receiver, entry);
            drop(receiver);
            drop(runtime::trap::Receiver::new(&port).unwrap());
        } else {
            check_reply_rights(&port);
        }
        assert_eq!(
            worker
                .wait(thread::now_ns().unwrap() + 2_000_000_000)
                .unwrap(),
            usize::MAX
        );
    }
}

fn check_reply_rights(port: &Handle<runtime::TrapPort>) {
    let mut trap = port.receive(WaitMode::Forever).unwrap();
    let before = trap.state().unwrap();
    assert_eq!(trap.reply(37), Err(Error::Kernel(abi::Error::Denied)));
    assert!(matches!(
        trap.reply_and_wait(37, WaitMode::Poll),
        Err(Error::Kernel(abi::Error::Denied))
    ));
    assert!(trap.is_pending());
    assert_eq!(trap.state().unwrap(), before);
}

fn check_syscall_replies(receiver: &mut runtime::trap::Receiver, entry: usize) {
    let mut trap = receiver.receive(WaitMode::Forever).unwrap();
    #[cfg(target_arch = "riscv64")]
    let register = 10;
    #[cfg(target_arch = "loongarch64")]
    let register = 4;
    let mut expected = trap.state().unwrap();
    assert_eq!(trap.info.kind, runtime::trap::TrapInfo::SYSCALL);
    assert_eq!(trap.info.active_groups, abi::register::GENERAL_ACTIVE);
    assert!(expected.floating.is_none());
    assert_eq!(expected.pc, entry);
    trap.reply(37).unwrap();
    assert!(!trap.is_pending());
    let mut trap = receiver.receive(WaitMode::Forever).unwrap();
    expected.pc += 4;
    expected.registers[register] = 37;
    assert_eq!(trap.state().unwrap(), expected);
    assert!(matches!(
        receiver.reply_and_wait(&mut trap, 0, WaitMode::Until(0)),
        Err(Error::Kernel(abi::Error::InvalidArgument))
    ));
    assert!(trap.is_pending());
    let mut next = receiver
        .reply_and_wait(
            &mut trap,
            (-22i64) as u64,
            WaitMode::Until(thread::now_ns().unwrap() + 2_000_000_000),
        )
        .unwrap();
    assert!(!trap.is_pending());
    expected.pc += 4;
    expected.registers[register] = (-22isize) as usize;
    assert_eq!(next.state().unwrap(), expected);
    assert!(matches!(
        receiver.reply_and_wait(&mut next, 73, WaitMode::Poll),
        Err(Error::Kernel(abi::Error::WouldBlock))
    ));
    assert!(!next.is_pending());
    let mut next = receiver.receive(WaitMode::Forever).unwrap();
    expected.pc += 4;
    expected.registers[register] = 73;
    assert_eq!(next.state().unwrap(), expected);
    next.reply(91).unwrap();
    assert_eq!(next.reply(0), Err(Error::Kernel(abi::Error::InvalidState)));
    let mut last = receiver.receive(WaitMode::Forever).unwrap();
    expected.pc += 4;
    expected.registers[register] = 91;
    assert_eq!(last.general_state().unwrap().general(), expected.general());
    if let Some(floating) = last.state().unwrap().floating {
        assert_eq!(floating, runtime::register::ScalarFloat::default());
    }
    assert_eq!(last.info.kind, runtime::trap::TrapInfo::ILLEGAL_INSTRUCTION);
    assert_eq!(last.reply(0), Err(Error::Kernel(abi::Error::InvalidState)));
    assert!(last.is_pending());
}

fn remote_memory() {
    let local = 73u32;
    assert_eq!(
        process::task().compare_exchange_memory(core::ptr::from_ref(&local) as usize, 73, 91),
        Err(Error::Kernel(abi::Error::Denied))
    );
    assert_eq!(local, 73);
    let task = process::task()
        .create_task(
            Rights::MAP_MEMORY
                | Rights::READ_MEMORY
                | Rights::WRITE_MEMORY
                | Rights::TERMINATE
                | Rights::DUPLICATE,
        )
        .unwrap();
    let mut frames = process::task()
        .allocate(3, Rights::READ_WRITE | Rights::MAP)
        .unwrap();
    let mapping = task
        .map(&frames, 0, 3, None, Permissions::ReadWrite)
        .unwrap();
    let range = mapping.range().unwrap();
    let bounds = task.address_range().unwrap();
    assert!(bounds.start <= range.start && bounds.end >= range.end);
    assert_eq!(
        task.query_next(range.start).unwrap().unwrap().range.start,
        range.start
    );
    assert!(task.query(bounds.end - 1).unwrap().is_none());
    assert_eq!(
        task.query(bounds.end),
        Err(Error::Kernel(abi::Error::InvalidArgument))
    );
    let expected: alloc::vec::Vec<u8> = (0..PAGE_SIZE + 17)
        .map(|index| (index % 251) as u8)
        .collect();
    task.write_memory(range.start + PAGE_SIZE - 1, &expected)
        .unwrap();
    let mut actual = alloc::vec![0; expected.len()];
    task.read_memory(range.start + PAGE_SIZE - 1, &mut actual)
        .unwrap();
    assert_eq!(actual, expected);
    frames.read(PAGE_SIZE - 1, &mut actual).unwrap();
    assert_eq!(actual, expected);
    let restricted = task.try_clone(Rights::NONE).unwrap();
    assert_eq!(
        restricted.address_range(),
        Err(Error::Kernel(abi::Error::Denied))
    );
    assert_eq!(
        restricted.read_memory(range.start, &mut actual),
        Err(Error::Kernel(abi::Error::Denied))
    );
    assert_eq!(
        restricted.write_memory(range.start, &actual),
        Err(Error::Kernel(abi::Error::Denied))
    );
    assert_eq!(
        task.write_memory(range.end - 1, &[1, 2]),
        Err(Error::Kernel(abi::Error::BadAddress))
    );
    assert_eq!(
        task.read_memory(usize::MAX, &mut actual),
        Err(Error::Kernel(abi::Error::BadAddress))
    );
    assert_eq!(actual, expected);
    let mut tail = [0; 1];
    frames.read(3 * PAGE_SIZE - 1, &mut tail).unwrap();
    assert_eq!(tail, [0]);
    task.write_memory(0, &[]).unwrap();
    task.read_memory(0, &mut []).unwrap();
    drop(mapping);
    task.terminate(0).unwrap();
    assert_eq!(
        task.read_memory(range.start, &mut actual),
        Err(Error::Kernel(abi::Error::BadAddress))
    );
    assert_eq!(
        process::task().write_memory(actual.as_ptr() as usize, &[0]),
        Err(Error::Kernel(abi::Error::Denied))
    );
    frames.write(0, b"still owned").unwrap();
}

fn frame_io() {
    let large_size = HUGE_PAGE_SIZE;
    let large_frames = (large_size / PAGE_SIZE) as u64;
    let large = process::task()
        .allocate_contiguous(large_frames, large_size, Rights::READ_WRITE | Rights::MAP)
        .unwrap();
    let mut mapped = process::task()
        .map_huge(&large, 0, large_frames, None, Permissions::ReadWrite)
        .unwrap();
    let range = mapped.range().unwrap();
    assert_eq!(range.len(), large_size);
    assert_eq!(
        process::task()
            .query(range.start)
            .unwrap()
            .unwrap()
            .leaf_level,
        1
    );
    assert!(range.start.is_multiple_of(large_size));
    mapped.protect(Permissions::ReadOnly).unwrap();
    assert_eq!(
        process::task()
            .map_huge(&large, 1, large_frames - 1, None, Permissions::ReadWrite)
            .err(),
        Some(Error::Kernel(abi::Error::InvalidArgument))
    );
    mapped.unmap().unwrap();
    assert_eq!(large.state().unwrap().mappings, 0);
    drop(mapped);
    drop(large);
    for alignment in [1, PAGE_SIZE + 1] {
        assert_eq!(
            process::task()
                .allocate_contiguous(4, alignment, Rights::READ_WRITE)
                .unwrap_err(),
            Error::Kernel(abi::Error::InvalidArgument)
        );
    }
    let contiguous = process::task()
        .allocate_contiguous(4, PAGE_SIZE * 4, Rights::READ_WRITE)
        .unwrap();
    assert_eq!(contiguous.frames().unwrap(), 4);
    let mut zeroed = [1; PAGE_SIZE];
    contiguous.read(PAGE_SIZE, &mut zeroed).unwrap();
    assert_eq!(zeroed, [0; PAGE_SIZE]);
    drop(contiguous);
    overlapping_frame_copy();
    let observed = process::task()
        .allocate(1, Rights::READ | Rights::DUPLICATE)
        .unwrap();
    assert_eq!(observed.state().unwrap().handle_owners, 1);
    let opaque = observed.try_clone(Rights::NONE).unwrap();
    assert_eq!(opaque.frames().unwrap(), 1);
    assert_eq!(opaque.state(), Err(Error::Kernel(abi::Error::Denied)));
    assert_eq!(observed.state().unwrap().handle_owners, 2);
    drop(opaque);
    assert_eq!(observed.state().unwrap().handle_owners, 1);
    let mut frames = process::task().allocate(3, Rights::READ_WRITE).unwrap();
    let mut expected = alloc::vec![0xa5; 3 * PAGE_SIZE];
    frames.write(0, &expected).unwrap();
    let input: alloc::vec::Vec<u8> = (0..PAGE_SIZE + 17)
        .map(|index| (index % 251) as u8)
        .collect();
    let mut output = alloc::vec![0; expected.len() + 2];
    for offset in [0, 1, 7, 8, PAGE_SIZE - 1, PAGE_SIZE, PAGE_SIZE + 1] {
        frames.write(offset, &input[1..]).unwrap();
        expected[offset..offset + input.len() - 1].copy_from_slice(&input[1..]);
        frames.read(0, &mut output[1..expected.len() + 1]).unwrap();
        assert_eq!(&output[1..expected.len() + 1], expected);
        assert_eq!(output[0], 0);
        assert_eq!(output[expected.len() + 1], 0);
    }
    frames.read(expected.len(), &mut []).unwrap();
    frames.write(expected.len(), &[]).unwrap();
}

fn overlapping_frame_copy() {
    let mut buffer = alloc::vec![0u8; 3 * PAGE_SIZE];
    let address = buffer.as_ptr() as usize;
    let split = (address + PAGE_SIZE) & !(PAGE_SIZE - 1);
    let offset = split - address;
    buffer[offset - 6..offset + 2].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    process::task()
        .read_memory(split - 6, &mut buffer[offset - 4..offset + 4])
        .unwrap();
    assert_eq!(
        &buffer[offset - 6..offset + 4],
        &[1, 2, 1, 2, 3, 4, 5, 6, 7, 8]
    );
    let length = 20 * PAGE_SIZE + 17;
    let mut large: alloc::vec::Vec<u8> = (0..length + PAGE_SIZE)
        .map(|index| (index % 251) as u8)
        .collect();
    let mut expected = large.clone();
    expected.copy_within(..length, 301);
    process::task()
        .read_memory(large.as_ptr() as usize, &mut large[301..301 + length])
        .unwrap();
    assert_eq!(large, expected);
}

pub fn child(startup: ReceivedMessage) {
    assert_eq!(
        process::task().info().unwrap().rights,
        process::REQUIRED_RIGHTS
    );
    assert!(matches!(
        process::task().event(Rights::SIGNAL),
        Err(Error::Kernel(abi::Error::Denied))
    ));
    assert_eq!(
        process::task()
            .query(startup.words()[0] as usize)
            .unwrap()
            .unwrap()
            .permissions,
        None
    );
    let local = 0;
    let mut range = process::task()
        .query(core::ptr::addr_of!(local) as usize)
        .unwrap()
        .unwrap()
        .range;
    while process::task()
        .query(range.start - PAGE_SIZE)
        .unwrap()
        .unwrap()
        .permissions
        .is_some()
    {
        range.start -= PAGE_SIZE;
    }
    assert!(
        (range.start..range.start + STACK_SIZE).contains(&(core::ptr::addr_of!(local) as usize))
    );
    for offset in (0..STACK_SIZE).step_by(PAGE_SIZE) {
        assert_eq!(
            process::task()
                .query(range.start + offset)
                .unwrap()
                .unwrap()
                .permissions,
            Some(Permissions::ReadWrite)
        );
    }
    let guard = process::task()
        .query(range.start - PAGE_SIZE)
        .unwrap()
        .unwrap();
    assert_eq!(guard.range, range.start - PAGE_SIZE..range.start);
    assert_eq!(guard.permissions, None);
    thread::yield_now().unwrap();
}

fn rollback() {
    assert!(matches!(
        ChildTask::new(process::task(), Rights::NONE),
        Err(Error::Kernel(abi::Error::InvalidArgument))
    ));
    let parent = process::task().try_clone(Rights::CREATE_TASK).unwrap();
    assert!(matches!(
        ChildTask::new(&parent, process::REQUIRED_RIGHTS),
        Err(Error::Kernel(abi::Error::Denied))
    ));
    for stack_size in [0, usize::MAX, STACK_SIZE] {
        let mut child = ChildTask::new(process::task(), process::REQUIRED_RIGHTS).unwrap();
        let mut frames = child
            .allocate(1, Rights::READ_WRITE.union(Rights::MAP))
            .unwrap();
        frames.write(0, b"child storage").unwrap();
        child
            .map(&frames, 0, 1, None, Permissions::ReadWrite)
            .unwrap();
        let (observer, installed) = process::task()
            .channel(
                ObjectType::Channel.supported_rights(),
                ObjectType::Channel.supported_rights(),
            )
            .unwrap();
        child.install(installed, Rights::READ).unwrap();
        assert!(matches!(
            observer.receive(WaitMode::Poll),
            Err(Error::Kernel(abi::Error::WouldBlock))
        ));
        let (sender, receiver) = process::task()
            .channel(
                ObjectType::Channel.supported_rights(),
                ObjectType::Channel.supported_rights(),
            )
            .unwrap();
        assert!(
            child
                .start(0, stack_size, Some((receiver, Rights::READ)), None)
                .is_err()
        );
        assert!(matches!(
            observer.receive(WaitMode::Poll),
            Err(Error::Kernel(abi::Error::EndOfStream))
        ));
        assert!(matches!(
            sender.receive(WaitMode::Poll),
            Err(Error::Kernel(abi::Error::EndOfStream))
        ));
        let mut output = [0; 13];
        frames.read(0, &mut output).unwrap();
        assert_eq!(&output, b"child storage");
    }
    let mut child = ChildTask::new(process::task(), process::REQUIRED_RIGHTS).unwrap();
    let (observer, installed) = process::task()
        .channel(
            ObjectType::Channel.supported_rights(),
            Rights::READ.union(Rights::TRANSFER),
        )
        .unwrap();
    let raw = installed.borrow().raw();
    let (error, installed) = child.install(installed, Rights::READ_WRITE).unwrap_err();
    assert_eq!(error, Error::Kernel(abi::Error::Denied));
    assert_eq!(installed.borrow().raw(), raw);
    child.install(installed, Rights::READ).unwrap();
    drop(child);
    assert!(matches!(
        observer.receive(WaitMode::Poll),
        Err(Error::Kernel(abi::Error::EndOfStream))
    ));
}

fn load(child: &mut ChildTask, image: &Handle<FrameAllocation>, offset: usize) {
    let mut header = [0; 56];
    image.read(offset, &mut header).unwrap();
    if u32::from_le_bytes(header[..4].try_into().unwrap()) != 1 || word(&header, 40) == 0 {
        return;
    }
    let start = word(&header, 16) as usize;
    let base = start & !(PAGE_SIZE - 1);
    let count = (start - base + word(&header, 40) as usize).div_ceil(PAGE_SIZE) as u64;
    let mut frames = child
        .allocate(
            count,
            Rights::READ_WRITE.union(Rights::MAP).union(Rights::EXECUTE),
        )
        .unwrap();
    let mut bytes = [0; PAGE_SIZE];
    let length = word(&header, 32) as usize;
    for offset in (0..length).step_by(bytes.len()) {
        let size = bytes.len().min(length - offset);
        image
            .read(word(&header, 8) as usize + offset, &mut bytes[..size])
            .unwrap();
        frames.write(start - base + offset, &bytes[..size]).unwrap();
    }
    let flags = u32::from_le_bytes(header[4..8].try_into().unwrap());
    let permissions = match flags {
        4 => Permissions::ReadOnly,
        5 => Permissions::ReadExecute,
        6 => Permissions::ReadWrite,
        _ => panic!("unsupported test segment permissions"),
    };
    child
        .map(&frames, 0, count, Some(base), permissions)
        .unwrap();
}

fn word(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}
