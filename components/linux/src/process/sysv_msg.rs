// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Message queues owned by the Linux IPC namespace.

use super::sysv_ipc::{Ids, Object, Permissions};
use alloc::{
    collections::VecDeque,
    rc::{Rc, Weak},
    string::String,
    vec::Vec,
};
use core::{cell::RefCell, fmt::Write};

pub(crate) use super::sysv_ipc::MAX_IDS as MAX_QUEUES;
pub(crate) const MAX_MESSAGE: usize = 8192;
pub(crate) const DEFAULT_QUEUE_BYTES: usize = 16_384;
pub(crate) type QueueHandle = Object<Queue>;

pub(crate) struct Table {
    ids: Ids<Queue>,
}

pub(crate) struct Queue {
    pub permissions: Permissions,
    pub changed: u64,
    pub sent: u64,
    pub received: u64,
    pub sender: usize,
    pub receiver: usize,
    pub limit: usize,
    pub bytes: usize,
    pub messages: VecDeque<Message>,
    pub removed: bool,
    waiters: Vec<(usize, Weak<()>)>,
}

pub(crate) struct Message {
    pub kind: i64,
    pub data: Vec<u8>,
}

impl Table {
    pub fn new() -> Self {
        Self { ids: Ids::new() }
    }

    pub fn get(&self, id: usize) -> Option<QueueHandle> {
        self.ids.get(id)
    }

    pub fn slot(&self, index: usize) -> Option<QueueHandle> {
        self.ids.slot(index)
    }

    pub fn by_key(&self, key: i32) -> Option<QueueHandle> {
        self.ids.by_key(key)
    }

    pub fn create(&mut self, key: i32, mode: u16, uid: u32, gid: u32, time: u64) -> Option<usize> {
        self.ids.insert(key, |id| Queue {
            permissions: Permissions::new(id, key, mode, uid, gid),
            changed: time,
            sent: 0,
            received: 0,
            sender: 0,
            receiver: 0,
            limit: DEFAULT_QUEUE_BYTES,
            bytes: 0,
            messages: VecDeque::new(),
            removed: false,
            waiters: Vec::new(),
        })
    }

    pub fn remove(&mut self, queue: &mut Queue, woken: &RefCell<Vec<usize>>) {
        self.ids.remove(queue.permissions.id, queue.permissions.key);
        queue.removed = true;
        queue.messages.clear();
        queue.bytes = 0;
        queue.wake(woken);
    }

    pub fn max_slot(&self) -> usize {
        self.ids.max_slot()
    }

    // REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/ipc/msg.c?h=v6.12
    pub fn proc_snapshot(&self) -> Vec<u8> {
        let mut output = String::from(
            "       key      msqid perms      cbytes       qnum lspid lrpid   uid   gid  cuid  cgid      stime      rtime      ctime\n",
        );
        for queue in self.ids.objects() {
            let queue = queue.borrow();
            let _ = writeln!(
                output,
                "{:>10} {:>10}  {:>4o}  {:>10} {:>10} {:>5} {:>5} {:>5} {:>5} {:>5} {:>5} {:>10} {:>10} {:>10}",
                queue.permissions.key,
                queue.permissions.id,
                queue.permissions.mode,
                queue.bytes,
                queue.messages.len(),
                queue.sender,
                queue.receiver,
                queue.permissions.uid,
                queue.permissions.gid,
                queue.permissions.cuid,
                queue.permissions.cgid,
                queue.sent,
                queue.received,
                queue.changed,
            );
        }
        output.into_bytes()
    }

    pub fn usage(&self) -> (usize, usize, usize) {
        self.ids.objects().fold(
            (self.ids.objects().len(), 0, 0),
            |(queues, messages, bytes), queue| {
                let queue = queue.borrow();
                (queues, messages + queue.messages.len(), bytes + queue.bytes)
            },
        )
    }
}

impl Queue {
    pub fn wait(
        &mut self,
        pid: usize,
        waiter: &Rc<()>,
    ) -> Result<(), alloc::collections::TryReserveError> {
        self.waiters.retain(|(_, token)| token.strong_count() != 0);
        let token = Rc::downgrade(waiter);
        if !self.waiters.iter().any(|(_, other)| other.ptr_eq(&token)) {
            self.waiters.try_reserve(1)?;
            self.waiters.push((pid, token));
        }
        Ok(())
    }

    pub fn wake(&mut self, woken: &RefCell<Vec<usize>>) {
        woken.borrow_mut().extend(
            self.waiters
                .drain(..)
                .filter(|(_, token)| token.strong_count() != 0)
                .map(|(pid, _)| pid),
        );
    }
}
