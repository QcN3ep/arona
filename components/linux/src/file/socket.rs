// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Shared socket ownership and independent readiness registrations.

use super::OpenFileDescription;
use alloc::{rc::Rc, vec::Vec};
use core::cell::{Cell, RefCell};
use runtime::ipc::{self, WaitItem, WaitMode};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Connection {
    Initial,
    Connecting,
    Connected,
}

pub(crate) struct Socket<'a> {
    pub kind: net::SocketKind,
    pub family: net::AddressFamily,
    pub ipv6_only: Cell<bool>,
    native: RefCell<Option<net::Socket<'a>>>,
    lazy_net: Cell<Option<(&'a net::Client<'a>, u32)>>,
    pub connection: Cell<Connection>,
    failed: Cell<bool>,
    pub received: RefCell<Option<Received>>,
    pub read_eof: Cell<bool>,
    pub receive_timeout: Cell<Option<u64>>,
    pub send_timeout: Cell<Option<u64>>,
    pub local_endpoint: Cell<Option<net::Endpoint>>,
    pub listening_backlog: Cell<Option<usize>>,
    pub fast_listener: RefCell<Option<crate::file::loopback::TcpListenerHandle>>,
    pub fast_stream: RefCell<Option<crate::file::loopback::FastStream>>,
    pub fast_udp: RefCell<Option<crate::file::loopback::UdpInboxHandle>>,
    pub fast_udp_peer: Cell<Option<net::Endpoint>>,
    pub reuse_addr: Cell<bool>,
    pub keep_alive: Cell<bool>,
    pub tcp_nodelay: Cell<bool>,
    pub ipv6_v6only: Cell<bool>,
    pub sndbuf: Cell<u32>,
    pub rcvbuf: Cell<u32>,
    pub keep_idle: Cell<u32>,
    pub keep_interval: Cell<u32>,
    pub keep_count: Cell<u32>,
}

pub(crate) struct Received {
    pub data: net::Data,
    pub offset: usize,
}

/// A syscall owns the native request only while an attempt is in flight.
pub(crate) struct Lease<'a> {
    description: Rc<OpenFileDescription<'a>>,
    pub native: Option<net::Socket<'a>>,
    pub recovering: bool,
}

#[derive(Default)]
pub(crate) struct Watch {
    registration: Option<net::PendingSubscription>,
    subscription: Option<net::Subscription>,
    snapshot: Option<net::PendingReadiness>,
    state: Option<net::Readiness>,
    last_state: Option<net::Readiness>,
    refresh: Cell<bool>,
    read_epoch: u64,
    write_epoch: u64,
}

impl<'a> Socket<'a> {
    pub fn new(native: net::Socket<'a>, connected: bool) -> Self {
        Self {
            kind: native.kind(),
            family: native.family(),
            ipv6_only: Cell::new(true),
            native: RefCell::new(Some(native)),
            lazy_net: Cell::new(None),
            connection: Cell::new(if connected {
                Connection::Connected
            } else {
                Connection::Initial
            }),
            failed: Cell::new(false),
            received: RefCell::new(None),
            read_eof: Cell::new(false),
            receive_timeout: Cell::new(None),
            send_timeout: Cell::new(None),
            local_endpoint: Cell::new(None),
            listening_backlog: Cell::new(None),
            fast_listener: RefCell::new(None),
            fast_stream: RefCell::new(None),
            fast_udp: RefCell::new(None),
            fast_udp_peer: Cell::new(None),
            reuse_addr: Cell::new(false),
            keep_alive: Cell::new(false),
            tcp_nodelay: Cell::new(false),
            ipv6_v6only: Cell::new(true),
            sndbuf: Cell::new(512 * 1024),
            rcvbuf: Cell::new(512 * 1024),
            keep_idle: Cell::new(7200),
            keep_interval: Cell::new(75),
            keep_count: Cell::new(9),
        }
    }

    pub fn new_lazy(
        family: net::AddressFamily,
        kind: net::SocketKind,
        client: &'a net::Client<'a>,
        euid: u32,
    ) -> Self {
        Self {
            kind,
            family,
            ipv6_only: Cell::new(true),
            native: RefCell::new(None),
            lazy_net: Cell::new(Some((client, euid))),
            connection: Cell::new(Connection::Initial),
            failed: Cell::new(false),
            received: RefCell::new(None),
            read_eof: Cell::new(false),
            receive_timeout: Cell::new(None),
            send_timeout: Cell::new(None),
            local_endpoint: Cell::new(None),
            listening_backlog: Cell::new(None),
            fast_listener: RefCell::new(None),
            fast_stream: RefCell::new(None),
            fast_udp: RefCell::new(None),
            fast_udp_peer: Cell::new(None),
            reuse_addr: Cell::new(false),
            keep_alive: Cell::new(false),
            tcp_nodelay: Cell::new(false),
            ipv6_v6only: Cell::new(true),
            sndbuf: Cell::new(512 * 1024),
            rcvbuf: Cell::new(512 * 1024),
            keep_idle: Cell::new(7200),
            keep_interval: Cell::new(75),
            keep_count: Cell::new(9),
        }
    }

    pub fn is_lazy(&self) -> bool {
        self.lazy_net.get().is_some()
    }

    pub fn clear_lazy(&self) {
        self.lazy_net.set(None);
    }

    pub fn new_fast_stream(
        family: net::AddressFamily,
        stream: crate::file::loopback::FastStream,
    ) -> Self {
        Self {
            kind: net::SocketKind::Tcp,
            family,
            ipv6_only: Cell::new(true),
            native: RefCell::new(None),
            lazy_net: Cell::new(None),
            connection: Cell::new(Connection::Connected),
            failed: Cell::new(false),
            received: RefCell::new(None),
            read_eof: Cell::new(false),
            receive_timeout: Cell::new(None),
            send_timeout: Cell::new(None),
            local_endpoint: Cell::new(Some(stream.local)),
            listening_backlog: Cell::new(None),
            fast_listener: RefCell::new(None),
            fast_stream: RefCell::new(Some(stream)),
            fast_udp: RefCell::new(None),
            fast_udp_peer: Cell::new(None),
            reuse_addr: Cell::new(false),
            keep_alive: Cell::new(false),
            tcp_nodelay: Cell::new(false),
            ipv6_v6only: Cell::new(true),
            sndbuf: Cell::new(512 * 1024),
            rcvbuf: Cell::new(512 * 1024),
            keep_idle: Cell::new(7200),
            keep_interval: Cell::new(75),
            keep_count: Cell::new(9),
        }
    }

    pub fn ensure_fast_registered(&self, loopback: &Rc<RefCell<crate::file::loopback::Table>>) {
        if let Some(ep) = self.local_endpoint.get()
            && ep.port != 0
        {
            if self.kind == net::SocketKind::Tcp {
                if let Some(backlog) = self.listening_backlog.get()
                    && self.fast_listener.borrow().is_none()
                {
                    let listener = crate::file::loopback::Table::register_tcp_listener(
                        loopback,
                        self.family,
                        ep,
                        self.ipv6_only.get(),
                        backlog,
                    );
                    *self.fast_listener.borrow_mut() = Some(listener);
                }
            } else if self.kind == net::SocketKind::Udp && self.fast_udp.borrow().is_none() {
                let inbox = crate::file::loopback::Table::register_udp(
                    loopback,
                    self.family,
                    ep,
                    self.ipv6_only.get(),
                    self.rcvbuf.get() as usize,
                );
                *self.fast_udp.borrow_mut() = Some(inbox);
            }
        }
    }

    pub fn acquire(
        description: &Rc<OpenFileDescription<'a>>,
    ) -> Result<Option<Lease<'a>>, net::Error> {
        let state = Self::state(description);
        if state.failed.get() {
            return Err(net::Error::Unavailable);
        }
        if let Some(native) = state.native.borrow_mut().take() {
            return Ok(Some(Lease {
                recovering: native.has_pending(),
                native: Some(native),
                description: Rc::clone(description),
            }));
        }
        if let Some((client, euid)) = state.lazy_net.take() {
            let native = client.start_socket_in_as(state.kind, state.family, euid)?;
            return Ok(Some(Lease {
                recovering: native.has_pending(),
                native: Some(native),
                description: Rc::clone(description),
            }));
        }
        Ok(None)
    }

    pub fn state<'b>(description: &'b OpenFileDescription<'a>) -> &'b Self {
        let OpenFileDescription::Socket { state, .. } = description else {
            unreachable!()
        };
        state
    }

    pub fn readable(&self) -> bool {
        self.received.borrow().is_some()
    }
}

impl Lease<'_> {
    pub fn fail(&mut self) {
        Socket::state(&self.description).failed.set(true);
        self.native = None;
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        // An abandoned attempt is drained by the next owner before issuing new I/O.
        *Socket::state(&self.description).native.borrow_mut() = self.native.take();
    }
}

impl Watch {
    pub fn invalidate(&mut self) {
        self.state = None;
    }

    pub fn epochs(&self) -> (u64, u64) {
        (self.read_epoch, self.write_epoch)
    }

    fn record_transition(&mut self, next: net::Readiness) {
        let prev = self.last_state.replace(next);
        self.state = Some(next);
        let Some(prev) = prev else {
            if next.readable || next.read_closed || next.error || next.closed {
                self.read_epoch = self.read_epoch.wrapping_add(1);
            }
            if next.writable || next.write_closed || next.error || next.closed {
                self.write_epoch = self.write_epoch.wrapping_add(1);
            }
            return;
        };
        if (!prev.readable && next.readable)
            || (!prev.read_closed && next.read_closed)
            || (!prev.error && next.error)
            || (!prev.closed && next.closed)
        {
            self.read_epoch = self.read_epoch.wrapping_add(1);
        }
        if (!prev.writable && next.writable)
            || (!prev.write_closed && next.write_closed)
            || (!prev.error && next.error)
            || (!prev.closed && next.closed)
        {
            self.write_epoch = self.write_epoch.wrapping_add(1);
        }
    }

    pub fn poll(&mut self, socket: &Socket<'_>) -> Result<Option<net::Readiness>, net::Error> {
        if socket.failed.get() {
            self.read_epoch = self.read_epoch.wrapping_add(1);
            self.write_epoch = self.write_epoch.wrapping_add(1);
            return Err(net::Error::Unavailable);
        }
        if self.subscription.is_none() {
            if self.registration.is_none() {
                if socket.native.borrow().is_none()
                    && let Some((client, euid)) = socket.lazy_net.take()
                {
                    let native = client.start_socket_in_as(socket.kind, socket.family, euid)?;
                    *socket.native.borrow_mut() = Some(native);
                }
                let native = socket.native.borrow();
                let Some(native) = native.as_ref() else {
                    return Ok(None);
                };
                self.registration = Some(native.start_subscribe()?);
            }
            match self.registration.as_mut().unwrap().try_complete() {
                Err(net::Error::WouldBlock) => return Ok(None),
                result => {
                    let (subscription, initial) = result?;
                    self.registration = None;
                    self.subscription = Some(subscription);
                    self.record_transition(initial);
                }
            }
        }
        let subscription = self.subscription.as_ref().unwrap();
        if self.refresh.replace(false) {
            self.state = None;
        }
        if self.snapshot.is_none() {
            match ipc::wait_many(
                &[
                    WaitItem::new(subscription.channel(), ipc::PEER_CLOSED),
                    WaitItem::new(subscription.event(), 1),
                ],
                WaitMode::Poll,
            ) {
                Ok(ready) if ready.index == 0 => {
                    self.read_epoch = self.read_epoch.wrapping_add(1);
                    self.write_epoch = self.write_epoch.wrapping_add(1);
                    return Err(net::Error::Unavailable);
                }
                Ok(_) => self.state = None,
                Err(runtime::Error::Kernel(runtime::KernelError::WouldBlock)) => {}
                Err(error) => return Err(error.into()),
            }
            if self.state.is_none() {
                self.snapshot = Some(subscription.start_snapshot()?);
            }
        }
        if let Some(snapshot) = &mut self.snapshot {
            match snapshot.try_complete() {
                Err(net::Error::WouldBlock) => return Ok(None),
                result => {
                    let next = result?;
                    self.snapshot = None;
                    self.record_transition(next);
                }
            }
        }
        Ok(self.state)
    }

    pub fn waits<'a>(&'a self, items: &mut Vec<WaitItem<'a>>) {
        if let Some(registration) = &self.registration {
            items.push(WaitItem::new(registration.call(), ipc::READABLE));
        }
        if let Some(snapshot) = &self.snapshot {
            items.push(WaitItem::new(snapshot.call(), ipc::READABLE));
        }
        if let Some(subscription) = &self.subscription {
            // wait_many consumes Event notifications. Refresh after the dispatcher wakes.
            if self.snapshot.is_none() {
                self.refresh.set(true);
            }
            items.push(WaitItem::new(subscription.channel(), ipc::PEER_CLOSED));
            items.push(WaitItem::new(subscription.event(), 1));
        }
    }
}
