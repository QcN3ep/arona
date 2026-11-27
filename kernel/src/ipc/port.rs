// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Persistent keyed event aggregation ports for multi-object event loops.

use alloc::{collections::VecDeque, vec::Vec};
use core::{
    ops::Deref,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use spin::Mutex;

use super::wait::{Observer, Observers, READABLE, Source, WaitMode, notify_observers, source};
use crate::{
    hardware::{self, cpu::InterruptGuard},
    memory::{self, HeapArc, MemoryError},
    task::{Handle, HandleError, ObjectReference, Rights, Task, TaskError},
    thread::{self, ThreadError, WaitOutcome, WaiterQueue, prepare_wait, wake_one_waiter},
};
pub use abi::ipc::{PORT_ONCE, PortPacket};

pub(crate) const MAX_PORT_PACKETS: usize = 4096;

static PORTS: AtomicUsize = AtomicUsize::new(0);

pub fn active_ports() -> usize {
    PORTS.load(Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PortError {
    InvalidArgument,
    InvalidState,
    Closed,
    WouldBlock,
    TimedOut,
    Handle(HandleError),
    Memory(MemoryError),
    Thread(ThreadError),
}

/// # Safety
///
/// Operations and drop must retain the kernel mappings required by the memory manager.
pub struct Port {
    reference: PortReference,
}

/// Keeps the port storage alive; not counted as an open capability reference.
///
/// # Safety
///
/// Operations and drop must retain the kernel mappings required by the memory manager.
#[derive(Clone)]
pub struct PortReference(HeapArc<Mutex<PortState>>);

#[derive(Clone)]
pub(crate) struct PortSubscription(HeapArc<SubscriptionInner>);

struct SubscriptionInner {
    port: PortReference,
    key: u64,
    source: Source,
    condition_mask: u64,
    once: bool,
    active: AtomicBool,
}

struct PortState {
    credits: usize,
    closed: bool,
    // Cardinality of (keys in bindings) union (keys in queue), bounded by MAX_PORT_PACKETS.
    reserved_keys: usize,
    observers: Observers,
    waiters: WaiterQueue,
    bindings: Vec<PortSubscription>,
    detached: Vec<PortSubscription>,
    queue: VecDeque<PortPacket>,
}

struct WaiterGuard<'a> {
    port: &'a PortReference,
    id: u64,
    notified: bool,
}

impl Port {
    pub fn new() -> Result<Self, PortError> {
        let _interrupts = InterruptGuard::new();
        PORTS.fetch_add(1, Ordering::Relaxed);
        let state = memory::manager().allocate_arc(Mutex::new(PortState {
            credits: 1,
            closed: false,
            reserved_keys: 0,
            observers: Observers::new(),
            waiters: WaiterQueue::new(),
            bindings: Vec::new(),
            detached: Vec::new(),
            queue: VecDeque::new(),
        }))?;
        Ok(Self {
            reference: PortReference(state),
        })
    }

    pub fn reference(&self) -> PortReference {
        self.reference.clone()
    }
}

impl Clone for Port {
    fn clone(&self) -> Self {
        let _interrupts = InterruptGuard::new();
        self.reference.0.lock().credits += 1;
        Self {
            reference: self.reference(),
        }
    }
}

impl Deref for Port {
    type Target = PortReference;

    fn deref(&self) -> &Self::Target {
        &self.reference
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        let _interrupts = InterruptGuard::new();
        let close = {
            let mut state = self.reference.0.lock();
            state.credits -= 1;
            state.credits == 0
        };
        if close {
            self.reference.close();
        }
    }
}

impl Drop for PortState {
    fn drop(&mut self) {
        PORTS.fetch_sub(1, Ordering::Relaxed);
    }
}

impl PortReference {
    pub fn bind(
        &self,
        task: &Task,
        handle: Handle,
        key: u64,
        conditions: u64,
        options: u64,
    ) -> Result<(), PortError> {
        if key == 0 || conditions == 0 || options & !PORT_ONCE != 0 {
            return Err(PortError::InvalidArgument);
        }
        self.drain_detached();
        let object = if handle == Handle::CURRENT_THREAD {
            ObjectReference::Thread(thread::current().ok_or(ThreadError::InvalidState)?)
        } else {
            task.with_handles(|handles| handles.get_any(handle, Rights::WAIT))??
        };
        if matches!(object, ObjectReference::Port(_)) {
            return Err(PortError::InvalidArgument);
        }
        let target = source(object, conditions).map_err(|_| PortError::InvalidArgument)?;
        let subscription = PortSubscription(memory::manager().allocate_arc(SubscriptionInner {
            port: self.clone(),
            key,
            source: target.clone(),
            condition_mask: conditions,
            once: options & PORT_ONCE != 0,
            active: AtomicBool::new(false),
        })?);
        let replaced = {
            let _interrupts = InterruptGuard::new();
            target
                .readiness(conditions)
                .map_err(|_| PortError::Closed)?;
            target.register(Observer::Port(subscription.clone()))?;
            match self.install_binding(&subscription) {
                Ok(replaced) => replaced,
                Err(error) => {
                    subscription.deactivate_and_unregister();
                    return Err(error);
                }
            }
        };
        if let Some(previous) = replaced {
            previous.unregister_source();
        }
        subscription.notify();
        self.drain_detached();
        Ok(())
    }

    fn install_binding(
        &self,
        subscription: &PortSubscription,
    ) -> Result<Option<PortSubscription>, PortError> {
        let mut state = self.0.lock();
        if state.closed {
            return Err(PortError::Closed);
        }
        let key = subscription.0.key;
        let existing = state.bindings.iter().position(|entry| entry.0.key == key);
        let in_queue = state.queue.iter().any(|packet| packet.key == key);
        let next_reserved = state.reserved_keys + usize::from(existing.is_none() && !in_queue);
        if next_reserved > MAX_PORT_PACKETS {
            return Err(PortError::Memory(MemoryError::NoMemory));
        }
        if existing.is_none() {
            state
                .bindings
                .try_reserve(1)
                .map_err(|_| MemoryError::NoMemory)?;
        }
        let next_bindings = state.bindings.len() + usize::from(existing.is_none());
        let queue_needed = next_reserved - state.queue.len();
        state
            .detached
            .try_reserve(next_bindings)
            .map_err(|_| MemoryError::NoMemory)?;
        state
            .queue
            .try_reserve(queue_needed)
            .map_err(|_| MemoryError::NoMemory)?;
        let previous = existing.map(|index| {
            let removed = state.bindings.swap_remove(index);
            removed.0.active.store(false, Ordering::Release);
            removed
        });
        state.reserved_keys = next_reserved;
        subscription.0.active.store(true, Ordering::Release);
        state.bindings.push(subscription.clone());
        Ok(previous)
    }

    pub fn unbind(&self, key: u64) -> Result<(), PortError> {
        if key == 0 {
            return Err(PortError::InvalidArgument);
        }
        let (removed, detached, had_packet) = {
            let _interrupts = InterruptGuard::new();
            let mut state = self.0.lock();
            if state.closed {
                return Err(PortError::Closed);
            }
            let removed = state
                .bindings
                .iter()
                .position(|entry| entry.0.key == key)
                .map(|index| {
                    let entry = state.bindings.swap_remove(index);
                    entry.0.active.store(false, Ordering::Release);
                    entry
                });
            let before = state.queue.len();
            state.queue.retain(|packet| packet.key != key);
            let had_packet = state.queue.len() != before;
            if removed.is_some() || had_packet {
                state.reserved_keys -= 1;
            }
            let detached = core::mem::take(&mut state.detached);
            (removed, detached, had_packet)
        };
        for entry in detached {
            entry.unregister_source();
        }
        if let Some(entry) = removed {
            entry.unregister_source();
            return Ok(());
        }
        if had_packet {
            Ok(())
        } else {
            Err(PortError::InvalidState)
        }
    }

    pub fn queue(&self, key: u64, signals: u64) -> Result<(), PortError> {
        if key == 0 || signals == 0 {
            return Err(PortError::InvalidArgument);
        }
        {
            let _interrupts = InterruptGuard::new();
            let mut state = self.0.lock();
            if state.closed {
                return Err(PortError::Closed);
            }
            state.push_packet(key, signals, true)?;
        }
        self.wake_one();
        self.notify_observers();
        Ok(())
    }

    pub fn try_wait(&self, output: &mut [PortPacket]) -> Result<usize, PortError> {
        self.wait_with(output, WaitMode::NonBlocking)
    }

    pub fn wait(&self, output: &mut [PortPacket]) -> Result<usize, PortError> {
        self.wait_with(output, WaitMode::Blocking)
    }

    pub fn wait_until(
        &self,
        output: &mut [PortPacket],
        deadline_ns: u64,
    ) -> Result<usize, PortError> {
        self.wait_with(output, WaitMode::Deadline(deadline_ns))
    }

    pub(crate) fn wait_with(
        &self,
        output: &mut [PortPacket],
        mode: WaitMode,
    ) -> Result<usize, PortError> {
        self.wait_deliver(output.len(), mode, |first, second| {
            output[..first.len()].copy_from_slice(first);
            output[first.len()..first.len() + second.len()].copy_from_slice(second);
            Ok(())
        })
    }

    pub(crate) fn wait_deliver(
        &self,
        capacity: usize,
        mode: WaitMode,
        mut deliver: impl FnMut(&[PortPacket], &[PortPacket]) -> Result<(), PortError>,
    ) -> Result<usize, PortError> {
        if capacity == 0 {
            return Err(PortError::InvalidArgument);
        }
        self.drain_detached();
        loop {
            if let Some(count) = self.try_dequeue(capacity, &mut deliver)? {
                self.drain_detached();
                return Ok(count);
            }
            match mode {
                WaitMode::NonBlocking => return Err(PortError::WouldBlock),
                WaitMode::Deadline(deadline)
                    if hardware::timer().now_ns().map_err(ThreadError::from)? >= deadline =>
                {
                    return Err(PortError::TimedOut);
                }
                _ => {}
            }
            let wait = prepare_wait()?;
            let id = {
                let _interrupts = InterruptGuard::new();
                let mut state = self.0.lock();
                if state.closed {
                    return Err(PortError::Closed);
                }
                if !state.queue.is_empty() {
                    continue;
                }
                state.waiters.insert(wait.waker())?
            };
            let mut guard = WaiterGuard {
                port: self,
                id,
                notified: false,
            };
            match wait.block(mode.deadline())? {
                WaitOutcome::Notified => guard.notified = true,
                WaitOutcome::TimedOut => return Err(PortError::TimedOut),
            }
        }
    }

    fn try_dequeue(
        &self,
        capacity: usize,
        deliver: &mut impl FnMut(&[PortPacket], &[PortPacket]) -> Result<(), PortError>,
    ) -> Result<Option<usize>, PortError> {
        let _interrupts = InterruptGuard::new();
        let (count, more) = {
            let mut state = self.0.lock();
            if state.queue.is_empty() {
                if state.closed {
                    return Err(PortError::Closed);
                }
                return Ok(None);
            }
            let count = capacity.min(state.queue.len());
            let (first, second) = state.queue.as_slices();
            let first = &first[..first.len().min(count)];
            deliver(first, &second[..count - first.len()])?;
            for _ in 0..count {
                let packet = state.queue.pop_front().unwrap();
                if !state.has_binding(packet.key) {
                    state.reserved_keys -= 1;
                }
            }
            (count, !state.queue.is_empty())
        };
        if more {
            self.wake_one();
        }
        Ok(Some(count))
    }

    pub(crate) fn readiness(&self) -> Result<u64, PortError> {
        let _interrupts = InterruptGuard::new();
        let state = self.0.lock();
        if state.closed {
            return Err(PortError::Closed);
        }
        Ok(if state.queue.is_empty() { 0 } else { READABLE })
    }

    pub(crate) fn register_observer(&self, observer: Observer) -> Result<(), MemoryError> {
        self.0.lock().observers.insert(observer)
    }

    pub(crate) fn unregister_observer(&self, observer: &Observer) {
        self.0.lock().observers.remove(observer);
    }

    pub(crate) fn identity(&self) -> usize {
        self.0.as_ptr().addr()
    }

    fn notify_observers(&self) {
        notify_observers(|index| self.0.lock().observers.get(index));
    }

    fn wake_one(&self) {
        wake_one_waiter(|| self.0.lock().waiters.pop_any());
    }

    fn drain_detached(&self) {
        let detached = {
            let _interrupts = InterruptGuard::new();
            core::mem::take(&mut self.0.lock().detached)
        };
        for subscription in detached {
            subscription.unregister_source();
        }
    }

    fn close(&self) {
        let (bindings, detached, mut waiters) = {
            let _interrupts = InterruptGuard::new();
            let mut state = self.0.lock();
            if state.closed {
                return;
            }
            state.closed = true;
            state.reserved_keys = 0;
            state.queue.clear();
            for entry in &state.bindings {
                entry.0.active.store(false, Ordering::Release);
            }
            (
                core::mem::take(&mut state.bindings),
                core::mem::take(&mut state.detached),
                state.waiters.take_all(),
            )
        };
        for entry in bindings.into_iter().chain(detached) {
            entry.unregister_source();
        }
        waiters.wake_all();
        self.notify_observers();
        self.0.lock().observers.clear();
    }
}

impl PortState {
    fn has_binding(&self, key: u64) -> bool {
        self.bindings.iter().any(|entry| entry.0.key == key)
    }

    fn has_packet(&self, key: u64) -> bool {
        self.queue.iter().any(|packet| packet.key == key)
    }

    fn push_packet(&mut self, key: u64, signals: u64, from_user: bool) -> Result<(), PortError> {
        if let Some(existing) = self.queue.iter_mut().find(|packet| packet.key == key) {
            existing.signals |= signals;
            return Ok(());
        }
        if from_user && !self.has_binding(key) {
            if self.reserved_keys >= MAX_PORT_PACKETS {
                return Err(PortError::Memory(MemoryError::NoMemory));
            }
            let next_reserved = self.reserved_keys + 1;
            let queue_needed = next_reserved - self.queue.len();
            self.queue
                .try_reserve(queue_needed)
                .map_err(|_| MemoryError::NoMemory)?;
            self.reserved_keys = next_reserved;
        }
        self.queue.push_back(PortPacket { key, signals });
        Ok(())
    }
}

impl PortSubscription {
    pub(crate) fn same(&self, other: &Self) -> bool {
        HeapArc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn notify(&self) {
        let _interrupts = InterruptGuard::new();
        if !self.0.active.load(Ordering::Acquire) {
            return;
        }
        let signals = match &self.0.source {
            Source::Event(event) => match event.consume(self.0.condition_mask) {
                Ok(0) => return,
                Ok(signals) => signals,
                Err(_) => {
                    self.retire_from_port();
                    return;
                }
            },
            source => match source.readiness(self.0.condition_mask) {
                Ok(0) => return,
                Ok(signals) => signals,
                Err(_) => {
                    self.retire_from_port();
                    return;
                }
            },
        };
        let queued = {
            let mut state = self.0.port.0.lock();
            if state.closed || !self.0.active.load(Ordering::Acquire) {
                false
            } else {
                if self.0.once {
                    self.0.active.store(false, Ordering::Release);
                    if let Some(index) = state.bindings.iter().position(|entry| entry.same(self)) {
                        let removed = state.bindings.swap_remove(index);
                        state.detached.push(removed);
                    }
                }
                state.push_packet(self.0.key, signals, false).is_ok()
            }
        };
        if queued {
            self.0.port.wake_one();
            self.0.port.notify_observers();
        }
    }

    fn retire_from_port(&self) {
        let mut state = self.0.port.0.lock();
        if self.0.active.swap(false, Ordering::AcqRel)
            && let Some(index) = state.bindings.iter().position(|entry| entry.same(self))
        {
            let removed = state.bindings.swap_remove(index);
            if !state.has_packet(self.0.key) {
                state.reserved_keys -= 1;
            }
            state.detached.push(removed);
        }
    }

    fn deactivate_and_unregister(&self) {
        self.0.active.store(false, Ordering::Release);
        self.unregister_source();
    }

    fn unregister_source(&self) {
        let _interrupts = InterruptGuard::new();
        self.0.source.unregister(&Observer::Port(self.clone()));
    }
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        let _interrupts = InterruptGuard::new();
        let wake_next = {
            let mut state = self.port.0.lock();
            state.waiters.remove(self.id);
            !self.notified && !state.closed && !state.queue.is_empty()
        };
        if wake_next {
            self.port.wake_one();
        }
    }
}

impl From<HandleError> for PortError {
    fn from(error: HandleError) -> Self {
        Self::Handle(error)
    }
}
impl From<MemoryError> for PortError {
    fn from(error: MemoryError) -> Self {
        Self::Memory(error)
    }
}
impl From<ThreadError> for PortError {
    fn from(error: ThreadError) -> Self {
        Self::Thread(error)
    }
}
impl From<TaskError> for PortError {
    fn from(error: TaskError) -> Self {
        match error {
            TaskError::InvalidState => Self::Closed,
            TaskError::Handle(error) => Self::Handle(error),
            TaskError::Memory(error) => Self::Memory(error),
            TaskError::Thread(error) => Self::Thread(error),
            _ => Self::InvalidState,
        }
    }
}
