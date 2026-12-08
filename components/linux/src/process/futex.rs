// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! futex wait indexing and wakeup registration.

use alloc::{
    collections::{BTreeMap, VecDeque},
    rc::{Rc, Weak},
    vec::Vec,
};
use core::cell::{Cell, RefCell};
use runtime::{Handle, Memory};

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Key {
    Private(u64, usize),
    Shared(u64, usize),
    SystemV(usize, usize),
    File(u64, u64, u64),
}

// REFERENCE: https://man7.org/linux/man-pages/man2/set_robust_list.2.html
/// Bits of a futex word that record the owning thread ID.
pub(crate) const FUTEX_TID_MASK: u32 = 0x3fff_ffff;
/// Set when the owning thread exits without releasing the futex.
pub(crate) const FUTEX_OWNER_DIED: u32 = 0x4000_0000;
/// Set by waiters that must be woken when the owner releases the futex.
pub(crate) const FUTEX_WAITERS: u32 = 0x8000_0000;
/// Size of `struct robust_list_head` on 64-bit Linux.
pub(crate) const ROBUST_LIST_HEAD_SIZE: usize = 24;
/// Walk limit for one robust list, matching Linux `ROBUST_LIST_LIMIT`.
pub(crate) const ROBUST_LIST_LIMIT: usize = 2048;

pub(crate) struct Futexes {
    queues: RefCell<BTreeMap<Key, VecDeque<QueueEntry>>>,
    woken: Rc<RefCell<Vec<usize>>>,
}

struct Waiter {
    pid: usize,
    keys: Keys,
    mask: u32,
    woken_index: Cell<Option<usize>>,
}

enum Keys {
    One(Cell<Key>),
    Many(Vec<Cell<Key>>),
}

impl Keys {
    fn entries(&self) -> &[Cell<Key>] {
        match self {
            Self::One(key) => core::slice::from_ref(key),
            Self::Many(keys) => keys,
        }
    }
}

struct QueueEntry {
    waiter: Weak<Waiter>,
    index: usize,
}

pub(crate) struct Registration {
    table: Rc<Futexes>,
    waiter: Rc<Waiter>,
}

/// Retains the writable TID word while the exiting native Task is reclaimed.
pub(crate) struct ClearTid {
    pub shared: Key,
    pub private: Key,
    pub frames: Rc<Handle<Memory>>,
    pub offset: usize,
}

impl ClearTid {
    pub fn complete(self, futexes: &Futexes) {
        if self.frames.borrow().write(self.offset, &[0; 4]).is_ok()
            && futexes.wake(self.shared, 1, u32::MAX) == 0
            && self.private != self.shared
        {
            futexes.wake(self.private, 1, u32::MAX);
        }
    }
}

impl Futexes {
    pub fn new(woken: Rc<RefCell<Vec<usize>>>) -> Self {
        Self {
            queues: RefCell::new(BTreeMap::new()),
            woken,
        }
    }

    pub fn register(self: &Rc<Self>, pid: usize, key: Key, mask: u32) -> Registration {
        self.enqueue(pid, Keys::One(Cell::new(key)), mask)
    }

    pub fn register_vector(self: &Rc<Self>, pid: usize, keys: Vec<Cell<Key>>) -> Registration {
        self.enqueue(pid, Keys::Many(keys), u32::MAX)
    }

    fn enqueue(self: &Rc<Self>, pid: usize, keys: Keys, mask: u32) -> Registration {
        let waiter = Rc::new(Waiter {
            pid,
            keys,
            mask,
            woken_index: Cell::new(None),
        });
        let mut queues = self.queues.borrow_mut();
        for (index, key) in waiter.keys.entries().iter().enumerate() {
            queues.entry(key.get()).or_default().push_back(QueueEntry {
                waiter: Rc::downgrade(&waiter),
                index,
            });
        }
        Registration {
            table: Rc::clone(self),
            waiter,
        }
    }

    pub fn wake(&self, key: Key, count: usize, mask: u32) -> usize {
        let mut queues = self.queues.borrow_mut();
        let Some(queue) = queues.get_mut(&key) else {
            return 0;
        };
        let mut woken = 0;
        let mut pids = self.woken.borrow_mut();
        queue.retain(|entry| {
            let Some(waiter) = entry.waiter.upgrade() else {
                return false;
            };
            if waiter.woken_index.get().is_some() {
                return false;
            }
            if woken < count && waiter.mask & mask != 0 {
                waiter.woken_index.set(Some(entry.index));
                pids.push(waiter.pid);
                woken += 1;
                false
            } else {
                true
            }
        });
        if queue.is_empty() {
            queues.remove(&key);
        }
        woken
    }

    pub fn requeue(&self, source: Key, target: Key, count: usize) -> usize {
        if source == target {
            return 0;
        }
        let mut queues = self.queues.borrow_mut();
        let Some(mut queue) = queues.remove(&source) else {
            return 0;
        };
        let mut moved = 0;
        let target_queue = queues.entry(target).or_default();
        while moved < count {
            let Some(entry) = queue.pop_front() else {
                break;
            };
            if let Some(waiter) = entry.waiter.upgrade()
                && waiter.woken_index.get().is_none()
            {
                waiter.keys.entries()[entry.index].set(target);
                target_queue.push_back(entry);
                moved += 1;
            }
        }
        if target_queue.is_empty() {
            queues.remove(&target);
        }
        if !queue.is_empty() {
            queues.insert(source, queue);
        }
        moved
    }
}

impl Registration {
    pub fn woken_index(&self) -> Option<usize> {
        self.waiter.woken_index.get()
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut queues = self.table.queues.borrow_mut();
        let weak = Rc::downgrade(&self.waiter);
        for key in self.waiter.keys.entries() {
            let key = key.get();
            if let Some(queue) = queues.get_mut(&key) {
                queue.retain(|entry| {
                    !entry.waiter.ptr_eq(&weak) && entry.waiter.strong_count() != 0
                });
                if queue.is_empty() {
                    queues.remove(&key);
                }
            }
        }
    }
}
