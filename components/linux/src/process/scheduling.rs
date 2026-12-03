// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux scheduling policy and priority tracking.

use super::Thread;

pub(crate) const SCHED_OTHER: i32 = 0;
pub(crate) const SCHED_BATCH: i32 = 3;
pub(crate) const SCHED_IDLE: i32 = 5;

impl Thread<'_> {
    pub(crate) fn set_scheduling(
        &mut self,
        policy: i32,
        nice: i8,
        priority: u8,
    ) -> Result<(), runtime::Error> {
        self.policy = policy;
        self.nice = nice;
        self.priority = priority;
        Ok(())
    }
}
