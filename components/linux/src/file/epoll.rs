// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Epoll interest table, nesting validation, and active watch storage.

use super::{OpenFileDescription, socket};
use crate::syscall::abi::{EEXIST, EINVAL, ELOOP, ENOENT, Errno};
use alloc::{
    collections::BTreeSet,
    rc::{Rc, Weak},
    vec::Vec,
};
use core::cell::RefCell;

pub(crate) const MAX_NEST_DEPTH: usize = 5;
pub(crate) const EPOLLEXCLUSIVE: u32 = 1 << 28;

pub(crate) struct Epoll<'a> {
    inner: RefCell<Inner<'a>>,
}

struct Inner<'a> {
    next_id: u64,
    revision: u64,
    cursor: usize,
    interests: Vec<Interest<'a>>,
    parents: Vec<Weak<Epoll<'a>>>,
}

pub(crate) struct Interest<'a> {
    pub id: u64,
    pub fd: usize,
    pub description: Weak<OpenFileDescription<'a>>,
    pub events: u32,
    pub data: u64,
    pub enabled: bool,
    pub armed: bool,
    pub last_ready: u32,
    pub last_read_epoch: u64,
    pub last_write_epoch: u64,
    pub watch: Option<socket::Watch>,
}

#[derive(Clone)]
pub(crate) struct Snapshot<'a> {
    pub id: u64,
    pub description: Rc<OpenFileDescription<'a>>,
    pub events: u32,
    pub data: u64,
    pub enabled: bool,
    pub armed: bool,
    pub last_ready: u32,
    pub last_read_epoch: u64,
    pub last_write_epoch: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct DeliveryUpdate {
    pub id: u64,
    pub disable: bool,
    pub ready: u32,
    pub read_epoch: u64,
    pub write_epoch: u64,
}

impl<'a> Epoll<'a> {
    pub fn new() -> Self {
        Self {
            inner: RefCell::new(Inner {
                next_id: 1,
                revision: 0,
                cursor: 0,
                interests: Vec::new(),
                parents: Vec::new(),
            }),
        }
    }

    pub fn revision(&self) -> u64 {
        self.inner.borrow().revision
    }

    pub fn prune(&self) {
        let mut inner = self.inner.borrow_mut();
        let before = inner.interests.len();
        inner
            .interests
            .retain(|entry| entry.description.strong_count() != 0);
        inner.parents.retain(|parent| parent.strong_count() != 0);
        if inner.interests.len() != before {
            inner.revision = inner.revision.wrapping_add(1);
            if inner.cursor >= inner.interests.len() {
                inner.cursor = 0;
            }
        }
    }

    pub fn contains_cycle(self: &Rc<Self>, target: &Rc<Self>) -> bool {
        let target_ptr = Rc::as_ptr(self) as usize;
        let mut visited = BTreeSet::new();
        let mut stack = alloc::vec![Rc::clone(target)];
        while let Some(node) = stack.pop() {
            let ptr = Rc::as_ptr(&node) as usize;
            if ptr == target_ptr {
                return true;
            }
            if !visited.insert(ptr) {
                continue;
            }
            node.prune();
            let children: Vec<_> = node
                .inner
                .borrow()
                .interests
                .iter()
                .filter_map(|entry| {
                    let description = entry.description.upgrade()?;
                    match description.as_ref() {
                        OpenFileDescription::Epoll { state, .. } => Some(Rc::clone(state)),
                        _ => None,
                    }
                })
                .collect();
            stack.extend(children);
        }
        false
    }

    pub fn ancestor_depth(self: &Rc<Self>) -> usize {
        let mut visited = BTreeSet::new();
        let mut stack = alloc::vec![(Rc::clone(self), 0usize)];
        let mut deepest = 0;
        while let Some((node, depth)) = stack.pop() {
            let ptr = Rc::as_ptr(&node) as usize;
            if !visited.insert(ptr) {
                continue;
            }
            deepest = deepest.max(depth);
            if depth > MAX_NEST_DEPTH {
                return depth;
            }
            let parents: Vec<_> = node
                .inner
                .borrow()
                .parents
                .iter()
                .filter_map(Weak::upgrade)
                .collect();
            for parent in parents {
                stack.push((parent, depth + 1));
            }
        }
        deepest
    }

    pub fn descendant_depth(self: &Rc<Self>) -> usize {
        let mut visited = BTreeSet::new();
        let mut stack = alloc::vec![(Rc::clone(self), 0usize)];
        let mut deepest = 0;
        while let Some((node, depth)) = stack.pop() {
            let ptr = Rc::as_ptr(&node) as usize;
            if !visited.insert(ptr) {
                continue;
            }
            deepest = deepest.max(depth);
            if depth > MAX_NEST_DEPTH {
                return depth;
            }
            let children: Vec<_> = node
                .inner
                .borrow()
                .interests
                .iter()
                .filter_map(|entry| {
                    let description = entry.description.upgrade()?;
                    match description.as_ref() {
                        OpenFileDescription::Epoll { state, .. } => Some(Rc::clone(state)),
                        _ => None,
                    }
                })
                .collect();
            for child in children {
                stack.push((child, depth + 1));
            }
        }
        deepest
    }

    pub fn add(
        self: &Rc<Self>,
        fd: usize,
        target: &Rc<OpenFileDescription<'a>>,
        events: u32,
        data: u64,
    ) -> Result<(), Errno> {
        self.prune();
        let weak = Rc::downgrade(target);
        if let OpenFileDescription::Epoll { state, .. } = target.as_ref() {
            if self.contains_cycle(state) {
                return Err(ELOOP);
            }
            if self.ancestor_depth() + 1 + state.descendant_depth() > MAX_NEST_DEPTH {
                return Err(EINVAL);
            }
        }
        let mut inner = self.inner.borrow_mut();
        if inner
            .interests
            .iter()
            .any(|entry| entry.fd == fd && Weak::ptr_eq(&entry.description, &weak))
        {
            return Err(EEXIST);
        }
        let id = inner.next_id;
        inner.next_id = inner.next_id.wrapping_add(1).max(1);
        inner.revision = inner.revision.wrapping_add(1);
        inner.interests.push(Interest {
            id,
            fd,
            description: weak,
            events,
            data,
            enabled: true,
            armed: true,
            last_ready: 0,
            last_read_epoch: 0,
            last_write_epoch: 0,
            watch: None,
        });
        drop(inner);
        if let OpenFileDescription::Epoll { state, .. } = target.as_ref() {
            state.inner.borrow_mut().parents.push(Rc::downgrade(self));
        }
        Ok(())
    }

    pub fn modify(
        &self,
        fd: usize,
        target: &Rc<OpenFileDescription<'a>>,
        events: u32,
        data: u64,
    ) -> Result<(), Errno> {
        self.prune();
        let weak = Rc::downgrade(target);
        let mut inner = self.inner.borrow_mut();
        let Some(entry) = inner
            .interests
            .iter_mut()
            .find(|entry| entry.fd == fd && Weak::ptr_eq(&entry.description, &weak))
        else {
            return Err(ENOENT);
        };
        if (entry.events | events) & EPOLLEXCLUSIVE != 0 {
            return Err(EINVAL);
        }
        entry.events = events;
        entry.data = data;
        entry.enabled = true;
        entry.armed = true;
        entry.last_ready = 0;
        entry.last_read_epoch = 0;
        entry.last_write_epoch = 0;
        inner.revision = inner.revision.wrapping_add(1);
        Ok(())
    }

    pub fn remove(
        self: &Rc<Self>,
        fd: usize,
        target: &Rc<OpenFileDescription<'a>>,
    ) -> Result<(), Errno> {
        self.prune();
        let weak = Rc::downgrade(target);
        let mut inner = self.inner.borrow_mut();
        let Some(position) = inner
            .interests
            .iter()
            .position(|entry| entry.fd == fd && Weak::ptr_eq(&entry.description, &weak))
        else {
            return Err(ENOENT);
        };
        inner.interests.remove(position);
        inner.revision = inner.revision.wrapping_add(1);
        if inner.cursor >= inner.interests.len() {
            inner.cursor = 0;
        }
        drop(inner);
        if let OpenFileDescription::Epoll { state, .. } = target.as_ref() {
            let self_weak = Rc::downgrade(self);
            let mut child = state.inner.borrow_mut();
            if let Some(pos) = child
                .parents
                .iter()
                .position(|parent| Weak::ptr_eq(parent, &self_weak))
            {
                child.parents.swap_remove(pos);
            }
        }
        Ok(())
    }

    pub fn snapshot(&self) -> (u64, usize, Vec<Snapshot<'a>>) {
        self.prune();
        let inner = self.inner.borrow();
        let entries = inner
            .interests
            .iter()
            .filter_map(|entry| {
                Some(Snapshot {
                    id: entry.id,
                    description: entry.description.upgrade()?,
                    events: entry.events,
                    data: entry.data,
                    enabled: entry.enabled,
                    armed: entry.armed,
                    last_ready: entry.last_ready,
                    last_read_epoch: entry.last_read_epoch,
                    last_write_epoch: entry.last_write_epoch,
                })
            })
            .collect();
        (inner.revision, inner.cursor, entries)
    }

    pub fn take_watch(&self, id: u64) -> Option<socket::Watch> {
        let mut inner = self.inner.borrow_mut();
        inner
            .interests
            .iter_mut()
            .find(|entry| entry.id == id)
            .and_then(|entry| entry.watch.take())
    }

    pub fn return_watch(&self, id: u64, mut watch: socket::Watch) {
        let Ok(mut inner) = self.inner.try_borrow_mut() else {
            return;
        };
        if let Some(entry) = inner.interests.iter_mut().find(|entry| entry.id == id)
            && entry.watch.is_none()
        {
            // The next epoll call must sample the level after any intervening socket I/O.
            watch.invalidate();
            entry.watch = Some(watch);
        }
    }

    pub fn clear_edge(&self, id: u64, current_ready: u32) {
        let mut inner = self.inner.borrow_mut();
        if let Some(entry) = inner.interests.iter_mut().find(|entry| entry.id == id) {
            entry.last_ready &= current_ready;
        }
    }

    pub fn commit(&self, updates: &[DeliveryUpdate], next_cursor: usize) {
        let mut inner = self.inner.borrow_mut();
        for update in updates {
            if let Some(entry) = inner
                .interests
                .iter_mut()
                .find(|entry| entry.id == update.id)
            {
                if update.disable {
                    entry.enabled = false;
                }
                entry.armed = false;
                entry.last_ready = update.ready;
                entry.last_read_epoch = update.read_epoch;
                entry.last_write_epoch = update.write_epoch;
            }
        }
        if !inner.interests.is_empty() {
            inner.cursor = next_cursor % inner.interests.len();
        } else {
            inner.cursor = 0;
        }
    }
}
