// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Semaphore sets and process exit adjustments in the System V IPC namespace.

use super::sysv_ipc::{Ids, Permissions};
use crate::client::RealtimeClock;
use alloc::{
    collections::{BTreeMap, TryReserveError},
    rc::{Rc, Weak},
    string::String,
    vec::Vec,
};
use core::{
    cell::{Cell, RefCell},
    fmt::Write,
};

pub(crate) const MAX_PER_SET: usize = 32_000;
pub(crate) const MAX_VALUE: i32 = i16::MAX as i32;
pub(crate) const MAX_OPERATIONS: usize = 500;
pub(crate) const MAX_ADJUSTMENT: i32 = MAX_VALUE;

#[derive(Clone, Copy)]
pub(crate) struct Semaphore {
    pub value: i32,
    pub pid: usize,
}

pub(crate) struct Set {
    pub permissions: Permissions,
    pub semaphores: Vec<Semaphore>,
    pub operated: i64,
    pub changed: i64,
    pub removed: bool,
    waiters: Vec<Waiter>,
}

pub(crate) struct Table {
    pub ids: Ids<Set>,
    pub count: usize,
    undo: BTreeMap<usize, BTreeMap<(usize, usize), i32>>,
    clock: RealtimeClock,
}

#[derive(Clone, Copy)]
pub(crate) struct Blocked {
    pub index: usize,
    pub zero: bool,
}

struct Waiter {
    pid: usize,
    blocked: Weak<Cell<Blocked>>,
}

impl Table {
    pub fn new(clock: RealtimeClock) -> Self {
        Self {
            ids: Ids::new(),
            count: 0,
            undo: BTreeMap::new(),
            clock,
        }
    }

    pub fn now(&self) -> i64 {
        self.clock.seconds()
    }

    pub fn create(
        &mut self,
        key: i32,
        mode: u16,
        uid: u32,
        gid: u32,
        semaphores: Vec<Semaphore>,
    ) -> Option<usize> {
        let count = semaphores.len();
        let changed = self.now();
        let id = self.ids.insert(key, |id| Set {
            permissions: Permissions::new(id, key, mode, uid, gid),
            semaphores,
            operated: 0,
            changed,
            removed: false,
            waiters: Vec::new(),
        })?;
        self.count += count;
        Some(id)
    }

    pub fn remove(&mut self, set: &mut Set, woken: &RefCell<Vec<usize>>) {
        self.ids.remove(set.permissions.id, set.permissions.key);
        self.clear_undo(set.permissions.id, None);
        set.removed = true;
        self.count -= set.semaphores.len();
        set.semaphores = Vec::new();
        set.wake(woken);
    }

    pub fn clear_undo(&mut self, id: usize, index: Option<usize>) {
        self.undo.retain(|_, entries| {
            entries.retain(|&(entry, semaphore), _| {
                entry != id || index.is_some_and(|index| semaphore != index)
            });
            !entries.is_empty()
        });
    }

    // REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/ipc/sem.c?h=v6.12
    pub fn proc_snapshot(&self) -> Vec<u8> {
        let mut output = String::from(
            "       key      semid perms      nsems   uid   gid  cuid  cgid      otime      ctime\n",
        );
        for set in self.ids.objects() {
            let set = set.borrow();
            let permissions = &set.permissions;
            let _ = writeln!(
                output,
                "{:>10} {:>10}  {:>4o} {:>10} {:>5} {:>5} {:>5} {:>5} {:>10} {:>10}",
                permissions.key,
                permissions.id,
                permissions.mode,
                set.semaphores.len(),
                permissions.uid,
                permissions.gid,
                permissions.cuid,
                permissions.cgid,
                set.operated,
                set.changed,
            );
        }
        output.into_bytes()
    }

    pub fn adjustment(&self, pid: usize, id: usize, index: usize) -> i32 {
        self.undo
            .get(&pid)
            .and_then(|entries| entries.get(&(id, index)))
            .copied()
            .unwrap_or(0)
    }

    pub fn set_adjustment(&mut self, pid: usize, id: usize, index: usize, adjustment: i32) {
        if adjustment != 0 {
            self.undo
                .entry(pid)
                .or_default()
                .insert((id, index), adjustment);
        } else if let Some(entries) = self.undo.get_mut(&pid) {
            entries.remove(&(id, index));
            if entries.is_empty() {
                self.undo.remove(&pid);
            }
        }
    }

    pub fn release(&mut self, pid: usize, woken: &RefCell<Vec<usize>>) {
        let Some(entries) = self.undo.remove(&pid) else {
            return;
        };
        let now = self.now();
        for ((id, index), adjustment) in entries {
            if let Some(set) = self.ids.get(id) {
                let mut set = set.borrow_mut();
                let semaphore = &mut set.semaphores[index];
                semaphore.value = (semaphore.value + adjustment).clamp(0, MAX_VALUE);
                semaphore.pid = pid;
                set.operated = now;
                set.wake(woken);
            }
        }
    }
}

impl Set {
    pub fn wait(&mut self, pid: usize, blocked: &Rc<Cell<Blocked>>) -> Result<(), TryReserveError> {
        self.waiters
            .retain(|waiter| waiter.blocked.strong_count() != 0);
        let blocked = Rc::downgrade(blocked);
        if !self
            .waiters
            .iter()
            .any(|waiter| waiter.blocked.ptr_eq(&blocked))
        {
            self.waiters.try_reserve(1)?;
            self.waiters.push(Waiter { pid, blocked });
        }
        Ok(())
    }

    pub fn wait_count(&self, index: usize, zero: bool) -> usize {
        self.waiters
            .iter()
            .filter_map(|waiter| waiter.blocked.upgrade())
            .map(|blocked| blocked.get())
            .filter(|blocked| blocked.index == index && blocked.zero == zero)
            .count()
    }

    pub fn wake(&mut self, woken: &RefCell<Vec<usize>>) {
        self.waiters
            .retain(|waiter| waiter.blocked.strong_count() != 0);
        woken
            .borrow_mut()
            .extend(self.waiters.iter().map(|waiter| waiter.pid));
    }
}
