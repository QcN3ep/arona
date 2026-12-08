// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Process-owned advisory byte-range locks and their blocking dependencies.

use super::flock::Inode;
use alloc::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    vec::Vec,
};
use core::{cell::RefCell, ops::Range};

// The exclusive end can address the byte after the largest signed file offset.
pub(crate) const EOF: u64 = i64::MAX as u64 + 1;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Mode {
    Read,
    Write,
}

#[derive(Clone)]
pub(crate) struct Lock {
    pub pid: usize,
    pub mode: Mode,
    pub range: Range<u64>,
}

pub(crate) struct Table {
    locks: RefCell<BTreeMap<Inode, Vec<Lock>>>,
    waiting: RefCell<BTreeMap<usize, (Inode, Lock)>>,
    woken: Rc<RefCell<Vec<usize>>>,
}

pub(crate) struct Waiter {
    table: Rc<Table>,
    tid: usize,
}

impl Table {
    pub fn new(woken: Rc<RefCell<Vec<usize>>>) -> Self {
        Self {
            locks: RefCell::default(),
            waiting: RefCell::default(),
            woken,
        }
    }

    pub fn conflicts(&self, inode: Inode, requested: &Lock) -> Option<Lock> {
        conflicts(&self.locks.borrow(), inode, requested)
            .next()
            .cloned()
    }

    pub fn would_deadlock(&self, inode: Inode, requested: &Lock) -> bool {
        let locks = self.locks.borrow();
        let waiting = self.waiting.borrow();
        let mut pending: Vec<_> = conflicts(&locks, inode, requested)
            .map(|lock| lock.pid)
            .collect();
        let mut visited = BTreeSet::new();
        while let Some(pid) = pending.pop() {
            if pid == requested.pid {
                return true;
            }
            if visited.insert(pid) {
                for (inode, lock) in waiting.values().filter(|(_, lock)| lock.pid == pid) {
                    pending.extend(conflicts(&locks, *inode, lock).map(|lock| lock.pid));
                }
            }
        }
        false
    }

    pub fn wait(self: &Rc<Self>, tid: usize, inode: Inode, lock: Lock) -> Waiter {
        self.waiting.borrow_mut().insert(tid, (inode, lock));
        Waiter {
            table: Rc::clone(self),
            tid,
        }
    }

    pub fn replace(&self, inode: Inode, pid: usize, range: Range<u64>, mode: Option<Mode>) {
        let mut inodes = self.locks.borrow_mut();
        let locks = inodes.entry(inode).or_default();
        let mut replaced = Vec::new();
        for lock in core::mem::take(locks) {
            if lock.pid != pid || !overlaps(&lock.range, &range) {
                replaced.push(lock);
                continue;
            }
            if lock.range.start < range.start {
                replaced.push(Lock {
                    range: lock.range.start..range.start,
                    ..lock.clone()
                });
            }
            if lock.range.end > range.end {
                replaced.push(Lock {
                    range: range.end..lock.range.end,
                    ..lock
                });
            }
        }
        if let Some(mode) = mode {
            replaced.push(Lock { pid, mode, range });
        }
        replaced.sort_unstable_by_key(|lock| (lock.pid, lock.range.start));
        for lock in replaced {
            if let Some(previous) = locks.last_mut()
                && previous.pid == lock.pid
                && previous.mode == lock.mode
                && previous.range.end == lock.range.start
            {
                previous.range.end = lock.range.end;
            } else {
                locks.push(lock);
            }
        }
        if locks.is_empty() {
            inodes.remove(&inode);
        }
        self.wake(inode);
    }

    pub fn close(&self, pid: usize, inode: Inode) {
        let mut inodes = self.locks.borrow_mut();
        if let alloc::collections::btree_map::Entry::Occupied(mut entry) = inodes.entry(inode) {
            entry.get_mut().retain(|lock| lock.pid != pid);
            if entry.get().is_empty() {
                entry.remove();
            }
        }
        self.wake(inode);
    }

    pub fn exit(&self, pid: usize) {
        self.locks.borrow_mut().retain(|&inode, locks| {
            let before = locks.len();
            locks.retain(|lock| lock.pid != pid);
            if locks.len() != before {
                self.wake(inode);
            }
            !locks.is_empty()
        });
    }

    fn wake(&self, inode: Inode) {
        self.woken.borrow_mut().extend(
            self.waiting
                .borrow()
                .values()
                .filter_map(|(key, lock)| (*key == inode).then_some(lock.pid)),
        );
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        self.table.waiting.borrow_mut().remove(&self.tid);
    }
}

fn conflicts<'a>(
    locks: &'a BTreeMap<Inode, Vec<Lock>>,
    inode: Inode,
    requested: &'a Lock,
) -> impl Iterator<Item = &'a Lock> {
    locks.get(&inode).into_iter().flatten().filter(|held| {
        held.pid != requested.pid
            && (held.mode == Mode::Write || requested.mode == Mode::Write)
            && overlaps(&held.range, &requested.range)
    })
}

fn overlaps(left: &Range<u64>, right: &Range<u64>) -> bool {
    left.start < right.end && right.start < left.end
}
