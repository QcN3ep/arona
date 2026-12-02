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
    memory::{self, HeapArc, MemoryBuffer, MemoryError},
    task::Task,
    thread::{Handoff, Thread, ThreadError, WaitOutcome, WaiterQueue, Waker, prepare_wait},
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
    observers: Observers,
    waiters: WaiterQueue<Option<TrapEntry>>,
    owner: Task,
    bindings: Vec<Task>,
    queue: VecDeque<TrapEntry>,
    delivered: Vec<DeliveredSlot>,
    free_slot: Option<usize>,
    delivering: usize,
    buffer: Option<(u64, MemoryBuffer)>,
}

pub(crate) enum Completion {
    Waiting(Waker),
    Interrupted,
}

struct DeliveredSlot {
    generation: u32,
    next: Option<usize>,
    entry: Option<TrapEntry>,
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
    encoded: [u8; TrapFrame::SIZE],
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
                    observers: Observers::new(),
                    waiters: WaiterQueue::new(),
                    owner,
                    bindings: Vec::new(),
                    queue: VecDeque::new(),
                    delivered: Vec::new(),
                    free_slot: None,
                    delivering: 0,
                    buffer: None,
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
    pub(crate) fn bind_buffer(
        &self,
        caller: &Task,
        buffer: Option<MemoryBuffer>,
    ) -> Result<(), ForwardError> {
        let _interrupts = InterruptGuard::new();
        let thread = crate::thread::current()
            .ok_or(ForwardError::InvalidState)?
            .id();
        let mut state = self.0.lock();
        if !state.owner.same(caller)
            || state
                .buffer
                .as_ref()
                .is_some_and(|(owner, _)| *owner != thread)
        {
            return Err(ForwardError::InvalidState);
        }
        if buffer.is_some() && (state.closed || state.buffer.is_some()) {
            return Err(ForwardError::InvalidState);
        }
        state.buffer = buffer.map(|buffer| (thread, buffer));
        Ok(())
    }

    pub(crate) fn bound_output(&self, bytes: Option<&[u8]>) -> Result<(), ForwardError> {
        let thread = crate::thread::current()
            .ok_or(ForwardError::InvalidState)?
            .id();
        let state = self.0.lock();
        let (owner, buffer) = state.buffer.as_ref().ok_or(ForwardError::InvalidState)?;
        if *owner != thread || state.closed {
            return Err(ForwardError::InvalidState);
        }
        if let Some(bytes) = bytes {
            buffer.write(0, bytes)?;
        }
        Ok(())
    }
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
        let mut index = 0;
        while index < state.queue.len() {
            if state.queue[index].thread.is_none() {
                let entry = state.queue.remove(index).unwrap();
                state.release_token(entry.token);
            } else {
                index += 1;
            }
        }
        for slot in &mut state.delivered {
            if let Some(entry) = slot.entry.as_mut()
                && entry.matches_thread(thread)
            {
                // Keep the delivered token cancellable after its thread has stopped.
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
    ) -> Result<Option<Handoff>, ForwardError> {
        let _interrupts = InterruptGuard::new();
        info.active_groups = thread.active_register_groups()?;
        let (queued, notify) = {
            let mut state = self.0.lock();
            if state.closed {
                return Err(ForwardError::Closed);
            }
            let queue_needed = state
                .delivering
                .checked_add(1)
                .ok_or(MemoryError::NoMemory)?;
            state
                .queue
                .try_reserve(queue_needed)
                .map_err(|_| MemoryError::NoMemory)?;
            let token = state.reserve_token()?;
            let entry = TrapEntry {
                thread: Some(thread),
                generation,
                token,
                info,
                completion: Some(completion),
            };
            let deferred = matches!(entry.completion, Some(Completion::Waiting(_)));
            let handoff = if state.queue.is_empty() {
                state.waiters.handoff_deferred(entry)
            } else {
                Err(entry)
            };
            match handoff {
                Ok(waker) => {
                    state.delivering += 1;
                    if deferred {
                        (false, Some(Handoff::Waiting(waker)))
                    } else {
                        waker.wake();
                        (false, None)
                    }
                }
                Err(entry) => {
                    state.queue.push_back(entry);
                    (true, None)
                }
            }
        };
        if queued {
            self.wake_one();
            self.notify_observers();
        }
        Ok(notify)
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
            let mut encoded = [0; TrapFrame::SIZE];
            if let Some(()) = entry.read_encoded_frame(&mut encoded) {
                let frame = TrapFrame::decode(&encoded).unwrap();
                let more = !self.0.lock().queue.is_empty();
                if more {
                    self.wake_one();
                }
                return Ok(TrapDelivery {
                    port: self.clone(),
                    entry: Some(entry),
                    frame,
                    encoded,
                });
            }
            {
                let mut state = self.0.lock();
                state.delivering -= 1;
                state.release_token(entry.token);
            }
            drop(entry);
        }
    }

    pub(crate) fn receive(&self, mode: WaitMode) -> Result<TrapDelivery, ForwardError> {
        self.receive_notifying(mode, None)
    }

    pub(crate) fn receive_notifying(
        &self,
        mode: WaitMode,
        mut notify: Option<Handoff>,
    ) -> Result<TrapDelivery, ForwardError> {
        let result = self.receive_inner(mode, &mut notify);
        if let Some(waker) = notify {
            waker.wake();
        }
        result
    }

    fn receive_inner(
        &self,
        mode: WaitMode,
        notify: &mut Option<Handoff>,
    ) -> Result<TrapDelivery, ForwardError> {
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
            match wait.block_notifying(mode.deadline(), notify.take())? {
                WaitOutcome::Notified => guard.notified = true,
                WaitOutcome::TimedOut => return Err(ForwardError::TimedOut),
            }
            let _interrupts = InterruptGuard::new();
            let mut encoded = [0; TrapFrame::SIZE];
            let entry = self.0.lock().waiters.remove(id).flatten();
            if let Some(entry) = entry {
                if let Some(()) = entry.read_encoded_frame(&mut encoded) {
                    let frame = TrapFrame::decode(&encoded).unwrap();
                    return Ok(TrapDelivery {
                        port: self.clone(),
                        entry: Some(entry),
                        frame,
                        encoded,
                    });
                }
                let mut state = self.0.lock();
                state.delivering -= 1;
                state.release_token(entry.token);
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
        self.resume_for_receive(token, groups).map(|notify| {
            if let Some(waker) = notify {
                waker.wake();
            }
        })
    }

    pub(crate) fn resume_for_receive(
        &self,
        token: u64,
        groups: &[RegisterWrite<'_>],
    ) -> Result<Option<Handoff>, ForwardError> {
        self.complete(token, |entry| {
            entry
                .thread
                .as_ref()
                .ok_or(ForwardError::InvalidState)?
                .resume_trap(entry.generation, groups)
        })
    }

    pub fn reply(&self, token: u64, value: u64) -> Result<(), ForwardError> {
        self.reply_for_receive(token, value).map(|notify| {
            if let Some(waker) = notify {
                waker.wake();
            }
        })
    }

    pub(crate) fn reply_for_receive(
        &self,
        token: u64,
        value: u64,
    ) -> Result<Option<Handoff>, ForwardError> {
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
    ) -> Result<Option<Handoff>, ForwardError> {
        let _interrupts = InterruptGuard::new();
        let (thread, completion) = {
            let mut state = self.0.lock();
            if state.closed {
                return Err(ForwardError::Closed);
            }
            let index = state.token_index(token)?;
            apply(
                state.delivered[index]
                    .entry
                    .as_ref()
                    .ok_or(ForwardError::InvalidState)?,
            )?;
            let mut entry = state.delivered[index]
                .entry
                .take()
                .ok_or(ForwardError::InvalidState)?;
            state.release_token(token);
            let thread = entry.thread.take().unwrap();
            let completion = entry.completion.take().unwrap();
            (thread, completion)
        };
        match completion {
            Completion::Waiting(waker) => Ok(Some(Handoff::Waiting(waker))),
            Completion::Interrupted => Ok(Some(Handoff::Interrupted(thread))),
        }
    }

    pub fn cancel(&self, token: u64) -> Result<(), ForwardError> {
        let _interrupts = InterruptGuard::new();
        let entry = {
            let mut state = self.0.lock();
            if state.closed {
                return Err(ForwardError::Closed);
            }
            let index = state.token_index(token)?;
            let entry = state.delivered[index]
                .entry
                .take()
                .ok_or(ForwardError::InvalidState)?;
            state.release_token(token);
            entry
        };
        drop(entry);
        Ok(())
    }

    fn lookup_delivered(&self, token: u64) -> Result<(Thread, u64), ForwardError> {
        let state = self.0.lock();
        if state.closed {
            return Err(ForwardError::Closed);
        }
        let index = state.token_index(token)?;
        let entry = state.delivered[index]
            .entry
            .as_ref()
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
            state.buffer = None;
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
    fn token_index(&self, token: u64) -> Result<usize, ForwardError> {
        let index = (token as u32)
            .checked_sub(1)
            .ok_or(ForwardError::InvalidState)? as usize;
        let slot = self
            .delivered
            .get(index)
            .ok_or(ForwardError::InvalidState)?;
        if u64::from(slot.generation) != token >> 32 {
            return Err(ForwardError::InvalidState);
        }
        Ok(index)
    }

    fn reserve_token(&mut self) -> Result<u64, ForwardError> {
        while let Some(index) = self.free_slot {
            let slot = &mut self.delivered[index];
            self.free_slot = slot.next.take();
            if let Some(generation) = slot.generation.checked_add(1) {
                slot.generation = generation;
                return Ok((u64::from(generation) << 32) | (index as u64 + 1));
            }
        }
        let index = u32::try_from(self.delivered.len())
            .ok()
            .filter(|index| *index != u32::MAX)
            .ok_or(MemoryError::NoMemory)?;
        self.delivered
            .try_reserve(1)
            .map_err(|_| MemoryError::NoMemory)?;
        self.delivered.push(DeliveredSlot {
            generation: 1,
            next: None,
            entry: None,
        });
        Ok((1u64 << 32) | (u64::from(index) + 1))
    }

    fn release_token(&mut self, token: u64) {
        let index = self.token_index(token).expect("invalid pending trap slot");
        self.delivered[index].next = self.free_slot;
        self.free_slot = Some(index);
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
            } else if !state.closed
                && let Some(entry) = &entry
            {
                state.release_token(entry.token);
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

    pub fn encoded_bytes(&self) -> &[u8; TrapFrame::SIZE] {
        &self.encoded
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
            let index = state
                .token_index(token)
                .expect("missing trap delivery slot");
            state.delivered[index].entry = Some(entry);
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
                if !state.closed {
                    state.release_token(entry.token);
                }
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

    fn read_encoded_frame(&self, bytes: &mut [u8; abi::trap::TrapFrame::SIZE]) -> Option<()> {
        self.completion.as_ref()?;
        let thread = self.thread.as_ref()?;
        bytes[..8].copy_from_slice(&self.token.to_le_bytes());
        bytes[8..8 + abi::trap::TrapInfo::SIZE].copy_from_slice(&self.info.encode());
        thread
            .trap_registers(
                self.generation,
                abi::register::GENERAL,
                &mut bytes[8 + abi::trap::TrapInfo::SIZE..],
            )
            .ok()?;
        Some(())
    }

    #[allow(dead_code)]
    fn read_frame(&self) -> Option<TrapFrame> {
        let mut bytes = [0; abi::trap::TrapFrame::SIZE];
        self.read_encoded_frame(&mut bytes)?;
        abi::trap::TrapFrame::decode(&bytes)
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
