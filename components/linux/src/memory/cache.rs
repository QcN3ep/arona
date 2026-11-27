// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Bounded executable image and read-only ELF segment frame cache.

use alloc::{collections::BTreeMap, rc::Rc, vec::Vec};

use super::frames::SpanFrames;

const MAX_CACHED_IMAGES: usize = 16;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct ImageKey {
    pub device: u64,
    pub inode: u64,
    pub size: u64,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct SegmentKey {
    pub start: usize,
    pub end: usize,
    pub file_offset: usize,
    pub data_start: usize,
    pub data_len: usize,
    pub permissions: u64,
}

struct Entry {
    key: ImageKey,
    bytes: Rc<[u8]>,
    segments: BTreeMap<SegmentKey, SpanFrames>,
}

/// Retains hot executable file contents and pre-populated read-only segment frames.
#[derive(Default)]
pub(crate) struct ExecutableCache {
    entries: Vec<Entry>,
}

impl ExecutableCache {
    pub fn get_bytes(&mut self, key: ImageKey) -> Option<Rc<[u8]>> {
        let index = self.entries.iter().position(|entry| entry.key == key)?;
        let entry = self.entries.remove(index);
        let bytes = Rc::clone(&entry.bytes);
        self.entries.push(entry);
        Some(bytes)
    }

    pub fn insert_bytes(&mut self, key: ImageKey, bytes: Rc<[u8]>) {
        if let Some(index) = self.entries.iter().position(|entry| entry.key == key) {
            self.entries.remove(index);
        } else if self.entries.len() >= MAX_CACHED_IMAGES {
            self.entries.remove(0);
        }
        self.entries.push(Entry {
            key,
            bytes,
            segments: BTreeMap::new(),
        });
    }

    pub fn get_segment(&self, image: ImageKey, segment: SegmentKey) -> Option<SpanFrames> {
        self.entries
            .iter()
            .find(|entry| entry.key == image)
            .and_then(|entry| entry.segments.get(&segment))
            .cloned()
    }

    pub fn insert_segment(&mut self, image: ImageKey, segment: SegmentKey, frames: SpanFrames) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.key == image) {
            entry.segments.insert(segment, frames);
        }
    }
}
