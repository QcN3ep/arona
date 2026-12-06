// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use crate::{
    HardwareDeviceInstanceId, HardwareInfo,
    memory::{DeviceMapping, MemoryError},
};

use super::{BindError, Slot};

static SLOT: Slot<&'static dyn MmioAccess> = Slot::new();

pub fn bind(access: &'static dyn MmioAccess) -> Result<(), BindError> {
    SLOT.bind(access)
}

pub fn access() -> &'static dyn MmioAccess {
    SLOT.get()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MmioError {
    InvalidRange,
}

pub trait MmioAccess: Sync {
    fn read8(&self, mapping: &DeviceMapping, offset: usize) -> Result<u8, MmioError>;
    fn write8(&self, mapping: &DeviceMapping, offset: usize, value: u8) -> Result<(), MmioError>;
    fn read16(&self, mapping: &DeviceMapping, offset: usize) -> Result<u16, MmioError>;
    fn write16(&self, mapping: &DeviceMapping, offset: usize, value: u16) -> Result<(), MmioError>;
    fn read32(&self, mapping: &DeviceMapping, offset: usize) -> Result<u32, MmioError>;
    fn write32(&self, mapping: &DeviceMapping, offset: usize, value: u32) -> Result<(), MmioError>;
}

pub trait MmioMapper {
    fn map(
        &self,
        device: HardwareDeviceInstanceId,
        region: usize,
    ) -> Result<DeviceMapping, MemoryError>;
}

pub struct DeviceMapper<'a> {
    hardware: &'a HardwareInfo,
}

impl<'a> DeviceMapper<'a> {
    pub fn new(hardware: &'a HardwareInfo) -> Self {
        Self { hardware }
    }
}

impl MmioMapper for DeviceMapper<'_> {
    fn map(
        &self,
        device: HardwareDeviceInstanceId,
        region: usize,
    ) -> Result<DeviceMapping, MemoryError> {
        let physical = self
            .hardware
            .devices
            .iter()
            .find(|info| info.instance_id == device)
            .and_then(|info| info.mmio_regions.get(region))
            .copied()
            .ok_or(MemoryError::InvalidRequest)?;
        DeviceMapping::new(physical)
    }
}
