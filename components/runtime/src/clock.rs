// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Explicit access to the common monotonic deadline timebase.

use crate::{Clock, Error, Handle};
#[cfg(all(feature = "program", target_os = "none"))]
use spin::Once;

#[cfg(all(feature = "program", target_os = "none"))]
pub(crate) static DEFAULT: Once<Handle<Clock>> = Once::new();

#[cfg(all(feature = "program", target_os = "none"))]
static CALIBRATION: Once<Option<(u64, u64)>> = Once::new();

pub fn clock() -> Option<&'static Handle<Clock>> {
    #[cfg(all(feature = "program", target_os = "none"))]
    {
        DEFAULT.get()
    }
    #[cfg(not(all(feature = "program", target_os = "none")))]
    {
        None
    }
}

impl Handle<Clock> {
    pub fn calibration(&self) -> Result<Option<(u64, u64)>, Error> {
        let [freq, base] = self.borrow().query(abi::info::clock::CALIBRATION)?;
        Ok((freq != 0).then_some((freq, base)))
    }

    pub fn now_ns(&self) -> Result<u64, Error> {
        #[cfg(all(feature = "program", target_os = "none"))]
        if let Some((freq, base)) = self.calibration_cached() {
            return Ok(ticks_to_ns(read_counter().wrapping_sub(base), freq));
        }
        Ok(self.borrow().query(abi::info::clock::MONOTONIC)?[0])
    }

    #[cfg(all(feature = "program", target_os = "none"))]
    fn calibration_cached(&self) -> Option<(u64, u64)> {
        if DEFAULT
            .get()
            .is_some_and(|default| default.borrow().raw() == self.borrow().raw())
        {
            *CALIBRATION.call_once(|| self.calibration().ok().flatten())
        } else {
            None
        }
    }
}

#[cfg(all(feature = "program", target_os = "none"))]
fn read_counter() -> u64 {
    let ticks: u64;
    #[cfg(target_arch = "riscv64")]
    // SAFETY: The kernel enables `scounteren` bit 1 during timer initialization so user tasks can read `time` directly.
    unsafe {
        core::arch::asm!("rdtime {}", out(reg) ticks, options(nomem, nostack));
    }
    #[cfg(target_arch = "loongarch64")]
    // SAFETY: LoongArch `rdtime.d` is readable from user privilege level and reads the stable counter without side effects.
    unsafe {
        core::arch::asm!("rdtime.d {}, $zero", out(reg) ticks, options(nomem, nostack));
    }
    ticks
}

#[cfg(all(feature = "program", target_os = "none"))]
fn ticks_to_ns(elapsed: u64, freq: u64) -> u64 {
    const NANOS_PER_SEC: u64 = 1_000_000_000;
    if freq <= u64::MAX / NANOS_PER_SEC {
        let secs = elapsed / freq;
        let rem = elapsed % freq;
        secs.saturating_mul(NANOS_PER_SEC)
            .saturating_add((rem * NANOS_PER_SEC) / freq)
    } else {
        ((u128::from(elapsed).saturating_mul(u128::from(NANOS_PER_SEC))) / u128::from(freq))
            .min(u64::MAX as u128) as u64
    }
}
