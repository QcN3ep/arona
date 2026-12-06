// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Cross-architecture MMIO access and early polling 16550 UART driver.

use core::borrow::Borrow;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, Ordering};

use kernel::{
    hardware::{self, interrupt::InterruptError, mmio::MmioAccess},
    memory::DeviceMapping,
};

crate::declare_hardware!(static MMIO: ArchMmio = ArchMmio => hardware::mmio::bind);

struct ArchMmio;

impl From<MmioError> for hardware::mmio::MmioError {
    fn from(error: MmioError) -> Self {
        match error {
            MmioError::InvalidRange => Self::InvalidRange,
        }
    }
}

impl From<MmioError> for InterruptError {
    fn from(error: MmioError) -> Self {
        match error {
            MmioError::InvalidRange => Self::InvalidTopology,
        }
    }
}

impl MmioAccess for ArchMmio {
    fn read8(
        &self,
        mapping: &DeviceMapping,
        offset: usize,
    ) -> Result<u8, hardware::mmio::MmioError> {
        Ok(Mmio::new(mapping)?.read8(offset as u64)?)
    }

    fn write8(
        &self,
        mapping: &DeviceMapping,
        offset: usize,
        value: u8,
    ) -> Result<(), hardware::mmio::MmioError> {
        Ok(Mmio::new(mapping)?.write8(offset as u64, value)?)
    }

    fn read16(
        &self,
        mapping: &DeviceMapping,
        offset: usize,
    ) -> Result<u16, hardware::mmio::MmioError> {
        Ok(Mmio::new(mapping)?.read16(offset as u64)?)
    }

    fn write16(
        &self,
        mapping: &DeviceMapping,
        offset: usize,
        value: u16,
    ) -> Result<(), hardware::mmio::MmioError> {
        Ok(Mmio::new(mapping)?.write16(offset as u64, value)?)
    }

    fn read32(
        &self,
        mapping: &DeviceMapping,
        offset: usize,
    ) -> Result<u32, hardware::mmio::MmioError> {
        Ok(Mmio::new(mapping)?.read32(offset as u64)?)
    }

    fn write32(
        &self,
        mapping: &DeviceMapping,
        offset: usize,
        value: u32,
    ) -> Result<(), hardware::mmio::MmioError> {
        Ok(Mmio::new(mapping)?.write32(offset as u64, value)?)
    }
}

pub(crate) enum MmioError {
    InvalidRange,
}

pub(crate) struct Mmio<M = DeviceMapping> {
    mapping: M,
}

impl<M: Borrow<DeviceMapping>> Mmio<M> {
    pub fn new(mapping: M) -> Result<Self, MmioError> {
        if !mapping.borrow().physical_range().start.is_multiple_of(4) {
            return Err(MmioError::InvalidRange);
        }
        Ok(Self { mapping })
    }

    pub fn read8(&self, offset: u64) -> Result<u8, MmioError> {
        let address = self.address(offset, 1)?;
        hardware::cpu().io_fence();
        // SAFETY: The retained mapping covers this readable 8-bit device register.
        let value = unsafe { (address as *const u8).read_volatile() };
        hardware::cpu().io_fence();
        Ok(value)
    }

    pub fn write8(&self, offset: u64, value: u8) -> Result<(), MmioError> {
        let address = self.address(offset, 1)?;
        hardware::cpu().io_fence();
        // SAFETY: The address must be an exclusively writable 8-bit device register.
        unsafe { (address as *mut u8).write_volatile(value) };
        hardware::cpu().io_fence();
        Ok(())
    }

    pub fn read16(&self, offset: u64) -> Result<u16, MmioError> {
        let address = self.address(offset, 2)?;
        hardware::cpu().io_fence();
        // SAFETY: The retained mapping covers this aligned, readable 16-bit device register.
        let value = unsafe { (address as *const u16).read_volatile() };
        hardware::cpu().io_fence();
        Ok(value)
    }

    pub fn write16(&self, offset: u64, value: u16) -> Result<(), MmioError> {
        let address = self.address(offset, 2)?;
        hardware::cpu().io_fence();
        // SAFETY: The retained mapping covers this aligned, writable 16-bit device register.
        unsafe { (address as *mut u16).write_volatile(value) };
        hardware::cpu().io_fence();
        Ok(())
    }

    pub fn read32(&self, offset: u64) -> Result<u32, MmioError> {
        let address = self.address(offset, 4)?;
        hardware::cpu().io_fence();
        // SAFETY: The address must be a persistently readable 32-bit device register.
        let value = unsafe { (address as *const u32).read_volatile() };
        hardware::cpu().io_fence();
        Ok(value)
    }

    pub fn write32(&self, offset: u64, value: u32) -> Result<(), MmioError> {
        let address = self.address(offset, 4)?;
        hardware::cpu().io_fence();
        // SAFETY: The address must be an exclusively writable 32-bit device register.
        unsafe { (address as *mut u32).write_volatile(value) };
        hardware::cpu().io_fence();
        Ok(())
    }

    fn address(&self, offset: u64, width: usize) -> Result<usize, MmioError> {
        let offset = usize::try_from(offset).map_err(|_| MmioError::InvalidRange)?;
        let range = self.mapping.borrow().virtual_range();
        let end = offset.checked_add(width).ok_or(MmioError::InvalidRange)?;
        let length = range
            .end
            .checked_sub(range.start)
            .ok_or(MmioError::InvalidRange)?;
        if !offset.is_multiple_of(width) || end > length {
            return Err(MmioError::InvalidRange);
        }
        range
            .start
            .checked_add(offset)
            .ok_or(MmioError::InvalidRange)
    }
}

const MAX_POLLS: usize = 16384;

pub struct Uart {
    base: usize,
    writing: AtomicBool,
}

impl Uart {
    /// # Safety
    ///
    /// base must point to persistently accessible 16550 registers with byte width and stride of 1; normal access must be serialized through this instance.
    pub const unsafe fn new(base: usize) -> Self {
        Self {
            base,
            writing: AtomicBool::new(false),
        }
    }

    pub fn init(&self) -> fmt::Result {
        let _guard = self.try_lock()?;
        self.write_register(3, 3);
        self.write_register(1, 0);
        Ok(())
    }

    pub fn write(&self, arguments: fmt::Arguments<'_>) -> fmt::Result {
        let _guard = self.try_lock()?;
        self.write_unlocked(arguments)
    }

    pub fn flush(&self) -> fmt::Result {
        let _guard = self.try_lock()?;
        for _ in 0..MAX_POLLS {
            if self.read_register(5) & 0x40 != 0 {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(fmt::Error)
    }

    /// Bypass the output lock, allowing output during a panic to interleave with unfinished normal output.
    pub fn emergency_write(&self, arguments: fmt::Arguments<'_>) -> fmt::Result {
        self.write_unlocked(arguments)
    }

    fn write_unlocked(&self, arguments: fmt::Arguments<'_>) -> fmt::Result {
        Writer { uart: self }.write_fmt(arguments)
    }

    fn try_lock(&self) -> Result<WriteGuard<'_>, fmt::Error> {
        self.writing
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| fmt::Error)?;
        Ok(WriteGuard(self))
    }

    fn read_register(&self, offset: usize) -> u8 {
        // SAFETY: The address must lie within persistently readable UART registers.
        let value = unsafe { ((self.base + offset) as *const u8).read_volatile() };
        hardware::cpu().io_fence();
        value
    }

    fn write_register(&self, offset: usize, value: u8) {
        hardware::cpu().io_fence();
        // SAFETY: The address must lie within persistently writable UART registers.
        unsafe { ((self.base + offset) as *mut u8).write_volatile(value) };
        hardware::cpu().io_fence();
    }
}

struct WriteGuard<'a>(&'a Uart);

impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        self.0.writing.store(false, Ordering::Release);
    }
}

struct Writer<'a> {
    uart: &'a Uart,
}

impl Writer<'_> {
    fn write_byte(&mut self, byte: u8) -> fmt::Result {
        for _ in 0..MAX_POLLS {
            if self.uart.read_register(5) & 0x20 != 0 {
                self.uart.write_register(0, byte);
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(fmt::Error)
    }
}

impl Write for Writer<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for byte in text.bytes() {
            if byte == b'\n' {
                self.write_byte(b'\r')?;
            }
            self.write_byte(byte)?;
        }
        Ok(())
    }
}
