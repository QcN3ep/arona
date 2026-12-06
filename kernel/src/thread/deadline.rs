// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Allocation-free deadline ordering using links owned by waiting threads.

use super::{
    Thread,
    tree::{self, TreeOps},
};

#[derive(Default)]
pub(super) struct Links {
    node: tree::Node,
    pub queued: bool,
    at: u64,
}

struct DeadlineOps;

impl TreeOps for DeadlineOps {
    type Key = (u64, u64);

    fn key(thread: &Thread) -> Self::Key {
        (thread.0.data.lock().deadline.at, thread.id())
    }

    fn with_node<R>(thread: &Thread, f: impl FnOnce(&tree::Node) -> R) -> R {
        f(&thread.0.data.lock().deadline.node)
    }

    fn with_node_mut<R>(thread: &Thread, f: impl FnOnce(&mut tree::Node) -> R) -> R {
        f(&mut thread.0.data.lock().deadline.node)
    }
}

pub(super) struct DeadlineQueue {
    tree: tree::Tree<DeadlineOps>,
    first: Option<Thread>,
}

impl DeadlineQueue {
    pub const fn new() -> Self {
        Self {
            tree: tree::Tree::new(),
            first: None,
        }
    }

    pub fn insert(&mut self, thread: Thread, at: u64) {
        {
            let mut data = thread.0.data.lock();
            assert!(!data.deadline.queued);
            data.deadline.queued = true;
            data.deadline.node.red = true;
            data.deadline.at = at;
        }
        let key = DeadlineOps::key(&thread);
        if self
            .first
            .as_ref()
            .is_none_or(|first| key < DeadlineOps::key(first))
        {
            self.first = Some(thread.clone());
        }
        self.tree.insert(thread, key);
    }

    pub fn remove(&mut self, thread: &Thread) {
        let key = DeadlineOps::key(thread);
        assert!(thread.0.data.lock().deadline.queued);
        self.tree.remove(key);
        self.first = self.tree.minimum();
        thread.0.data.lock().deadline = Links::default();
    }

    pub fn pop_due(&mut self, now: u64) -> Option<Thread> {
        let first = self.first.clone()?;
        if DeadlineOps::key(&first).0 > now {
            return None;
        }
        self.remove(&first);
        Some(first)
    }

    pub fn next_deadline(&self) -> Option<u64> {
        self.first.as_ref().map(|first| DeadlineOps::key(first).0)
    }
}
