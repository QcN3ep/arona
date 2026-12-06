// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Allocation-free red-black tree of runnable threads, ordered by virtual runtime.

use super::{
    Thread,
    tree::{self, TreeOps},
};

#[derive(Default)]
pub(super) struct Links {
    node: tree::Node,
    queued: bool,
    sequence: u64,
    cached_key: (u8, i128, u64),
}

struct ReadyOps;

impl TreeOps for ReadyOps {
    type Key = (u8, i128, u64);

    fn key(thread: &Thread) -> Self::Key {
        thread.0.data.lock().ready.cached_key
    }

    fn with_node<R>(thread: &Thread, f: impl FnOnce(&tree::Node) -> R) -> R {
        f(&thread.0.data.lock().ready.node)
    }

    fn with_node_mut<R>(thread: &Thread, f: impl FnOnce(&mut tree::Node) -> R) -> R {
        f(&mut thread.0.data.lock().ready.node)
    }
}

pub(super) struct ReadyQueue {
    tree: tree::Tree<ReadyOps>,
    first: Option<Thread>,
    first_key: Option<(u8, i128, u64)>,
    min_fair_vruntime: Option<i128>,
    pub count: usize,
    pub weight: u64,
    pub fair_count: usize,
    sequence: u64,
}

impl ReadyQueue {
    pub const fn new() -> Self {
        Self {
            tree: tree::Tree::new(),
            first: None,
            first_key: None,
            min_fair_vruntime: None,
            count: 0,
            weight: 0,
            fair_count: 0,
            sequence: 0,
        }
    }

    pub fn first(&self) -> Option<&Thread> {
        self.first.as_ref()
    }

    pub fn first_fair_vruntime(&self) -> Option<i128> {
        self.min_fair_vruntime
    }

    pub fn first_fair(&self) -> Option<Thread> {
        let mut node = self.tree.root().cloned();
        let mut first = None;
        while let Some(thread) = node {
            let data = thread.0.data.lock();
            if data.scheduling.priority == 0 {
                first = Some(thread.clone());
                node = data.ready.node.children[0].clone();
            } else {
                node = data.ready.node.children[1].clone();
            }
        }
        first
    }

    pub fn push(&mut self, thread: Thread) {
        {
            let mut data = thread.0.data.lock();
            data.ready.sequence = self.sequence;
            self.sequence = self
                .sequence
                .checked_add(1)
                .expect("ready sequence exhausted");
        }
        self.restore(thread);
    }

    pub fn restore(&mut self, thread: Thread) {
        let key = {
            let mut data = thread.0.data.lock();
            assert!(!data.ready.queued);
            data.ready.queued = true;
            data.ready.node.red = true;
            if data.scheduling.priority == 0 {
                self.weight += u64::from(data.fair.weight());
                self.fair_count += 1;
                let vruntime = data.fair.vruntime;
                self.min_fair_vruntime = Some(
                    self.min_fair_vruntime
                        .map_or(vruntime, |min| min.min(vruntime)),
                );
            }
            let k = key(&data);
            data.ready.cached_key = k;
            k
        };
        if self
            .first_key
            .as_ref()
            .is_none_or(|first_key| key < *first_key)
        {
            self.first = Some(thread.clone());
            self.first_key = Some(key);
        }
        self.tree.insert(thread, key);
        self.count += 1;
    }

    pub fn remove(&mut self, thread: &Thread) {
        let key = ReadyOps::key(thread);
        assert!(thread.0.data.lock().ready.queued);
        self.tree.remove(key);
        self.first = self.tree.minimum();
        self.first_key = self.first.as_ref().map(ReadyOps::key);
        self.count -= 1;
        let mut data = thread.0.data.lock();
        if data.scheduling.priority == 0 {
            self.weight -= u64::from(data.fair.weight());
            self.fair_count -= 1;
            if self.fair_count == 0 {
                self.min_fair_vruntime = None;
            } else if Some(data.fair.vruntime) == self.min_fair_vruntime {
                self.min_fair_vruntime = self.first_fair().map(|t| t.0.data.lock().fair.vruntime);
            }
        }
        data.ready.node = tree::Node::default();
        data.ready.queued = false;
    }

    pub fn pop(&mut self) -> Option<Thread> {
        let first = self.first.clone()?;
        self.remove(&first);
        Some(first)
    }
}

pub(super) fn precedes(left: &Thread, right: &Thread) -> bool {
    let left = key(&left.0.data.lock());
    let right = ReadyOps::key(right);
    left.0 < right.0 || left.0 == 255 && right.0 == 255 && left.1 <= right.1
}

fn key(data: &super::ThreadData) -> (u8, i128, u64) {
    let priority = data.scheduling.priority;
    (
        255 - priority,
        if priority == 0 { data.fair.vruntime } else { 0 },
        data.ready.sequence,
    )
}
