// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Mutual exclusion between open writers and loaded executable images.

use alloc::{collections::BTreeMap, rc::Rc};
use core::cell::RefCell;

use crate::Error;

pub(super) type Inode = (u64, u64);

#[derive(Default)]
pub(super) struct TextAccess(Rc<RefCell<BTreeMap<Inode, isize>>>);

pub(super) struct Lease {
    access: Rc<RefCell<BTreeMap<Inode, isize>>>,
    inode: Inode,
    change: isize,
}

impl TextAccess {
    pub(super) fn acquire(&self, inode: Inode, write: bool) -> Result<Lease, Error> {
        let change = if write { 1 } else { -1 };
        let mut active = self.0.borrow_mut();
        let count = active.entry(inode).or_default();
        if *count != 0 && count.signum() != change {
            return Err(Error::TextBusy);
        }
        *count += change;
        Ok(Lease {
            access: Rc::clone(&self.0),
            inode,
            change,
        })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut active = self.access.borrow_mut();
        let count = active.get_mut(&self.inode).unwrap();
        *count -= self.change;
        if *count == 0 {
            active.remove(&self.inode);
        }
    }
}
