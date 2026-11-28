// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Forwarded user trap queueing, token-addressed register access, and direct resumption.

use alloc::{collections::VecDeque, vec::Vec};
use core::ops::Deref;
use spin::Mutex;

use crate::{
    hardware::{
        self,
        cpu::InterruptGuard,
        execution::{ExecutionError, RegisterWrite},
    },
    ipc::wait::{Observer, Observers, READABLE, WaitMode, notify_observers},
    memory::{self, HeapArc, MemoryError},
    task::Task,
    thread::{Thread, ThreadError, WaitOutcome, WaiterQueue, Waker, prepare_wait},
};
use abi::trap::{TrapFrame, TrapInfo};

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

pub struct TrapPort {
    reference: TrapPortReference,
}

#[derive(Clone)]
pub struct TrapPortReference(HeapArc<Mutex<PortState>>);

struct PortState {
    credits: usize,
    closed: bool,
    next_token: u64,
    observers: Observers,
    waiters: WaiterQueue<Option<TrapEntry>>,
    owner: Task,
    bindings: Vec<Task>,
    queue: VecDeque<TrapEntry>,
    delivered: Vec<TrapEntry>,
    delivering: usize,
}

pub(crate) enum Completion {
    Waiting(Waker),
    Interrupted,
}

struct TrapEntry {
    thread: Option<Thread>,
    generation: u64,
    token: u64,
    info: TrapInfo,
    completion: Option<Completion>,
}

pub struct TrapDelivery {
    port: TrapPortReference,
    entry: Option<TrapEntry>,
    frame: TrapFrame,
}

struct WaiterGuard<'a> {
    port: &'a TrapPortReference,
    id: u64,
    notified: bool,
}

impl TrapPort {
    pub(crate) fn new(owner: Task) -> Result<Self, ForwardError> {
        Ok(Self {
            reference: TrapPortReference(memory::manager().allocate_arc(Mutex::new(
                PortState {
                    credits: 1,
                    closed: false,
                    next_token: 0,
                    observers: Observers::new(),
                    waiters: WaiterQueue::new(),
                    owner,
                    bindings: Vec::new(),
                    queue: VecDeque::new(),
                    delivered: Vec::new(),
                    delivering: 0,
                },
            ))?),
        })
    }

    pub fn reference(&self) -> TrapPortReference {
        self.reference.clone()
    }
}

impl Clone for TrapPort {
    fn clone(&self) -> Self {
        let _interrupts = InterruptGuard::new();
        self.reference.0.lock().credits += 1;
        Self {
            reference: self.reference(),
        }
    }
}

impl Deref for TrapPort {
    type Target = TrapPortReference;
    fn deref(&self) -> &Self::Target {
        &self.reference
    }
}

impl Drop for TrapPort {
    fn drop(&mut self) {
        let _interrupts = InterruptGuard::new();
        let mut state = self.reference.0.lock();
        state.credits -= 1;
        let close = state.credits == 0;
        drop(state);
        if close {
            self.reference.close();
        }
    }
}

impl TrapPortReference {
    pub(crate) fn same(&self, other: &Self) -> bool {
        HeapArc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn bind(&self, task: &Task) -> Result<(), ForwardError> {
        let _interrupts = InterruptGuard::new();
        let mut state = self.0.lock();
        if state.closed || state.owner.same(task) {
            return Err(ForwardError::InvalidState);
        }
        state
            .bindings
            .try_reserve(1)
            .map_err(|_| MemoryError::NoMemory)?;
        state.bindings.push(task.clone());
        Ok(())
    }

    pub(crate) fn readiness(&self) -> Result<u64, ForwardError> {
        let state = self.0.lock();
        if state.closed {
            return Err(ForwardError::Closed);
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
        self.0.lock().waiters.wake_one();
    }

    pub(crate) fn unbind(&self, task: &Task) {
        let _interrupts = InterruptGuard::new();
        self.0.lock().bindings.retain(|bound| !bound.same(task));
    }

    pub(crate) fn remove_thread(&self, thread: &Thread) {
        let _interrupts = InterruptGuard::new();
        let mut state = self.0.lock();
        for entry in &mut state.queue {
            if entry.matches_thread(thread) {
                entry.completion = None;
                entry.thread = None;
            }
        }
        state.queue.retain(|entry| entry.thread.is_some());
        for entry in &mut state.delivered {
            if entry.matches_thread(thread) {
                entry.completion = None;
                entry.thread = None;
            }
        }
    }

    pub(crate) fn publish(
        &self,
        thread: Thread,
        generation: u64,
        mut info: TrapInfo,
        completion: Completion,
    ) -> Result<(), ForwardError> {
        let _interrupts = InterruptGuard::new();
        info.active_groups = thread.active_register_groups()?;
        let queued = {
            let mut state = self.0.lock();
            if state.closed {
                return Err(ForwardError::Closed);
            }
            let token = state
                .next_token
                .checked_add(1)
                .ok_or(MemoryError::NoMemory)?;
            let queue_needed = state
                .delivering
                .checked_add(1)
                .ok_or(MemoryError::NoMemory)?;
            state
                .queue
                .try_reserve(queue_needed)
                .map_err(|_| MemoryError::NoMemory)?;
            let delivered_needed = state
                .queue
                .len()
                .checked_add(queue_needed)
                .ok_or(MemoryError::NoMemory)?;
            state.reclaim_dead_delivered(delivered_needed);
            state
                .delivered
                .try_reserve(delivered_needed)
                .map_err(|_| MemoryError::NoMemory)?;
            state.next_token = token;
            let entry = TrapEntry {
                thread: Some(thread),
                generation,
                token,
                info,
                completion: Some(completion),
            };
            let handoff = if state.queue.is_empty() {
                state.waiters.handoff(entry)
            } else {
                Err(entry)
            };
            match handoff {
                Ok(()) => {
                    state.delivering += 1;
                    false
                }
                Err(entry) => {
                    state.queue.push_back(entry);
                    true
                }
            }
        };
        if queued {
            self.wake_one();
            self.notify_observers();
        }
        Ok(())
    }

    pub fn try_receive(&self) -> Result<TrapDelivery, ForwardError> {
        let _interrupts = InterruptGuard::new();
        loop {
            let entry = {
                let mut state = self.0.lock();
                if state.closed {
                    return Err(ForwardError::Closed);
                }
                let entry = state.queue.pop_front().ok_or(ForwardError::WouldBlock)?;
                state.delivering += 1;
                entry
            };
            if let Some(frame) = entry.read_frame() {
                let more = !self.0.lock().queue.is_empty();
                if more {
                    self.wake_one();
                }
                return Ok(TrapDelivery {
                    port: self.clone(),
                    entry: Some(entry),
                    frame,
                });
            }
            self.0.lock().delivering -= 1;
            drop(entry);
        }
    }

    pub(crate) fn receive(&self, mode: WaitMode) -> Result<TrapDelivery, ForwardError> {
        loop {
            match self.try_receive() {
                Ok(delivery) => return Ok(delivery),
                Err(ForwardError::WouldBlock) => {}
                Err(error) => return Err(error),
            }
            match mode {
                WaitMode::NonBlocking => return Err(ForwardError::WouldBlock),
                WaitMode::Deadline(deadline)
                    if hardware::timer().now_ns().map_err(ThreadError::from)? >= deadline =>
                {
                    return Err(ForwardError::TimedOut);
                }
                _ => {}
            }
            let wait = prepare_wait()?;
            let id = {
                let _interrupts = InterruptGuard::new();
                let mut state = self.0.lock();
                if state.closed {
                    return Err(ForwardError::Closed);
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
                WaitOutcome::TimedOut => return Err(ForwardError::TimedOut),
            }
            let _interrupts = InterruptGuard::new();
            let entry = self.0.lock().waiters.remove(id).flatten();
            if let Some(entry) = entry {
                if let Some(frame) = entry.read_frame() {
                    return Ok(TrapDelivery {
                        port: self.clone(),
                        entry: Some(entry),
                        frame,
                    });
                }
                self.0.lock().delivering -= 1;
            }
        }
    }

    pub fn register_size(&self, token: u64, group: u64) -> Result<usize, ForwardError> {
        let _interrupts = InterruptGuard::new();
        let (thread, generation) = self.lookup_delivered(token)?;
        thread.trap_register_size(generation, group)
    }

    pub fn read_registers(
        &self,
        token: u64,
        group: u64,
        output: &mut [u8],
    ) -> Result<(), ForwardError> {
        let _interrupts = InterruptGuard::new();
        let (thread, generation) = self.lookup_delivered(token)?;
        thread.trap_registers(generation, group, output)
    }

    pub fn resume_registers(
        &self,
        token: u64,
        groups: &[RegisterWrite<'_>],
    ) -> Result<(), ForwardError> {
        self.complete(token, |entry| {
            entry
                .thread
                .as_ref()
                .ok_or(ForwardError::InvalidState)?
                .resume_trap(entry.generation, groups)
        })
    }

    pub fn reply(&self, token: u64, value: u64) -> Result<(), ForwardError> {
        self.complete(token, |entry| {
            if entry.info.kind != TrapInfo::SYSCALL {
                return Err(ForwardError::InvalidState);
            }
            entry
                .thread
                .as_ref()
                .ok_or(ForwardError::InvalidState)?
                .reply_trap(entry.generation, entry.info.successor as usize, value)
        })
    }

    fn complete(
        &self,
        token: u64,
        apply: impl FnOnce(&TrapEntry) -> Result<(), ForwardError>,
    ) -> Result<(), ForwardError> {
        let _interrupts = InterruptGuard::new();
        let (thread, completion) = {
            let mut state = self.0.lock();
            if state.closed {
                return Err(ForwardError::Closed);
            }
            let index = state
                .delivered
                .iter()
                .rposition(|entry| entry.token == token)
                .ok_or(ForwardError::InvalidState)?;
            apply(&state.delivered[index])?;
            let mut entry = state.delivered.swap_remove(index);
            let thread = entry.thread.take().unwrap();
            let completion = entry.completion.take().unwrap();
            (thread, completion)
        };
        match completion {
            Completion::Waiting(waker) => {
                waker.wake();
            }
            Completion::Interrupted => crate::thread::scheduler::resume_interrupted(&thread),
        }
        Ok(())
    }

    pub fn cancel(&self, token: u64) -> Result<(), ForwardError> {
        let _interrupts = InterruptGuard::new();
        let entry = {
            let mut state = self.0.lock();
            if state.closed {
                return Err(ForwardError::Closed);
            }
            let index = state
                .delivered
                .iter()
                .rposition(|entry| entry.token == token)
                .ok_or(ForwardError::InvalidState)?;
            state.delivered.swap_remove(index)
        };
        drop(entry);
        Ok(())
    }

    fn lookup_delivered(&self, token: u64) -> Result<(Thread, u64), ForwardError> {
        let state = self.0.lock();
        if state.closed {
            return Err(ForwardError::Closed);
        }
        let entry = state
            .delivered
            .iter()
            .rev()
            .find(|entry| entry.token == token)
            .ok_or(ForwardError::InvalidState)?;
        if entry.completion.is_none() {
            return Err(ForwardError::InvalidState);
        }
        Ok((
            entry.thread.clone().ok_or(ForwardError::InvalidState)?,
            entry.generation,
        ))
    }

    pub(crate) fn close(&self) {
        let _interrupts = InterruptGuard::new();
        let (owner, bindings, queue, delivered, mut waiters) = {
            let mut state = self.0.lock();
            if state.closed {
                return;
            }
            state.closed = true;
            state.delivering -= state.waiters.pending_deliveries();
            (
                state.owner.clone(),
                core::mem::take(&mut state.bindings),
                core::mem::take(&mut state.queue),
                core::mem::take(&mut state.delivered),
                state.waiters.take_all(),
            )
        };
        waiters.wake_all();
        self.notify_observers();
        owner.remove_trap_port(self);
        drop(queue);
        drop(delivered);
        for task in bindings {
            task.terminate(usize::MAX);
        }
    }
}

impl PortState {
    fn reclaim_dead_delivered(&mut self, needed: usize) {
        if self.delivered.capacity() - self.delivered.len() < needed {
            for entry in &mut self.delivered {
                if !entry.is_pending() {
                    entry.completion = None;
                    entry.thread = None;
                }
            }
            self.delivered.retain(|entry| entry.completion.is_some());
        }
    }
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        let _interrupts = InterruptGuard::new();
        let mut state = self.port.0.lock();
        let mut entry = state.waiters.remove(self.id).flatten();
        if entry.is_some() {
            state.delivering -= 1;
        }
        let wake_next = {
            let requeued = !state.closed && entry.as_ref().is_some_and(TrapEntry::is_pending);
            if requeued {
                state.queue.push_front(entry.take().unwrap());
            }
            (!self.notified || requeued) && !state.closed && !state.queue.is_empty()
        };
        drop(state);
        drop(entry);
        if wake_next {
            self.port.wake_one();
            self.port.notify_observers();
        }
    }
}

impl TrapDelivery {
    pub fn info(&self) -> TrapInfo {
        self.frame.info
    }

    pub fn frame(&self) -> &TrapFrame {
        &self.frame
    }

    pub fn commit(mut self) -> u64 {
        let _interrupts = InterruptGuard::new();
        let entry = self.entry.take().unwrap();
        let token = entry.token;
        let notify = {
            let mut state = self.port.0.lock();
            state.delivering -= 1;
            if state.closed {
                drop(state);
                drop(entry);
                return token;
            }
            state.delivered.push(entry);
            !state.queue.is_empty() && !state.observers.is_empty()
        };
        if notify {
            self.port.notify_observers();
        }
        token
    }
}

impl Drop for TrapDelivery {
    fn drop(&mut self) {
        let _interrupts = InterruptGuard::new();
        if let Some(entry) = self.entry.take() {
            let mut state = self.port.0.lock();
            state.delivering -= 1;
            if !state.closed && entry.is_pending() {
                state.queue.push_front(entry);
                drop(state);
                self.port.wake_one();
                self.port.notify_observers();
            } else {
                drop(state);
                drop(entry);
            }
        }
    }
}

impl TrapEntry {
    fn matches_thread(&self, target: &Thread) -> bool {
        self.thread
            .as_ref()
            .is_some_and(|thread| thread.same(target))
    }

    fn is_pending(&self) -> bool {
        self.completion.is_some()
            && self
                .thread
                .as_ref()
                .is_some_and(|thread| thread.has_trap(self.generation))
    }

    fn read_frame(&self) -> Option<TrapFrame> {
        self.completion.as_ref()?;
        let thread = self.thread.as_ref()?;
        let mut bytes = [0; abi::register::General::SIZE];
        thread
            .trap_registers(self.generation, abi::register::GENERAL, &mut bytes)
            .ok()?;
        Some(TrapFrame {
            token: self.token,
            info: self.info,
            general: abi::register::General::decode(&bytes),
        })
    }
}

impl Drop for TrapEntry {
    fn drop(&mut self) {
        let _interrupts = InterruptGuard::new();
        if self.completion.take().is_some()
            && let Some(thread) = self.thread.take()
        {
            thread.cancel_trap(self.generation);
        }
    }
}
