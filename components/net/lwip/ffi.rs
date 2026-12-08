// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Private declarations for the C socket bridge.

use crate::{AddressFamily, Error, IpAddr, Ipv4Addr, Ipv6Addr};
use core::ffi::c_void;

/// One interface snapshot returned by the C bridge.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Device {
    name: [u8; 2],
    flags: u8,
    has_ipv4: u8,
    ipv4: [u8; 4],
    netmask: [u8; 4],
    gateway: [u8; 4],
    mtu: u16,
    index: u8,
}

const _: () = assert!(size_of::<Device>() == 20);
const _: () = assert!(align_of::<Device>() == 2);

impl Device {
    pub(super) fn empty() -> Self {
        Self {
            name: [0; 2],
            flags: 0,
            has_ipv4: 0,
            ipv4: [0; 4],
            netmask: [0; 4],
            gateway: [0; 4],
            mtu: 0,
            index: 0,
        }
    }

    pub(super) fn interface(self) -> crate::Interface {
        crate::Interface {
            name: self.name,
            flags: self.flags,
            ipv4: (self.has_ipv4 & 1 != 0).then(|| Ipv4Addr::from(self.ipv4)),
            netmask: Ipv4Addr::from(self.netmask),
            gateway: Ipv4Addr::from(self.gateway),
            mtu: self.mtu,
            index: self.index,
        }
    }
}

#[repr(C)]
pub(super) struct Endpoint {
    address: [u8; 16],
    port: u16,
    family: u16,
}

const _: () = assert!(size_of::<Endpoint>() == 20);
const _: () = assert!(align_of::<Endpoint>() == 2);

impl From<crate::Endpoint> for Endpoint {
    fn from(value: crate::Endpoint) -> Self {
        let mut address = [0; 16];
        match value.address {
            IpAddr::V4(value) => address[..4].copy_from_slice(&value.octets()),
            IpAddr::V6(value) => address = value.octets(),
        }
        Self {
            address,
            port: value.port,
            family: match value.family() {
                AddressFamily::Ipv4 => 4,
                AddressFamily::Ipv6 => 6,
            },
        }
    }
}

impl Endpoint {
    pub(super) fn empty() -> Self {
        Self {
            address: [0; 16],
            port: 0,
            family: 0,
        }
    }
    pub(super) fn decode_in(&self, family: AddressFamily) -> Result<crate::Endpoint, Error> {
        let mut endpoint = self.decode()?;
        if family == AddressFamily::Ipv6
            && let IpAddr::V4(address) = endpoint.address
        {
            endpoint.address = IpAddr::V6(address.to_ipv6_mapped());
        }
        Ok(endpoint)
    }

    pub(super) fn decode(&self) -> Result<crate::Endpoint, Error> {
        let address = match self.family {
            4 => IpAddr::V4(Ipv4Addr::from(
                <[u8; 4]>::try_from(&self.address[..4]).unwrap(),
            )),
            6 => IpAddr::V6(Ipv6Addr::from(self.address)),
            _ => return Err(Error::InvalidArgument),
        };
        Ok(crate::Endpoint {
            address,
            port: self.port,
        })
    }
}

unsafe extern "C" {
    /// # Safety
    ///
    /// Call once before other bridge operations; seed must contain 32 readable
    /// unpredictable bytes for the duration of the call.
    pub fn arona_lwip_start(seed: *const u8) -> i32;
    /// # Safety
    ///
    /// The calling Arona thread must have active runtime TLS.
    pub fn arona_lwip_last_error() -> i32;
    /// # Safety
    ///
    /// Startup must have completed; kind must be SOCK_STREAM or SOCK_DGRAM,
    /// and family must be 4 or 6.
    pub fn arona_lwip_socket(kind: i32, family: i32) -> i32;
    /// # Safety
    ///
    /// fd must be live and exclusively owned. context transfers one raw Arc
    /// reference to its Shared state, released by final C entry destruction.
    pub fn arona_lwip_observe(fd: i32, context: *const c_void);
    /// # Safety
    ///
    /// fd must be live and exclusively accessed; endpoint must be readable for
    /// this call, after successful stack startup.
    pub fn arona_lwip_bind(fd: i32, endpoint: *const Endpoint) -> i32;
    /// # Safety
    ///
    /// fd must be live and exclusively accessed after successful stack startup.
    pub fn arona_lwip_listen(fd: i32, backlog: i32) -> i32;
    /// # Safety
    ///
    /// fd must be live and exclusively accessed; endpoint must be readable for
    /// this call, after successful stack startup.
    pub fn arona_lwip_connect(fd: i32, endpoint: *const Endpoint) -> i32;
    /// # Safety
    ///
    /// fd must be a live UDP socket with exclusive C API access.
    pub fn arona_lwip_disconnect(fd: i32) -> i32;
    /// # Safety
    ///
    /// fd must be live and exclusively accessed; peer must be exclusively
    /// writable for this call. Success transfers ownership of the new socket.
    pub fn arona_lwip_accept(fd: i32, peer: *mut Endpoint) -> i32;
    /// # Safety
    ///
    /// fd must be live and exclusively accessed; endpoint must be exclusively
    /// writable for this call. peer must be zero or one.
    pub fn arona_lwip_endpoint(fd: i32, endpoint: *mut Endpoint, peer: i32) -> i32;
    /// # Safety
    ///
    /// fd must be live and exclusively accessed. bytes must be readable for
    /// length bytes, and peer must be null or readable for this call.
    pub fn arona_lwip_send(
        fd: i32,
        bytes: *const u8,
        length: usize,
        peer: *const Endpoint,
    ) -> isize;
    /// # Safety
    ///
    /// fd must be live and exclusively accessed. bytes must be exclusively
    /// writable for length bytes; peer must be null or exclusively writable.
    /// The output regions must not overlap and must remain valid for this call.
    pub fn arona_lwip_receive(fd: i32, bytes: *mut u8, length: usize, peer: *mut Endpoint)
    -> isize;
    /// # Safety
    ///
    /// fd must be a live UDP socket and exclusively accessed.
    pub fn arona_lwip_datagram_length(fd: i32) -> isize;
    /// # Safety
    ///
    /// fd must be live and exclusively accessed after successful stack startup.
    pub fn arona_lwip_take_error(fd: i32) -> i32;
    /// # Safety
    ///
    /// fd must be live and exclusively accessed. option is in 0..=8, value
    /// points to a valid integer, and set is 0 (read) or 1 (write).
    pub fn arona_lwip_option(fd: i32, option: i32, value: *mut i32, set: i32) -> i32;
    /// # Safety
    ///
    /// fd must be live and exclusively accessed; direction must be SHUT_RD,
    /// SHUT_WR, or SHUT_RDWR. The socket must remain owned after this call.
    pub fn arona_lwip_shutdown(fd: i32, direction: i32) -> i32;
    /// # Safety
    ///
    /// fd must be live and exclusively owned. Success invalidates the socket;
    /// failure retains ownership. No other operation may race with closing.
    pub fn arona_lwip_close(fd: i32) -> i32;
    /// # Safety
    ///
    /// Startup must have completed; output must be writable for capacity
    /// records, or null when capacity is zero.
    pub fn arona_lwip_devices(output: *mut Device, capacity: i32) -> i32;
}
