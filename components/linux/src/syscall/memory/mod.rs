// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use alloc::{boxed::Box, rc::Rc, vec::Vec};
use core::ops::Range;
use runtime::{
    Handle, Memory, Rights,
    memory::{Permissions, PermissionsExt},
};

use super::file::filesystem_error;
use super::{
    Outcome,
    abi::{
        EACCES, EAGAIN, EBADF, EBUSY, EEXIST, EFAULT, EINVAL, EIO, ENODEV, ENOMEM, EOPNOTSUPP,
        EOVERFLOW, Errno, SyscallResult,
    },
};
use crate::{
    elf::PAGE_SIZE,
    file::OpenFileDescription,
    memory::{
        AddressSpace, AnonymousOptions, HugeBlock, Origin, RemapExtension, Reservation, VmaKind,
    },
    process::Process,
};

pub(super) use mapping::Pending;
use mapping::{FileMapping, Stage};
pub(super) mod lock;
mod mapping;

// REFERENCE: https://man7.org/linux/man-pages/man2/mmap.2.html
const O_RDONLY: u32 = 0;
const O_WRONLY: u32 = 1;
const MAP_SHARED: usize = 1;
const MAP_PRIVATE: usize = 2;
const MAP_SHARED_VALIDATE: usize = 3;
const MAP_TYPE: usize = 0xf;
const MAP_FIXED: usize = 0x10;
const MAP_ANONYMOUS: usize = 0x20;
// Linux accepts MAP_DENYWRITE and MAP_STACK without changing the mapping behavior.
const MAP_DENYWRITE: usize = 0x800;
const MAP_STACK: usize = 0x20000;
const MAP_LOCKED: usize = 0x2000;
const MAP_NORESERVE: usize = 0x4000;
const MAP_FIXED_NOREPLACE: usize = 0x100000;
// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/asm-generic/mman-common.h?h=v6.12
const MAP_HUGETLB: usize = 0x40000;
// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/asm-generic/hugetlb_encode.h?h=v6.12
// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/linux/mman.h?h=v6.12
const MAP_HUGE_SHIFT: u32 = 26;
const MAP_HUGE_MASK: usize = 0x3f << MAP_HUGE_SHIFT;
const MAP_HUGE_2MB: usize = 21 << MAP_HUGE_SHIFT;
const HUGE_PAGE_SIZE: usize = 2 * 1024 * 1024;
const HUGE_FRAMES: u64 = (HUGE_PAGE_SIZE / PAGE_SIZE) as u64;
const HUGE_RIGHTS: Rights = Rights::READ_WRITE
    .union(Rights::MAP)
    .union(Rights::EXECUTE)
    .union(Rights::DUPLICATE)
    .union(Rights::TRANSFER);

// REFERENCE: https://man7.org/linux/man-pages/man2/msync.2.html
const MS_ASYNC: usize = 1;
const MS_INVALIDATE: usize = 2;
const MS_SYNC: usize = 4;

pub(super) fn mmap<'a>(process: &Process<'a>, arguments: [usize; 6]) -> Outcome<'a> {
    let [address, length, protection, flags, raw, offset] = arguments;
    if !offset.is_multiple_of(PAGE_SIZE) {
        return Outcome::Complete(Err(EINVAL));
    }
    let file = if flags & MAP_ANONYMOUS == 0 {
        let Some(descriptor) = process.files.get(raw as i32 as usize) else {
            return Outcome::Complete(Err(EBADF));
        };
        if descriptor.description.path_only() {
            return Outcome::Complete(Err(EBADF));
        }
        Some(Rc::clone(&descriptor.description))
    } else {
        None
    };
    let parsed = match parse_mmap_flags(address, length, protection, flags) {
        Ok(parsed) => parsed,
        Err(error) => return Outcome::Complete(Err(error)),
    };
    let request = MapRequest {
        address,
        length,
        offset,
        flags,
        permissions: parsed.permissions,
        readable: protection & 1 != 0,
        exact: parsed.exact,
        replace: parsed.replace,
    };
    if parsed.huge && file.is_none() {
        return Outcome::Complete(anonymous_huge_mapping(process, request));
    }
    let rounded = match validate_ordinary_request(process, &request) {
        Ok(rounded) => rounded,
        Err(error) => return Outcome::Complete(Err(error)),
    };
    if let Some(description) = file {
        return match start_file_mapping(description, request, rounded) {
            Ok(pending) => Outcome::Pending(super::Operation::Memory(pending)),
            Err(error) => Outcome::Complete(Err(error)),
        };
    }
    let lock = match lock::mapping_lock(process, flags & MAP_LOCKED != 0) {
        Ok(lock) => lock,
        Err(error) => return Outcome::Complete(Err(error)),
    };
    let result = process
        .address_space
        .map_anonymous(
            (address != 0).then_some(address & !(PAGE_SIZE - 1)),
            rounded,
            parsed.permissions,
            AnonymousOptions {
                exact: parsed.exact,
                replace: parsed.replace,
                shared: flags & MAP_TYPE != MAP_PRIVATE,
                noreserve: flags & MAP_NORESERVE != 0,
                readable: protection & 1 != 0,
                lock,
            },
        )
        .map_err(|error| mmap_error(error, parsed.exact, parsed.replace));
    Outcome::Complete(result)
}

struct ParsedFlags {
    permissions: Permissions,
    huge: bool,
    exact: bool,
    replace: bool,
}

fn parse_mmap_flags(
    address: usize,
    length: usize,
    protection: usize,
    flags: usize,
) -> Result<ParsedFlags, Errno> {
    let mapping_type = flags & MAP_TYPE;
    let anonymous = flags & MAP_ANONYMOUS != 0;
    let huge = flags & MAP_HUGETLB != 0;
    if length == 0 || !matches!(mapping_type, MAP_PRIVATE | MAP_SHARED | MAP_SHARED_VALIDATE) {
        return Err(EINVAL);
    }
    if anonymous && !huge && mapping_type == MAP_SHARED_VALIDATE {
        return Err(EINVAL);
    }
    let permissions = permissions(protection)?;
    let valid_mask = MAP_TYPE
        | MAP_ANONYMOUS
        | MAP_DENYWRITE
        | MAP_LOCKED
        | MAP_NORESERVE
        | MAP_FIXED
        | MAP_STACK
        | MAP_FIXED_NOREPLACE
        | MAP_HUGETLB
        | MAP_HUGE_MASK;
    if flags & !valid_mask != 0 {
        return Err(if mapping_type == MAP_SHARED_VALIDATE {
            EOPNOTSUPP
        } else {
            EINVAL
        });
    }
    if flags & MAP_FIXED != 0 && flags & MAP_FIXED_NOREPLACE != 0 {
        return Err(EINVAL);
    }
    let encoding = flags & MAP_HUGE_MASK;
    if encoding != 0 && (!huge || encoding != MAP_HUGE_2MB) {
        return Err(EINVAL);
    }
    let exact = flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) != 0;
    if exact && address == 0 {
        return Err(ENOMEM);
    }
    Ok(ParsedFlags {
        permissions,
        huge,
        exact,
        replace: flags & MAP_FIXED != 0,
    })
}

fn validate_ordinary_request(process: &Process<'_>, request: &MapRequest) -> Result<usize, Errno> {
    let length = request
        .length
        .checked_next_multiple_of(PAGE_SIZE)
        .filter(|length| *length <= isize::MAX as usize)
        .ok_or(ENOMEM)?;
    if process
        .limits
        .address_space()
        .is_some_and(|limit| process.address_space.mapped().saturating_add(length) > limit)
    {
        return Err(ENOMEM);
    }
    if request.exact
        && request.address != 0
        && process.attaches.iter().any(|(start, attach)| {
            *start < request.address.saturating_add(length)
                && start.saturating_add(attach.mapped_length) > request.address
        })
    {
        // A fixed replacement would detach a System V mapping without updating
        // its attachment record, so keep the mapping owned by shmdt.
        return Err(EINVAL);
    }
    if request.exact && !request.address.is_multiple_of(PAGE_SIZE) {
        return Err(EINVAL);
    }
    Ok(length)
}

fn start_file_mapping<'a>(
    description: Rc<OpenFileDescription<'a>>,
    request: MapRequest,
    rounded: usize,
) -> Result<Pending<'a>, Errno> {
    let OpenFileDescription::Regular {
        file,
        path,
        mapping,
        ..
    } = description.as_ref()
    else {
        return Err(ENODEV);
    };
    request
        .offset
        .checked_add(rounded)
        .filter(|end| *end <= i64::MAX as usize)
        .ok_or(EOVERFLOW)?;
    let origin = path
        .as_ref()
        .map(|path| Rc::new(Origin::File(Rc::clone(path))));
    let stage = match mapping.borrow().as_ref() {
        Some(source) => Stage::Cached(Rc::clone(source)),
        None => Stage::Source(file.start_mapping_source().map_err(filesystem_error)?),
    };
    Ok(Pending::new(Box::new(FileMapping::new(
        description,
        origin,
        stage,
        request,
        rounded,
    ))))
}

#[derive(Clone, Copy)]
pub(super) struct MapRequest {
    address: usize,
    length: usize,
    offset: usize,
    flags: usize,
    permissions: Permissions,
    readable: bool,
    exact: bool,
    replace: bool,
}

pub(super) fn normalize_huge_request(mut request: MapRequest) -> Result<MapRequest, Errno> {
    request.length = request
        .length
        .checked_next_multiple_of(HUGE_PAGE_SIZE)
        .ok_or(ENOMEM)?;
    if !request.exact {
        request.address &= !(HUGE_PAGE_SIZE - 1);
    }
    Ok(request)
}

pub(super) fn validate_huge_request(request: &MapRequest) -> Result<(), Errno> {
    if !request.length.is_multiple_of(HUGE_PAGE_SIZE)
        || !request.offset.is_multiple_of(HUGE_PAGE_SIZE)
        || (request.address != 0 && !request.address.is_multiple_of(HUGE_PAGE_SIZE))
    {
        return Err(EINVAL);
    }
    if request.length > isize::MAX as usize {
        return Err(ENOMEM);
    }
    if request
        .offset
        .checked_add(request.length)
        .filter(|end| *end <= i64::MAX as usize)
        .is_none()
    {
        return Err(EOVERFLOW);
    }
    if request.exact && !request.address.is_multiple_of(HUGE_PAGE_SIZE) {
        return Err(EINVAL);
    }
    if request.address != 0 && !request.exact && !request.address.is_multiple_of(PAGE_SIZE) {
        return Err(EINVAL);
    }
    Ok(())
}

fn anonymous_huge_mapping(process: &Process<'_>, request: MapRequest) -> SyscallResult {
    let request = normalize_huge_request(request)?;
    validate_huge_request(&request)?;
    if process.limits.address_space().is_some_and(|limit| {
        process
            .address_space
            .mapped()
            .saturating_add(request.length)
            > limit
    }) {
        return Err(ENOMEM);
    }
    let start = reserve_huge_start(process, &request)?;
    let count = request.length / HUGE_PAGE_SIZE;
    let shared = request.flags & MAP_TYPE != MAP_PRIVATE;
    let base_kind = if shared {
        VmaKind::new_shared()
    } else {
        VmaKind::Anonymous
    };
    let mut blocks = Vec::new();
    blocks.try_reserve(count).map_err(|_| ENOMEM)?;
    for index in 0..count {
        blocks.push(HugeBlock {
            address: huge_block_address(start, index)?,
            frames: Rc::new(allocate_huge(process, HUGE_RIGHTS)?),
            permissions: request.permissions,
            kind: base_kind.shift(index * HUGE_PAGE_SIZE),
        });
    }
    process
        .address_space
        .install_huge(&blocks, request.replace, request.readable)
        .map_err(|error| mmap_error(error, request.exact, request.replace))?;
    Ok(start)
}

fn reserve_huge_start(process: &Process<'_>, request: &MapRequest) -> Result<usize, Errno> {
    let (start, reservation) = huge_start(process, request)?;
    if let Some(mut reservation) = reservation {
        reservation
            .release()
            .map_err(|error| mmap_error(error, request.exact, request.replace))?;
    }
    Ok(start)
}

fn huge_start(
    process: &Process<'_>,
    request: &MapRequest,
) -> Result<(usize, Option<Reservation>), Errno> {
    let bounds = process.address_space.bounds();
    let (start, reservation) = if request.exact {
        (request.address, None)
    } else {
        let hint = (request.address != 0).then_some(request.address);
        let reservation = process
            .address_space
            .reserve_huge(request.length, hint)
            .map_err(|error| mmap_error(error, request.exact, request.replace))?;
        let range = reservation.range().ok_or(EIO)?;
        (range.start, Some(reservation))
    };
    let end = start.checked_add(request.length).ok_or(ENOMEM)?;
    if !start.is_multiple_of(HUGE_PAGE_SIZE) || start < bounds.start || end > bounds.end {
        return Err(ENOMEM);
    }
    Ok((start, reservation))
}

pub(super) fn check_huge_file_mapping(
    flags: usize,
    permissions: Permissions,
    description: &OpenFileDescription<'_>,
) -> Result<(), Errno> {
    // REFERENCE: https://man7.org/linux/man-pages/man2/mmap.2.html
    let mode = description.flags() & 3;
    if mode == O_WRONLY {
        return Err(EACCES);
    }
    if flags & MAP_TYPE != MAP_PRIVATE && mode == O_RDONLY && permissions.writable() {
        return Err(EACCES);
    }
    Ok(())
}

pub(super) fn huge_block_address(start: usize, index: usize) -> Result<usize, Errno> {
    index
        .checked_mul(HUGE_PAGE_SIZE)
        .and_then(|offset| start.checked_add(offset))
        .ok_or(ENOMEM)
}

pub(super) fn allocate_huge(
    process: &Process<'_>,
    rights: Rights,
) -> Result<Handle<Memory>, Errno> {
    process
        .address_space
        .allocate_contiguous(HUGE_FRAMES, HUGE_PAGE_SIZE, rights)
        .map_err(mapping_error)
}

fn map_error(error: runtime::Error, exact: bool) -> Errno {
    match error {
        runtime::Error::Kernel(runtime::KernelError::Busy) if exact => EEXIST,
        error => mapping_error(error),
    }
}

pub(super) fn mmap_error(error: runtime::Error, exact: bool, replace: bool) -> Errno {
    if replace {
        mapping_error(error)
    } else {
        map_error(error, exact)
    }
}

pub(super) fn munmap(space: &AddressSpace, address: usize, length: usize) -> SyscallResult {
    if length == 0 {
        return Err(EINVAL);
    }
    let range = range(address, length).map_err(|_| EINVAL)?;
    space.unmap(range).map_err(|error| match error {
        runtime::Error::Kernel(
            runtime::KernelError::Busy | runtime::KernelError::InvalidArgument,
        ) => EINVAL,
        error => mapping_error(error),
    })?;
    Ok(0)
}

pub(super) fn msync(
    space: &AddressSpace,
    address: usize,
    length: usize,
    flags: usize,
) -> SyscallResult {
    if flags & !(MS_ASYNC | MS_INVALIDATE | MS_SYNC) != 0
        || (flags & MS_ASYNC != 0 && flags & MS_SYNC != 0)
    {
        return Err(EINVAL);
    }
    let range = range(address, length)?;
    space
        .msync(range, flags & MS_INVALIDATE != 0)
        .map_err(|error| match error {
            runtime::Error::Kernel(runtime::KernelError::Busy) => EBUSY,
            error => mapping_error(error),
        })?;
    Ok(0)
}

// REFERENCE: https://man7.org/linux/man-pages/man2/mprotect.2.html
pub(super) fn mprotect(
    space: &AddressSpace,
    address: usize,
    length: usize,
    protection: usize,
) -> SyscallResult {
    let permissions = permissions(protection)?;
    let range = range(address, length)?;
    if !range.is_empty() {
        space
            .protect(range, permissions, protection & 1 != 0)
            .map_err(|error| match error {
                runtime::Error::Kernel(runtime::KernelError::InvalidArgument) => EINVAL,
                error => mapping_error(error),
            })?;
    }
    Ok(0)
}

const MREMAP_MAYMOVE: usize = 1;
const MREMAP_FIXED: usize = 2;
const MREMAP_DONTUNMAP: usize = 4;

// REFERENCE: https://man7.org/linux/man-pages/man2/mremap.2.html
pub(super) fn mremap(process: &Process<'_>, arguments: [usize; 6]) -> SyscallResult {
    let space = &process.address_space;
    let [old_address, old_size, new_size, flags, new_address, ..] = arguments;
    if flags & !(MREMAP_MAYMOVE | MREMAP_FIXED | MREMAP_DONTUNMAP) != 0
        || (flags & MREMAP_FIXED != 0 && flags & MREMAP_MAYMOVE == 0)
        || (flags & MREMAP_DONTUNMAP != 0 && (flags & MREMAP_MAYMOVE == 0 || old_size != new_size))
        || old_size == 0
        || new_size == 0
        || !old_address.is_multiple_of(PAGE_SIZE)
    {
        return Err(EINVAL);
    }
    if flags & MREMAP_DONTUNMAP != 0 {
        return Err(EOPNOTSUPP);
    }
    let old = range(old_address, old_size)?;
    let new_length = new_size
        .checked_next_multiple_of(PAGE_SIZE)
        .filter(|length| *length <= isize::MAX as usize)
        .ok_or(ENOMEM)?;
    let bounds = space.bounds();
    if old.start < bounds.start || old.end > bounds.end {
        return Err(EFAULT);
    }
    let extension = space
        .validate_remap(
            &old,
            new_length.saturating_sub(old.len()),
            lock::limit(process),
        )
        .map_err(old_error)?;
    if flags & MREMAP_FIXED != 0 {
        return move_fixed(space, old, new_length, new_address, extension);
    }
    if new_length <= old.len() {
        if new_length < old.len() {
            space
                .unmap(old.start + new_length..old.end)
                .map_err(mapping_error)?;
        }
        return Ok(old_address);
    }
    let extension = extension.ok_or(ENOMEM)?;
    if space
        .try_expand(old.end, new_length - old.len(), extension)
        .map_err(mapping_error)?
    {
        return Ok(old_address);
    }
    if flags & MREMAP_MAYMOVE == 0 {
        return Err(ENOMEM);
    }
    space
        .relocate_remap(old, new_length, None, Some(extension))
        .map_err(mapping_error)
}

fn old_error(error: runtime::Error) -> Errno {
    match error {
        runtime::Error::Kernel(
            runtime::KernelError::BadAddress
            | runtime::KernelError::Busy
            | runtime::KernelError::InvalidArgument,
        ) => EFAULT,
        error => mapping_error(error),
    }
}

fn move_fixed(
    space: &AddressSpace,
    old: Range<usize>,
    new_length: usize,
    new_address: usize,
    extension: Option<RemapExtension>,
) -> SyscallResult {
    if new_address == 0 || !new_address.is_multiple_of(PAGE_SIZE) {
        return Err(EINVAL);
    }
    let end = new_address.checked_add(new_length).ok_or(EINVAL)?;
    let bounds = space.bounds();
    if new_address < bounds.start || end > bounds.end || (old.start < end && new_address < old.end)
    {
        return Err(EINVAL);
    }
    space
        .relocate_remap(old, new_length, Some(new_address), extension)
        .map_err(|error| match error {
            runtime::Error::Kernel(
                runtime::KernelError::Busy | runtime::KernelError::InvalidArgument,
            ) => EINVAL,
            error => mapping_error(error),
        })
}

fn range(address: usize, length: usize) -> Result<Range<usize>, Errno> {
    if !address.is_multiple_of(PAGE_SIZE) {
        return Err(EINVAL);
    }
    let end = length
        .checked_next_multiple_of(PAGE_SIZE)
        .and_then(|length| address.checked_add(length))
        .ok_or(ENOMEM)?;
    Ok(address..end)
}

fn permissions(protection: usize) -> Result<Permissions, Errno> {
    match protection {
        0 => Ok(Permissions::NoAccess),
        1 => Ok(Permissions::ReadOnly),
        2 | 3 => Ok(Permissions::ReadWrite),
        4 => Ok(Permissions::ExecuteOnly),
        5 => Ok(Permissions::ReadExecute),
        6 | 7 => Ok(Permissions::ReadWriteExecute),
        _ => Err(EINVAL),
    }
}

fn mapping_error(error: runtime::Error) -> Errno {
    match error {
        runtime::Error::Kernel(runtime::KernelError::WouldBlock) => EAGAIN,
        runtime::Error::Kernel(runtime::KernelError::Denied | runtime::KernelError::Busy) => EACCES,
        runtime::Error::Kernel(runtime::KernelError::Unsupported) => EOPNOTSUPP,
        runtime::Error::Kernel(
            runtime::KernelError::NoMemory
            | runtime::KernelError::BadAddress
            | runtime::KernelError::InvalidArgument,
        ) => ENOMEM,
        _ => EIO,
    }
}

// REFERENCE: https://man7.org/linux/man-pages/man2/madvise.2.html
pub(super) fn madvise(space: &AddressSpace, arguments: [usize; 6]) -> SyscallResult {
    use crate::file::ReadAdvice;
    use crate::memory::MappingAdvice;

    let [address, length, advice, ..] = arguments;
    let change = match advice as i32 {
        0 => Some(MappingAdvice::Read(ReadAdvice::Normal)),
        1 => Some(MappingAdvice::Read(ReadAdvice::Random)),
        2 => Some(MappingAdvice::Read(ReadAdvice::Sequential)),
        3 | 4 => None,
        10 => Some(MappingAdvice::Omit(true)),
        11 => Some(MappingAdvice::Omit(false)),
        18 => Some(MappingAdvice::Wipe(true)),
        19 => Some(MappingAdvice::Wipe(false)),
        _ => return Err(EOPNOTSUPP),
    };
    let range = range(address, length)?;
    if range.is_empty() {
        return Ok(0);
    }
    let result = match change {
        Some(change) => space.advise_mapping(range, change),
        None if advice as i32 == 3 => space.prefetch_mapping(range),
        None => space.discard(range),
    };
    result.map_err(|error| match error {
        runtime::Error::Kernel(runtime::KernelError::Unsupported) => EOPNOTSUPP,
        runtime::Error::Kernel(runtime::KernelError::InvalidArgument) => EINVAL,
        error => mapping_error(error),
    })?;
    Ok(0)
}
