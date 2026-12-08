// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! POSIX timers measured against monotonic, process CPU, and thread CPU clocks.

use super::Alarm;
use crate::{
    Error, Services,
    process::{
        Process,
        signal::{self, Charge, Info, Queue},
    },
    syscall::abi::{EINVAL, EIO, Errno},
};
use alloc::{collections::BTreeMap, rc::Rc};
use core::cell::Cell;
use runtime::{Handle, Task};

#[derive(Clone, Copy)]
pub(crate) enum Clock {
    Monotonic,
    Realtime,
    Tai,
    Process,
    Thread(usize),
}

impl Clock {
    fn now(self, process: &Process<'_>, monotonic: u64) -> Option<u64> {
        match self {
            Self::Monotonic | Self::Realtime | Self::Tai => Some(monotonic),
            Self::Process => Some(process.cpu_time_ns()),
            Self::Thread(tid) => Some(
                process
                    .threads
                    .iter()
                    .find(|thread| thread.tid == tid && !thread.exited)?
                    .cpu_ns
                    .get(),
            ),
        }
    }

    fn cpu(self) -> bool {
        matches!(self, Self::Process | Self::Thread(_))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Notify {
    pub signal: u8,
    pub value: u64,
    pub tid: Option<usize>,
}

pub(crate) struct Timer {
    clock: Clock,
    notify: Option<Notify>,
    active: Option<Active>,
    delivered: Rc<Cell<i32>>,
    _charge: Charge,
}

struct Active {
    end: i128,
    tai_offset: Option<TaiOffset>,
    interval: u64,
    alarm: Option<Alarm>,
}

#[derive(Default)]
pub(crate) struct Table {
    entries: BTreeMap<i32, Timer>,
    next: i32,
}

impl Table {
    pub fn next_id(&self) -> Option<i32> {
        let mut id = self.next;
        while self.entries.contains_key(&id) {
            id = id.wrapping_add(1) & i32::MAX;
            if id == self.next {
                return None;
            }
        }
        Some(id)
    }

    pub fn insert(&mut self, id: i32, clock: Clock, notify: Option<Notify>, charge: Charge) {
        self.next = id.wrapping_add(1) & i32::MAX;
        self.entries.insert(
            id,
            Timer {
                clock,
                notify,
                active: None,
                delivered: Rc::new(Cell::new(0)),
                _charge: charge,
            },
        );
    }

    pub fn get(&self, id: i32) -> Result<&Timer, Errno> {
        self.entries.get(&id).ok_or(EINVAL)
    }

    pub fn get_mut(&mut self, id: i32) -> Result<&mut Timer, Errno> {
        self.entries.get_mut(&id).ok_or(EINVAL)
    }

    pub fn remove(&mut self, id: i32) -> Result<Timer, Errno> {
        self.entries.remove(&id).ok_or(EINVAL)
    }

    pub fn clear(&mut self, pending: &mut Queue) {
        for timer in self.entries.values() {
            pending.discard_timer(&timer.delivered);
        }
        self.entries.clear();
    }

    pub fn needs_cpu(&self) -> bool {
        self.entries
            .values()
            .any(|timer| timer.clock.cpu() && timer.notify.is_some() && timer.active.is_some())
    }

    pub fn deadline(&self) -> Option<u64> {
        self.entries
            .values()
            .filter_map(|timer| timer.active.as_ref()?.alarm.as_ref().map(|alarm| alarm.end))
            .min()
    }
}

impl Timer {
    pub fn clock(&self) -> Clock {
        self.clock
    }

    pub fn overrun(&self) -> usize {
        self.delivered.get() as usize
    }

    pub fn remaining(&self, process: &Process<'_>) -> Result<(u64, u64), runtime::Error> {
        let Some(active) = &self.active else {
            return Ok((0, 0));
        };
        let now = self.clock.now(process, runtime::thread::now_ns()?);
        let value = now.map_or(0, |now| active.remaining(now));
        Ok((value, active.interval))
    }

    pub fn set(&mut self, task: &Handle<Task>, settings: Settings) -> Result<(), runtime::Error> {
        self.active = match settings.end {
            None => None,
            Some(end) => {
                let mut active = Active {
                    end,
                    tai_offset: settings.tai_offset,
                    interval: settings.interval,
                    alarm: None,
                };
                if self.notify.is_some() {
                    active.arm(task, settings.now)?;
                }
                Some(active)
            }
        };
        self.delivered.set(0);
        Ok(())
    }

    pub fn discard(self, process: &Process<'_>) {
        self.queue(process, |pending| pending.discard_timer(&self.delivered));
    }

    fn queue<T>(&self, process: &Process<'_>, apply: impl FnOnce(&mut Queue) -> T) -> Option<T> {
        let notify = self.notify?;
        let mut signals = process.signals.borrow_mut();
        if let Some(tid) = notify.tid {
            let thread = process
                .threads
                .iter()
                .find(|thread| thread.tid == tid && !thread.exited)?;
            return Some(apply(&mut thread.signals.borrow_mut().pending));
        }
        Some(apply(&mut signals.pending))
    }

    fn fire(&self, process: &Process<'_>, id: i32, expiries: i128) {
        let Some(notify) = self.notify else { return };
        let action = process.signals.borrow().actions[usize::from(notify.signal) - 1];
        if signal::ignored(notify.signal, action) {
            return;
        }
        let info = Info {
            number: notify.signal,
            code: signal::TIMER,
            sender: id as usize,
            uid: (expiries - 1).min(i128::from(i32::MAX)) as u32,
            address: 0,
            value: notify.value,
        };
        if self.queue(process, |queue| queue.push_timer(info, &self.delivered)) == Some(Ok(true)) {
            process.namespace.wake(process.pid);
        }
    }

    fn poll(
        &mut self,
        process: &Process<'_>,
        id: i32,
        monotonic: u64,
        runnable: bool,
    ) -> Result<bool, Error> {
        if self.notify.is_none() {
            return Ok(false);
        }
        let Some(active) = self.active.as_mut() else {
            return Ok(false);
        };
        let Some(now) = self.clock.now(process, monotonic) else {
            self.active = None;
            return Ok(false);
        };
        let adjusted = active.refresh_tai_offset();
        let elapsed = i128::from(now) - active.end;
        let expiries = if elapsed < 0 {
            0
        } else if active.interval != 0 {
            let interval = i128::from(active.interval);
            active.end = i128::from(now) + interval - elapsed % interval;
            elapsed / interval + 1
        } else {
            self.active = None;
            1
        };
        if let Some(active) = self.active.as_mut() {
            if self.clock.cpu() && !runnable {
                active.alarm = None;
            } else if adjusted
                || expiries != 0
                || active
                    .alarm
                    .as_ref()
                    .is_none_or(|alarm| alarm.expired(monotonic))
            {
                active.arm(process.supervisor, now)?;
            }
        }
        if expiries != 0 {
            self.fire(process, id, expiries);
        }
        Ok(expiries != 0)
    }
}

struct TaiOffset {
    clock: crate::client::RealtimeClock,
    sampled: i128,
}

impl TaiOffset {
    fn correction(&self) -> i128 {
        self.clock.tai_offset().unwrap_or(self.sampled) - self.sampled
    }
}

pub(crate) struct Settings {
    now: u64,
    tai_offset: Option<TaiOffset>,
    end: Option<i128>,
    interval: u64,
}

impl Settings {
    pub fn new(
        process: &Process<'_>,
        services: &Services<'_>,
        clock: Clock,
        value: u64,
        interval: u64,
        absolute: bool,
    ) -> Result<Self, Errno> {
        let monotonic = runtime::thread::now_ns().map_err(|_| EIO)?;
        let now = clock.now(process, monotonic).ok_or(EINVAL)?;
        let tai_offset = if absolute && value != 0 && matches!(clock, Clock::Tai) {
            Some(TaiOffset {
                clock: services.realtime.clone(),
                sampled: services.realtime.tai_offset()?,
            })
        } else {
            None
        };
        let end = if value == 0 {
            None
        } else if !absolute {
            Some(i128::from(now) + i128::from(value))
        } else if let Some(offset) = &tai_offset {
            Some(i128::from(value) - offset.sampled)
        } else if matches!(clock, Clock::Realtime) {
            let (timestamp, sampled_monotonic) = services.realtime()?;
            let wall =
                i128::from(timestamp.seconds) * 1_000_000_000 + i128::from(timestamp.nanoseconds);
            Some(i128::from(sampled_monotonic) + i128::from(value) - wall)
        } else {
            Some(i128::from(value))
        };
        Ok(Self {
            now,
            tai_offset,
            end,
            interval,
        })
    }
}

impl Active {
    fn refresh_tai_offset(&mut self) -> bool {
        let Some(offset) = &mut self.tai_offset else {
            return false;
        };
        let correction = offset.correction();
        offset.sampled += correction;
        self.end -= correction;
        correction != 0
    }

    fn remaining(&self, now: u64) -> u64 {
        let correction = self.tai_offset.as_ref().map_or(0, TaiOffset::correction);
        let elapsed = i128::from(now) - self.end + correction;
        if elapsed < 0 {
            (-elapsed).min(i128::from(u64::MAX)) as u64
        } else if self.interval == 0 {
            0
        } else {
            self.interval - (elapsed % i128::from(self.interval)) as u64
        }
    }

    fn arm(&mut self, task: &Handle<Task>, now: u64) -> Result<(), runtime::Error> {
        let duration = (self.end - i128::from(now)).clamp(1, i128::from(u64::MAX)) as u64;
        self.alarm = Some(Alarm::new(task, duration)?);
        Ok(())
    }
}

pub(super) fn poll(process: &mut Process<'_>) -> Result<bool, Error> {
    if !process
        .timers
        .posix
        .entries
        .values()
        .any(|timer| timer.notify.is_some() && timer.active.is_some())
    {
        return Ok(false);
    }
    let monotonic = runtime::thread::now_ns()?;
    let runnable = process.runnable();
    let mut timers = core::mem::take(&mut process.timers.posix);
    let result = timers
        .entries
        .iter_mut()
        .try_fold(false, |progress, (&id, timer)| {
            timer
                .poll(process, id, monotonic, runnable)
                .map(|fired| progress || fired)
        });
    process.timers.posix = timers;
    result
}
