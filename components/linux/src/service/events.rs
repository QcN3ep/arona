// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Persistent readiness subscriptions owned by service work items.

use crate::Error;
use alloc::{collections::BTreeMap, rc::Rc, vec::Vec};
use runtime::{Handle, Port, ipc::WaitItem};

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Owner {
    Process(usize),
    Loading(u64),
    Terminal(u64),
}

struct Binding {
    identity: (u64, u64),
    key: u64,
}

pub(super) struct Events {
    port: Rc<Handle<Port>>,
    next: u64,
    sources: BTreeMap<Owner, Vec<Binding>>,
    owners: BTreeMap<u64, Owner>,
}

impl Events {
    pub fn new(port: Rc<Handle<Port>>) -> Self {
        Self {
            port,
            next: 5,
            sources: BTreeMap::new(),
            owners: BTreeMap::new(),
        }
    }

    pub fn sync(&mut self, owner: Owner, items: &[WaitItem<'_>]) -> Result<(), Error> {
        if items.is_empty() {
            return self.remove(owner);
        }
        if let Some(bindings) = self.sources.get_mut(&owner) {
            let mut index = 0;
            while index < bindings.len() {
                if items
                    .iter()
                    .any(|item| item.identity() == bindings[index].identity)
                {
                    index += 1;
                } else {
                    let binding = bindings.swap_remove(index);
                    self.owners.remove(&binding.key);
                    unbind(&self.port, binding.key)?;
                }
            }
        }
        for item in items {
            let identity = item.identity();
            if self
                .sources
                .get(&owner)
                .is_some_and(|bindings| bindings.iter().any(|binding| binding.identity == identity))
            {
                continue;
            }
            let key = self.next;
            self.next = self
                .next
                .checked_add(1)
                .filter(|next| *next < super::THREAD_KEY_BIT)
                .ok_or(Error::NoMemory)?;
            item.bind(&self.port, key, true)?;
            self.sources
                .entry(owner)
                .or_default()
                .push(Binding { identity, key });
            self.owners.insert(key, owner);
        }
        if self.sources.get(&owner).is_some_and(Vec::is_empty) {
            self.sources.remove(&owner);
        }
        Ok(())
    }

    pub fn ready(&mut self, key: u64) -> Option<Owner> {
        let owner = self.owners.remove(&key)?;
        let bindings = self.sources.get_mut(&owner)?;
        if let Some(index) = bindings.iter().position(|binding| binding.key == key) {
            bindings.swap_remove(index);
        }
        Some(owner)
    }

    pub fn remove(&mut self, owner: Owner) -> Result<(), Error> {
        if let Some(bindings) = self.sources.remove(&owner) {
            for binding in bindings {
                self.owners.remove(&binding.key);
                unbind(&self.port, binding.key)?;
            }
        }
        Ok(())
    }
}

fn unbind(port: &Handle<Port>, key: u64) -> Result<(), Error> {
    match port.unbind(key) {
        Ok(()) | Err(runtime::Error::Kernel(runtime::KernelError::InvalidState)) => Ok(()),
        Err(error) => Err(error.into()),
    }
}
