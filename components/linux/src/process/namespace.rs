// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux process and thread identifiers, sessions, and parent-child state.

use super::signal::{self, Info, Signals, ThreadSignals};
use crate::{
    ExitStatus,
    file::terminal::PtyRegistry,
    syscall::abi::{EACCES, EINVAL, EPERM, ESRCH, Errno},
};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    rc::{Rc, Weak},
    vec::Vec,
};
use core::cell::{Cell, RefCell};

/// Exclusive upper bound for Linux process and thread identifiers.
pub(crate) const PID_MAX: usize = i32::MAX as usize;
pub(crate) const TASK_COMM_LEN: usize = 16;

pub(crate) struct PidNamespace {
    next: Cell<usize>,
    pub processes: RefCell<BTreeMap<usize, ProcessRecord>>,
    pub(super) threads: RefCell<BTreeMap<usize, ThreadRecord>>,
    pub woken: Rc<RefCell<Vec<usize>>>,
    pub signal_charges: signal::Charges,
    pub futexes: Rc<super::futex::Futexes>,
    pub mqueues: Rc<super::mqueue::Queues>,
    pub sysv_messages: RefCell<super::sysv_msg::Table>,
    pub sysv_semaphores: RefCell<super::sysv_sem::Table>,
    pub ptys: PtyRegistry,
    pub record_locks: Rc<crate::file::record_lock::Table>,
    pub file_locks: Rc<crate::file::flock::Table>,
    pub inotify: crate::file::inotify::Watches,
    pub named_pipes: RefCell<crate::file::pipe::NamedPipes>,
    pub unix_sockets: RefCell<crate::file::socketpair::SocketRegistry>,
    pub abstract_sockets: crate::file::socketpair::AbstractSockets,
}

pub(crate) struct ProcessRecord {
    pub proc_fds: Weak<crate::file::ProcFds>,
    pub uid: u32,
    pub suid: u32,
    pub pidfd: Option<Rc<super::pidfd::Pidfd>>,
    pub euid: u32,
    pub signal_limit: u64,
    pub scheduling_limits: super::scheduling::SchedulingLimits,
    pub parent: usize,
    pub exit_signal: u8,
    pub group: usize,
    pub(crate) session: usize,
    pub(super) terminal: Option<Rc<crate::file::terminal::Terminal>>,
    executed: bool,
    pub status: Option<ExitStatus>,
    pub change: Option<ChildChange>,
    pub signals: Rc<RefCell<Signals>>,
    pub program: Vec<u8>,
    pub argv: Vec<Vec<u8>>,
    pub start_ns: u64,
    pub tasks: BTreeMap<usize, ProcTask>,
    pub vsize: u64,
    pub rss: u64,
    /// Resource usage accumulated so far by this process.
    pub usage: Usage,
    /// Resource usage of this process's reaped children.
    pub children: Usage,
}

/// CPU time, faults, and peak resident memory in bytes.
///
/// Demand-zero and copy-on-write page faults are resolved by the Linux compatibility
/// service without updating `min_flt` or `maj_flt` yet, so both fault counters stay zero.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Usage {
    pub cpu_ns: u64,
    pub min_flt: u64,
    pub maj_flt: u64,
    pub max_rss: u64,
}

impl Usage {
    pub fn add(&mut self, other: Self) {
        self.cpu_ns = self.cpu_ns.saturating_add(other.cpu_ns);
        self.min_flt = self.min_flt.saturating_add(other.min_flt);
        self.maj_flt = self.maj_flt.saturating_add(other.maj_flt);
        self.max_rss = self.max_rss.max(other.max_rss);
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ChildChange {
    Stopped(u8),
    Continued,
}

/// Procfs state retained for the group leader until its parent reaps it.
pub(crate) struct ProcTask {
    pub state: u8,
    pub start_ns: u64,
    pub name: [u8; TASK_COMM_LEN],
    cpu_ns: Weak<Cell<u64>>,
    final_cpu_ns: u64,
}

pub(crate) fn executable_name(path: &[u8]) -> [u8; TASK_COMM_LEN] {
    let basename = path.rsplit(|byte| *byte == b'/').next().unwrap_or(path);
    let length = basename.len().min(TASK_COMM_LEN - 1);
    let mut name = [0; TASK_COMM_LEN];
    name[..length].copy_from_slice(&basename[..length]);
    name
}

impl ProcTask {
    pub fn cpu_ns(&self) -> u64 {
        self.cpu_ns
            .upgrade()
            .map_or(self.final_cpu_ns, |cpu_ns| cpu_ns.get())
    }
}

pub(super) struct ThreadRecord {
    pid: usize,
    scheduling: Weak<Cell<super::scheduling::Scheduling>>,
    pub(super) signals: Weak<RefCell<ThreadSignals>>,
}

impl ThreadRecord {
    fn target(&self, _tid: usize, process: &ProcessRecord) -> Option<super::scheduling::Target> {
        Some(super::scheduling::Target {
            scheduling: self.scheduling.upgrade()?,
            uid: process.uid,
            euid: process.euid,
            limits: process.scheduling_limits,
        })
    }
}

impl PidNamespace {
    pub fn with_port(
        _port: Rc<runtime::Handle<runtime::Port>>,
        clock: crate::client::RealtimeClock,
    ) -> Self {
        let woken = Rc::new(RefCell::new(Vec::new()));
        Self {
            next: Cell::new(1),
            processes: RefCell::new(BTreeMap::new()),
            threads: RefCell::new(BTreeMap::new()),
            signal_charges: signal::Charges::default(),
            futexes: Rc::new(super::futex::Futexes::new(Rc::clone(&woken))),
            record_locks: Rc::new(crate::file::record_lock::Table::new(Rc::clone(&woken))),
            file_locks: Rc::new(crate::file::flock::Table::new(Rc::clone(&woken))),
            woken,
            mqueues: Rc::new(super::mqueue::Queues::new()),
            sysv_messages: RefCell::new(super::sysv_msg::Table::new()),
            sysv_semaphores: RefCell::new(super::sysv_sem::Table::new(clock)),
            ptys: PtyRegistry::default(),
            inotify: Default::default(),
            named_pipes: RefCell::default(),
            unix_sockets: RefCell::default(),
            abstract_sockets: Default::default(),
        }
    }

    pub fn wake(&self, pid: usize) {
        if pid != 0 {
            self.woken.borrow_mut().push(pid);
        }
    }

    pub fn wake_wall_clock_waiters(&self) {
        self.woken
            .borrow_mut()
            .extend(self.processes.borrow().keys().copied());
    }

    pub fn take_woken(&self) -> Vec<usize> {
        core::mem::take(&mut *self.woken.borrow_mut())
    }

    pub fn ptys_empty(&self) -> bool {
        self.ptys.is_empty()
    }
    pub fn allocate(&self) -> Option<usize> {
        let id = self.next.get();
        if id >= PID_MAX {
            return None;
        }
        self.next.set(id + 1);
        Some(id)
    }
    #[allow(clippy::too_many_arguments)]
    pub fn register(
        &self,
        pid: usize,
        creator: usize,
        (parent, exit_signal): (usize, u8),
        group: usize,
        session: usize,
        signals: &Rc<RefCell<Signals>>,
        program: &[u8],
        argv: &[Vec<u8>],
        start_ns: u64,
    ) {
        let terminal = self
            .processes
            .borrow()
            .get(&creator)
            .and_then(|record| record.terminal.clone());
        let (uid, euid, suid, scheduling_limits, signal_limit) =
            self.processes.borrow().get(&creator).map_or_else(
                || {
                    (
                        0,
                        0,
                        0,
                        Default::default(),
                        crate::limits::DEFAULT_SIGPENDING,
                    )
                },
                |record| {
                    (
                        record.uid,
                        record.euid,
                        record.suid,
                        record.scheduling_limits,
                        record.signal_limit,
                    )
                },
            );
        self.processes.borrow_mut().insert(
            pid,
            ProcessRecord {
                proc_fds: Weak::new(),
                uid,
                euid,
                suid,
                pidfd: None,
                signal_limit,
                scheduling_limits,
                parent,
                exit_signal,
                group,
                session,
                terminal,
                executed: false,
                status: None,
                change: None,
                signals: Rc::clone(signals),
                program: program.to_vec(),
                argv: argv.to_vec(),
                start_ns,
                tasks: BTreeMap::new(),
                vsize: 0,
                rss: 0,
                usage: Usage::default(),
                children: Usage::default(),
            },
        );
    }
    pub fn register_thread(
        &self,
        pid: usize,
        tid: usize,
        cpu_ns: &Rc<Cell<u64>>,
        signals: &Rc<RefCell<ThreadSignals>>,
        scheduling: &Rc<Cell<super::scheduling::Scheduling>>,
        name: [u8; TASK_COMM_LEN],
    ) {
        if let Some(record) = self.processes.borrow_mut().get_mut(&pid) {
            let start_ns = if tid == pid {
                record.start_ns
            } else {
                runtime::thread::now_ns().unwrap_or(record.start_ns)
            };
            record.tasks.insert(
                tid,
                ProcTask {
                    state: b'R',
                    start_ns,
                    name,
                    cpu_ns: Rc::downgrade(cpu_ns),
                    final_cpu_ns: 0,
                },
            );
        }
        self.threads.borrow_mut().insert(
            tid,
            ThreadRecord {
                pid,
                signals: Rc::downgrade(signals),
                scheduling: Rc::downgrade(scheduling),
            },
        );
    }

    pub fn thread_name(&self, pid: usize, tid: usize) -> Option<[u8; TASK_COMM_LEN]> {
        Some(self.processes.borrow().get(&pid)?.tasks.get(&tid)?.name)
    }

    pub fn set_thread_name(&self, pid: usize, tid: usize, name: [u8; TASK_COMM_LEN]) -> Option<()> {
        self.processes
            .borrow_mut()
            .get_mut(&pid)?
            .tasks
            .get_mut(&tid)?
            .name = name;
        Some(())
    }

    pub fn scheduling_thread(&self, tid: usize) -> Option<super::scheduling::Target> {
        let threads = self.threads.borrow();
        let thread = threads.get(&tid)?;
        thread.target(tid, self.processes.borrow().get(&thread.pid)?)
    }

    pub fn for_scheduling_threads(
        &self,
        matches: impl Fn(&ProcessRecord) -> bool,
        mut visit: impl FnMut(super::scheduling::Target),
    ) {
        let processes = self.processes.borrow();
        for (&tid, thread) in self.threads.borrow().iter() {
            if let Some(process) = processes
                .get(&thread.pid)
                .filter(|process| matches(process))
                && let Some(target) = thread.target(tid, process)
            {
                visit(target);
            }
        }
    }

    pub fn remove_thread(&self, tid: usize, cpu_ns: u64) {
        if let Some(record) = self.threads.borrow_mut().remove(&tid)
            && let Some(process) = self.processes.borrow_mut().get_mut(&record.pid)
        {
            if tid == record.pid {
                if let Some(leader) = process.tasks.get_mut(&tid) {
                    leader.state = b'Z';
                    leader.final_cpu_ns = cpu_ns;
                    leader.cpu_ns = Weak::new();
                }
            } else {
                process.tasks.remove(&tid);
            }
        }
    }
    /// Resolve a process or thread identifier to an existing process identifier.
    pub fn process_id(&self, id: usize) -> Option<usize> {
        let pid = self
            .threads
            .borrow()
            .get(&id)
            .map_or(id, |thread| thread.pid);
        self.processes.borrow().contains_key(&pid).then_some(pid)
    }
    pub fn parent_and_exit_signal(&self, pid: usize) -> (usize, u8) {
        self.processes
            .borrow()
            .get(&pid)
            .map_or((0, 0), |record| (record.parent, record.exit_signal))
    }

    pub fn parent(&self, pid: usize) -> usize {
        self.processes
            .borrow()
            .get(&pid)
            .map_or(0, |record| record.parent)
    }
    pub fn group(&self, pid: usize) -> usize {
        self.processes
            .borrow()
            .get(&pid)
            .map_or(pid, |record| record.group)
    }

    pub fn identity(&self, id: usize) -> Result<(usize, usize), Errno> {
        let pid = self
            .threads
            .borrow()
            .get(&id)
            .map_or(id, |thread| thread.pid);
        let records = self.processes.borrow();
        let record = records.get(&pid).ok_or(ESRCH)?;
        Ok((record.group, record.session))
    }

    // REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/sys.c?h=v6.12
    pub fn set_group(&self, caller: usize, pid: usize, group: usize) -> Result<(), Errno> {
        let mut records = self.processes.borrow_mut();
        let session = records.get(&caller).ok_or(ESRCH)?.session;
        let record = records.get(&pid).ok_or_else(|| {
            if self.threads.borrow().contains_key(&pid) {
                EINVAL
            } else {
                ESRCH
            }
        })?;
        if pid != caller {
            if record.parent != caller {
                return Err(ESRCH);
            }
            if record.session != session {
                return Err(EPERM);
            }
            if record.executed {
                return Err(EACCES);
            }
        }
        if record.session == pid
            || group != pid
                && !records
                    .values()
                    .any(|record| record.group == group && record.session == session)
        {
            return Err(EPERM);
        }
        records.get_mut(&pid).unwrap().group = group;
        Ok(())
    }

    pub fn new_session(&self, pid: usize) -> Result<usize, Errno> {
        let mut records = self.processes.borrow_mut();
        if records.values().any(|record| record.group == pid) {
            return Err(EPERM);
        }
        let record = records.get_mut(&pid).ok_or(ESRCH)?;
        if record.session == pid {
            return Err(EPERM);
        }
        record.group = pid;
        record.session = pid;
        record.terminal = None;
        Ok(pid)
    }

    pub fn exec(&self, pid: usize, program: &[u8], argv: &[Vec<u8>]) {
        if let Some(record) = self.processes.borrow_mut().get_mut(&pid) {
            record.executed = true;
            record.exit_signal = 17;
            record.program = program.to_vec();
            record.argv = argv.to_vec();
        }
    }

    pub fn orphaned(&self, group: usize) -> bool {
        let records = self.processes.borrow();
        !records
            .values()
            .any(|record| record.group == group && record.connected(&records))
    }

    fn connected_groups(&self) -> BTreeSet<usize> {
        let records = self.processes.borrow();
        records
            .values()
            .filter_map(|record| record.connected(&records).then_some(record.group))
            .collect()
    }

    // REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/exit.c?h=v6.12
    fn orphan_groups(&self, mut connected: BTreeSet<usize>) {
        let remaining = self.connected_groups();
        connected.retain(|group| !remaining.contains(group));
        let mut groups = BTreeMap::<usize, Vec<(usize, bool)>>::new();
        for (&pid, record) in self.processes.borrow().iter() {
            if record.status.is_none() && connected.contains(&record.group) {
                groups
                    .entry(record.group)
                    .or_default()
                    .push((pid, record.signals.borrow().stopped));
            }
        }
        for members in groups.values() {
            if !members.iter().any(|(_, stopped)| *stopped) {
                continue;
            }
            for number in [1, signal::CONT] {
                for &(pid, _) in members {
                    let _ = self.signal_process(
                        pid,
                        Info {
                            number,
                            code: 128,
                            sender: 0,
                            uid: 0,
                            address: 0,
                            value: 0,
                        },
                    );
                }
            }
        }
    }

    pub fn signal_thread(
        &self,
        tid: usize,
        pid: Option<usize>,
        info: Info,
        queued: bool,
    ) -> Result<(), Errno> {
        let threads = self.threads.borrow();
        let thread = threads.get(&tid).ok_or(ESRCH)?;
        if pid.is_some_and(|pid| pid != thread.pid) {
            return Err(ESRCH);
        }
        let signals = thread.signals.upgrade().ok_or(ESRCH)?;
        let pid = thread.pid;
        drop(threads);
        if matches!(info.number, signal::KILL | signal::STOP) {
            return self.signal_process(pid, info);
        }
        self.enqueue_signal(pid, info, queued, Some(&signals))
    }

    pub fn signal_process(&self, pid: usize, info: Info) -> Result<(), Errno> {
        self.enqueue_signal(pid, info, false, None)
    }

    pub fn queue_signal(&self, pid: usize, info: Info) -> Result<(), Errno> {
        self.enqueue_signal(pid, info, true, None)
    }

    fn enqueue_signal(
        &self,
        pid: usize,
        info: Info,
        queued: bool,
        thread: Option<&RefCell<ThreadSignals>>,
    ) -> Result<(), Errno> {
        let records = self.processes.borrow();
        let record = records.get(&pid).ok_or(ESRCH)?;
        if info.number == 0 || record.status.is_some() {
            return Ok(());
        }
        let (signals, uid, limit) = (Rc::clone(&record.signals), record.uid, record.signal_limit);
        drop(records);
        self.job_control(pid, info.number, &signals);
        let action = signals.borrow().actions[usize::from(info.number) - 1];
        if signal::ignored(info.number, action) {
            let mask = signal::bit(info.number);
            let blocked = if let Some(thread) = thread {
                thread.borrow().mask & mask != 0
            } else {
                self.threads.borrow().values().any(|thread| {
                    thread.pid == pid
                        && thread
                            .signals
                            .upgrade()
                            .is_some_and(|signals| signals.borrow().mask & mask != 0)
                })
            };
            if !blocked {
                return Ok(());
            }
        }
        let push = |pending: &mut signal::Queue| {
            let charge = || self.signal_charges.acquire(uid, limit);
            pending.push_limited(
                info,
                charge,
                info.number >= 32 && (queued || info.code != 0),
            )
        };
        if let Some(thread) = thread {
            push(&mut thread.borrow_mut().pending)?;
        } else {
            push(&mut signals.borrow_mut().pending)?;
        }
        self.wake(pid);
        Ok(())
    }

    fn job_control(&self, pid: usize, number: u8, state: &Rc<RefCell<Signals>>) {
        let continued = number == signal::CONT && state.borrow().stopped;
        if number == signal::CONT {
            state.borrow_mut().stopped = false;
            for signal in [signal::STOP, 20, 21, 22] {
                self.discard(pid, signal);
            }
        } else if matches!(number, signal::STOP | 20 | 21 | 22) {
            self.discard(pid, signal::CONT);
        }
        if continued {
            self.change(pid, ChildChange::Continued);
            self.wake(pid);
        }
    }

    pub fn discard(&self, pid: usize, number: u8) {
        if let Some(record) = self.processes.borrow().get(&pid) {
            record.signals.borrow_mut().pending.discard(number);
        }
        self.discard_threads(pid, number);
    }
    fn discard_threads(&self, pid: usize, number: u8) {
        for thread in self
            .threads
            .borrow()
            .values()
            .filter(|thread| thread.pid == pid)
        {
            if let Some(signals) = thread.signals.upgrade() {
                signals.borrow_mut().pending.discard(number);
            }
        }
    }

    pub fn change(&self, pid: usize, change: ChildChange) {
        let parent = {
            let mut records = self.processes.borrow_mut();
            let Some(record) = records.get_mut(&pid) else {
                return;
            };
            record.change = Some(change);
            record.parent
        };
        let uid = self
            .processes
            .borrow()
            .get(&pid)
            .map_or(0, |record| record.uid);
        let (code, value) = match change {
            ChildChange::Stopped(signal) => (5, signal as u64),
            ChildChange::Continued => (6, signal::CONT as u64),
        };
        self.child_signal(
            parent,
            Info {
                number: 17,
                code,
                sender: pid,
                uid,
                address: 0,
                value,
            },
            true,
        );
        self.wake(parent);
    }
    fn child_signal(&self, parent: usize, info: Info, changed: bool) {
        let records = self.processes.borrow();
        let Some(record) = records.get(&parent) else {
            return;
        };
        let mut signals = record.signals.borrow_mut();
        if changed && signals.actions[16].flags & 1 != 0 {
            return;
        }
        let _ = signals.pending.push(info);
    }

    pub fn exit(&self, pid: usize, status: ExitStatus, cpu_ns: u64) {
        self.mqueues.release(pid);
        self.record_locks.exit(pid);
        self.sysv_semaphores.borrow_mut().release(pid, &self.woken);
        self.release_terminal(pid);
        let connected = self.connected_groups();
        let (parent, exit_signal) = self.parent_and_exit_signal(pid);
        let autoreap = exit_signal == 17
            && self.processes.borrow().get(&parent).is_some_and(|record| {
                let action = record.signals.borrow().actions[16];
                action.handler == 1 || action.flags & 2 != 0
            });
        let mut processes = self.processes.borrow_mut();
        for record in processes.values_mut().filter(|record| record.parent == pid) {
            record.parent = 0;
        }
        if let Some(record) = processes.get_mut(&pid) {
            record.status = Some(status);
            record.signals.borrow_mut().pending = Default::default();
            if let Some(target) = &record.pidfd {
                target.exited();
            }
            record.change = None;
            record.usage.cpu_ns = cpu_ns;
        }
        let uid = processes.get(&pid).map_or(0, |record| record.uid);
        if autoreap
            && let Some(record) = processes.remove(&pid)
            && let Some(parent) = processes.get_mut(&parent)
        {
            parent.children.add(record.usage);
            parent.children.add(record.children);
        }
        processes.retain(|_, record| record.parent != 0 || record.status.is_none());
        drop(processes);
        self.orphan_groups(connected);
        if exit_signal != 0 {
            self.child_signal(
                parent,
                Info {
                    number: exit_signal,
                    code: if status.signal == 0 { 1 } else { 2 },
                    sender: pid,
                    uid,
                    address: 0,
                    value: if status.signal == 0 {
                        status.code as u64
                    } else {
                        status.signal as u64
                    },
                },
                false,
            );
        }
        self.wake(parent);
    }
}

impl Drop for ProcessRecord {
    fn drop(&mut self) {
        if let Some(target) = &self.pidfd {
            target.reaped();
        }
    }
}

impl ProcessRecord {
    pub fn cpu_ns(&self) -> u64 {
        self.tasks
            .values()
            .filter(|task| task.state != b'Z')
            .fold(self.usage.cpu_ns, |total, task| {
                total.saturating_add(task.cpu_ns())
            })
    }

    fn connected(&self, records: &BTreeMap<usize, Self>) -> bool {
        self.status.is_none()
            && records.get(&self.parent).is_some_and(|parent| {
                parent.status.is_none()
                    && parent.group != self.group
                    && parent.session == self.session
            })
    }
}
