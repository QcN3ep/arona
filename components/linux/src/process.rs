// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

pub(crate) mod futex;
pub(crate) mod image;
pub(crate) mod mqueue;
pub(crate) mod namespace;
pub(crate) mod signal;
pub(crate) mod terminal;
pub(crate) mod timer;

use alloc::{boxed::Box, collections::BTreeMap, rc::Rc, vec::Vec};
use core::cell::{Cell, RefCell};
use namespace::PidNamespace;
use runtime::{
    Handle, Restricted, Task,
    ipc::WaitItem,
    thread::UserEntry,
    trap::{TrapInfo, UserState},
};
use signal::{Signals, ThreadSignals, delivery};

use crate::{
    Error, ExitStatus,
    elf::{ImageSet, Machine},
    fast_filter::FastFilter,
    file::FileTable,
    memory::AddressSpace,
    protocol::Arguments,
    syscall::{self, Pending},
};

pub(crate) mod scheduling;
pub(crate) use scheduling::{SCHED_BATCH, SCHED_IDLE, SCHED_OTHER};

pub(crate) enum EnterMode {
    Full(Box<UserState>),
    Reply(u64),
    Resume,
}

pub(crate) struct Thread<'a> {
    pub tid: usize,
    pub clear_tid: usize,
    /// User address of this thread's `struct robust_list_head`, or zero.
    pub robust_list: usize,
    pub restricted: Handle<Restricted>,
    pub policy: i32,
    pub nice: i8,
    pub priority: u8,
    pub cpu_ns: Rc<Cell<u64>>,
    pub pending: Option<Pending<'a>>,
    pub signals: Rc<RefCell<ThreadSignals>>,
    pub held: Option<syscall::Context>,
    pub next_enter: Option<EnterMode>,
    pub last_info: Option<TrapInfo>,
    pub vfork: Option<Rc<Vfork>>,
    pub yielded: bool,
    pub exited: bool,
    pub exit_status: usize,
}

impl Thread<'_> {
    pub(crate) fn is_runnable(&self, stopped: bool) -> bool {
        !stopped
            && !self.exited
            && self.pending.is_none()
            && self.held.is_none()
            && self.next_enter.is_some()
    }

    pub(crate) fn load_floating(
        &self,
        state: &mut UserState,
        info: &TrapInfo,
    ) -> Result<(), runtime::Error> {
        if state.floating.is_none() && info.active_groups & runtime::register::FLOAT_ACTIVE != 0 {
            state.floating = Some(self.restricted.read_floating()?);
        }
        Ok(())
    }
}

/// Completion state shared by a vfork parent and the child that owns its suspended context.
pub(crate) struct Vfork {
    parent: usize,
    child: usize,
    done: Cell<bool>,
    woken: Rc<RefCell<Vec<usize>>>,
}

impl Vfork {
    pub fn new(parent: usize, child: usize, woken: &Rc<RefCell<Vec<usize>>>) -> Rc<Self> {
        Rc::new(Self {
            parent,
            child,
            done: Cell::new(false),
            woken: Rc::clone(woken),
        })
    }

    pub fn child(&self) -> usize {
        self.child
    }

    pub fn done(&self) -> bool {
        self.done.get()
    }

    /// Resume the parent after the child replaces its address space or exits.
    pub fn release(&self) {
        self.done.set(true);
        if self.parent != 0 {
            self.woken.borrow_mut().push(self.parent);
        }
    }
}

/// Process-independent state shared by every guest of the Linux service.
pub(crate) struct Shared {
    pub namespace: Rc<PidNamespace>,
    pub shm: Rc<RefCell<crate::shm::Table>>,
    pub mappings: Rc<crate::memory::files::Registry>,
    pub executables: Rc<RefCell<crate::memory::cache::ExecutableCache>>,
    pub vdso: Rc<crate::vdso::Vdso>,
    pub stat_cache: Rc<RefCell<crate::vfs::StatCache>>,
    pub loopback: Rc<RefCell<crate::file::loopback::Table>>,
}

/// Options that are not part of the image or argument environment of a new process.
pub(crate) struct StartOptions<'a> {
    pub keys: (
        Option<crate::memory::cache::ImageKey>,
        Option<crate::memory::cache::ImageKey>,
    ),
    pub random: Option<&'a [u8; 16]>,
    pub mount: bool,
}

pub(crate) struct Process<'a> {
    pub namespace: Rc<PidNamespace>,
    pub pid: usize,
    pub signals: Rc<RefCell<Signals>>,
    pub signal_return: Option<usize>,
    pub children: Vec<Process<'a>>,
    pub cpu_ns: u64,
    pub timers: timer::Timers,
    pub supervisor: &'a Handle<Task>,
    pub address_space: AddressSpace,
    pub fast_filter: FastFilter,
    pub threads: Vec<Thread<'a>>,
    pub restricted_pool: Vec<Handle<Restricted>>,
    pub has_exited_threads: bool,
    pub waits_dirty: bool,
    pub files: FileTable<'a>,
    pub terminal: Rc<crate::file::terminal::Terminal>,
    pub cwd: Option<Rc<crate::file::OpenFileDescription<'a>>>,
    pub program: Vec<u8>,
    pub argv: Vec<Vec<u8>>,
    /// Peak resident bytes reached by this process.
    pub max_rss: u64,
    pub machine: Machine,
    pub vfork: Option<Rc<Vfork>>,
    pub umask: u16,
    pub status: ExitStatus,
    pub group_status: Option<ExitStatus>,
    pub credentials: Credentials,
    pub limits: crate::limits::Limits,
    pub cpu_limited: bool,
    /// Granted by the launching program and inherited by forks; user mount calls
    /// require it together with root credentials.
    pub mount: bool,
    pub shm: Rc<RefCell<crate::shm::Table>>,
    pub executables: Rc<RefCell<crate::memory::cache::ExecutableCache>>,
    pub vdso: Rc<crate::vdso::Vdso>,
    pub stat_cache: Rc<RefCell<crate::vfs::StatCache>>,
    pub loopback: Rc<RefCell<crate::file::loopback::Table>>,
    pub attaches: BTreeMap<usize, crate::shm::Attach>,
    pub membarrier: Membarrier,
}

/// Process-wide `membarrier` registrations, inherited across fork and cleared on exec.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Membarrier {
    pub private_expedited: bool,
    pub global_expedited: bool,
}

/// Real, effective, and saved user and group identities inherited by child processes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Credentials {
    pub uid: u32,
    pub euid: u32,
    pub suid: u32,
    pub gid: u32,
    pub egid: u32,
    pub sgid: u32,
    pub groups: Rc<[u32]>,
}

impl Default for Credentials {
    fn default() -> Self {
        Self {
            uid: 0,
            euid: 0,
            suid: 0,
            gid: 0,
            egid: 0,
            sgid: 0,
            groups: Rc::from([]),
        }
    }
}

/// User, primary group, and supplementary groups evaluated for one access check.
#[derive(Clone)]
pub(crate) struct AccessIdentity {
    pub uid: u32,
    pub gid: u32,
    pub groups: Rc<[u32]>,
}

impl AccessIdentity {
    pub fn root() -> Self {
        Self {
            uid: 0,
            gid: 0,
            groups: Rc::from([]),
        }
    }

    pub fn in_group(&self, gid: u32) -> bool {
        self.gid == gid || self.groups.contains(&gid)
    }
}

impl Credentials {
    pub fn effective(&self) -> AccessIdentity {
        AccessIdentity {
            uid: self.euid,
            gid: self.egid,
            groups: Rc::clone(&self.groups),
        }
    }

    pub fn real(&self) -> AccessIdentity {
        AccessIdentity {
            uid: self.uid,
            gid: self.gid,
            groups: Rc::clone(&self.groups),
        }
    }
}

impl Drop for Process<'_> {
    fn drop(&mut self) {
        self.detach_shared_memory();
    }
}

impl<'a> Process<'a> {
    pub fn start(
        parent: &'a Handle<Task>,
        images: &ImageSet<'_>,
        arguments: &Arguments,
        terminal: Rc<crate::file::terminal::Terminal>,
        options: StartOptions<'_>,
        shared: &Shared,
    ) -> Result<Self, Error> {
        let namespace = Rc::clone(&shared.namespace);
        let pid = namespace.allocate().ok_or(Error::NoMemory)?;
        let start_ns = runtime::thread::now_ns().unwrap_or(0);
        let machine = images.image.machine;
        let entry = images.entry();
        let limits = crate::limits::Limits::default();
        let (address_space, stack) = AddressSpace::load(
            parent,
            images,
            arguments,
            crate::memory::LoadContext {
                keys: options.keys,
                cache: &shared.executables,
                random: options.random,
                stack: limits.stack(),
                address_space_limit: limits.address_space(),
                registry: Rc::clone(&shared.mappings),
                vdso: Some(&shared.vdso),
            },
        )?;
        let initial_state = machine.initial(entry, stack);
        let restricted = address_space.create_restricted(UserEntry {
            pc: entry as u64,
            stack_pointer: stack as u64,
            thread_pointer: 0,
            argument: 0,
        })?;
        let fast_filter = FastFilter::new(parent, &address_space)?;
        let files = FileTable::new(Rc::clone(&terminal));
        let signals = Rc::default();
        let thread_signals = Rc::default();
        let cpu_ns = Rc::new(Cell::new(0));
        namespace.register(
            pid,
            0,
            pid,
            pid,
            &signals,
            &arguments.path,
            &arguments.argv,
            start_ns,
        );
        namespace.register_thread(pid, pid, &cpu_ns, &thread_signals);
        if terminal.has_input() {
            namespace
                .attach_terminal(pid, &terminal)
                .map_err(|_| Error::InvalidRequest)?;
        }
        let mut process = Self {
            namespace,
            pid,
            signals,
            signal_return: None,
            children: Vec::new(),
            cpu_ns: 0,
            timers: timer::Timers::default(),
            supervisor: parent,
            address_space,
            fast_filter,
            threads: alloc::vec![Thread {
                tid: pid,
                clear_tid: 0,
                robust_list: 0,
                restricted,
                policy: SCHED_OTHER,
                nice: 0,
                priority: 0,
                cpu_ns,
                pending: None,
                signals: thread_signals,
                held: None,
                next_enter: Some(EnterMode::Full(Box::new(initial_state))),
                last_info: None,
                vfork: None,
                yielded: false,
                exited: false,
                exit_status: 0,
            }],
            restricted_pool: Vec::new(),
            has_exited_threads: false,
            waits_dirty: true,
            files,
            terminal,
            cwd: None,
            program: arguments.path.clone(),
            argv: arguments.argv.clone(),
            max_rss: 0,
            machine,
            vfork: None,
            umask: 0o022,
            credentials: Credentials::default(),
            shm: Rc::clone(&shared.shm),
            executables: Rc::clone(&shared.executables),
            vdso: Rc::clone(&shared.vdso),
            stat_cache: Rc::clone(&shared.stat_cache),
            loopback: Rc::clone(&shared.loopback),
            attaches: BTreeMap::new(),
            membarrier: Membarrier::default(),
            status: ExitStatus { code: 0, signal: 0 },
            group_status: None,
            limits,
            cpu_limited: false,
            mount: options.mount,
        };
        process.refresh_record();
        Ok(process)
    }

    pub fn trap_restricted(
        &mut self,
        index: usize,
        info: TrapInfo,
        state: UserState,
        files: &fs::Client<'a>,
        services: &'a crate::Services<'a>,
    ) -> Result<(), Error> {
        if self.threads[index].exited {
            return Ok(());
        }
        self.fast_filter.sync_cursor_back(self);
        self.threads[index].last_info = Some(info);
        let before = (
            self.resident_bytes(),
            self.address_space.mapped(),
            self.threads.len(),
            self.signals.borrow().stopped,
        );
        let result = match info.kind {
            TrapInfo::SYSCALL => {
                // Poll after dispatch releases its syscall decoding and outcome temporaries.
                if syscall::dispatch(self, index, info, state, files, services)? {
                    let _ = syscall::poll(self, index, files, services)?;
                }
                Ok(())
            }
            TrapInfo::INTERRUPTED => delivery::resume(
                self,
                index,
                syscall::Context::from_restricted(self.machine, info, state),
            ),
            _ => self.fault_trap(index, info, state),
        };
        result?;
        self.reap_exited_threads()?;
        if self.threads.is_empty() {
            self.release_vfork();
        }
        let after = (
            self.resident_bytes(),
            self.address_space.mapped(),
            self.threads.len(),
            self.signals.borrow().stopped,
        );
        self.waits_dirty |= before.2 != after.2 || before.3 != after.3;
        if self.waits_dirty || before != after {
            self.refresh_record();
        }
        Ok(())
    }

    fn fault_trap(&mut self, index: usize, info: TrapInfo, state: UserState) -> Result<(), Error> {
        let mut context = syscall::Context::from_restricted(self.machine, info, state);
        if context.info.kind == TrapInfo::PAGE_FAULT {
            match self
                .address_space
                .resolve_fault(context.info.address as usize, context.info.detail)
            {
                Ok(true) => {
                    context.dirty_full_regs = false;
                    return delivery::resume(self, index, context);
                }
                Ok(false) => {}
                Err(runtime::Error::Kernel(runtime::KernelError::NoMemory)) => {
                    return delivery::terminate(self, signal::KILL);
                }
                Err(error) => return Err(error.into()),
            }
        }
        delivery::fault(self, index, context)
    }

    pub fn poll(
        &mut self,
        files: &fs::Client<'a>,
        services: &crate::Services<'a>,
    ) -> Result<bool, Error> {
        self.waits_dirty = true;
        let mut progress = timer::poll(self)?;
        progress |= self.enforce_cpu_limit();
        let mut index = 0;
        while index < self.threads.len() {
            if self.threads[index].exited {
                self.reap_thread(index)?;
                progress = true;
                continue;
            }
            progress |= delivery::poll(self, index)?;
            if self.threads[index].exited {
                self.reap_thread(index)?;
                progress = true;
                continue;
            }
            if !self.signals.borrow().stopped {
                progress |= syscall::poll(self, index, files, services)?;
            }
            if self.threads[index].exited {
                self.reap_thread(index)?;
                progress = true;
                continue;
            }
            index += 1;
        }
        self.reap_exited_threads()?;
        if self.timers.needs_cpu() {
            progress |= timer::poll(self)?;
        }
        if self.threads.is_empty() {
            self.release_vfork();
        } else {
            self.refresh_record();
        }
        Ok(progress)
    }

    fn reap_thread(&mut self, index: usize) -> Result<(), Error> {
        let cpu_ns = self.threads[index].cpu_ns.get();
        let status = self.threads[index].exit_status;
        self.cpu_ns = self.cpu_ns.saturating_add(cpu_ns);
        if let Some(record) = self.namespace.processes.borrow_mut().get_mut(&self.pid) {
            record.usage.cpu_ns = self.cpu_ns;
        }
        self.robust_list_cleanup(index);
        self.clear_tid_cleanup(index);
        self.status = if status == usize::MAX {
            ExitStatus { code: 0, signal: 9 }
        } else {
            ExitStatus::decode(status)
        };
        self.namespace.remove_thread(self.threads[index].tid);
        let removed = self.threads.swap_remove(index);
        if !self.threads.is_empty()
            && self.restricted_pool.len() < 16
            && removed
                .last_info
                .is_none_or(|info| info.active_groups & runtime::register::FLOAT_ACTIVE == 0)
        {
            self.restricted_pool.push(removed.restricted);
        }
        Ok(())
    }

    pub(crate) fn reap_exited_threads(&mut self) -> Result<(), Error> {
        if self.has_exited_threads {
            let mut index = 0;
            while index < self.threads.len() {
                if self.threads[index].exited {
                    self.reap_thread(index)?;
                } else {
                    index += 1;
                }
            }
            self.has_exited_threads = false;
        }
        Ok(())
    }

    /// Reports the CPU time limit as `SIGXCPU`, or `SIGKILL` past the hard limit.
    fn enforce_cpu_limit(&mut self) -> bool {
        let limit = self.limits.cpu();
        if limit.current == crate::limits::INFINITY && limit.maximum == crate::limits::INFINITY {
            return false;
        }
        let mut used = self.cpu_ns;
        for thread in &self.threads {
            used = used.saturating_add(thread.cpu_ns.get());
        }
        let seconds = used / 1_000_000_000;
        let hard = limit.maximum != crate::limits::INFINITY && seconds >= limit.maximum;
        let soft = limit.current != crate::limits::INFINITY && seconds >= limit.current;
        if !hard && (!soft || self.cpu_limited) {
            return false;
        }
        let number = if hard { 9 } else { 24 };
        let info = signal::Info {
            number,
            code: 128,
            sender: 0,
            uid: 0,
            address: 0,
            value: 0,
        };
        let _ = self.namespace.signal_process(self.pid, info);
        if !hard {
            self.cpu_limited = true;
        }
        true
    }

    /// Release attachments fully covered by an address range the process
    /// unmapped or moved without `shmdt`.
    pub fn detach_shared_range(&mut self, _start: usize, _end: usize) {
        let stale: Vec<usize> = self
            .attaches
            .iter()
            .filter_map(|(address, attach)| {
                let end = address.saturating_add(attach.mapped_length);
                (!self.address_space.has_system_v(*address..end, attach.id)).then_some(*address)
            })
            .collect();
        let now = runtime::thread::now_ns().unwrap_or(0);
        for address in stale {
            if let Some(attach) = self.attaches.remove(&address)
                && attach.counted
            {
                self.shm.borrow_mut().detach(attach.id, self.pid, now);
            }
        }
    }

    /// Release every System V attachment and account its detachment.
    pub fn detach_shared_memory(&mut self) {
        if self.attaches.is_empty() {
            return;
        }
        let attaches = core::mem::take(&mut self.attaches);
        let shm = Rc::clone(&self.shm);
        let mut table = shm.borrow_mut();
        let now = runtime::thread::now_ns().unwrap_or(0);
        for attach in attaches.into_values() {
            if attach.counted {
                table.detach(attach.id, self.pid, now);
            }
        }
    }

    /// Resume a suspended vfork parent once this process replaces its address space or exits.
    pub fn release_vfork(&self) {
        if let Some(vfork) = &self.vfork {
            vfork.release();
        }
    }

    /// Clear the exiting thread's TID word and wake one waiter.
    pub(crate) fn clear_tid_cleanup(&mut self, index: usize) {
        let address = core::mem::take(&mut self.threads[index].clear_tid);
        if let Some(clear) = self.address_space.prepare_clear_tid(address) {
            clear.complete(&self.namespace.futexes);
        }
    }

    pub(crate) fn terminate_thread(&mut self, index: usize, status: usize) -> Result<(), Error> {
        if self.threads[index].exited {
            return Ok(());
        }
        let address = self.threads[index].clear_tid;
        let clear = self.address_space.prepare_clear_tid(address);
        self.threads[index].exit_status = status;
        self.threads[index].exited = true;
        self.threads[index].next_enter = None;
        self.threads[index].held = None;
        self.threads[index].pending = None;
        self.robust_list_cleanup(index);
        self.threads[index].robust_list = 0;
        self.threads[index].clear_tid = 0;
        self.has_exited_threads = true;
        self.namespace.wake(self.pid);
        if let Some(clear) = clear {
            clear.complete(&self.namespace.futexes);
        }
        Ok(())
    }

    pub(crate) fn terminate_threads(&mut self, status: usize) -> Result<(), Error> {
        for index in 0..self.threads.len() {
            self.terminate_thread(index, status)?;
        }
        Ok(())
    }

    /// Release the robust futexes owned by an exiting thread.
    ///
    /// Each list node points at a futex word through the head's `futex_offset`.
    /// A word whose owner bits still name the exiting thread is marked
    /// `FUTEX_OWNER_DIED` and one waiter is woken. The head, the nodes, and the
    /// futex words are user memory, so an unreadable or malformed list ends the
    /// walk instead of failing the exit.
    pub(crate) fn robust_list_cleanup(&self, index: usize) {
        let thread = &self.threads[index];
        let head = thread.robust_list;
        let tid = thread.tid as u32;
        if head == 0 {
            return;
        }
        let mut header = [0; futex::ROBUST_LIST_HEAD_SIZE];
        if self.address_space.cleanup_read(head, &mut header).is_err() {
            return;
        }
        let mut entry = (u64::from_le_bytes(header[0..8].try_into().unwrap()) as usize) & !1;
        let offset = i64::from_le_bytes(header[8..16].try_into().unwrap());
        let pending = (u64::from_le_bytes(header[16..24].try_into().unwrap()) as usize) & !1;
        for _ in 0..futex::ROBUST_LIST_LIMIT {
            if entry == head {
                break;
            }
            let mut next = [0; 8];
            let fetched = self.address_space.cleanup_read(entry, &mut next);
            if entry != pending {
                self.robust_futex_cleanup(entry, offset, tid, false);
            }
            if fetched.is_err() {
                return;
            }
            entry = (u64::from_le_bytes(next) as usize) & !1;
        }
        if pending != 0 {
            self.robust_futex_cleanup(pending, offset, tid, true);
        }
    }

    // REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/tree/kernel/futex/core.c
    /// Mark one robust-list futex as owner-died and wake a waiter.
    ///
    /// A pending entry with no recorded owner is the unlock vs. thread-death
    /// race in Linux: the value was released but the wakeup was not issued yet,
    /// so the waiter must be woken without changing the word.
    fn robust_futex_cleanup(&self, entry: usize, offset: i64, tid: u32, pending: bool) {
        let address = (entry as i64).wrapping_add(offset);
        if address < 0 {
            return;
        }
        let address = address as usize;
        if address & 3 != 0 {
            return;
        }
        // A competing update changes the expected word, so re-read and retry a
        // bounded number of times instead of overwriting another owner's bits.
        for _ in 0..16 {
            let mut word = [0; 4];
            if self.address_space.cleanup_read(address, &mut word).is_err() {
                return;
            }
            let value = u32::from_le_bytes(word);
            if pending && value & futex::FUTEX_TID_MASK == 0 {
                self.robust_wake(address);
                return;
            }
            if value & futex::FUTEX_TID_MASK != tid {
                return;
            }
            let updated = (value & futex::FUTEX_WAITERS) | futex::FUTEX_OWNER_DIED;
            match self
                .address_space
                .cleanup_compare_exchange(address, value, updated)
            {
                Ok(Some(_)) => {
                    self.robust_wake(address);
                    return;
                }
                Ok(None) => {}
                Err(_) => return,
            }
        }
    }

    /// Wake one waiter on a robust futex without changing its word.
    fn robust_wake(&self, address: usize) {
        let Ok(shared) = self.address_space.futex_identity(address, false) else {
            return;
        };
        if self.namespace.futexes.wake(shared, 1, u32::MAX) != 0 {
            return;
        }
        if let Ok((private, _)) = self.address_space.futex_key(address, true)
            && private != shared
        {
            self.namespace.futexes.wake(private, 1, u32::MAX);
        }
    }

    pub fn has_finite_cpu_limit(&self) -> bool {
        let limit = self.limits.cpu();
        limit.current != crate::limits::INFINITY || limit.maximum != crate::limits::INFINITY
    }

    pub fn needs_broad_poll(&self) -> bool {
        !self.signals.borrow().stopped
            && self.threads.iter().any(|thread| {
                thread
                    .pending
                    .as_ref()
                    .is_some_and(Pending::needs_broad_poll)
            })
    }

    pub fn waits<'b>(&'b self, items: &mut Vec<WaitItem<'b>>) {
        if !self.signals.borrow().stopped {
            for thread in &self.threads {
                if let Some(pending) = &thread.pending {
                    pending.waits(items);
                }
            }
        }
    }

    /// Total CPU time consumed by the process, including the current dispatch interval.
    pub fn cpu_time_ns(&self) -> u64 {
        self.threads.iter().fold(self.cpu_ns, |total, thread| {
            total.saturating_add(thread.cpu_ns.get())
        })
    }

    pub(crate) fn runnable(&self) -> bool {
        let stopped = self.signals.borrow().stopped;
        self.threads
            .iter()
            .any(|thread| thread.is_runnable(stopped))
    }

    /// Earliest deadline among asynchronous memory operations, interval timers, and finite CPU limits.
    pub fn deadline(&self) -> Option<u64> {
        let timer_deadline = self.timers.deadline();
        if self.signals.borrow().stopped {
            return timer_deadline;
        }
        let memory = self
            .threads
            .iter()
            .filter_map(|thread| thread.pending.as_ref())
            .filter_map(Pending::deadline)
            .min();
        let cpu = (self.has_finite_cpu_limit() && self.runnable())
            .then(|| runtime::thread::now_ns().ok()?.checked_add(50_000_000))
            .flatten();
        let thread_deadline = match (memory, cpu) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (left, right) => left.or(right),
        };
        match (timer_deadline, thread_deadline) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (left, right) => left.or(right),
        }
    }

    pub fn status(&self) -> ExitStatus {
        self.group_status.unwrap_or(self.status)
    }

    /// Bytes backed by materialized frame spans in the process's address space.
    pub fn resident_bytes(&self) -> u64 {
        self.address_space.resident_bytes() as u64
    }

    /// Publish the values that other processes read from `/proc/<pid>`.
    pub(crate) fn refresh_record(&mut self) {
        let resident = self.resident_bytes();
        let vsize = self.address_space.mapped() as u64;
        self.max_rss = self.max_rss.max(resident);
        let state = if self.signals.borrow().stopped {
            b'T'
        } else if self.runnable() {
            b'R'
        } else {
            b'S'
        };
        let threads = self.threads.len();
        let max_rss = self.max_rss;
        let mut records = self.namespace.processes.borrow_mut();
        if let Some(record) = records.get_mut(&self.pid)
            && (record.state != state
                || record.threads != threads
                || record.vsize != vsize
                || record.rss != resident
                || record.usage.max_rss != max_rss)
        {
            record.state = state;
            record.threads = threads;
            record.vsize = vsize;
            record.rss = resident;
            record.usage.max_rss = max_rss;
        }
    }
}
