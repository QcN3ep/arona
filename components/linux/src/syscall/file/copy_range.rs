// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Regular-file range copies through the native file cache.

use alloc::{boxed::Box, rc::Rc};
use runtime::{Call, Handle};

use super::{
    super::{
        Outcome,
        abi::{
            EBADF, EFAULT, EFBIG, EINTR, EINVAL, EIO, EISDIR, EOVERFLOW, EXDEV, Errno,
            SyscallResult,
        },
    },
    Pending, completion, fd, filesystem_error, outcome,
};
use crate::{
    file::{FilePosition, O_APPEND, OpenFileDescription},
    process::Process,
};

const CHUNK: usize = 64 * 1024;
const MAX_OFFSET: usize = i64::MAX as usize;
const MAX_COUNT: usize = 0x7fff_f000;

struct Endpoint<'a> {
    description: Rc<OpenFileDescription<'a>>,
    position: Option<FilePosition<'a>>,
    pointer: usize,
    offset: usize,
}

enum Phase<'a> {
    Metadata(fs::client::PendingMetadata),
    Read(fs::client::PendingRead),
    Write(fs::client::PendingWrite<'a>, usize),
    Stamp(fs::client::Pending<()>),
}

pub(in crate::syscall) struct CopyRange<'a> {
    source: Endpoint<'a>,
    destination: Endpoint<'a>,
    count: usize,
    copied: usize,
    phase: Phase<'a>,
}

pub(super) fn start<'a>(process: &Process<'a>, index: usize, args: [usize; 6]) -> Outcome<'a> {
    outcome(build(process, index, args).map(|copy| Pending::CopyRange(Box::new(copy))))
}

fn build<'a>(
    process: &Process<'a>,
    index: usize,
    [input, input_offset, output, output_offset, count, flags]: [usize; 6],
) -> Result<CopyRange<'a>, Errno> {
    let description = |raw| {
        let descriptor = process.files.get(fd(raw)?).ok_or(EBADF)?;
        if descriptor.description.path_only() {
            return Err(EBADF);
        }
        Ok(Rc::clone(&descriptor.description))
    };
    let input = description(input)?;
    let output = description(output)?;
    let input_value = Offset::read(process, input_offset)?;
    let output_value = Offset::read(process, output_offset)?;
    if flags as u32 != 0 {
        return Err(EINVAL);
    }
    for description in [&input, &output] {
        if matches!(
            description.as_ref(),
            OpenFileDescription::Directory { .. } | OpenFileDescription::VirtualDirectory { .. }
        ) {
            return Err(EISDIR);
        }
        if !matches!(description.as_ref(), OpenFileDescription::Regular { .. }) {
            return Err(EINVAL);
        }
    }
    if input.flags() & 3 == 1 || output.flags() & 3 == 0 || output.flags() & O_APPEND != 0 {
        return Err(EBADF);
    }
    let source = Endpoint::new(input, input_value, None)?;
    let shared_position =
        (input_offset == 0 && Rc::ptr_eq(&source.description, &output)).then_some(source.offset);
    let destination = Endpoint::new(output, output_value, shared_position)?;
    let (source_device, _) = source.description.inode_identity().ok_or(EIO)?;
    let (target_device, _) = destination.description.inode_identity().ok_or(EIO)?;
    if source_device != target_device {
        return Err(EXDEV);
    }
    if source.offset.checked_add(count).is_none() || destination.offset.checked_add(count).is_none()
    {
        return Err(EOVERFLOW);
    }
    if let Some(limit) = process.limits.file_size()
        && destination.offset >= limit
    {
        process.threads[index]
            .signals
            .borrow_mut()
            .pending
            .push(crate::process::signal::Info {
                number: 25,
                code: 0,
                sender: process.pid,
                uid: process.credentials.uid,
                address: 0,
                value: 0,
            })
            .map_err(|_| super::super::abi::ENOMEM)?;
        return Err(EFBIG);
    }
    if destination.offset >= MAX_OFFSET {
        return Err(EFBIG);
    }
    let metadata = source.file().start_metadata().map_err(filesystem_error)?;
    let limit = process
        .limits
        .file_size()
        .unwrap_or(MAX_OFFSET)
        .min(MAX_OFFSET);
    Ok(CopyRange {
        source,
        count: count.min(limit - destination.offset),
        destination,
        copied: 0,
        phase: Phase::Metadata(metadata),
    })
}

struct Offset {
    pointer: usize,
    value: Option<usize>,
}

impl Offset {
    fn read(process: &Process<'_>, pointer: usize) -> Result<Self, Errno> {
        let value = if pointer == 0 {
            None
        } else {
            let mut bytes = [0; 8];
            process
                .address_space
                .read(pointer, &mut bytes)
                .map_err(|_| EFAULT)?;
            Some(usize::try_from(i64::from_le_bytes(bytes)).map_err(|_| EINVAL)?)
        };
        Ok(Self { pointer, value })
    }
}

impl<'a> Endpoint<'a> {
    fn new(
        description: Rc<OpenFileDescription<'a>>,
        offset: Offset,
        shared_offset: Option<usize>,
    ) -> Result<Self, Errno> {
        let mut position = None;
        let value = match offset.value.or(shared_offset) {
            Some(value) => value,
            None => {
                let acquired = description.position().ok_or(super::super::abi::EAGAIN)?;
                let value = acquired.get();
                position = Some(acquired);
                value
            }
        };
        Ok(Self {
            description,
            position,
            pointer: offset.pointer,
            offset: value,
        })
    }

    fn file(&self) -> &fs::File<'a> {
        let OpenFileDescription::Regular { file, .. } = self.description.as_ref() else {
            unreachable!()
        };
        file
    }

    fn publish(&self, process: &Process<'_>, copied: usize) -> Result<(), Errno> {
        let end = self.offset + copied;
        if let Some(position) = &self.position {
            position.set(end);
        } else if self.pointer != 0 {
            process
                .address_space
                .write(self.pointer, &(end as i64).to_le_bytes())
                .map_err(|_| EFAULT)?;
        }
        Ok(())
    }
}

impl<'a> CopyRange<'a> {
    pub fn call(&self) -> Option<&Handle<Call>> {
        match &self.phase {
            Phase::Metadata(request) => request.call(),
            Phase::Read(request) => request.call(),
            Phase::Write(request, _) => request.call(),
            Phase::Stamp(request) => Some(request.call()),
        }
    }

    pub fn interrupt(&self, process: &Process<'_>) -> Option<(bool, SyscallResult)> {
        if matches!(self.phase, Phase::Write(..) | Phase::Stamp(_)) {
            return None;
        }
        Some((self.copied == 0, self.finish(process, Err(EINTR))))
    }

    pub fn poll(
        &mut self,
        process: &Process<'a>,
        services: &crate::Services<'_>,
    ) -> Option<SyscallResult> {
        loop {
            let result = match &mut self.phase {
                Phase::Metadata(request) => {
                    let result = completion(request.try_complete())?.map_err(filesystem_error);
                    result.and_then(|info| self.begin(info.size))
                }
                Phase::Read(request) => {
                    let result = completion(request.try_complete())?.map_err(filesystem_error);
                    result.and_then(|bytes| {
                        if bytes.is_empty() {
                            return Ok(false);
                        }
                        let offset = self.destination.offset + self.copied;
                        let request = self
                            .destination
                            .file()
                            .start_write_at(offset, &bytes)
                            .map_err(filesystem_error)?;
                        self.phase = Phase::Write(request, bytes.len());
                        Ok(true)
                    })
                }
                Phase::Write(request, attempted) => {
                    let result = completion(request.try_complete())?.map_err(filesystem_error);
                    let attempted = *attempted;
                    result.and_then(|count| {
                        self.copied += count;
                        if count < attempted {
                            Ok(false)
                        } else {
                            self.read_next()
                        }
                    })
                }
                Phase::Stamp(request) => {
                    let _ = completion(request.try_complete())?;
                    return Some(self.finish(process, Ok(0)));
                }
            };
            match result {
                Ok(true) => {}
                result => {
                    if self.copied != 0
                        && let Ok((time, _)) = services.realtime()
                        && let Ok(request) =
                            self.destination.file().start_touch_write(fs::Timestamp {
                                seconds: time.seconds,
                                nanoseconds: time.nanoseconds,
                            })
                    {
                        self.phase = Phase::Stamp(request);
                        continue;
                    }
                    return Some(self.finish(process, result.map(|_| 0)));
                }
            }
        }
    }

    fn begin(&mut self, size: u64) -> Result<bool, Errno> {
        self.count = self
            .count
            .min((size as usize).saturating_sub(self.source.offset));
        let source = self.source.offset;
        let destination = self.destination.offset;
        if self.count != 0
            && self.source.description.inode_identity()
                == self.destination.description.inode_identity()
            && destination < source + self.count
            && source < destination + self.count
        {
            return Err(EINVAL);
        }
        self.count = self.count.min(MAX_COUNT);
        self.read_next()
    }

    fn read_next(&mut self) -> Result<bool, Errno> {
        if self.copied == self.count {
            return Ok(false);
        }
        let offset = self.source.offset + self.copied;
        self.phase = Phase::Read(
            self.source
                .file()
                .start_read_at(offset, (self.count - self.copied).min(CHUNK))
                .map_err(filesystem_error)?,
        );
        Ok(true)
    }

    fn finish(&self, process: &Process<'_>, result: SyscallResult) -> SyscallResult {
        if self.copied == 0 {
            return result;
        }
        let source = self.source.publish(process, self.copied);
        let destination = self.destination.publish(process, self.copied);
        source.and(destination).map(|()| self.copied)
    }
}
