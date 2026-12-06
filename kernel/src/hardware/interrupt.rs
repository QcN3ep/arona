// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use core::marker::PhantomData;

use spin::{Mutex, MutexGuard};

use super::{BindError, Slot, cpu::InterruptState, mmio::MmioMapper};
use crate::{HardwareDeviceInstanceId, HardwareInfo, HardwareInterruptInfo};

static SLOT: Slot<&'static dyn InterruptController> = Slot::new();

pub fn bind(controller: &'static dyn InterruptController) -> Result<(), BindError> {
    SLOT.bind(controller)
}

pub fn interrupt_controller() -> &'static dyn InterruptController {
    SLOT.get()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InterruptError {
    NotInitialized,
    AlreadyInitialized,
    InterruptsEnabled,
    Busy,
    InvalidSource,
    InvalidTopology,
    InvalidClaim,
    Unsupported,
    Memory(crate::memory::MemoryError),
}

impl From<crate::memory::MemoryError> for InterruptError {
    fn from(error: crate::memory::MemoryError) -> Self {
        Self::Memory(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InterruptSource {
    pub controller: HardwareDeviceInstanceId,
    pub line: u32,
}

impl From<HardwareInterruptInfo> for InterruptSource {
    fn from(info: HardwareInterruptInfo) -> Self {
        Self {
            controller: info.controller,
            line: info.line,
        }
    }
}

type Completion = fn(InterruptSource, usize, bool) -> Result<(), InterruptError>;

#[must_use]
#[derive(Debug)]
pub struct InterruptClaim {
    source: InterruptSource,
    token: usize,
    completion: Option<Completion>,
    local: PhantomData<*mut ()>,
}

impl InterruptClaim {
    pub fn new(source: InterruptSource, token: usize, completion: Completion) -> Self {
        Self {
            source,
            token,
            completion: Some(completion),
            local: PhantomData,
        }
    }

    pub fn source(&self) -> InterruptSource {
        self.source
    }

    pub fn complete(mut self) -> Result<(), InterruptError> {
        if let Some(complete) = self.completion {
            complete(self.source, self.token, false)?;
            self.completion = None;
        }
        Ok(())
    }
}

impl Drop for InterruptClaim {
    fn drop(&mut self) {
        // Mask an unhandled or failed input first, then complete the claim.
        if let Some(complete) = self.completion.take()
            && let Err(error) = complete(self.source, self.token, true)
        {
            log::error!("Failed to complete external interrupt: {error:?}");
            super::cpu().halt();
        }
    }
}

/// # Safety
///
/// Operations and drop of claimed objects must run on the initialization processor with interrupts disabled, and the exception entry and its stack must be ready.
pub trait InterruptController: Sync {
    /// Initializes the routing and masks all inputs; the hardware description must match the current platform.
    fn initialize(
        &self,
        hardware: &HardwareInfo,
        cpu_id: u64,
        mmio: &dyn MmioMapper,
    ) -> Result<(), InterruptError>;

    fn mask(&self, source: InterruptSource) -> Result<(), InterruptError>;

    /// Unmasks an input after setting its trigger mode; the input must not be reconfigured while it is claimed.
    fn unmask(&self, interrupt: HardwareInterruptInfo) -> Result<(), InterruptError>;

    /// At most one claim may be outstanding; returns None when no input is pending.
    fn claim(&self) -> Result<Option<InterruptClaim>, InterruptError>;
}

pub struct LocalController<T> {
    state: Mutex<Option<T>>,
}

impl<T> Default for LocalController<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> LocalController<T> {
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(None),
        }
    }

    pub fn initialize(
        &self,
        create: impl FnOnce() -> Result<T, InterruptError>,
    ) -> Result<(), InterruptError> {
        let mut slot = self.try_lock()?;
        if slot.is_some() {
            return Err(InterruptError::AlreadyInitialized);
        }
        *slot = Some(create()?);
        Ok(())
    }

    pub fn with<R>(
        &self,
        operation: impl FnOnce(&mut T) -> Result<R, InterruptError>,
    ) -> Result<R, InterruptError> {
        let mut slot = self.try_lock()?;
        operation(slot.as_mut().ok_or(InterruptError::NotInitialized)?)
    }

    fn try_lock(&self) -> Result<MutexGuard<'_, Option<T>>, InterruptError> {
        if super::cpu().interrupt_state() != InterruptState::Disabled {
            return Err(InterruptError::InterruptsEnabled);
        }
        self.state.try_lock().ok_or(InterruptError::Busy)
    }
}

#[derive(Default)]
pub struct Claims {
    sequence: usize,
    active: Option<(InterruptSource, usize)>,
}

impl Claims {
    pub fn available(&self) -> Result<(), InterruptError> {
        if self.active.is_some() || self.sequence == usize::MAX {
            return Err(InterruptError::Busy);
        }
        Ok(())
    }

    pub fn begin(&mut self, source: InterruptSource) -> usize {
        self.sequence += 1;
        self.active = Some((source, self.sequence));
        self.sequence
    }

    pub fn contains(&self, source: InterruptSource) -> bool {
        self.active.is_some_and(|(active, _)| active == source)
    }

    pub fn validate(&self, source: InterruptSource, token: usize) -> Result<(), InterruptError> {
        if self.active != Some((source, token)) {
            return Err(InterruptError::InvalidClaim);
        }
        Ok(())
    }

    pub fn finish(&mut self) {
        self.active = None;
    }
}
