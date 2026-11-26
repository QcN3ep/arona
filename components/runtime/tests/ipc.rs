// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use alloc::{sync::Arc, vec::Vec};
use runtime::{
    Error, KernelError, Rights,
    ipc::{self, Message, Transfer, WaitItem, WaitMode, WaitResult},
    process, thread,
};

pub fn run() {
    assert_eq!(
        ipc::wait_many(&[], WaitMode::Poll),
        Err(Error::Kernel(KernelError::WouldBlock))
    );
    let deadline = thread::now_ns().unwrap() + 1_000_000;
    assert_eq!(
        ipc::wait_many(&[], WaitMode::Until(deadline)),
        Err(Error::Kernel(KernelError::TimedOut))
    );
    assert!(thread::now_ns().unwrap() >= deadline);
    thread::sleep_until(0).unwrap();
    calls();
    cancelled_calls();
    call_backpressure();
    ports();
    wait_channels();
}

fn wait_channels() {
    let rights = Rights::READ_WRITE | Rights::WAIT;
    let mut senders = Vec::new();
    let mut receivers = Vec::new();
    for _ in 0..33 {
        let (sender, receiver) = process::task().channel(rights, rights).unwrap();
        senders.push(sender);
        receivers.push(receiver);
    }
    let receivers = Arc::new(receivers);
    let items: Vec<_> = receivers
        .iter()
        .map(|channel| WaitItem::new(channel, ipc::READABLE | ipc::PEER_CLOSED))
        .collect();
    let last = items.len() - 1;
    assert_eq!(
        ipc::wait_many(&items, WaitMode::Poll),
        Err(Error::Kernel(KernelError::WouldBlock))
    );
    senders[last]
        .send(&mut Message::new(73, &[]).unwrap(), WaitMode::Poll)
        .unwrap();
    assert_eq!(
        ipc::wait_many(&items, WaitMode::Until(thread::now_ns().unwrap())),
        Ok(WaitResult {
            index: last,
            ready: ipc::READABLE,
        })
    );
    assert_eq!(receivers[last].receive(WaitMode::Poll).unwrap().tag, 73);
    let waiting = Arc::clone(&receivers);
    let entered = Arc::new(runtime::sync::Semaphore::new(0));
    let ready = entered.clone();
    let worker = thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(move || {
            ready.post().unwrap();
            let items: Vec<_> = waiting
                .iter()
                .map(|channel| WaitItem::new(channel, ipc::READABLE | ipc::PEER_CLOSED))
                .collect();
            ipc::wait_many(&items, WaitMode::Forever)
        })
        .unwrap();
    entered.wait(WaitMode::Forever).unwrap();
    senders[last]
        .send(&mut Message::new(74, &[]).unwrap(), WaitMode::Poll)
        .unwrap();
    assert_eq!(
        worker.join().unwrap(),
        Ok(WaitResult {
            index: last,
            ready: ipc::READABLE,
        })
    );
    assert_eq!(receivers[last].receive(WaitMode::Poll).unwrap().tag, 74);
    drop(senders.pop());
    assert_eq!(
        ipc::wait_many(&items, WaitMode::Poll),
        Ok(WaitResult {
            index: last,
            ready: ipc::PEER_CLOSED,
        })
    );
}

fn calls() {
    let rights = Rights::READ_WRITE | Rights::WAIT;
    let (client, server) = process::task().channel(rights, rights).unwrap();
    let event = process::task()
        .event(Rights::TRANSFER | Rights::WAIT)
        .unwrap();
    let mut request = Message::new(1, &[42]).unwrap();
    request
        .push(Transfer {
            handle: event.into(),
            rights: Rights::TRANSFER | Rights::WAIT,
        })
        .unwrap();
    let first = client.start_call(&mut request).unwrap();
    assert!(request.transfers().is_empty());
    let second = client
        .start_call(&mut Message::new(2, &[]).unwrap())
        .unwrap();
    let mut second = ipc::PendingCall::new(second, 20, |base, response| {
        if !response.words().is_empty() || !response.handles().is_empty() {
            return Err(Error::Protocol);
        }
        Ok(base + response.tag)
    });
    assert_eq!(
        second.wait(WaitMode::Until(thread::now_ns().unwrap())),
        Err(Error::Kernel(KernelError::TimedOut))
    );
    assert_eq!(
        first.try_receive().unwrap_err(),
        Error::Kernel(KernelError::WouldBlock)
    );
    let mut first_request = server.receive(WaitMode::Poll).unwrap();
    let mut second_request = server.receive(WaitMode::Poll).unwrap();
    let first_reply = first_request.take_reply().unwrap();
    let second_reply = second_request.take_reply().unwrap();
    second_reply
        .send(&mut Message::new(22, &[]).unwrap())
        .unwrap();
    let items = [&first, second.call()].map(|call| WaitItem::new(call, ipc::READABLE));
    assert_eq!(ipc::wait_many(&items, WaitMode::Poll).unwrap().index, 1);
    assert_eq!(
        second.cancel(),
        Err(Error::Kernel(KernelError::InvalidState))
    );
    assert_eq!(second.try_complete().unwrap(), 42);
    let mut response = Message::new(11, &[]).unwrap();
    response
        .push(Transfer {
            handle: first_request.take_handle(0).unwrap(),
            rights: Rights::WAIT,
        })
        .unwrap();
    first_reply.send(&mut response).unwrap();
    let mut response = first.try_receive().unwrap();
    assert_eq!(response.tag, 11);
    let event = response
        .take_handle(0)
        .unwrap()
        .downcast::<runtime::Event>()
        .unwrap();
    assert_eq!(event.info().unwrap().rights, Rights::WAIT);
    assert_eq!(
        first.try_receive().unwrap_err(),
        Error::Kernel(KernelError::InvalidState)
    );
}

fn cancelled_calls() {
    let rights = Rights::READ_WRITE | Rights::WAIT;
    let (client, server) = process::task().channel(rights, rights).unwrap();
    let cancelled = client
        .start_call(&mut Message::new(3, &[]).unwrap())
        .unwrap();
    let mut request = server.receive(WaitMode::Poll).unwrap();
    let reply = request.take_reply().unwrap();
    cancelled.cancel().unwrap();
    assert_eq!(
        cancelled.try_receive().unwrap_err(),
        Error::Kernel(KernelError::Cancelled)
    );
    assert_eq!(
        reply.send(&mut Message::new(33, &[]).unwrap()),
        Err(Error::Kernel(KernelError::InvalidState))
    );
    let closed = client
        .start_call(&mut Message::new(4, &[]).unwrap())
        .unwrap();
    drop(closed);
    let mut request = server.receive(WaitMode::Poll).unwrap();
    let reply = request.take_reply().unwrap();
    assert_eq!(
        reply.send(&mut Message::new(44, &[]).unwrap()),
        Err(Error::Kernel(KernelError::InvalidState))
    );
    let failed = client
        .start_call(&mut Message::new(5, &[]).unwrap())
        .unwrap();
    let entered = Arc::new(runtime::sync::Semaphore::new(0));
    let ready = entered.clone();
    let worker = thread::spawn(move || {
        ready.post().unwrap();
        let items = [WaitItem::new(&failed, ipc::READABLE)];
        ipc::wait_many(&items, WaitMode::Forever).unwrap();
        failed.try_receive().unwrap_err()
    })
    .unwrap();
    entered.wait(WaitMode::Forever).unwrap();
    drop(server);
    assert_eq!(
        worker.join().unwrap(),
        Error::Kernel(KernelError::ServerGone)
    );
}

fn call_backpressure() {
    let rights = Rights::READ_WRITE | Rights::WAIT;
    let (client, server) = process::task().channel(rights, rights).unwrap();
    for _ in 0..32 {
        client
            .send(&mut Message::new(0, &[]).unwrap(), WaitMode::Poll)
            .unwrap();
    }
    let event = process::task()
        .event(Rights::TRANSFER | Rights::WAIT)
        .unwrap();
    let mut request = Message::new(1, &[]).unwrap();
    request
        .push(Transfer {
            handle: event.into(),
            rights: Rights::WAIT,
        })
        .unwrap();
    assert_eq!(
        client.start_call(&mut request).unwrap_err(),
        Error::Kernel(KernelError::WouldBlock)
    );
    assert_eq!(request.transfers().len(), 1);
    server.receive(WaitMode::Poll).unwrap();
    let pending = client.start_call(&mut request).unwrap();
    assert!(request.transfers().is_empty());
    drop(server);
    assert_eq!(
        pending.try_receive().unwrap_err(),
        Error::Kernel(KernelError::ServerGone)
    );
}

fn ports() {
    let port = process::task()
        .port(runtime::ObjectType::Port.supported_rights())
        .unwrap();
    let event = process::task()
        .event(Rights::WAIT | Rights::SIGNAL)
        .unwrap();
    let mut packets = [ipc::PortPacket::default(); 4];
    assert_eq!(
        port.wait(&mut packets, WaitMode::Poll),
        Err(Error::Kernel(KernelError::WouldBlock))
    );
    port.bind(&event, 11, 0b111, false).unwrap();
    event.signal(0b001).unwrap();
    event.signal(0b100).unwrap();
    port.queue(22, 9).unwrap();
    let count = port.wait(&mut packets, WaitMode::Poll).unwrap();
    assert_eq!(
        &packets[..count],
        &[
            ipc::PortPacket {
                key: 11,
                signals: 0b101
            },
            ipc::PortPacket {
                key: 22,
                signals: 9
            },
        ]
    );
    let rights = Rights::READ_WRITE | Rights::WAIT;
    let (client, server) = process::task().channel(rights, rights).unwrap();
    let call = client
        .start_call(&mut Message::new(7, &[19]).unwrap())
        .unwrap();
    port.bind(&call, 33, ipc::READABLE, true).unwrap();
    let worker = thread::spawn(move || {
        let mut request = server.receive(WaitMode::Forever).unwrap();
        let reply = request.take_reply().unwrap();
        reply
            .send(&mut Message::new(8, request.words()).unwrap())
            .unwrap();
    })
    .unwrap();
    let count = port.wait(&mut packets[..1], WaitMode::Forever).unwrap();
    assert_eq!(count, 1);
    assert_eq!(
        packets[0],
        ipc::PortPacket {
            key: 33,
            signals: ipc::READABLE
        }
    );
    assert_eq!(call.try_receive().unwrap().words(), &[19]);
    assert_eq!(
        port.unbind(33),
        Err(Error::Kernel(KernelError::InvalidState))
    );
    port.unbind(11).unwrap();
    worker.join().unwrap();
    port_batches_and_closure(&port, &event);
}

fn port_batches_and_closure(
    port: &runtime::Handle<runtime::Port>,
    first: &runtime::Handle<runtime::Event>,
) {
    let replacement = process::task()
        .event(Rights::WAIT | Rights::SIGNAL)
        .unwrap();
    port.bind(first, 11, 0b01, false).unwrap();
    port.bind(&replacement, 11, 0b10, false).unwrap();
    first.signal(0b01).unwrap();
    let mut small = [ipc::PortPacket::default(); 2];
    assert_eq!(
        port.wait(&mut small, WaitMode::Poll),
        Err(Error::Kernel(KernelError::WouldBlock))
    );
    replacement.signal(0b10).unwrap();
    assert_eq!(port.wait(&mut small, WaitMode::Poll).unwrap(), 1);
    assert_eq!(
        small[0],
        ipc::PortPacket {
            key: 11,
            signals: 0b10
        }
    );
    port.unbind(11).unwrap();

    for key in 1..=40u64 {
        port.queue(key, key).unwrap();
    }
    let mut batch = [ipc::PortPacket::default(); 40];
    assert_eq!(port.wait(&mut batch, WaitMode::Poll).unwrap(), 40);
    for (index, packet) in batch.iter().enumerate() {
        let key = (index + 1) as u64;
        assert_eq!(*packet, ipc::PortPacket { key, signals: key });
    }
    assert_eq!(
        port.wait(
            &mut small,
            WaitMode::Until(thread::now_ns().unwrap() + 1_000_000),
        ),
        Err(Error::Kernel(KernelError::TimedOut))
    );

    let shared = Arc::new(
        process::task()
            .port(runtime::ObjectType::Port.supported_rights())
            .unwrap(),
    );
    let rights = Rights::READ_WRITE | Rights::WAIT;
    let (sender, receiver) = process::task().channel(rights, rights).unwrap();
    shared.bind(&receiver, 44, ipc::PEER_CLOSED, true).unwrap();
    let entered = Arc::new(runtime::sync::Semaphore::new(0));
    let ready = Arc::clone(&entered);
    let waiter_port = Arc::clone(&shared);
    let waiter = thread::spawn(move || {
        ready.post().unwrap();
        let mut out = [ipc::PortPacket::default(); 1];
        let count = waiter_port.wait(&mut out, WaitMode::Forever)?;
        Ok::<_, Error>((count, out[0]))
    })
    .unwrap();
    entered.wait(WaitMode::Forever).unwrap();
    thread::yield_now().unwrap();
    drop(sender);
    assert_eq!(
        waiter.join().unwrap(),
        Ok((
            1,
            ipc::PortPacket {
                key: 44,
                signals: ipc::PEER_CLOSED,
            }
        ))
    );
}
