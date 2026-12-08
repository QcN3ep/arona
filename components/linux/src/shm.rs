// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! System V shared memory segments owned by the compatibility service.

use crate::client::RealtimeClock;
use alloc::{collections::BTreeMap, rc::Rc, string::String};
use core::fmt::Write;
use runtime::{Handle, Memory};

/// Segment limit reported by `IPC_INFO` and enforced on creation.
pub(crate) const MAX_SEGMENTS: usize = 4096;
/// Maximum segment size accepted by `shmget`, matching the reported `shmmax`.
pub(crate) const MAX_SIZE: usize = (isize::MAX as usize) & !4095;
pub(crate) const MAX_PAGES: usize = MAX_SIZE / crate::elf::PAGE_SIZE;

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/ipc/util.h?h=v6.12
const SLOT_BITS: usize = 15;
const SLOT_MASK: usize = (1 << SLOT_BITS) - 1;

pub(crate) struct Table {
    segments: BTreeMap<usize, Segment>,
    pages: usize,
    keys: BTreeMap<i32, usize>,
    sequence: u16,
    clock: RealtimeClock,
}

pub(crate) struct Segment {
    pub(crate) id: usize,
    pub(crate) key: Option<i32>,
    /// Requested byte count reported by `IPC_STAT` as `segsz`.
    pub(crate) size: usize,
    /// Page-rounded mapping length used for the frame count and `SHM_INFO`.
    pub(crate) mapped_length: usize,
    pub(crate) mode: u16,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) cuid: u32,
    pub(crate) cgid: u32,
    pub(crate) cpid: usize,
    pub(crate) lpid: usize,
    pub(crate) nattch: usize,
    pub(crate) atime: i64,
    pub(crate) dtime: i64,
    pub(crate) ctime: i64,
    pub(crate) removed: bool,
    pub(crate) locked: bool,
    pub(crate) frames: Option<Rc<Handle<Memory>>>,
}

/// An active attachment point recorded in a process address space.
#[derive(Clone, Copy)]
pub(crate) struct Attach {
    pub(crate) id: usize,
    pub(crate) mapped_length: usize,
    /// Whether this address space owns a separate attachment count.
    pub(crate) counted: bool,
}

impl Segment {
    pub(crate) fn sequence(&self) -> u16 {
        (self.id >> SLOT_BITS) as u16
    }

    pub(crate) fn status_mode(&self) -> u16 {
        self.mode | if self.removed { 0o1000 } else { 0 } | if self.locked { 0o2000 } else { 0 }
    }

    fn resident_pages(&self) -> usize {
        if self.frames.is_some() {
            self.mapped_length / crate::elf::PAGE_SIZE
        } else {
            0
        }
    }

    /// Check requested permission bits (`rwx` repeated for owner, group, and other).
    pub(crate) fn permits(
        &self,
        identity: &crate::process::AccessIdentity,
        requested: u16,
    ) -> bool {
        if identity.uid == 0 {
            return true;
        }
        let requested = (requested | requested >> 3 | requested >> 6) & 7;
        let granted = if identity.uid == self.uid {
            self.mode >> 6 & 7
        } else if identity.in_group(self.gid) {
            self.mode >> 3 & 7
        } else {
            self.mode & 7
        };
        requested & !granted == 0
    }

    pub(crate) fn set_locked(
        &mut self,
        locked: bool,
        euid: u32,
    ) -> Result<(), crate::syscall::abi::Errno> {
        if euid != 0 && euid != self.uid && euid != self.cuid {
            return Err(crate::syscall::abi::EPERM);
        }
        self.locked = locked;
        Ok(())
    }
}

impl Table {
    pub(crate) fn new(clock: RealtimeClock) -> Self {
        Self {
            segments: BTreeMap::new(),
            pages: 0,
            keys: BTreeMap::new(),
            sequence: 0,
            clock,
        }
    }

    pub(crate) fn by_key(&self, key: i32) -> Option<&Segment> {
        self.keys.get(&key).and_then(|id| self.get(*id))
    }

    pub(crate) fn get(&self, id: usize) -> Option<&Segment> {
        self.segments
            .get(&(id & SLOT_MASK))
            .filter(|entry| entry.id == id)
    }

    pub(crate) fn get_mut(&mut self, id: usize) -> Option<&mut Segment> {
        self.segments
            .get_mut(&(id & SLOT_MASK))
            .filter(|entry| entry.id == id)
    }

    pub(crate) fn slot(&self, index: usize) -> Option<&Segment> {
        self.segments.get(&(index & SLOT_MASK))
    }

    pub(crate) fn realtime_seconds(&self) -> i64 {
        self.clock.seconds()
    }

    /// Record one attachment and its last attaching process.
    pub(crate) fn attach(&mut self, id: usize, pid: usize) {
        let now = self.realtime_seconds();
        if let Some(segment) = self.get_mut(id) {
            segment.nattch = segment.nattch.saturating_add(1);
            segment.atime = now;
            segment.lpid = pid;
        }
    }

    /// Mark a segment removed and destroy it when no attachment remains.
    ///
    /// The key is released immediately so a later `shmget` cannot find it,
    /// while existing attachments keep the segment until the last detach.
    pub(crate) fn mark_removed(&mut self, id: usize) {
        let destroy = match self.get_mut(id) {
            Some(segment) => {
                segment.removed = true;
                segment.nattch == 0
            }
            None => return,
        };
        self.detach_key(id);
        if destroy {
            self.remove(id);
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.segments.len()
    }

    pub(crate) fn max_slot(&self) -> usize {
        self.segments.keys().next_back().copied().unwrap_or(0)
    }

    pub(crate) fn pages(&self) -> usize {
        self.pages
    }

    pub(crate) fn resident_pages(&self) -> usize {
        self.segments.values().map(Segment::resident_pages).sum()
    }

    pub(crate) fn proc_snapshot(&self) -> alloc::vec::Vec<u8> {
        let mut text = String::from(
            "key shmid perms size cpid lpid nattch uid gid cuid cgid atime dtime ctime rss swap\n",
        );
        for segment in self.segments.values() {
            writeln!(
                text,
                "{} {} {:o} {} {} {} {} {} {} {} {} {} {} {} {} 0",
                segment.key.unwrap_or(0),
                segment.id,
                segment.status_mode(),
                segment.size,
                segment.cpid,
                segment.lpid,
                segment.nattch,
                segment.uid,
                segment.gid,
                segment.cuid,
                segment.cgid,
                segment.atime,
                segment.dtime,
                segment.ctime,
                segment.resident_pages() * crate::elf::PAGE_SIZE,
            )
            .unwrap();
        }
        text.into_bytes()
    }

    /// Allocate an identifier whose low bits are the stable enumeration slot.
    pub(crate) fn allocate_id(&mut self) -> Option<usize> {
        let slot = self
            .segments
            .keys()
            .enumerate()
            .take_while(|(expected, occupied)| *expected == **occupied)
            .count();
        if slot == MAX_SEGMENTS {
            return None;
        }
        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        Some((usize::from(sequence) << SLOT_BITS) | slot)
    }

    pub(crate) fn insert(&mut self, segment: Segment) {
        self.pages += segment.mapped_length / crate::elf::PAGE_SIZE;
        if let Some(key) = segment.key {
            self.keys.insert(key, segment.id);
        }
        self.segments.insert(segment.id & SLOT_MASK, segment);
    }

    /// Remove a segment from key lookup while keeping it alive for existing users.
    pub(crate) fn detach_key(&mut self, id: usize) {
        if let Some(key) = self.get_mut(id).and_then(|segment| segment.key.take()) {
            self.keys.remove(&key);
        }
    }

    pub(crate) fn remove(&mut self, id: usize) {
        if self.get(id).is_none() {
            return;
        }
        self.detach_key(id);
        let segment = self.segments.remove(&(id & SLOT_MASK)).unwrap();
        self.pages -= segment.mapped_length / crate::elf::PAGE_SIZE;
    }

    /// Account one detachment and destroy a removed segment after its last attachment.
    pub(crate) fn detach(&mut self, id: usize, pid: usize) {
        let now = self.realtime_seconds();
        let destroyed = match self.get_mut(id) {
            Some(segment) => {
                segment.nattch = segment.nattch.saturating_sub(1);
                segment.lpid = pid;
                segment.dtime = now;
                segment.removed && segment.nattch == 0
            }
            None => false,
        };
        if destroyed {
            self.remove(id);
        }
    }
}
