// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Shared block I/O counters for a Linux loop disk and its mounted file image.

use runtime::{Handle, Memory, Rights, memory::AtomicPageWriter, thread};

const ACTIVE: usize = 0;
const BUSY: usize = 1;
const WEIGHTED: usize = 2;
const READ: usize = 3;
const WRITE: usize = 6;
const FLUSH: usize = 9;
const BYTES: usize = 1;
const TIME: usize = 2;
// One atomic word records the last transition time and its resulting in-flight count.
// Sampling the shared clock on each CAS attempt lets overlapping raw and mounted requests
// contribute once to busy time and once per active request to weighted time.
const COUNT_MASK: u64 = 0xff;
const CLOCK_MASK: u64 = u64::MAX >> 8;

/// One statistics page shared by all access paths to one device.
pub struct DiskStats {
    words: AtomicPageWriter,
    frames: Handle<Memory>,
}

#[derive(Clone, Copy)]
pub enum DiskOperation {
    Read,
    Write,
    Flush,
}

/// An issued I/O, including one which returns an error before transferring bytes.
pub struct DiskRequest<'a> {
    stats: &'a DiskStats,
    operation: DiskOperation,
    started: Option<u64>,
    bytes: usize,
}

impl DiskStats {
    pub fn new() -> Result<Self, crate::Error> {
        let (words, frames) = AtomicPageWriter::new()?;
        Ok(Self { words, frames })
    }

    pub(crate) fn from_frames(frames: Handle<Memory>) -> Result<Self, crate::Error> {
        let words = AtomicPageWriter::map(&frames)?;
        Ok(Self { words, frames })
    }

    pub(crate) fn grant(&self) -> Result<Handle<Memory>, crate::Error> {
        Ok(self
            .frames
            .try_clone(Rights::READ_WRITE | Rights::MAP | Rights::TRANSFER)?)
    }

    pub fn start(&self, operation: DiskOperation) -> DiskRequest<'_> {
        DiskRequest {
            stats: self,
            operation,
            started: self.change_active(true),
            bytes: 0,
        }
    }

    fn load(&self, index: usize) -> u64 {
        self.words.load_u64(index).unwrap()
    }

    fn replace(&self, index: usize, previous: u64, updated: u64) -> u64 {
        self.words
            .compare_exchange_u64(index, previous, updated)
            .unwrap()
    }

    fn add(&self, index: usize, by: u64) {
        if by == 0 {
            return;
        }
        let mut value = self.load(index);
        loop {
            let observed = self.replace(index, value, value.saturating_add(by));
            if observed == value {
                break;
            }
            value = observed;
        }
    }

    fn change_active(&self, begin: bool) -> Option<u64> {
        let mut value = self.load(ACTIVE);
        loop {
            let count = value & COUNT_MASK;
            let previous = value >> 8;
            let now = thread::now_ns().map_or(previous, |now| now & CLOCK_MASK);
            let elapsed = now.wrapping_sub(previous) & CLOCK_MASK;
            let updated = if begin {
                count.checked_add(1).filter(|count| *count <= COUNT_MASK)?
            } else {
                count.checked_sub(1)?
            };
            let observed = self.replace(ACTIVE, value, (now << 8) | updated);
            if observed == value {
                if count != 0 {
                    self.add(BUSY, elapsed);
                    self.add(WEIGHTED, elapsed.saturating_mul(count));
                }
                return Some(now);
            }
            value = observed;
        }
    }

    /// Linux block statistics in sysfs order. Sector counts use 512-byte units.
    pub fn snapshot(&self) -> [u64; 17] {
        // Counts and durations can reflect adjacent completions during concurrent I/O.
        // REFERENCE: https://docs.kernel.org/block/stat.html
        let (count, busy, weighted) = loop {
            let active = self.load(ACTIVE);
            let count = active & COUNT_MASK;
            let busy = self.load(BUSY);
            let weighted = self.load(WEIGHTED);
            let pending = if count == 0 {
                0
            } else {
                thread::now_ns().map_or(0, |now| now.wrapping_sub(active >> 8) & CLOCK_MASK)
            };
            // A concurrent completion may already have credited the sampled interval.
            if self.load(ACTIVE) == active {
                break (
                    count,
                    busy.saturating_add(pending),
                    weighted.saturating_add(pending.saturating_mul(count)),
                );
            }
        };
        let ms = |index| self.load(index) / 1_000_000;
        [
            self.load(READ),
            0,
            self.load(READ + BYTES) / 512,
            ms(READ + TIME),
            self.load(WRITE),
            0,
            self.load(WRITE + BYTES) / 512,
            ms(WRITE + TIME),
            count,
            busy / 1_000_000,
            weighted / 1_000_000,
            0,
            0,
            0,
            0,
            self.load(FLUSH),
            ms(FLUSH + TIME),
        ]
    }
}

impl DiskRequest<'_> {
    pub fn transferred(&mut self, bytes: usize) {
        self.bytes = bytes;
    }
}

impl Drop for DiskRequest<'_> {
    fn drop(&mut self) {
        let index = match self.operation {
            DiskOperation::Read => READ,
            DiskOperation::Write => WRITE,
            DiskOperation::Flush => FLUSH,
        };
        self.stats.add(index + BYTES, self.bytes as u64);
        if let Some(started) = self.started
            && let Some(finished) = self.stats.change_active(false)
        {
            self.stats
                .add(index + TIME, finished.wrapping_sub(started) & CLOCK_MASK);
        }
        self.stats.add(index, 1);
    }
}
