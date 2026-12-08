// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Scheduled CPU time retained across the native threads used for one Linux thread.

use crate::syscall::abi::Errno;
use alloc::rc::Rc;
use core::cell::{Cell, RefCell};

pub(crate) struct Clock {
    state: RefCell<ClockState>,
}

struct ClockState {
    cpu_ns: Option<Rc<Cell<u64>>>,
    retired: u64,
}

impl Clock {
    pub fn new(cpu_ns: Rc<Cell<u64>>) -> Self {
        Self {
            state: RefCell::new(ClockState {
                cpu_ns: Some(cpu_ns),
                retired: 0,
            }),
        }
    }

    pub fn elapsed(&self) -> Result<u64, Errno> {
        let state = self.state.borrow();
        let current = state.cpu_ns.as_ref().map_or(0, |cpu_ns| cpu_ns.get());
        Ok(state.retired.saturating_add(current))
    }

    /// Rebase an exec replacement or freeze the final total after exit.
    pub fn retire(&self, final_cpu_ns: u64, replacement: Option<Rc<Cell<u64>>>) {
        let mut state = self.state.borrow_mut();
        state.retired = state.retired.saturating_add(final_cpu_ns);
        state.cpu_ns = replacement;
    }
}

pub(crate) struct Event {
    clock: Rc<Clock>,
    saved: Cell<u64>,
    baseline: Cell<Option<u64>>,
}

impl Event {
    pub fn new(clock: Rc<Clock>) -> Self {
        Self {
            clock,
            saved: Cell::new(0),
            baseline: Cell::new(None),
        }
    }

    pub fn value(&self) -> Result<u64, Errno> {
        let running = match self.baseline.get() {
            Some(start) => self.clock.elapsed()?.saturating_sub(start),
            None => 0,
        };
        Ok(self.saved.get().saturating_add(running))
    }

    pub fn enable(&self) -> Result<(), Errno> {
        if self.baseline.get().is_none() {
            self.baseline.set(Some(self.clock.elapsed()?));
        }
        Ok(())
    }

    pub fn disable(&self) -> Result<(), Errno> {
        self.saved.set(self.value()?);
        self.baseline.set(None);
        Ok(())
    }

    pub fn reset(&self) -> Result<(), Errno> {
        if self.baseline.get().is_some() {
            self.baseline.set(Some(self.clock.elapsed()?));
        }
        self.saved.set(0);
        Ok(())
    }
}
