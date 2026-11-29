// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Streaming log formatting and ring storage of whole records.

use core::{
    fmt::{self, Write},
    sync::atomic::{AtomicU64, Ordering},
};

use abi::logger::{HEADER_SIZE, MAX_RECORD_SIZE, Record};
use arrayvec::ArrayString;
use spin::Mutex;

pub(crate) const CAPACITY: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadError {
    Busy,
    BufferTooSmall(usize),
}

pub(super) struct Buffer {
    sequence: AtomicU64,
    ring: Mutex<Ring>,
}

struct Ring {
    bytes: [u8; CAPACITY],
    head: usize,
    length: usize,
}

impl Buffer {
    pub const fn new() -> Self {
        Self {
            sequence: AtomicU64::new(0),
            ring: Mutex::new(Ring {
                bytes: [0; CAPACITY],
                head: 0,
                length: 0,
            }),
        }
    }

    pub fn write(&self, record: &log::Record<'_>, timestamp_ns: Option<u64>) {
        let mut target = record.target();
        while target.len() > (MAX_RECORD_SIZE - HEADER_SIZE) / 2 {
            let take = floor_char_boundary(target, (MAX_RECORD_SIZE - HEADER_SIZE) / 2);
            self.publish(record.level(), timestamp_ns, &target[..take], "");
            target = &target[take..];
        }
        let mut text = Text {
            buffer: self,
            level: record.level(),
            timestamp_ns,
            target,
            bytes: ArrayString::new_const(),
            emitted: false,
        };
        let _ = fmt::write(&mut text, *record.args());
        if !text.bytes.is_empty() || !text.emitted {
            text.flush();
        }
    }

    fn publish(&self, level: log::Level, timestamp_ns: Option<u64>, target: &str, message: &str) {
        let mut bytes = [0; MAX_RECORD_SIZE];
        let ring = self.ring.try_lock();
        // Allocate sequence numbers under the lock so published records remain increasing.
        let sequence = self
            .sequence
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1).filter(|next| *next < u64::MAX)
            });
        if let (Some(mut ring), Ok(sequence)) = (ring, sequence) {
            let length = Record {
                sequence: sequence + 1,
                timestamp_ns,
                level: match level {
                    log::Level::Error => abi::logger::Level::Error,
                    log::Level::Warn => abi::logger::Level::Warn,
                    log::Level::Info => abi::logger::Level::Info,
                    log::Level::Debug => abi::logger::Level::Debug,
                    log::Level::Trace => abi::logger::Level::Trace,
                },
                truncated: false,
                target,
                message,
            }
            .encode(&mut bytes)
            .expect("log record exceeds its capacity");
            ring.push(&bytes[..length]);
        }
    }

    pub fn read(&self, cursor: u64, output: &mut [u8]) -> Result<usize, ReadError> {
        let ring = self.ring.try_lock().ok_or(ReadError::Busy)?;
        let mut offset = 0;
        while offset < ring.length {
            let length = ring.record_length(offset);
            let mut sequence = [0; 8];
            ring.copy(offset + 2, &mut sequence);
            if u64::from_le_bytes(sequence) >= cursor {
                let output = output
                    .get_mut(..length)
                    .ok_or(ReadError::BufferTooSmall(length))?;
                ring.copy(offset + 2, output);
                return Ok(length);
            }
            offset += 2 + length;
        }
        Ok(0)
    }
}

impl Ring {
    fn record_length(&self, offset: usize) -> usize {
        let mut bytes = [0; 2];
        self.copy(offset, &mut bytes);
        u16::from_le_bytes(bytes) as usize
    }

    fn copy(&self, offset: usize, output: &mut [u8]) {
        let start = (self.head + offset) % CAPACITY;
        let first = output.len().min(CAPACITY - start);
        output[..first].copy_from_slice(&self.bytes[start..start + first]);
        let remaining = output.len() - first;
        output[first..].copy_from_slice(&self.bytes[..remaining]);
    }

    fn append(&mut self, bytes: &[u8]) {
        let start = (self.head + self.length) % CAPACITY;
        let first = bytes.len().min(CAPACITY - start);
        self.bytes[start..start + first].copy_from_slice(&bytes[..first]);
        self.bytes[..bytes.len() - first].copy_from_slice(&bytes[first..]);
        self.length += bytes.len();
    }

    fn push(&mut self, bytes: &[u8]) {
        while CAPACITY - self.length < bytes.len() + 2 {
            let discarded = self.record_length(0) + 2;
            self.head = (self.head + discarded) % CAPACITY;
            self.length -= discarded;
        }
        self.append(&(bytes.len() as u16).to_le_bytes());
        self.append(bytes);
    }
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

struct Text<'a> {
    buffer: &'a Buffer,
    level: log::Level,
    timestamp_ns: Option<u64>,
    target: &'a str,
    bytes: ArrayString<{ MAX_RECORD_SIZE - HEADER_SIZE }>,
    emitted: bool,
}

impl Text<'_> {
    fn flush(&mut self) {
        self.buffer
            .publish(self.level, self.timestamp_ns, self.target, &self.bytes);
        self.bytes.clear();
        self.emitted = true;
    }
}

impl Write for Text<'_> {
    fn write_str(&mut self, mut text: &str) -> fmt::Result {
        while !text.is_empty() {
            let take = floor_char_boundary(
                text,
                MAX_RECORD_SIZE - HEADER_SIZE - self.target.len() - self.bytes.len(),
            );
            self.bytes.push_str(&text[..take]);
            text = &text[take..];
            if !text.is_empty() {
                self.flush();
            }
        }
        Ok(())
    }
}
