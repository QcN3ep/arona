// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux scheduling policy and priority tracking.

pub(crate) const SCHED_OTHER: i32 = 0;
pub(crate) const SCHED_BATCH: i32 = 3;
pub(crate) const SCHED_IDLE: i32 = 5;

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(crate) struct Scheduling {
    pub policy: i32,
    pub nice: i8,
    pub priority: u8,
}

/// Resource limits needed when another process addresses a registered thread.
#[derive(Clone, Copy, Default)]
pub(crate) struct SchedulingLimits {
    pub nice: u64,
    pub realtime: u64,
}

pub(crate) struct Target {
    pub scheduling: alloc::rc::Rc<core::cell::Cell<Scheduling>>,
    pub uid: u32,
    pub euid: u32,
    pub limits: SchedulingLimits,
}

impl Target {
    pub fn set(&self, scheduling: Scheduling) -> Result<(), runtime::Error> {
        self.scheduling.set(scheduling);
        Ok(())
    }

    pub fn permits(&self, uid: u32) -> bool {
        uid == 0 || uid == self.uid || uid == self.euid
    }
}
