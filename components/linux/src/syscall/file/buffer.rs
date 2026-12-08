// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Userspace I/O buffer snapshots and scattered copying.

use alloc::vec::Vec;

use super::super::abi::{EFAULT, EINVAL, ENOMEM, Errno, SyscallResult};
use crate::{elf::PAGE_SIZE, process::Process};

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/linux/uio.h?h=v6.12
pub(in crate::syscall) const IOV_MAX: usize = 1024;
const STACK_BUFFER_SIZE: usize = 4096;
pub(in crate::syscall) const CHUNK_SIZE: usize = 64 * 1024;

#[derive(Clone, Copy)]
pub(in crate::syscall) enum Buffer {
    Slice { address: usize, length: usize },
    Vector { address: usize, count: usize },
}

pub(in crate::syscall) struct IoVectors {
    vectors: Vectors,
}

enum Vectors {
    Single([IoVector; 1]),
    Multiple(Vec<IoVector>),
}

impl Vectors {
    fn as_slice(&self) -> &[IoVector] {
        match self {
            Self::Single(vector) => vector,
            Self::Multiple(vectors) => vectors,
        }
    }
}

struct IoVector {
    address: usize,
    length: usize,
}

impl Buffer {
    pub(in crate::syscall) fn import(self, process: &Process<'_>) -> Result<IoVectors, Errno> {
        let vectors = match self {
            Self::Slice { address, length } => {
                if length > isize::MAX as usize {
                    return Err(EINVAL);
                }
                Vectors::Single([IoVector { address, length }])
            }
            Self::Vector { address, count } => {
                if count > IOV_MAX {
                    return Err(EINVAL);
                }
                let length = count * 16;
                if address.checked_add(length).is_none() {
                    return Err(EFAULT);
                }
                with_buffer(length, |bytes| {
                    if !bytes.is_empty() {
                        process
                            .address_space
                            .read(address, bytes)
                            .map_err(|_| EFAULT)?;
                    }
                    let mut total = 0usize;
                    let mut vectors = Vec::new();
                    vectors.try_reserve_exact(count).map_err(|_| ENOMEM)?;
                    for entry in bytes.as_chunks::<16>().0 {
                        let address = u64::from_le_bytes(entry[..8].try_into().unwrap()) as usize;
                        let length = u64::from_le_bytes(entry[8..].try_into().unwrap()) as usize;
                        total = total
                            .checked_add(length)
                            .filter(|total| *total <= isize::MAX as usize)
                            .ok_or(EINVAL)?;
                        vectors.push(IoVector { address, length });
                    }
                    Ok(Vectors::Multiple(vectors))
                })?
            }
        };
        Ok(IoVectors { vectors })
    }
}

impl IoVectors {
    pub fn total_length(&self) -> usize {
        self.vectors
            .as_slice()
            .iter()
            .map(|vector| vector.length)
            .sum()
    }

    pub fn gather(&self, process: &Process<'_>, limit: usize) -> Result<Vec<u8>, Errno> {
        self.gather_at(process, 0, limit)
    }

    pub fn gather_at(
        &self,
        process: &Process<'_>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<u8>, Errno> {
        let length = self.total_length().saturating_sub(offset).min(limit);
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(length).map_err(|_| ENOMEM)?;
        bytes.resize(length, 0);
        let count = self.read_at(process, offset, &mut bytes)?;
        bytes.truncate(count);
        Ok(bytes)
    }

    /// Borrows a gathered snapshot for synchronous use, keeping small copies on the stack.
    pub fn with_gathered<T>(
        &self,
        process: &Process<'_>,
        offset: usize,
        limit: usize,
        use_bytes: impl FnOnce(&[u8]) -> Result<T, Errno>,
    ) -> Result<T, Errno> {
        let length = self.total_length().saturating_sub(offset).min(limit);
        with_buffer(length, |bytes| {
            let copied = self.read_at(process, offset, bytes)?;
            use_bytes(&bytes[..copied])
        })
    }

    pub fn scatter(&self, process: &Process<'_>, bytes: &[u8]) -> SyscallResult {
        self.scatter_at(process, 0, bytes)
    }

    pub fn scatter_at(&self, process: &Process<'_>, offset: usize, bytes: &[u8]) -> SyscallResult {
        self.transfer(offset, bytes.len(), |address, copied, length| {
            process
                .address_space
                .write(address, &bytes[copied..copied + length])
        })
    }

    pub fn copy_file(
        &self,
        process: &Process<'_>,
        file: &fs::File<'_>,
        file_offset: usize,
        offset: usize,
        length: usize,
        writable: bool,
    ) -> Result<Option<usize>, Errno> {
        let mut copied = 0;
        let mut fault = None;
        let result = file
            .copy_mapped_at(
                file_offset,
                length,
                writable,
                |mapping, start, span| match self.copy_mapping(
                    process,
                    offset + copied,
                    mapping,
                    start,
                    span,
                    !writable,
                ) {
                    Ok(count) => {
                        copied += count;
                        count
                    }
                    Err(error) => {
                        fault = Some(error);
                        0
                    }
                },
            )
            .map_err(super::filesystem_error)?;
        match result {
            Some(0) if fault.is_some() => Err(fault.unwrap()),
            result => Ok(result),
        }
    }

    fn copy_mapping(
        &self,
        process: &Process<'_>,
        offset: usize,
        mapping: &runtime::memory::MappedPages,
        start: usize,
        length: usize,
        to_guest: bool,
    ) -> SyscallResult {
        self.transfer(offset, length, |address, copied, span| {
            process
                .address_space
                .copy_mapping(mapping, start + copied, address, span, to_guest)
        })
    }

    pub(in crate::syscall) fn read_at(
        &self,
        process: &Process<'_>,
        offset: usize,
        output: &mut [u8],
    ) -> SyscallResult {
        self.transfer(offset, output.len(), |address, copied, length| {
            process
                .address_space
                .read(address, &mut output[copied..copied + length])
        })
    }

    fn transfer(
        &self,
        mut offset: usize,
        length: usize,
        mut copy: impl FnMut(usize, usize, usize) -> Result<(), runtime::Error>,
    ) -> SyscallResult {
        let mut copied = 0;
        for vector in self.vectors.as_slice() {
            let mut inside = offset.min(vector.length);
            offset -= inside;
            while inside < vector.length && copied < length {
                let Some(address) = vector.address.checked_add(inside) else {
                    return if copied == 0 { Err(EFAULT) } else { Ok(copied) };
                };
                let span = (vector.length - inside)
                    .min(length - copied)
                    .min(CHUNK_SIZE);
                let count = if copy(address, copied, span).is_ok() {
                    span
                } else {
                    let step = span.min(PAGE_SIZE - address % PAGE_SIZE);
                    if copy(address, copied, step).is_err() {
                        return if copied == 0 { Err(EFAULT) } else { Ok(copied) };
                    }
                    step
                };
                copied += count;
                inside += count;
            }
        }
        Ok(copied)
    }
}

/// Borrows zeroed scratch space, allocating only when it exceeds the stack buffer.
pub(super) fn with_buffer<T>(
    length: usize,
    use_bytes: impl FnOnce(&mut [u8]) -> Result<T, Errno>,
) -> Result<T, Errno> {
    if length <= 64 {
        let mut bytes = [0; 64];
        use_bytes(&mut bytes[..length])
    } else if length <= STACK_BUFFER_SIZE {
        let mut bytes = [0; STACK_BUFFER_SIZE];
        use_bytes(&mut bytes[..length])
    } else {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(length).map_err(|_| ENOMEM)?;
        bytes.resize(length, 0);
        use_bytes(&mut bytes)
    }
}
