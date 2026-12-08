// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Cached file mapping identities, lazy base pages, and eager huge page acquisition.

use alloc::{boxed::Box, rc::Rc, vec::Vec};
use runtime::{Call, Handle, memory::PermissionsExt};

use super::{
    HUGE_PAGE_SIZE, MAP_LOCKED, MAP_PRIVATE, MAP_TYPE, MapRequest, O_WRONLY, VmaKind,
    allocate_huge, check_huge_file_mapping, huge_block_address, mapping_error, mmap_error,
    validate_huge_request,
};
use crate::{
    elf::PAGE_SIZE,
    file::OpenFileDescription,
    memory::{HugeBlock, Origin, Reservation},
    process::Process,
    syscall::{
        abi::{EACCES, EBUSY, EINVAL, EIO, ENOMEM, EPERM, Errno, SyscallResult},
        file::{completion, filesystem_error},
    },
};

const MAPPING_TIMEOUT_NS: u64 = 10_000_000_000;

pub(in crate::syscall) struct Pending<'a>(Box<FileMapping<'a>>);

impl<'a> Pending<'a> {
    pub(super) fn new(mapping: Box<FileMapping<'a>>) -> Self {
        Self(mapping)
    }

    pub fn deadline(&self) -> Option<u64> {
        self.0.deadline
    }

    pub fn call(&self) -> Option<&Handle<Call>> {
        match &self.0.request {
            Stage::Source(request) => Some(request.call()),
            Stage::MapHuge(request) => Some(request.call()),
            Stage::Cached(_) | Stage::Prepare => None,
        }
    }

    pub fn poll(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        self.0.poll(process)
    }
}

pub(in crate::syscall) struct FileMapping<'a> {
    origin: Option<Rc<Origin>>,
    file: Option<Rc<crate::memory::files::File>>,
    initial: Option<(usize, u64)>,
    description: Rc<OpenFileDescription<'a>>,
    request: Stage,
    arguments: MapRequest,
    length: usize,
    huge: Option<HugeMapping>,
    deadline: Option<u64>,
}

pub(super) enum Stage {
    Source(fs::client::PendingMapping),
    Cached(Rc<fs::client::MappingSource>),
    MapHuge(fs::client::PendingPageMap),
    Prepare,
}

struct HugeMapping {
    start: usize,
    reservation: Option<Reservation>,
    size: u64,
    blocks: Vec<HugeBlock>,
    next: usize,
    count: usize,
}

impl<'a> FileMapping<'a> {
    pub(super) fn new(
        description: Rc<OpenFileDescription<'a>>,
        origin: Option<Rc<Origin>>,
        request: Stage,
        arguments: MapRequest,
        length: usize,
    ) -> Self {
        Self {
            origin,
            file: None,
            initial: None,
            description,
            request,
            arguments,
            length,
            huge: None,
            deadline: mapping_deadline(),
        }
    }

    fn arm_deadline(&mut self) {
        self.deadline = mapping_deadline();
    }

    fn poll(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        match &mut self.request {
            Stage::Source(_) => self.poll_source(process),
            Stage::Cached(source) => {
                let source = Rc::clone(source);
                self.prepare_source(process, source)
            }
            Stage::MapHuge(_) => self.poll_map_huge(process),
            Stage::Prepare => self.advance(process),
        }
    }

    fn poll_source(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        let Stage::Source(request) = &mut self.request else {
            unreachable!()
        };
        let source = match completion(request.try_complete()) {
            Some(Ok(source)) => Rc::new(source),
            Some(Err(error)) => return self.fail(filesystem_error(error)),
            None => return self.wait(),
        };
        if let OpenFileDescription::Regular { mapping, .. } = self.description.as_ref() {
            *mapping.borrow_mut() = Some(Rc::clone(&source));
        }
        self.prepare_source(process, source)
    }

    fn prepare_source(
        &mut self,
        process: &Process<'_>,
        source: Rc<fs::client::MappingSource>,
    ) -> Option<SyscallResult> {
        if source.granule != 0 {
            if let Err(error) = self.begin_huge(process, source.granule) {
                return self.fail(error);
            }
        } else if self.description.flags() & 3 == O_WRONLY
            || (self.arguments.flags & MAP_TYPE != MAP_PRIVATE
                && self.description.flags() & 3 == super::O_RDONLY
                && self.arguments.permissions.writable())
        {
            return self.fail(EACCES);
        }
        let (size, generation) = match source.state() {
            Ok(state) => state,
            Err(error) => return self.fail(filesystem_error(error)),
        };
        self.initial = Some((size, generation));
        if let Some(huge) = &mut self.huge {
            huge.size = size as u64;
        }
        let shared = self.arguments.flags & MAP_TYPE != MAP_PRIVATE;
        let mut writable = shared && self.description.flags() & 3 != super::O_RDONLY;
        let mut memfd_mapping = None;
        if writable
            && let OpenFileDescription::Regular {
                memfd: Some(memfd), ..
            } = self.description.as_ref()
        {
            if memfd.sealing.get() {
                return self.fail(EBUSY);
            }
            if memfd.seals.get() & fs::SEAL_WRITE != 0 {
                if self.arguments.permissions.writable() {
                    return self.fail(EPERM);
                }
                writable = false;
            } else {
                memfd_mapping = Some(memfd.map_writable());
            }
        }
        let lifetime = match self.description.as_ref() {
            OpenFileDescription::Regular { _lifetime, .. } => _lifetime.clone(),
            _ => None,
        };
        self.file = Some(Rc::new(crate::memory::files::File {
            source,
            observed: core::cell::Cell::new((size, generation)),
            shared,
            writable,
            _memfd_mapping: memfd_mapping,
            _inotify_lifetime: lifetime,
        }));
        process.address_space.registry().track(self.file.as_ref()?);
        self.request = Stage::Prepare;
        self.advance(process)
    }

    fn poll_map_huge(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        let Stage::MapHuge(request) = &mut self.request else {
            unreachable!()
        };
        let frames = match completion(request.try_complete()) {
            Some(Ok(frames)) => frames,
            Some(Err(error)) => return self.fail(filesystem_error(error)),
            None => return self.wait(),
        };
        if frames.first != 0 || frames.pages != (HUGE_PAGE_SIZE / PAGE_SIZE) as u64 {
            return self.fail(EINVAL);
        }
        let permissions = self.arguments.permissions;
        let private = self.arguments.flags & MAP_TYPE == MAP_PRIVATE;
        let readonly_desc = self.description.flags() & 3 == super::O_RDONLY;
        let Some(huge) = self.huge.as_mut() else {
            return self.fail(EINVAL);
        };
        let address = match huge_block_address(huge.start, huge.next) {
            Ok(address) => address,
            Err(error) => return self.fail(error),
        };
        let frames = if private {
            match process
                .address_space
                .copy_frames(&frames.frames, HUGE_PAGE_SIZE)
            {
                Ok(frames) => frames,
                Err(error) => return self.fail(mapping_error(error)),
            }
        } else {
            frames.frames
        };
        huge.blocks.push(HugeBlock {
            address,
            frames,
            permissions,
            kind: if !private && readonly_desc {
                VmaKind::ReadOnlyFile
            } else {
                VmaKind::File
            },
        });
        huge.next += 1;
        self.request = Stage::Prepare;
        self.advance_huge(process)
    }

    fn advance(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        if self.huge.is_some() {
            self.advance_huge(process)
        } else {
            self.finish_ordinary(process)
        }
    }

    fn wait(&mut self) -> Option<SyscallResult> {
        let expired = self
            .deadline
            .is_some_and(|deadline| runtime::thread::now_ns().is_ok_and(|now| now >= deadline));
        if expired { self.fail(EIO) } else { None }
    }

    fn fail(&mut self, error: Errno) -> Option<SyscallResult> {
        let _ = self.release_reservation();
        Some(Err(error))
    }

    fn view(&self) -> Result<Option<crate::memory::files::View>, Errno> {
        self.file
            .as_ref()
            .map(|file| {
                let (size, generation) = file.source.state().map_err(filesystem_error)?;
                if Some((size, generation)) != self.initial {
                    return Err(crate::syscall::abi::EAGAIN);
                }
                Ok(crate::memory::files::View {
                    file: Rc::clone(file),
                    generation,
                    size,
                })
            })
            .transpose()
    }

    fn begin_huge(&mut self, process: &Process<'_>, hugepage: usize) -> Result<(), Errno> {
        if hugepage != HUGE_PAGE_SIZE {
            return Err(EINVAL);
        }
        self.arguments = super::normalize_huge_request(self.arguments)?;
        let request = self.arguments;
        if process.limits.address_space().is_some_and(|limit| {
            process
                .address_space
                .mapped()
                .saturating_add(request.length)
                > limit
        }) {
            return Err(ENOMEM);
        }
        validate_huge_request(&request)?;
        check_huge_file_mapping(request.flags, request.permissions, &self.description)?;
        let (start, reservation) = super::huge_start(process, &request)?;
        self.huge = Some(HugeMapping {
            start,
            reservation,
            size: 0,
            blocks: Vec::new(),
            next: 0,
            count: request.length / HUGE_PAGE_SIZE,
        });
        Ok(())
    }

    fn advance_huge(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        loop {
            let Some(huge) = self.huge.as_ref() else {
                return self.fail(EINVAL);
            };
            let (start, next, count, size) = (huge.start, huge.next, huge.count, huge.size);
            let (offset, permissions) = (self.arguments.offset, self.arguments.permissions);
            if next == count {
                return Some(self.finish_huge(process));
            }
            let Some(chunk_offset) = next
                .checked_mul(HUGE_PAGE_SIZE)
                .and_then(|chunk| chunk.checked_add(offset))
            else {
                return self.fail(ENOMEM);
            };
            if (chunk_offset as u64) < size {
                let file = self.file.as_ref()?;
                let request = match file.source.start_map(chunk_offset, file.writable) {
                    Ok(request) => request,
                    Err(error) => return self.fail(filesystem_error(error)),
                };
                self.request = Stage::MapHuge(request);
                self.arm_deadline();
                return None;
            }
            let address = match huge_block_address(start, next) {
                Ok(address) => address,
                Err(error) => return self.fail(error),
            };
            let frames = match allocate_huge(process, super::HUGE_RIGHTS) {
                Ok(frames) => frames,
                Err(error) => return self.fail(error),
            };
            let huge = self.huge.as_mut()?;
            huge.blocks.push(HugeBlock {
                address,
                frames: Rc::new(frames),
                permissions,
                kind: VmaKind::BeyondEof,
            });
            huge.next += 1;
        }
    }

    fn finish_huge(&mut self, process: &Process<'_>) -> SyscallResult {
        let view = self.view()?;
        let Some(huge) = self.huge.as_ref() else {
            return Err(EINVAL);
        };
        let (start, replace, exact) = (huge.start, self.arguments.replace, self.arguments.exact);
        if let Err(error) = self.release_reservation() {
            return Err(mmap_error(error, exact, replace));
        }
        let Some(huge) = self.huge.as_ref() else {
            return Err(EINVAL);
        };
        process
            .address_space
            .install_huge(&huge.blocks, replace, self.arguments.readable)
            .map_err(|error| mmap_error(error, exact, replace))?;
        if let Some(view) = view {
            process.address_space.record_file(
                start..start + self.arguments.length,
                view,
                self.arguments.offset as u64,
                self.origin.clone(),
            );
        }
        Ok(start)
    }

    fn release_reservation(&mut self) -> Result<(), runtime::Error> {
        match self
            .huge
            .as_mut()
            .and_then(|huge| huge.reservation.as_mut())
        {
            Some(reservation) => reservation.release(),
            None => Ok(()),
        }
    }

    fn finish_ordinary(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        let view = match self.view() {
            Ok(Some(view)) => view,
            Ok(None) => return self.fail(EIO),
            Err(error) => return self.fail(error),
        };
        let lock = match super::lock::mapping_lock(process, self.arguments.flags & MAP_LOCKED != 0)
        {
            Ok(lock) => lock,
            Err(error) => return self.fail(error),
        };
        let hint =
            (self.arguments.address != 0).then_some(self.arguments.address & !(PAGE_SIZE - 1));
        Some(
            process
                .address_space
                .install_file(
                    hint,
                    self.arguments.exact,
                    self.arguments.replace,
                    self.length,
                    (self.arguments.permissions, self.arguments.readable),
                    self.arguments.offset as u64,
                    self.origin.clone(),
                    view,
                    lock,
                )
                .map_err(|error| mmap_error(error, self.arguments.exact, self.arguments.replace)),
        )
    }
}

fn mapping_deadline() -> Option<u64> {
    runtime::thread::now_ns()
        .ok()?
        .checked_add(MAPPING_TIMEOUT_NS)
}
