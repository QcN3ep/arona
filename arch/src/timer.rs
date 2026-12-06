// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Local counter state and nanosecond conversion.

use kernel::hardware::{
    self,
    cpu::InterruptState,
    timer::{Clock, TimerError},
};
use spin::{Mutex, MutexGuard};

pub(crate) struct LocalClock {
    clock: Mutex<Option<Clock>>,
}

impl LocalClock {
    pub const fn new() -> Self {
        Self {
            clock: Mutex::new(None),
        }
    }

    pub fn initialize(
        &self,
        create: impl FnOnce() -> Result<Clock, TimerError>,
    ) -> Result<(), TimerError> {
        let mut slot = self.try_lock()?;
        if slot.is_some() {
            return Err(TimerError::AlreadyInitialized);
        }
        *slot = Some(create()?);
        Ok(())
    }

    pub fn with<R>(
        &self,
        operation: impl FnOnce(&mut Clock) -> Result<R, TimerError>,
    ) -> Result<R, TimerError> {
        let mut clock = self.try_lock()?;
        operation(clock.as_mut().ok_or(TimerError::NotInitialized)?)
    }

    fn try_lock(&self) -> Result<MutexGuard<'_, Option<Clock>>, TimerError> {
        check_interrupts()?;
        self.clock.try_lock().ok_or(TimerError::Busy)
    }
}

fn check_interrupts() -> Result<(), TimerError> {
    if hardware::cpu().interrupt_state() != InterruptState::Disabled {
        return Err(TimerError::InterruptsEnabled);
    }
    Ok(())
}
