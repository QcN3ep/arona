// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! System V IPC identifier allocation and object permissions.

use super::AccessIdentity;
use alloc::{collections::BTreeMap, rc::Rc};
use core::cell::RefCell;

pub(crate) const MAX_IDS: usize = 32_000;
const SLOT_BITS: usize = 15;
const SLOT_MASK: usize = (1 << SLOT_BITS) - 1;

pub(crate) type Object<T> = Rc<RefCell<T>>;

pub(crate) struct Ids<T> {
    slots: BTreeMap<usize, (usize, Object<T>)>,
    keys: BTreeMap<i32, usize>,
    next_slot: usize,
    sequence: u16,
}

impl<T> Ids<T> {
    pub fn new() -> Self {
        Self {
            slots: BTreeMap::new(),
            keys: BTreeMap::new(),
            next_slot: 0,
            sequence: 0,
        }
    }

    pub fn get(&self, id: usize) -> Option<Object<T>> {
        let (recorded, object) = self.slots.get(&(id & SLOT_MASK))?;
        (*recorded == id).then(|| Rc::clone(object))
    }

    pub fn slot(&self, index: usize) -> Option<Object<T>> {
        self.slots.get(&index).map(|(_, object)| Rc::clone(object))
    }

    pub fn by_key(&self, key: i32) -> Option<Object<T>> {
        self.keys.get(&key).and_then(|&slot| self.slot(slot))
    }

    pub fn insert(&mut self, key: i32, object: impl FnOnce(usize) -> T) -> Option<usize> {
        if self.slots.len() == MAX_IDS {
            return None;
        }
        let id = loop {
            let slot = self.next_slot;
            let id = (usize::from(self.sequence) << SLOT_BITS) | slot;
            self.next_slot += 1;
            if self.next_slot == MAX_IDS {
                self.next_slot = 0;
                self.sequence = self.sequence.wrapping_add(1);
            }
            if !self.slots.contains_key(&slot) {
                break id;
            }
        };
        let slot = id & SLOT_MASK;
        self.slots
            .insert(slot, (id, Rc::new(RefCell::new(object(id)))));
        if key != 0 {
            self.keys.insert(key, slot);
        }
        Some(id)
    }

    pub fn remove(&mut self, id: usize, key: i32) {
        self.slots.remove(&(id & SLOT_MASK));
        if key != 0 {
            self.keys.remove(&key);
        }
    }

    pub fn max_slot(&self) -> usize {
        self.slots.last_key_value().map_or(0, |(&slot, _)| slot)
    }

    pub fn objects(&self) -> impl ExactSizeIterator<Item = &Object<T>> {
        self.slots.values().map(|(_, object)| object)
    }
}

pub(crate) struct Permissions {
    pub id: usize,
    pub key: i32,
    pub uid: u32,
    pub gid: u32,
    pub cuid: u32,
    pub cgid: u32,
    pub mode: u16,
}

impl Permissions {
    pub fn new(id: usize, key: i32, mode: u16, uid: u32, gid: u32) -> Self {
        Self {
            id,
            key,
            uid,
            gid,
            cuid: uid,
            cgid: gid,
            mode,
        }
    }

    pub fn permits(&self, identity: &AccessIdentity, requested: u16) -> bool {
        let granted = if identity.uid == self.uid || identity.uid == self.cuid {
            self.mode >> 6
        } else if identity.in_group(self.gid) || identity.in_group(self.cgid) {
            self.mode >> 3
        } else {
            self.mode
        };
        let requested = (requested | requested >> 3 | requested >> 6) & 7;
        identity.uid == 0 || requested & !granted == 0
    }

    pub fn administers(&self, uid: u32) -> bool {
        uid == 0 || uid == self.uid || uid == self.cuid
    }

    pub fn sequence(&self) -> u16 {
        (self.id >> SLOT_BITS) as u16
    }
}
