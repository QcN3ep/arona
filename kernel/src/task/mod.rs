// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Task creation ownership, runtime resource reclamation, and exit waiting.

mod handle;
mod ipc;
mod memory;
mod object;

use abi::restricted::FAST_MAX_WINDOWS;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use spin::Mutex;

pub(crate) use handle::HandleEntry;
pub use handle::{Handle, HandleError, HandleTable, PreparedTransfer, Rights, TransferRequest};
pub use object::{Clock, Entropy, Object, ObjectReference, ObjectType, SystemInfo};

use crate::{
    hardware::{cpu::InterruptGuard, execution::UserEntry},
    ipc::{
        ChannelError, WaitManyError,
        wait::{Observer, Observers, notify_observers},
    },
    memory::{self as kmem, AddressSpace, FrameAllocation, HeapArc, HeapBox, MemoryError},
    restricted::{FastWindow, Restricted},
    thread::{self, Thread, ThreadError, ThreadState, scheduler},
    trap::ForwardError,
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

struct TaskRecord {
    id: u64,
    space_root: AtomicU64,
    live: AtomicBool,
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
    fast_page: Option<HeapArc<kmem::FrameAccessReference>>,
    next: Option<Task>,
    reclaim_next: Option<HeapBox<TaskResources>>,
}

enum Creator {
    Thread(Thread),
    Task(Task),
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

    pub fn create_restricted(&self) -> Result<Restricted, ForwardError> {
        let _interrupts = InterruptGuard::new();
        let guard = self
            .active_resources()
            .map_err(|_| ForwardError::InvalidState)?;
        if guard.as_ref().unwrap().space.bounds().end > abi::restricted::SUPERVISOR_BASE as usize {
            return Err(ForwardError::InvalidState);
        }
        drop(guard);
        Restricted::new(self.clone())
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
                    kmem::ReferenceKind::Temporary,
                    kmem::FrameAccess::Write,
                )?;
                Some(kmem::manager().allocate_arc(reference)?)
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
        self.ensure_live()
            .map_err(|_| MemoryError::InvalidRequest)?;
        let mut slots = self.0.fast_windows.lock();
        if !self.is_live() {
            return Err(MemoryError::InvalidRequest);
        }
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

    pub(crate) fn has_fast_window(&self, tag: u64, writable: bool) -> bool {
        let slots = self.0.fast_windows.lock();
        slots
            .iter()
            .flatten()
            .any(|slot| slot.tag == tag && (!writable || slot.writable))
    }

    pub(crate) fn fast_window(
        &self,
        tag: u64,
        offset: u64,
        len: usize,
        writable: bool,
    ) -> Option<FastWindow> {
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
                return Some(slot.clone());
            }
        }
        for slot in slots.iter().flatten() {
            if matches(slot) {
                return Some(slot.clone());
            }
        }
        None
    }

    pub(crate) fn fast_page(&self) -> Option<HeapArc<kmem::FrameAccessReference>> {
        if !self.0.has_fast_page.load(Ordering::Acquire) {
            return None;
        }
        self.0
            .resources
            .lock()
            .as_ref()
            .and_then(|resources| resources.fast_page.clone())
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
            && kmem::try_manager().is_some_and(|manager| {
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

impl TaskRegistry {
    fn create(&mut self, creator: Option<Creator>) -> Result<Task, TaskError> {
        if let Some(Creator::Task(parent)) = &creator {
            parent.active_resources()?;
        }
        let space = kmem::manager().allocate_arc(AddressSpace::new()?)?;
        let id = NEXT_ID
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| MemoryError::NoMemory)?;
        TASK_RECORDS.fetch_add(1, Ordering::Relaxed);
        let task = Task(kmem::manager().allocate_arc(TaskRecord {
            id,
            space_root: AtomicU64::new(space.root().address()),
            live: AtomicBool::new(true),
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
            fast_page: None,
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
        TASK_RESOURCES.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) fn thread_exited(thread: &Thread, status: usize) {
    let _interrupts = InterruptGuard::new();
    if let Some(task) = thread.task() {
        let empty = {
            let mut guard = task.0.resources.lock();
            let resources = guard.as_mut().expect("missing thread task");
            resources.remove_thread(thread);
            resources.threads.is_none()
        };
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
        crate::io::release_space(&resources.space);
        if kmem::try_manager().is_some_and(|manager| {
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
                let _ = kmem::manager().kernel_address_space().activate();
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
