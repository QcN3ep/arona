// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Zircon-style Restricted Mode execution contexts, thread state machine, and fast-filter dispatch.

mod filter;

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use spin::Mutex;

use crate::{
    hardware::{
        self,
        cpu::InterruptGuard,
        execution::{Context, ContextStart, RegisterWrite},
    },
    ipc::{PortReference, wait::Observer},
    memory::{self, Frame, HeapArc, MemoryError},
    task::{Task, TaskError},
    thread::{Thread, ThreadError, scheduler},
    trap::ForwardError,
};
use abi::{
    Error,
    register::{GENERAL, GENERAL_ACTIVE, General},
    restricted::{
        ENTER_FULL, ENTER_REPLY, ENTER_RESUME, EXIT_ATTACHED, EXIT_INTERRUPTED, EXIT_TRAP,
        RestrictedState, SUPERVISOR_BASE,
    },
    trap::TrapInfo,
};

pub(crate) use filter::{FastWindow, try_fast_filter};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub struct Restricted(HeapArc<RestrictedInner>);

struct RestrictedInner {
    id: u64,
    task: Task,
    state: Mutex<RestrictedStateData>,
}

struct RestrictedStateData {
    context: Context,
    active: bool,
    last_successor: usize,
}

pub(crate) struct ActiveRestricted {
    pub(crate) restricted: Restricted,
    pub(crate) guest: Task,
    pub(crate) supervisor_slots: [Frame; 2],
    pub(crate) output_address: usize,
    pub(crate) deadline: Option<u64>,
    pub(crate) deadline_expired: bool,
    pub(crate) has_wake_port: bool,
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

impl Restricted {
    pub fn new(task: Task) -> Result<Self, ForwardError> {
        let _interrupts = InterruptGuard::new();
        let context = Context::new(ContextStart::Restricted)?;
        let id = NEXT_ID
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| ForwardError::Memory(MemoryError::NoMemory))?;
        let inner = memory::manager().allocate_arc(RestrictedInner {
            id,
            task,
            state: Mutex::new(RestrictedStateData {
                context,
                active: false,
                last_successor: 0,
            }),
        })?;
        Ok(Self(inner))
    }

    pub fn id(&self) -> u64 {
        self.0.id
    }

    pub fn task(&self) -> &Task {
        &self.0.task
    }

    pub fn register_size(&self, group: u64) -> Result<usize, ForwardError> {
        let _interrupts = InterruptGuard::new();
        if self.0.state.lock().active {
            return Err(ForwardError::InvalidState);
        }
        Ok(hardware::execution().register_size(group)?)
    }

    pub fn read_registers(&self, group: u64, output: &mut [u8]) -> Result<(), ForwardError> {
        let _interrupts = InterruptGuard::new();
        let state = self.0.state.lock();
        if state.active {
            return Err(ForwardError::InvalidState);
        }
        Ok(state.context.read_registers(group, output)?)
    }

    pub fn set_registers(&self, groups: &[RegisterWrite<'_>]) -> Result<(), ForwardError> {
        let _interrupts = InterruptGuard::new();
        let state = self.0.state.lock();
        if state.active {
            return Err(ForwardError::InvalidState);
        }
        Ok(state.context.set_registers(groups, &mut |_| Ok(()))?)
    }

    pub(crate) fn begin_enter(
        &self,
        flags: u64,
        general_bytes: Option<&[u8; General::SIZE]>,
        reply_value: u64,
    ) -> Result<(), ForwardError> {
        let mut state = self.0.state.lock();
        if state.active {
            return Err(ForwardError::InvalidState);
        }
        match flags {
            ENTER_FULL => {
                if let Some(bytes) = general_bytes {
                    state.context.write_general_bytes(bytes)?;
                }
            }
            ENTER_REPLY => {
                if state.last_successor == 0 {
                    return Err(ForwardError::InvalidState);
                }
                state
                    .context
                    .set_syscall_return(state.last_successor, reply_value)?;
            }
            ENTER_RESUME => {}
            _ => return Err(ForwardError::InvalidState),
        }
        state.last_successor = 0;
        state.active = true;
        Ok(())
    }

    pub(crate) fn with_context<R>(&self, action: impl FnOnce(&Context) -> R) -> R {
        let state = self.0.state.lock();
        action(&state.context)
    }

    pub(crate) fn finish_exit(&self, last_successor: usize) {
        let mut state = self.0.state.lock();
        state.active = false;
        state.last_successor = last_successor;
    }

    pub(crate) fn abort_enter(&self) {
        self.0.state.lock().active = false;
    }
}

impl Thread {
    pub(crate) fn is_in_restricted(&self) -> bool {
        self.0.data.lock().active_restricted.is_some()
    }

    pub(crate) fn active_restricted_info(&self) -> Option<(Task, u64)> {
        let data = self.0.data.lock();
        let active = data.active_restricted.as_ref()?;
        Some((active.guest.clone(), active.restricted.id()))
    }

    pub(crate) fn active_space_task(&self, own: &Task) -> Task {
        let mut data = self.0.data.lock();
        if let Some(guest) = &data.attached_guest {
            if guest.is_live() {
                return guest.clone();
            }
            data.attached_guest = None;
        }
        own.clone()
    }

    pub(crate) fn restricted_deadline(&self) -> Option<u64> {
        self.0
            .data
            .lock()
            .active_restricted
            .as_ref()
            .and_then(|active| active.deadline)
    }

    pub(crate) fn check_restricted_deadline(&self, now: u64) {
        let mut data = self.0.data.lock();
        if let Some(active) = data.active_restricted.as_mut()
            && active.deadline.is_some_and(|deadline| deadline <= now)
        {
            active.deadline = None;
            active.deadline_expired = true;
        }
    }

    pub(crate) fn set_current_syscall_return(&self, successor: usize, value: u64) -> bool {
        let data = self.0.data.lock();
        data.resources.as_ref().is_some_and(|resources| {
            resources
                .context
                .set_syscall_return(successor, value)
                .is_ok()
        })
    }

    pub(crate) fn should_exit_restricted(&self) -> bool {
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

    pub(crate) fn exit_restricted_trap(
        &self,
        supervisor: &Task,
        info: TrapInfo,
        last_successor: usize,
    ) {
        self.exit_restricted(supervisor, EXIT_TRAP, Some((info, last_successor)));
    }

    pub(crate) fn exit_restricted_interrupted(&self, supervisor: &Task) {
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
