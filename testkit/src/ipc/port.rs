// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use spin::Mutex;

use abi::ipc::{PORT_ONCE, PortPacket};
use kernel::{
    hardware::{self, execution::UserEntry, mmu::PagePermissions},
    ipc::{
        Channel, Event, Message, PEER_CLOSED, Port, PortError, PortReference, READABLE, WaitItem,
        active_ports,
    },
    memory::{self, MappingOptions},
    task::{Object, Rights, Task},
    thread::{self, Thread, ThreadState},
};

static WAITING_PORT: Mutex<Option<PortReference>> = Mutex::new(None);

pub fn run() {
    super::run_thread(packets);
    super::run_thread(rebind_and_closed);
    super::run_thread(capacity_and_batches);
    super::run_thread(deadlines_closure_and_traps);
    assert!(WAITING_PORT.lock().is_none());
    assert_eq!(active_ports(), 0);
}

fn packets(_: usize) -> usize {
    let task = Task::new().unwrap();
    let port = Port::new().unwrap();
    let event = Event::new().unwrap();
    let event_ref = event.reference();
    let event_handle = task.insert(Object::Event(event), Rights::WAIT).unwrap();
    let (sender, receiver) = Channel::pair().unwrap();
    let rx_handle = task
        .insert(Object::Channel(receiver), Rights::WAIT)
        .unwrap();
    let port_handle = task
        .insert(Object::Port(port.clone()), Rights::WAIT)
        .unwrap();
    assert_eq!(
        port.bind(&task, port_handle, 1, READABLE, 0),
        Err(PortError::InvalidArgument)
    );
    assert_eq!(port.unbind(99), Err(PortError::InvalidState));
    event_ref.signal(0b01).unwrap();
    port.bind(&task, event_handle, 10, 0b11, 0).unwrap();
    event_ref.signal(0b10).unwrap();
    port.bind(&task, rx_handle, 20, READABLE | PEER_CLOSED, PORT_ONCE)
        .unwrap();
    sender.try_send(Message::new(7, &[]).unwrap()).unwrap();
    drop(sender);
    port.queue(30, 5).unwrap();
    port.queue(30, 2).unwrap();
    port.unbind(30).unwrap();
    assert_eq!(
        task.try_wait_many(&[WaitItem {
            handle: port_handle,
            condition_mask: READABLE,
        }])
        .unwrap()
        .ready,
        READABLE
    );
    let mut out = [PortPacket::default(); 4];
    assert_eq!(port.try_wait(&mut out).unwrap(), 2);
    assert_eq!(
        out[..2],
        [
            PortPacket {
                key: 10,
                signals: 0b11
            },
            PortPacket {
                key: 20,
                signals: READABLE
            },
        ]
    );
    assert_eq!(port.unbind(20), Err(PortError::InvalidState));
    port.unbind(10).unwrap();
    task.terminate(0);
    0
}

fn rebind_and_closed(_: usize) -> usize {
    let task = Task::new().unwrap();
    let port = Port::new().unwrap();
    let event_a = Event::new().unwrap();
    let ref_a = event_a.reference();
    let handle_a = task.insert(Object::Event(event_a), Rights::WAIT).unwrap();
    let event_b = Event::new().unwrap();
    let ref_b = event_b.reference();
    let handle_b = task.insert(Object::Event(event_b), Rights::WAIT).unwrap();
    port.bind(&task, handle_a, 1, 0b01, 0).unwrap();
    port.bind(&task, handle_b, 1, 0b10, 0).unwrap();
    ref_a.signal(0b01).unwrap();
    let mut out = [PortPacket::default(); 2];
    assert_eq!(port.try_wait(&mut out), Err(PortError::WouldBlock));
    let dead_owner = Task::new().unwrap();
    let closed_trap = dead_owner.create_trap_port().unwrap();
    let trap_handle = task
        .insert(Object::TrapPort(closed_trap), Rights::WAIT)
        .unwrap();
    dead_owner.terminate(0);
    assert_eq!(
        port.bind(&task, trap_handle, 1, READABLE, 0),
        Err(PortError::Closed)
    );
    ref_b.signal(0b10).unwrap();
    assert_eq!(port.try_wait(&mut out).unwrap(), 1);
    assert_eq!(
        out[0],
        PortPacket {
            key: 1,
            signals: 0b10
        }
    );
    task.terminate(0);
    0
}

fn capacity_and_batches(_: usize) -> usize {
    let task = Task::new().unwrap();
    let port = Port::new().unwrap();
    let (sender, receiver) = Channel::pair().unwrap();
    sender.try_send(Message::new(1, &[]).unwrap()).unwrap();
    let rx_handle = task
        .insert(Object::Channel(receiver), Rights::WAIT)
        .unwrap();
    for key in 1..=4096u64 {
        port.bind(&task, rx_handle, key, READABLE, PORT_ONCE)
            .unwrap();
    }
    assert_eq!(
        port.bind(&task, rx_handle, 4097, READABLE, PORT_ONCE),
        Err(PortError::Memory(memory::MemoryError::NoMemory))
    );
    assert_eq!(
        port.queue(4097, 1),
        Err(PortError::Memory(memory::MemoryError::NoMemory))
    );
    port.bind(&task, rx_handle, 4096, READABLE, PORT_ONCE)
        .unwrap();
    let mut batch = [PortPacket::default(); 40];
    assert_eq!(port.try_wait(&mut batch).unwrap(), 40);
    for (index, packet) in batch.iter().enumerate() {
        assert_eq!(packet.key, (index + 1) as u64);
        assert_eq!(packet.signals, READABLE);
    }
    for key in 1..=40u64 {
        port.queue(key, 3).unwrap();
    }

    let idle = Event::new().unwrap();
    let idle_handle = task.insert(Object::Event(idle), Rights::WAIT).unwrap();
    let full = Port::new().unwrap();
    for key in 1..=4096u64 {
        full.bind(&task, idle_handle, key, 1, 0).unwrap();
    }
    assert_eq!(
        full.bind(&task, idle_handle, 4097, 1, 0),
        Err(PortError::Memory(memory::MemoryError::NoMemory))
    );
    full.bind(&task, idle_handle, 1, 2, 0).unwrap();
    task.terminate(0);
    0
}

fn deadlines_closure_and_traps(_: usize) -> usize {
    let owner = Task::new().unwrap();
    let trap_port = owner.create_trap_port().unwrap();
    let trap_handle = owner
        .insert(Object::TrapPort(trap_port.clone()), Rights::WAIT)
        .unwrap();
    let port = Port::new().unwrap();
    port.bind(&owner, trap_handle, 77, READABLE, 0).unwrap();
    let children = [owner.create_child().unwrap(), owner.create_child().unwrap()];
    for child in &children {
        child.bind_trap(&trap_port).unwrap();
        let user = spawn_trappable_thread(child);
        user.start().unwrap();
        user.interrupt().unwrap();
    }
    let mut out = [PortPacket::default(); 2];
    assert_eq!(port.try_wait(&mut out).unwrap(), 1);
    assert_eq!(out[0].key, 77);
    let first = trap_port.try_receive().unwrap().commit();
    assert_eq!(port.try_wait(&mut out).unwrap(), 1);
    assert_eq!(out[0].key, 77);
    let second = trap_port.try_receive().unwrap().commit();
    assert_eq!(port.try_wait(&mut out), Err(PortError::WouldBlock));
    trap_port.cancel(first).unwrap();
    trap_port.cancel(second).unwrap();
    let now = hardware::timer().now_ns().unwrap();
    assert_eq!(
        port.wait_until(&mut out, now + 1_000_000),
        Err(PortError::TimedOut)
    );
    let port_ref = port.reference();
    *WAITING_PORT.lock() = Some(port_ref.clone());
    let waiter = Thread::new(
        |_| {
            let mut packet = [PortPacket::default(); 1];
            let port = WAITING_PORT.lock().as_ref().unwrap().clone();
            assert_eq!(port.wait(&mut packet), Err(PortError::Closed));
            0
        },
        0,
    )
    .unwrap();
    waiter.start().unwrap();
    while waiter.state() == ThreadState::Ready {
        thread::yield_now().unwrap();
    }
    drop(port);
    assert_eq!(waiter.wait().unwrap(), 0);
    WAITING_PORT.lock().take();
    assert_eq!(port_ref.queue(1, 1), Err(PortError::Closed));
    owner.terminate(0);
    0
}

fn spawn_trappable_thread(task: &Task) -> Thread {
    let code = task.allocate_frames(1).unwrap();
    let stack = task.allocate_frames(1).unwrap();
    let text = task
        .map(
            &code,
            0..1,
            MappingOptions::new(PagePermissions::ReadExecute),
        )
        .unwrap();
    let stack_range = task
        .map(
            &stack,
            0..1,
            MappingOptions::new(PagePermissions::ReadWrite),
        )
        .unwrap();
    task.create_thread(UserEntry {
        pc: text.start,
        stack_pointer: stack_range.end,
        thread_pointer: stack_range.start,
        argument: 0,
    })
    .unwrap()
}
