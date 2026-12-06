// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Trap handling and exit for user Threads.

use super::{Thread, ThreadState, scheduler};
use crate::{
    hardware::{self, cpu::InterruptGuard, execution::RegisterWrite},
    trap::{ForwardError, Trap, TrapEvent, TrapOutcome},
};
use abi::trap::TrapInfo;

const FAULT_STATUS: usize = usize::MAX;

enum UserAction {
    Return(TrapOutcome),
    Exit(usize),
}

pub(crate) fn handle_trap(trap: &Trap) -> TrapOutcome {
    // Exit does not restore the current stack; let the handler's local resources drop normally first.
    match handle(trap) {
        UserAction::Return(outcome) => outcome,
        UserAction::Exit(status) => scheduler::exit(status),
    }
}

fn handle(trap: &Trap) -> UserAction {
    let Some(thread) = scheduler::current() else {
        return UserAction::Return(TrapOutcome::Stop);
    };
    let Some(task) = thread.task_ref() else {
        return UserAction::Return(TrapOutcome::Stop);
    };
    if let ThreadState::Dying(status) = thread.state() {
        thread.cleanup_restricted(true);
        return UserAction::Exit(status);
    }
    if thread.is_in_restricted() {
        return handle_restricted(&thread, task, trap);
    }
    let outcome = match trap.event {
        TrapEvent::Syscall {
            handle,
            arguments,
            successor,
        } => crate::syscall::dispatch(&thread, handle, arguments, successor),
        TrapEvent::TimerInterrupt => match scheduler::timer_interrupt() {
            Ok(()) => TrapOutcome::Resume,
            Err(error) => {
                log::error!("Failed to handle timer interrupt: {error:?}");
                TrapOutcome::Stop
            }
        },
        TrapEvent::ExternalInterrupt => crate::trap::external_interrupt(),
        TrapEvent::SoftwareInterrupt | TrapEvent::OtherInterrupt => {
            log::error!("Unhandled interrupt at {:#x}: {:?}", trap.pc, trap.event);
            TrapOutcome::Stop
        }
        _ => {
            log::warn!("User exception at {:#x}: {:?}", trap.pc, trap.event);
            return UserAction::Exit(FAULT_STATUS);
        }
    };
    if outcome != TrapOutcome::Stop {
        if let Err(error) = scheduler::preempt_if_requested() {
            log::error!("Failed to preempt user thread: {error:?}");
            return UserAction::Return(TrapOutcome::Stop);
        }
        if let ThreadState::Dying(status) = thread.state() {
            thread.cleanup_restricted(true);
            return UserAction::Exit(status);
        }
        if thread.is_in_restricted() && thread.should_exit_restricted() {
            thread.exit_restricted_interrupted(task);
            return UserAction::Return(TrapOutcome::Resume);
        }
    }
    UserAction::Return(outcome)
}

fn handle_restricted(thread: &Thread, supervisor: &crate::task::Task, trap: &Trap) -> UserAction {
    let Some((guest, restricted_id)) = thread.active_restricted_info() else {
        return UserAction::Return(TrapOutcome::Stop);
    };
    match trap.event {
        TrapEvent::Syscall {
            handle,
            arguments,
            successor,
        } => {
            if let Some(page) = guest.fast_page()
                && let Some(value) = crate::trap::restricted::try_fast_filter(
                    &page,
                    &guest,
                    handle as u64,
                    arguments,
                )
                && thread.set_current_syscall_return(successor, value)
            {
                return finish_restricted_return(thread, supervisor);
            }
            let info = forwarded_info(trap, restricted_id).unwrap();
            thread.exit_restricted_trap(supervisor, info, successor);
            UserAction::Return(TrapOutcome::Resume)
        }
        TrapEvent::TimerInterrupt => match scheduler::timer_interrupt() {
            Ok(()) => finish_restricted_return(thread, supervisor),
            Err(error) => {
                log::error!("Failed to handle timer interrupt: {error:?}");
                UserAction::Return(TrapOutcome::Stop)
            }
        },
        TrapEvent::ExternalInterrupt => match crate::trap::external_interrupt() {
            TrapOutcome::Stop => UserAction::Return(TrapOutcome::Stop),
            _ => finish_restricted_return(thread, supervisor),
        },
        TrapEvent::SoftwareInterrupt | TrapEvent::OtherInterrupt => {
            log::error!("Unhandled interrupt at {:#x}: {:?}", trap.pc, trap.event);
            UserAction::Return(TrapOutcome::Stop)
        }
        _ => {
            let Some(info) = forwarded_info(trap, restricted_id) else {
                return UserAction::Return(TrapOutcome::Stop);
            };
            thread.exit_restricted_trap(supervisor, info, 0);
            UserAction::Return(TrapOutcome::Resume)
        }
    }
}

fn finish_restricted_return(thread: &Thread, supervisor: &crate::task::Task) -> UserAction {
    if let Err(error) = scheduler::preempt_if_requested() {
        log::error!("Failed to preempt user thread: {error:?}");
        return UserAction::Return(TrapOutcome::Stop);
    }
    if let ThreadState::Dying(status) = thread.state() {
        thread.cleanup_restricted(true);
        return UserAction::Exit(status);
    }
    if thread.should_exit_restricted() {
        thread.exit_restricted_interrupted(supervisor);
    }
    UserAction::Return(TrapOutcome::Resume)
}

fn forwarded_info(trap: &Trap, thread_id: u64) -> Option<TrapInfo> {
    let mut info = TrapInfo {
        thread: thread_id,
        kind: 0,
        pc: trap.pc as u64,
        successor: trap.pc as u64,
        detail: 0,
        address: 0,
        active_groups: 0,
    };
    match trap.event {
        TrapEvent::Syscall { successor, .. } => {
            info.kind = TrapInfo::SYSCALL;
            info.successor = successor as u64;
        }
        TrapEvent::PageFault { address, access } => {
            info.kind = TrapInfo::PAGE_FAULT;
            info.address = address as u64;
            info.detail = access as u64;
        }
        TrapEvent::IllegalInstruction { instruction } => {
            info.kind = TrapInfo::ILLEGAL_INSTRUCTION;
            info.detail = instruction.map_or(0, u64::from);
        }
        TrapEvent::OtherException { class, address } => {
            info.kind = TrapInfo::EXCEPTION;
            info.detail = class as u64;
            info.address = address.unwrap_or(0) as u64;
        }
        _ => return None,
    }
    Some(info)
}

impl Thread {
    pub fn register_size(&self, group: u64) -> Result<usize, ForwardError> {
        let _interrupts = InterruptGuard::new();
        let data = self.0.data.lock();
        if self.task_ref().is_none() || data.resources.is_none() {
            return Err(ForwardError::InvalidState);
        }
        Ok(hardware::execution().register_size(group)?)
    }

    pub fn read_registers(&self, group: u64, output: &mut [u8]) -> Result<(), ForwardError> {
        let _interrupts = InterruptGuard::new();
        let data = self.0.data.lock();
        if data.state != ThreadState::Created {
            return Err(ForwardError::InvalidState);
        }
        Ok(data
            .resources
            .as_ref()
            .ok_or(ForwardError::InvalidState)?
            .context
            .read_registers(group, output)?)
    }

    pub fn set_registers(&self, groups: &[RegisterWrite<'_>]) -> Result<(), ForwardError> {
        let _interrupts = InterruptGuard::new();
        let space = self
            .task_ref()
            .ok_or(ForwardError::InvalidState)?
            .address_space()
            .map_err(|_| ForwardError::InvalidState)?;
        let data = self.0.data.lock();
        if data.state != ThreadState::Created {
            return Err(ForwardError::InvalidState);
        }
        data.resources
            .as_ref()
            .ok_or(ForwardError::InvalidState)?
            .context
            .set_registers(groups, &mut |entry| space.validate_user_entry(entry))?;
        Ok(())
    }
}
