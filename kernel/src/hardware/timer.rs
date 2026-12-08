// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use core::num::NonZeroU64;
use spin::{Mutex, MutexGuard};

use super::{BindError, Slot, cpu::InterruptState};

static SLOT: Slot<&'static dyn Timer> = Slot::new();

pub fn bind(timer: &'static dyn Timer) -> Result<(), BindError> {
    SLOT.bind(timer)
}

pub fn timer() -> &'static dyn Timer {
    SLOT.get()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimerError {
    NotInitialized,
    AlreadyInitialized,
    InterruptsEnabled,
    Busy,
    InvalidFrequency,
    Unsupported,
    DeadlineOutOfRange,
    HardwareFailure,
}

/// # Safety
///
/// All operations must run on the same processor with interrupts disabled; before setting a deadline, the exception entry and its stack must be ready.
pub trait Timer: Sync {
    /// Time starts at zero after initialization and the timer interrupt stays disabled; the supplied value is used when there is no hardware frequency source.
    fn initialize(&self, frequency_hz: Option<u64>) -> Result<(), TimerError>;

    fn frequency_hz(&self) -> Result<u64, TimerError>;

    /// Returns non-decreasing nanoseconds since initialization, saturating when out of range.
    fn now_ns(&self) -> Result<u64, TimerError>;

    /// Returns `(frequency_hz, initial_ticks)` for direct monotonic conversion when supported.
    fn calibration(&self) -> Result<Option<(u64, u64)>, TimerError> {
        Ok(None)
    }

    /// Replaces the absolute nanosecond deadline, rounding up; fires as soon as possible when already expired, and keeps the original timer setting on failure.
    fn set_deadline(&self, deadline_ns: u64) -> Result<(), TimerError>;

    /// Idempotently disables the timer interrupt; the old deadline no longer fires after it returns.
    fn cancel(&self) -> Result<(), TimerError>;

    /// Clears the current interrupt and keeps the timer disabled.
    fn acknowledge(&self) -> Result<(), TimerError>;
}

const NANOS_PER_SECOND: u128 = 1_000_000_000;
const NANOS_PER_SEC_U64: u64 = 1_000_000_000;

/// Monotonic tick counter state and nanosecond/deadline conversion.
pub struct Clock {
    frequency_hz: u64,
    nanos_per_tick: Option<NonZeroU64>,
    initial_ticks: u64,
    last_ticks: u64,
    whole_seconds: u64,
    rem_ticks: u64,
    elapsed_ticks: u128,
}

impl Clock {
    pub fn new(frequency_hz: u64, ticks: u64) -> Result<Self, TimerError> {
        if frequency_hz == 0 {
            return Err(TimerError::InvalidFrequency);
        }
        Ok(Self {
            frequency_hz,
            nanos_per_tick: if NANOS_PER_SEC_U64.is_multiple_of(frequency_hz) {
                NonZeroU64::new(NANOS_PER_SEC_U64 / frequency_hz)
            } else {
                None
            },
            initial_ticks: ticks,
            last_ticks: ticks,
            whole_seconds: 0,
            rem_ticks: 0,
            elapsed_ticks: 0,
        })
    }

    pub fn frequency_hz(&self) -> u64 {
        self.frequency_hz
    }

    pub fn calibration(&self) -> (u64, u64) {
        (self.frequency_hz, self.initial_ticks)
    }

    pub fn now_ns(&mut self, ticks: u64) -> u64 {
        self.sample(ticks);
        if let Some(period) = self.nanos_per_tick {
            return u64::try_from(self.elapsed_ticks)
                .unwrap_or(u64::MAX)
                .saturating_mul(period.get());
        }
        if self.frequency_hz <= u64::MAX / NANOS_PER_SEC_U64 {
            let ns_rem = (self.rem_ticks * NANOS_PER_SEC_U64) / self.frequency_hz;
            self.whole_seconds
                .saturating_mul(NANOS_PER_SEC_U64)
                .saturating_add(ns_rem)
        } else {
            (self.elapsed_ticks.saturating_mul(NANOS_PER_SECOND) / self.frequency_hz as u128)
                .min(u64::MAX as u128) as u64
        }
    }

    pub fn ticks_until(&mut self, deadline_ns: u64, ticks: u64) -> Result<u64, TimerError> {
        self.sample(ticks);
        if let Some(period) = self.nanos_per_tick {
            return Ok(deadline_ns
                .div_ceil(period.get())
                .saturating_sub(u64::try_from(self.elapsed_ticks).unwrap_or(u64::MAX)));
        }
        let target = if self.frequency_hz
            <= (u64::MAX - (NANOS_PER_SEC_U64 - 1)) / (NANOS_PER_SEC_U64 - 1)
        {
            let d_sec = deadline_ns / NANOS_PER_SEC_U64;
            let d_rem = deadline_ns % NANOS_PER_SEC_U64;
            let rem_ticks = (d_rem * self.frequency_hz).div_ceil(NANOS_PER_SEC_U64);
            u128::from(d_sec) * u128::from(self.frequency_hz) + u128::from(rem_ticks)
        } else {
            (deadline_ns as u128 * self.frequency_hz as u128).div_ceil(NANOS_PER_SECOND)
        };
        u64::try_from(target.saturating_sub(self.elapsed_ticks))
            .map_err(|_| TimerError::DeadlineOutOfRange)
    }

    fn sample(&mut self, ticks: u64) {
        let delta = ticks.wrapping_sub(self.last_ticks);
        self.last_ticks = ticks;
        self.elapsed_ticks = self.elapsed_ticks.saturating_add(u128::from(delta));

        let to_next = self.frequency_hz - self.rem_ticks;
        if delta < to_next {
            self.rem_ticks += delta;
        } else if delta - to_next < self.frequency_hz {
            self.rem_ticks = delta - to_next;
            self.whole_seconds = self.whole_seconds.saturating_add(1);
        } else if let Some(sum) = self.rem_ticks.checked_add(delta) {
            self.whole_seconds = self.whole_seconds.saturating_add(sum / self.frequency_hz);
            self.rem_ticks = sum % self.frequency_hz;
        } else {
            let total = u128::from(self.rem_ticks) + u128::from(delta);
            let freq = u128::from(self.frequency_hz);
            let secs = (total / freq).min(u128::from(u64::MAX)) as u64;
            self.whole_seconds = self.whole_seconds.saturating_add(secs);
            self.rem_ticks = (total % freq) as u64;
        }
    }
}

pub struct LocalClock {
    clock: Mutex<Option<Clock>>,
}

impl Default for LocalClock {
    fn default() -> Self {
        Self::new()
    }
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
        if super::cpu().interrupt_state() != InterruptState::Disabled {
            return Err(TimerError::InterruptsEnabled);
        }
        self.clock.try_lock().ok_or(TimerError::Busy)
    }
}
