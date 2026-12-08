// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Inode watches shared by Linux guests in one PID namespace.

use alloc::{
    collections::{BTreeMap, VecDeque},
    rc::{Rc, Weak},
    vec::Vec,
};
use core::cell::{Cell, RefCell};

use crate::process::namespace::PidNamespace;

pub(crate) type Inode = (u64, u64);
pub(crate) const ACCESS: u32 = 0x1;
pub(crate) const MODIFY: u32 = 0x2;
pub(crate) const ATTRIB: u32 = 0x4;
pub(crate) const CLOSE_WRITE: u32 = 0x8;
pub(crate) const CLOSE_NOWRITE: u32 = 0x10;
pub(crate) const OPEN: u32 = 0x20;
pub(crate) const MOVED_FROM: u32 = 0x40;
pub(crate) const MOVED_TO: u32 = 0x80;
pub(crate) const MOVE_SELF: u32 = 0x800;
pub(crate) const CREATE: u32 = 0x100;
pub(crate) const DELETE: u32 = 0x200;
pub(crate) const DELETE_SELF: u32 = 0x400;
pub(crate) const EXCL_UNLINK: u32 = 0x0400_0000;
pub(crate) const ISDIR: u32 = 0x4000_0000;
pub(crate) const MASK_ADD: u32 = 0x2000_0000;
pub(crate) const MASK_CREATE: u32 = 0x1000_0000;
pub(crate) const ONESHOT: u32 = 0x8000_0000;
const UNMOUNT: u32 = 0x2000;
const IGNORED: u32 = 0x8000;
const OVERFLOW: u32 = 0x4000;
const QUEUE_LIMIT: usize = 16_384;

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Event {
    wd: i32,
    mask: u32,
    cookie: u32,
    name: Vec<u8>,
}

impl Event {
    pub fn size(&self) -> usize {
        16 + if self.name.is_empty() {
            0
        } else {
            (self.name.len() + 1).next_multiple_of(16)
        }
    }

    pub fn encode(&self, bytes: &mut [u8]) {
        bytes[..4].copy_from_slice(&self.wd.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.mask.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.cookie.to_le_bytes());
        bytes[12..16].copy_from_slice(&((self.size() - 16) as u32).to_le_bytes());
        bytes[16..16 + self.name.len()].copy_from_slice(&self.name);
    }
}

struct Watch {
    wd: i32,
    mask: u32,
}

#[derive(Default)]
pub(crate) struct Instance {
    marks: RefCell<BTreeMap<Inode, Watch>>,
    pub(crate) events: RefCell<VecDeque<Event>>,
    pub(crate) epoch: Cell<u64>,
    next: Cell<i32>,
}

pub(crate) fn metadata() -> fs::Metadata {
    fs::Metadata {
        device: 0x0103,
        inode: 0x10,
        mount: 0x8000_0000_0904_1934,
        mode: 0o600,
        links: 1,
        ..fs::Metadata::default()
    }
}

impl Instance {
    pub fn append_fdinfo(&self, output: &mut alloc::string::String) {
        use core::fmt::Write;

        for (&(device, inode), watch) in self.marks.borrow().iter() {
            let (major, minor) = crate::vfs::mount::device_parts(device);
            let sdev = (u64::from(major) << 20) | u64::from(minor);
            let _ = writeln!(
                output,
                "inotify wd:{:x} ino:{inode:x} sdev:{sdev:x} mask:{:x} ignored_mask:0",
                watch.wd, watch.mask,
            );
        }
    }

    pub fn add(&self, inode: Inode, mask: u32) -> Result<i32, crate::syscall::abi::Errno> {
        use crate::syscall::abi::{EEXIST, ENOSPC};
        let mut marks = self.marks.borrow_mut();
        if let Some(watch) = marks.get_mut(&inode) {
            if mask & MASK_CREATE != 0 {
                return Err(EEXIST);
            }
            let events = mask & (0xfff | ONESHOT | EXCL_UNLINK);
            watch.mask = if mask & MASK_ADD != 0 {
                watch.mask | events
            } else {
                events
            };
            return Ok(watch.wd);
        }
        let wd = self.next.get().checked_add(1).ok_or(ENOSPC)?;
        self.next.set(wd);
        marks.insert(
            inode,
            Watch {
                wd,
                mask: mask & (0xfff | ONESHOT | EXCL_UNLINK),
            },
        );
        Ok(wd)
    }

    pub fn remove(&self, wd: i32) -> bool {
        let mut marks = self.marks.borrow_mut();
        let key = marks
            .iter()
            .find_map(|(key, watch)| (watch.wd == wd).then_some(*key));
        let Some(key) = key else { return false };
        marks.remove(&key);
        self.enqueue(Event {
            wd,
            mask: IGNORED,
            cookie: 0,
            name: Vec::new(),
        });
        true
    }

    fn notify(
        &self,
        inode: Inode,
        mask: u32,
        cookie: u32,
        name: &[u8],
        deleted: bool,
        unlinked: bool,
    ) -> bool {
        let mut marks = self.marks.borrow_mut();
        let Some(watch) = marks.get(&inode) else {
            return false;
        };
        if unlinked && watch.mask & EXCL_UNLINK != 0 {
            return false;
        }
        let wd = watch.wd;
        let selected = mask == UNMOUNT || watch.mask & mask != 0;
        let remove = deleted || selected && watch.mask & ONESHOT != 0;
        if selected {
            self.enqueue(Event {
                wd,
                mask,
                cookie,
                name: name.to_vec(),
            });
        }
        if remove {
            marks.remove(&inode);
            self.enqueue(Event {
                wd,
                mask: IGNORED,
                cookie: 0,
                name: Vec::new(),
            });
        }
        selected || remove
    }

    fn enqueue(&self, event: Event) {
        let mut events = self.events.borrow_mut();
        if events.back() == Some(&event) {
            return;
        }
        if events.len() >= QUEUE_LIMIT {
            if events.len() == QUEUE_LIMIT {
                events.push_back(Event {
                    wd: -1,
                    mask: OVERFLOW,
                    cookie: 0,
                    name: Vec::new(),
                });
            } else {
                return;
            }
        } else {
            events.push_back(event);
        }
        self.epoch.set(self.epoch.get().wrapping_add(1));
    }
}

#[derive(Default)]
pub(crate) struct Watches {
    instances: RefCell<Vec<Weak<Instance>>>,
    cookie: Cell<u32>,
    open: RefCell<BTreeMap<Inode, OpenInode>>,
}

#[derive(Default)]
struct OpenInode {
    count: usize,
    deleted: bool,
}

/// Holds an inode live for the lifetime of a Linux open file description.
pub(crate) struct Lifetime {
    namespace: Weak<PidNamespace>,
    inode: Inode,
    close_mask: Cell<u32>,
    session: RefCell<Option<Rc<fs::client::FileConnection>>>,
}

impl Lifetime {
    pub fn new(namespace: &Rc<PidNamespace>, inode: Inode) -> Rc<Self> {
        namespace
            .inotify
            .open
            .borrow_mut()
            .entry(inode)
            .or_default()
            .count += 1;
        Rc::new(Self {
            namespace: Rc::downgrade(namespace),
            inode,
            close_mask: Cell::new(0),
            session: RefCell::default(),
        })
    }

    pub fn opened(&self, writable: bool, directory: bool, session: Rc<fs::client::FileConnection>) {
        let kind = if directory { ISDIR } else { 0 };
        self.close_mask
            .set(kind | if writable { CLOSE_WRITE } else { CLOSE_NOWRITE });
        *self.session.borrow_mut() = Some(session);
        if let Some(namespace) = self.namespace.upgrade()
            && self.notify(&namespace, OPEN | kind, true)
        {
            wake(&namespace);
        }
    }

    pub fn io(&self, mask: u32) {
        if self.close_mask.get() != 0
            && let Some(namespace) = self.namespace.upgrade()
            && self.notify(&namespace, mask | self.close_mask.get() & ISDIR, false)
        {
            wake(&namespace);
        }
    }

    fn notify(&self, namespace: &PidNamespace, mask: u32, original: bool) -> bool {
        let watches = &namespace.inotify;
        let mut notified = false;
        if watches.interested(mask)
            && let Some(session) = self.session.borrow().as_ref()
            && let Ok(now) = runtime::thread::now_ns()
            && let Ok(Some((name, unlinked))) =
                session.dentry(original, now.saturating_add(10_000_000_000))
        {
            notified |= watches.notify_entry(name.parent, mask, 0, &name.name, false, unlinked);
        }
        notified | watches.notify(self.inode, mask, 0, &[], false)
    }
}

impl Drop for Lifetime {
    fn drop(&mut self) {
        let Some(namespace) = self.namespace.upgrade() else {
            return;
        };
        let mask = self.close_mask.get();
        let mut notified = mask != 0 && self.notify(&namespace, mask, false);
        let mut open = namespace.inotify.open.borrow_mut();
        let entry = open.get_mut(&self.inode).expect("retained inotify inode");
        entry.count -= 1;
        if entry.count == 0 {
            let deleted = entry.deleted;
            open.remove(&self.inode);
            if deleted {
                notified |= namespace
                    .inotify
                    .notify(self.inode, DELETE_SELF, 0, &[], true);
            }
        }
        if notified {
            wake(&namespace);
        }
    }
}

pub(crate) fn wake(namespace: &PidNamespace) {
    namespace
        .woken
        .borrow_mut()
        .extend(namespace.processes.borrow().keys().copied());
}

impl Watches {
    pub fn unmount(&self, device: u64) -> bool {
        let mut notified = false;
        for instance in self.instances.borrow().iter().filter_map(Weak::upgrade) {
            let inodes: Vec<_> = instance
                .marks
                .borrow()
                .keys()
                .copied()
                .filter(|inode| inode.0 == device)
                .collect();
            for inode in inodes {
                notified |= instance.notify(inode, UNMOUNT, 0, &[], true, false);
            }
        }
        notified
    }

    pub fn deleted(&self, inode: Inode) -> bool {
        if let Some(open) = self.open.borrow_mut().get_mut(&inode) {
            open.deleted = true;
            return false;
        }
        self.notify(inode, DELETE_SELF, 0, &[], true)
    }

    pub fn next_cookie(&self) -> u32 {
        let cookie = self.cookie.get().wrapping_add(1).max(1);
        self.cookie.set(cookie);
        cookie
    }

    pub fn instance(&self) -> Rc<Instance> {
        let instance = Rc::new(Instance::default());
        let mut instances = self.instances.borrow_mut();
        instances.retain(|instance| instance.strong_count() != 0);
        instances.push(Rc::downgrade(&instance));
        instance
    }

    pub fn active(&self) -> bool {
        self.instances
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .any(|instance| !instance.marks.borrow().is_empty())
    }

    fn interested(&self, mask: u32) -> bool {
        self.instances
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .any(|instance| {
                instance
                    .marks
                    .borrow()
                    .values()
                    .any(|watch| watch.mask & mask != 0)
            })
    }

    pub fn notify(&self, inode: Inode, mask: u32, cookie: u32, name: &[u8], deleted: bool) -> bool {
        self.notify_entry(inode, mask, cookie, name, deleted, false)
    }

    pub fn notify_entry(
        &self,
        inode: Inode,
        mask: u32,
        cookie: u32,
        name: &[u8],
        deleted: bool,
        unlinked: bool,
    ) -> bool {
        let mut notified = false;
        for instance in self.instances.borrow().iter().filter_map(Weak::upgrade) {
            notified |= instance.notify(inode, mask, cookie, name, deleted, unlinked);
        }
        notified
    }
}
