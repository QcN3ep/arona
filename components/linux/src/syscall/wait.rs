// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Syscall deadlines and timer waiting.

use super::abi::{EFAULT, EINVAL, EIO, ENOMEM, Errno};
use crate::process::Process;
use alloc::vec::Vec;
use runtime::{Handle, ipc::WaitItem};

pub(super) struct Deadline {
    end: Option<u64>,
}

impl Deadline {
    pub fn new(_task: &Handle<runtime::Task>, duration: Option<u64>) -> Result<Self, Errno> {
        let end = duration
            .map(|duration| now().map(|now| now.saturating_add(duration)))
            .transpose()?;
        Ok(Self { end })
    }

    /// A deadline driven by the Linux service's shared monotonic wait queue.
    pub fn shared(duration: Option<u64>) -> Result<Self, Errno> {
        let end = match duration {
            None => None,
            Some(0) => Some(0),
            Some(duration) => Some(now()?.saturating_add(duration)),
        };
        Ok(Self { end })
    }

    pub fn expired(&self) -> Result<bool, Errno> {
        match self.end {
            None => Ok(false),
            Some(0) => Ok(true),
            Some(end) => now().map(|now| now >= end),
        }
    }

    pub fn deadline(&self) -> Option<u64> {
        self.end
    }

    pub fn remaining(&self) -> Result<Option<u64>, Errno> {
        match self.end {
            None => Ok(None),
            Some(0) => Ok(Some(0)),
            Some(end) => now().map(|now| Some(end.saturating_sub(now))),
        }
    }

    pub fn waits<'a>(&'a self, _items: &mut [WaitItem<'a>]) {}
}

pub(super) fn now() -> Result<u64, Errno> {
    runtime::thread::now_ns().map_err(error)
}

pub(super) fn duration(process: &Process<'_>, address: usize) -> Result<Option<u64>, Errno> {
    if address == 0 {
        return Ok(None);
    }
    let mut bytes = [0; 16];
    process
        .address_space
        .read(address, &mut bytes)
        .map_err(|_| EFAULT)?;
    let seconds = i64::from_le_bytes(bytes[..8].try_into().unwrap());
    let nanoseconds = i64::from_le_bytes(bytes[8..].try_into().unwrap());
    if seconds < 0 || !(0..1_000_000_000).contains(&nanoseconds) {
        return Err(EINVAL);
    }
    Ok(Some(
        (seconds as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(nanoseconds as u64),
    ))
}

pub(super) fn write_duration(
    process: &Process<'_>,
    address: usize,
    duration: u64,
) -> Result<(), Errno> {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&(duration / 1_000_000_000).to_le_bytes());
    bytes[8..].copy_from_slice(&(duration % 1_000_000_000).to_le_bytes());
    process
        .address_space
        .write(address, &bytes)
        .map_err(|_| EFAULT)
}

pub(super) fn read_bytes(
    process: &Process<'_>,
    address: usize,
    length: usize,
) -> Result<Vec<u8>, Errno> {
    const CHUNK: usize = 64 * 1024;
    if length > isize::MAX as usize || address.checked_add(length).is_none() {
        return Err(EFAULT);
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(length).map_err(|_| ENOMEM)?;
    bytes.resize(length, 0);
    for (index, chunk) in bytes.chunks_mut(CHUNK).enumerate() {
        process
            .address_space
            .read(address + index * CHUNK, chunk)
            .map_err(|_| EFAULT)?;
    }
    Ok(bytes)
}

pub(super) fn write_bytes(
    process: &Process<'_>,
    address: usize,
    bytes: &[u8],
) -> Result<(), Errno> {
    const CHUNK: usize = 64 * 1024;
    address.checked_add(bytes.len()).ok_or(EFAULT)?;
    for (index, chunk) in bytes.chunks(CHUNK).enumerate() {
        process
            .address_space
            .write(address + index * CHUNK, chunk)
            .map_err(|_| EFAULT)?;
    }
    Ok(())
}

pub(super) fn error(error: runtime::Error) -> Errno {
    match error {
        runtime::Error::Kernel(runtime::KernelError::NoMemory) => ENOMEM,
        _ => EIO,
    }
}
