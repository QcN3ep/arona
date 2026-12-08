// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Validates extended attribute IPC and returns the result of one inode operation.

use super::take_frames;
use crate::{
    CreateOwner, Error, MAX_XATTR_NAME, MAX_XATTR_SIZE, Timestamp, Xattr, protocol,
    xattr::HEADER_SIZE,
};
use alloc::{vec, vec::Vec};
use runtime::{
    Handle, Memory, Rights,
    ipc::{Message, ReceivedMessage},
};

pub(super) struct Request {
    code: u64,
    limit: usize,
    identity: u64,
    groups: Vec<u32>,
    payload: Vec<u8>,
    name_start: usize,
    value_start: usize,
    changed: Option<Timestamp>,
    output: Option<Handle<Memory>>,
}

impl Request {
    pub(super) fn read(
        [code, limit, length]: [u64; 3],
        request: &mut ReceivedMessage,
    ) -> Result<Self, Error> {
        let limit = usize::try_from(limit).map_err(|_| Error::InvalidRequest)?;
        if limit > MAX_XATTR_SIZE || request.handles().len() != 1 + usize::from(limit != 0) {
            return Err(Error::InvalidRequest);
        }
        let length = usize::try_from(length).map_err(|_| Error::InvalidRequest)?;
        let maximum =
            HEADER_SIZE + protocol::MAX_CREATE_GROUPS * 4 + MAX_XATTR_NAME + MAX_XATTR_SIZE;
        if !(HEADER_SIZE..=maximum).contains(&length) {
            return Err(Error::InvalidRequest);
        }
        let input = take_frames(request, Rights::READ)?;
        let mut payload = vec![0; length];
        input.read(0, &mut payload)?;
        let words = payload[..HEADER_SIZE].first_chunk::<HEADER_SIZE>().unwrap();
        let (words, _) = words.as_chunks::<8>();
        let [identity, count, name_len, seconds, nanos] =
            core::array::from_fn(|index| u64::from_le_bytes(words[index]));
        if count > protocol::MAX_CREATE_GROUPS as u64 || name_len > MAX_XATTR_NAME as u64 {
            return Err(Error::InvalidRequest);
        }
        let name_start = HEADER_SIZE + count as usize * 4;
        let value_start = name_start + name_len as usize;
        if value_start > length {
            return Err(Error::InvalidRequest);
        }
        let groups = payload[HEADER_SIZE..name_start]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_le_bytes(*word))
            .collect();
        let operation = Xattr::decode(
            code,
            &payload[name_start..value_start],
            &payload[value_start..],
        )?;
        if operation.mutates() && limit != 0 {
            return Err(Error::InvalidRequest);
        }
        let changed = match nanos {
            u64::MAX => None,
            0..1_000_000_000 if operation.mutates() => Some(Timestamp {
                seconds: seconds as i64,
                nanoseconds: nanos as u32,
            }),
            _ => return Err(Error::InvalidRequest),
        };
        let output = if limit != 0 {
            let frames = take_frames(request, Rights::WRITE)?;
            if frames.frames()?.saturating_mul(super::PAGE_SIZE as u64) < limit as u64 {
                return Err(Error::InvalidRequest);
            }
            Some(frames)
        } else {
            None
        };
        Ok(Self {
            code,
            limit,
            identity,
            groups,
            payload,
            name_start,
            value_start,
            changed,
            output,
        })
    }

    pub(super) fn owner(&self) -> CreateOwner<'_> {
        CreateOwner {
            uid: self.identity as u32,
            gid: (self.identity >> 32) as u32,
            groups: &self.groups,
        }
    }

    pub(super) fn apply(
        mut self,
        operation: impl FnOnce(CreateOwner<'_>, Xattr<'_>, Option<Timestamp>) -> Result<Vec<u8>, Error>,
    ) -> Result<Message, Error> {
        let xattr = Xattr::decode(
            self.code,
            &self.payload[self.name_start..self.value_start],
            &self.payload[self.value_start..],
        )?;
        let bytes = operation(self.owner(), xattr, self.changed)?;
        if let Some(output) = &mut self.output {
            if bytes.len() > self.limit {
                return Err(Error::BufferTooSmall);
            }
            if !bytes.is_empty() {
                output.write(0, &bytes)?;
            }
        }
        Ok(Message::new(protocol::SUCCESS, &[bytes.len() as u64])?)
    }
}
