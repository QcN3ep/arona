// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Retained names for open directory entries, including moved and unlinked entries.

use alloc::{
    collections::BTreeMap,
    rc::{Rc, Weak},
    vec::Vec,
};
use core::cell::{Cell, RefCell};

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Name {
    pub parent: (u64, u64),
    pub basename: Vec<u8>,
}

type Entries = RefCell<BTreeMap<Name, Weak<Entry>>>;

#[derive(Default)]
pub(crate) struct Registry(Rc<Entries>);

pub(crate) struct Entry {
    registry: Weak<Entries>,
    name: RefCell<Name>,
    unlinked: Cell<bool>,
}

impl Entry {
    pub fn current(&self) -> (Name, bool) {
        (self.name.borrow().clone(), self.unlinked.get())
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        if !self.unlinked.get()
            && let Some(registry) = self.registry.upgrade()
        {
            registry.borrow_mut().remove(self.name.get_mut());
        }
    }
}

impl Registry {
    pub fn active(&self) -> bool {
        !self.0.borrow().is_empty()
    }

    pub fn retain(&self, name: Name) -> Rc<Entry> {
        let mut entries = self.0.borrow_mut();
        if let Some(entry) = entries.get(&name).and_then(Weak::upgrade) {
            return entry;
        }
        let entry = Rc::new(Entry {
            registry: Rc::downgrade(&self.0),
            name: RefCell::new(name.clone()),
            unlinked: Cell::new(false),
        });
        entries.insert(name, Rc::downgrade(&entry));
        entry
    }

    pub fn unlink(&self, name: &Name) {
        let entry = self.0.borrow_mut().remove(name);
        if let Some(entry) = entry.and_then(|entry| entry.upgrade()) {
            entry.unlinked.set(true);
        }
    }

    pub fn rename(&self, source: &Name, target: Name) {
        self.unlink(&target);
        let entry = self.0.borrow_mut().remove(source);
        if let Some(entry) = entry.and_then(|entry| entry.upgrade()) {
            *entry.name.borrow_mut() = target.clone();
            self.0.borrow_mut().insert(target, Rc::downgrade(&entry));
        }
    }
}
