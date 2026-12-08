// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Timer descriptor deadlines, expiration counts and wall-clock adjustments.

use core::cell::Cell;
use runtime::{Event, Handle, Timer};

pub(crate) struct TimerState {
    pub realtime: bool,
    pub interval: Cell<u64>,
    pub epoch: Cell<u64>,
    pub event: Handle<Event>,
    timer: Handle<Timer>,
    // Deadlines use monotonic nanoseconds, including times preceding boot.
    next: Cell<Option<i128>>,
    absolute_realtime: Cell<bool>,
    cancel_on_set: Cell<bool>,
    pub canceled: Cell<bool>,
    recorded: Cell<u64>,
}

impl TimerState {
    pub fn new(realtime: bool, event: Handle<Event>, timer: Handle<Timer>) -> Self {
        Self {
            realtime,
            interval: Cell::new(0),
            epoch: Cell::new(0),
            event,
            timer,
            next: Cell::new(None),
            absolute_realtime: Cell::new(false),
            cancel_on_set: Cell::new(false),
            canceled: Cell::new(false),
            recorded: Cell::new(0),
        }
    }

    pub fn set(
        &self,
        next: Option<i128>,
        interval: u64,
        absolute_realtime: bool,
        cancel_on_set: bool,
    ) -> Result<(), runtime::Error> {
        self.arm(next)?;
        self.interval.set(interval);
        self.absolute_realtime.set(absolute_realtime);
        self.cancel_on_set.set(absolute_realtime && cancel_on_set);
        self.recorded.set(0);
        self.changed();
        Ok(())
    }

    fn arm(&self, next: Option<i128>) -> Result<(), runtime::Error> {
        match next {
            Some(next) => self
                .timer
                .arm(next.clamp(0, i128::from(u64::MAX - 1)) as u64)?,
            None => self.timer.cancel()?,
        }
        self.next.set(next);
        Ok(())
    }

    fn changed(&self) {
        self.epoch.set(self.epoch.get().wrapping_add(1));
    }

    fn elapsed(&self, now: u64) -> u64 {
        let now = i128::from(now);
        let Some(next) = self.next.get().filter(|next| *next <= now) else {
            return 0;
        };
        let count = (now - next)
            .checked_div(i128::from(self.interval.get()))
            .unwrap_or(0)
            + 1;
        u64::try_from(count).unwrap_or(u64::MAX)
    }

    fn future(&self, now: u64) -> Option<i128> {
        let next = self.next.get()?;
        let now = i128::from(now);
        if next > now {
            return Some(next);
        }
        let interval = i128::from(self.interval.get());
        Some(now + interval - (now - next).checked_rem(interval)?)
    }

    pub fn remaining(&self, now: u64) -> u64 {
        self.future(now).map_or(0, |next| {
            u64::try_from(next - i128::from(now)).unwrap_or(u64::MAX)
        })
    }

    pub fn expirations(&self, now: u64) -> u64 {
        self.recorded.get().saturating_add(self.elapsed(now))
    }

    pub fn consume(&self, now: u64) -> Result<(), runtime::Error> {
        self.arm(self.future(now))?;
        self.recorded.set(0);
        self.changed();
        Ok(())
    }

    pub fn adjust(&self, now: u64, offset_change: i128) -> Result<(), runtime::Error> {
        if !self.absolute_realtime.get() || offset_change == 0 {
            return Ok(());
        }
        // Preserve unread expirations if the clock steps back past their deadline.
        let elapsed = self.expirations(now);
        self.arm(self.future(now).map(|next| next - offset_change))?;
        self.recorded.set(elapsed);
        if self.cancel_on_set.get() {
            self.canceled.set(true);
        }
        self.changed();
        if self.canceled.get() || elapsed != 0 {
            self.event.signal(1)?;
        }
        Ok(())
    }
}
