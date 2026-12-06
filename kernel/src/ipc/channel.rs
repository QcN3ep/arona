// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use core::{
    ops::Deref,
    sync::atomic::{AtomicUsize, Ordering},
};

use alloc::{collections::VecDeque, vec::Vec};
use arrayvec::ArrayVec;
use spin::Mutex;

use crate::{
    hardware::{self, cpu::InterruptGuard},
    memory::{self, HeapArc, MemoryError},
    task::{Handle, HandleEntry, Object},
    thread::{self, ThreadError, Wait, WaitOutcome, Waker},
};

use super::wait::{Observer, Observers, WaitMode, notify_observers};

const CAPACITY: usize = 32;
pub(crate) use abi::ipc::MESSAGE_HANDLES;
use abi::ipc::MESSAGE_WORDS;
type MessageHandles = ArrayVec<HandleEntry, MESSAGE_HANDLES>;

static CLEANUP: Mutex<ChannelCleanup> = Mutex::new(ChannelCleanup {
    first: None,
    active: false,
});
static CHANNEL_STATES: AtomicUsize = AtomicUsize::new(0);
static QUEUED_MESSAGES: AtomicUsize = AtomicUsize::new(0);

pub fn active_channels() -> usize {
    CHANNEL_STATES.load(Ordering::Relaxed)
}

pub fn queued_messages() -> usize {
    QUEUED_MESSAGES.load(Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Message {
    pub tag: u64,
    words: [u64; MESSAGE_WORDS],
    word_count: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReceivedMessage {
    pub message: Message,
    handles: ArrayVec<Handle, MESSAGE_HANDLES>,
    has_reply: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChannelError {
    InvalidMessage,
    BufferTooSmall(usize),
    CyclicTransfer,
    Closed,
    WouldBlock,
    PeerClosed,
    EndOfStream,
    TimedOut,
    InvalidState,
    ServerGone,
    Cancelled,
    Memory(MemoryError),
    Thread(ThreadError),
}

/// # Safety
///
/// Operations and drop must retain the kernel mappings required by the memory manager.
pub struct Channel {
    reference: ChannelReference,
}

/// Keeps the endpoint storage alive; not counted as an open reference.
///
/// # Safety
///
/// Operations and drop must retain the kernel mappings required by the memory manager.
#[derive(Clone)]
pub struct ChannelReference {
    channel: HeapArc<Mutex<ChannelState>>,
    side: usize,
}

struct ChannelState {
    credits: [usize; 2],
    directions: [Direction; 2],
    observers: [Observers; 2],
    cleanup_next: Option<HeapArc<Mutex<Self>>>,
    queued_for_cleanup: bool,
}

struct ChannelCleanup {
    first: Option<HeapArc<Mutex<ChannelState>>>,
    active: bool,
}

struct QueuedMessage {
    message: Message,
    handles: MessageHandles,
    has_reply: bool,
}

struct Direction {
    messages: VecDeque<QueuedMessage>,
    senders: WaitQueue,
    receivers: WaitQueue,
}

struct WaitQueue {
    entries: Vec<WaitEntry>,
    first: Option<usize>,
    last: Option<usize>,
    free: Option<usize>,
}

struct WaitEntry {
    waker: Option<Waker>,
    previous: Option<usize>,
    next: Option<usize>,
    notified: bool,
}

#[derive(Clone, Copy)]
enum Condition {
    Readable,
    Writable,
}

struct Registration {
    channel: HeapArc<Mutex<ChannelState>>,
    direction: usize,
    condition: Condition,
    index: usize,
    retrying: bool,
}

impl Message {
    pub fn new(tag: u64, words: &[u64]) -> Result<Self, ChannelError> {
        if words.len() > MESSAGE_WORDS {
            return Err(ChannelError::InvalidMessage);
        }
        let mut message = Self {
            tag,
            words: [0; MESSAGE_WORDS],
            word_count: words.len(),
        };
        message.words[..words.len()].copy_from_slice(words);
        Ok(message)
    }

    pub fn words(&self) -> &[u64] {
        &self.words[..self.word_count]
    }
}

impl ReceivedMessage {
    pub(crate) fn new(
        message: Message,
        handles: ArrayVec<Handle, MESSAGE_HANDLES>,
        has_reply: bool,
    ) -> Self {
        Self {
            message,
            handles,
            has_reply,
        }
    }

    pub fn handles(&self) -> &[Handle] {
        &self.handles
    }

    pub fn has_reply(&self) -> bool {
        self.has_reply
    }
}

impl Channel {
    pub fn pair() -> Result<(Self, Self), ChannelError> {
        let _interrupts = InterruptGuard::new();
        // Construct the state and allocate the queue separately to reduce peak kernel stack usage.
        let channel = ChannelState::allocate()?;
        for direction in &mut channel.lock().directions {
            direction
                .messages
                .try_reserve_exact(CAPACITY)
                .map_err(|_| MemoryError::NoMemory)?;
        }
        Ok((
            Self {
                reference: ChannelReference {
                    channel: channel.clone(),
                    side: 0,
                },
            },
            Self {
                reference: ChannelReference { channel, side: 1 },
            },
        ))
    }

    pub fn reference(&self) -> ChannelReference {
        self.reference.clone()
    }
}

impl Clone for Channel {
    fn clone(&self) -> Self {
        let _interrupts = InterruptGuard::new();
        self.reference.channel.lock().credits[self.reference.side] += 1;
        Self {
            reference: self.reference(),
        }
    }
}

impl Deref for Channel {
    type Target = ChannelReference;

    fn deref(&self) -> &Self::Target {
        &self.reference
    }
}

impl ChannelReference {
    pub(crate) fn identity(&self) -> usize {
        self.channel.as_ptr().addr() | self.side
    }

    pub fn try_send(&self, message: Message) -> Result<(), ChannelError> {
        self.send_with(
            message,
            WaitMode::NonBlocking,
            false,
            || Ok(ArrayVec::new()),
        )
    }

    pub fn send(&self, message: Message) -> Result<(), ChannelError> {
        self.send_with(message, WaitMode::Blocking, false, || Ok(ArrayVec::new()))
    }

    pub fn send_until(&self, message: Message, deadline_ns: u64) -> Result<(), ChannelError> {
        self.send_with(message, WaitMode::Deadline(deadline_ns), false, || {
            Ok(ArrayVec::new())
        })
    }

    pub fn try_receive(&self) -> Result<Message, ChannelError> {
        self.receive_without_handles(WaitMode::NonBlocking)
    }

    pub fn receive(&self) -> Result<Message, ChannelError> {
        self.receive_without_handles(WaitMode::Blocking)
    }

    pub fn receive_until(&self, deadline_ns: u64) -> Result<Message, ChannelError> {
        self.receive_without_handles(WaitMode::Deadline(deadline_ns))
    }

    pub(crate) fn send_with<E: From<ChannelError>>(
        &self,
        message: Message,
        mode: WaitMode,
        has_reply: bool,
        transfer: impl FnMut() -> Result<MessageHandles, E>,
    ) -> Result<(), E> {
        if let Some(waker) = self.send_with_handoff(message, mode, has_reply, transfer)? {
            waker.wake();
        }
        Ok(())
    }

    pub(crate) fn send_with_handoff<E: From<ChannelError>>(
        &self,
        message: Message,
        mode: WaitMode,
        has_reply: bool,
        mut transfer: impl FnMut() -> Result<MessageHandles, E>,
    ) -> Result<Option<Waker>, E> {
        let mut pending_handles: Option<MessageHandles> = None;
        loop {
            let (wait, mut registration) = {
                let _interrupts = InterruptGuard::new();
                let mut state = self.channel.lock();
                if state.credits[self.side] == 0 {
                    return Err(ChannelError::Closed.into());
                }
                if state.credits[1 - self.side] == 0 {
                    return Err(ChannelError::PeerClosed.into());
                }
                if state.directions[self.side].messages.len() < CAPACITY {
                    let handles = if let Some(handles) = pending_handles.take() {
                        handles
                    } else {
                        // Handle transfer acquires the task resource, handle table, and Channel locks in order.
                        drop(state);
                        let handles = match transfer() {
                            Ok(handles) => handles,
                            Err(error) => {
                                self.channel.lock().directions[self.side].senders.wake_one();
                                return Err(error);
                            }
                        };
                        state = self.channel.lock();
                        if state.credits[self.side] == 0 {
                            return Err(ChannelError::Closed.into());
                        }
                        if state.credits[1 - self.side] == 0 {
                            return Err(ChannelError::PeerClosed.into());
                        }
                        handles
                    };
                    if state.directions[self.side].messages.len() < CAPACITY {
                        let direction = &mut state.directions[self.side];
                        direction.messages.push_back(QueuedMessage {
                            message,
                            handles,
                            has_reply,
                        });
                        QUEUED_MESSAGES.fetch_add(1, Ordering::Relaxed);
                        let handoff = direction.receivers.pop_one();
                        let observers = state.observer_mask();
                        drop(state);
                        self.notify_observers(observers);
                        return Ok(handoff);
                    }
                    pending_handles = Some(handles);
                }
                self.register(&mut state, self.side, Condition::Writable, mode)?
            };
            let result = mode.wait(wait);
            registration.retrying = result.is_ok();
            drop(registration);
            result?;
        }
    }

    fn receive_without_handles(&self, mode: WaitMode) -> Result<Message, ChannelError> {
        self.receive_with(mode, 0, |_, _, _| Ok(ArrayVec::new()))
            .map(|received| received.message)
    }

    pub(crate) fn receive_with<E: From<ChannelError>>(
        &self,
        mode: WaitMode,
        handle_capacity: usize,
        install: impl FnMut(
            &Message,
            bool,
            &mut MessageHandles,
        ) -> Result<ArrayVec<Handle, MESSAGE_HANDLES>, E>,
    ) -> Result<ReceivedMessage, E> {
        self.receive_with_handoff(mode, handle_capacity, None, install)
    }

    pub(crate) fn receive_with_handoff<E: From<ChannelError>>(
        &self,
        mode: WaitMode,
        handle_capacity: usize,
        handoff: Option<Waker>,
        mut install: impl FnMut(
            &Message,
            bool,
            &mut MessageHandles,
        ) -> Result<ArrayVec<Handle, MESSAGE_HANDLES>, E>,
    ) -> Result<ReceivedMessage, E> {
        let mut handoff = HandoffGuard(handoff);
        let incoming = 1 - self.side;
        loop {
            let (wait, mut registration) = {
                let _interrupts = InterruptGuard::new();
                let mut state = self.channel.lock();
                if state.credits[self.side] == 0 {
                    return Err(ChannelError::Closed.into());
                }
                let direction = &mut state.directions[incoming];
                if let Some(queued) = direction.messages.front() {
                    if queued.handles.len() > handle_capacity {
                        direction.receivers.wake_one();
                        return Err(ChannelError::BufferTooSmall(queued.handles.len()).into());
                    }
                    let mut queued = direction.messages.pop_front().unwrap();
                    drop(state);
                    let handles =
                        match install(&queued.message, queued.has_reply, &mut queued.handles) {
                            Ok(handles) => handles,
                            Err(error) => {
                                let mut state = self.channel.lock();
                                if state.credits[self.side] == 0 {
                                    drop(state);
                                    drop(queued);
                                    return Err(error);
                                }
                                let direction = &mut state.directions[incoming];
                                direction.messages.push_front(queued);
                                direction.receivers.wake_one();
                                return Err(error);
                            }
                        };
                    let message = queued.message;
                    let has_reply = queued.has_reply;
                    drop(queued);
                    let mut state = self.channel.lock();
                    state.directions[incoming].senders.wake_one();
                    let observers = state.observer_mask();
                    drop(state);
                    self.notify_observers(observers);
                    handoff.wake();
                    return Ok(ReceivedMessage::new(message, handles, has_reply));
                }
                if state.credits[incoming] == 0 {
                    return Err(ChannelError::EndOfStream.into());
                }
                self.register(&mut state, incoming, Condition::Readable, mode)?
            };
            let result = mode.wait_notifying(wait, handoff.take());
            registration.retrying = result.is_ok();
            drop(registration);
            result?;
        }
    }

    pub(crate) fn check_transfer(&self, objects: &[&Object]) -> Result<(), ChannelError> {
        let mut channels = Vec::<ChannelReference>::new();
        for object in objects {
            if let Object::Channel(channel) = object {
                self.visit(&mut channels, channel)?;
            }
        }
        let mut cursor = 0;
        while cursor < channels.len() {
            let channel = channels[cursor].channel.clone();
            let state = channel.lock();
            for direction in &state.directions {
                for message in &direction.messages {
                    for entry in &message.handles {
                        if let Object::Channel(channel) = &entry.object {
                            self.visit(&mut channels, channel)?;
                        }
                    }
                }
            }
            cursor += 1;
        }
        Ok(())
    }

    fn visit(
        &self,
        channels: &mut Vec<ChannelReference>,
        channel: &ChannelReference,
    ) -> Result<(), ChannelError> {
        if HeapArc::ptr_eq(&self.channel, &channel.channel) {
            return Err(ChannelError::CyclicTransfer);
        }
        if !channels
            .iter()
            .any(|visited| HeapArc::ptr_eq(&visited.channel, &channel.channel))
        {
            channels.try_reserve(1).map_err(|_| MemoryError::NoMemory)?;
            channels.push(channel.clone());
        }
        Ok(())
    }

    pub(crate) fn readiness(&self, conditions: u64) -> Result<u64, ChannelError> {
        let _interrupts = InterruptGuard::new();
        let state = self.channel.lock();
        if state.credits[self.side] == 0 {
            return Err(ChannelError::Closed);
        }
        let incoming = 1 - self.side;
        let direction = &state.directions[incoming];
        let mut ready = 0;
        if conditions & super::wait::READABLE != 0 && !direction.messages.is_empty() {
            ready |= super::wait::READABLE;
        }
        if conditions & super::wait::WRITABLE != 0
            && state.credits[incoming] != 0
            && state.directions[self.side].messages.len() < CAPACITY
        {
            ready |= super::wait::WRITABLE;
        }
        if conditions & super::wait::PEER_CLOSED != 0 && state.credits[incoming] == 0 {
            ready |= super::wait::PEER_CLOSED;
        }
        Ok(ready)
    }

    pub(crate) fn register_observer(&self, observer: Observer) -> Result<(), MemoryError> {
        self.channel.lock().observers[self.side].insert(observer)
    }

    pub(crate) fn unregister_observer(&self, observer: &Observer) {
        self.channel.lock().observers[self.side].remove(observer);
    }

    fn notify_observers(&self, mask: u8) {
        for side in 0..2 {
            if mask & (1 << side) != 0 {
                notify_observers(|index| self.channel.lock().observers[side].get(index));
            }
        }
    }

    fn register(
        &self,
        state: &mut ChannelState,
        direction: usize,
        condition: Condition,
        mode: WaitMode,
    ) -> Result<(Wait, Registration), ChannelError> {
        let wait = mode.prepare()?;
        let index = state.waiters(direction, condition).insert(wait.waker())?;
        Ok((
            wait,
            Registration {
                channel: self.channel.clone(),
                direction,
                condition,
                index,
                retrying: false,
            },
        ))
    }
}

impl ChannelState {
    fn allocate() -> Result<HeapArc<Mutex<Self>>, ChannelError> {
        CHANNEL_STATES.fetch_add(1, Ordering::Relaxed);
        let channel = memory::manager().allocate_arc(Mutex::new(Self {
            credits: [1; 2],
            directions: [Direction::new(), Direction::new()],
            observers: [Observers::new(), Observers::new()],
            cleanup_next: None,
            queued_for_cleanup: false,
        }))?;
        Ok(channel)
    }

    fn discard(channel: &HeapArc<Mutex<Self>>) {
        {
            let mut cleanup = CLEANUP.lock();
            let mut state = channel.lock();
            if !state.queued_for_cleanup {
                state.cleanup_next = cleanup.first.take();
                state.queued_for_cleanup = true;
                cleanup.first = Some(channel.clone());
            }
            if cleanup.active {
                return;
            }
            cleanup.active = true;
        }
        // Release endpoints in messages iteratively to avoid exhausting the kernel stack through the drop chain.
        loop {
            let channel = {
                let mut cleanup = CLEANUP.lock();
                let Some(channel) = cleanup.first.take() else {
                    cleanup.active = false;
                    return;
                };
                let mut state = channel.lock();
                cleanup.first = state.cleanup_next.take();
                state.queued_for_cleanup = false;
                drop(state);
                channel
            };
            loop {
                let entry = channel.lock().discard_entry();
                if entry.is_none() {
                    break;
                }
                drop(entry);
            }
        }
    }

    fn observer_mask(&self) -> u8 {
        u8::from(!self.observers[0].is_empty()) | (u8::from(!self.observers[1].is_empty()) << 1)
    }

    fn clear_observers(&mut self) {
        for observers in &mut self.observers {
            observers.clear();
        }
    }

    fn discard_entry(&mut self) -> Option<HandleEntry> {
        for side in 0..2 {
            if self.credits[1 - side] != 0 {
                continue;
            }
            let messages = &mut self.directions[side].messages;
            while let Some(message) = messages.front_mut() {
                if let Some(entry) = message.handles.pop() {
                    return Some(entry);
                }
                drop(messages.drain(..1));
            }
        }
        None
    }

    fn waiters(&mut self, direction: usize, condition: Condition) -> &mut WaitQueue {
        match condition {
            Condition::Readable => &mut self.directions[direction].receivers,
            Condition::Writable => &mut self.directions[direction].senders,
        }
    }

    fn ready(&self, direction: usize, condition: Condition) -> bool {
        if self.credits.contains(&0) {
            return true;
        }
        match condition {
            Condition::Readable => !self.directions[direction].messages.is_empty(),
            Condition::Writable => self.directions[direction].messages.len() < CAPACITY,
        }
    }
}

impl Drop for ChannelState {
    fn drop(&mut self) {
        CHANNEL_STATES.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Drop for QueuedMessage {
    fn drop(&mut self) {
        QUEUED_MESSAGES.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Direction {
    const fn new() -> Self {
        Self {
            messages: VecDeque::new(),
            senders: WaitQueue::new(),
            receivers: WaitQueue::new(),
        }
    }
}

impl WaitQueue {
    const fn new() -> Self {
        Self {
            entries: Vec::new(),
            first: None,
            last: None,
            free: None,
        }
    }

    fn insert(&mut self, waker: Waker) -> Result<usize, ChannelError> {
        let entry = WaitEntry {
            waker: Some(waker),
            previous: self.last,
            next: None,
            notified: false,
        };
        let index = if let Some(index) = self.free {
            self.free = self.entries[index].next;
            self.entries[index] = entry;
            index
        } else {
            self.entries
                .try_reserve(1)
                .map_err(|_| MemoryError::NoMemory)?;
            self.entries.push(entry);
            self.entries.len() - 1
        };
        if let Some(last) = self.last {
            self.entries[last].next = Some(index);
        } else {
            self.first = Some(index);
        }
        self.last = Some(index);
        Ok(index)
    }

    fn unlink(&mut self, index: usize) -> Option<Waker> {
        let entry = &mut self.entries[index];
        let waker = entry.waker.take()?;
        let previous = entry.previous.take();
        let next = entry.next.take();
        if let Some(previous) = previous {
            self.entries[previous].next = next;
        } else {
            self.first = next;
        }
        if let Some(next) = next {
            self.entries[next].previous = previous;
        } else {
            self.last = previous;
        }
        Some(waker)
    }

    fn remove(&mut self, index: usize) -> bool {
        self.unlink(index);
        let entry = &mut self.entries[index];
        let notified = core::mem::take(&mut entry.notified);
        entry.next = self.free;
        self.free = Some(index);
        notified
    }

    fn pop_one(&mut self) -> Option<Waker> {
        let index = self.first?;
        if self.entries[index].next.is_none() {
            let waker = self.unlink(index).unwrap();
            self.entries[index].notified = true;
            Some(waker)
        } else {
            self.wake_one();
            None
        }
    }

    fn wake_one(&mut self) {
        while let Some(index) = self.first {
            let waker = self.unlink(index).unwrap();
            let notified = waker.wake();
            self.entries[index].notified = notified;
            if notified {
                break;
            }
        }
    }

    fn wake_all(&mut self) {
        while self.first.is_some() {
            self.wake_one();
        }
    }
}

struct HandoffGuard(Option<Waker>);

impl HandoffGuard {
    fn wake(&mut self) {
        if let Some(waker) = self.0.take() {
            waker.wake();
        }
    }

    fn take(&mut self) -> Option<thread::Handoff> {
        self.0.take().map(thread::Handoff::Waiting)
    }
}

impl Drop for HandoffGuard {
    fn drop(&mut self) {
        self.wake();
    }
}

impl WaitMode {
    fn prepare(self) -> Result<Wait, ChannelError> {
        match self {
            Self::NonBlocking => return Err(ChannelError::WouldBlock),
            Self::Deadline(deadline) => {
                if hardware::timer().now_ns().map_err(ThreadError::from)? >= deadline {
                    return Err(ChannelError::TimedOut);
                }
            }
            Self::Blocking => {}
        }
        thread::prepare_wait().map_err(Into::into)
    }

    fn wait(self, wait: Wait) -> Result<(), ChannelError> {
        self.wait_notifying(wait, None)
    }

    pub(crate) fn wait_notifying(
        self,
        wait: Wait,
        handoff: Option<thread::Handoff>,
    ) -> Result<(), ChannelError> {
        if matches!(self, Self::NonBlocking) {
            if let Some(handoff) = handoff {
                handoff.wake();
            }
            return Err(ChannelError::WouldBlock);
        }
        match wait.block_notifying(self.deadline(), handoff)? {
            WaitOutcome::Notified => Ok(()),
            WaitOutcome::TimedOut => Err(ChannelError::TimedOut),
        }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _interrupts = InterruptGuard::new();
        let mut state = self.channel.lock();
        let notified = state
            .waiters(self.direction, self.condition)
            .remove(self.index);
        // When the wakeup recipient exits, hand the unused readiness notification to the next waiter.
        if notified && !self.retrying && state.ready(self.direction, self.condition) {
            state.waiters(self.direction, self.condition).wake_one();
        }
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        let _interrupts = InterruptGuard::new();
        let endpoint = &self.reference;
        let (discard, closed, observers) = {
            let mut state = endpoint.channel.lock();
            state.credits[endpoint.side] -= 1;
            if state.credits[endpoint.side] != 0 {
                return;
            }
            for direction in &mut state.directions {
                direction.senders.wake_all();
                direction.receivers.wake_all();
            }
            (
                !state.directions[1 - endpoint.side].messages.is_empty(),
                state.credits[1 - endpoint.side] == 0,
                state.observer_mask(),
            )
        };
        endpoint.notify_observers(observers);
        if discard {
            ChannelState::discard(&endpoint.channel);
        }
        if closed {
            endpoint.channel.lock().clear_observers();
        }
    }
}

impl From<MemoryError> for ChannelError {
    fn from(error: MemoryError) -> Self {
        Self::Memory(error)
    }
}

impl From<ThreadError> for ChannelError {
    fn from(error: ThreadError) -> Self {
        Self::Thread(error)
    }
}
