// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! POSIX message queue objects, limits, and notification registration.

use alloc::{
    collections::{BTreeMap, VecDeque},
    rc::{Rc, Weak},
    vec::Vec,
};
use core::cell::{Cell, RefCell};

use crate::syscall::abi::{EMFILE, EOVERFLOW, Errno};

pub(crate) const NAME_MAX: usize = 255;
pub(crate) const DEFAULT_MAXMSG: usize = 10;
pub(crate) const DEFAULT_MSGSIZE: usize = 8192;
pub(crate) const PRIORITY_MAX: u32 = 32768;
pub(crate) const DIRECTORY_INODE: u64 = 0x6d71_0001;

pub(crate) struct Queues {
    entries: RefCell<BTreeMap<Vec<u8>, Rc<Queue>>>,
    notifications: RefCell<BTreeMap<usize, Vec<Weak<Queue>>>>,
    next_inode: Cell<u64>,
    charges: Rc<RefCell<BTreeMap<u32, u64>>>,
}

struct Charge {
    charges: Rc<RefCell<BTreeMap<u32, u64>>>,
    uid: u32,
    bytes: u64,
}

impl Queues {
    pub fn new() -> Self {
        Self {
            entries: RefCell::new(BTreeMap::new()),
            notifications: RefCell::new(BTreeMap::new()),
            next_inode: Cell::new(0x6d71_0010),
            charges: Rc::default(),
        }
    }

    fn next_inode(&self) -> u64 {
        let inode = self.next_inode.get();
        self.next_inode.set(inode.saturating_add(1));
        inode
    }

    pub fn create(
        &self,
        name: Vec<u8>,
        (maxmsg, msgsize): (usize, usize),
        (uid, gid): (u32, u32),
        mode: u32,
        real_uid: u32,
        limit: u64,
    ) -> Result<Rc<Queue>, Errno> {
        let charge = self.charge(real_uid, maxmsg as u64, msgsize as u64, limit)?;
        Ok(Rc::new(Queue {
            name,
            inode: self.next_inode(),
            maxmsg,
            msgsize,
            uid,
            gid,
            mode,
            messages: RefCell::new(VecDeque::new()),
            notify: RefCell::new(None),
            receivers: Cell::new(0),
            read_epoch: Cell::new(0),
            write_epoch: Cell::new(0),
            _charge: charge,
        }))
    }

    fn charge(&self, uid: u32, maxmsg: u64, msgsize: u64, limit: u64) -> Result<Charge, Errno> {
        // REFERENCE: https://github.com/torvalds/linux/blob/v6.12/ipc/mqueue.c
        // On 64-bit Linux, msg_msg and posix_msg_tree_node each occupy 48 bytes.
        let priorities = maxmsg.min(u64::from(PRIORITY_MAX));
        let bytes = msgsize
            .checked_add(48)
            .and_then(|per_message| per_message.checked_mul(maxmsg))
            .and_then(|all_messages| all_messages.checked_add(priorities * 48))
            .ok_or(EOVERFLOW)?;
        let mut charges = self.charges.borrow_mut();
        let used = charges.get(&uid).copied().unwrap_or(0);
        let total = used
            .checked_add(bytes)
            .filter(|&total| total < i64::MAX as u64 && total <= limit)
            .ok_or(EMFILE)?;
        charges.insert(uid, total);
        Ok(Charge {
            charges: Rc::clone(&self.charges),
            uid,
            bytes,
        })
    }

    pub fn get(&self, name: &[u8]) -> Option<Rc<Queue>> {
        self.entries.borrow().get(name).cloned()
    }

    pub fn insert(&self, name: Vec<u8>, queue: Rc<Queue>) -> bool {
        let mut entries = self.entries.borrow_mut();
        if entries.contains_key(&name) {
            return false;
        }
        entries.insert(name, queue);
        true
    }

    pub fn remove(&self, name: &[u8]) -> Option<Rc<Queue>> {
        self.entries.borrow_mut().remove(name)
    }

    pub fn list(&self) -> Vec<Rc<Queue>> {
        self.entries.borrow().values().cloned().collect()
    }

    /// Record a queue that may hold a notification for a process, including unlinked queues.
    pub fn track_notification(&self, pid: usize, queue: &Rc<Queue>) {
        let mut notifications = self.notifications.borrow_mut();
        let entries = notifications.entry(pid).or_default();
        entries.retain(|entry| entry.strong_count() != 0);
        entries.push(Rc::downgrade(queue));
    }

    /// Drop notification registrations owned by an exiting process.
    pub fn release(&self, pid: usize) {
        if let Some(entries) = self.notifications.borrow_mut().remove(&pid) {
            for entry in entries {
                if let Some(queue) = entry.upgrade() {
                    queue.clear_notify(pid);
                }
            }
        }
        for queue in self.entries.borrow().values() {
            queue.clear_notify(pid);
        }
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        let mut charges = self.charges.borrow_mut();
        let used = charges.get_mut(&self.uid).unwrap();
        *used -= self.bytes;
        if *used == 0 {
            charges.remove(&self.uid);
        }
    }
}

pub(crate) struct Queue {
    name: Vec<u8>,
    inode: u64,
    maxmsg: usize,
    msgsize: usize,
    uid: u32,
    gid: u32,
    mode: u32,
    messages: RefCell<VecDeque<Message>>,
    notify: RefCell<Option<Notify>>,
    receivers: Cell<usize>,
    read_epoch: Cell<u64>,
    write_epoch: Cell<u64>,
    _charge: Charge,
}

pub(crate) struct Message {
    pub data: Vec<u8>,
    pub priority: u32,
}

#[derive(Clone, Copy)]
pub(crate) struct Notify {
    pub pid: usize,
    pub value: u64,
    pub signo: i32,
    pub notify: i32,
}

impl Queue {
    pub fn name(&self) -> &[u8] {
        &self.name
    }

    pub fn inode(&self) -> u64 {
        self.inode
    }

    pub fn maxmsg(&self) -> usize {
        self.maxmsg
    }

    pub fn msgsize(&self) -> usize {
        self.msgsize
    }

    pub fn uid(&self) -> u32 {
        self.uid
    }

    pub fn gid(&self) -> u32 {
        self.gid
    }

    pub fn mode(&self) -> u32 {
        self.mode
    }

    pub fn current(&self) -> usize {
        self.messages.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.messages.borrow().is_empty()
    }

    pub fn is_full(&self) -> bool {
        self.messages.borrow().len() >= self.maxmsg
    }

    /// Insert a message in descending priority order, preserving FIFO order per priority.
    pub fn push(&self, priority: u32, data: Vec<u8>) -> Result<(), ()> {
        let mut messages = self.messages.borrow_mut();
        if messages.len() >= self.maxmsg {
            return Err(());
        }
        messages.try_reserve(1).map_err(|_| ())?;
        let index = messages
            .iter()
            .position(|message| message.priority < priority)
            .unwrap_or(messages.len());
        messages.insert(index, Message { data, priority });
        self.read_epoch.set(self.read_epoch.get().wrapping_add(1));
        Ok(())
    }

    pub fn pop(&self) -> Option<Message> {
        let message = self.messages.borrow_mut().pop_front()?;
        self.write_epoch.set(self.write_epoch.get().wrapping_add(1));
        Some(message)
    }

    pub fn epochs(&self) -> (u64, u64) {
        (self.read_epoch.get(), self.write_epoch.get())
    }

    /// Register a one-shot notification, rejecting a second registration.
    pub fn register_notify(&self, notification: Notify) -> bool {
        let mut notify = self.notify.borrow_mut();
        if notify.is_some() {
            return false;
        }
        *notify = Some(notification);
        true
    }

    pub fn take_notify(&self) -> Option<Notify> {
        self.notify.borrow_mut().take()
    }

    pub fn clear_notify(&self, pid: usize) {
        let mut notify = self.notify.borrow_mut();
        if notify.as_ref().is_some_and(|notify| notify.pid == pid) {
            *notify = None;
        }
    }

    pub fn notify(&self) -> Option<Notify> {
        *self.notify.borrow()
    }

    pub fn receivers(&self) -> usize {
        self.receivers.get()
    }

    pub fn receive_guard(self: &Rc<Self>) -> Receiver {
        self.receivers.set(self.receivers.get().saturating_add(1));
        Receiver {
            queue: Rc::clone(self),
        }
    }
}

/// Tracks a thread blocked in `mq_timedreceive` so senders can suppress notifications.
pub(crate) struct Receiver {
    queue: Rc<Queue>,
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.queue
            .receivers
            .set(self.queue.receivers.get().saturating_sub(1));
    }
}
