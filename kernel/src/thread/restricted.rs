// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Per-thread Restricted Mode state, single-root address space gate, and wake-port observation.

use core::sync::atomic::{AtomicBool, Ordering};

use super::{Thread, ThreadError, scheduler};
use crate::{
    hardware::{
        self,
        cpu::InterruptGuard,
        execution::{Context, ContextStart},
    },
    ipc::{PortReference, wait::Observer},
    memory::{self, Frame},
    task::{Task, TaskError},
    trap::{ForwardError, restricted::Restricted},
};
use abi::{
    Error,
    register::{GENERAL, GENERAL_ACTIVE, General},
    restricted::{EXIT_ATTACHED, EXIT_INTERRUPTED, EXIT_TRAP, RestrictedState, SUPERVISOR_BASE},
    trap::TrapInfo,
};

pub(super) struct ActiveRestricted {
    pub(super) restricted: Restricted,
    pub(super) guest: Task,
    pub(super) supervisor_slots: [Frame; 2],
    pub(super) output_address: usize,
    pub(super) deadline: Option<u64>,
    pub(super) deadline_expired: bool,
    pub(super) has_wake_port: bool,
}

pub(crate) struct EnterRequest<'a> {
    pub(crate) supervisor: &'a Task,
    pub(crate) restricted: &'a Restricted,
    pub(crate) flags: u64,
    pub(crate) general_bytes: Option<&'a [u8; General::SIZE]>,
    pub(crate) reply_value: u64,
    pub(crate) output_address: usize,
    pub(crate) deadline: Option<u64>,
    pub(crate) wake_port: Option<PortReference>,
    pub(crate) successor: usize,
}

struct CommitEnter<'a> {
    supervisor: &'a Task,
    restricted: &'a Restricted,
    guest: Task,
    guest_space: &'a memory::AddressSpace,
    slots: [Frame; 2],
    output_address: usize,
    deadline: Option<u64>,
    has_wake_port: bool,
    successor: usize,
}

impl Thread {
    pub(crate) fn is_in_restricted(&self) -> bool {
        self.0.data.lock().active_restricted.is_some()
    }

    pub(super) fn active_restricted_info(&self) -> Option<(Task, u64)> {
        let data = self.0.data.lock();
        let active = data.active_restricted.as_ref()?;
        Some((active.guest.clone(), active.restricted.id()))
    }

    pub(super) fn active_space_task(&self, own: &Task) -> Task {
        let mut data = self.0.data.lock();
        if let Some(guest) = &data.attached_guest {
            if guest.is_live() {
                return guest.clone();
            }
            data.attached_guest = None;
        }
        own.clone()
    }

    pub(super) fn restricted_deadline(&self) -> Option<u64> {
        self.0
            .data
            .lock()
            .active_restricted
            .as_ref()
            .and_then(|active| active.deadline)
    }

    pub(super) fn check_restricted_deadline(&self, now: u64) {
        let mut data = self.0.data.lock();
        if let Some(active) = data.active_restricted.as_mut()
            && active.deadline.is_some_and(|deadline| deadline <= now)
        {
            active.deadline = None;
            active.deadline_expired = true;
        }
    }

    pub(super) fn set_current_syscall_return(&self, successor: usize, value: u64) -> bool {
        let data = self.0.data.lock();
        data.resources.as_ref().is_some_and(|resources| {
            resources
                .context
                .set_syscall_return(successor, value)
                .is_ok()
        })
    }

    pub(super) fn should_exit_restricted(&self) -> bool {
        let (expired, deadline, has_wake, wake_flag, guest_live) = {
            let data = self.0.data.lock();
            let Some(active) = data.active_restricted.as_ref() else {
                return false;
            };
            (
                active.deadline_expired,
                active.deadline,
                active.has_wake_port,
                data.wake_port.as_ref().map(|(_, flag)| flag.clone()),
                active.guest.is_live(),
            )
        };
        if !guest_live || expired {
            return true;
        }
        if has_wake && wake_flag.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return true;
        }
        if let Some(deadline) = deadline
            && hardware::timer().now_ns().is_ok_and(|now| now >= deadline)
        {
            return true;
        }
        false
    }

    pub(crate) fn enter_restricted(
        &self,
        request: EnterRequest<'_>,
    ) -> Result<Option<[u64; 2]>, ForwardError> {
        let _interrupts = InterruptGuard::new();
        let slots = request
            .supervisor
            .address_space()
            .map_err(|_| ForwardError::InvalidState)?
            .supervisor_slots()
            .ok_or(ForwardError::InvalidState)?;
        let guest = request.restricted.task().clone();
        if guest.same(request.supervisor) || !guest.is_live() {
            return Err(ForwardError::InvalidState);
        }
        let guest_space = guest
            .address_space()
            .map_err(|_| ForwardError::InvalidState)?;
        if guest_space.bounds().end > SUPERVISOR_BASE as usize {
            return Err(ForwardError::InvalidState);
        }
        let has_wake_port = request.wake_port.is_some();
        let wake_ready = self.sync_wake_port(request.wake_port)?;
        let deadline_ready = match request.deadline {
            Some(deadline) => hardware::timer().now_ns().map_err(ThreadError::from)? >= deadline,
            None => false,
        };
        self.ensure_backup_ready()?;
        request.restricted.begin_enter(
            request.flags,
            request.general_bytes,
            request.reply_value,
        )?;
        if deadline_ready || wake_ready {
            request.restricted.finish_exit(0);
            return Ok(Some([self.interrupted_flags(&guest), 0]));
        }
        if let Err(error) = self.commit_enter(CommitEnter {
            supervisor: request.supervisor,
            restricted: request.restricted,
            guest,
            guest_space: &guest_space,
            slots,
            output_address: request.output_address,
            deadline: request.deadline,
            has_wake_port,
            successor: request.successor,
        }) {
            request.restricted.abort_enter();
            return Err(error);
        }
        if request.deadline.is_some() {
            let _ = scheduler::refresh_timer();
        }
        Ok(None)
    }

    fn interrupted_flags(&self, guest: &Task) -> u64 {
        let attached = self
            .0
            .data
            .lock()
            .attached_guest
            .as_ref()
            .is_some_and(|attached| attached.same(guest));
        EXIT_INTERRUPTED | if attached { EXIT_ATTACHED } else { 0 }
    }

    fn ensure_backup_ready(&self) -> Result<(), ForwardError> {
        let need_backup = {
            let data = self.0.data.lock();
            if data.active_restricted.is_some() || data.resources.is_none() {
                return Err(ForwardError::InvalidState);
            }
            data.restricted_backup.is_none()
        };
        if need_backup {
            let backup = Context::new(ContextStart::Restricted)?;
            self.0.data.lock().restricted_backup = Some(backup);
        }
        Ok(())
    }

    fn commit_enter(&self, enter: CommitEnter<'_>) -> Result<(), ForwardError> {
        let previous = self.0.data.lock().attached_guest.take();
        if let Some(prev) = previous
            && !prev.same(&enter.guest)
            && prev.is_live()
        {
            let _ = prev
                .address_space()
                .and_then(|space| space.detach_supervisor().map_err(Into::into));
        }
        enter.guest_space.detach_supervisor()?;
        if !enter.guest.is_active_space()
            && let Err(error) = enter.guest.activate()
        {
            let _ = enter.supervisor.activate();
            return Err(error.into());
        }
        let mut data = self.0.data.lock();
        let cur = &data
            .resources
            .as_ref()
            .ok_or(ForwardError::InvalidState)?
            .context;
        let backup = data
            .restricted_backup
            .as_ref()
            .ok_or(ForwardError::InvalidState)?;
        let swap = enter
            .restricted
            .with_context(|gst| cur.swap_restricted_enter(backup, gst, enter.successor));
        if let Err(error) = swap {
            drop(data);
            let _ = enter.supervisor.activate();
            return Err(error.into());
        }
        data.attached_guest = Some(enter.guest.clone());
        data.active_restricted = Some(ActiveRestricted {
            restricted: enter.restricted.clone(),
            guest: enter.guest,
            supervisor_slots: enter.slots,
            output_address: enter.output_address,
            deadline: enter.deadline,
            deadline_expired: false,
            has_wake_port: enter.has_wake_port,
        });
        Ok(())
    }

    fn sync_wake_port(&self, port: Option<PortReference>) -> Result<bool, ForwardError> {
        let Some(port) = port else {
            self.clear_wake_port();
            return Ok(false);
        };
        let existing = self.0.data.lock().wake_port.clone();
        let flag = match existing {
            Some((current, flag)) if current.identity() == port.identity() => flag,
            old => {
                if let Some((old_port, old_flag)) = old {
                    old_port.unregister_observer(&Observer::RestrictedWake(old_flag));
                }
                let flag = memory::manager().allocate_arc(AtomicBool::new(false))?;
                port.register_observer(Observer::RestrictedWake(flag.clone()))?;
                self.0.data.lock().wake_port = Some((port.clone(), flag.clone()));
                flag
            }
        };
        flag.store(false, Ordering::Release);
        match port.readiness() {
            Ok(0) => Ok(false),
            Ok(_) | Err(_) => Ok(true),
        }
    }

    fn clear_wake_port(&self) {
        if let Some((port, flag)) = self.0.data.lock().wake_port.take() {
            port.unregister_observer(&Observer::RestrictedWake(flag));
        }
    }

    pub(super) fn exit_restricted_trap(
        &self,
        supervisor: &Task,
        info: TrapInfo,
        last_successor: usize,
    ) {
        self.exit_restricted(supervisor, EXIT_TRAP, Some((info, last_successor)));
    }

    pub(super) fn exit_restricted_interrupted(&self, supervisor: &Task) {
        self.exit_restricted(supervisor, EXIT_INTERRUPTED, None);
    }

    fn exit_restricted(&self, supervisor: &Task, reason: u64, trap: Option<(TrapInfo, usize)>) {
        let Some(active) = self.0.data.lock().active_restricted.take() else {
            return;
        };
        let attached = if active.guest.is_live() {
            active
                .guest
                .address_space()
                .and_then(|space| {
                    space
                        .attach_supervisor(active.supervisor_slots)
                        .map_err(Into::into)
                })
                .is_ok()
        } else {
            false
        };
        if !attached {
            self.0.data.lock().attached_guest = None;
            let _ = supervisor.activate();
        }
        let exit_flags = reason | if attached { EXIT_ATTACHED } else { 0 };
        let (status, values, last_successor) = match trap {
            Some((mut info, last_successor)) => {
                let (general, groups) = self.snapshot_guest_general();
                info.active_groups = groups;
                let mut state = [0u8; RestrictedState::SIZE];
                state[..TrapInfo::SIZE].copy_from_slice(&info.encode());
                state[TrapInfo::SIZE..].copy_from_slice(&general);
                match supervisor.write_user(active.output_address, &state) {
                    Ok(()) => (
                        0,
                        [exit_flags as usize, RestrictedState::SIZE],
                        last_successor,
                    ),
                    Err(_) => (Error::BadAddress as usize, [0, 0], last_successor),
                }
            }
            None => (0, [exit_flags as usize, 0], 0),
        };
        {
            let data = self.0.data.lock();
            if let (Some(resources), Some(backup)) =
                (data.resources.as_ref(), data.restricted_backup.as_ref())
            {
                let _ = active.restricted.with_context(|gst| {
                    resources
                        .context
                        .swap_restricted_exit(backup, gst, status, values)
                });
            }
        }
        active.restricted.finish_exit(last_successor);
        if active.deadline.is_some() {
            let _ = scheduler::refresh_timer();
        }
    }

    fn snapshot_guest_general(&self) -> ([u8; General::SIZE], u64) {
        let mut general = [0u8; General::SIZE];
        let data = self.0.data.lock();
        let Some(resources) = data.resources.as_ref() else {
            return (general, GENERAL_ACTIVE);
        };
        let _ = resources.context.read_registers(GENERAL, &mut general);
        let groups = resources
            .context
            .active_register_groups()
            .unwrap_or(GENERAL_ACTIVE);
        (general, groups)
    }

    pub(crate) fn detach_restricted(&self) -> Result<(), TaskError> {
        let _interrupts = InterruptGuard::new();
        let guest = {
            let mut data = self.0.data.lock();
            if data.active_restricted.is_some() {
                return Err(TaskError::InvalidState);
            }
            data.attached_guest.take()
        };
        if let Some(guest) = guest {
            if let Some(own) = self.task()
                && own.is_live()
            {
                let _ = own.activate();
            }
            if guest.is_live() {
                let _ = guest
                    .address_space()
                    .and_then(|space| space.detach_supervisor().map_err(Into::into));
            }
        }
        Ok(())
    }

    pub(crate) fn detach_if_dead(&self) {
        let guest = {
            let mut data = self.0.data.lock();
            if data
                .attached_guest
                .as_ref()
                .is_some_and(|guest| !guest.is_live())
            {
                data.attached_guest.take()
            } else {
                None
            }
        };
        if guest.is_some() {
            let switched = self
                .task()
                .filter(Task::is_live)
                .and_then(|own| own.activate().ok())
                .is_some();
            if !switched && let Some(manager) = memory::try_manager() {
                let _ = manager.kernel_address_space().activate();
            }
        }
    }

    pub(crate) fn cleanup_restricted(&self, is_current: bool) {
        self.clear_wake_port();
        let (active, guest) = {
            let mut data = self.0.data.lock();
            (data.active_restricted.take(), data.attached_guest.take())
        };
        if let Some(active) = active {
            if is_current {
                let data = self.0.data.lock();
                if let (Some(resources), Some(backup)) =
                    (data.resources.as_ref(), data.restricted_backup.as_ref())
                {
                    let _ = active.restricted.with_context(|gst| {
                        resources
                            .context
                            .swap_restricted_exit(backup, gst, 0, [0; 2])
                    });
                }
            }
            active.restricted.finish_exit(0);
        }
        if let Some(guest) = guest {
            if is_current && guest.is_active_space() {
                let switched = self
                    .task()
                    .filter(Task::is_live)
                    .and_then(|own| own.activate().ok())
                    .is_some();
                if !switched && let Some(manager) = memory::try_manager() {
                    let _ = manager.kernel_address_space().activate();
                }
            }
            if guest.is_live() {
                let _ = guest
                    .address_space()
                    .and_then(|space| space.detach_supervisor().map_err(Into::into));
            }
        }
        self.0.data.lock().restricted_backup = None;
    }
}
