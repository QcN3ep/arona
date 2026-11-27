// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Startup and asynchronous event handling for the Linux service.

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
    Channel, Handle, Port, Reply, Rights, Task, TrapPort,
    ipc::{self, Message, PEER_CLOSED, PortPacket, READABLE, ReceivedMessage, WaitItem, WaitMode},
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
use loading::Loading;

const KEY_CONTROL: u64 = 1;
const KEY_TRAP: u64 = 2;
const KEY_SAMPLER: u64 = 3;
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

#[derive(Default)]
struct Guests<'a> {
    loading: Vec<Loading<'a>>,
    running: BTreeMap<usize, Running<'a>>,
    terminals: Vec<Weak<Terminal>>,
    external_pids: BTreeSet<usize>,
    broad_pids: BTreeSet<usize>,
}

struct LoopContext<'a, 'b> {
    task: &'a Handle<Task>,
    control: &'b Handle<Channel>,
    trap_port: &'b Rc<Handle<TrapPort>>,
    event_port: &'b Handle<Port>,
    files: &'b fs::Client<'a>,
    machine: Machine,
    services: &'b Services<'a>,
    shared: &'b Shared,
}

pub fn run(task: &Handle<Task>, control: Handle<Channel>) -> Result<(), Error> {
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
    let mut sampler = services
        .system
        .as_ref()
        .map(|system| load::Sampler::new(task, system))
        .transpose()?;
    let event_port = Rc::new(task.port(Rights::READ | Rights::WRITE | Rights::WAIT)?);
    let trap_port = Rc::new(task.trap_port(Rights::READ | Rights::WAIT | Rights::SET_STATE)?);
    event_port.bind(&control, KEY_CONTROL, READABLE | PEER_CLOSED, false)?;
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
    let ctx = LoopContext {
        task,
        control: &control,
        trap_port: &trap_port,
        event_port: event_port.as_ref(),
        files: &files,
        machine,
        services: &services,
        shared: &shared,
    };
    serve(&ctx, &mut sampler)
}

fn serve<'a>(ctx: &LoopContext<'a, '_>, sampler: &mut Option<load::Sampler>) -> Result<(), Error> {
    let mut guests = Guests::default();
    let mut next_trap: Option<Trap> = None;
    let mut trap_count: u32 = 0;
    let mut slice_deadline = next_slice()?;
    loop {
        if let Some(trap) = next_trap.take() {
            trap_count = trap_count.wrapping_add(1);
            let can_resume_wait = (trap_count & 255) != 0;
            next_trap = handle_trap(&mut guests, trap, ctx, can_resume_wait, slice_deadline)?;
            if next_trap.is_some() {
                continue;
            }
        }
        if let Some(sampler) = sampler {
            sampler.poll(ctx.services.system.as_ref().unwrap(), &ctx.services.loads)?;
        }
        drain_port(ctx.event_port, &mut guests, ctx.shared)?;
        let mut progress = poll_terminals(&mut guests.terminals, &ctx.shared.namespace);
        progress |= poll_loading(&mut guests, ctx)?;
        progress |= poll_external(&mut guests, ctx)?;
        progress |= guests.drain_woken(ctx.shared, ctx.files, ctx.services, true)?;
        match drain_control(ctx.control, ctx.task, ctx.files, &mut guests.loading)? {
            ControlOutcome::Closed => return Ok(()),
            ControlOutcome::Progress => progress = true,
            ControlOutcome::Idle => {}
        }
        match ctx.trap_port.receive(WaitMode::Poll) {
            Ok(trap) => {
                slice_deadline = next_slice()?;
                next_trap = Some(trap);
                continue;
            }
            Err(runtime::Error::Kernel(runtime::KernelError::WouldBlock)) => {}
            Err(error) => return Err(error.into()),
        }
        if !progress {
            wait_events(ctx.event_port, &mut guests, ctx.shared)?;
            slice_deadline = next_slice()?;
        }
    }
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
    loading: &mut Vec<Loading<'a>>,
) -> Result<ControlOutcome, Error> {
    let mut progress = false;
    loop {
        match control.receive(WaitMode::Poll) {
            Ok(mut request) => {
                if let Some(reply) = request.take_reply() {
                    match Loading::new(task, files, request, reply) {
                        Ok(request) => loading.push(request),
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
            if let Some(pid) = shared.namespace.owner_of_native(native_id)
                && let Some(running) = guests.running.get_mut(&pid)
            {
                running.process.has_exited_threads = true;
                shared.namespace.wake(pid);
            }
        }
    }
}

fn poll_terminals(terminals: &mut Vec<Weak<Terminal>>, namespace: &PidNamespace) -> bool {
    let mut progress = namespace.poll_terminals();
    terminals.retain(|weak| {
        let Some(terminal) = weak.upgrade() else {
            return false;
        };
        progress |= terminal.poll();
        if terminal.failed() {
            progress |= namespace.hangup_terminal(&terminal);
        }
        while let Some(number) = terminal.take_signal() {
            if let Some((session, group)) = terminal.control() {
                namespace.signal_group(session, group, number);
            }
            progress = true;
        }
        true
    });
    progress
}

fn handle_trap<'a>(
    guests: &mut Guests<'a>,
    trap: Trap,
    ctx: &LoopContext<'a, '_>,
    can_resume_wait: bool,
    slice_deadline: u64,
) -> Result<Option<Trap>, Error> {
    let thread_id = trap.info.thread;
    let Some(pid) = ctx.shared.namespace.owner_of_native(thread_id) else {
        return Ok(None);
    };
    if let Some(running) = guests.running.get_mut(&pid) {
        running.process.allow_deferred_resume = true;
        let result = running.process.trap(trap, ctx.files, ctx.services);
        running.process.allow_deferred_resume = false;
        result?;
    }
    guests.adopt_children(pid);
    guests.sync_pid(pid);
    if !ctx.shared.namespace.ptys_empty() {
        ctx.shared.namespace.poll_terminals();
    }
    guests.drain_woken(ctx.shared, ctx.files, ctx.services, true)?;
    guests.finish_if_exited(pid)?;
    let Some(mut context) = guests
        .running
        .get_mut(&pid)
        .and_then(|running| running.process.deferred_resume.take())
    else {
        return Ok(None);
    };
    if let Some(running) = guests.running.get_mut(&pid)
        && running.process.signals.borrow().stopped
    {
        if let Some(thread) = running
            .process
            .threads
            .iter_mut()
            .find(|thread| thread.native_id == thread_id)
        {
            thread.held = Some(context);
        }
        return Ok(None);
    }
    if can_resume_wait && guests.loading.is_empty() && guests.external_pids.is_empty() {
        return match context
            .trap
            .resume_and_wait(&context.state, WaitMode::Until(slice_deadline))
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
    let mut index = 0;
    while index < guests.loading.len() {
        match guests.loading[index].poll(
            ctx.task,
            ctx.trap_port,
            ctx.files,
            ctx.machine,
            ctx.services,
            ctx.shared,
        ) {
            Ok(Some(process)) => {
                let pending = guests.loading.swap_remove(index);
                guests.insert(Running {
                    process,
                    reply: Some(pending.reply),
                });
            }
            Ok(None) => {
                index += 1;
                continue;
            }
            Err(error) => {
                reply_error(guests.loading.swap_remove(index).reply, error)?;
            }
        }
        progress = true;
    }
    Ok(progress)
}

fn poll_external<'a>(guests: &mut Guests<'a>, ctx: &LoopContext<'a, '_>) -> Result<bool, Error> {
    if guests.external_pids.is_empty() {
        return Ok(false);
    }
    let pids: Vec<usize> = guests.external_pids.iter().copied().collect();
    let mut progress = false;
    for pid in pids {
        progress |= guests.poll_pid(pid, ctx.files, ctx.services)?;
    }
    Ok(progress)
}

impl<'a> Guests<'a> {
    fn insert(&mut self, running: Running<'a>) {
        let pid = running.process.pid;
        let terminal = &running.process.terminal;
        if !self
            .terminals
            .iter()
            .any(|existing| existing.as_ptr() == Rc::as_ptr(terminal))
        {
            self.terminals.push(Rc::downgrade(terminal));
        }
        self.sync_flags(pid, &running.process);
        self.running.insert(pid, running);
    }

    fn sync_pid(&mut self, pid: usize) {
        if let Some(running) = self.running.get(&pid) {
            let (external, broad) = running.process.wait_flags();
            if external {
                self.external_pids.insert(pid);
            } else {
                self.external_pids.remove(&pid);
            }
            if broad {
                self.broad_pids.insert(pid);
            } else {
                self.broad_pids.remove(&pid);
            }
        }
    }

    fn sync_flags(&mut self, pid: usize, process: &Process<'a>) {
        let (external, broad) = process.wait_flags();
        if external {
            self.external_pids.insert(pid);
        } else {
            self.external_pids.remove(&pid);
        }
        if broad {
            self.broad_pids.insert(pid);
        } else {
            self.broad_pids.remove(&pid);
        }
    }

    fn adopt_children(&mut self, pid: usize) {
        let children = self
            .running
            .get_mut(&pid)
            .map(|running| core::mem::take(&mut running.process.children))
            .unwrap_or_default();
        for process in children {
            self.insert(Running {
                process,
                reply: None,
            });
        }
    }

    fn finish_if_exited(&mut self, pid: usize) -> Result<bool, Error> {
        if !self
            .running
            .get(&pid)
            .is_some_and(|running| running.process.threads.is_empty())
        {
            return Ok(false);
        }
        self.external_pids.remove(&pid);
        self.broad_pids.remove(&pid);
        let finished = self.running.remove(&pid).unwrap();
        let status = finished.process.status();
        finished
            .process
            .namespace
            .exit(pid, status, finished.process.cpu_ns);
        drop(finished.process);
        if let Some(reply) = finished.reply {
            let _ = reply.send(&mut Message::new(0, &[status.encode() as u64])?);
        }
        Ok(true)
    }

    fn poll_pid(
        &mut self,
        pid: usize,
        files: &fs::Client<'a>,
        services: &Services<'a>,
    ) -> Result<bool, Error> {
        let Some(running) = self.running.get_mut(&pid) else {
            self.external_pids.remove(&pid);
            self.broad_pids.remove(&pid);
            return Ok(false);
        };
        let mut progress = running.process.poll(files, services)?;
        if !running.process.children.is_empty() {
            progress = true;
        }
        self.adopt_children(pid);
        self.sync_pid(pid);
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
    let live_terminals: Vec<Rc<Terminal>> =
        guests.terminals.iter().filter_map(Weak::upgrade).collect();
    let inputs: Vec<_> = live_terminals
        .iter()
        .filter_map(|terminal| terminal.input())
        .collect();
    let mut items = alloc::vec![WaitItem::new(event_port, READABLE)];
    for input in &inputs {
        items.push(WaitItem::new(input.call(), READABLE));
        if let Some(call) = input.echo_call() {
            items.push(WaitItem::new(call, READABLE));
        }
    }
    for terminal in &live_terminals {
        if let Some(event) = terminal.resume_event() {
            items.push(WaitItem::new(event, 1));
        }
    }
    for pending in &guests.loading {
        pending.waits(&mut items);
    }
    let mut deadline: Option<u64> = None;
    for &pid in &guests.external_pids {
        if let Some(guest) = guests.running.get(&pid) {
            guest.process.waits(&mut items);
            if let Some(next) = guest.process.deadline() {
                deadline = Some(deadline.map_or(next, |current| current.min(next)));
            }
        }
    }
    let mode = deadline.map_or(WaitMode::Forever, WaitMode::Until);
    if items.len() == 1 {
        let mut packets = [PortPacket { key: 0, signals: 0 }; 16];
        return match event_port.wait(&mut packets, mode) {
            Ok(count) => {
                record_packets(&packets[..count], guests, shared);
                Ok(())
            }
            Err(runtime::Error::Kernel(runtime::KernelError::TimedOut)) => Ok(()),
            Err(error) => Err(error.into()),
        };
    }
    match ipc::wait_many(&items, mode) {
        Ok(_) | Err(runtime::Error::Kernel(runtime::KernelError::TimedOut)) => Ok(()),
        Err(error) => Err(error.into()),
    }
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
