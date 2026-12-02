// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Startup and asynchronous event handling for the Linux service.

mod events;
mod load;
mod loading;

use alloc::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    rc::{Rc, Weak},
    vec::Vec,
};
use core::cell::RefCell;
use fs::ReadAt;
use runtime::{
    Channel, Handle, Port, Reply, Rights, Task, TrapPort,
    ipc::{Message, PEER_CLOSED, PortPacket, READABLE, ReceivedMessage, WaitItem, WaitMode},
    trap::Trap,
};

use crate::{
    Error, Services,
    elf::Machine,
    file::terminal::Terminal,
    process::{
        Process, Shared,
        namespace::{PidNamespace, THREAD_KEY_BIT},
        signal::delivery,
    },
    protocol,
};
use events::{Events, Owner};
use loading::Loading;

const KEY_CONTROL: u64 = 1;
const KEY_TRAP: u64 = 2;
const KEY_SAMPLER: u64 = 3;
const KEY_DEADLINE: u64 = 4;
const SLICE_NS: u64 = 5_000_000;

pub const REQUIRED_RIGHTS: Rights = runtime::process::REQUIRED_RIGHTS
    .union(Rights::CREATE_TASK)
    .union(Rights::CREATE_THREAD)
    .union(Rights::CREATE_CHANNEL)
    .union(Rights::CREATE_EVENT)
    .union(Rights::CREATE_TIMER)
    .union(Rights::SET_TRAP);

struct Running<'a> {
    process: Process<'a>,
    reply: Option<Handle<Reply>>,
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
    deadline: Handle<runtime::Timer>,
    _deadline_event: Handle<runtime::Event>,
    armed_deadline: Option<u64>,
    control_ready: bool,
    sampler_ready: bool,
    broad_pids: BTreeSet<usize>,
    ready: VecDeque<(usize, crate::syscall::Context)>,
    min_deadline: Option<u64>,
}

struct LoopContext<'a, 'b> {
    task: &'a Handle<Task>,
    control: &'b Handle<Channel>,
    trap_port: &'b Rc<Handle<TrapPort>>,
    event_port: &'b Rc<Handle<Port>>,
    files: &'b fs::Client<'a>,
    machine: Machine,
    services: &'b Services<'a>,
    shared: &'b Shared,
    receiver: &'b RefCell<runtime::trap::Receiver>,
}

struct Service<'a> {
    files: fs::Client<'a>,
    machine: Machine,
    services: Services<'a>,
    sampler: Option<load::Sampler>,
    event_port: Rc<Handle<Port>>,
    trap_port: Rc<Handle<TrapPort>>,
    shared: Shared,
}

pub fn run(task: &Handle<Task>, control: Handle<Channel>) -> Result<(), Error> {
    let mut service = initialize(task, &control)?;
    let receiver = RefCell::new(runtime::trap::Receiver::new(&service.trap_port)?);
    let ctx = LoopContext {
        task,
        control: &control,
        trap_port: &service.trap_port,
        event_port: &service.event_port,
        files: &service.files,
        machine: service.machine,
        services: &service.services,
        shared: &service.shared,
        receiver: &receiver,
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
    let trap_port = Rc::new(
        task.trap_port(Rights::READ | Rights::WAIT | Rights::SET_STATE | Rights::DUPLICATE)?,
    );
    event_port.bind(control, KEY_CONTROL, READABLE | PEER_CLOSED, false)?;
    event_port.bind(trap_port.as_ref(), KEY_TRAP, READABLE, false)?;
    if let Some(sampler) = &sampler {
        event_port.bind(sampler.event(), KEY_SAMPLER, 1, false)?;
    }
    let shared = Shared {
        namespace: Rc::new(PidNamespace::with_port(Rc::clone(&event_port))),
        shm: Rc::new(RefCell::new(crate::shm::Table::new())),
        mappings: Rc::default(),
        executables: Rc::default(),
    };
    reply.send(&mut Message::new(0, &[])?)?;
    Ok(Service {
        files,
        machine,
        services,
        sampler,
        event_port,
        trap_port,
        shared,
    })
}

fn serve<'a>(ctx: &LoopContext<'a, '_>, sampler: &mut Option<load::Sampler>) -> Result<(), Error> {
    let mut guests = Guests::new(ctx)?;
    let mut next_trap: Option<Trap> = None;
    let mut trap_count: u32 = 0;
    let mut slice_deadline = next_slice()?;
    loop {
        while let Some((pid, context)) = guests.ready.pop_front() {
            let can_resume = next_trap.is_none() && guests.ready.is_empty();
            if let Some(trap) =
                resume_context(&mut guests, pid, context, ctx, can_resume, slice_deadline)?
            {
                next_trap = Some(trap);
            }
        }
        if let Some(trap) = next_trap.take() {
            trap_count = trap_count.wrapping_add(1);
            let can_resume_wait = (trap_count & 255) != 0;
            next_trap = handle_trap(&mut guests, trap, ctx, can_resume_wait, slice_deadline)?;
            if next_trap.is_some() {
                continue;
            }
        }
        if !poll_events(
            &mut guests,
            ctx,
            sampler,
            &mut next_trap,
            &mut slice_deadline,
        )? {
            return Ok(());
        }
    }
}

fn poll_events<'a>(
    guests: &mut Guests<'a>,
    ctx: &LoopContext<'a, '_>,
    sampler: &mut Option<load::Sampler>,
    next_trap: &mut Option<Trap>,
    slice_deadline: &mut u64,
) -> Result<bool, Error> {
    drain_port(ctx.event_port, guests, ctx.shared)?;
    guests.check_deadlines(ctx.shared);
    if core::mem::take(&mut guests.sampler_ready)
        && let Some(sampler) = sampler
    {
        sampler.poll(ctx.services.system.as_ref().unwrap(), &ctx.services.loads)?;
    }
    let mut progress = poll_terminals(guests, ctx.shared)?;
    progress |= poll_loading(guests, ctx)?;
    progress |= guests.drain_woken(ctx.shared, ctx.files, ctx.services, true)?;
    if core::mem::take(&mut guests.control_ready) {
        match drain_control(ctx.control, ctx.task, ctx.files, guests)? {
            ControlOutcome::Closed => return Ok(false),
            ControlOutcome::Progress => progress = true,
            ControlOutcome::Idle => {}
        }
    }
    match ctx.receiver.borrow_mut().receive(WaitMode::Poll) {
        Ok(trap) => {
            *slice_deadline = next_slice()?;
            *next_trap = Some(trap);
            return Ok(true);
        }
        Err(runtime::Error::Kernel(runtime::KernelError::WouldBlock)) => {}
        Err(error) => return Err(error.into()),
    }
    guests.arm_deadline()?;
    if !progress {
        wait_events(ctx.event_port, guests, ctx.shared)?;
        *slice_deadline = next_slice()?;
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
        services.net = Some(
            net::Client::from_channel(
                task,
                startup
                    .take_handle(0)
                    .unwrap()
                    .downcast()
                    .map_err(|_| Error::InvalidRequest)?,
            )
            .map_err(|_| Error::InvalidRequest)?,
        );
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

fn drain_port(port: &Handle<Port>, guests: &mut Guests<'_>, shared: &Shared) -> Result<(), Error> {
    let mut packets = [PortPacket { key: 0, signals: 0 }; 16];
    loop {
        match port.wait(&mut packets, WaitMode::Poll) {
            Ok(count) => record_packets(&packets[..count], guests, shared),
            Err(runtime::Error::Kernel(runtime::KernelError::WouldBlock)) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
}

fn record_packets(packets: &[PortPacket], guests: &mut Guests<'_>, shared: &Shared) {
    for packet in packets {
        if packet.key & THREAD_KEY_BIT != 0 {
            let native_id = packet.key & !THREAD_KEY_BIT;
            if let Some((pid, index)) = shared.namespace.native_thread(native_id)
                && let Some(running) = guests.running.get_mut(&pid)
                && let Some(thread) = running.process.threads.get_mut(index)
            {
                thread.exited = true;
                running.process.has_exited_threads = true;
                shared.namespace.wake(pid);
            }
        } else {
            match packet.key {
                KEY_CONTROL => guests.control_ready = true,
                KEY_SAMPLER => guests.sampler_ready = true,
                KEY_DEADLINE => guests.expire_deadlines(shared),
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
}

fn poll_terminals(guests: &mut Guests<'_>, shared: &Shared) -> Result<bool, Error> {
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

fn handle_trap<'a>(
    guests: &mut Guests<'a>,
    trap: Trap,
    ctx: &LoopContext<'a, '_>,
    can_resume_wait: bool,
    slice_deadline: u64,
) -> Result<Option<Trap>, Error> {
    let thread_id = trap.info.thread;
    let Some((pid, index)) = ctx.shared.namespace.native_thread(thread_id) else {
        return Ok(None);
    };
    if let Some(running) = guests.running.get_mut(&pid) {
        if let Some(context) = running.process.deferred_resume.take()
            && let Some((_, index)) = running
                .process
                .namespace
                .native_thread(context.trap.info.thread)
        {
            running.process.threads[index].held = Some(context);
        }
        running.process.allow_deferred_resume = true;
        let result = running.process.trap(index, trap, ctx.files, ctx.services);
        running.process.allow_deferred_resume = false;
        result?;
    }
    finish_trap(guests, pid, ctx, can_resume_wait, slice_deadline)
}

fn finish_trap<'a>(
    guests: &mut Guests<'a>,
    pid: usize,
    ctx: &LoopContext<'a, '_>,
    can_resume_wait: bool,
    slice_deadline: u64,
) -> Result<Option<Trap>, Error> {
    guests.adopt_children(pid)?;
    guests.sync_pid(pid)?;
    if !ctx.shared.namespace.ptys_empty() {
        ctx.shared.namespace.poll_terminals();
    }
    guests.check_deadlines(ctx.shared);
    guests.drain_woken(ctx.shared, ctx.files, ctx.services, false)?;
    guests.finish_if_exited(pid)?;
    let current = guests
        .running
        .get_mut(&pid)
        .and_then(|running| running.process.deferred_resume.take())
        .map(|context| (pid, context));
    if let Some(item) = current {
        guests.ready.push_back(item);
    }
    while guests.ready.len() > 1 {
        let (rpid, rctx) = guests.ready.pop_front().unwrap();
        if let Some(trap) = resume_context(guests, rpid, rctx, ctx, false, slice_deadline)? {
            return Ok(Some(trap));
        }
    }
    match guests.ready.pop_front() {
        Some((rpid, rctx)) => {
            resume_context(guests, rpid, rctx, ctx, can_resume_wait, slice_deadline)
        }
        None => Ok(None),
    }
}

fn resume_context<'a>(
    guests: &mut Guests<'a>,
    pid: usize,
    mut context: crate::syscall::Context,
    ctx: &LoopContext<'a, '_>,
    can_resume_wait: bool,
    slice_deadline: u64,
) -> Result<Option<Trap>, Error> {
    let Some(running) = guests.running.get_mut(&pid) else {
        return Ok(None);
    };
    if running.process.signals.borrow().stopped {
        if let Some((_, index)) = ctx.shared.namespace.native_thread(context.trap.info.thread) {
            running.process.threads[index].held = Some(context);
        }
        return Ok(None);
    }
    if can_resume_wait {
        let wait_until = guests
            .min_deadline
            .map_or(slice_deadline, |d| slice_deadline.min(d));
        return match context
            .resume_and_wait(&mut ctx.receiver.borrow_mut(), WaitMode::Until(wait_until))
        {
            Ok(next) => Ok(Some(next)),
            Err(runtime::Error::Kernel(
                runtime::KernelError::TimedOut
                | runtime::KernelError::WouldBlock
                | runtime::KernelError::InvalidState,
            )) => Ok(None),
            Err(runtime::Error::Kernel(
                runtime::KernelError::InvalidArgument | runtime::KernelError::BadAddress,
            )) => {
                if let Some(running) = guests.running.get_mut(&pid) {
                    delivery::terminate(&mut running.process, 11)?;
                    running.process.poll(ctx.files, ctx.services)?;
                }
                guests.finish_if_exited(pid)?;
                Ok(None)
            }
            Err(error) => Err(error.into()),
        };
    }
    if let Some(running) = guests.running.get_mut(&pid) {
        delivery::resume_trap(&mut running.process, context)?;
        if running.process.has_exited_threads {
            running.process.poll(ctx.files, ctx.services)?;
        }
    }
    guests.finish_if_exited(pid)?;
    Ok(None)
}

fn poll_loading<'a>(guests: &mut Guests<'a>, ctx: &LoopContext<'a, '_>) -> Result<bool, Error> {
    let mut progress = false;
    while let Some(id) = guests.loading_ready.pop_first() {
        let Some(index) = guests.loading.iter().position(|request| request.id == id) else {
            continue;
        };
        match guests.loading[index].poll(
            ctx.task,
            ctx.trap_port,
            ctx.files,
            ctx.machine,
            ctx.services,
            ctx.shared,
        ) {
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
    fn new(ctx: &LoopContext<'a, '_>) -> Result<Self, Error> {
        let event = ctx.task.event(Rights::WAIT | Rights::SIGNAL)?;
        let deadline = ctx.task.timer(&event, 1, Rights::WRITE)?;
        ctx.event_port.bind(&event, KEY_DEADLINE, 1, false)?;
        Ok(Self {
            loading: Vec::new(),
            running: BTreeMap::new(),
            terminals: BTreeMap::new(),
            terminal_ready: BTreeSet::new(),
            loading_ready: BTreeSet::new(),
            next_loading: 1,
            events: Events::new(Rc::clone(ctx.event_port)),
            deadlines: BTreeMap::new(),
            deadline,
            _deadline_event: event,
            armed_deadline: None,
            control_ready: true,
            sampler_ready: false,
            broad_pids: BTreeSet::new(),
            ready: VecDeque::new(),
            min_deadline: None,
        })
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
            match running.process.deadline() {
                Some(deadline) => {
                    let deadline = if running.process.has_finite_cpu_limit() {
                        self.deadlines
                            .get(&pid)
                            .map_or(deadline, |old| (*old).min(deadline))
                    } else {
                        deadline
                    };
                    self.deadlines.insert(pid, deadline);
                }
                None => {
                    self.deadlines.remove(&pid);
                }
            }
            self.refresh_min_deadline();
        }
        Ok(())
    }

    fn refresh_min_deadline(&mut self) {
        self.min_deadline = self.deadlines.values().copied().min();
    }

    fn arm_deadline(&mut self) -> Result<(), Error> {
        let deadline = self.min_deadline;
        if deadline != self.armed_deadline {
            match deadline {
                Some(deadline) => self.deadline.arm(deadline)?,
                None => self.deadline.cancel()?,
            }
            self.armed_deadline = deadline;
        }
        Ok(())
    }

    fn expire_deadlines(&mut self, shared: &Shared) {
        self.armed_deadline = None;
        self.check_deadlines(shared);
    }

    fn check_deadlines(&mut self, shared: &Shared) {
        let Some(earliest) = self.min_deadline else {
            return;
        };
        let now = runtime::thread::now_ns().unwrap_or(u64::MAX);
        if now >= earliest {
            self.deadlines.retain(|pid, deadline| {
                if *deadline <= now {
                    shared.namespace.wake(*pid);
                    false
                } else {
                    true
                }
            });
            self.refresh_min_deadline();
        }
    }

    fn adopt_children(&mut self, pid: usize) -> Result<(), Error> {
        let children = self
            .running
            .get_mut(&pid)
            .map(|running| core::mem::take(&mut running.process.children))
            .unwrap_or_default();
        for process in children {
            self.insert(Running {
                process,
                reply: None,
            })?;
        }
        Ok(())
    }

    fn finish_if_exited(&mut self, pid: usize) -> Result<bool, Error> {
        if !self
            .running
            .get(&pid)
            .is_some_and(|running| running.process.threads.is_empty())
        {
            return Ok(false);
        }
        self.deadlines.remove(&pid);
        self.refresh_min_deadline();
        self.events.remove(Owner::Process(pid))?;
        self.broad_pids.remove(&pid);
        let finished = self.running.remove(&pid).unwrap();
        let status = finished.process.status();
        finished
            .process
            .namespace
            .exit(pid, status, finished.process.cpu_ns);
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
    ) -> Result<bool, Error> {
        let Some(running) = self.running.get_mut(&pid) else {
            self.deadlines.remove(&pid);
            self.refresh_min_deadline();
            self.events.remove(Owner::Process(pid))?;
            self.broad_pids.remove(&pid);
            return Ok(false);
        };
        if let Some(context) = running.process.deferred_resume.take()
            && let Some((_, index)) = running
                .process
                .namespace
                .native_thread(context.trap.info.thread)
        {
            running.process.threads[index].held = Some(context);
        }
        running.process.allow_deferred_resume = true;
        let result = running.process.poll(files, services);
        running.process.allow_deferred_resume = false;
        let mut progress = result?;
        if let Some(context) = running.process.deferred_resume.take() {
            self.ready.push_back((pid, context));
        }
        if !running.process.children.is_empty() {
            progress = true;
        }
        self.adopt_children(pid)?;
        self.sync_pid(pid)?;
        progress |= self.finish_if_exited(pid)?;
        Ok(progress)
    }

    fn drain_woken(
        &mut self,
        shared: &Shared,
        files: &fs::Client<'a>,
        services: &Services<'a>,
        include_broad: bool,
    ) -> Result<bool, Error> {
        let mut progress = false;
        if include_broad && !self.broad_pids.is_empty() {
            let broad: Vec<usize> = self.broad_pids.iter().copied().collect();
            for pid in broad {
                progress |= self.poll_pid(pid, files, services)?;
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
                progress |= self.poll_pid(pid, files, services)?;
            }
        }
        Ok(progress)
    }
}

fn wait_events(
    event_port: &Handle<Port>,
    guests: &mut Guests<'_>,
    shared: &Shared,
) -> Result<(), Error> {
    let mut packets = [PortPacket { key: 0, signals: 0 }; 16];
    let count = event_port.wait(&mut packets, WaitMode::Forever)?;
    record_packets(&packets[..count], guests, shared);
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
