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
use runtime::{Handle, Port};

pub(crate) const THREAD_KEY_BIT: u64 = 1 << 63;

pub(crate) struct PidNamespace {
    next: Cell<usize>,
    pub processes: RefCell<BTreeMap<usize, ProcessRecord>>,
    pub(super) threads: RefCell<BTreeMap<usize, ThreadRecord>>,
    native_threads: RefCell<BTreeMap<u64, (usize, usize)>>,
    event_port: Option<Rc<Handle<Port>>>,
    pub woken: Rc<RefCell<Vec<usize>>>,
    pub futexes: Rc<super::futex::Futexes>,
    pub mqueues: Rc<super::mqueue::Queues>,
    pub ptys: PtyRegistry,
}

pub(crate) struct ProcessRecord {
    pub uid: u32,
    pub parent: usize,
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
    pub state: u8,
    pub threads: usize,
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

pub(super) struct ThreadRecord {
    pid: usize,
    native_id: u64,
    native: Weak<Handle<runtime::Thread>>,
    pub(super) signals: Weak<RefCell<ThreadSignals>>,
}

impl PidNamespace {
    pub fn with_port(port: Rc<Handle<Port>>) -> Self {
        let woken = Rc::new(RefCell::new(Vec::new()));
        Self {
            next: Cell::new(1),
            processes: RefCell::new(BTreeMap::new()),
            threads: RefCell::new(BTreeMap::new()),
            native_threads: RefCell::new(BTreeMap::new()),
            event_port: Some(port),
            futexes: Rc::new(super::futex::Futexes::new(Rc::clone(&woken))),
            woken,
            mqueues: Rc::new(super::mqueue::Queues::new()),
            ptys: PtyRegistry::default(),
        }
    }

    pub fn wake(&self, pid: usize) {
        if pid != 0 {
            self.woken.borrow_mut().push(pid);
        }
    }

    pub fn take_woken(&self) -> Vec<usize> {
        core::mem::take(&mut *self.woken.borrow_mut())
    }

    pub fn native_thread(&self, native_id: u64) -> Option<(usize, usize)> {
        self.native_threads.borrow().get(&native_id).copied()
    }

    pub fn update_thread_index(&self, native_id: u64, index: usize) {
        if let Some((_, current)) = self.native_threads.borrow_mut().get_mut(&native_id) {
            *current = index;
        }
    }

    pub fn live_cpu_ns(&self, pid: usize) -> u64 {
        let base = self
            .processes
            .borrow()
            .get(&pid)
            .map_or(0, |record| record.usage.cpu_ns);
        self.threads
            .borrow()
            .values()
            .filter(|thread| thread.pid == pid)
            .filter_map(|thread| thread.native.upgrade())
            .fold(base, |total, native| {
                total.saturating_add(native.cpu_time_ns().unwrap_or(0))
            })
    }

    pub fn ptys_empty(&self) -> bool {
        self.ptys.is_empty()
    }
    pub fn allocate(&self) -> Option<usize> {
        let id = self.next.get();
        if id > i32::MAX as usize {
            return None;
        }
        self.next.set(id + 1);
        Some(id)
    }
    #[allow(clippy::too_many_arguments)]
    pub fn register(
        &self,
        pid: usize,
        parent: usize,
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
            .get(&parent)
            .and_then(|record| record.terminal.clone());
        let uid = self
            .processes
            .borrow()
            .get(&parent)
            .map_or(0, |record| record.uid);
        self.processes.borrow_mut().insert(
            pid,
            ProcessRecord {
                uid,
                parent,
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
                state: b'R',
                threads: 1,
                vsize: 0,
                rss: 0,
                usage: Usage::default(),
                children: Usage::default(),
            },
        );
    }
    /// Establish exit notification before publishing the Linux thread record.
    pub fn watch_thread(
        &self,
        native_id: u64,
        native: &Handle<runtime::Thread>,
    ) -> Result<(), runtime::Error> {
        if let Some(port) = &self.event_port {
            port.bind(
                native,
                THREAD_KEY_BIT | native_id,
                runtime::ipc::EXITED,
                true,
            )?;
        }
        Ok(())
    }

    pub fn unwatch_thread(&self, native_id: u64) {
        if let Some(port) = &self.event_port {
            let _ = port.unbind(THREAD_KEY_BIT | native_id);
        }
    }

    pub fn register_thread(
        &self,
        pid: usize,
        tid: usize,
        native_id: u64,
        index: usize,
        native: &Rc<Handle<runtime::Thread>>,
        signals: &Rc<RefCell<ThreadSignals>>,
    ) {
        self.native_threads
            .borrow_mut()
            .insert(native_id, (pid, index));
        self.threads.borrow_mut().insert(
            tid,
            ThreadRecord {
                pid,
                native_id,
                native: Rc::downgrade(native),
                signals: Rc::downgrade(signals),
            },
        );
    }

    pub fn remove_thread(&self, tid: usize) {
        if let Some(record) = self.threads.borrow_mut().remove(&tid) {
            self.native_threads.borrow_mut().remove(&record.native_id);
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

    pub fn signal_thread(&self, tid: usize, pid: Option<usize>, info: Info) -> Result<(), Errno> {
        let threads = self.threads.borrow();
        let thread = threads.get(&tid).ok_or(ESRCH)?;
        if pid.is_some_and(|pid| pid != thread.pid) {
            return Err(ESRCH);
        }
        let signals = thread.signals.upgrade().ok_or(ESRCH)?;
        let pid = thread.pid;
        drop(threads);
        if info.number == 0 {
            return Ok(());
        }
        if matches!(info.number, signal::KILL | signal::STOP) {
            return self.signal_process(pid, info);
        }
        let process_signals = self
            .processes
            .borrow()
            .get(&pid)
            .map(|record| Rc::clone(&record.signals))
            .ok_or(ESRCH)?;
        self.job_control(pid, info.number, &process_signals);
        signals.borrow_mut().pending.push(info)?;
        self.wake(pid);
        Ok(())
    }

    pub fn signal_process(&self, pid: usize, info: Info) -> Result<(), Errno> {
        let records = self.processes.borrow();
        let record = records.get(&pid).ok_or(ESRCH)?;
        if info.number == 0 || record.status.is_some() {
            return Ok(());
        }
        let signals = Rc::clone(&record.signals);
        drop(records);
        self.job_control(pid, info.number, &signals);
        signals.borrow_mut().pending.push(info)?;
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
        self.release_terminal(pid);
        let connected = self.connected_groups();
        let parent = self.parent(pid);
        let autoreap = self.processes.borrow().get(&parent).is_some_and(|record| {
            let action = record.signals.borrow().actions[16];
            action.handler == 1 || action.flags & 2 != 0
        });
        let mut processes = self.processes.borrow_mut();
        for record in processes.values_mut().filter(|record| record.parent == pid) {
            record.parent = 0;
        }
        if let Some(record) = processes.get_mut(&pid) {
            record.status = Some(status);
            record.change = None;
            record.state = b'Z';
            record.threads = 0;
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
        self.child_signal(
            parent,
            Info {
                number: 17,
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
        self.wake(parent);
    }
}

impl ProcessRecord {
    fn connected(&self, records: &BTreeMap<usize, Self>) -> bool {
        self.status.is_none()
            && records.get(&self.parent).is_some_and(|parent| {
                parent.status.is_none()
                    && parent.group != self.group
                    && parent.session == self.session
            })
    }
}
