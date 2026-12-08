// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Local Unix socket connections and record queues.

use super::OpenFileDescription;
use crate::syscall::abi::{ECONNRESET, Errno};
use alloc::{
    collections::{BTreeMap, VecDeque},
    rc::{Rc, Weak},
    vec::Vec,
};
use core::{
    cell::{Cell, RefCell},
    sync::atomic::{AtomicU64, Ordering},
};

const CAPACITY: usize = 64 * 1024;
const DATAGRAM_ENTRY_SIZE: usize = size_of::<Record>();
// dlmalloc stores a size word and rounds allocations to chunks aligned to two words.
const HEAP_HEADER_SIZE: usize = size_of::<usize>();
const HEAP_ALIGNMENT: usize = 2 * HEAP_HEADER_SIZE;
const MIN_HEAP_CHUNK: usize = 4 * HEAP_HEADER_SIZE;
// Allow one full default-sized payload including the queue entry and allocation header.
const DATAGRAM_CAPACITY: usize = CAPACITY + DATAGRAM_ENTRY_SIZE + HEAP_ALIGNMENT;

static NEXT_PAIR: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Kind {
    Stream,
    Datagram,
    SeqPacket,
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(crate) struct Readiness {
    pub readable: bool,
    pub writable: bool,
    pub hangup: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum SendError {
    TooLarge,
    WouldBlock,
    NoMemory,
    Shutdown,
    Denied,
}

/// One endpoint's open state, including its inherited I/O timeouts.
pub(crate) struct SocketPair {
    endpoint: RefCell<Endpoint>,
    connected: Cell<bool>,
    inode: u64,
    address: Address,
    filesystem_node: RefCell<Option<Rc<fs::client::FileConnection>>>,
    abstract_binding: RefCell<Option<AbstractBinding>>,
    peer: RefCell<Option<Address>>,
    listener: RefCell<Option<Listener>>,
    binding: Cell<bool>,
    pub pending_error: Rc<Cell<Option<Errno>>>,
    pub receive_timeout: Cell<Option<u64>>,
    pub send_timeout: Cell<Option<u64>>,
}

pub(crate) enum ConnectError {
    Refused,
    WrongType,
    NoMemory,
}

type Address = Rc<RefCell<Option<Rc<[u8]>>>>;

pub(crate) type SocketKey = (u64, u64);
pub(crate) type SocketRegistry = BTreeMap<SocketKey, Weak<SocketPair>>;
type AbstractKey = (Kind, Rc<[u8]>);
type AbstractNames = RefCell<BTreeMap<AbstractKey, Weak<SocketPair>>>;

#[derive(Default)]
pub(crate) struct AbstractSockets(Rc<AbstractNames>);

struct AbstractBinding {
    names: Weak<AbstractNames>,
    key: AbstractKey,
}

pub(crate) enum BindError {
    Bound,
    Taken,
}

impl AbstractSockets {
    pub fn bind(&self, socket: &Rc<SocketPair>, name: Rc<[u8]>) -> Result<(), BindError> {
        if !socket.begin_bind() {
            return Err(BindError::Bound);
        }
        let key = (socket.kind(), Rc::clone(&name));
        let mut names = self.0.borrow_mut();
        let result = match names.entry(key.clone()) {
            alloc::collections::btree_map::Entry::Occupied(_) => Err(BindError::Taken),
            alloc::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Rc::downgrade(socket));
                *socket.address.borrow_mut() = Some(name);
                *socket.abstract_binding.borrow_mut() = Some(AbstractBinding {
                    names: Rc::downgrade(&self.0),
                    key,
                });
                Ok(())
            }
        };
        socket.end_bind();
        result
    }

    pub fn lookup(&self, kind: Kind, name: Rc<[u8]>) -> Option<Weak<SocketPair>> {
        self.0.borrow().get(&(kind, name)).cloned()
    }
}

impl Drop for AbstractBinding {
    fn drop(&mut self) {
        if let Some(names) = self.names.upgrade() {
            names.borrow_mut().remove(&self.key);
        }
    }
}

struct Listener {
    backlog: usize,
    pending: VecDeque<Rc<SocketPair>>,
    epoch: u64,
}

struct Endpoint {
    pair: Rc<RefCell<Pair>>,
    index: usize,
}

struct Pair {
    id: u64,
    kind: Kind,
    endpoints: [Direction; 2],
}

struct Direction {
    stream: VecDeque<u8>,
    messages: VecDeque<Record>,
    used: usize,
    capacity: usize,
    read_shutdown: bool,
    write_shutdown: bool,
    closed: bool,
    pending_error: Rc<Cell<Option<Errno>>>,
    read_epoch: u64,
    write_epoch: u64,
    pollers: Vec<Weak<PollWake>>,
}

/// A pending operation owns its wake registration while it watches socket endpoints.
pub(crate) struct PollWake {
    pub pid: usize,
    pub queue: Rc<RefCell<Vec<usize>>>,
}

struct Record {
    bytes: Vec<u8>,
    sender: Option<Rc<[u8]>>,
}

impl SocketPair {
    pub fn pair(kind: Kind) -> Result<(Self, Self), ()> {
        let default_capacity = match kind {
            Kind::Stream => CAPACITY,
            Kind::Datagram | Kind::SeqPacket => DATAGRAM_CAPACITY,
        };
        Self::pair_with_capacity(kind, default_capacity)
    }

    pub fn pair_with_capacity(kind: Kind, capacity: usize) -> Result<(Self, Self), ()> {
        let pair = Self::allocate(kind, true, capacity)?;
        let first = Self::with_endpoint(Rc::clone(&pair), 0, true);
        let second = Self::with_endpoint(pair, 1, true);
        *first.peer.borrow_mut() = Some(Rc::clone(&second.address));
        *second.peer.borrow_mut() = Some(Rc::clone(&first.address));
        Ok((first, second))
    }

    pub fn unbound(kind: Kind) -> Result<Self, ()> {
        let default_capacity = match kind {
            Kind::Stream => CAPACITY,
            Kind::Datagram | Kind::SeqPacket => DATAGRAM_CAPACITY,
        };
        Ok(Self::with_endpoint(
            Self::allocate(kind, false, default_capacity)?,
            0,
            false,
        ))
    }

    fn with_endpoint(pair: Rc<RefCell<Pair>>, index: usize, connected: bool) -> Self {
        let inode = pair.borrow().id;
        let pending_error = Rc::clone(&pair.borrow().local(index).pending_error);
        Self {
            endpoint: RefCell::new(Endpoint { pair, index }),
            connected: Cell::new(connected),
            inode,
            address: Rc::new(RefCell::new(None)),
            filesystem_node: RefCell::new(None),
            abstract_binding: RefCell::new(None),
            peer: RefCell::new(None),
            listener: RefCell::new(None),
            binding: Cell::new(false),
            pending_error,
            receive_timeout: Cell::new(None),
            send_timeout: Cell::new(None),
        }
    }

    fn allocate(kind: Kind, connected: bool, capacity: usize) -> Result<Rc<RefCell<Pair>>, ()> {
        let mut id = NEXT_PAIR.load(Ordering::Relaxed);
        loop {
            let next = id.checked_add(1).ok_or(())?;
            match NEXT_PAIR.compare_exchange_weak(id, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(current) => id = current,
            }
        }
        let reserve_stream = connected && kind == Kind::Stream;
        Ok(Rc::new(RefCell::new(Pair {
            id,
            kind,
            endpoints: [
                Direction::with_capacity(kind, reserve_stream, capacity)?,
                Direction::with_capacity(kind, reserve_stream, capacity)?,
            ],
        })))
    }

    pub fn state<'b, 'a>(description: &'b OpenFileDescription<'a>) -> &'b Self {
        let OpenFileDescription::SocketPair { state, .. } = description else {
            unreachable!()
        };
        state
    }

    pub(crate) fn watch_stream_poll(&self, wake: &Rc<PollWake>) -> bool {
        if self.kind() != Kind::Stream {
            return false;
        }
        let endpoint = self.endpoint.borrow();
        let mut pair = endpoint.pair.borrow_mut();
        let pollers = &mut pair.local_mut(endpoint.index).pollers;
        pollers.retain(|poller| poller.strong_count() != 0);
        let weak = Rc::downgrade(wake);
        if pollers.iter().any(|poller| poller.ptr_eq(&weak)) {
            return true;
        }
        if pollers.try_reserve(1).is_err() {
            return false;
        }
        pollers.push(weak);
        true
    }

    pub(crate) fn wake_stream_waiters(&self) {
        let endpoint = self.endpoint.borrow();
        endpoint
            .pair
            .borrow_mut()
            .local_mut(endpoint.index)
            .wake_pollers();
    }

    pub fn connected(&self) -> bool {
        self.connected.get()
    }

    pub fn begin_bind(&self) -> bool {
        self.address.borrow().is_none() && !self.binding.replace(true)
    }

    pub fn end_bind(&self) {
        self.binding.set(false);
    }

    pub fn bind(&self, address: Rc<[u8]>, node: Rc<fs::client::FileConnection>) {
        *self.address.borrow_mut() = Some(address);
        *self.filesystem_node.borrow_mut() = Some(node);
    }

    pub fn address(&self, peer: bool) -> Option<Rc<[u8]>> {
        if peer {
            self.peer.borrow().as_ref()?.borrow().clone()
        } else {
            self.address.borrow().clone()
        }
    }

    pub fn listening(&self) -> bool {
        self.listener.borrow().is_some()
    }

    pub fn listen(&self, backlog: usize) -> bool {
        if self.connected() || self.address.borrow().is_none() {
            return false;
        }
        let mut listener = self.listener.borrow_mut();
        if let Some(listener) = listener.as_mut() {
            listener.backlog = backlog;
        } else {
            *listener = Some(Listener {
                backlog,
                pending: VecDeque::new(),
                epoch: 0,
            });
        }
        true
    }

    pub fn connect(&self, server: &Self) -> Result<bool, ConnectError> {
        let kind = self.kind();
        if kind != server.kind() {
            return Err(ConnectError::WrongType);
        }
        let mut listener = server.listener.borrow_mut();
        let listener = listener.as_mut().ok_or(ConnectError::Refused)?;
        if listener.pending.len() > listener.backlog {
            return Ok(false);
        }
        listener
            .pending
            .try_reserve(1)
            .map_err(|_| ConnectError::NoMemory)?;
        let (client, accepted) = Self::pair(kind).map_err(|()| ConnectError::NoMemory)?;
        client
            .set_capacity(true, self.capacity())
            .map_err(|()| ConnectError::NoMemory)?;
        client
            .set_capacity(false, server.capacity())
            .map_err(|()| ConnectError::NoMemory)?;
        let endpoint = client.endpoint.into_inner();
        endpoint
            .pair
            .borrow_mut()
            .local_mut(endpoint.index)
            .pending_error = Rc::clone(&self.pending_error);
        *self.endpoint.borrow_mut() = endpoint;
        self.connected.set(true);
        *accepted.address.borrow_mut() = server.address(false);
        *self.peer.borrow_mut() = Some(Rc::clone(&accepted.address));
        *accepted.peer.borrow_mut() = Some(Rc::clone(&self.address));
        listener.pending.push_back(Rc::new(accepted));
        listener.epoch = listener.epoch.wrapping_add(1);
        Ok(true)
    }

    pub fn pending_connection(&self) -> Option<Rc<Self>> {
        self.listener.borrow().as_ref()?.pending.front().cloned()
    }

    pub fn pop_connection(&self) {
        let mut listener = self.listener.borrow_mut();
        let listener = listener.as_mut().unwrap();
        listener.pending.pop_front();
        listener.epoch = listener.epoch.wrapping_add(1);
    }

    pub fn kind(&self) -> Kind {
        self.endpoint.borrow().pair.borrow().kind
    }

    pub fn inode(&self) -> u64 {
        self.inode
    }

    pub fn capacity(&self) -> usize {
        let endpoint = self.endpoint.borrow();
        endpoint.pair.borrow().local(endpoint.index).capacity
    }

    pub fn send_capacity(&self) -> usize {
        let endpoint = self.endpoint.borrow();
        endpoint.pair.borrow().peer(endpoint.index).capacity
    }

    pub fn max_message(&self) -> usize {
        let allocation = self.send_capacity().saturating_sub(DATAGRAM_ENTRY_SIZE);
        if allocation < MIN_HEAP_CHUNK {
            0
        } else {
            (allocation / HEAP_ALIGNMENT * HEAP_ALIGNMENT).saturating_sub(HEAP_HEADER_SIZE)
        }
    }

    pub fn free(&self) -> usize {
        let endpoint = self.endpoint.borrow();
        endpoint.pair.borrow().peer(endpoint.index).free()
    }

    pub fn set_capacity(&self, receive: bool, capacity: usize) -> Result<(), ()> {
        let endpoint = self.endpoint.borrow();
        let mut pair = endpoint.pair.borrow_mut();
        let kind = pair.kind;
        let index = if receive {
            endpoint.index
        } else {
            1 - endpoint.index
        };
        let direction = pair.local_mut(index);
        let was_full = direction.free() == 0;
        if self.connected() && kind == Kind::Stream {
            direction
                .stream
                .try_reserve(capacity.saturating_sub(direction.stream.len()))
                .map_err(|_| ())?;
        }
        direction.capacity = capacity;
        direction.write_epoch = direction.write_epoch.wrapping_add(1);
        if was_full && direction.free() != 0 {
            pair.peer_mut(index).wake_pollers();
        }
        Ok(())
    }

    pub fn has_data(&self) -> bool {
        let endpoint = self.endpoint.borrow();
        let pair = endpoint.pair.borrow();
        pair.local(endpoint.index).has_data(pair.kind)
    }

    pub fn available(&self) -> usize {
        let endpoint = self.endpoint.borrow();
        let pair = endpoint.pair.borrow();
        pair.local(endpoint.index).available(pair.kind)
    }

    pub fn read_closed(&self) -> bool {
        let endpoint = self.endpoint.borrow();
        let pair = endpoint.pair.borrow();
        pair.local(endpoint.index).read_shutdown
    }

    /// The peer can no longer write, so reads report end of file after queued data.
    pub fn peer_closed(&self) -> bool {
        let endpoint = self.endpoint.borrow();
        let pair = endpoint.pair.borrow();
        let peer = pair.peer(endpoint.index);
        peer.write_shutdown || peer.closed
    }

    pub fn read_hangup(&self) -> bool {
        match self.kind() {
            Kind::Stream => self.peer_closed(),
            Kind::SeqPacket => self.connected() && (self.read_closed() || self.peer_closed()),
            Kind::Datagram => !self.connected() && self.read_closed(),
        }
    }

    /// The local write side or the peer's read side is shut down.
    pub fn write_broken(&self) -> bool {
        let endpoint = self.endpoint.borrow();
        let pair = endpoint.pair.borrow();
        let local = pair.local(endpoint.index);
        let peer = pair.peer(endpoint.index);
        local.write_shutdown || peer.read_shutdown || peer.closed
    }

    pub fn shutdown(&self, direction: net::Shutdown) {
        let endpoint = self.endpoint.borrow();
        let mut pair = endpoint.pair.borrow_mut();
        match direction {
            net::Shutdown::Read => {
                let local = pair.local_mut(endpoint.index);
                local.read_shutdown = true;
                local.read_epoch = local.read_epoch.wrapping_add(1);
                let peer = pair.peer_mut(endpoint.index);
                peer.write_epoch = peer.write_epoch.wrapping_add(1);
            }
            net::Shutdown::Write => {
                let local = pair.local_mut(endpoint.index);
                local.write_shutdown = true;
                local.write_epoch = local.write_epoch.wrapping_add(1);
                let peer = pair.peer_mut(endpoint.index);
                peer.read_epoch = peer.read_epoch.wrapping_add(1);
            }
            net::Shutdown::Both => {
                let local = pair.local_mut(endpoint.index);
                local.read_shutdown = true;
                local.write_shutdown = true;
                local.read_epoch = local.read_epoch.wrapping_add(1);
                local.write_epoch = local.write_epoch.wrapping_add(1);
                let peer = pair.peer_mut(endpoint.index);
                peer.read_epoch = peer.read_epoch.wrapping_add(1);
                peer.write_epoch = peer.write_epoch.wrapping_add(1);
            }
        }
        pair.local_mut(endpoint.index).wake_pollers();
        pair.peer_mut(endpoint.index).wake_pollers();
    }

    pub fn epochs(&self) -> (u64, u64) {
        if let Some(listener) = self.listener.borrow().as_ref() {
            return (listener.epoch, 0);
        }
        let endpoint = self.endpoint.borrow();
        let pair = endpoint.pair.borrow();
        let local = pair.local(endpoint.index);
        (local.read_epoch, local.write_epoch)
    }

    pub fn readiness(&self) -> Readiness {
        if let Some(listener) = self.listener.borrow().as_ref() {
            return Readiness {
                readable: !listener.pending.is_empty(),
                writable: false,
                hangup: false,
            };
        }
        if !self.connected() {
            let datagram = self.kind() == Kind::Datagram;
            let read_closed = datagram && self.read_closed();
            return Readiness {
                readable: read_closed || (datagram && self.has_data()),
                writable: true,
                hangup: !datagram || (read_closed && self.write_shutdown()),
            };
        }
        let endpoint = self.endpoint.borrow();
        let pair = endpoint.pair.borrow();
        let local = pair.local(endpoint.index);
        let peer = pair.peer(endpoint.index);
        let writable = peer.free()
            >= match pair.kind {
                Kind::Stream => 1,
                Kind::Datagram | Kind::SeqPacket => DATAGRAM_ENTRY_SIZE,
            };
        let write_shutdown = local.write_shutdown || peer.read_shutdown;
        let read_shutdown = local.read_shutdown || peer.write_shutdown;
        let sequenced = pair.kind == Kind::SeqPacket;
        Readiness {
            readable: read_shutdown || local.has_data(pair.kind) || peer.closed,
            writable: if sequenced {
                writable || peer.closed
            } else {
                writable && !write_shutdown && !peer.closed
            },
            hangup: peer.closed
                || if sequenced {
                    read_shutdown && write_shutdown
                } else {
                    peer.read_shutdown && peer.write_shutdown
                },
        }
    }

    pub fn snapshot(&self, count: usize) -> Vec<u8> {
        let endpoint = self.endpoint.borrow();
        let pair = endpoint.pair.borrow();
        let local = pair.local(endpoint.index);
        match pair.kind {
            Kind::Stream => local.stream.iter().copied().take(count).collect(),
            Kind::Datagram | Kind::SeqPacket => {
                local.messages.front().map_or_else(Vec::new, |message| {
                    message.bytes[..count.min(message.bytes.len())].to_vec()
                })
            }
        }
    }

    pub fn read_stream_with<R>(&self, max: usize, f: impl FnOnce(&[u8], &[u8]) -> R) -> R {
        let endpoint = self.endpoint.borrow();
        let pair = endpoint.pair.borrow();
        let local = pair.local(endpoint.index);
        let (a, b) = local.stream.as_slices();
        let first = a.len().min(max);
        let second = b.len().min(max - first);
        f(&a[..first], &b[..second])
    }

    pub fn sender_address(&self) -> Option<Rc<[u8]>> {
        if self.kind() != Kind::Datagram {
            return self.address(true);
        }
        let endpoint = self.endpoint.borrow();
        let pair = endpoint.pair.borrow();
        pair.local(endpoint.index).messages.front()?.sender.clone()
    }

    /// Remove stream bytes or the whole front datagram.
    pub fn consume(&self, count: usize) {
        let endpoint = self.endpoint.borrow();
        let mut pair = endpoint.pair.borrow_mut();
        let kind = pair.kind;
        let was_full = pair.local(endpoint.index).free() == 0;
        let consumed = {
            let local = pair.local_mut(endpoint.index);
            match kind {
                Kind::Stream => {
                    let count = count.min(local.stream.len());
                    local.stream.drain(..count);
                    local.used -= count;
                    count > 0
                }
                Kind::Datagram | Kind::SeqPacket => {
                    if let Some(message) = local.messages.pop_front() {
                        local.used -= datagram_charge(message.bytes.capacity());
                        true
                    } else {
                        false
                    }
                }
            }
        };
        if consumed {
            let writable = was_full && pair.local(endpoint.index).free() != 0;
            let peer = pair.peer_mut(endpoint.index);
            peer.write_epoch = peer.write_epoch.wrapping_add(1);
            if writable {
                peer.wake_pollers();
            }
        }
    }

    pub fn send_stream(&self, bytes: &[u8]) -> usize {
        let endpoint = self.endpoint.borrow();
        let index = endpoint.index;
        let mut pair = endpoint.pair.borrow_mut();
        let peer = pair.peer_mut(index);
        let was_empty = peer.stream.is_empty();
        let count = peer.free().min(bytes.len());
        peer.stream.extend(&bytes[..count]);
        peer.used += count;
        if count > 0 {
            peer.read_epoch = peer.read_epoch.wrapping_add(1);
            if was_empty {
                peer.wake_pollers();
            }
        }
        count
    }

    pub fn send_message(&self, bytes: &mut Vec<u8>) -> Result<(), SendError> {
        let endpoint = self.endpoint.borrow();
        let index = endpoint.index;
        let mut pair = endpoint.pair.borrow_mut();
        pair.peer_mut(index).enqueue(bytes, self.address(false))
    }

    pub fn send_datagram(&self, target: &Self, bytes: &mut Vec<u8>) -> Result<(), SendError> {
        if self.write_shutdown() {
            return Err(SendError::Shutdown);
        }
        let endpoint = target.endpoint.borrow();
        if target.connected() {
            let sender = self.endpoint.borrow();
            if !Rc::ptr_eq(&sender.pair, &endpoint.pair) || sender.index == endpoint.index {
                return Err(SendError::Denied);
            }
        }
        let mut pair = endpoint.pair.borrow_mut();
        let receiver = pair.local_mut(endpoint.index);
        if receiver.read_shutdown {
            return Err(SendError::Shutdown);
        }
        receiver.enqueue(bytes, self.address(false))
    }

    fn write_shutdown(&self) -> bool {
        let endpoint = self.endpoint.borrow();
        endpoint.pair.borrow().local(endpoint.index).write_shutdown
    }
}

fn datagram_charge(capacity: usize) -> usize {
    let allocation = if capacity == 0 {
        0
    } else {
        (capacity + HEAP_HEADER_SIZE)
            .next_multiple_of(HEAP_ALIGNMENT)
            .max(MIN_HEAP_CHUNK)
    };
    DATAGRAM_ENTRY_SIZE + allocation
}

impl Pair {
    fn local(&self, index: usize) -> &Direction {
        &self.endpoints[index]
    }

    fn local_mut(&mut self, index: usize) -> &mut Direction {
        &mut self.endpoints[index]
    }

    fn peer(&self, index: usize) -> &Direction {
        &self.endpoints[1 - index]
    }

    fn peer_mut(&mut self, index: usize) -> &mut Direction {
        &mut self.endpoints[1 - index]
    }
}

impl Direction {
    fn with_capacity(_kind: Kind, reserve_stream: bool, capacity: usize) -> Result<Self, ()> {
        let mut stream = VecDeque::new();
        if reserve_stream {
            stream.try_reserve_exact(capacity).map_err(|_| ())?;
        }
        Ok(Self {
            stream,
            messages: VecDeque::new(),
            used: 0,
            capacity,
            read_shutdown: false,
            write_shutdown: false,
            closed: false,
            pending_error: Rc::new(Cell::new(None)),
            read_epoch: 0,
            write_epoch: 0,
            pollers: Vec::new(),
        })
    }

    fn has_data(&self, kind: Kind) -> bool {
        match kind {
            Kind::Stream => !self.stream.is_empty(),
            Kind::Datagram | Kind::SeqPacket => !self.messages.is_empty(),
        }
    }

    fn available(&self, kind: Kind) -> usize {
        match kind {
            Kind::Stream => self.stream.len(),
            Kind::Datagram | Kind::SeqPacket => {
                self.messages.front().map_or(0, |record| record.bytes.len())
            }
        }
    }

    fn enqueue(&mut self, bytes: &mut Vec<u8>, sender: Option<Rc<[u8]>>) -> Result<(), SendError> {
        let size = datagram_charge(bytes.capacity());
        if size > self.capacity {
            return Err(SendError::TooLarge);
        }
        if self.free() < size {
            return Err(SendError::WouldBlock);
        }
        self.messages
            .try_reserve(1)
            .map_err(|_| SendError::NoMemory)?;
        self.used += size;
        self.messages.push_back(Record {
            bytes: core::mem::take(bytes),
            sender,
        });
        self.read_epoch = self.read_epoch.wrapping_add(1);
        Ok(())
    }

    fn free(&self) -> usize {
        self.capacity.saturating_sub(self.used)
    }

    fn wake_pollers(&mut self) {
        self.pollers.retain(|poller| {
            let Some(poller) = poller.upgrade() else {
                return false;
            };
            poller.queue.borrow_mut().push(poller.pid);
            true
        });
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        let mut pair = self.pair.borrow_mut();
        let kind = pair.kind;
        let local = pair.local_mut(self.index);
        let reset = kind == Kind::SeqPacket && local.has_data(kind);
        local.closed = true;
        if kind == Kind::SeqPacket {
            local.messages.clear();
            local.used = 0;
        }
        let peer = pair.peer_mut(self.index);
        if reset {
            peer.pending_error.set(Some(ECONNRESET));
        }
        peer.read_epoch = peer.read_epoch.wrapping_add(1);
        peer.write_epoch = peer.write_epoch.wrapping_add(1);
        peer.wake_pollers();
    }
}
