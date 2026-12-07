// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! PCI address windows and INTx/MSI request-source routing.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciBar {
    pub index: u8,
    pub width: u8,
    pub prefetchable: bool,
    pub region: Option<u8>,
    pub bus_address: u64,
    pub size: u64,
}

impl PciBar {
    pub const SIZE: usize = 24;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        bytes[..4].copy_from_slice(&[
            self.index,
            self.width,
            u8::from(self.prefetchable),
            self.region.unwrap_or(u8::MAX),
        ]);
        bytes[8..16].copy_from_slice(&self.bus_address.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.size.to_le_bytes());
        bytes
    }
}

use arrayvec::ArrayVec;

use super::{HardwareDeviceInstanceId, HardwareInterruptInfo};
use crate::hardware::memory::PhysRange;

pub const MAX_PCI_BARS: usize = 6;
pub const MAX_PCI_INTERRUPT_ROUTES: usize = 64;
pub const MAX_PCI_MSI_MAPS: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciWindow {
    pub bus_address: u64,
    pub cpu_range: PhysRange,
    pub space: PciAddressSpace,
    pub prefetchable: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PciAddressSpace {
    Memory32,
    Memory64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PciInfo {
    pub interrupts: ArrayVec<PciInterruptRoute, MAX_PCI_INTERRUPT_ROUTES>,
    pub msi_maps: ArrayVec<PciMsiMap, MAX_PCI_MSI_MAPS>,
}

impl PciInfo {
    pub const fn new() -> Self {
        Self {
            interrupts: ArrayVec::new_const(),
            msi_maps: ArrayVec::new_const(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciInterruptRoute {
    pub host: HardwareDeviceInstanceId,
    pub requester_id: u16,
    pub requester_mask: u16,
    pub pin: u8,
    pub pin_mask: u8,
    pub interrupt: HardwareInterruptInfo,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciMsiMap {
    pub host: HardwareDeviceInstanceId,
    pub requester_base: u32,
    pub requester_count: u32,
    pub requester_mask: u16,
    pub controller: HardwareDeviceInstanceId,
    pub msi_base: u32,
}
