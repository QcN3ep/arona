// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use alloc::vec::Vec;
use arrayvec::ArrayVec;

use super::{
    ExitWait, Thread, ThreadError, ThreadState, WaitState,
    scheduler::{self, Scheduler},
};
use crate::{
    hardware::{self, cpu::InterruptGuard},
    memory::MemoryError,
    task::{Task, TaskState},
};

#[derive(Clone)]
pub(super) enum ExitTarget {
    Thread(Thread),
    Task(Task),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitOutcome {
    Notified,
    TimedOut,
}

#[must_use]
pub struct Wait {
    thread: Thread,
    generation: u64,
}

#[derive(Clone)]
pub struct Waker {
    pub(super) thread: Thread,
    pub(super) generation: u64,
}

pub(crate) enum Handoff {
    Waiting(Waker),
    Interrupted(Thread),
}

impl Handoff {
    pub(super) fn thread(&self) -> &Thread {
        match self {
            Self::Waiting(waker) => &waker.thread,
            Self::Interrupted(thread) => thread,
        }
    }

    pub(crate) fn wake(self) {
        scheduler::with_scheduler(|scheduler| {
            scheduler.finish_handoff(&self, true);
        });
    }
}

pub fn prepare_wait() -> Result<Wait, ThreadError> {
    scheduler::with_scheduler(|scheduler| {
        let thread = scheduler
            .current
            .as_ref()
            .ok_or(ThreadError::InvalidState)?;
        let mut data = thread.0.data.lock();
        if data.state != ThreadState::Running || data.wait.is_some() {
            return Err(ThreadError::InvalidState);
        }
        let generation = data
            .generation
            .checked_add(1)
            .ok_or(ThreadError::GenerationExhausted)?;
        data.generation = generation;
        data.wait = Some(WaitState {
            generation,
            outcome: None,
            exit: None,
        });
        Ok(Wait {
            thread: thread.clone(),
            generation,
        })
    })
}

pub fn sleep_until(deadline_ns: u64) -> Result<(), ThreadError> {
    prepare_wait()?.wait_until(deadline_ns).map(|_| ())
}

impl Thread {
    pub fn wait(&self) -> Result<usize, ThreadError> {
        Ok(ExitTarget::Thread(self.clone()).wait(None)?.unwrap())
    }

    /// Waits for exit; returns None on timeout.
    pub fn wait_until(&self, deadline_ns: u64) -> Result<Option<usize>, ThreadError> {
        ExitTarget::Thread(self.clone()).wait(Some(deadline_ns))
    }
}

pub(crate) fn wait_for_task(
    task: Task,
    deadline: Option<u64>,
) -> Result<Option<usize>, ThreadError> {
    ExitTarget::Task(task).wait(deadline)
}

pub(crate) fn finish_task_exit(task: &Task, status: usize) {
    scheduler::with_scheduler(|scheduler| {
        scheduler.finish_target_exit(ExitTarget::Task(task.clone()), status);
    });
    task.wake_waiters();
}

impl ExitTarget {
    fn wait(self, deadline: Option<u64>) -> Result<Option<usize>, ThreadError> {
        let wait = self.prepare_exit_wait(deadline)?;
        let outcome = wait.block(deadline)?;
        match outcome {
            WaitOutcome::Notified => Ok(Some(
                self.exit_status()
                    .expect("exit wait completed before target died"),
            )),
            WaitOutcome::TimedOut => Ok(None),
        }
    }

    fn prepare_exit_wait(&self, deadline: Option<u64>) -> Result<Wait, ThreadError> {
        let wait = prepare_wait()?;
        scheduler::with_scheduler(|scheduler| {
            if matches!(self, Self::Thread(thread) if thread.same(&wait.thread)) {
                return Err(ThreadError::InvalidState);
            }
            let outcome = if self.exit_status().is_some() {
                Some(WaitOutcome::Notified)
            } else if let Some(deadline) = deadline {
                (deadline <= hardware::timer().now_ns()?).then_some(WaitOutcome::TimedOut)
            } else {
                None
            };
            if let Some(outcome) = outcome {
                scheduler.finish_wait(&wait.thread, wait.generation, outcome);
                return Ok(());
            }
            self.with_waiters(|waiters| {
                let next = waiters.take();
                if let Some(next) = &next {
                    let mut next = next.0.data.lock();
                    let exit = next.wait.as_mut().unwrap().exit.as_mut().unwrap();
                    exit.previous = Some(wait.thread.clone());
                }
                wait.thread.0.data.lock().wait.as_mut().unwrap().exit = Some(ExitWait {
                    target: self.clone(),
                    previous: None,
                    next,
                });
                *waiters = Some(wait.thread.clone());
            });
            Ok(())
        })?;
        Ok(wait)
    }

    fn exit_status(&self) -> Option<usize> {
        match self {
            Self::Thread(thread) => match thread.state() {
                ThreadState::Dead(status) => Some(status),
                _ => None,
            },
            Self::Task(task) => match task.state() {
                TaskState::Dead(status) => Some(status),
                _ => None,
            },
        }
    }

    fn with_waiters<T>(&self, action: impl FnOnce(&mut Option<Thread>) -> T) -> T {
        match self {
            Self::Thread(thread) => action(&mut thread.0.data.lock().exit_waiters),
            Self::Task(task) => task.with_exit_waiters(action),
        }
    }
}

impl Wait {
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub fn waker(&self) -> Waker {
        Waker {
            thread: self.thread.clone(),
            generation: self.generation,
        }
    }

    pub fn wait(self) -> Result<(), ThreadError> {
        self.block(None).map(|_| ())
    }

    pub fn wait_until(self, deadline_ns: u64) -> Result<WaitOutcome, ThreadError> {
        self.block(Some(deadline_ns))
    }

    pub(crate) fn block(self, deadline: Option<u64>) -> Result<WaitOutcome, ThreadError> {
        self.block_notifying(deadline, None)
    }

    pub(crate) fn block_notifying(
        self,
        deadline: Option<u64>,
        mut notify: Option<Handoff>,
    ) -> Result<WaitOutcome, ThreadError> {
        let result = scheduler::suspend_notifying(&self, deadline, &mut notify)
            .and_then(|outcome| outcome.map_or_else(|| self.outcome(), Ok));
        if let Some(waker) = notify {
            waker.wake();
        }
        result
    }

    pub(super) fn completed_before_suspend(
        &self,
        scheduler: &mut Scheduler,
        deadline: Option<u64>,
    ) -> Result<Option<WaitOutcome>, ThreadError> {
        if !scheduler
            .current
            .as_ref()
            .is_some_and(|thread| thread.same(&self.thread))
        {
            return Err(ThreadError::InvalidState);
        }
        let data = self.thread.0.data.lock();
        if matches!(data.state, ThreadState::Dying(_)) {
            return Err(ThreadError::Terminated);
        }
        if data.state != ThreadState::Running {
            return Err(ThreadError::InvalidState);
        }
        let wait = data.wait.as_ref().ok_or(ThreadError::InvalidState)?;
        if wait.generation != self.generation {
            return Err(ThreadError::InvalidState);
        }
        let outcome = wait.outcome;
        drop(data);
        if outcome.is_none()
            && let Some(deadline) = deadline
            && deadline <= hardware::timer().now_ns()?
        {
            scheduler.finish_wait(&self.thread, self.generation, WaitOutcome::TimedOut);
            return Ok(Some(WaitOutcome::TimedOut));
        }
        Ok(outcome)
    }

    fn outcome(&self) -> Result<WaitOutcome, ThreadError> {
        let _interrupts = InterruptGuard::new();
        let data = self.thread.0.data.lock();
        if matches!(data.state, ThreadState::Dying(_)) {
            return Err(ThreadError::Terminated);
        }
        Ok(data.wait.as_ref().unwrap().outcome.unwrap())
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        scheduler::with_scheduler(|scheduler| {
            let mut data = self.thread.0.data.lock();
            let Some(wait) = data
                .wait
                .as_ref()
                .filter(|wait| wait.generation == self.generation)
            else {
                return;
            };
            let queued = data.deadline.queued;
            let exit = wait.exit.is_some();
            if !queued && !exit {
                data.wait = None;
                return;
            }
            drop(data);
            if queued {
                scheduler.deadlines.remove(&self.thread);
            }
            if exit {
                scheduler.remove_exit_wait(&self.thread);
            }
            self.thread.0.data.lock().wait = None;
        });
    }
}

impl Waker {
    fn pending(&self) -> bool {
        self.thread
            .0
            .data
            .lock()
            .wait
            .as_ref()
            .is_some_and(|wait| wait.generation == self.generation && wait.outcome.is_none())
    }

    pub fn wake(&self) -> bool {
        scheduler::with_scheduler(|scheduler| {
            scheduler.finish_wait(&self.thread, self.generation, WaitOutcome::Notified)
        })
    }
}

impl Scheduler {
    /// Completes the handoff and reports whether it made a blocked thread ready.
    pub(super) fn finish_handoff(&mut self, handoff: &Handoff, enqueue: bool) -> bool {
        match handoff {
            Handoff::Waiting(waker) => self
                .finish_wait_ready(
                    &waker.thread,
                    waker.generation,
                    WaitOutcome::Notified,
                    enqueue,
                )
                .unwrap_or(false),
            Handoff::Interrupted(thread) => {
                let mut data = thread.0.data.lock();
                if data.state != ThreadState::Blocked || data.trapped.is_some() {
                    return false;
                }
                data.state = ThreadState::Ready;
                drop(data);
                self.change_runnable(true);
                if enqueue {
                    self.enqueue(thread.clone(), scheduler::Placement::Wake);
                }
                true
            }
        }
    }

    pub fn cancel_wait(&mut self, thread: &Thread) {
        let data = thread.0.data.lock();
        let Some(_) = &data.wait else {
            return;
        };
        let queued = data.deadline.queued;
        drop(data);
        if queued {
            self.deadlines.remove(thread);
        }
        self.remove_exit_wait(thread);
        thread.0.data.lock().wait = None;
    }

    pub fn finish_wait(&mut self, thread: &Thread, generation: u64, outcome: WaitOutcome) -> bool {
        self.finish_wait_ready(thread, generation, outcome, true)
            .is_some()
    }

    fn finish_wait_ready(
        &mut self,
        thread: &Thread,
        generation: u64,
        outcome: WaitOutcome,
        enqueue: bool,
    ) -> Option<bool> {
        let mut data = thread.0.data.lock();
        let wait = data.wait.as_mut()?;
        if wait.generation != generation || wait.outcome.is_some() {
            return None;
        }
        wait.outcome = Some(outcome);
        let exit = wait.exit.is_some();
        let queued = data.deadline.queued;
        if queued || exit {
            drop(data);
            if queued {
                self.deadlines.remove(thread);
            }
            if exit {
                self.remove_exit_wait(thread);
            }
            data = thread.0.data.lock();
        }
        let ready = data.state == ThreadState::Blocked;
        if ready {
            data.state = ThreadState::Ready;
            drop(data);
            self.change_runnable(true);
            if enqueue {
                self.enqueue(thread.clone(), scheduler::Placement::Wake);
            }
        }
        Some(ready)
    }

    pub fn finish_exit(&mut self, thread: &Thread, status: usize) {
        self.finish_target_exit(ExitTarget::Thread(thread.clone()), status);
    }

    fn finish_target_exit(&mut self, target: ExitTarget, status: usize) {
        match &target {
            ExitTarget::Thread(thread) => thread.0.data.lock().state = ThreadState::Dead(status),
            ExitTarget::Task(task) => task.finish_exit(status),
        }
        loop {
            let waiter = target.with_waiters(|waiters| waiters.clone());
            let Some(waiter) = waiter else {
                break;
            };
            let generation = waiter.0.data.lock().wait.as_ref().unwrap().generation;
            assert!(self.finish_wait(&waiter, generation, WaitOutcome::Notified));
        }
    }

    fn remove_exit_wait(&mut self, thread: &Thread) {
        let exit = thread.0.data.lock().wait.as_mut().unwrap().exit.take();
        let Some(exit) = exit else {
            return;
        };
        if let Some(previous) = &exit.previous {
            let mut previous = previous.0.data.lock();
            previous.wait.as_mut().unwrap().exit.as_mut().unwrap().next = exit.next.clone();
        } else {
            exit.target
                .with_waiters(|waiters| *waiters = exit.next.clone());
        }
        if let Some(next) = exit.next {
            let mut next = next.0.data.lock();
            next.wait.as_mut().unwrap().exit.as_mut().unwrap().previous = exit.previous;
        }
    }
}

enum WaiterStorage<T> {
    Inline(ArrayVec<(u64, Waker, T), 2>),
    Heap(Vec<(u64, Waker, T)>),
}

pub(crate) struct WaiterQueue<T = ()> {
    next_id: u64,
    storage: WaiterStorage<T>,
}

impl<T> WaiterQueue<T> {
    pub(crate) const fn new() -> Self {
        Self {
            next_id: 0,
            storage: WaiterStorage::Inline(ArrayVec::new_const()),
        }
    }

    pub(crate) fn insert(&mut self, waker: Waker) -> Result<u64, MemoryError>
    where
        T: Default,
    {
        let id = self.next_id.checked_add(1).ok_or(MemoryError::NoMemory)?;
        match &mut self.storage {
            WaiterStorage::Inline(inline) => {
                if let Err(overflow) = inline.try_push((id, waker, T::default())) {
                    let mut heap = Vec::new();
                    heap.try_reserve(inline.len() + 1)
                        .map_err(|_| MemoryError::NoMemory)?;
                    heap.extend(inline.drain(..));
                    heap.push(overflow.element());
                    self.storage = WaiterStorage::Heap(heap);
                }
            }
            WaiterStorage::Heap(heap) => {
                heap.try_reserve(1).map_err(|_| MemoryError::NoMemory)?;
                heap.push((id, waker, T::default()));
            }
        }
        self.next_id = id;
        Ok(id)
    }

    pub(crate) fn remove(&mut self, id: u64) -> Option<T> {
        let index = self
            .entries()
            .iter()
            .position(|(current, _, _)| *current == id)?;
        let (_, _, value) = match &mut self.storage {
            WaiterStorage::Inline(inline) => inline.remove(index),
            WaiterStorage::Heap(heap) => heap.remove(index),
        };
        Some(value)
    }

    fn entries(&mut self) -> &mut [(u64, Waker, T)] {
        match &mut self.storage {
            WaiterStorage::Inline(inline) => inline.as_mut_slice(),
            WaiterStorage::Heap(heap) => heap.as_mut_slice(),
        }
    }

    pub(crate) fn pop_any(&mut self) -> Option<Waker> {
        match &mut self.storage {
            WaiterStorage::Inline(inline) if !inline.is_empty() => Some(inline.remove(0).1),
            WaiterStorage::Heap(heap) if !heap.is_empty() => Some(heap.remove(0).1),
            _ => None,
        }
    }

    pub(crate) fn take_all(&mut self) -> Self {
        Self {
            next_id: self.next_id,
            storage: core::mem::replace(
                &mut self.storage,
                WaiterStorage::Inline(ArrayVec::new_const()),
            ),
        }
    }

    pub(crate) fn wake_all(&mut self) {
        while let Some(waker) = self.pop_any() {
            waker.wake();
        }
    }
}

impl<T> WaiterQueue<Option<T>> {
    pub(crate) fn handoff_deferred(&mut self, value: T) -> Result<Waker, T> {
        for (_, waker, slot) in self.entries() {
            if slot.is_none() && waker.pending() {
                *slot = Some(value);
                return Ok(waker.clone());
            }
        }
        Err(value)
    }

    pub(crate) fn pending_deliveries(&mut self) -> usize {
        self.entries()
            .iter()
            .filter(|(_, _, slot)| slot.is_some())
            .count()
    }

    pub(crate) fn wake_one(&mut self) {
        for (_, waker, slot) in self.entries() {
            if slot.is_none() && waker.wake() {
                break;
            }
        }
    }
}

pub(crate) fn wake_one_waiter(mut pop: impl FnMut() -> Option<Waker>) {
    while let Some(waker) = pop() {
        if waker.wake() {
            break;
        }
    }
}
