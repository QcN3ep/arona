// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Startup, inline Restricted Mode scheduler, and asynchronous event handling for the Linux service.

mod events;
mod load;
mod loading;

use alloc::{
    collections::{BTreeMap, BTreeSet},
    rc::{Rc, Weak},
    vec::Vec,
};
use core::cell::RefCell;
use fs::ReadAt;
use runtime::{
    Channel, Handle, Port, Reply, Rights, Task,
    ipc::{Message, PEER_CLOSED, PortPacket, READABLE, ReceivedMessage, WaitItem, WaitMode},
    restricted::{RestrictedExitKind, RestrictedTrapState},
    trap::UserState,
};

use crate::{
    Error, Services,
    elf::Machine,
    file::terminal::Terminal,
    memory,
    process::{EnterMode, Process, Shared, namespace::PidNamespace, signal::delivery},
    protocol,
};
use events::{Events, Owner};
use loading::Loading;

const KEY_CONTROL: u64 = 1;
const KEY_SAMPLER: u64 = 3;
const SLICE_NS: u64 = 5_000_000;

pub const REQUIRED_RIGHTS: Rights = runtime::process::REQUIRED_RIGHTS
    .union(Rights::CREATE_TASK)
    .union(Rights::CREATE_THREAD)
    .union(Rights::CREATE_CHANNEL)
    .union(Rights::CREATE_EVENT)
    .union(Rights::CREATE_PORT)
    .union(Rights::CREATE_TIMER)
    .union(Rights::MANAGE_RESTRICTED);

struct Running<'a> {
    process: Process<'a>,
    reply: Option<Handle<Reply>>,
}

struct Picked {
    pid: usize,
    tid: usize,
    index: usize,
    policy: i32,
    has_other_runnable: bool,
}

struct Guests<'a> {
    loading: Vec<Loading<'a>>,
    running: BTreeMap<usize, Running<'a>>,
    terminals: BTreeMap<u64, Weak<Terminal>>,
    terminal_ready: BTreeSet<u64>,
    loading_ready: BTreeSet<u64>,
    next_loading: u64,
    events: Events,
    deadlines: BTreeMap<usize, u64>,
    by_deadline: BTreeSet<(u64, usize)>,
    control_ready: bool,
    sampler_ready: bool,
    broad_pids: BTreeSet<usize>,
    runnable_pids: BTreeSet<usize>,
    min_deadline: Option<u64>,
}

struct LoopContext<'a, 'b> {
    task: &'a Handle<Task>,
    control: &'b Handle<Channel>,
    event_port: &'b Rc<Handle<Port>>,
    files: &'b fs::Client<'a>,
    machine: Machine,
    services: &'b Services<'a>,
    shared: &'b Shared<'a>,
}

struct Service<'a> {
    files: fs::Client<'a>,
    machine: Machine,
    services: Services<'a>,
    sampler: Option<load::Sampler>,
    event_port: Rc<Handle<Port>>,
    shared: Shared<'a>,
}

pub fn run(task: &Handle<Task>, control: Handle<Channel>) -> Result<(), Error> {
    let mut service = initialize(task, &control)?;
    let ctx = LoopContext {
        task,
        control: &control,
        event_port: &service.event_port,
        files: &service.files,
        machine: service.machine,
        services: &service.services,
        shared: &service.shared,
    };
    serve(&ctx, &mut service.sampler)
}

fn initialize<'a>(task: &'a Handle<Task>, control: &Handle<Channel>) -> Result<Service<'a>, Error> {
    let native = native_resources(control.receive(WaitMode::Forever)?)?;
    let mut startup = control.receive(WaitMode::Forever)?;
    let reply = startup.take_reply().ok_or(Error::InvalidRequest)?;
    let (files, machine, mut services) = match bootstrap(task, startup) {
        Ok(files) => files,
        Err(error) => {
            reply_error(reply, error)?;
            return Err(error);
        }
    };
    services.system = native.system;
    services.generator = native.generator;
    services.initialize(task)?;
    let sampler = services
        .system
        .as_ref()
        .map(|system| load::Sampler::new(task, system))
        .transpose()?;
    let event_port = Rc::new(task.port(Rights::READ | Rights::WRITE | Rights::WAIT)?);
    event_port.bind(control, KEY_CONTROL, READABLE | PEER_CLOSED, false)?;
    if let Some(sampler) = &sampler {
        event_port.bind(sampler.event(), KEY_SAMPLER, 1, false)?;
    }
    let vdso = Rc::new(crate::vdso::Vdso::new(task, machine)?);
    services.realtime.attach_vdso(Rc::clone(&vdso));
    let shared = Shared {
        namespace: Rc::new(PidNamespace::with_port(
            Rc::clone(&event_port),
            services.realtime.clone(),
        )),
        shm: Rc::new(RefCell::new(crate::shm::Table::new(
            services.realtime.clone(),
        ))),
        mappings: Rc::default(),
        executables: Rc::default(),
        vdso,
        stat_cache: Rc::new(RefCell::new(crate::vfs::StatCache::new())),
        loopback: Rc::new(RefCell::new(crate::file::loopback::Table::default())),
        loops: Rc::default(),
        uts: Rc::default(),
    };
    reply.send(&mut Message::new(0, &[])?)?;
    Ok(Service {
        files,
        machine,
        services,
        sampler,
        event_port,
        shared,
    })
}

struct SchedulerState {
    last: Option<(usize, usize)>,
    slice_deadline: u64,
    rotate: bool,
    steps: u32,
}

fn serve<'a>(ctx: &LoopContext<'a, '_>, sampler: &mut Option<load::Sampler>) -> Result<(), Error> {
    let mut guests = Guests::new(ctx);
    let mut state = SchedulerState {
        last: None,
        slice_deadline: 0,
        rotate: false,
        steps: 0,
    };
    let mut trap_state = RestrictedTrapState::empty();
    loop {
        if let Some(picked) = guests.pick_runnable(state.last, state.rotate) {
            state.rotate = false;
            state.last = Some((picked.pid, picked.tid));
            if state.slice_deadline == 0 {
                state.slice_deadline = next_slice()?;
            }
            let interrupted =
                step_restricted(&mut guests, &picked, ctx, &mut state, &mut trap_state)?;
            state.steps = state.steps.wrapping_add(1);
            if (interrupted || (state.steps & 63) == 0)
                && !poll_events(&mut guests, ctx, sampler, false)?
            {
                return Ok(());
            }
            continue;
        }
        state.last = None;
        state.slice_deadline = 0;
        if !poll_events(&mut guests, ctx, sampler, true)? {
            return Ok(());
        }
    }
}

fn step_restricted<'a>(
    guests: &mut Guests<'a>,
    picked: &Picked,
    ctx: &LoopContext<'a, '_>,
    sched: &mut SchedulerState,
    trap_state: &mut RestrictedTrapState,
) -> Result<bool, Error> {
    let Some(running) = guests.running.get_mut(&picked.pid) else {
        return Ok(false);
    };
    if running.process.signals.borrow().stopped
        || delivery::next(&running.process, picked.index).is_some()
    {
        delivery::poll(&mut running.process, picked.index)?;
        running.process.reap_exited_threads()?;
        guests.sync_pid(picked.pid)?;
        guests.refresh_runnable(picked.pid);
        guests.finish_if_exited(picked.pid, ctx.task)?;
        return Ok(false);
    }
    let Some(enter_mode) = running.process.threads[picked.index].next_enter.take() else {
        return Ok(false);
    };
    running
        .process
        .fast_filter
        .sync(&running.process, picked.index);
    let task_tag = running.process.address_space.task_tag();
    let use_slice = picked.has_other_runnable && picked.policy != 1;
    let enter_deadline = match (guests.min_deadline, use_slice) {
        (Some(min), true) => Some(min.min(sched.slice_deadline)),
        (Some(min), false) => Some(min),
        (None, true) => Some(sched.slice_deadline),
        (None, false) => None,
    };
    let start_ns = runtime::thread::now_ns().unwrap_or(0);
    let restricted = &running.process.threads[picked.index].restricted;
    let enter_result = match &enter_mode {
        EnterMode::Full(state) => {
            restricted.enter_full(state, trap_state, enter_deadline, Some(ctx.event_port))
        }
        EnterMode::Reply(value) => {
            restricted.enter_reply(*value, trap_state, enter_deadline, Some(ctx.event_port))
        }
        EnterMode::Resume => {
            restricted.enter_resume(trap_state, enter_deadline, Some(ctx.event_port))
        }
    };
    let end_ns = runtime::thread::now_ns().unwrap_or(start_ns);
    let elapsed = end_ns.saturating_sub(start_ns);
    let cpu = &running.process.threads[picked.index].cpu_ns;
    cpu.set(cpu.get().saturating_add(elapsed));
    match enter_result {
        Ok(outcome) => {
            memory::set_attached_task(if outcome.attached { task_tag } else { 0 });
            match outcome.kind {
                RestrictedExitKind::Trap => {
                    let user_state = UserState::from_general(trap_state.general.clone());
                    running.process.trap_restricted(
                        picked.index,
                        trap_state.info,
                        user_state,
                        ctx.files,
                        ctx.services,
                    )?;
                    if let Some(thread) = running.process.threads.get_mut(picked.index)
                        && core::mem::take(&mut thread.yielded)
                    {
                        if picked.has_other_runnable {
                            sched.rotate = true;
                        } else {
                            let _ = runtime::thread::yield_now();
                        }
                    }
                    if use_slice && end_ns >= sched.slice_deadline {
                        sched.rotate = true;
                        sched.slice_deadline = next_slice()?;
                    }
                    if finish_step(guests, picked.pid, ctx)? {
                        sched.rotate = true;
                    }
                    Ok(false)
                }
                RestrictedExitKind::Interrupted => {
                    running
                        .process
                        .fast_filter
                        .sync_cursor_back(&running.process);
                    running.process.threads[picked.index].next_enter = Some(EnterMode::Resume);
                    if use_slice && end_ns >= sched.slice_deadline {
                        sched.rotate = true;
                        sched.slice_deadline = next_slice()?;
                    }
                    guests.expire_deadlines(ctx.shared)?;
                    guests.drain_woken(ctx.shared, ctx.files, ctx.services, ctx.task, false)?;
                    Ok(true)
                }
            }
        }
        Err(runtime::Error::Kernel(
            runtime::KernelError::InvalidArgument | runtime::KernelError::BadAddress,
        )) => {
            delivery::terminate(&mut running.process, 11)?;
            running.process.poll(ctx.files, ctx.services)?;
            guests.refresh_runnable(picked.pid);
            guests.finish_if_exited(picked.pid, ctx.task)?;
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

fn finish_step<'a>(
    guests: &mut Guests<'a>,
    pid: usize,
    ctx: &LoopContext<'a, '_>,
) -> Result<bool, Error> {
    let adopted = guests.adopt_children(pid)?;
    guests.sync_pid(pid)?;
    guests.refresh_runnable(pid);
    if !ctx.shared.namespace.ptys_empty() {
        ctx.shared.namespace.poll_terminals();
    }
    guests.expire_deadlines(ctx.shared)?;
    let exited = guests.finish_if_exited(pid, ctx.task)?;
    guests.drain_woken(ctx.shared, ctx.files, ctx.services, ctx.task, false)?;
    Ok(exited || adopted)
}

fn poll_events<'a>(
    guests: &mut Guests<'a>,
    ctx: &LoopContext<'a, '_>,
    sampler: &mut Option<load::Sampler>,
    allow_block: bool,
) -> Result<bool, Error> {
    drain_port(ctx.event_port, guests, ctx.shared)?;
    guests.expire_deadlines(ctx.shared)?;
    if core::mem::take(&mut guests.sampler_ready)
        && let Some(sampler) = sampler
    {
        sampler.poll(ctx.services.system.as_ref().unwrap(), &ctx.services.loads)?;
    }
    let mut progress = poll_terminals(guests, ctx.shared)?;
    progress |= poll_loading(guests, ctx)?;
    progress |= guests.drain_woken(ctx.shared, ctx.files, ctx.services, ctx.task, true)?;
    if core::mem::take(&mut guests.control_ready) {
        match drain_control(ctx.control, ctx.task, ctx.files, guests)? {
            ControlOutcome::Closed => return Ok(false),
            ControlOutcome::Progress => progress = true,
            ControlOutcome::Idle => {}
        }
    }
    if allow_block && !progress && !guests.has_any_runnable() {
        wait_events(ctx.event_port, guests, ctx.shared)?;
    }
    Ok(true)
}

fn bootstrap(
    task: &Handle<Task>,
    mut startup: ReceivedMessage,
) -> Result<(fs::Client<'_>, Machine, Services<'_>), Error> {
    let (flags, reserved) = match startup.words() {
        [flags, reserved] if flags & !63 == 0 && *reserved <= u64::from(u32::MAX) + 1 => {
            (*flags, *reserved)
        }
        _ => return Err(Error::InvalidRequest),
    };
    if startup.tag != protocol::START || startup.handles().len() != 1 + flags.count_ones() as usize
    {
        return Err(Error::InvalidRequest);
    }
    let channel = startup
        .take_handle(0)
        .unwrap()
        .downcast()
        .map_err(|_| Error::InvalidRequest)?;
    let files = fs::Client::from_channel(task, channel);
    let deadline = runtime::thread::now_ns()?
        .checked_add(10_000_000_000)
        .ok_or(Error::InvalidRequest)?;
    files.set_foreign_mounts(&[b"/dev", b"/proc", b"/sys"], deadline)?;
    let native = files.open("/bin/linux", deadline)?;
    let mut header = [0; 64];
    native.read_exact_at(0, &mut header)?;
    let machine = Machine::from_header(&header)?;
    let mut services = Services::default();
    if flags & 1 != 0 {
        services.clock = Some(devmgr::rtc::Session::from_channel(
            startup
                .take_handle(0)
                .unwrap()
                .downcast()
                .map_err(|_| Error::InvalidRequest)?,
        )?);
    }
    if flags & 2 != 0 {
        services.entropy = Some(devmgr::rng::Session::from_channel(
            task,
            startup
                .take_handle(0)
                .unwrap()
                .downcast()
                .map_err(|_| Error::InvalidRequest)?,
        )?);
    }
    if flags & 4 != 0 {
        services.net = Some(Rc::new(
            net::Client::from_channel(
                task,
                startup
                    .take_handle(0)
                    .unwrap()
                    .downcast()
                    .map_err(|_| Error::InvalidRequest)?,
            )
            .map_err(|_| Error::InvalidRequest)?,
        ));
    }
    let kernel_log = if flags & 8 != 0 {
        Some(
            startup
                .take_handle(0)
                .unwrap()
                .downcast()
                .map_err(|_| Error::InvalidRequest)?,
        )
    } else {
        None
    };
    services.log = crate::Log::new(kernel_log);
    if flags & 16 != 0 {
        services.mounts = Some(fs::MountControl::from_channel(
            task,
            startup
                .take_handle(0)
                .unwrap()
                .downcast()
                .map_err(|_| Error::InvalidRequest)?,
        )?);
    }
    if reserved != 0 {
        services.reserved = Some((reserved - 1) as u32);
    }
    if flags & 32 != 0 {
        services.devices = Some(
            startup
                .take_handle(0)
                .unwrap()
                .downcast()
                .map_err(|_| Error::InvalidRequest)?,
        );
    }
    Ok((files, machine, services))
}

fn reply_error(reply: Handle<Reply>, error: Error) -> Result<(), Error> {
    let _ = reply.send(&mut Message::new(protocol::error(error), &[])?);
    Ok(())
}

fn next_slice() -> Result<u64, Error> {
    Ok(runtime::thread::now_ns()?.saturating_add(SLICE_NS))
}

enum ControlOutcome {
    Idle,
    Progress,
    Closed,
}

fn drain_control<'a>(
    control: &Handle<Channel>,
    task: &Handle<Task>,
    files: &fs::Client<'a>,
    guests: &mut Guests<'a>,
) -> Result<ControlOutcome, Error> {
    let mut progress = false;
    loop {
        match control.receive(WaitMode::Poll) {
            Ok(mut request) => {
                if let Some(reply) = request.take_reply() {
                    match Loading::new(task, files, request, reply) {
                        Ok(mut request) => {
                            let id = guests.next_loading;
                            guests.next_loading = id.checked_add(1).ok_or(Error::NoMemory)?;
                            request.id = id;
                            guests.loading_ready.insert(id);
                            guests.loading.push(request);
                        }
                        Err((error, reply)) => reply_error(reply, error)?,
                    }
                }
                progress = true;
            }
            Err(runtime::Error::Kernel(runtime::KernelError::WouldBlock)) => {
                return Ok(if progress {
                    ControlOutcome::Progress
                } else {
                    ControlOutcome::Idle
                });
            }
            Err(runtime::Error::Kernel(
                runtime::KernelError::PeerClosed | runtime::KernelError::EndOfStream,
            )) => return Ok(ControlOutcome::Closed),
            Err(error) => return Err(error.into()),
        }
    }
}

fn drain_port(
    port: &Handle<Port>,
    guests: &mut Guests<'_>,
    shared: &Shared<'_>,
) -> Result<(), Error> {
    let mut packets = [PortPacket { key: 0, signals: 0 }; 16];
    loop {
        match port.wait(&mut packets, WaitMode::Poll) {
            Ok(count) => record_packets(&packets[..count], guests, shared),
            Err(runtime::Error::Kernel(runtime::KernelError::WouldBlock)) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
}

fn record_packets(packets: &[PortPacket], guests: &mut Guests<'_>, shared: &Shared<'_>) {
    for packet in packets {
        match packet.key {
            KEY_CONTROL => guests.control_ready = true,
            KEY_SAMPLER => guests.sampler_ready = true,
            _ => match guests.events.ready(packet.key) {
                Some(Owner::Process(pid)) => shared.namespace.wake(pid),
                Some(Owner::Loading(id)) => {
                    guests.loading_ready.insert(id);
                }
                Some(Owner::Terminal(id)) => {
                    guests.terminal_ready.insert(id);
                }
                None => {}
            },
        }
    }
}

fn poll_terminals(guests: &mut Guests<'_>, shared: &Shared<'_>) -> Result<bool, Error> {
    let mut progress = shared.namespace.poll_terminals();
    while let Some(id) = guests.terminal_ready.pop_first() {
        let Some(terminal) = guests.terminals.get(&id).and_then(Weak::upgrade) else {
            guests.terminals.remove(&id);
            guests.events.remove(Owner::Terminal(id))?;
            continue;
        };
        progress |= terminal.poll();
        if terminal.failed() {
            progress |= shared.namespace.hangup_terminal(&terminal);
        }
        while let Some(number) = terminal.take_signal() {
            if let Some((session, group)) = terminal.control() {
                shared.namespace.signal_group(session, group, number);
            }
            progress = true;
        }
        let input = terminal.input();
        let mut items = Vec::new();
        if let Some(input) = input.as_ref() {
            items.push(WaitItem::new(input.call(), READABLE));
            if let Some(call) = input.echo_call() {
                items.push(WaitItem::new(call, READABLE));
            }
        }
        if let Some(event) = terminal.change_event() {
            items.push(WaitItem::new(event, 1));
        }
        guests.events.sync(Owner::Terminal(id), &items)?;
    }
    Ok(progress)
}

fn poll_loading<'a>(guests: &mut Guests<'a>, ctx: &LoopContext<'a, '_>) -> Result<bool, Error> {
    let mut progress = false;
    while let Some(id) = guests.loading_ready.pop_first() {
        let Some(index) = guests.loading.iter().position(|request| request.id == id) else {
            continue;
        };
        match guests.loading[index].poll(ctx.task, ctx.files, ctx.machine, ctx.services, ctx.shared)
        {
            Ok(Some(process)) => {
                guests.events.remove(Owner::Loading(id))?;
                let pending = guests.loading.swap_remove(index);
                guests.insert(Running {
                    process,
                    reply: Some(pending.reply),
                })?;
                progress = true;
            }
            Ok(None) => {
                let mut items = Vec::new();
                guests.loading[index].waits(&mut items);
                guests.events.sync(Owner::Loading(id), &items)?;
                if items.is_empty() {
                    guests.loading_ready.insert(id);
                    return Ok(true);
                }
            }
            Err(error) => {
                guests.events.remove(Owner::Loading(id))?;
                reply_error(guests.loading.swap_remove(index).reply, error)?;
                progress = true;
            }
        }
    }
    Ok(progress)
}

impl<'a> Guests<'a> {
    fn new(ctx: &LoopContext<'a, '_>) -> Self {
        Self {
            loading: Vec::new(),
            running: BTreeMap::new(),
            terminals: BTreeMap::new(),
            terminal_ready: BTreeSet::new(),
            loading_ready: BTreeSet::new(),
            next_loading: 1,
            events: Events::new(Rc::clone(ctx.event_port)),
            deadlines: BTreeMap::new(),
            by_deadline: BTreeSet::new(),
            control_ready: true,
            sampler_ready: false,
            broad_pids: BTreeSet::new(),
            runnable_pids: BTreeSet::new(),
            min_deadline: None,
        }
    }

    fn refresh_runnable(&mut self, pid: usize) {
        if self.running.get(&pid).is_some_and(|r| r.process.runnable()) {
            self.runnable_pids.insert(pid);
        } else {
            self.runnable_pids.remove(&pid);
        }
    }

    fn has_any_runnable(&self) -> bool {
        !self.runnable_pids.is_empty()
    }

    fn pick_runnable(&self, last: Option<(usize, usize)>, rotate: bool) -> Option<Picked> {
        if !rotate
            && self.runnable_pids.len() == 1
            && let Some(&pid) = self.runnable_pids.iter().next()
            && let Some(running) = self.running.get(&pid)
            && running.process.threads.len() == 1
        {
            let stopped = running.process.signals.borrow().stopped;
            let thread = &running.process.threads[0];
            if thread.is_runnable(stopped) {
                return Some(Picked {
                    pid,
                    tid: thread.tid,
                    index: 0,
                    policy: thread.scheduling.get().policy,
                    has_other_runnable: false,
                });
            }
            return None;
        }
        let mut best_prio: Option<u8> = None;
        let mut runnable_count = 0usize;
        let mut first_best: Option<Picked> = None;
        let mut after_last: Option<Picked> = None;
        let mut exact_last: Option<Picked> = None;
        for &pid in &self.runnable_pids {
            let Some(running) = self.running.get(&pid) else {
                continue;
            };
            let stopped = running.process.signals.borrow().stopped;
            if stopped {
                continue;
            }
            for (index, thread) in running.process.threads.iter().enumerate() {
                if !thread.is_runnable(false) {
                    continue;
                }
                runnable_count += 1;
                let prio = thread.scheduling.get().priority;
                if best_prio.is_some_and(|best| prio < best) {
                    continue;
                }
                if best_prio.is_none_or(|best| prio > best) {
                    best_prio = Some(prio);
                    first_best = None;
                    after_last = None;
                    exact_last = None;
                }
                let candidate = Picked {
                    pid,
                    tid: thread.tid,
                    index,
                    policy: thread.scheduling.get().policy,
                    has_other_runnable: false,
                };
                let key = (pid, thread.tid);
                if first_best.is_none() {
                    first_best = Some(Picked { ..candidate });
                }
                if let Some(last_key) = last {
                    if key == last_key {
                        exact_last = Some(candidate);
                    } else if key > last_key && after_last.is_none() {
                        after_last = Some(candidate);
                    }
                }
            }
        }
        let mut chosen = if !rotate && exact_last.is_some() {
            exact_last
        } else {
            after_last.or(first_best)
        }?;
        chosen.has_other_runnable = runnable_count > 1;
        Some(chosen)
    }

    fn insert(&mut self, running: Running<'a>) -> Result<(), Error> {
        let pid = running.process.pid;
        let terminal = &running.process.terminal;
        let id = Rc::as_ptr(terminal) as usize as u64;
        if self
            .terminals
            .get(&id)
            .is_none_or(|weak| weak.strong_count() == 0)
        {
            self.events.remove(Owner::Terminal(id))?;
            self.terminals.insert(id, Rc::downgrade(terminal));
            self.terminal_ready.insert(id);
        }
        self.running.insert(pid, running);
        self.refresh_runnable(pid);
        self.sync_pid(pid)
    }

    fn sync_pid(&mut self, pid: usize) -> Result<(), Error> {
        if let Some(running) = self.running.get_mut(&pid) {
            if !core::mem::take(&mut running.process.waits_dirty) {
                return Ok(());
            }
            if running.process.needs_broad_poll() {
                self.broad_pids.insert(pid);
            } else {
                self.broad_pids.remove(&pid);
            }
            let mut items = Vec::new();
            running.process.waits(&mut items);
            self.events.sync(Owner::Process(pid), &items)?;
            let deadline = running.process.deadline().map(|end| {
                if running.process.has_finite_cpu_limit() {
                    self.deadlines.get(&pid).map_or(end, |old| (*old).min(end))
                } else {
                    end
                }
            });
            self.update_deadline(pid, deadline);
        }
        Ok(())
    }

    fn update_deadline(&mut self, pid: usize, deadline: Option<u64>) {
        let previous = self.deadlines.get(&pid).copied();
        if previous == deadline {
            return;
        }
        if let Some(previous) = previous {
            self.by_deadline.remove(&(previous, pid));
        }
        if let Some(deadline) = deadline {
            self.deadlines.insert(pid, deadline);
            self.by_deadline.insert((deadline, pid));
        } else {
            self.deadlines.remove(&pid);
        }
        self.min_deadline = self.first_deadline();
    }

    fn first_deadline(&self) -> Option<u64> {
        // Native port waits reserve zero for polling and all ones for an infinite wait.
        self.by_deadline
            .first()
            .map(|&(deadline, _)| deadline.clamp(1, u64::MAX - 1))
    }

    fn expire_deadlines(&mut self, shared: &Shared<'_>) -> Result<(), Error> {
        if self.by_deadline.is_empty() {
            return Ok(());
        }
        let now = runtime::thread::now_ns()?;
        while let Some(&(deadline, pid)) = self.by_deadline.first() {
            if deadline > now {
                break;
            }
            self.by_deadline.pop_first();
            self.deadlines.remove(&pid);
            shared.namespace.wake(pid);
        }
        self.min_deadline = self.first_deadline();
        Ok(())
    }

    fn adopt_children(&mut self, pid: usize) -> Result<bool, Error> {
        let children = self
            .running
            .get_mut(&pid)
            .map(|running| core::mem::take(&mut running.process.children))
            .unwrap_or_default();
        let adopted = !children.is_empty();
        for process in children {
            self.insert(Running {
                process,
                reply: None,
            })?;
        }
        Ok(adopted)
    }

    fn finish_if_exited(&mut self, pid: usize, supervisor: &Handle<Task>) -> Result<bool, Error> {
        if !self
            .running
            .get(&pid)
            .is_some_and(|running| running.process.threads.is_empty())
        {
            return Ok(false);
        }
        self.update_deadline(pid, None);
        self.events.remove(Owner::Process(pid))?;
        self.broad_pids.remove(&pid);
        self.runnable_pids.remove(&pid);
        let finished = self.running.remove(&pid).unwrap();
        let status = finished.process.status();
        finished.process.release_vfork();
        finished
            .process
            .namespace
            .exit(pid, status, finished.process.cpu_ns);
        if finished.process.address_space.is_attached() {
            let _ = supervisor.detach_restricted();
            memory::set_attached_task(0);
        }
        drop(finished.process);
        self.reclaim_terminals()?;
        if let Some(reply) = finished.reply {
            let _ = reply.send(&mut Message::new(0, &[status.encode() as u64])?);
        }
        Ok(true)
    }

    fn reclaim_terminals(&mut self) -> Result<(), Error> {
        let dead: Vec<_> = self
            .terminals
            .iter()
            .filter_map(|(&id, terminal)| (terminal.strong_count() == 0).then_some(id))
            .collect();
        for id in dead {
            self.terminals.remove(&id);
            self.terminal_ready.remove(&id);
            self.events.remove(Owner::Terminal(id))?;
        }
        Ok(())
    }

    fn poll_pid(
        &mut self,
        pid: usize,
        files: &fs::Client<'a>,
        services: &Services<'a>,
        supervisor: &Handle<Task>,
    ) -> Result<bool, Error> {
        let Some(running) = self.running.get_mut(&pid) else {
            self.update_deadline(pid, None);
            self.events.remove(Owner::Process(pid))?;
            self.broad_pids.remove(&pid);
            self.runnable_pids.remove(&pid);
            return Ok(false);
        };
        let mut progress = running.process.poll(files, services)?;
        if !running.process.children.is_empty() {
            progress = true;
        }
        self.adopt_children(pid)?;
        self.sync_pid(pid)?;
        self.refresh_runnable(pid);
        progress |= self.finish_if_exited(pid, supervisor)?;
        Ok(progress)
    }

    fn drain_woken(
        &mut self,
        shared: &Shared<'_>,
        files: &fs::Client<'a>,
        services: &Services<'a>,
        supervisor: &Handle<Task>,
        include_broad: bool,
    ) -> Result<bool, Error> {
        let mut progress = false;
        if include_broad && !self.broad_pids.is_empty() {
            let broad: Vec<usize> = self.broad_pids.iter().copied().collect();
            for pid in broad {
                progress |= self.poll_pid(pid, files, services, supervisor)?;
            }
        }
        loop {
            let mut batch = shared.namespace.take_woken();
            if batch.is_empty() {
                break;
            }
            batch.sort_unstable();
            batch.dedup();
            for pid in batch {
                progress |= self.poll_pid(pid, files, services, supervisor)?;
            }
        }
        Ok(progress)
    }
}

fn wait_events(
    event_port: &Handle<Port>,
    guests: &mut Guests<'_>,
    shared: &Shared<'_>,
) -> Result<(), Error> {
    let mut packets = [PortPacket { key: 0, signals: 0 }; 16];
    let mode = guests
        .first_deadline()
        .map_or(WaitMode::Forever, WaitMode::Until);
    match event_port.wait(&mut packets, mode) {
        Ok(count) => record_packets(&packets[..count], guests, shared),
        Err(runtime::Error::Kernel(runtime::KernelError::TimedOut)) => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn native_resources(mut message: ReceivedMessage) -> Result<Services<'static>, Error> {
    let flags = match message.words() {
        [flags] if flags & !3 == 0 => *flags,
        _ => return Err(Error::InvalidRequest),
    };
    if message.tag != protocol::RESOURCES
        || message.take_reply().is_some()
        || message.handles().len() != flags.count_ones() as usize
    {
        return Err(Error::InvalidRequest);
    }
    let system = if flags & 1 != 0 {
        Some(
            message
                .take_handle(0)
                .unwrap()
                .downcast::<runtime::SystemInfo>()
                .map_err(|_| Error::InvalidRequest)?,
        )
    } else {
        None
    };
    let generator = if flags & 2 != 0 {
        Some(
            message
                .take_handle(0)
                .unwrap()
                .downcast::<runtime::Entropy>()
                .map_err(|_| Error::InvalidRequest)?,
        )
    } else {
        None
    };
    if system.as_ref().is_some_and(|handle| {
        !handle
            .info()
            .is_ok_and(|info| info.rights.contains(Rights::READ))
    }) || generator.as_ref().is_some_and(|handle| {
        !handle
            .info()
            .is_ok_and(|info| info.rights.contains(Rights::READ))
    }) {
        return Err(Error::InvalidRequest);
    }
    Ok(Services {
        system,
        generator,
        ..Services::default()
    })
}
