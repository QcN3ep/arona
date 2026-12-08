// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Pipe byte queues and endpoint lifetime.

use alloc::{
    collections::{BTreeMap, VecDeque},
    rc::{Rc, Weak},
    vec::Vec,
};
use core::{
    cell::RefCell,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_PIPE: AtomicU64 = AtomicU64::new(1);

pub(crate) const PIPE_BUF: usize = 4096;
const DEFAULT_CAPACITY: usize = 16 * PIPE_BUF;
pub(crate) const PIPE_MAX_SIZE: usize = 1024 * 1024;
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum CapacityError {
    InvalidSize,
    PermissionDenied,
    Busy,
}

struct Pipe {
    id: u64,
    bytes: VecDeque<u8>,
    capacity: usize,
    readers: usize,
    writers: usize,
    opened_readers: u64,
    opened_writers: u64,
    read_reserved: bool,
    waiters: Vec<usize>,
    woken: Rc<RefCell<Vec<usize>>>,
    read_epoch: u64,
    write_epoch: u64,
}

#[derive(Default)]
pub(crate) struct NamedPipes(BTreeMap<super::flock::Inode, Weak<RefCell<Pipe>>>);

pub(crate) struct NamedNode<'a> {
    pub file: fs::File<'a>,
    pub path: Rc<Vec<u8>>,
}

pub(crate) enum OpenError {
    NoReader,
    NoMemory,
}

impl NamedPipes {
    pub fn open(
        &mut self,
        identity: super::flock::Inode,
        woken: &Rc<RefCell<Vec<usize>>>,
        flags: u32,
    ) -> Result<(PipeEnd, Option<u64>), OpenError> {
        self.0.retain(|_, pipe| pipe.strong_count() != 0);
        let pipe = match self.0.get(&identity).and_then(Weak::upgrade) {
            Some(pipe) => pipe,
            None => {
                let pipe = Pipe::new(woken).map_err(|()| OpenError::NoMemory)?;
                self.0.insert(identity, Rc::downgrade(&pipe));
                pipe
            }
        };
        let read = flags & 3 != 1;
        let write = flags & 3 != 0;
        let nonblocking = flags & super::O_NONBLOCK != 0;
        let state = pipe.borrow();
        let (peers, opened) = if read {
            (state.writers, state.opened_writers)
        } else {
            (state.readers, state.opened_readers)
        };
        if !read && nonblocking && peers == 0 {
            return Err(OpenError::NoReader);
        }
        let waiting = (!(nonblocking || read && write) && peers == 0).then_some(opened);
        let suppress_hup = (read && !write && nonblocking && peers == 0).then_some(opened);
        drop(state);
        Ok((PipeEnd::attach(pipe, read, write, suppress_hup), waiting))
    }
}

impl Pipe {
    fn new(woken: &Rc<RefCell<Vec<usize>>>) -> Result<Rc<RefCell<Self>>, ()> {
        let capacity = DEFAULT_CAPACITY.min(PIPE_MAX_SIZE);
        let id = NEXT_PIPE
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| ())?;
        Ok(Rc::new(RefCell::new(Self {
            id,
            bytes: VecDeque::new(),
            capacity,
            readers: 0,
            writers: 0,
            opened_readers: 0,
            opened_writers: 0,
            read_reserved: false,
            waiters: Vec::new(),
            woken: Rc::clone(woken),
            read_epoch: 0,
            write_epoch: 0,
        })))
    }

    fn drain(&mut self, count: usize) {
        self.bytes.drain(..count);
        self.write_epoch = self.write_epoch.wrapping_add(1);
    }

    fn notify(&mut self) {
        if !self.waiters.is_empty() {
            self.woken.borrow_mut().extend(self.waiters.drain(..));
        }
    }
}

pub(crate) struct PipeEnd {
    pipe: Rc<RefCell<Pipe>>,
    pub read: bool,
    pub write: bool,
    suppress_hup: Option<u64>,
}

/// Reserves the unread prefix across an asynchronous write to another descriptor.
pub(crate) struct PipeRead {
    pipe: Rc<RefCell<Pipe>>,
    length: usize,
}

impl PipeEnd {
    pub fn pair(woken: &Rc<RefCell<Vec<usize>>>) -> Result<(Self, Self), ()> {
        let pipe = Pipe::new(woken)?;
        Ok((
            Self::attach(Rc::clone(&pipe), true, false, None),
            Self::attach(pipe, false, true, None),
        ))
    }

    fn attach(pipe: Rc<RefCell<Pipe>>, read: bool, write: bool, suppress_hup: Option<u64>) -> Self {
        let mut state = pipe.borrow_mut();
        if read {
            state.readers += 1;
            state.opened_readers = state.opened_readers.wrapping_add(1);
            state.write_epoch = state.write_epoch.wrapping_add(1);
        }
        if write {
            state.writers += 1;
            state.opened_writers = state.opened_writers.wrapping_add(1);
            state.read_epoch = state.read_epoch.wrapping_add(1);
        }
        state.notify();
        drop(state);
        Self {
            pipe,
            read,
            write,
            suppress_hup,
        }
    }

    pub fn rendezvous(&self, generation: u64) -> bool {
        let state = self.pipe.borrow();
        generation
            != if self.read {
                state.opened_writers
            } else {
                state.opened_readers
            }
    }

    pub fn add_waiter(&self, pid: usize) {
        let mut pipe = self.pipe.borrow_mut();
        if !pipe.waiters.contains(&pid) {
            pipe.waiters.push(pid);
        }
    }

    pub fn inode(&self) -> u64 {
        self.pipe.borrow().id
    }

    pub fn slices<R>(&self, f: impl FnOnce(&[u8], &[u8]) -> R) -> R {
        let pipe = self.pipe.borrow();
        let (head, tail) = pipe.bytes.as_slices();
        f(head, tail)
    }

    pub fn consume(&self, count: usize) {
        let mut pipe = self.pipe.borrow_mut();
        if count != 0 {
            pipe.drain(count);
            pipe.notify();
        }
    }

    pub fn same_pipe(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.pipe, &other.pipe)
    }

    pub fn readable(&self) -> usize {
        let pipe = self.pipe.borrow();
        if pipe.read_reserved {
            0
        } else {
            pipe.bytes.len()
        }
    }

    pub fn reserve_read(&self, limit: usize) -> PipeRead {
        let mut pipe = self.pipe.borrow_mut();
        debug_assert!(!pipe.read_reserved);
        let length = limit.min(pipe.bytes.len());
        debug_assert_ne!(length, 0);
        pipe.read_reserved = true;
        PipeRead {
            pipe: Rc::clone(&self.pipe),
            length,
        }
    }

    pub fn available(&self) -> usize {
        self.pipe.borrow().bytes.len()
    }

    pub fn capacity(&self) -> usize {
        self.pipe.borrow().capacity
    }

    // REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/fs/pipe.c?h=v6.12
    pub fn set_capacity(&self, requested: u32, privileged: bool) -> Result<usize, CapacityError> {
        if requested > 1 << 31 {
            return Err(CapacityError::InvalidSize);
        }
        let capacity = (requested as usize).max(PIPE_BUF).next_power_of_two();
        let mut pipe = self.pipe.borrow_mut();
        let previous = pipe.capacity;
        if capacity == previous {
            return Ok(capacity);
        }
        if capacity > previous && capacity > PIPE_MAX_SIZE && !privileged {
            return Err(CapacityError::PermissionDenied);
        }
        if capacity < pipe.bytes.len() {
            return Err(CapacityError::Busy);
        }
        if capacity < previous && pipe.bytes.is_empty() {
            pipe.bytes = VecDeque::new();
        }
        pipe.capacity = capacity;
        if capacity > previous {
            pipe.write_epoch = pipe.write_epoch.wrapping_add(1);
            pipe.notify();
        }
        Ok(capacity)
    }

    pub fn free(&self) -> usize {
        let pipe = self.pipe.borrow();
        pipe.capacity - pipe.bytes.len()
    }
    pub fn peer_closed(&self) -> bool {
        let pipe = self.pipe.borrow();
        if self.read {
            pipe.writers == 0
        } else {
            pipe.readers == 0
        }
    }
    pub fn reserve_write(&self, count: usize) -> Result<(), alloc::collections::TryReserveError> {
        let mut pipe = self.pipe.borrow_mut();
        debug_assert!(count <= pipe.capacity - pipe.bytes.len());
        pipe.bytes.try_reserve(count)
    }

    pub fn write(&self, bytes: &[u8]) -> Result<(), alloc::collections::TryReserveError> {
        self.enqueue(bytes.len(), bytes.iter().copied())
    }

    pub fn write_slices(
        &self,
        head: &[u8],
        tail: &[u8],
    ) -> Result<(), alloc::collections::TryReserveError> {
        self.enqueue(head.len() + tail.len(), head.iter().chain(tail).copied())
    }

    pub fn write_zeroes(&self, count: usize) -> Result<(), alloc::collections::TryReserveError> {
        self.enqueue(count, core::iter::repeat_n(0, count))
    }

    fn enqueue(
        &self,
        count: usize,
        bytes: impl Iterator<Item = u8>,
    ) -> Result<(), alloc::collections::TryReserveError> {
        if count == 0 {
            return Ok(());
        }
        self.reserve_write(count)?;
        let mut pipe = self.pipe.borrow_mut();
        pipe.bytes.extend(bytes);
        pipe.read_epoch = pipe.read_epoch.wrapping_add(1);
        pipe.notify();
        Ok(())
    }

    pub fn epochs(&self) -> (u64, u64) {
        let pipe = self.pipe.borrow();
        (pipe.read_epoch, pipe.write_epoch)
    }

    pub fn readiness(&self) -> u16 {
        let pipe = self.pipe.borrow();
        let mut ready = 0;
        if self.read {
            ready |= u16::from(!pipe.read_reserved && !pipe.bytes.is_empty());
            if pipe.writers == 0 && self.suppress_hup != Some(pipe.opened_writers) {
                ready |= 0x10;
            }
        }
        if self.write {
            if pipe.capacity - pipe.bytes.len() >= PIPE_BUF {
                ready |= 4;
            }
            if pipe.readers == 0 {
                ready |= 8;
            }
        }
        ready
    }
}

impl PipeRead {
    pub fn copy(&self) -> Result<Vec<u8>, alloc::collections::TryReserveError> {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(self.length)?;
        bytes.extend(self.pipe.borrow().bytes.iter().take(self.length));
        Ok(bytes)
    }

    pub fn consume(self, count: usize) {
        debug_assert!(count <= self.length);
        if count != 0 {
            self.pipe.borrow_mut().drain(count);
        }
    }
}

impl Drop for PipeRead {
    fn drop(&mut self) {
        let mut pipe = self.pipe.borrow_mut();
        pipe.read_reserved = false;
        if !pipe.bytes.is_empty() {
            pipe.read_epoch = pipe.read_epoch.wrapping_add(1);
        }
        pipe.notify();
    }
}

impl Drop for PipeEnd {
    fn drop(&mut self) {
        let mut pipe = self.pipe.borrow_mut();
        if self.read {
            pipe.readers -= 1;
            pipe.write_epoch = pipe.write_epoch.wrapping_add(1);
        }
        if self.write {
            pipe.writers -= 1;
            pipe.read_epoch = pipe.read_epoch.wrapping_add(1);
        }
        pipe.notify();
    }
}
