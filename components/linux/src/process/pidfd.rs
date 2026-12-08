// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Pollable identity shared by all pidfds that refer to one process instance.

use core::cell::Cell;
use runtime::{Event, Handle, Rights, Task, ipc::WaitItem};

pub(crate) struct Pidfd {
    pub pid: usize,
    phase: Cell<u16>,
    event: Handle<Event>,
}

impl Pidfd {
    pub fn new(task: &Handle<Task>, pid: usize, exited: bool) -> Result<Self, runtime::Error> {
        Ok(Self {
            pid,
            phase: Cell::new(u16::from(exited)),
            event: task.event(Rights::SIGNAL | Rights::WAIT)?,
        })
    }

    pub fn exited(&self) {
        self.phase.set(1);
        let _ = self.event.signal(1);
    }

    pub fn reaped(&self) {
        self.phase.set(2);
        let _ = self.event.signal(2);
    }

    pub fn readiness(&self) -> u16 {
        match self.phase.get() {
            0 => 0,
            1 => 0x41,
            _ => 0x51,
        }
    }

    pub fn epoch(&self) -> u64 {
        u64::from(self.phase.get())
    }

    pub fn wait(&self) -> Option<WaitItem<'_>> {
        let phase = self.phase.get();
        (phase < 2).then(|| WaitItem::new(&self.event, 1 << phase))
    }
}
