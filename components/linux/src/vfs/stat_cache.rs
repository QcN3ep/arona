// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Invalidatable metadata cache for stat syscalls.

use alloc::{collections::BTreeMap, vec::Vec};

pub(crate) struct StatCache {
    entries: BTreeMap<(Vec<u8>, bool), fs::Metadata>,
}

impl StatCache {
    const MAX_ENTRIES: usize = 64;

    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }

    pub fn get(&self, path: &[u8], follow: bool) -> Option<fs::Metadata> {
        self.entries.get(&(path.to_vec(), follow)).copied()
    }

    pub fn insert(&mut self, path: Vec<u8>, follow: bool, metadata: fs::Metadata) {
        if self.entries.len() >= Self::MAX_ENTRIES {
            self.entries.clear();
        }
        self.entries.insert((path, follow), metadata);
    }

    pub fn invalidate(&mut self) {
        if !self.entries.is_empty() {
            self.entries.clear();
        }
    }
}
