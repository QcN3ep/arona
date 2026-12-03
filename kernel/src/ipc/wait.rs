// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use alloc::vec::Vec;
use arrayvec::ArrayVec;
use core::{
    ops::Deref,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use spin::Mutex;

use super::{
    CallReference, ChannelError, ChannelReference, EventError, EventReference,
    port::{PortReference, PortSubscription},
};
use crate::{
    hardware::{self, cpu::InterruptGuard},
    memory::{self, HeapArc, MemoryError},
    task::{Handle, HandleError, HandleTable, ObjectReference, Rights, Task, TaskError, TaskState},
    thread::{self, ThreadError, ThreadState, Wait, WaitOutcome, Waker},
};

pub const READABLE: u64 = 1 << 0;
pub const WRITABLE: u64 = 1 << 1;
pub const PEER_CLOSED: u64 = 1 << 2;
pub const EXITED: u64 = 1 << 0;
pub const DEAD: u64 = 1 << 0;

const INLINE_SELECTION: usize = 5;
const INLINE_WAITS: usize = 16;
const MEDIUM_WAITS: usize = 256;
const WAIT_BATCH: usize = 128;

#[derive(Clone, Copy)]
pub(crate) enum WaitMode {
    NonBlocking,
    Blocking,
    Deadline(u64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WaitItem {
    pub handle: Handle,
    pub condition_mask: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WaitManyResult {
    pub index: usize,
    pub ready: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitManyError {
    InvalidArgument,
    WouldBlock,
    TimedOut,
    Closed,
    Handle(HandleError),
    Channel(ChannelError),
    Event(EventError),
    Thread(ThreadError),
    Memory(MemoryError),
}

#[derive(Clone)]
pub(super) enum Source {
    Call(CallReference),
    Channel(ChannelReference),
    Event(EventReference),
    Port(PortReference),
    Task(Task),
    Thread(thread::Thread),
    TrapPort(crate::trap::port::TrapPortReference),
}

struct ResolvedItem {
    source: Source,
    condition_mask: u64,
}

enum ResolvedItems {
    Inline(ArrayVec<ResolvedItem, INLINE_SELECTION>),
    Heap(Vec<ResolvedItem>),
}

#[derive(Clone)]
pub(crate) enum Observer {
    Selection {
        selection: HeapArc<Selection>,
        index: u32,
    },
    Port(PortSubscription),
    RestrictedWake(HeapArc<AtomicBool>),
}

enum ObserverStorage {
    Empty,
    One(Observer),
    Heap(Vec<Observer>),
}

pub(crate) struct Observers(ObserverStorage);

pub(crate) struct Selection {
    items: ResolvedItems,
    waker: Waker,
    result: Mutex<Option<Result<WaitManyResult, WaitManyError>>>,
}

static SELECTIONS: AtomicUsize = AtomicUsize::new(0);

pub fn active_selections() -> usize {
    SELECTIONS.load(Ordering::Relaxed)
}

struct Registrations {
    selection: HeapArc<Selection>,
    count: usize,
    wait: Option<Wait>,
}

impl Deref for ResolvedItems {
    type Target = [ResolvedItem];

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Inline(items) => items.as_slice(),
            Self::Heap(items) => items.as_slice(),
        }
    }
}

pub(crate) fn wait_many(
    task: &Task,
    count: usize,
    mut read: impl FnMut(usize) -> Result<WaitItem, WaitManyError>,
    mode: WaitMode,
) -> Result<WaitManyResult, WaitManyError> {
    if count == 0 || u32::try_from(count).is_err() {
        return Err(WaitManyError::InvalidArgument);
    }
    if count <= INLINE_WAITS {
        return wait_inline(task, count, &mut read, mode);
    }
    if count <= MEDIUM_WAITS {
        return wait_medium(task, count, &mut read, mode);
    }
    let resolved = resolve_large(task, count, &mut read)?;
    drop(read);
    if let Some(result) = poll_ready(&resolved)? {
        return Ok(result);
    }
    block_resolved(ResolvedItems::Heap(resolved), mode)
}

fn wait_inline(
    task: &Task,
    count: usize,
    read: &mut dyn FnMut(usize) -> Result<WaitItem, WaitManyError>,
    mode: WaitMode,
) -> Result<WaitManyResult, WaitManyError> {
    let mut resolved = ArrayVec::<ResolvedItem, INLINE_WAITS>::new();
    if count == 1 {
        let item = read(0)?;
        if item.condition_mask == 0 {
            return Err(WaitManyError::InvalidArgument);
        }
        let object = if item.handle == Handle::CURRENT_THREAD {
            ObjectReference::Thread(thread::current().ok_or(ThreadError::InvalidState)?)
        } else {
            task.with_handles(|handles| handles.get_any(item.handle, Rights::WAIT))??
        };
        resolved.push(ResolvedItem {
            source: source(object, item.condition_mask)?,
            condition_mask: item.condition_mask,
        });
    } else {
        let mut identities = ArrayVec::<usize, INLINE_WAITS>::new();
        resolve_batch::<INLINE_WAITS>(task, 0..count, read, |resolved_item| {
            identities.push(resolved_item.source.identity());
            resolved.push(resolved_item);
        })?;
        check_distinct(&mut identities)?;
    }
    if let Some(result) = poll_ready(&resolved)? {
        return Ok(result);
    }
    block_inline(&mut resolved, mode)
}

#[inline(never)]
fn block_inline(
    resolved: &mut ArrayVec<ResolvedItem, INLINE_WAITS>,
    mode: WaitMode,
) -> Result<WaitManyResult, WaitManyError> {
    let wait = prepare(mode)?;
    let items = if resolved.len() <= INLINE_SELECTION {
        let mut inline = ArrayVec::new();
        inline.extend(resolved.drain(..));
        ResolvedItems::Inline(inline)
    } else {
        let mut heap = Vec::new();
        heap.try_reserve_exact(resolved.len())
            .map_err(|_| MemoryError::NoMemory)?;
        heap.extend(resolved.drain(..));
        ResolvedItems::Heap(heap)
    };
    block_with_wait(items, mode, wait)
}

#[inline(never)]
fn wait_medium(
    task: &Task,
    count: usize,
    read: &mut dyn FnMut(usize) -> Result<WaitItem, WaitManyError>,
    mode: WaitMode,
) -> Result<WaitManyResult, WaitManyError> {
    let mut resolved = ArrayVec::<ResolvedItem, MEDIUM_WAITS>::new();
    let mut identities = ArrayVec::<usize, MEDIUM_WAITS>::new();
    for base in (0..count).step_by(WAIT_BATCH) {
        checkpoint(base)?;
        let end = (base + WAIT_BATCH).min(count);
        resolve_batch::<WAIT_BATCH>(task, base..end, read, |resolved_item| {
            identities.push(resolved_item.source.identity());
            resolved.push(resolved_item);
        })?;
    }
    check_distinct(&mut identities)?;
    if let Some(result) = poll_ready(&resolved)? {
        return Ok(result);
    }
    let wait = prepare(mode)?;
    let mut heap = Vec::new();
    heap.try_reserve_exact(resolved.len())
        .map_err(|_| MemoryError::NoMemory)?;
    heap.extend(resolved);
    block_with_wait(ResolvedItems::Heap(heap), mode, wait)
}

fn poll_ready(items: &[ResolvedItem]) -> Result<Option<WaitManyResult>, WaitManyError> {
    for base in (0..items.len()).step_by(WAIT_BATCH) {
        checkpoint(base)?;
        let end = (base + WAIT_BATCH).min(items.len());
        let _interrupts = InterruptGuard::new();
        for (offset, item) in items[base..end].iter().enumerate() {
            let index = base + offset;
            if let Some(result) = item.ready(index)? {
                consume(items, result)?;
                return Ok(Some(result));
            }
        }
    }
    Ok(None)
}

fn block_resolved(items: ResolvedItems, mode: WaitMode) -> Result<WaitManyResult, WaitManyError> {
    let wait = prepare(mode)?;
    block_with_wait(items, mode, wait)
}

fn block_with_wait(
    items: ResolvedItems,
    mode: WaitMode,
    wait: Wait,
) -> Result<WaitManyResult, WaitManyError> {
    SELECTIONS.fetch_add(1, Ordering::Relaxed);
    let selection = memory::manager().allocate_arc(Selection {
        items,
        waker: wait.waker(),
        result: Mutex::new(None),
    })?;
    let mut registrations = Registrations {
        selection,
        count: 0,
        wait: Some(wait),
    };
    let selection = &registrations.selection;
    for index in 0..selection.items.len() {
        checkpoint(index)?;
        let _interrupts = InterruptGuard::new();
        if selection.result.lock().is_some() {
            break;
        }
        let observer = Observer::Selection {
            selection: selection.clone(),
            index: index as u32,
        };
        selection.items[index].source.register(observer.clone())?;
        registrations.count += 1;
        observer.notify();
    }
    let result = match wait_for(mode, registrations.wait.take().unwrap())? {
        WaitOutcome::Notified => {
            (*selection.result.lock()).expect("wait completed without a selection")
        }
        WaitOutcome::TimedOut => Err(WaitManyError::TimedOut),
    };
    drop(registrations);
    result
}

pub(crate) fn notify_observers(mut get: impl FnMut(usize) -> Option<Observer>) {
    let _interrupts = InterruptGuard::new();
    let mut index = 0;
    // Notification re-queries the object, so the object lock must be released before the getter closure returns.
    while let Some(observer) = get(index) {
        observer.notify();
        index += 1;
    }
}

impl Observers {
    pub(crate) const fn new() -> Self {
        Self(ObserverStorage::Empty)
    }

    pub(crate) const fn is_empty(&self) -> bool {
        matches!(self.0, ObserverStorage::Empty)
    }

    pub(crate) fn insert(&mut self, observer: Observer) -> Result<(), MemoryError> {
        match &mut self.0 {
            ObserverStorage::Empty => {
                self.0 = ObserverStorage::One(observer);
            }
            ObserverStorage::One(_) => {
                let mut heap = Vec::new();
                heap.try_reserve(2).map_err(|_| MemoryError::NoMemory)?;
                let ObserverStorage::One(first) =
                    core::mem::replace(&mut self.0, ObserverStorage::Empty)
                else {
                    unreachable!()
                };
                heap.push(first);
                heap.push(observer);
                self.0 = ObserverStorage::Heap(heap);
            }
            ObserverStorage::Heap(heap) => {
                heap.try_reserve(1).map_err(|_| MemoryError::NoMemory)?;
                heap.push(observer);
            }
        }
        Ok(())
    }

    pub(crate) fn remove(&mut self, observer: &Observer) {
        match &mut self.0 {
            ObserverStorage::Empty => {}
            ObserverStorage::One(current) => {
                if current.same(observer) {
                    self.0 = ObserverStorage::Empty;
                }
            }
            ObserverStorage::Heap(heap) => {
                heap.retain(|current| !current.same(observer));
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        match &mut self.0 {
            ObserverStorage::Empty => {}
            ObserverStorage::One(_) => self.0 = ObserverStorage::Empty,
            ObserverStorage::Heap(heap) => heap.clear(),
        }
    }

    pub(crate) fn get(&self, index: usize) -> Option<Observer> {
        match &self.0 {
            ObserverStorage::Empty => None,
            ObserverStorage::One(current) => (index == 0).then(|| current.clone()),
            ObserverStorage::Heap(heap) => heap.get(index).cloned(),
        }
    }
}

impl Observer {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Selection { selection: a, .. }, Self::Selection { selection: b, .. }) => {
                HeapArc::ptr_eq(a, b)
            }
            (Self::Port(a), Self::Port(b)) => a.same(b),
            (Self::RestrictedWake(a), Self::RestrictedWake(b)) => HeapArc::ptr_eq(a, b),
            _ => false,
        }
    }

    pub(crate) fn notify(&self) {
        match self {
            Self::Selection { selection, index } => notify_selection(selection, *index as usize),
            Self::Port(subscription) => subscription.notify(),
            Self::RestrictedWake(flag) => flag.store(true, Ordering::Release),
        }
    }
}

fn notify_selection(selection: &HeapArc<Selection>, index: usize) {
    let _interrupts = InterruptGuard::new();
    let mut result = selection.result.lock();
    if result.is_some() {
        return;
    }
    let selected = match selection.items[index].ready(index) {
        Ok(Some(selected)) => Ok(selected),
        Ok(None) => return,
        Err(error) => Err(error),
    };
    // Thread wakeup is the commit point for the wait result.
    if selection.waker.wake() {
        *result = Some(selected.and_then(|selected| {
            consume(&selection.items, selected)?;
            Ok(selected)
        }));
    }
}

impl Drop for Selection {
    fn drop(&mut self) {
        SELECTIONS.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Source {
    pub(super) fn register(&self, observer: Observer) -> Result<(), MemoryError> {
        match self {
            Self::Call(call) => call.register_observer(observer),
            Self::Channel(channel) => channel.register_observer(observer),
            Self::Event(event) => event.register_observer(observer),
            Self::Port(port) => port.register_observer(observer),
            Self::Task(task) => task.register_observer(observer),
            Self::Thread(thread) => thread.register_observer(observer),
            Self::TrapPort(port) => port.register_observer(observer),
        }
    }

    pub(super) fn unregister(&self, observer: &Observer) {
        match self {
            Self::Call(call) => call.unregister_observer(observer),
            Self::Channel(channel) => channel.unregister_observer(observer),
            Self::Event(event) => event.unregister_observer(observer),
            Self::Port(port) => port.unregister_observer(observer),
            Self::Task(task) => task.unregister_observer(observer),
            Self::Thread(thread) => thread.unregister_observer(observer),
            Self::TrapPort(port) => port.unregister_observer(observer),
        }
    }

    pub(super) fn identity(&self) -> usize {
        // The reference keeps the storage alive; Channel additionally uses the lowest bit to distinguish endpoints.
        match self {
            Self::Call(call) => call.identity(),
            Self::Channel(channel) => channel.identity(),
            Self::Event(event) => event.identity(),
            Self::Port(port) => port.identity(),
            Self::Task(task) => task.identity(),
            Self::Thread(thread) => thread.identity(),
            Self::TrapPort(port) => port.identity(),
        }
    }

    pub(super) fn readiness(&self, condition_mask: u64) -> Result<u64, WaitManyError> {
        let ready = match self {
            Self::Call(call) => call.readiness()?,
            Self::Channel(channel) => channel.readiness(condition_mask)?,
            Self::Event(event) => event.readiness(condition_mask)?,
            Self::Port(port) => port.readiness().map_err(|_| WaitManyError::Closed)?,
            Self::TrapPort(port) => port.readiness().map_err(|_| WaitManyError::Closed)?,
            Self::Task(task) => {
                if matches!(task.state(), TaskState::Dead(_)) {
                    EXITED
                } else {
                    0
                }
            }
            Self::Thread(thread) => {
                if matches!(thread.state(), ThreadState::Dead(_)) {
                    DEAD
                } else {
                    0
                }
            }
        };
        Ok(ready & condition_mask)
    }
}

impl Drop for Registrations {
    fn drop(&mut self) {
        drop(self.wait.take());
        let observer = Observer::Selection {
            selection: self.selection.clone(),
            index: 0,
        };
        for (index, item) in self.selection.items[..self.count].iter().enumerate() {
            let _ = checkpoint(index);
            let _interrupts = InterruptGuard::new();
            item.source.unregister(&observer);
        }
    }
}

fn resolve_one(
    item: WaitItem,
    current: Option<&thread::Thread>,
    handles: Option<&HandleTable>,
) -> Result<ResolvedItem, WaitManyError> {
    let object = if item.handle == Handle::CURRENT_THREAD {
        ObjectReference::Thread(current.unwrap().clone())
    } else {
        handles.unwrap().get_any(item.handle, Rights::WAIT)?
    };
    Ok(ResolvedItem {
        source: source(object, item.condition_mask)?,
        condition_mask: item.condition_mask,
    })
}

fn resolve_batch<const BATCH: usize>(
    task: &Task,
    range: core::ops::Range<usize>,
    read: &mut dyn FnMut(usize) -> Result<WaitItem, WaitManyError>,
    mut push: impl FnMut(ResolvedItem),
) -> Result<(), WaitManyError> {
    let mut batch = ArrayVec::<WaitItem, BATCH>::new();
    let mut current = None;
    let mut needs_handles = false;
    for index in range {
        let item = read(index)?;
        if item.condition_mask == 0 {
            return Err(WaitManyError::InvalidArgument);
        }
        if item.handle == Handle::CURRENT_THREAD {
            current = Some(thread::current().ok_or(ThreadError::InvalidState)?);
        } else {
            needs_handles = true;
        }
        batch.push(item);
    }
    if needs_handles {
        task.with_handles(|handles| {
            for item in &batch {
                push(resolve_one(*item, current.as_ref(), Some(handles))?);
            }
            Ok::<_, WaitManyError>(())
        })??;
    } else {
        for item in &batch {
            push(resolve_one(*item, current.as_ref(), None)?);
        }
    }
    Ok(())
}

fn resolve_large(
    task: &Task,
    count: usize,
    read: &mut dyn FnMut(usize) -> Result<WaitItem, WaitManyError>,
) -> Result<Vec<ResolvedItem>, WaitManyError> {
    let mut resolved = Vec::<ResolvedItem>::new();
    resolved
        .try_reserve_exact(count)
        .map_err(|_| MemoryError::NoMemory)?;
    if count <= 256 {
        let mut seen = [0usize; 512];
        let mut seen_zero = false;
        for base in (0..count).step_by(WAIT_BATCH) {
            checkpoint(base)?;
            let end = (base + WAIT_BATCH).min(count);
            resolve_batch::<WAIT_BATCH>(task, base..end, read, |resolved_item| {
                resolved.push(resolved_item);
            })?;
            for item in &resolved[base..end] {
                insert_distinct(&mut seen, &mut seen_zero, item.source.identity())?;
            }
        }
        return Ok(resolved);
    }
    let mut identities = Vec::new();
    identities
        .try_reserve_exact(count)
        .map_err(|_| MemoryError::NoMemory)?;
    for base in (0..count).step_by(WAIT_BATCH) {
        checkpoint(base)?;
        let end = (base + WAIT_BATCH).min(count);
        resolve_batch::<WAIT_BATCH>(task, base..end, read, |resolved_item| {
            identities.push(resolved_item.source.identity());
            resolved.push(resolved_item);
        })?;
    }
    check_distinct(&mut identities)?;
    Ok(resolved)
}

#[inline(always)]
fn insert_distinct(
    table: &mut [usize; 512],
    seen_zero: &mut bool,
    id: usize,
) -> Result<(), WaitManyError> {
    if id == 0 {
        if *seen_zero {
            return Err(WaitManyError::InvalidArgument);
        }
        *seen_zero = true;
        return Ok(());
    }
    let mut slot = ((id as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 55) as usize;
    loop {
        let current = table[slot];
        if current == 0 {
            table[slot] = id;
            return Ok(());
        }
        if current == id {
            return Err(WaitManyError::InvalidArgument);
        }
        slot = (slot + 1) & 511;
    }
}

fn check_distinct(identities: &mut [usize]) -> Result<(), WaitManyError> {
    if identities.len() <= 2 {
        if identities.len() == 2 && identities[0] == identities[1] {
            return Err(WaitManyError::InvalidArgument);
        }
        return Ok(());
    }
    if identities.len() <= 256 {
        let mut table = [0usize; 512];
        let mut seen_zero = false;
        for &id in identities.iter() {
            insert_distinct(&mut table, &mut seen_zero, id)?;
        }
        return Ok(());
    }
    for root in (0..identities.len() / 2).rev() {
        checkpoint(root)?;
        sift_down(identities, root);
    }
    for end in (1..identities.len()).rev() {
        checkpoint(end)?;
        let identity = identities[0];
        identities[0] = identities[end];
        let heap = &mut identities[..end];
        sift_down(heap, 0);
        if heap[0] == identity {
            return Err(WaitManyError::InvalidArgument);
        }
    }
    Ok(())
}

pub(super) fn source(
    object: ObjectReference,
    condition_mask: u64,
) -> Result<Source, WaitManyError> {
    Ok(match object {
        ObjectReference::Call(call) if condition_mask == READABLE => Source::Call(call),
        ObjectReference::Channel(channel) => {
            if condition_mask & !(READABLE | WRITABLE | PEER_CLOSED) != 0 {
                return Err(WaitManyError::InvalidArgument);
            }
            Source::Channel(channel)
        }
        ObjectReference::Event(event) => Source::Event(event),
        ObjectReference::Port(port) if condition_mask == READABLE => Source::Port(port),
        ObjectReference::TrapPort(port) if condition_mask == READABLE => Source::TrapPort(port),
        ObjectReference::Task(target) if condition_mask == EXITED => Source::Task(target),
        ObjectReference::Thread(target) if condition_mask == DEAD => Source::Thread(target),
        _ => return Err(WaitManyError::InvalidArgument),
    })
}

// REFERENCE: https://en.wikipedia.org/wiki/Heapsort
fn sift_down(heap: &mut [usize], mut root: usize) {
    let identity = heap[root];
    while root < heap.len() / 2 {
        let mut child = root * 2 + 1;
        if child + 1 < heap.len() && heap[child] < heap[child + 1] {
            child += 1;
        }
        if identity >= heap[child] {
            break;
        }
        heap[root] = heap[child];
        root = child;
    }
    heap[root] = identity;
}

fn checkpoint(index: usize) -> Result<(), ThreadError> {
    // Interrupts cannot be enabled directly inside a trap; pending interrupts are handled through the scheduling stack.
    if index != 0 && index.is_multiple_of(WAIT_BATCH) && thread::current().is_some() {
        thread::yield_now()?;
    }
    Ok(())
}

impl ResolvedItem {
    fn ready(&self, index: usize) -> Result<Option<WaitManyResult>, WaitManyError> {
        let ready = self.source.readiness(self.condition_mask)?;
        if ready == 0 {
            Ok(None)
        } else {
            Ok(Some(WaitManyResult { index, ready }))
        }
    }
}

fn consume(items: &[ResolvedItem], result: WaitManyResult) -> Result<(), WaitManyError> {
    if let Source::Event(event) = &items[result.index].source {
        event.consume(result.ready)?;
    }
    Ok(())
}

fn prepare(mode: WaitMode) -> Result<Wait, WaitManyError> {
    match mode {
        WaitMode::NonBlocking => Err(WaitManyError::WouldBlock),
        WaitMode::Blocking => thread::prepare_wait().map_err(Into::into),
        WaitMode::Deadline(deadline) => {
            if hardware::timer().now_ns()? >= deadline {
                Err(WaitManyError::TimedOut)
            } else {
                thread::prepare_wait().map_err(Into::into)
            }
        }
    }
}

impl WaitMode {
    pub(crate) fn deadline(self) -> Option<u64> {
        match self {
            Self::Deadline(deadline) => Some(deadline),
            Self::NonBlocking | Self::Blocking => None,
        }
    }
}

fn wait_for(mode: WaitMode, wait: Wait) -> Result<WaitOutcome, WaitManyError> {
    if matches!(mode, WaitMode::NonBlocking) {
        return Err(WaitManyError::WouldBlock);
    }
    wait.block(mode.deadline()).map_err(Into::into)
}

impl From<HandleError> for WaitManyError {
    fn from(error: HandleError) -> Self {
        Self::Handle(error)
    }
}
impl From<ChannelError> for WaitManyError {
    fn from(error: ChannelError) -> Self {
        Self::Channel(error)
    }
}
impl From<EventError> for WaitManyError {
    fn from(error: EventError) -> Self {
        Self::Event(error)
    }
}
impl From<ThreadError> for WaitManyError {
    fn from(error: ThreadError) -> Self {
        Self::Thread(error)
    }
}
impl From<MemoryError> for WaitManyError {
    fn from(error: MemoryError) -> Self {
        Self::Memory(error)
    }
}
impl From<TaskError> for WaitManyError {
    fn from(error: TaskError) -> Self {
        match error {
            TaskError::InvalidState => Self::Closed,
            TaskError::Memory(error) => Self::Memory(error),
            TaskError::Handle(error) => Self::Handle(error),
            TaskError::Thread(error) => Self::Thread(error),
            TaskError::Channel(error) => Self::Channel(error),
            TaskError::Wait(error) => error,
        }
    }
}
impl From<hardware::timer::TimerError> for WaitManyError {
    fn from(error: hardware::timer::TimerError) -> Self {
        Self::Thread(ThreadError::Timer(error))
    }
}
