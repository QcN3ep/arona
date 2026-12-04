// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Task creation ownership, runtime resource reclamation, and exit waiting.

use abi::restricted::FAST_MAX_WINDOWS;
use alloc::vec::Vec;
use arrayvec::ArrayVec;
use core::{
    ops::Range,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
use spin::Mutex;

use super::{
    Handle, HandleError, HandleTable, Object, ObjectReference, ObjectType, Rights, TransferRequest,
};
use crate::{
    hardware::{self, cpu::InterruptGuard, execution::UserEntry, mmu::PagePermissions},
    ipc::{
        Call, CallReference, ChannelError, ChannelReference, MESSAGE_HANDLES, Message,
        ReceivedMessage, WaitItem, WaitManyError, WaitManyResult, WaitMode,
        wait::{Observer, Observers, notify_observers},
    },
    memory::{
        self, AddressSpace, FrameAllocation, HeapArc, HeapBox, MappingInfo, MappingOptions,
        MemoryError, VirtRange,
    },
    thread::{self, Thread, ThreadError, ThreadState, scheduler},
    trap::port::{ForwardError, TrapPort, TrapPortReference},
};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static TASK_RECORDS: AtomicU64 = AtomicU64::new(0);
static TASK_RESOURCES: AtomicU64 = AtomicU64::new(0);

static TASKS: Mutex<TaskRegistry> = Mutex::new(TaskRegistry { first: None });

pub fn allocated_task_records() -> u64 {
    TASK_RECORDS.load(Ordering::Relaxed)
}

pub fn allocated_task_resources() -> u64 {
    TASK_RESOURCES.load(Ordering::Relaxed)
}

pub fn registered_tasks() -> usize {
    let _interrupts = InterruptGuard::new();
    let registry = TASKS.lock();
    let mut count = 0;
    let mut cursor = registry.first.clone();
    while let Some(task) = cursor {
        count += 1;
        cursor = task
            .0
            .resources
            .lock()
            .as_ref()
            .expect("registered task missing resources")
            .next
            .clone();
    }
    count
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskState {
    Created,
    Active,
    Dying(usize),
    Dead(usize),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskError {
    InvalidState,
    Memory(MemoryError),
    Handle(HandleError),
    Thread(ThreadError),
    Channel(ChannelError),
    Wait(WaitManyError),
}

impl From<ChannelError> for TaskError {
    fn from(error: ChannelError) -> Self {
        Self::Channel(error)
    }
}

impl From<WaitManyError> for TaskError {
    fn from(error: WaitManyError) -> Self {
        Self::Wait(error)
    }
}

impl From<MemoryError> for TaskError {
    fn from(error: MemoryError) -> Self {
        Self::Memory(error)
    }
}

impl From<HandleError> for TaskError {
    fn from(error: HandleError) -> Self {
        Self::Handle(error)
    }
}

impl From<ThreadError> for TaskError {
    fn from(error: ThreadError) -> Self {
        Self::Thread(error)
    }
}

/// # Safety
///
/// Must operate on the processor that owns the scheduler and must retain kernel mappings; local interrupts must be disabled when the control reference is dropped.
#[derive(Clone)]
pub struct Task(HeapArc<TaskRecord>);

const INACTIVE_SPACE_ROOT: u64 = u64::MAX;

/// A capability-backed physical data window for fast-filter cursor I/O.
#[derive(Clone)]
pub(crate) struct FastWindow {
    pub allocation: HeapArc<FrameAllocation>,
    pub byte_offset: usize,
    pub byte_len: usize,
    pub base_offset: u64,
    pub writable: bool,
    pub tag: u64,
}

struct TaskRecord {
    id: u64,
    space_root: AtomicU64,
    live: AtomicBool,
    supervised: AtomicBool,
    has_fast_page: AtomicBool,
    fast_windows: Mutex<[Option<FastWindow>; FAST_MAX_WINDOWS]>,
    data: Mutex<TaskData>,
    resources: Mutex<Option<HeapBox<TaskResources>>>,
}

struct TaskData {
    state: TaskState,
    exit_waiters: Option<Thread>,
    observers: Observers,
}

struct TaskRegistry {
    first: Option<Task>,
}

struct TaskResources {
    task: Task,
    creator: Option<Creator>,
    space: HeapArc<AddressSpace>,
    handles: HandleTable,
    threads: Option<Thread>,
    trap: Option<TrapPortReference>,
    fast_page: Option<HeapArc<memory::FrameAccessReference>>,
    ports: Vec<TrapPortReference>,
    next: Option<Task>,
    reclaim_next: Option<HeapBox<TaskResources>>,
}

enum Creator {
    Thread(Thread),
    Task(Task),
}

pub(crate) struct ReservedHandles {
    pub(crate) task: Task,
    pub(crate) handles: ArrayVec<Handle, MESSAGE_HANDLES>,
}

impl Task {
    pub(crate) fn is_live(&self) -> bool {
        self.0.live.load(Ordering::Acquire)
    }

    fn ensure_live(&self) -> Result<(), TaskError> {
        if self.is_live() {
            Ok(())
        } else {
            Err(TaskError::InvalidState)
        }
    }

    fn active_resources(
        &self,
    ) -> Result<spin::MutexGuard<'_, Option<HeapBox<TaskResources>>>, TaskError> {
        if !self.is_live() {
            return Err(TaskError::InvalidState);
        }
        let guard = self.0.resources.lock();
        if !self.is_live() || guard.is_none() {
            return Err(TaskError::InvalidState);
        }
        Ok(guard)
    }

    fn active_space(&self) -> Result<HeapArc<AddressSpace>, TaskError> {
        let guard = self.active_resources()?;
        Ok(guard.as_ref().unwrap().space.clone())
    }

    pub fn create_trap_port(&self) -> Result<TrapPort, ForwardError> {
        let _interrupts = InterruptGuard::new();
        let port = TrapPort::new(self.clone())?;
        {
            let mut guard = self
                .active_resources()
                .map_err(|_| ForwardError::InvalidState)?;
            let resources = guard.as_mut().unwrap();
            if resources.trap.is_some() {
                return Err(ForwardError::InvalidState);
            }
            resources
                .ports
                .try_reserve(1)
                .map_err(|_| MemoryError::NoMemory)?;
            resources.ports.push(port.reference());
        }
        Ok(port)
    }

    pub(crate) fn remove_trap_port(&self, port: &TrapPortReference) {
        let mut guard = self.0.resources.lock();
        if let Some(resources) = guard.as_mut() {
            resources.ports.retain(|owned| !owned.same(port));
        }
    }

    pub fn bind_trap(&self, port: &TrapPortReference) -> Result<(), ForwardError> {
        let _interrupts = InterruptGuard::new();
        let mut guard = self
            .active_resources()
            .map_err(|_| ForwardError::InvalidState)?;
        let resources = guard.as_mut().unwrap();
        if self.state() != TaskState::Created
            || resources.trap.is_some()
            || !resources.ports.is_empty()
        {
            return Err(ForwardError::InvalidState);
        }
        port.bind(self)?;
        resources.trap = Some(port.clone());
        self.0.supervised.store(true, Ordering::Release);
        Ok(())
    }

    pub(crate) fn forwarding_port(&self) -> Result<Option<TrapPortReference>, ForwardError> {
        if !self.0.supervised.load(Ordering::Acquire) {
            return if self.is_live() {
                Ok(None)
            } else {
                Err(ForwardError::InvalidState)
            };
        }
        let guard = self
            .active_resources()
            .map_err(|_| ForwardError::InvalidState)?;
        Ok(guard.as_ref().unwrap().trap.clone())
    }

    pub fn new() -> Result<Self, TaskError> {
        let _interrupts = InterruptGuard::new();
        let creator = thread::current().ok_or(TaskError::InvalidState)?;
        let owner = creator
            .task()
            .map_or(Creator::Thread(creator), Creator::Task);
        TASKS.lock().create(Some(owner))
    }

    pub(crate) fn new_root() -> Result<Self, TaskError> {
        let _interrupts = InterruptGuard::new();
        TASKS.lock().create(None)
    }

    pub fn create_child(&self) -> Result<Self, TaskError> {
        let _interrupts = InterruptGuard::new();
        TASKS.lock().create(Some(Creator::Task(self.clone())))
    }

    pub fn state(&self) -> TaskState {
        let _interrupts = InterruptGuard::new();
        self.0.data.lock().state
    }

    pub fn insert(&self, object: Object, rights: Rights) -> Result<Handle, TaskError> {
        let _interrupts = InterruptGuard::new();
        let mut entries = ArrayVec::from([super::HandleEntry { object, rights }]);
        let mut reservation = self.reserve_handles(1)?;
        let handle = reservation.handles[0];
        reservation.publish(&mut entries)?;
        Ok(handle)
    }

    pub(crate) fn with_handles<T>(
        &self,
        operation: impl FnOnce(&HandleTable) -> T,
    ) -> Result<T, TaskError> {
        let _interrupts = InterruptGuard::new();
        let guard = self.active_resources()?;
        Ok(operation(&guard.as_ref().unwrap().handles))
    }

    pub(crate) fn handle_info(&self, handle: Handle) -> Result<(ObjectType, Rights), TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self
            .active_resources()?
            .as_ref()
            .unwrap()
            .handles
            .info(handle)?)
    }

    pub fn get(
        &self,
        handle: Handle,
        kind: ObjectType,
        rights: Rights,
    ) -> Result<ObjectReference, TaskError> {
        let _interrupts = InterruptGuard::new();
        let guard = self.active_resources()?;
        Ok(guard.as_ref().unwrap().handles.get(handle, kind, rights)?)
    }

    pub fn close(&self, handle: Handle) -> Result<(), TaskError> {
        let _interrupts = InterruptGuard::new();
        let entry = self
            .active_resources()?
            .as_ref()
            .unwrap()
            .handles
            .remove(handle)?;
        drop(entry);
        Ok(())
    }

    pub fn duplicate(&self, handle: Handle, rights: Rights) -> Result<Handle, TaskError> {
        let _interrupts = InterruptGuard::new();
        let guard = self.active_resources()?;
        Ok(guard.as_ref().unwrap().handles.duplicate(handle, rights)?)
    }

    pub fn install_handle(
        &self,
        source: &Self,
        request: TransferRequest,
    ) -> Result<Handle, TaskError> {
        let _interrupts = InterruptGuard::new();
        // Multiple TaskRecord::resources locks must be acquired in ascending TaskRecord::id order.
        let (target_guard, source_guard) = if self.same(source) {
            (self.active_resources()?, None)
        } else if self.0.id < source.0.id {
            (self.active_resources()?, Some(source.active_resources()?))
        } else {
            let source_guard = source.active_resources()?;
            let target_guard = self.active_resources()?;
            (target_guard, Some(source_guard))
        };
        if self.state() != TaskState::Created {
            return Err(TaskError::InvalidState);
        }
        let target_handles = &target_guard.as_ref().unwrap().handles;
        let source_handles = source_guard
            .as_ref()
            .map_or(target_handles, |guard| &guard.as_ref().unwrap().handles);
        let transfer = source_handles.prepare_transfer(target_handles, &[request])?;
        let handle = transfer.handles().next().unwrap();
        transfer.commit()?;
        Ok(handle)
    }

    pub fn try_send(
        &self,
        channel: Handle,
        message: Message,
        transfers: &[TransferRequest],
    ) -> Result<(), TaskError> {
        self.send_with(channel, message, transfers, WaitMode::NonBlocking)
    }

    pub fn send(
        &self,
        channel: Handle,
        message: Message,
        transfers: &[TransferRequest],
    ) -> Result<(), TaskError> {
        self.send_with(channel, message, transfers, WaitMode::Blocking)
    }

    pub fn send_until(
        &self,
        channel: Handle,
        message: Message,
        transfers: &[TransferRequest],
        deadline_ns: u64,
    ) -> Result<(), TaskError> {
        self.send_with(channel, message, transfers, WaitMode::Deadline(deadline_ns))
    }

    pub fn try_receive(
        &self,
        channel: Handle,
        handle_capacity: usize,
    ) -> Result<ReceivedMessage, TaskError> {
        self.receive_with(channel, handle_capacity, WaitMode::NonBlocking)
    }

    pub fn receive(
        &self,
        channel: Handle,
        handle_capacity: usize,
    ) -> Result<ReceivedMessage, TaskError> {
        self.receive_with(channel, handle_capacity, WaitMode::Blocking)
    }

    pub fn receive_until(
        &self,
        channel: Handle,
        handle_capacity: usize,
        deadline_ns: u64,
    ) -> Result<ReceivedMessage, TaskError> {
        self.receive_with(channel, handle_capacity, WaitMode::Deadline(deadline_ns))
    }

    pub fn call(
        &self,
        channel: Handle,
        message: Message,
        transfers: &[TransferRequest],
    ) -> Result<ReceivedMessage, TaskError> {
        self.call_with(channel, message, transfers, None)
    }

    pub fn call_until(
        &self,
        channel: Handle,
        message: Message,
        transfers: &[TransferRequest],
        deadline_ns: u64,
    ) -> Result<ReceivedMessage, TaskError> {
        self.call_with(
            channel,
            message,
            transfers,
            (deadline_ns != u64::MAX).then_some(deadline_ns),
        )
    }

    fn call_with(
        &self,
        handle: Handle,
        message: Message,
        transfers: &[TransferRequest],
        deadline: Option<u64>,
    ) -> Result<ReceivedMessage, TaskError> {
        self.call_deliver(handle, message, transfers, deadline, &mut false, |_, _| {
            Ok(())
        })
    }

    pub(crate) fn call_deliver(
        &self,
        handle: Handle,
        message: Message,
        transfers: &[TransferRequest],
        deadline: Option<u64>,
        committed: &mut bool,
        deliver: impl FnOnce(&ReceivedMessage, &[super::HandleEntry]) -> Result<(), TaskError>,
    ) -> Result<ReceivedMessage, TaskError> {
        let mode = deadline.map_or(WaitMode::Blocking, WaitMode::Deadline);
        let (call, handoff) = self.submit_call_handoff(handle, message, transfers, mode)?;
        *committed = true;
        call.wait_with_handoff(handoff, deliver)
    }

    pub fn start_call(
        &self,
        handle: Handle,
        message: Message,
        transfers: &[TransferRequest],
    ) -> Result<Call, TaskError> {
        let (call, handoff) =
            self.submit_call_handoff(handle, message, transfers, WaitMode::NonBlocking)?;
        if let Some(waker) = handoff {
            waker.wake();
        }
        Ok(call)
    }

    fn submit_call_handoff(
        &self,
        handle: Handle,
        message: Message,
        transfers: &[TransferRequest],
        mode: WaitMode,
    ) -> Result<(Call, Option<crate::thread::Waker>), TaskError> {
        let deadline = mode.deadline();
        let _interrupts = InterruptGuard::new();
        let channel = self.channel(handle, Rights::READ | Rights::WRITE)?;
        self.active_resources()?
            .as_ref()
            .unwrap()
            .handles
            .validate_transfer::<{ MESSAGE_HANDLES - 1 }>(transfers)?;
        let (call, reply) = Call::new(self, deadline)?;
        let mut reply = Some(reply);
        let handoff = channel.send_with_handoff(message, mode, true, || {
            let guard = self.active_resources()?;
            let table = &guard.as_ref().unwrap().handles;
            table.get(handle, ObjectType::Channel, Rights::READ | Rights::WRITE)?;
            if let Some(deadline) = deadline
                && hardware::timer().now_ns().map_err(ThreadError::from)? >= deadline
            {
                return Err(ChannelError::TimedOut.into());
            }
            table.transfer_out::<{ MESSAGE_HANDLES - 1 }, TaskError>(
                transfers,
                Some(super::HandleEntry::reply(reply.take().unwrap())),
                |objects| channel.check_transfer(objects).map_err(Into::into),
            )
        })?;
        Ok((call, handoff))
    }

    pub(crate) fn receive_call_deliver(
        &self,
        call: &CallReference,
        deliver: impl FnOnce(&ReceivedMessage, &[super::HandleEntry]) -> Result<(), TaskError>,
    ) -> Result<ReceivedMessage, TaskError> {
        let _interrupts = InterruptGuard::new();
        if !call.destination_task()?.same(self) {
            return Err(HandleError::Denied.into());
        }
        let result = {
            let guard = self.active_resources()?;
            call.receive_with(&guard.as_ref().unwrap().handles, deliver)
        };
        call.notify();
        result
    }

    pub(crate) fn reply_handoff(
        &self,
        handle: Handle,
        message: Message,
        transfers: &[TransferRequest],
    ) -> Result<Option<crate::thread::Waker>, TaskError> {
        let _interrupts = InterruptGuard::new();
        let ObjectReference::Reply(reply) = self.get(handle, ObjectType::Reply, Rights::WRITE)?
        else {
            unreachable!("invalid reply handle type");
        };
        let result = {
            let target = reply.destination()?;
            target.ensure_live()?;
            self.active_resources()?
                .as_ref()
                .unwrap()
                .handles
                .reply_to_handoff(handle, &reply, message, transfers)
        };
        reply.notify();
        result
    }

    pub fn reply(
        &self,
        handle: Handle,
        message: Message,
        transfers: &[TransferRequest],
    ) -> Result<(), TaskError> {
        if let Some(waker) = self.reply_handoff(handle, message, transfers)? {
            waker.wake();
        }
        Ok(())
    }

    pub(crate) fn reserve_handles(&self, count: usize) -> Result<ReservedHandles, TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(ReservedHandles {
            task: self.clone(),
            handles: self
                .active_resources()?
                .as_ref()
                .unwrap()
                .handles
                .reserve_handles(count)?,
        })
    }

    pub fn try_wait_many(&self, items: &[WaitItem]) -> Result<WaitManyResult, TaskError> {
        self.wait_many_with(items, WaitMode::NonBlocking)
    }

    pub fn wait_many(&self, items: &[WaitItem]) -> Result<WaitManyResult, TaskError> {
        self.wait_many_with(items, WaitMode::Blocking)
    }

    pub fn wait_many_until(
        &self,
        items: &[WaitItem],
        deadline_ns: u64,
    ) -> Result<WaitManyResult, TaskError> {
        self.wait_many_with(items, WaitMode::Deadline(deadline_ns))
    }

    fn wait_many_with(
        &self,
        items: &[WaitItem],
        mode: WaitMode,
    ) -> Result<WaitManyResult, TaskError> {
        Ok(crate::ipc::wait::wait_many(
            self,
            items.len(),
            |index| Ok(items[index]),
            mode,
        )?)
    }

    pub(crate) fn send_with(
        &self,
        handle: Handle,
        message: Message,
        transfers: &[TransferRequest],
        mode: WaitMode,
    ) -> Result<(), TaskError> {
        let channel = self.channel(handle, Rights::WRITE)?;
        {
            let _interrupts = InterruptGuard::new();
            self.active_resources()?
                .as_ref()
                .unwrap()
                .handles
                .validate_transfer::<MESSAGE_HANDLES>(transfers)?;
        }
        channel.send_with(message, mode, false, || {
            let guard = self.active_resources()?;
            let table = &guard.as_ref().unwrap().handles;
            table.get(handle, ObjectType::Channel, Rights::WRITE)?;
            table.transfer_out::<MESSAGE_HANDLES, _>(transfers, None, |objects| {
                channel.check_transfer(objects).map_err(Into::into)
            })
        })
    }

    fn receive_with(
        &self,
        handle: Handle,
        capacity: usize,
        mode: WaitMode,
    ) -> Result<ReceivedMessage, TaskError> {
        self.receive_deliver(handle, capacity, mode, |_, _| Ok(()))
    }

    pub(crate) fn receive_deliver_handoff(
        &self,
        handle: Handle,
        capacity: usize,
        mode: WaitMode,
        handoff: Option<crate::thread::Waker>,
        mut deliver: impl FnMut(&ReceivedMessage, &[super::HandleEntry]) -> Result<(), TaskError>,
    ) -> Result<ReceivedMessage, TaskError> {
        let channel = match self.channel(handle, Rights::READ) {
            Ok(channel) => channel,
            Err(err) => {
                if let Some(waker) = handoff {
                    waker.wake();
                }
                return Err(err);
            }
        };
        channel.receive_with_handoff(mode, capacity, handoff, |message, has_reply, entries| {
            self.get(handle, ObjectType::Channel, Rights::READ)?;
            let mut reservation = self.reserve_handles(entries.len())?;
            let response = ReceivedMessage::new(*message, reservation.handles.clone(), has_reply);
            deliver(&response, entries)?;
            reservation.publish_received(entries)?;
            Ok(response.handles().iter().copied().collect())
        })
    }

    pub(crate) fn receive_deliver(
        &self,
        handle: Handle,
        capacity: usize,
        mode: WaitMode,
        deliver: impl FnMut(&ReceivedMessage, &[super::HandleEntry]) -> Result<(), TaskError>,
    ) -> Result<ReceivedMessage, TaskError> {
        self.receive_deliver_handoff(handle, capacity, mode, None, deliver)
    }

    fn channel(&self, handle: Handle, rights: Rights) -> Result<ChannelReference, TaskError> {
        let ObjectReference::Channel(channel) = self.get(handle, ObjectType::Channel, rights)?
        else {
            unreachable!("invalid channel handle type");
        };
        Ok(channel)
    }

    pub fn allocate_frames(&self, frames: u64) -> Result<FrameAllocation, TaskError> {
        let _interrupts = InterruptGuard::new();
        self.ensure_live()?;
        Ok(memory::manager().allocate(
            memory::FrameOwner::User(self.0.id),
            memory::FramePurpose::Data,
            frames,
        )?)
    }

    /// Allocates `frames` contiguous frames aligned to `alignment` bytes.
    pub fn allocate_frames_aligned(
        &self,
        frames: u64,
        alignment: u64,
    ) -> Result<FrameAllocation, TaskError> {
        if alignment < hardware::mmu::PAGE_SIZE as u64 || !alignment.is_power_of_two() {
            return Err(MemoryError::InvalidRequest.into());
        }
        let _interrupts = InterruptGuard::new();
        self.ensure_live()?;
        Ok(memory::manager().allocate_contiguous(
            memory::FrameOwner::User(self.0.id),
            memory::FramePurpose::Data,
            frames,
            alignment,
        )?)
    }

    pub fn clone_frames(
        &self,
        source: &FrameAllocation,
        source_offset: u64,
        frames: u64,
        alignment: u64,
    ) -> Result<FrameAllocation, TaskError> {
        if alignment != 0
            && (alignment < crate::hardware::mmu::PAGE_SIZE as u64 || !alignment.is_power_of_two())
        {
            return Err(MemoryError::InvalidRequest.into());
        }
        let _interrupts = InterruptGuard::new();
        self.ensure_live()?;
        Ok(memory::manager().clone_frames(
            memory::FrameOwner::User(self.0.id),
            source,
            source_offset,
            frames,
            alignment,
        )?)
    }

    pub fn map(
        &self,
        allocation: &FrameAllocation,
        frames: Range<u64>,
        options: MappingOptions,
    ) -> Result<VirtRange, TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self.active_space()?.map(allocation, frames, options)?)
    }

    pub(crate) fn address_space(&self) -> Result<HeapArc<AddressSpace>, TaskError> {
        let _interrupts = InterruptGuard::new();
        self.active_space()
    }

    pub(crate) fn pin_user_memory(
        &self,
        address: usize,
        length: usize,
        write: bool,
    ) -> Result<memory::MemoryBuffer, memory::UserMemoryError> {
        let _interrupts = InterruptGuard::new();
        let space = self
            .active_space()
            .map_err(|_| memory::UserMemoryError(MemoryError::NotMapped))?;
        space.pin_user_memory(address, length, write)
    }

    pub(crate) fn user_address_space(
        &self,
    ) -> Result<HeapArc<AddressSpace>, memory::UserMemoryError> {
        self.address_space()
            .map_err(|_| memory::UserMemoryError(MemoryError::NotMapped))
    }

    pub(crate) fn read_user(
        &self,
        address: usize,
        bytes: &mut [u8],
    ) -> Result<(), memory::UserMemoryError> {
        self.user_address_space()?.read_user(address, bytes)
    }

    pub(crate) fn write_user(
        &self,
        address: usize,
        bytes: &[u8],
    ) -> Result<(), crate::memory::UserMemoryError> {
        self.user_address_space()?.write_user(address, bytes)
    }

    pub fn restrict_bounds(&self, range: VirtRange) -> Result<(), TaskError> {
        let _interrupts = InterruptGuard::new();
        self.active_space()?.restrict_bounds(range)?;
        Ok(())
    }

    pub fn create_restricted(&self) -> Result<crate::trap::restricted::Restricted, ForwardError> {
        let _interrupts = InterruptGuard::new();
        let guard = self
            .active_resources()
            .map_err(|_| ForwardError::InvalidState)?;
        if guard.as_ref().unwrap().space.bounds().end > abi::restricted::SUPERVISOR_BASE as usize {
            return Err(ForwardError::InvalidState);
        }
        drop(guard);
        crate::trap::restricted::Restricted::new(self.clone())
    }

    pub fn bind_fast_page(&self, allocation: Option<&FrameAllocation>) -> Result<(), TaskError> {
        let _interrupts = InterruptGuard::new();
        let access = match allocation {
            Some(allocation) => {
                if allocation.info().frames != 1 {
                    return Err(MemoryError::InvalidRequest.into());
                }
                let frame = allocation
                    .frames()
                    .next()
                    .ok_or(MemoryError::InvalidRequest)?;
                let reference = allocation.access(
                    frame,
                    memory::ReferenceKind::Temporary,
                    memory::FrameAccess::Write,
                )?;
                Some(memory::manager().allocate_arc(reference)?)
            }
            None => None,
        };
        let mut guard = self.active_resources()?;
        let has = access.is_some();
        if !has {
            *self.0.fast_windows.lock() = [const { None }; FAST_MAX_WINDOWS];
        }
        guard.as_mut().unwrap().fast_page = access;
        self.0.has_fast_page.store(has, Ordering::Release);
        Ok(())
    }

    pub(crate) fn bind_fast_window(
        &self,
        slot: usize,
        window: Option<FastWindow>,
    ) -> Result<(), MemoryError> {
        let mut slots = self.0.fast_windows.lock();
        if slot == 255 && window.is_none() {
            for item in slots.iter_mut() {
                *item = None;
            }
            Ok(())
        } else if slot < FAST_MAX_WINDOWS {
            slots[slot] = window;
            Ok(())
        } else {
            Err(MemoryError::InvalidRequest)
        }
    }

    pub(crate) fn with_fast_window<R>(
        &self,
        tag: u64,
        offset: u64,
        len: usize,
        writable: bool,
        f: impl FnOnce(&FastWindow) -> R,
    ) -> Option<R> {
        let end = offset.checked_add(len as u64)?;
        let slots = self.0.fast_windows.lock();
        let matches = |slot: &FastWindow| {
            slot.tag == tag
                && offset >= slot.base_offset
                && slot
                    .base_offset
                    .checked_add(slot.byte_len as u64)
                    .is_some_and(|win_end| end <= win_end)
                && (!writable || slot.writable)
        };
        let sub = ((offset / 65536) % 16) as usize;
        for bank in 0..4 {
            if let Some(slot) = slots[bank * 16 + sub].as_ref()
                && matches(slot)
            {
                return Some(f(slot));
            }
        }
        for slot in slots.iter().flatten() {
            if matches(slot) {
                return Some(f(slot));
            }
        }
        None
    }

    pub(crate) fn fast_page(&self) -> Option<HeapArc<memory::FrameAccessReference>> {
        if !self.0.has_fast_page.load(Ordering::Acquire) {
            return None;
        }
        self.0
            .resources
            .lock()
            .as_ref()
            .and_then(|resources| resources.fast_page.clone())
    }

    pub(crate) fn check_user_memory(
        &self,
        address: usize,
        length: usize,
        write: bool,
    ) -> Result<(), memory::UserMemoryError> {
        self.user_address_space()?
            .with_user_memory(address, length, write, |_| Ok(()))
    }

    pub fn map_at(
        &self,
        address: usize,
        allocation: &FrameAllocation,
        frames: Range<u64>,
        options: MappingOptions,
    ) -> Result<VirtRange, TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self
            .active_space()?
            .map_at(address, allocation, frames, options)?)
    }

    pub fn map_huge(
        &self,
        allocation: &FrameAllocation,
        frames: Range<u64>,
        options: MappingOptions,
    ) -> Result<VirtRange, TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self.active_space()?.map_huge(allocation, frames, options)?)
    }

    pub fn map_huge_at(
        &self,
        address: usize,
        allocation: &FrameAllocation,
        frames: Range<u64>,
        options: MappingOptions,
    ) -> Result<VirtRange, TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self
            .active_space()?
            .map_huge_at(address, allocation, frames, options)?)
    }

    pub fn protect(&self, range: VirtRange, permissions: PagePermissions) -> Result<(), TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self.active_space()?.protect(range, permissions)?)
    }

    pub fn reserve(
        &self,
        length: usize,
        alignment: usize,
        address: Option<usize>,
    ) -> Result<VirtRange, TaskError> {
        if alignment < hardware::mmu::PAGE_SIZE
            || !alignment.is_power_of_two()
            || address.is_some_and(|address| !address.is_multiple_of(alignment))
        {
            return Err(MemoryError::InvalidRequest.into());
        }
        let _interrupts = InterruptGuard::new();
        let space = self.active_space()?;
        if let Some(start) = address {
            let range = VirtRange {
                start,
                end: start
                    .checked_add(length)
                    .ok_or(MemoryError::InvalidRequest)?,
            };
            space.reserve_at(range)?;
            Ok(range)
        } else {
            Ok(space.reserve(length, alignment)?)
        }
    }

    pub fn unreserve(&self, range: VirtRange) -> Result<(), TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self.active_space()?.unreserve(range)?)
    }

    pub fn unmap(&self, range: VirtRange) -> Result<(), TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self.active_space()?.unmap(range)?)
    }

    pub fn query(&self, address: usize) -> Result<Option<MappingInfo>, TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self.active_space()?.query(address)?)
    }

    pub fn query_next(&self, address: usize) -> Result<Option<MappingInfo>, TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self.active_space()?.query_next(address)?)
    }

    pub fn terminate(&self, status: usize) {
        let _interrupts = InterruptGuard::new();
        TASKS.lock().signal(|task, _| task.same(self), status);
        if let Some(current) = thread::current() {
            current.detach_if_dead();
        }
        scheduler::reap_terminated();
        reclaim_finished();
    }

    pub fn wait(&self) -> Result<usize, TaskError> {
        Ok(thread::wait_for_task(self.clone(), None)?.unwrap())
    }

    pub fn wait_until(&self, deadline_ns: u64) -> Result<Option<usize>, TaskError> {
        Ok(thread::wait_for_task(self.clone(), Some(deadline_ns))?)
    }

    pub fn create_thread(&self, entry: UserEntry) -> Result<Thread, TaskError> {
        let _interrupts = InterruptGuard::new();
        self.active_space()?
            .validate_user_entry(entry)
            .map_err(ThreadError::from)?;
        let thread = Thread::new_user(self.clone(), entry)?;
        let mut guard = self.active_resources()?;
        let resources = guard.as_mut().unwrap();
        thread.set_task_next(resources.threads.take());
        resources.threads = Some(thread.clone());
        Ok(thread)
    }

    pub(crate) fn start_thread(&self, thread: &Thread) -> Result<(), ThreadError> {
        let _interrupts = InterruptGuard::new();
        let mut guard = self
            .active_resources()
            .map_err(|_| ThreadError::InvalidState)?;
        if thread.state() != ThreadState::Created {
            return Err(ThreadError::InvalidState);
        }
        guard
            .as_ref()
            .unwrap()
            .validate_entry(thread.initial_entry().ok_or(ThreadError::InvalidState)?)?;
        scheduler::start(thread)?;
        let mut data = self.0.data.lock();
        if data.state == TaskState::Created {
            data.state = TaskState::Active;
            drop(data);
            guard.as_mut().unwrap().creator = None;
        }
        Ok(())
    }

    pub(crate) fn is_active_space(&self) -> bool {
        let root = self.0.space_root.load(Ordering::Acquire);
        root != INACTIVE_SPACE_ROOT
            && memory::try_manager().is_some_and(|manager| {
                manager
                    .active_root()
                    .is_some_and(|active| active.address() == root)
            })
    }

    pub(crate) fn activate(&self) -> Result<(), ThreadError> {
        if self.is_active_space() {
            return Ok(());
        }
        let space = self
            .0
            .resources
            .lock()
            .as_ref()
            .ok_or(ThreadError::InvalidState)?
            .space
            .clone();
        space.activate()?;
        Ok(())
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        HeapArc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn identity(&self) -> usize {
        self.0.as_ptr().addr()
    }

    pub(crate) fn with_exit_waiters<T>(&self, action: impl FnOnce(&mut Option<Thread>) -> T) -> T {
        action(&mut self.0.data.lock().exit_waiters)
    }

    pub(crate) fn register_observer(&self, observer: Observer) -> Result<(), MemoryError> {
        self.0.data.lock().observers.insert(observer)
    }

    pub(crate) fn unregister_observer(&self, observer: &Observer) {
        self.0.data.lock().observers.remove(observer);
    }

    pub(crate) fn wake_waiters(&self) {
        notify_observers(|index| self.0.data.lock().observers.get(index));
    }

    pub(crate) fn finish_exit(&self, status: usize) {
        self.0.data.lock().state = TaskState::Dead(status);
        log::debug!("Task {} exited with status {status}", self.0.id);
    }
}

impl ReservedHandles {
    fn publish_received<const N: usize>(
        &mut self,
        entries: &mut ArrayVec<super::HandleEntry, N>,
    ) -> Result<(), TaskError> {
        let _interrupts = InterruptGuard::new();
        self.task
            .active_resources()?
            .as_ref()
            .unwrap()
            .handles
            .publish_received(&self.handles, entries)?;
        self.handles.clear();
        Ok(())
    }

    pub(crate) fn publish<const N: usize>(
        &mut self,
        entries: &mut ArrayVec<super::HandleEntry, N>,
    ) -> Result<(), TaskError> {
        let _interrupts = InterruptGuard::new();
        self.task
            .active_resources()?
            .as_ref()
            .unwrap()
            .handles
            .publish_reserved(&self.handles, entries)?;
        self.handles.clear();
        Ok(())
    }
}

impl Drop for ReservedHandles {
    fn drop(&mut self) {
        let _interrupts = InterruptGuard::new();
        let entries = self
            .task
            .0
            .resources
            .lock()
            .as_ref()
            .map(|resources| resources.handles.release_reply_handles(&self.handles));
        drop(entries);
    }
}

impl TaskRegistry {
    fn create(&mut self, creator: Option<Creator>) -> Result<Task, TaskError> {
        if let Some(Creator::Task(parent)) = &creator {
            parent.active_resources()?;
        }
        let space = memory::manager().allocate_arc(AddressSpace::new()?)?;
        let id = NEXT_ID
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| MemoryError::NoMemory)?;
        TASK_RECORDS.fetch_add(1, Ordering::Relaxed);
        let task = Task(memory::manager().allocate_arc(TaskRecord {
            id,
            space_root: AtomicU64::new(space.root().address()),
            live: AtomicBool::new(true),
            supervised: AtomicBool::new(false),
            has_fast_page: AtomicBool::new(false),
            fast_windows: Mutex::new([const { None }; FAST_MAX_WINDOWS]),
            data: Mutex::new(TaskData {
                state: TaskState::Created,
                exit_waiters: None,
                observers: Observers::new(),
            }),
            resources: Mutex::new(None),
        })?);
        TASK_RESOURCES.fetch_add(1, Ordering::Relaxed);
        let mut resources = HeapBox::try_new(TaskResources {
            task: task.clone(),
            creator: None,
            space,
            handles: HandleTable::new(),
            threads: None,
            trap: None,
            fast_page: None,
            ports: Vec::new(),
            next: None,
            reclaim_next: None,
        })
        .map_err(|_| MemoryError::NoMemory)?;
        // Child Tasks are ordered after their creator so that termination can process Tasks in ancestor-first order in a single pass.
        match &creator {
            None | Some(Creator::Thread(_)) => {
                resources.next = self.first.replace(task.clone());
            }
            Some(Creator::Task(parent)) => {
                let mut parent_guard = parent.0.resources.lock();
                let parent_res = parent_guard.as_mut().ok_or(TaskError::InvalidState)?;
                resources.next = parent_res.next.replace(task.clone());
            }
        }
        resources.creator = creator;
        *task.0.resources.lock() = Some(resources);
        Ok(task)
    }

    fn signal(&mut self, matches: impl Fn(&Task, &TaskResources) -> bool, status: usize) {
        let mut cursor = self.first.clone();
        while let Some(task) = cursor {
            let (next, threads) = {
                let guard = task.0.resources.lock();
                let resources = guard.as_ref().expect("registered task missing resources");
                let parent_dying = matches!(
                    &resources.creator,
                    Some(Creator::Task(parent)) if matches!(parent.state(), TaskState::Dying(_))
                );
                let threads = if (matches(&task, resources) || parent_dying)
                    && !matches!(task.state(), TaskState::Dying(_))
                {
                    task.0.live.store(false, Ordering::Release);
                    task.0.data.lock().state = TaskState::Dying(status);
                    resources.threads.clone()
                } else {
                    None
                };
                (resources.next.clone(), threads)
            };
            let mut thread = threads;
            while let Some(current) = thread {
                thread = current.task_next();
                scheduler::terminate(&current, status);
            }
            cursor = next;
        }
    }

    fn detach_finished(&mut self) -> Option<HeapBox<TaskResources>> {
        let mut cleanup = None;
        let mut previous: Option<Task> = None;
        let mut cursor = self.first.clone();
        while let Some(task) = cursor {
            let (detach, next) = {
                let guard = task.0.resources.lock();
                let resources = guard.as_ref().expect("registered task missing resources");
                let detach =
                    matches!(task.state(), TaskState::Dying(_)) && resources.threads.is_none();
                (detach, resources.next.clone())
            };
            if detach {
                if let Some(prev) = &previous {
                    prev.0
                        .resources
                        .lock()
                        .as_mut()
                        .expect("registered task missing resources")
                        .next = next.clone();
                } else {
                    self.first = next.clone();
                }
                let mut resources = task.0.resources.lock().take().unwrap();
                *task.0.fast_windows.lock() = [const { None }; FAST_MAX_WINDOWS];
                resources.next = None;
                resources.reclaim_next = cleanup;
                cleanup = Some(resources);
            } else {
                previous = Some(task);
            }
            cursor = next;
        }
        cleanup
    }
}

impl Drop for TaskRecord {
    fn drop(&mut self) {
        TASK_RECORDS.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Drop for TaskResources {
    fn drop(&mut self) {
        for port in &self.ports {
            port.close();
        }
        if let Some(port) = &self.trap {
            port.unbind(&self.task);
        }
        TASK_RESOURCES.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) fn thread_exited(thread: &Thread, status: usize) {
    let _interrupts = InterruptGuard::new();
    if let Some(task) = thread.task() {
        let (empty, trap_port) = {
            let mut guard = task.0.resources.lock();
            let resources = guard.as_mut().expect("missing thread task");
            resources.remove_thread(thread);
            (resources.threads.is_none(), resources.trap.clone())
        };
        if let Some(port) = trap_port {
            port.remove_thread(thread);
        }
        if empty && task.state() == TaskState::Active {
            TASKS
                .lock()
                .signal(|candidate, _| candidate.same(&task), status);
        }
    } else {
        TASKS.lock().signal(
            |_, resources| {
                matches!(
                    &resources.creator,
                    Some(Creator::Thread(creator)) if creator.same(thread)
                )
            },
            status,
        );
    }
}

pub(crate) fn reclaim_finished() {
    let cleanup = TASKS.lock().detach_finished();
    reclaim(cleanup);
}

impl TaskResources {
    fn validate_entry(&self, entry: UserEntry) -> Result<(), ThreadError> {
        self.space.validate_user_entry(entry).map_err(Into::into)
    }

    fn remove_thread(&mut self, target: &Thread) {
        let mut previous: Option<Thread> = None;
        let mut cursor = self.threads.clone();
        while let Some(thread) = cursor {
            let next = thread.task_next();
            if thread.same(target) {
                if let Some(previous) = previous {
                    previous.set_task_next(next);
                } else {
                    self.threads = next;
                }
                thread.set_task_next(None);
                return;
            }
            previous = Some(thread);
            cursor = next;
        }
        panic!("missing task thread");
    }
}

fn reclaim(mut cleanup: Option<HeapBox<TaskResources>>) {
    while let Some(mut resources) = cleanup {
        cleanup = resources.reclaim_next.take();
        let task = resources.task.clone();
        let TaskState::Dying(status) = task.state() else {
            unreachable!("invalid task cleanup state");
        };
        crate::device::release_space(&resources.space);
        if memory::try_manager().is_some_and(|manager| {
            manager
                .active_root()
                .is_some_and(|root| root == resources.space.root())
        }) {
            let switched = thread::current()
                .and_then(|current| current.task())
                .filter(|own| !own.same(&task) && own.is_live())
                .and_then(|own| own.activate().ok())
                .is_some();
            if !switched {
                let _ = memory::manager().kernel_address_space().activate();
            }
        }
        task.0
            .space_root
            .store(INACTIVE_SPACE_ROOT, Ordering::Release);
        *task.0.fast_windows.lock() = [const { None }; FAST_MAX_WINDOWS];
        drop(resources);
        thread::finish_task_exit(&task, status);
    }
}
