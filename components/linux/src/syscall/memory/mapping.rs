// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Asynchronous file probes and page acquisition for file-backed mappings.

use alloc::{boxed::Box, rc::Rc, vec::Vec};
use runtime::{Call, FrameAllocation, Handle, Rights, memory::PermissionsExt};

use super::{
    HUGE_PAGE_SIZE, MAP_PRIVATE, MapRequest, O_WRONLY, VmaKind, allocate_huge,
    check_huge_file_mapping, huge_block_address, mapping_error, mmap_error, validate_huge_request,
};
use crate::{
    elf::PAGE_SIZE,
    file::OpenFileDescription,
    memory::{HugeBlock, Origin, Reservation},
    process::Process,
    syscall::{
        abi::{EACCES, EINVAL, EIO, ENOMEM, EOVERFLOW, Errno, SyscallResult},
        file::{completion, filesystem_error},
    },
};

const MAPPING_TIMEOUT_NS: u64 = 10_000_000_000;
const PRIVATE_READ_CHUNK: usize = 64 * PAGE_SIZE;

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
            Stage::Info(request) => Some(request.call()),
            Stage::Source(request) => Some(request.call()),
            Stage::MapPage(request) => Some(request.call()),
            Stage::Metadata(request) => Some(request.call()),
            Stage::MapHuge(request) => Some(request.call()),
            Stage::Read(request) => request.call(),
            Stage::Prepare => None,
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
    size: usize,
    shared_pages: Vec<Handle<FrameAllocation>>,
    private_frames: Option<Handle<FrameAllocation>>,
    private_target: usize,
    private_done: usize,
    huge: Option<HugeMapping>,
    deadline: Option<u64>,
}

pub(super) enum Stage {
    Info(fs::client::PendingHugepageInfo),
    Metadata(fs::client::PendingMetadata),
    Source(fs::client::PendingMapping),
    MapPage(fs::client::PendingPageMap),
    MapHuge(fs::client::PendingPageMap),
    Read(fs::client::PendingRead),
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
            size: 0,
            shared_pages: Vec::new(),
            private_frames: None,
            private_target: 0,
            private_done: 0,
            huge: None,
            deadline: mapping_deadline(),
        }
    }

    fn arm_deadline(&mut self) {
        self.deadline = mapping_deadline();
    }

    fn poll(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        loop {
            let result = match &mut self.request {
                Stage::Info(_) => self.poll_info(process),
                Stage::Source(_) => self.poll_source(process),
                Stage::Metadata(_) => self.poll_metadata(process),
                Stage::MapPage(_) => self.poll_map_page(process),
                Stage::MapHuge(_) => self.poll_map_huge(process),
                Stage::Read(_) => self.poll_read(process),
                Stage::Prepare => self.advance(process),
            };
            if result.is_none()
                && matches!(&self.request, Stage::Read(request) if request.call().is_none())
            {
                continue;
            }
            return result;
        }
    }

    fn poll_info(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        let Stage::Info(request) = &mut self.request else {
            unreachable!()
        };
        let hugepage = match completion(request.try_complete()) {
            Some(Ok(size)) => size,
            Some(Err(error)) => return self.fail(filesystem_error(error)),
            None => return self.wait(),
        };
        if hugepage == 0 {
            return self.start_ordinary();
        }
        if let Err(error) = self.begin_huge(process, hugepage) {
            return Some(Err(error));
        }
        self.start_source()
    }

    fn poll_source(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        let Stage::Source(request) = &mut self.request else {
            unreachable!()
        };
        let source = match completion(request.try_complete()) {
            Some(Ok(source)) => source,
            Some(Err(error)) => return self.fail(filesystem_error(error)),
            None => return self.wait(),
        };
        let (size, generation) = match source.state() {
            Ok(state) => state,
            Err(error) => return self.fail(filesystem_error(error)),
        };
        self.size = size;
        self.initial = Some((size, generation));
        if let Some(huge) = &mut self.huge {
            huge.size = size as u64;
        }
        let shared = self.arguments.flags & 3 != MAP_PRIVATE;
        self.file = Some(Rc::new(crate::memory::files::File {
            source,
            observed: core::cell::Cell::new((size, generation)),
            shared,
            writable: shared && self.description.flags() & 3 != super::O_RDONLY,
        }));
        process.address_space.registry().track(self.file.as_ref()?);
        self.request = Stage::Prepare;
        self.advance(process)
    }

    fn poll_metadata(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        let Stage::Metadata(request) = &mut self.request else {
            unreachable!()
        };
        let metadata = match completion(request.try_complete()) {
            Some(Ok(metadata)) => metadata,
            Some(Err(error)) => return self.fail(filesystem_error(error)),
            None => return self.wait(),
        };
        if self.huge.is_some() {
            if !metadata.size.is_multiple_of(HUGE_PAGE_SIZE as u64) {
                return self.fail(EINVAL);
            }
            if let Some(huge) = self.huge.as_mut() {
                huge.size = metadata.size;
            }
            self.request = Stage::Prepare;
            return self.advance_huge(process);
        }
        self.size = match usize::try_from(metadata.size) {
            Ok(size) => size,
            Err(_) => return self.fail(EOVERFLOW),
        };
        self.private_target = self
            .size
            .saturating_sub(self.arguments.offset)
            .min(self.length);
        let pages = self.private_target.div_ceil(PAGE_SIZE);
        if pages > 0 {
            let rights = Rights::READ_WRITE | Rights::MAP | Rights::EXECUTE;
            let frames = match process.address_space.allocate(pages as u64, rights) {
                Ok(frames) => frames,
                Err(error) => return self.fail(mapping_error(error)),
            };
            self.private_frames = Some(frames);
        }
        self.request = Stage::Prepare;
        self.advance_private(process)
    }

    fn poll_map_page(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        let Stage::MapPage(request) = &mut self.request else {
            unreachable!()
        };
        let frames = match completion(request.try_complete()) {
            Some(Ok(frames)) => frames,
            Some(Err(error)) => return self.fail(filesystem_error(error)),
            None => return self.wait(),
        };
        self.shared_pages.push(frames);
        self.request = Stage::Prepare;
        self.advance_shared(process)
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
        let permissions = self.arguments.permissions;
        let private = self.arguments.flags & 3 == MAP_PRIVATE;
        let readonly_desc = self.description.flags() & 3 == super::O_RDONLY;
        let Some(huge) = self.huge.as_mut() else {
            return self.fail(EINVAL);
        };
        let address = match huge_block_address(huge.start, huge.next) {
            Ok(address) => address,
            Err(error) => return self.fail(error),
        };
        let frames = if private {
            match process.address_space.copy_frames(&frames, HUGE_PAGE_SIZE) {
                Ok(frames) => frames,
                Err(error) => return self.fail(mapping_error(error)),
            }
        } else {
            Rc::new(frames)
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

    fn poll_read(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        let Stage::Read(request) = &mut self.request else {
            unreachable!()
        };
        let bytes = match completion(request.try_complete()) {
            Some(Ok(bytes)) => bytes,
            Some(Err(error)) => return self.fail(filesystem_error(error)),
            None => return self.wait(),
        };
        if bytes.is_empty() {
            self.private_done = self.private_target;
        } else {
            let Some(frames) = self.private_frames.as_mut() else {
                return self.fail(EIO);
            };
            if let Err(error) = frames.write(self.private_done, &bytes) {
                return self.fail(mapping_error(error));
            }
            self.private_done += bytes.len();
        }
        self.request = Stage::Prepare;
        self.advance_private(process)
    }

    fn advance(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        if self.huge.is_some() {
            self.advance_huge(process)
        } else if self.file.is_some() {
            self.advance_shared(process)
        } else {
            self.advance_private(process)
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

    fn start_ordinary(&mut self) -> Option<SyscallResult> {
        if self.description.flags() & 3 == O_WRONLY {
            return Some(Err(EACCES));
        }
        if self.arguments.flags & 3 != MAP_PRIVATE {
            if self.description.flags() & 3 == super::O_RDONLY
                && self.arguments.permissions.writable()
            {
                return Some(Err(EACCES));
            }
            return self.start_source();
        }
        self.start_metadata()
    }

    fn start_source(&mut self) -> Option<SyscallResult> {
        let OpenFileDescription::Regular { file, .. } = self.description.as_ref() else {
            return self.fail(EINVAL);
        };
        match file.start_mapping_source() {
            Ok(request) => {
                self.request = Stage::Source(request);
                self.arm_deadline();
                None
            }
            Err(error) => self.fail(filesystem_error(error)),
        }
    }

    fn start_metadata(&mut self) -> Option<SyscallResult> {
        let OpenFileDescription::Regular { file, .. } = self.description.as_ref() else {
            unreachable!()
        };
        match file.start_metadata() {
            Ok(request) => {
                self.request = Stage::Metadata(request);
                self.arm_deadline();
                None
            }
            Err(error) => self.fail(filesystem_error(error)),
        }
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
            let chunk_offset = match next
                .checked_mul(HUGE_PAGE_SIZE)
                .and_then(|chunk| chunk.checked_add(offset))
            {
                Some(chunk) => chunk,
                None => return self.fail(ENOMEM),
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
            .install_huge(&huge.blocks, replace)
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

    fn advance_shared(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        let total_pages = self.length / PAGE_SIZE;
        let offset = self.arguments.offset + self.shared_pages.len() * PAGE_SIZE;
        if self.shared_pages.len() < total_pages && offset < self.size {
            let file = self.file.as_ref()?;
            return match file.source.start_map(offset, file.writable) {
                Ok(request) => {
                    self.request = Stage::MapPage(request);
                    self.arm_deadline();
                    None
                }
                Err(error) => self.fail(filesystem_error(error)),
            };
        }
        let view = match self.view() {
            Ok(Some(view)) => view,
            Ok(None) => return self.fail(EIO),
            Err(error) => return self.fail(error),
        };
        let hint =
            (self.arguments.address != 0).then_some(self.arguments.address & !(PAGE_SIZE - 1));
        Some(
            process
                .address_space
                .install_shared_file(
                    hint,
                    self.arguments.exact,
                    self.arguments.replace,
                    self.length,
                    self.arguments.permissions,
                    self.arguments.offset as u64,
                    self.origin.clone(),
                    view,
                    core::mem::take(&mut self.shared_pages),
                )
                .map_err(|error| mmap_error(error, self.arguments.exact, self.arguments.replace)),
        )
    }

    fn advance_private(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        if self.private_done < self.private_target {
            let OpenFileDescription::Regular { file, .. } = self.description.as_ref() else {
                unreachable!()
            };
            let chunk = (self.private_target - self.private_done).min(PRIVATE_READ_CHUNK);
            return match file.start_read_at(self.arguments.offset + self.private_done, chunk) {
                Ok(request) => {
                    self.request = Stage::Read(request);
                    self.arm_deadline();
                    None
                }
                Err(error) => Some(Err(filesystem_error(error))),
            };
        }
        let hint =
            (self.arguments.address != 0).then_some(self.arguments.address & !(PAGE_SIZE - 1));
        let pages = self.private_target.div_ceil(PAGE_SIZE);
        Some(
            process
                .address_space
                .install_private_file(
                    hint,
                    self.arguments.exact,
                    self.arguments.replace,
                    self.length,
                    self.arguments.permissions,
                    self.arguments.offset as u64,
                    self.origin.clone(),
                    self.private_frames.take(),
                    pages,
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
