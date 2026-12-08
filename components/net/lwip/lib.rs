// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! lwIP in a native Arona program, with owned sockets and IP endpoints.
//!
//! Available with `baremetal` on native `target_os = "none"` targets.
//! Initialize once with device entropy before creating sockets. Each socket has
//! exclusive C API access through mutable methods and can move between threads.
//! I/O is nonblocking; initialization and local protocol dispatch can sleep.
//! Shutdown and close run on a shared worker with exclusive socket ownership.
//! The stack and its protocol thread live until the program exits.

#![no_std]
#![cfg(all(feature = "baremetal", target_os = "none"))]
#![feature(allocator_api, thread_local)]

extern crate alloc;

mod ffi;
mod readiness;
mod teardown;
pub use readiness::{Readiness, Subscription};
pub use teardown::{PendingClose, PendingShutdown};
mod memory;
mod random;
mod sys;

use alloc::{sync::Arc, vec::Vec};
pub use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use core::{
    cell::Cell,
    marker::PhantomData,
    sync::atomic::{AtomicU8, Ordering},
};
use teardown::Shared;

static STATE: AtomicU8 = AtomicU8::new(0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    WouldBlock,
    InProgress,
    AddressInUse,
    ConnectionRefused,
    ConnectionReset,
    NotConnected,
    NoMemory,
    InvalidArgument,
    AlreadyInitialized,
    Runtime(runtime::Error),
    Other(i32),
}

impl From<runtime::Error> for Error {
    fn from(error: runtime::Error) -> Self {
        match error {
            runtime::Error::Kernel(runtime::KernelError::NoMemory) => Self::NoMemory,
            runtime::Error::Kernel(runtime::KernelError::WouldBlock) => Self::WouldBlock,
            error => Self::Runtime(error),
        }
    }
}

impl Error {
    fn last() -> Self {
        // SAFETY: The port returns the calling thread's errno value.
        match unsafe { ffi::arona_lwip_last_error() } {
            11 => Self::WouldBlock,
            115 | 114 => Self::InProgress,
            98 => Self::AddressInUse,
            111 => Self::ConnectionRefused,
            104 => Self::ConnectionReset,
            107 => Self::NotConnected,
            12 | 105 => Self::NoMemory,
            22 => Self::InvalidArgument,
            error => Self::Other(error),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AddressFamily {
    Ipv4,
    Ipv6,
}

/// An IP address and a host-order port, independent of C socket layouts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Endpoint {
    pub address: IpAddr,
    pub port: u16,
}

impl Endpoint {
    pub const fn loopback(port: u16) -> Self {
        Self {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port,
        }
    }
    pub const fn loopback_v6(port: u16) -> Self {
        Self {
            address: IpAddr::V6(Ipv6Addr::LOCALHOST),
            port,
        }
    }
    pub const fn family(self) -> AddressFamily {
        match self.address {
            IpAddr::V4(_) => AddressFamily::Ipv4,
            IpAddr::V6(_) => AddressFamily::Ipv6,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SocketKind {
    Tcp,
    Udp,
}

/// One interface snapshot taken from the lwIP interface list.
///
/// `flags` uses [`Interface::UP`], [`Interface::LINK_UP`], and
/// [`Interface::BROADCAST`]. `netmask` and `gateway` are zero when unset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Interface {
    pub name: [u8; 2],
    pub flags: u8,
    pub ipv4: Option<Ipv4Addr>,
    pub netmask: Ipv4Addr,
    pub gateway: Ipv4Addr,
    pub mtu: u16,
    pub index: u8,
}

impl Interface {
    pub const UP: u8 = 1;
    pub const LINK_UP: u8 = 2;
    pub const BROADCAST: u8 = 4;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OptionName {
    ReuseAddress,
    NoDelay,
    KeepAlive,
    KeepIdle,
    KeepInterval,
    KeepCount,
    ReceiveBuffer,
    SendBuffer,
    /// IPv6-only mode. The value is one and cannot be disabled.
    Ipv6Only,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Shutdown {
    Read,
    Write,
    Both,
}

/// Access to the single stack instance in this program.
pub struct Stack {
    _private: (),
}

impl Stack {
    /// Seed the CSPRNG and start the protocol thread, waiting for initialization.
    ///
    /// `seed` must contain 32 unpredictable bytes obtained from the device RNG.
    /// Initialization is attempted once; after a startup failure, restart the
    /// program. No interface can be exposed before initialization succeeds.
    pub fn initialize(seed: [u8; 32]) -> Result<Self, Error> {
        STATE
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| Error::AlreadyInitialized)?;
        // SAFETY: seed is readable for the call, and this thread owns startup.
        let result = unsafe { ffi::arona_lwip_start(seed.as_ptr()) };
        if result != 0 {
            return Err(Error::NoMemory);
        }
        STATE.store(2, Ordering::Release);
        Ok(Self { _private: () })
    }

    /// Reserve the observer before creating the socket, so allocation failure
    /// cannot leave a socket without its dispatcher notification resources.
    pub fn socket_with_subscription(
        &self,
        kind: SocketKind,
        family: AddressFamily,
    ) -> Result<(Socket, Subscription), Error> {
        let shared = Shared::new(kind, family)?;
        let subscription = Subscription::new(Arc::clone(&shared))?;
        // SAFETY: Startup completed and shared owns preallocated socket state.
        let fd = unsafe {
            ffi::arona_lwip_socket(
                match kind {
                    SocketKind::Tcp => 1,
                    SocketKind::Udp => 2,
                },
                match family {
                    AddressFamily::Ipv4 => 4,
                    AddressFamily::Ipv6 => 6,
                },
            )
        };
        Ok((Socket::from_result(fd, shared)?, subscription))
    }

    /// Snapshot the configured interfaces through the lwIP core thread.
    pub fn devices(&self) -> Result<Vec<Interface>, Error> {
        // SAFETY: Startup completed; a null output with zero capacity only
        // requests the interface count.
        let count = unsafe { ffi::arona_lwip_devices(core::ptr::null_mut(), 0) };
        if count < 0 {
            return Err(Error::Other(count));
        }
        let count = usize::try_from(count).map_err(|_| Error::InvalidArgument)?;
        let mut devices = Vec::new();
        devices
            .try_reserve_exact(count)
            .map_err(|_| Error::NoMemory)?;
        if count == 0 {
            return Ok(devices);
        }
        let mut records = Vec::new();
        records
            .try_reserve_exact(count)
            .map_err(|_| Error::NoMemory)?;
        records.resize(count, ffi::Device::empty());
        let capacity = i32::try_from(count).map_err(|_| Error::InvalidArgument)?;
        // SAFETY: records owns writable storage for capacity Device records.
        let written = unsafe { ffi::arona_lwip_devices(records.as_mut_ptr(), capacity) };
        if written < 0 {
            return Err(Error::Other(written));
        }
        let written = usize::try_from(written)
            .map_err(|_| Error::InvalidArgument)?
            .min(count);
        devices.extend(
            records[..written]
                .iter()
                .copied()
                .map(ffi::Device::interface),
        );
        Ok(devices)
    }

    pub fn socket(&self, kind: SocketKind) -> Result<Socket, Error> {
        self.socket_in(kind, AddressFamily::Ipv4)
    }

    pub fn socket_in(&self, kind: SocketKind, family: AddressFamily) -> Result<Socket, Error> {
        let shared = Shared::new(kind, family)?;
        // SAFETY: Initialization completed; the bridge returns a fresh C socket.
        let fd = unsafe {
            ffi::arona_lwip_socket(
                match kind {
                    SocketKind::Tcp => 1,
                    SocketKind::Udp => 2,
                },
                match family {
                    AddressFamily::Ipv4 => 4,
                    AddressFamily::Ipv6 => 6,
                },
            )
        };
        Socket::from_result(fd, shared)
    }
}

/// Exclusive ownership of a nonblocking C socket.
///
/// Shutdown transfers ownership to a worker and returns it on completion.
/// Dropping a socket queues its close without waiting for protocol cleanup.
/// Use `close` when cleanup completion is needed. A close failure terminates
/// the program because the descriptor's ownership cannot be recovered.
pub struct Socket {
    shared: Option<Arc<Shared>>,
    _exclusive: PhantomData<Cell<()>>,
}

impl Socket {
    fn from_result(fd: i32, shared: Arc<Shared>) -> Result<Self, Error> {
        if fd < 0 {
            return Err(Error::last());
        }
        shared.fd.store(fd, Ordering::Release);
        // SAFETY: fd is exclusively owned. C retains this Arc until its final
        // entry reference leaves, including callbacks running during close.
        unsafe { ffi::arona_lwip_observe(fd, Arc::into_raw(Arc::clone(&shared)).cast()) };
        Ok(Self::from_shared(shared))
    }

    fn from_shared(shared: Arc<Shared>) -> Self {
        Self {
            shared: Some(shared),
            _exclusive: PhantomData,
        }
    }

    fn shared(&self) -> &Arc<Shared> {
        self.shared.as_ref().unwrap()
    }

    /// Observe readiness without consuming data or clearing `SO_ERROR`.
    /// Readability includes accept, EOF, and errors that receive will report.
    pub fn readiness(&self) -> Readiness {
        self.shared().notices.snapshot()
    }

    /// Register an independent waiter, then obtain its initial snapshot.
    pub fn subscribe(&self) -> Result<Subscription, Error> {
        Subscription::new(Arc::clone(self.shared()))
    }

    pub fn bind(&mut self, endpoint: Endpoint) -> Result<(), Error> {
        self.check_family(endpoint)?;
        // SAFETY: The socket is exclusively borrowed and endpoint is readable.
        status(unsafe {
            ffi::arona_lwip_bind(
                self.shared().fd.load(Ordering::Acquire),
                &ffi::Endpoint::from(endpoint),
            )
        })
    }

    pub fn listen(&mut self, backlog: u32) -> Result<(), Error> {
        // SAFETY: This method exclusively owns C API access to the socket.
        status(unsafe {
            ffi::arona_lwip_listen(
                self.shared().fd.load(Ordering::Acquire),
                i32::try_from(backlog).map_err(|_| Error::InvalidArgument)?,
            )
        })
    }

    pub fn connect(&mut self, endpoint: Endpoint) -> Result<(), Error> {
        self.check_family(endpoint)?;
        // SAFETY: The socket is exclusively borrowed and endpoint is readable.
        status(unsafe {
            ffi::arona_lwip_connect(
                self.shared().fd.load(Ordering::Acquire),
                &ffi::Endpoint::from(endpoint),
            )
        })
    }

    /// Remove a UDP peer while retaining the socket and queued datagrams.
    pub fn disconnect(&mut self) -> Result<(), Error> {
        if self.shared().kind != SocketKind::Udp {
            return Err(Error::InvalidArgument);
        }
        // SAFETY: The UDP socket is exclusively borrowed for this call.
        status(unsafe { ffi::arona_lwip_disconnect(self.shared().fd.load(Ordering::Acquire)) })
    }

    /// Reserve observer resources before removing a connection from the listener.
    pub fn accept_with_subscription(&mut self) -> Result<(Self, Subscription, Endpoint), Error> {
        let shared = Shared::new(SocketKind::Tcp, self.family())?;
        let subscription = Subscription::new(Arc::clone(&shared))?;
        let mut peer = ffi::Endpoint::empty();
        // SAFETY: The listener is exclusively borrowed and peer is writable.
        let fd =
            unsafe { ffi::arona_lwip_accept(self.shared().fd.load(Ordering::Acquire), &mut peer) };
        Ok((
            Self::from_result(fd, shared)?,
            subscription,
            peer.decode_in(self.family())?,
        ))
    }

    pub fn accept(&mut self) -> Result<(Self, Endpoint), Error> {
        let shared = Shared::new(SocketKind::Tcp, self.family())?;
        let mut peer = ffi::Endpoint::empty();
        // SAFETY: The listener is exclusively borrowed; peer is writable.
        let fd =
            unsafe { ffi::arona_lwip_accept(self.shared().fd.load(Ordering::Acquire), &mut peer) };
        Ok((
            Self::from_result(fd, shared)?,
            peer.decode_in(self.family())?,
        ))
    }

    pub fn local_endpoint(&mut self) -> Result<Endpoint, Error> {
        let mut endpoint = ffi::Endpoint::empty();
        // SAFETY: The socket is exclusively borrowed; endpoint is writable.
        status(unsafe {
            ffi::arona_lwip_endpoint(self.shared().fd.load(Ordering::Acquire), &mut endpoint, 0)
        })?;
        endpoint.decode_in(self.family())
    }

    pub fn peer_endpoint(&mut self) -> Result<Endpoint, Error> {
        let mut endpoint = ffi::Endpoint::empty();
        // SAFETY: The socket is exclusively borrowed; endpoint is writable.
        status(unsafe {
            ffi::arona_lwip_endpoint(self.shared().fd.load(Ordering::Acquire), &mut endpoint, 1)
        })?;
        endpoint.decode_in(self.family())
    }

    pub fn send(&mut self, bytes: &[u8]) -> Result<usize, Error> {
        if self.shared().kind == SocketKind::Udp {
            // lwIP otherwise attempts to route the unspecified default address.
            self.peer_endpoint()?;
        }
        // SAFETY: The bridge copies readable bytes before returning.
        length(unsafe {
            ffi::arona_lwip_send(
                self.shared().fd.load(Ordering::Acquire),
                bytes.as_ptr(),
                bytes.len(),
                core::ptr::null(),
            )
        })
    }

    pub fn send_to(&mut self, bytes: &[u8], endpoint: Endpoint) -> Result<usize, Error> {
        self.check_family(endpoint)?;
        // SAFETY: Both inputs are readable for the call; no pointer is retained.
        length(unsafe {
            ffi::arona_lwip_send(
                self.shared().fd.load(Ordering::Acquire),
                bytes.as_ptr(),
                bytes.len(),
                &ffi::Endpoint::from(endpoint),
            )
        })
    }

    pub fn receive(&mut self, bytes: &mut [u8]) -> Result<usize, Error> {
        // SAFETY: bytes is exclusively writable and not retained by the bridge.
        length(unsafe {
            ffi::arona_lwip_receive(
                self.shared().fd.load(Ordering::Acquire),
                bytes.as_mut_ptr(),
                bytes.len(),
                core::ptr::null_mut(),
            )
        })
    }

    /// Return the length of the next UDP datagram without consuming it.
    /// Returns `WouldBlock` for an empty queue and zero for an empty datagram.
    pub fn datagram_length(&mut self) -> Result<usize, Error> {
        if self.kind() != SocketKind::Udp {
            return Err(Error::InvalidArgument);
        }
        // SAFETY: The live UDP socket is exclusively borrowed.
        length(unsafe { ffi::arona_lwip_datagram_length(self.shared().fd.load(Ordering::Acquire)) })
    }

    /// Receive one UDP datagram and its source address.
    /// Returns `InvalidArgument` for TCP sockets without consuming stream data.
    pub fn receive_from(&mut self, bytes: &mut [u8]) -> Result<(usize, Endpoint), Error> {
        if self.kind() != SocketKind::Udp {
            return Err(Error::InvalidArgument);
        }
        let mut peer = ffi::Endpoint::empty();
        // SAFETY: The socket and both output regions are exclusively borrowed.
        let count = length(unsafe {
            ffi::arona_lwip_receive(
                self.shared().fd.load(Ordering::Acquire),
                bytes.as_mut_ptr(),
                bytes.len(),
                &mut peer,
            )
        })?;
        Ok((count, peer.decode_in(self.family())?))
    }

    pub fn option(&mut self, option: OptionName) -> Result<u32, Error> {
        let mut value = 0;
        // SAFETY: Exclusive socket access; value is writable for this call.
        status(unsafe {
            ffi::arona_lwip_option(
                self.shared().fd.load(Ordering::Acquire),
                option as i32,
                &mut value,
                0,
            )
        })?;
        Ok(match option {
            OptionName::ReuseAddress | OptionName::NoDelay | OptionName::KeepAlive => {
                u32::from(value != 0)
            }
            _ => value as u32,
        })
    }

    pub fn set_option(&mut self, option: OptionName, value: u32) -> Result<(), Error> {
        let valid = match option {
            OptionName::ReuseAddress | OptionName::NoDelay | OptionName::KeepAlive => value <= 1,
            OptionName::KeepIdle | OptionName::KeepInterval => (1..=32767).contains(&value),
            OptionName::KeepCount => (1..=127).contains(&value),
            OptionName::ReceiveBuffer => (1..=i32::MAX as u32).contains(&value),
            OptionName::SendBuffer => (1..=i32::MAX as u32).contains(&value),
            OptionName::Ipv6Only => value <= 1 && self.family() == AddressFamily::Ipv6,
        };
        if !valid {
            return Err(Error::InvalidArgument);
        }
        if option == OptionName::Ipv6Only && self.local_endpoint()?.port != 0 {
            return Err(Error::InvalidArgument);
        }
        let mut value = value as i32;
        // SAFETY: Exclusive socket access; value is readable for this call.
        status(unsafe {
            ffi::arona_lwip_option(
                self.shared().fd.load(Ordering::Acquire),
                option as i32,
                &mut value,
                1,
            )
        })
    }

    /// Read and clear the pending connection error, as with `SO_ERROR`.
    pub fn take_error(&mut self) -> Result<(), Error> {
        // SAFETY: Only this method accesses the socket during the C call.
        status(unsafe { ffi::arona_lwip_take_error(self.shared().fd.load(Ordering::Acquire)) })
    }

    /// Transfer ownership to the teardown worker until shutdown completes.
    /// Collect the returned operation to regain access to the socket.
    pub fn shutdown(mut self, direction: Shutdown) -> PendingShutdown {
        PendingShutdown::new(self.shared.take().unwrap(), direction)
    }

    /// Queue final close. Dropping the returned operation leaves it running.
    pub fn close(mut self) -> PendingClose {
        PendingClose::new(self.shared.take().unwrap())
    }

    pub fn family(&self) -> AddressFamily {
        self.shared().family
    }
    fn check_family(&mut self, endpoint: Endpoint) -> Result<(), Error> {
        let mapped =
            matches!(endpoint.address, IpAddr::V6(address) if address.to_ipv4_mapped().is_some());
        if endpoint.family() == self.family()
            && (!mapped || self.option(OptionName::Ipv6Only)? == 0)
        {
            Ok(())
        } else {
            Err(Error::InvalidArgument)
        }
    }

    pub fn kind(&self) -> SocketKind {
        self.shared().kind
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.take() {
            drop(PendingClose::new(shared));
        }
    }
}

fn status(value: i32) -> Result<(), Error> {
    if value < 0 {
        Err(Error::last())
    } else {
        Ok(())
    }
}

fn length(value: isize) -> Result<usize, Error> {
    if value < 0 {
        Err(Error::last())
    } else {
        Ok(value as usize)
    }
}
