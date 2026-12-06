// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

pub mod restricted;

use crate::{hardware::execution::ExecutionError, memory::MemoryError, thread::ThreadError};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForwardError {
    Closed,
    WouldBlock,
    TimedOut,
    InvalidState,
    Memory(MemoryError),
    Execution(ExecutionError),
    Thread(ThreadError),
}

impl From<MemoryError> for ForwardError {
    fn from(error: MemoryError) -> Self {
        Self::Memory(error)
    }
}
impl From<ExecutionError> for ForwardError {
    fn from(error: ExecutionError) -> Self {
        Self::Execution(error)
    }
}
impl From<ThreadError> for ForwardError {
    fn from(error: ThreadError) -> Self {
        Self::Thread(error)
    }
}

pub use crate::hardware::trap::{
    ExceptionClass, FaultAccess, Trap, TrapEvent, TrapOrigin, TrapOutcome,
};

pub fn dispatch(trap: &Trap) -> TrapOutcome {
    if trap.origin == TrapOrigin::User {
        return crate::thread::handle_trap(trap);
    }
    if trap.event == TrapEvent::TimerInterrupt {
        return match crate::thread::scheduler::timer_interrupt() {
            Ok(()) => TrapOutcome::Resume,
            Err(error) => {
                log::error!("Failed to handle timer interrupt: {error:?}");
                TrapOutcome::Stop
            }
        };
    }
    if trap.event == TrapEvent::ExternalInterrupt {
        return external_interrupt();
    }
    log::error!(
        "Unhandled {:?} trap at {:#x}: {:?}",
        trap.origin,
        trap.pc,
        trap.event
    );
    TrapOutcome::Stop
}

pub(crate) fn external_interrupt() -> TrapOutcome {
    match crate::device::dispatch_interrupt() {
        Ok(()) => TrapOutcome::Resume,
        Err(error) => {
            log::error!("Failed to dispatch device interrupt: {error:?}");
            TrapOutcome::Stop
        }
    }
}
