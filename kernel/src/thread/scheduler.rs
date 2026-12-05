// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Completely Fair Scheduler with virtual runtime, direct thread switching, and deadline-driven user preemption.

// TODO: Support CPU affinity and multiprocessor scheduling.

mod fair;
pub(super) use fair::Entity;
pub(super) use fair::Placement;

use core::sync::atomic::{AtomicBool, Ordering};

use spin::{Mutex, Once};

use super::{
    Handoff, Thread, ThreadError, ThreadKind, ThreadState, Wait, WaitOutcome,
    deadline::DeadlineQueue, ready::ReadyQueue,
};
use crate::hardware::{
    self,
    cpu::{InterruptGuard, InterruptState},
    execution::{Context, ContextStart, ContextTarget},
    timer::TimerError,
};

static EXIT_CHECK_NEEDED: AtomicBool = AtomicBool::new(false);
static DISPATCHER: Once<Context> = Once::new();
static STATE: Mutex<Scheduler> = Mutex::new(Scheduler {
    ready: ReadyQueue::new(),
    runnable: abi::system::RunnableIntegral {
        sample_ns: 0,
        integral: 0,
        runnable_count: 0,
    },
    live: None,
    reap: None,
    current: None,
    exiting: None,
    preemption_requested: false,
    preemption_deadline: None,
    quantum_deadline: None,
    timer_target: None,
    deadlines: DeadlineQueue::new(),
    min_vruntime: 0,
    yielded: None,
});

pub(super) struct Scheduler {
    ready: ReadyQueue,
    live: Option<Thread>,
    reap: Option<Thread>,
    pub current: Option<Thread>,
    exiting: Option<(Thread, usize)>,
    preemption_requested: bool,
    preemption_deadline: Option<u64>,
    quantum_deadline: Option<u64>,
    timer_target: Option<u64>,
    pub deadlines: DeadlineQueue,
    runnable: abi::system::RunnableIntegral,
    min_vruntime: i128,
    yielded: Option<u64>,
}

#[derive(Clone, Copy)]
pub(super) enum SuspendReason {
    Yield,
    Preempt,
    Block,
    Exit(usize),
}

struct PreparedSwitch {
    activate_task: Option<crate::task::Task>,
    target: ContextTarget,
    previous: ThreadState,
    executed: bool,
}

enum SuspendAction {
    Exited,
    Stay,
    Idle {
        departing_id: u64,
        ready: bool,
        was_runnable: bool,
        now: u64,
    },
    Switch {
        departing_id: u64,
        ready: bool,
        was_runnable: bool,
        now: u64,
        prepared: PreparedSwitch,
    },
}

/// # Safety
///
/// Initialization and scheduling must run on the same processor. The exception entry and monotonic timer must be initialized before threads start. The current stack must stay alive as the scheduling stack.
pub fn initialize() -> Result<(), ThreadError> {
    let _interrupts = InterruptGuard::new();
    let mut initialized = false;
    DISPATCHER.try_call_once(|| {
        let context = Context::new(ContextStart::Current)?;
        initialized = true;
        Ok::<_, ThreadError>(context)
    })?;
    if initialized {
        Ok(())
    } else {
        Err(ThreadError::AlreadyInitialized)
    }
}

pub(super) fn dispatcher() -> Result<&'static Context, ThreadError> {
    DISPATCHER.get().ok_or(ThreadError::NotInitialized)
}

pub(crate) fn start(thread: &Thread) -> Result<(), ThreadError> {
    let _interrupts = InterruptGuard::new();
    dispatcher()?;
    let mut scheduler = STATE.lock();
    scheduler.account_current(hardware::timer().now_ns()?);
    let mut data = thread.0.data.lock();
    if data.state != ThreadState::Created {
        return Err(ThreadError::InvalidState);
    }
    data.state = ThreadState::Ready;
    data.live_next = scheduler.live.take();
    drop(data);
    scheduler.live = Some(thread.clone());
    scheduler.change_runnable(true);
    scheduler.enqueue(thread.clone(), Placement::New);
    scheduler.sync_exit_check();
    Ok(())
}

pub fn current() -> Option<Thread> {
    let _interrupts = InterruptGuard::new();
    STATE.lock().current.clone()
}

pub fn yield_now() -> Result<(), ThreadError> {
    suspend(SuspendReason::Yield)
}

pub(super) fn set_weight(thread: &Thread, weight: u32) -> Result<(), ThreadError> {
    if weight == 0 {
        return Err(ThreadError::InvalidArgument);
    }
    change_scheduling(thread, |data| {
        data.scheduling.weight = weight;
        data.fair.set_weight(weight);
    })
}

pub(super) fn set_scheduling(
    thread: &Thread,
    value: abi::thread::Scheduling,
) -> Result<(), ThreadError> {
    if abi::thread::Scheduling::decode(value.encode()).ok() != Some(value) {
        return Err(ThreadError::InvalidArgument);
    }
    change_scheduling(thread, |data| {
        if data.scheduling.policy != value.policy || data.scheduling.priority != value.priority {
            data.rr_remaining = abi::thread::ROUND_ROBIN_QUANTUM_NS;
        }
        data.scheduling = value;
        data.fair.set_weight(value.weight);
    })
}

fn change_scheduling(
    thread: &Thread,
    change: impl FnOnce(&mut super::ThreadData),
) -> Result<(), ThreadError> {
    with_scheduler(|scheduler| {
        let data = thread.0.data.lock();
        if matches!(data.state, ThreadState::Dying(_) | ThreadState::Dead(_)) {
            return Err(ThreadError::InvalidState);
        }
        let queued = data.state == ThreadState::Ready;
        let was_realtime = data.scheduling.priority != 0;
        drop(data);
        if queued {
            scheduler.ready.remove(thread);
        }
        let mut data = thread.0.data.lock();
        change(&mut data);
        if was_realtime && data.scheduling.priority == 0 {
            data.fair.vruntime = scheduler.min_vruntime;
        }
        drop(data);
        if queued {
            scheduler.ready.restore(thread.clone());
        }
        scheduler.preemption_requested = true;
        Ok(())
    })
}

/// Requests rescheduling before returning to user mode; kernel execution is not switched out asynchronously.
pub fn request_preemption() -> Result<(), ThreadError> {
    dispatcher()?;
    with_scheduler(|scheduler| scheduler.preemption_requested = true);
    Ok(())
}

/// Sets a one-shot absolute deadline that is invalidated on switch-out; `None` cancels a request that has not yet expired.
pub fn set_preemption_deadline(deadline_ns: Option<u64>) -> Result<(), ThreadError> {
    dispatcher()?;
    with_scheduler(|scheduler| {
        let previous = scheduler.preemption_deadline;
        scheduler.preemption_deadline = deadline_ns;
        if let Err(error) = scheduler.arm_timer() {
            scheduler.preemption_deadline = previous;
            return Err(error);
        }
        Ok(())
    })
}

pub(super) fn preempt_if_requested() -> Result<(), ThreadError> {
    if !EXIT_CHECK_NEEDED.load(Ordering::Acquire) {
        return Ok(());
    }
    let _interrupts = InterruptGuard::new();
    let requested = {
        let now = hardware::timer().now_ns()?;
        let mut scheduler = STATE.lock();
        scheduler.account_current(now);
        let arm_result = scheduler.arm_timer_at(now);
        if let Err(error) = arm_result {
            scheduler.sync_exit_check();
            return Err(error);
        }
        let requested = if !scheduler.preemption_requested
            || !scheduler.current.as_ref().is_some_and(|thread| {
                matches!(thread.0.kind, ThreadKind::User(_))
                    && thread.0.data.lock().state == ThreadState::Running
            }) {
            false
        } else {
            scheduler.preemption_requested = false;
            true
        };
        scheduler.sync_exit_check();
        requested
    };
    if requested && let Err(error) = suspend(SuspendReason::Preempt) {
        with_scheduler(|scheduler| scheduler.preemption_requested = true);
        return Err(error);
    }
    Ok(())
}

pub(super) fn suspend(reason: SuspendReason) -> Result<(), ThreadError> {
    suspend_inner(reason, None, None, &mut None).map(|_| ())
}

pub(super) fn suspend_notifying(
    wait: &Wait,
    deadline: Option<u64>,
    notify: &mut Option<Handoff>,
) -> Result<Option<WaitOutcome>, ThreadError> {
    suspend_inner(SuspendReason::Block, Some(wait), deadline, notify)
}

fn suspend_inner(
    reason: SuspendReason,
    wait: Option<&Wait>,
    deadline: Option<u64>,
    notify: &mut Option<Handoff>,
) -> Result<Option<WaitOutcome>, ThreadError> {
    let _interrupts = InterruptGuard::new();
    let (dispatcher, action) = {
        let mut scheduler = STATE.lock();
        if let Some(wait) = wait
            && let Some(outcome) = wait.completed_before_suspend(&mut scheduler, deadline)?
        {
            return Ok(Some(outcome));
        }
        let dispatcher = dispatcher()?;
        let (kernel_window, arm_timer) = scheduler.validate_suspend(reason)?;
        let action = if kernel_window {
            if arm_timer {
                scheduler.arm_timer()?;
            }
            drop(scheduler);
            // Open a brief interrupt window between kernel thread slices so pending interrupts can fire.
            hardware::cpu().restore_interrupts(InterruptState::Enabled);
            hardware::cpu().disable_interrupts();
            STATE.lock().plan_suspend(reason, deadline, notify)?
        } else {
            scheduler.plan_suspend(reason, deadline, notify)?
        };
        (dispatcher, action)
    };
    match action {
        SuspendAction::Stay => {}
        SuspendAction::Exited => {
            // SAFETY: Interrupts are disabled, no locks are held, and `STATE.exiting` retains the departing context and stack until the dispatcher reclaims them.
            dispatcher.switch_from_current()?;
        }
        SuspendAction::Idle {
            departing_id,
            ready,
            was_runnable,
            now,
        } => {
            // SAFETY: Interrupts are disabled, no locks are held, and `STATE.live` retains the departing context and stack.
            if let Err(error) = dispatcher.switch_from_current() {
                abort_to_departing(departing_id, ready, was_runnable, now);
                return Err(error.into());
            }
        }
        SuspendAction::Switch {
            departing_id,
            ready,
            was_runnable,
            now,
            prepared,
        } => {
            if let Err(error) = execute_switch(prepared) {
                abort_to_departing(departing_id, ready, was_runnable, now);
                return Err(error);
            }
        }
    }
    Ok(None)
}

pub fn run_ready() -> Result<(), ThreadError> {
    run_ready_inner(true)
}

fn run_ready_inner(restore_kernel: bool) -> Result<(), ThreadError> {
    let _interrupts = InterruptGuard::new();
    dispatcher()?;
    {
        let mut scheduler = STATE.lock();
        if scheduler.current.is_some() || scheduler.exiting.is_some() {
            return Err(ThreadError::InvalidState);
        }
        scheduler.arm_timer()?;
    }
    let result = loop {
        let step = dispatch_from_idle();
        reclaim_exiting();
        match step {
            Ok(true) => {
                STATE.lock().arm_timer()?;
                // The Thread state has been committed and resources reclaimed; no lock is held here.
                hardware::cpu().restore_interrupts(InterruptState::Enabled);
                hardware::cpu().disable_interrupts();
            }
            Ok(false) => break Ok(()),
            Err(error) => break Err(error),
        }
    };
    if restore_kernel {
        restore_kernel_space();
    }
    result
}

fn dispatch_from_idle() -> Result<bool, ThreadError> {
    let prepared = {
        let scheduler = STATE.lock();
        if scheduler.current.is_some() {
            return Err(ThreadError::InvalidState);
        }
        if scheduler.ready.first().is_none() {
            return Ok(false);
        }
        drop(scheduler);
        hardware::execution().validate_switch()?;
        let now = hardware::timer().now_ns()?;
        let mut scheduler = STATE.lock();
        let Some(next) = scheduler.pop_next() else {
            return Ok(false);
        };
        scheduler.prepare_switch(next, now)?
    };
    execute_switch(prepared)?;
    Ok(true)
}

fn execute_switch(mut prepared: PreparedSwitch) -> Result<(), ThreadError> {
    let result = prepared
        .activate_task
        .take()
        .map_or(Ok(()), |task| task.activate())
        .and_then(|()| {
            // SAFETY: Interrupts are disabled, no locks are held, the departing context and stack remain retained, and `STATE.current` retains the target context and stack.
            prepared.target.switch_from_current().map_err(Into::into)
        });
    if let Err(error) = result {
        rollback_prepared_switch(prepared.previous, prepared.executed);
        return Err(error);
    }
    Ok(())
}

#[cold]
fn rollback_prepared_switch(previous: ThreadState, executed: bool) {
    let mut scheduler = STATE.lock();
    let thread = scheduler.current.take().expect("missing current thread");
    let mut data = thread.0.data.lock();
    data.resources
        .as_mut()
        .expect("missing thread resources")
        .executed = executed;
    data.state = previous;
    data.dispatched_ns = None;
    drop(data);
    scheduler.ready.restore(thread);
    scheduler.quantum_deadline = None;
    let _ = scheduler.arm_timer();
    scheduler.sync_exit_check();
}

#[cold]
fn abort_to_departing(departing_id: u64, ready: bool, was_runnable: bool, now: u64) {
    let task = {
        let mut scheduler = STATE.lock();
        let departing = scheduler.restore_departing(departing_id, ready, was_runnable, now);
        let task = departing
            .task()
            .map(|own| departing.active_space_task(&own));
        scheduler.current = Some(departing);
        let _ = scheduler.arm_timer_at(now);
        scheduler.sync_exit_check();
        task
    };
    if let Some(task) = task {
        let _ = task.activate();
    }
}

fn reclaim_exiting() {
    loop {
        let exiting = STATE.lock().exiting.take();
        let Some((thread, status)) = exiting else {
            break;
        };
        thread.cleanup_restricted(false);
        let resources = thread
            .0
            .data
            .lock()
            .resources
            .take()
            .expect("missing exiting thread resources");
        drop(resources);
        crate::task::thread_exited(&thread, status);
        with_scheduler(|scheduler| scheduler.finish_exit(&thread, status));
        thread.wake_waiters();
        reap_terminated();
        crate::task::reclaim_finished();
    }
}

fn restore_kernel_space() {
    if let Some(manager) = crate::memory::try_manager() {
        let kernel = manager.kernel_address_space();
        if manager
            .active_root()
            .is_some_and(|active| active != kernel.root())
        {
            kernel
                .activate()
                .expect("failed to restore kernel address space");
        }
    }
}

pub(crate) fn timer_interrupt() -> Result<(), ThreadError> {
    let _interrupts = InterruptGuard::new();
    dispatcher()?;
    hardware::timer().acknowledge()?;
    let now = hardware::timer().now_ns()?;
    crate::ipc::timer_interrupt(now);
    let mut scheduler = STATE.lock();
    scheduler.account_current(now);
    scheduler.timer_target = None;
    while let Some(thread) = scheduler.deadlines.pop_due(now) {
        let generation = thread.0.data.lock().wait.as_ref().unwrap().generation;
        scheduler.finish_wait(&thread, generation, WaitOutcome::TimedOut);
    }
    if scheduler
        .preemption_deadline
        .is_some_and(|deadline| deadline <= now)
    {
        scheduler.preemption_deadline = None;
        scheduler.preemption_requested = true;
    }
    if scheduler
        .quantum_deadline
        .is_some_and(|deadline| deadline <= now)
    {
        scheduler.quantum_deadline = None;
        scheduler.preemption_requested = true;
    }
    if let Some(current) = scheduler.current.as_ref() {
        current.check_restricted_deadline(now);
    }
    let result = scheduler.arm_timer_at(now);
    scheduler.sync_exit_check();
    result
}

pub(crate) fn refresh_timer() -> Result<(), ThreadError> {
    with_scheduler(|scheduler| scheduler.arm_timer())
}

/// Takes one snapshot of runnable time and count under the scheduler lock.
pub fn runnable_integral() -> Result<abi::system::RunnableIntegral, ThreadError> {
    with_scheduler(|scheduler| {
        scheduler.account_runnable(hardware::timer().now_ns()?);
        Ok(scheduler.runnable)
    })
}

pub fn run() -> ! {
    loop {
        run_ready_inner(false)
            .unwrap_or_else(|error| panic!("failed to schedule thread: {error:?}"));
        let _interrupts = InterruptGuard::new();
        if STATE.lock().ready.first().is_none() {
            hardware::cpu().idle_until_interrupt();
        }
    }
}

pub(super) extern "C" fn enter(_: usize) -> ! {
    let (entry, argument) = {
        let scheduler = STATE.lock();
        let thread = scheduler.current.as_ref().expect("missing current thread");
        match thread.0.kind {
            ThreadKind::Kernel { entry, argument } => (entry, argument),
            ThreadKind::User(_) => unreachable!("user thread entered kernel entry"),
        }
    };
    let status = entry(argument);
    exit(status)
}

/// Terminates the current Thread without unwinding the current stack; local resources that need dropping must be released before calling.
pub fn exit(status: usize) -> ! {
    suspend(SuspendReason::Exit(status))
        .unwrap_or_else(|error| panic!("failed to exit thread: {error:?}"));
    panic!("exited thread resumed")
}

pub(crate) fn terminate(thread: &Thread, status: usize) {
    with_scheduler(|scheduler| {
        let mut data = thread.0.data.lock();
        let previous = data.state;
        if matches!(previous, ThreadState::Dying(_) | ThreadState::Dead(_)) {
            return;
        }
        let initial = data
            .resources
            .as_ref()
            .is_some_and(|resources| !resources.executed);
        data.state = ThreadState::Dying(status);
        drop(data);
        if matches!(previous, ThreadState::Ready | ThreadState::Running) {
            scheduler.change_runnable(false);
        }
        scheduler.cancel_wait(thread);
        if previous == ThreadState::Created || initial {
            if previous == ThreadState::Ready {
                scheduler.ready.remove(thread);
            }
            if previous != ThreadState::Created {
                scheduler.remove_live(thread);
            }
            thread.0.data.lock().reap_next = scheduler.reap.take();
            scheduler.reap = Some(thread.clone());
        } else if previous == ThreadState::Blocked {
            scheduler.enqueue(thread.clone(), Placement::Wake);
        }
    });
}

pub(crate) fn suspend_interrupted(thread: &Thread, generation: u64) -> Result<(), ThreadError> {
    with_scheduler(|scheduler| {
        let mut data = thread.0.data.lock();
        if data.state != ThreadState::Ready || data.trapped.is_some() {
            return Err(ThreadError::InvalidState);
        }
        data.generation = generation;
        data.trapped = Some(generation);
        data.state = ThreadState::Blocked;
        drop(data);
        scheduler.change_runnable(false);
        scheduler.ready.remove(thread);
        Ok(())
    })
}

pub(crate) fn reap_terminated() {
    loop {
        let next = with_scheduler(|scheduler| {
            let thread = scheduler.reap.take()?;
            let mut data = thread.0.data.lock();
            scheduler.reap = data.reap_next.take();
            let ThreadState::Dying(status) = data.state else {
                unreachable!("invalid reap state");
            };
            let resources = data
                .resources
                .take()
                .expect("missing cancelled thread resources");
            drop(data);
            Some((thread, resources, status))
        });
        let Some((thread, resources, status)) = next else {
            break;
        };
        thread.cleanup_restricted(false);
        drop(resources);
        crate::task::thread_exited(&thread, status);
        with_scheduler(|scheduler| scheduler.finish_exit(&thread, status));
        thread.wake_waiters();
    }
}

pub(super) fn with_scheduler<T>(action: impl FnOnce(&mut Scheduler) -> T) -> T {
    let _interrupts = InterruptGuard::new();
    let mut scheduler = STATE.lock();
    if let Ok(now) = hardware::timer().now_ns() {
        scheduler.account_current(now);
    }
    let result = action(&mut scheduler);
    scheduler.sync_exit_check();
    result
}

impl Scheduler {
    fn validate_suspend(&self, reason: SuspendReason) -> Result<(bool, bool), ThreadError> {
        let thread = self.current.as_ref().ok_or(ThreadError::InvalidState)?;
        let data = thread.0.data.lock();
        if matches!(data.state, ThreadState::Dying(_)) && !matches!(reason, SuspendReason::Exit(_))
        {
            return Err(ThreadError::Terminated);
        }
        if !matches!(data.state, ThreadState::Running | ThreadState::Dying(_))
            || self.exiting.is_some()
        {
            return Err(ThreadError::InvalidState);
        }
        hardware::execution().validate_switch()?;
        let kernel_window = thread.task_ref().is_none()
            && !matches!(reason, SuspendReason::Exit(_))
            && !matches!(data.state, ThreadState::Dying(_));
        let arm_timer = kernel_window
            && (self.deadlines.next_deadline().is_some()
                || self.preemption_deadline.is_some()
                || crate::ipc::next_timer_deadline().is_some());
        Ok((kernel_window, arm_timer))
    }

    fn plan_suspend(
        &mut self,
        reason: SuspendReason,
        deadline: Option<u64>,
        notify: &mut Option<Handoff>,
    ) -> Result<SuspendAction, ThreadError> {
        let now = hardware::timer().now_ns()?;
        self.account_current(now);
        if let Some(deadline) = deadline {
            let thread = self
                .current
                .as_ref()
                .expect("missing current thread")
                .clone();
            let data = thread.0.data.lock();
            let generation = data
                .wait
                .as_ref()
                .filter(|wait| data.state == ThreadState::Running && wait.outcome.is_none())
                .map(|wait| wait.generation);
            drop(data);
            if let Some(generation) = generation {
                if deadline <= now {
                    self.finish_wait(&thread, generation, WaitOutcome::TimedOut);
                } else {
                    // Register only when committing an actual block, under the same scheduler lock.
                    self.deadlines.insert(thread, deadline);
                }
            }
        }
        let thread = self.current.take().expect("missing current thread");
        let departing_id = thread.id();
        let Some((ready, was_runnable)) = self.commit_suspend(thread, reason) else {
            if let Some(waker) = notify.take() {
                self.finish_handoff(&waker, true);
            }
            return Ok(SuspendAction::Exited);
        };
        let preferred = notify.take().and_then(|waker| {
            if self.finish_handoff(&waker, false) {
                self.place_woken(waker.thread());
                Some(waker.thread().clone())
            } else {
                None
            }
        });
        let next = if let Some(preferred) = preferred {
            let first = self.ready.first();
            if first.is_none_or(|first| super::ready::precedes(&preferred, first)) {
                Some(preferred)
            } else {
                self.ready.push(preferred);
                self.pop_next()
            }
        } else {
            self.pop_next()
        };
        let Some(next) = next else {
            if let Err(error) = self.arm_timer_at(now) {
                self.current = Some(self.restore_departing(departing_id, ready, was_runnable, now));
                return Err(error);
            }
            return Ok(SuspendAction::Idle {
                departing_id,
                ready,
                was_runnable,
                now,
            });
        };
        if next.id() == departing_id {
            let mut data = next.0.data.lock();
            if data.state == ThreadState::Ready {
                data.state = ThreadState::Running;
            }
            data.fair.slice_start = data.cpu_ns;
            data.dispatched_ns = Some(now);
            drop(data);
            self.current = Some(next);
            self.arm_timer_at(now)?;
            return Ok(SuspendAction::Stay);
        }
        let prepared = match self.prepare_switch(next, now) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.current = Some(self.restore_departing(departing_id, ready, was_runnable, now));
                return Err(error);
            }
        };
        Ok(SuspendAction::Switch {
            departing_id,
            ready,
            was_runnable,
            now,
            prepared,
        })
    }

    fn commit_suspend(
        &mut self,
        thread: Thread,
        mut reason: SuspendReason,
    ) -> Option<(bool, bool)> {
        self.preemption_requested = false;
        self.preemption_deadline = None;
        self.quantum_deadline = None;
        let mut data = thread.0.data.lock();
        data.dispatched_ns = None;
        let was_runnable = data.state == ThreadState::Running;
        if let ThreadState::Dying(status) = data.state {
            reason = SuspendReason::Exit(status);
        }
        if let SuspendReason::Exit(status) = reason {
            data.state = ThreadState::Dying(status);
            data.wait = None;
            drop(data);
            if was_runnable {
                self.change_runnable(false);
            }
            self.remove_live(&thread);
            self.exiting = Some((thread, status));
            return None;
        }
        let ready = match reason {
            SuspendReason::Yield | SuspendReason::Preempt => true,
            SuspendReason::Block => data
                .wait
                .as_ref()
                .is_some_and(|wait| wait.outcome.is_some()),
            SuspendReason::Exit(_) => unreachable!(),
        };
        data.state = if ready {
            ThreadState::Ready
        } else {
            ThreadState::Blocked
        };
        let realtime = data.scheduling.priority != 0;
        let rotate = realtime
            && (matches!(reason, SuspendReason::Yield | SuspendReason::Block)
                || data.rr_remaining == 0);
        drop(data);
        if !ready && was_runnable {
            self.change_runnable(false);
        }
        if ready {
            if !realtime && matches!(reason, SuspendReason::Yield) {
                self.yielded = Some(thread.id());
            }
            self.enqueue(
                thread,
                if rotate {
                    Placement::Wake
                } else {
                    Placement::Requeue
                },
            );
        }
        self.update_min_vruntime();
        Some((ready, was_runnable))
    }

    #[cold]
    fn restore_departing(
        &mut self,
        departing_id: u64,
        ready: bool,
        was_runnable: bool,
        now: u64,
    ) -> Thread {
        let mut cursor = self.live.clone();
        while let Some(thread) = cursor {
            if thread.id() == departing_id {
                if ready {
                    self.ready.remove(&thread);
                    if self.yielded == Some(departing_id) {
                        self.yielded = None;
                    }
                } else if was_runnable {
                    self.change_runnable(true);
                }
                let mut data = thread.0.data.lock();
                if was_runnable {
                    data.state = ThreadState::Running;
                }
                data.dispatched_ns = Some(now);
                drop(data);
                return thread;
            }
            cursor = thread.0.data.lock().live_next.clone();
        }
        panic!("missing departing thread");
    }

    fn pop_next(&mut self) -> Option<Thread> {
        self.preemption_requested = false;
        let mut thread = self.ready.pop()?;
        if self.yielded.take() == Some(thread.id()) && self.ready.count != 0 {
            let other = self.ready.pop().unwrap();
            self.ready.restore(thread);
            thread = other;
        }
        Some(thread)
    }

    fn prepare_switch(&mut self, thread: Thread, now: u64) -> Result<PreparedSwitch, ThreadError> {
        let activate_task = match &thread.0.kind {
            ThreadKind::User(task) => {
                let space_task = thread.active_space_task(task);
                (!space_task.is_active_space()).then_some(space_task)
            }
            _ => None,
        };
        let (target, previous, executed) = {
            let mut data = thread.0.data.lock();
            let previous = data.state;
            assert!(matches!(
                previous,
                ThreadState::Ready | ThreadState::Dying(_)
            ));
            if previous == ThreadState::Ready {
                data.state = ThreadState::Running;
            }
            data.fair.slice_start = data.cpu_ns;
            let resources = data.resources.as_mut().expect("missing thread resources");
            let executed = core::mem::replace(&mut resources.executed, true);
            let target = resources.context.target();
            data.dispatched_ns = Some(now);
            (target, previous, executed)
        };
        self.current = Some(thread);
        if let Err(error) = self.arm_timer_at(now) {
            let thread = self.current.take().expect("missing current thread");
            let mut data = thread.0.data.lock();
            data.resources
                .as_mut()
                .expect("missing thread resources")
                .executed = executed;
            data.state = previous;
            data.dispatched_ns = None;
            drop(data);
            self.ready.restore(thread);
            self.quantum_deadline = None;
            self.sync_exit_check();
            return Err(error);
        }
        self.sync_exit_check();
        Ok(PreparedSwitch {
            activate_task,
            target,
            previous,
            executed,
        })
    }

    fn arm_timer(&mut self) -> Result<(), ThreadError> {
        let now = hardware::timer().now_ns()?;
        self.account_current(now);
        self.arm_timer_at(now)
    }

    fn arm_timer_at(&mut self, now: u64) -> Result<(), ThreadError> {
        let timer = hardware::timer();
        self.refresh_slice(now);
        let target = match (self.deadlines.next_deadline(), self.preemption_deadline) {
            (Some(wait), Some(preemption)) => Some(wait.min(preemption)),
            (wait, preemption) => wait.or(preemption),
        };
        let target = match (target, self.quantum_deadline) {
            (Some(wait), Some(quantum)) => Some(wait.min(quantum)),
            (wait, quantum) => wait.or(quantum),
        };
        let target = match (target, crate::ipc::next_timer_deadline()) {
            (Some(thread), Some(ipc)) => Some(thread.min(ipc)),
            (thread, ipc) => thread.or(ipc),
        };
        let restricted = self
            .current
            .as_ref()
            .and_then(|thread| thread.restricted_deadline());
        let target = match (target, restricted) {
            (Some(other), Some(restricted)) => Some(other.min(restricted)),
            (other, restricted) => other.or(restricted),
        };
        // Do not rearm for the same target, to avoid clearing an already-pending timer interrupt.
        if target == self.timer_target {
            self.sync_exit_check();
            return Ok(());
        }
        let Some(target) = target else {
            let result = timer.cancel();
            if result.is_ok() {
                self.timer_target = None;
            }
            self.sync_exit_check();
            return result.map_err(Into::into);
        };
        let mut deadline = target.max(now);
        loop {
            match timer.set_deadline(deadline) {
                // Time a long deadline in segments so that intermediate interrupts do not complete a wait that has not yet expired.
                Err(TimerError::DeadlineOutOfRange) if deadline > now => {
                    deadline = now + (deadline - now) / 2;
                }
                result => {
                    if result.is_ok() {
                        self.timer_target = Some(target);
                    }
                    self.sync_exit_check();
                    result?;
                    return Ok(());
                }
            }
        }
    }

    fn remove_live(&mut self, target: &Thread) {
        let mut previous: Option<Thread> = None;
        let mut cursor = self.live.clone();
        while let Some(thread) = cursor {
            let next = thread.0.data.lock().live_next.clone();
            if thread.same(target) {
                if let Some(previous) = previous {
                    previous.0.data.lock().live_next = next;
                } else {
                    self.live = next;
                }
                thread.0.data.lock().live_next = None;
                return;
            }
            previous = Some(thread);
            cursor = next;
        }
        panic!("missing live thread");
    }
}

impl Scheduler {
    fn sync_exit_check(&self) {
        let needed = self.preemption_requested
            || self.preemption_deadline.is_some()
            || (self.ready.count > 0 && self.quantum_deadline.is_none());
        EXIT_CHECK_NEEDED.store(needed, Ordering::Release);
    }

    fn account_runnable(&mut self, now: u64) {
        let elapsed = now.saturating_sub(self.runnable.sample_ns);
        self.runnable.integral = self
            .runnable
            .integral
            .saturating_add(u128::from(self.runnable.runnable_count) * u128::from(elapsed));
        self.runnable.sample_ns = now;
    }

    pub(super) fn change_runnable(&mut self, added: bool) {
        self.account_runnable(
            hardware::timer()
                .now_ns()
                .expect("runnable transition without monotonic time"),
        );
        self.runnable.runnable_count = if added {
            self.runnable
                .runnable_count
                .checked_add(1)
                .expect("runnable count overflow")
        } else {
            self.runnable
                .runnable_count
                .checked_sub(1)
                .expect("runnable count underflow")
        };
    }
}
