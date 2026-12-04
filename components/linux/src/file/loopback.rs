// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! In-process fast loopback TCP and UDP sockets.

use super::socketpair::{Kind, SocketPair};
use alloc::{collections::VecDeque, rc::Rc, vec::Vec};
use core::cell::{Cell, RefCell};

pub(crate) struct Table {
    next_id: u64,
    next_port: u16,
    pub tcp_listeners: Vec<Rc<RefCell<TcpListener>>>,
    pub udp_inboxes: Vec<Rc<RefCell<UdpInbox>>>,
    free_udp_bufs: Vec<Vec<u8>>,
    recently_closed_tcp: Vec<(u16, u64)>,
}

impl Default for Table {
    fn default() -> Self {
        Self {
            next_id: 1,
            next_port: 49152,
            tcp_listeners: Vec::new(),
            udp_inboxes: Vec::new(),
            free_udp_bufs: Vec::new(),
            recently_closed_tcp: Vec::new(),
        }
    }
}

pub(crate) struct FastStream {
    pub pair: SocketPair,
    pub local: net::Endpoint,
    pub peer: net::Endpoint,
    pub reset_in: Rc<Cell<bool>>,
    pub reset_out: Rc<Cell<bool>>,
}

impl Drop for FastStream {
    fn drop(&mut self) {
        if self.pair.has_data() && !self.pair.read_closed() {
            self.reset_out.set(true);
        }
    }
}

impl FastStream {
    pub fn is_reset(&self) -> bool {
        self.reset_in.get()
    }

    pub fn take_reset(&self) -> bool {
        self.reset_in.replace(false)
    }
}

pub(crate) struct Accepted {
    pub stream: FastStream,
    pub peer: net::Endpoint,
}

pub(crate) struct TcpListener {
    pub id: u64,
    pub family: net::AddressFamily,
    pub local: net::Endpoint,
    pub ipv6_only: bool,
    pub backlog: usize,
    pub pending: VecDeque<Accepted>,
    pub closed: bool,
    pub accept_epoch: u64,
}

pub(crate) struct TcpListenerHandle {
    table: Rc<RefCell<Table>>,
    inner: Rc<RefCell<TcpListener>>,
}

impl Drop for TcpListenerHandle {
    fn drop(&mut self) {
        let (id, port) = {
            let mut inner = self.inner.borrow_mut();
            inner.closed = true;
            (inner.id, inner.local.port)
        };
        if let Ok(mut table) = self.table.try_borrow_mut() {
            table.tcp_listeners.retain(|l| l.borrow().id != id);
            let now = runtime::thread::now_ns().unwrap_or(0);
            table.record_closed_tcp(port, now);
        }
    }
}

impl TcpListenerHandle {
    pub fn pop_accept(&self) -> Option<Accepted> {
        let mut inner = self.inner.borrow_mut();
        let item = inner.pending.pop_front()?;
        inner.accept_epoch = inner.accept_epoch.wrapping_add(1);
        Some(item)
    }

    pub fn has_pending(&self) -> bool {
        !self.inner.borrow().pending.is_empty()
    }

    pub fn set_backlog(&self, backlog: usize) {
        self.inner.borrow_mut().backlog = backlog.max(16);
    }

    pub fn accept_epoch(&self) -> u64 {
        self.inner.borrow().accept_epoch
    }
}

pub(crate) struct UdpInbox {
    pub id: u64,
    pub family: net::AddressFamily,
    pub local: net::Endpoint,
    pub ipv6_only: bool,
    pub queue: VecDeque<(net::Endpoint, Vec<u8>)>,
    pub used: usize,
    pub capacity: usize,
    pub closed: bool,
    pub read_epoch: u64,
    pub connected_peer: Option<net::Endpoint>,
}

pub(crate) struct UdpInboxHandle {
    table: Rc<RefCell<Table>>,
    inner: Rc<RefCell<UdpInbox>>,
}

impl Drop for UdpInboxHandle {
    fn drop(&mut self) {
        let id = self.inner.borrow().id;
        self.inner.borrow_mut().closed = true;
        if let Ok(mut table) = self.table.try_borrow_mut() {
            table.udp_inboxes.retain(|u| u.borrow().id != id);
        }
    }
}

impl UdpInboxHandle {
    pub fn local(&self) -> net::Endpoint {
        self.inner.borrow().local
    }

    pub fn has_pending(&self) -> bool {
        !self.inner.borrow().queue.is_empty()
    }

    pub fn read_epoch(&self) -> u64 {
        self.inner.borrow().read_epoch
    }

    pub fn peek_with<R>(&self, f: impl FnOnce(net::Endpoint, &[u8]) -> R) -> Option<R> {
        let inbox = self.inner.borrow();
        let (src, data) = inbox.queue.front()?;
        Some(f(*src, data))
    }

    pub fn discard(&self) {
        let data = {
            let mut inbox = self.inner.borrow_mut();
            if let Some((_, data)) = inbox.queue.pop_front() {
                inbox.used = inbox.used.saturating_sub(data.len());
                Some(data)
            } else {
                None
            }
        };
        if let Some(data) = data
            && let Ok(mut table) = self.table.try_borrow_mut()
        {
            table.recycle_udp_buf(data);
        }
    }

    pub fn set_capacity(&self, capacity: usize) {
        self.inner.borrow_mut().capacity = capacity;
    }

    pub fn set_peer(&self, peer: Option<net::Endpoint>) {
        self.inner.borrow_mut().connected_peer = peer;
    }
}

pub(crate) fn matches(
    _bound_family: net::AddressFamily,
    bound: net::Endpoint,
    ipv6_only: bool,
    dst: net::Endpoint,
) -> bool {
    if !crate::syscall::socket::address::is_loopback(dst.address) {
        return false;
    }
    if bound.port == 0 || bound.port != dst.port {
        return false;
    }
    match (bound.address, dst.address) {
        (net::IpAddr::V4(b), net::IpAddr::V4(d)) => b.is_unspecified() || b == d,
        (net::IpAddr::V6(b), net::IpAddr::V6(d)) => {
            if b.is_unspecified() {
                true
            } else if let Some(mapped) = b.to_ipv4_mapped() {
                mapped.is_unspecified() || Some(mapped) == d.to_ipv4_mapped()
            } else {
                b == d
            }
        }
        (net::IpAddr::V6(b), net::IpAddr::V4(d)) => {
            if ipv6_only {
                false
            } else if b.is_unspecified() {
                true
            } else if let Some(mapped) = b.to_ipv4_mapped() {
                mapped.is_unspecified() || mapped == d
            } else {
                false
            }
        }
        (net::IpAddr::V4(b), net::IpAddr::V6(d)) => {
            if let Some(mapped) = d.to_ipv4_mapped() {
                b.is_unspecified() || b == mapped
            } else {
                false
            }
        }
    }
}

fn map_addr_for_family(family: net::AddressFamily, addr: net::IpAddr) -> net::IpAddr {
    match (family, addr) {
        (net::AddressFamily::Ipv6, net::IpAddr::V4(v4)) => net::IpAddr::V6(v4.to_ipv6_mapped()),
        (net::AddressFamily::Ipv4, net::IpAddr::V6(v6)) => {
            v6.to_ipv4_mapped().map_or(addr, net::IpAddr::V4)
        }
        _ => addr,
    }
}

impl Table {
    pub fn take_udp_buf(&mut self, len: usize) -> Vec<u8> {
        if let Some(idx) = self.free_udp_bufs.iter().position(|b| b.capacity() >= len) {
            self.free_udp_bufs.swap_remove(idx)
        } else {
            Vec::new()
        }
    }

    pub fn recycle_udp_buf(&mut self, mut buf: Vec<u8>) {
        if self.free_udp_bufs.len() < 16 && (1024..=65536).contains(&buf.capacity()) {
            buf.clear();
            self.free_udp_bufs.push(buf);
        }
    }

    fn prune_closed_tcp(&mut self, now_ns: u64) {
        self.recently_closed_tcp
            .retain(|&(_, closed_at)| now_ns.saturating_sub(closed_at) <= 100_000_000);
    }

    pub fn record_closed_tcp(&mut self, port: u16, now_ns: u64) {
        self.prune_closed_tcp(now_ns);
        self.recently_closed_tcp.retain(|&(p, _)| p != port);
        if self.recently_closed_tcp.len() >= 16 {
            self.recently_closed_tcp.remove(0);
        }
        self.recently_closed_tcp.push((port, now_ns));
    }

    pub fn was_recently_listening(&mut self, port: u16, now_ns: u64) -> bool {
        self.prune_closed_tcp(now_ns);
        self.recently_closed_tcp.iter().any(|&(p, _)| p == port)
    }

    pub fn register_tcp_listener(
        table: &Rc<RefCell<Self>>,
        family: net::AddressFamily,
        mut local: net::Endpoint,
        ipv6_only: bool,
        backlog: usize,
    ) -> TcpListenerHandle {
        let mut t = table.borrow_mut();
        if local.port == 0 {
            local.port = t.allocate_port();
        }
        let id = t.next_id;
        t.next_id = t.next_id.wrapping_add(1);
        let inner = Rc::new(RefCell::new(TcpListener {
            id,
            family,
            local,
            ipv6_only,
            backlog: backlog.max(16),
            pending: VecDeque::new(),
            closed: false,
            accept_epoch: 0,
        }));
        t.tcp_listeners.push(Rc::clone(&inner));
        TcpListenerHandle {
            table: Rc::clone(table),
            inner,
        }
    }

    pub fn allocate_port(&mut self) -> u16 {
        let start = self.next_port;
        loop {
            let p = self.next_port;
            self.next_port = if p >= 65000 { 49152 } else { p + 1 };
            let busy = self
                .tcp_listeners
                .iter()
                .any(|l| l.borrow().local.port == p)
                || self.udp_inboxes.iter().any(|u| u.borrow().local.port == p);
            if !busy {
                return p;
            }
            if self.next_port == start {
                return start;
            }
        }
    }

    pub fn connect_tcp(
        &mut self,
        _family: net::AddressFamily,
        client_local: Option<net::Endpoint>,
        dst: net::Endpoint,
    ) -> Option<Result<FastStream, ()>> {
        let listener_rc = self
            .tcp_listeners
            .iter()
            .find(|l| {
                let l_ref = l.borrow();
                matches(l_ref.family, l_ref.local, l_ref.ipv6_only, dst) && !l_ref.closed
            })
            .map(Rc::clone)?;
        if listener_rc.borrow().pending.len() >= listener_rc.borrow().backlog {
            return Some(Err(()));
        }
        let client_port = match client_local {
            Some(ep) if ep.port != 0 => ep.port,
            _ => self.allocate_port(),
        };
        let mut listener = listener_rc.borrow_mut();
        let (client_pair, server_pair) =
            SocketPair::pair_with_capacity(Kind::Stream, 512 * 1024).ok()?;
        let client_ip = match client_local.map(|ep| ep.address) {
            Some(net::IpAddr::V4(ip)) if ip.is_unspecified() => match dst.address {
                net::IpAddr::V4(d) => net::IpAddr::V4(d),
                net::IpAddr::V6(d) => match d.to_ipv4_mapped() {
                    Some(m) => net::IpAddr::V4(m),
                    None => net::IpAddr::V4(net::Ipv4Addr::LOCALHOST),
                },
            },
            Some(ip) => ip,
            None => match dst.address {
                net::IpAddr::V4(_) => net::IpAddr::V4(net::Ipv4Addr::LOCALHOST),
                net::IpAddr::V6(_) => net::IpAddr::V6(net::Ipv6Addr::LOCALHOST),
            },
        };
        let server_ip = match dst.address {
            net::IpAddr::V4(ip) if ip.is_unspecified() => net::IpAddr::V4(net::Ipv4Addr::LOCALHOST),
            net::IpAddr::V6(ip) if ip.is_unspecified() => net::IpAddr::V6(net::Ipv6Addr::LOCALHOST),
            ip => ip,
        };
        let client_endpoint = net::Endpoint {
            address: client_ip,
            port: client_port,
        };
        let server_endpoint = net::Endpoint {
            address: server_ip,
            port: dst.port,
        };

        let client_reset = Rc::new(Cell::new(false));
        let server_reset = Rc::new(Cell::new(false));
        let client_stream = FastStream {
            pair: client_pair,
            local: client_endpoint,
            peer: server_endpoint,
            reset_in: Rc::clone(&client_reset),
            reset_out: Rc::clone(&server_reset),
        };
        let server_local = net::Endpoint {
            address: map_addr_for_family(listener.family, server_ip),
            port: dst.port,
        };
        let server_peer = net::Endpoint {
            address: map_addr_for_family(listener.family, client_ip),
            port: client_port,
        };
        let server_stream = FastStream {
            pair: server_pair,
            local: server_local,
            peer: server_peer,
            reset_in: Rc::clone(&server_reset),
            reset_out: Rc::clone(&client_reset),
        };
        listener.pending.push_back(Accepted {
            stream: server_stream,
            peer: server_peer,
        });
        listener.accept_epoch = listener.accept_epoch.wrapping_add(1);
        Some(Ok(client_stream))
    }

    pub fn register_udp(
        table: &Rc<RefCell<Self>>,
        family: net::AddressFamily,
        local: net::Endpoint,
        ipv6_only: bool,
        capacity: usize,
    ) -> UdpInboxHandle {
        let mut t = table.borrow_mut();
        let id = t.next_id;
        t.next_id = t.next_id.wrapping_add(1);
        let inner = Rc::new(RefCell::new(UdpInbox {
            id,
            family,
            local,
            ipv6_only,
            queue: VecDeque::new(),
            used: 0,
            capacity,
            closed: false,
            read_epoch: 0,
            connected_peer: None,
        }));
        t.udp_inboxes.push(Rc::clone(&inner));
        UdpInboxHandle {
            table: Rc::clone(table),
            inner,
        }
    }

    pub fn register_ephemeral_udp(
        table: &Rc<RefCell<Self>>,
        family: net::AddressFamily,
        ipv6_only: bool,
        capacity: usize,
    ) -> UdpInboxHandle {
        let port = table.borrow_mut().allocate_port();
        let address = match family {
            net::AddressFamily::Ipv4 => net::IpAddr::V4(net::Ipv4Addr::LOCALHOST),
            net::AddressFamily::Ipv6 => net::IpAddr::V6(net::Ipv6Addr::LOCALHOST),
        };
        let local = net::Endpoint { address, port };
        Self::register_udp(table, family, local, ipv6_only, capacity)
    }

    pub fn has_udp_target(&self, dst: net::Endpoint) -> bool {
        self.udp_inboxes.iter().any(|u| {
            let u_ref = u.borrow();
            matches(u_ref.family, u_ref.local, u_ref.ipv6_only, dst) && !u_ref.closed
        })
    }

    pub fn send_udp(&self, mut src: net::Endpoint, dst: net::Endpoint, payload: Vec<u8>) -> bool {
        src.address = match src.address {
            net::IpAddr::V4(v4) if v4.is_unspecified() => net::IpAddr::V4(net::Ipv4Addr::LOCALHOST),
            net::IpAddr::V6(v6) if v6.is_unspecified() => match dst.address {
                net::IpAddr::V4(_) => net::IpAddr::V4(net::Ipv4Addr::LOCALHOST),
                net::IpAddr::V6(d) if d.to_ipv4_mapped().is_some() => {
                    net::IpAddr::V6(net::Ipv4Addr::LOCALHOST.to_ipv6_mapped())
                }
                _ => net::IpAddr::V6(net::Ipv6Addr::LOCALHOST),
            },
            addr => addr,
        };
        let inbox_rc = self
            .udp_inboxes
            .iter()
            .find(|u| {
                let u_ref = u.borrow();
                !u_ref.closed
                    && matches(u_ref.family, u_ref.local, u_ref.ipv6_only, dst)
                    && u_ref.connected_peer.is_some_and(|p| {
                        p.port == src.port
                            && map_addr_for_family(u_ref.family, src.address) == p.address
                    })
            })
            .or_else(|| {
                self.udp_inboxes.iter().find(|u| {
                    let u_ref = u.borrow();
                    !u_ref.closed
                        && matches(u_ref.family, u_ref.local, u_ref.ipv6_only, dst)
                        && u_ref.connected_peer.is_none()
                })
            });
        let inbox_rc = match inbox_rc {
            Some(i) => i,
            None => return false,
        };
        let mut inbox = inbox_rc.borrow_mut();
        if inbox.used + payload.len() <= inbox.capacity {
            src.address = map_addr_for_family(inbox.family, src.address);
            inbox.used += payload.len();
            inbox.queue.push_back((src, payload));
            inbox.read_epoch = inbox.read_epoch.wrapping_add(1);
        }
        true
    }
}
