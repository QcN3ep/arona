// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Shared Left-Leaning Red-Black tree operations for thread queues.

use core::marker::PhantomData;

use super::Thread;

#[derive(Default)]
pub(super) struct Node {
    pub children: [Option<Thread>; 2],
    pub red: bool,
}

pub(super) trait TreeOps {
    type Key: Ord + Copy;

    fn key(thread: &Thread) -> Self::Key;
    fn with_node<R>(thread: &Thread, f: impl FnOnce(&Node) -> R) -> R;
    fn with_node_mut<R>(thread: &Thread, f: impl FnOnce(&mut Node) -> R) -> R;
}

pub(super) struct Tree<O> {
    root: Option<Thread>,
    _ops: PhantomData<O>,
}

impl<O: TreeOps> Tree<O> {
    pub const fn new() -> Self {
        Self {
            root: None,
            _ops: PhantomData,
        }
    }

    pub fn root(&self) -> Option<&Thread> {
        self.root.as_ref()
    }

    pub fn insert(&mut self, thread: Thread, key: O::Key) {
        self.root = Some(insert::<O>(self.root.take(), thread, key));
        set_red::<O>(self.root.as_ref().unwrap(), false);
    }

    pub fn remove(&mut self, key: O::Key) {
        let root = self.root.take().expect("missing tree root");
        if !is_red::<O>(&child::<O>(&root, 0)) && !is_red::<O>(&child::<O>(&root, 1)) {
            set_red::<O>(&root, true);
        }
        self.root = remove::<O>(root, key);
        if let Some(root) = &self.root {
            set_red::<O>(root, false);
        }
    }

    pub fn minimum(&self) -> Option<Thread> {
        self.root.clone().map(minimum::<O>)
    }
}

fn child<O: TreeOps>(thread: &Thread, direction: usize) -> Option<Thread> {
    O::with_node(thread, |node| node.children[direction].clone())
}

fn take_child<O: TreeOps>(thread: &Thread, direction: usize) -> Option<Thread> {
    O::with_node_mut(thread, |node| node.children[direction].take())
}

fn set_child<O: TreeOps>(thread: &Thread, direction: usize, child: Option<Thread>) {
    O::with_node_mut(thread, |node| node.children[direction] = child);
}

fn is_red<O: TreeOps>(thread: &Option<Thread>) -> bool {
    thread
        .as_ref()
        .is_some_and(|thread| O::with_node(thread, |node| node.red))
}

fn set_red<O: TreeOps>(thread: &Thread, red: bool) {
    O::with_node_mut(thread, |node| node.red = red);
}

fn minimum<O: TreeOps>(mut thread: Thread) -> Thread {
    while let Some(left) = child::<O>(&thread, 0) {
        thread = left;
    }
    thread
}

// REFERENCE: https://www.cs.princeton.edu/~rs/talks/LLRB/LLRB.pdf
// Child links own their subtrees. Rotations transfer ownership without parent links or cycles.
fn rotate<O: TreeOps>(root: Thread, direction: usize) -> Thread {
    let next = take_child::<O>(&root, 1 - direction).unwrap();
    set_child::<O>(&root, 1 - direction, take_child::<O>(&next, direction));
    let red = O::with_node(&root, |node| node.red);
    set_red::<O>(&next, red);
    set_red::<O>(&root, true);
    set_child::<O>(&next, direction, Some(root));
    next
}

fn flip<O: TreeOps>(root: &Thread) {
    O::with_node_mut(root, |node| node.red = !node.red);
    for direction in 0..2 {
        let node = child::<O>(root, direction).unwrap();
        O::with_node_mut(&node, |node| node.red = !node.red);
    }
}

fn balance<O: TreeOps>(mut root: Thread) -> Thread {
    if is_red::<O>(&child::<O>(&root, 1)) {
        root = rotate::<O>(root, 0);
    }
    if is_red::<O>(&child::<O>(&root, 0))
        && is_red::<O>(&child::<O>(&child::<O>(&root, 0).unwrap(), 0))
    {
        root = rotate::<O>(root, 1);
    }
    if is_red::<O>(&child::<O>(&root, 0)) && is_red::<O>(&child::<O>(&root, 1)) {
        flip::<O>(&root);
    }
    root
}

fn insert<O: TreeOps>(root: Option<Thread>, thread: Thread, key: O::Key) -> Thread {
    let Some(root) = root else { return thread };
    let direction = usize::from(key >= O::key(&root));
    let subtree = insert::<O>(take_child::<O>(&root, direction), thread, key);
    set_child::<O>(&root, direction, Some(subtree));
    balance::<O>(root)
}

fn move_red_left<O: TreeOps>(mut root: Thread) -> Thread {
    flip::<O>(&root);
    if is_red::<O>(&child::<O>(&child::<O>(&root, 1).unwrap(), 0)) {
        let right = rotate::<O>(take_child::<O>(&root, 1).unwrap(), 1);
        set_child::<O>(&root, 1, Some(right));
        root = rotate::<O>(root, 0);
        flip::<O>(&root);
    }
    root
}

fn move_red_right<O: TreeOps>(mut root: Thread) -> Thread {
    flip::<O>(&root);
    if is_red::<O>(&child::<O>(&child::<O>(&root, 0).unwrap(), 0)) {
        root = rotate::<O>(root, 1);
        flip::<O>(&root);
    }
    root
}

fn take_minimum<O: TreeOps>(mut root: Thread) -> (Thread, Option<Thread>) {
    let Some(left) = child::<O>(&root, 0) else {
        return (root, None);
    };
    if !is_red::<O>(&Some(left.clone())) && !is_red::<O>(&child::<O>(&left, 0)) {
        root = move_red_left::<O>(root);
    }
    let (first, remaining) = take_minimum::<O>(take_child::<O>(&root, 0).unwrap());
    set_child::<O>(&root, 0, remaining);
    (first, Some(balance::<O>(root)))
}

fn remove<O: TreeOps>(mut root: Thread, key: O::Key) -> Option<Thread> {
    if key < O::key(&root) {
        let left = child::<O>(&root, 0).expect("missing tree thread");
        if !is_red::<O>(&Some(left.clone())) && !is_red::<O>(&child::<O>(&left, 0)) {
            root = move_red_left::<O>(root);
        }
        let remaining = remove::<O>(take_child::<O>(&root, 0).unwrap(), key);
        set_child::<O>(&root, 0, remaining);
    } else {
        if is_red::<O>(&child::<O>(&root, 0)) {
            root = rotate::<O>(root, 1);
        }
        if key == O::key(&root) && child::<O>(&root, 1).is_none() {
            return None;
        }
        let right = child::<O>(&root, 1).expect("missing tree thread");
        if !is_red::<O>(&Some(right.clone())) && !is_red::<O>(&child::<O>(&right, 0)) {
            root = move_red_right::<O>(root);
        }
        if key == O::key(&root) {
            let (next, remaining) = take_minimum::<O>(take_child::<O>(&root, 1).unwrap());
            set_child::<O>(&next, 0, take_child::<O>(&root, 0));
            set_child::<O>(&next, 1, remaining);
            let red = O::with_node(&root, |node| node.red);
            set_red::<O>(&next, red);
            root = next;
        } else {
            let remaining = remove::<O>(take_child::<O>(&root, 1).unwrap(), key);
            set_child::<O>(&root, 1, remaining);
        }
    }
    Some(balance::<O>(root))
}
