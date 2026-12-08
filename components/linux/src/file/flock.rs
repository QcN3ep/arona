// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Inode advisory locks held by open file descriptions.

use alloc::{collections::BTreeMap, rc::Rc, vec::Vec};
use core::cell::RefCell;

pub(crate) type Inode = (u64, u64);

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Mode {
    Shared,
    Exclusive,
}

pub(crate) struct Table {
    inodes: RefCell<BTreeMap<Inode, Locks>>,
    woken: Rc<RefCell<Vec<usize>>>,
}

#[derive(Default)]
struct Locks {
    holders: BTreeMap<usize, Mode>,
    waiters: BTreeMap<usize, usize>,
}

#[derive(Default)]
pub(crate) struct Owner {
    lease: RefCell<Option<Lease>>,
}

struct Lease {
    table: Rc<Table>,
    inode: Inode,
    owner: usize,
    mode: Mode,
}

pub(crate) struct Waiter {
    table: Rc<Table>,
    inode: Inode,
    pid: usize,
}

impl Table {
    pub fn new(woken: Rc<RefCell<Vec<usize>>>) -> Self {
        Self {
            inodes: RefCell::default(),
            woken,
        }
    }

    pub fn wait(self: &Rc<Self>, inode: Inode, pid: usize) -> Waiter {
        *self
            .inodes
            .borrow_mut()
            .entry(inode)
            .or_default()
            .waiters
            .entry(pid)
            .or_default() += 1;
        Waiter {
            table: Rc::clone(self),
            inode,
            pid,
        }
    }

    fn update(&self, inode: Inode, update: impl FnOnce(&mut Locks)) {
        let mut inodes = self.inodes.borrow_mut();
        if let Some(locks) = inodes.get_mut(&inode) {
            update(locks);
            if locks.holders.is_empty() && locks.waiters.is_empty() {
                inodes.remove(&inode);
            }
        }
    }
}

impl Owner {
    pub fn acquire(&self, table: &Rc<Table>, inode: Inode, mode: Mode) -> bool {
        let mut lease = self.lease.borrow_mut();
        if lease.as_ref().is_some_and(|lease| lease.mode == mode) {
            return true;
        }
        // Linux releases the old lock before attempting a mode conversion.
        drop(lease.take());
        let mut inodes = table.inodes.borrow_mut();
        let locks = inodes.entry(inode).or_default();
        if locks
            .holders
            .values()
            .any(|held| mode == Mode::Exclusive || *held == Mode::Exclusive)
        {
            return false;
        }
        let owner = core::ptr::from_ref(self) as usize;
        locks.holders.insert(owner, mode);
        *lease = Some(Lease {
            table: Rc::clone(table),
            inode,
            owner,
            mode,
        });
        true
    }

    pub fn release(&self) {
        self.lease.borrow_mut().take();
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.table.update(self.inode, |locks| {
            locks.holders.remove(&self.owner);
            self.table
                .woken
                .borrow_mut()
                .extend(locks.waiters.keys().copied());
        });
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        self.table.update(self.inode, |locks| {
            if let Some(count) = locks.waiters.get_mut(&self.pid) {
                *count -= 1;
                if *count == 0 {
                    locks.waiters.remove(&self.pid);
                }
            }
        });
    }
}
