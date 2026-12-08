// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Bounded executable image and read-only ELF segment frame cache.

use alloc::{
    collections::BTreeMap,
    rc::{Rc, Weak},
    vec::Vec,
};
use core::cell::RefCell;
use runtime::{Event, Handle, Rights, Task, ipc::WaitItem};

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
    reading: Vec<(ImageKey, Weak<ReadFlight>)>,
}

pub(crate) enum ReadReservation {
    Leader(Rc<ReadFlight>),
    Follower(ReadFollower),
}

#[derive(Default)]
pub(crate) struct ReadFlight {
    followers: RefCell<Vec<Weak<Handle<Event>>>>,
}

pub(crate) struct ReadFollower {
    leader: Weak<ReadFlight>,
    event: Rc<Handle<Event>>,
}

impl ReadFollower {
    pub fn ready(&self) -> bool {
        self.leader.strong_count() == 0
    }

    pub fn wait(&self) -> WaitItem<'_> {
        WaitItem::new(&self.event, 1)
    }
}

impl Drop for ReadFlight {
    fn drop(&mut self) {
        for event in self.followers.get_mut().iter().filter_map(Weak::upgrade) {
            let _ = event.signal(1);
        }
    }
}

impl ExecutableCache {
    pub fn reserve_read(&mut self, task: &Handle<Task>, key: ImageKey) -> Option<ReadReservation> {
        self.reading
            .retain(|(_, flight)| flight.strong_count() != 0);
        if let Some((_, leader)) = self.reading.iter().find(|(image, _)| *image == key) {
            let flight = leader.upgrade()?;
            // A port consumes an event signal when it delivers the packet.
            let event = Rc::new(task.event(Rights::WAIT | Rights::SIGNAL).ok()?);
            let mut followers = flight.followers.borrow_mut();
            followers.retain(|event| event.strong_count() != 0);
            followers.push(Rc::downgrade(&event));
            return Some(ReadReservation::Follower(ReadFollower {
                event,
                leader: leader.clone(),
            }));
        }
        let flight = Rc::new(ReadFlight::default());
        self.reading.push((key, Rc::downgrade(&flight)));
        Some(ReadReservation::Leader(flight))
    }

    pub fn get_bytes(&mut self, key: ImageKey) -> Option<Rc<[u8]>> {
        let index = self.entries.iter().position(|entry| entry.key == key)?;
        let entry = self.entries.remove(index);
        let bytes = Rc::clone(&entry.bytes);
        self.entries.push(entry);
        Some(bytes)
    }

    pub fn insert_bytes(&mut self, key: ImageKey, bytes: Rc<[u8]>) {
        if let Some(index) = self.entries.iter().position(|entry| entry.key == key) {
            let entry = self.entries.remove(index);
            self.entries.push(entry);
            return;
        }
        if self.entries.len() >= MAX_CACHED_IMAGES {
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
