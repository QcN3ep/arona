// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Address space mapping, protection, remapping, and CoW fork operations.

use alloc::{rc::Rc, vec::Vec};
use core::ops::Range;
use runtime::{
    Handle, KernelError, Task,
    memory::{HUGE_PAGE_SIZE, Permissions, PermissionsExt},
    process::SupervisedTask,
};

use super::{
    AddressSpace, EAGER_ANON_BYTES, HUGE_FRAMES, HugeBlock, Origin, SharedTasks, files,
    frames::{FRAME_RIGHTS, Span, SpanFrames, strip_write},
    next_address_space_id,
    space::{FaultGrowth, Vma, VmaAdvice, VmaKind},
};
use crate::elf::PAGE_SIZE;

const DISCARD_ZERO_BYTES: usize = 64 * 1024;
#[repr(align(4096))]
struct ZeroPages([u8; DISCARD_ZERO_BYTES]);
static DISCARD_ZERO: ZeroPages = ZeroPages([0; DISCARD_ZERO_BYTES]);

pub(crate) struct AnonymousOptions {
    pub exact: bool,
    pub replace: bool,
    pub shared: bool,
    pub noreserve: bool,
    pub readable: bool,
    pub lock: super::MappingLock,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct RemapExtension {
    permissions: Permissions,
    readable: bool,
    shared: bool,
    lock: super::LockMode,
}

pub(super) struct Detached {
    vmas: Vec<Vma>,
    spans: Vec<Span>,
}

impl AddressSpace {
    pub(super) fn detach_range(&self, range: Range<usize>) -> Result<Detached, runtime::Error> {
        if range.is_empty() {
            return Ok(Detached {
                vmas: Vec::new(),
                spans: Vec::new(),
            });
        }
        {
            let state = self.state.borrow();
            if state.overlaps_guards_or_pending(&range) {
                return Err(runtime::Error::Kernel(KernelError::Busy));
            }
            if state.has_partial_huge(&range, HUGE_PAGE_SIZE) {
                return Err(runtime::Error::Kernel(KernelError::InvalidArgument));
            }
        }
        self.tasks.unmap_range(&self.state, range.clone())?;
        let mut state = self.state.borrow_mut();
        let spans = state.remove_spans(range.clone());
        let vmas = state.remove_vmas(range);
        Ok(Detached { vmas, spans })
    }

    pub(super) fn restore_detached(&self, detached: Detached) -> Result<(), runtime::Error> {
        let mut failed = false;
        for span in detached.spans {
            let res = if span.huge {
                self.tasks.map_huge(
                    span.frames.handle(),
                    span.frames.offset(),
                    span.frames.count(),
                    span.start,
                    span.mapped_permissions,
                )
            } else {
                self.tasks.map(
                    span.frames.handle(),
                    span.frames.offset(),
                    span.frames.count(),
                    span.start,
                    span.mapped_permissions,
                )
            };
            if res.is_ok() {
                self.state.borrow_mut().insert_span(span);
            } else {
                failed = true;
            }
        }
        if failed {
            return Err(runtime::Error::Kernel(KernelError::InvalidState));
        }
        let mut state = self.state.borrow_mut();
        for vma in detached.vmas {
            state.insert_vma(vma);
        }
        Ok(())
    }

    fn with_target(
        &self,
        address: Option<usize>,
        length: usize,
        alignment: usize,
        exact: bool,
        replace: bool,
        install: impl FnOnce(usize) -> Result<(), runtime::Error>,
    ) -> Result<usize, runtime::Error> {
        let (start, saved) = self.select_target(address, length, alignment, exact, replace)?;
        if let Err(error) = install(start) {
            let mut rollback_failed = self.detach_range(start..start + length).is_err();
            if let Some(saved) = saved
                && self.restore_detached(saved).is_err()
            {
                rollback_failed = true;
            }
            if rollback_failed {
                return Err(runtime::Error::Kernel(KernelError::InvalidState));
            }
            return Err(error);
        }
        Ok(start)
    }

    fn select_target(
        &self,
        address: Option<usize>,
        length: usize,
        alignment: usize,
        exact: bool,
        replace: bool,
    ) -> Result<(usize, Option<Detached>), runtime::Error> {
        if length == 0 || !length.is_multiple_of(alignment) {
            return Err(runtime::Error::Kernel(KernelError::InvalidArgument));
        }
        if replace {
            let start = address.ok_or(runtime::Error::Kernel(KernelError::InvalidArgument))?;
            let end = start
                .checked_add(length)
                .ok_or(runtime::Error::Kernel(KernelError::InvalidArgument))?;
            if !start.is_multiple_of(alignment) {
                return Err(runtime::Error::Kernel(KernelError::InvalidArgument));
            }
            if start < self.bounds.start || end > self.bounds.end {
                return Err(runtime::Error::Kernel(KernelError::BadAddress));
            }
            return Ok((start, Some(self.detach_range(start..end)?)));
        }
        if exact {
            let start = address.ok_or(runtime::Error::Kernel(KernelError::InvalidArgument))?;
            if !start.is_multiple_of(alignment) {
                return Err(runtime::Error::Kernel(KernelError::InvalidArgument));
            }
            let end = start
                .checked_add(length)
                .ok_or(runtime::Error::Kernel(KernelError::NoMemory))?;
            if start < self.bounds.start || end > self.bounds.end {
                return Err(runtime::Error::Kernel(KernelError::NoMemory));
            }
            if self.state.borrow().overlaps_any(&(start..end)) {
                return Err(runtime::Error::Kernel(KernelError::Busy));
            }
            return Ok((start, None));
        }
        let range = self
            .state
            .borrow()
            .find_gap(&self.bounds, length, alignment, address)
            .ok_or(runtime::Error::Kernel(KernelError::NoMemory))?;
        Ok((range.start, None))
    }

    pub fn map_anonymous(
        &self,
        address: Option<usize>,
        length: usize,
        permissions: Permissions,
        options: AnonymousOptions,
    ) -> Result<usize, runtime::Error> {
        self.with_target(
            address,
            length,
            PAGE_SIZE,
            options.exact,
            options.replace,
            |start| {
                self.install_anonymous_policy(
                    start..start + length,
                    (permissions, options.readable),
                    options.shared,
                    None,
                    !options.noreserve,
                    VmaAdvice::default(),
                )?;
                if options.lock.mode.active() {
                    self.lock_new_mapping(start..start + length, options.lock)?;
                }
                Ok(())
            },
        )
    }

    fn install_anonymous_policy(
        &self,
        range: Range<usize>,
        (permissions, readable): (Permissions, bool),
        shared: bool,
        origin: Option<Rc<Origin>>,
        eager: bool,
        advice: VmaAdvice,
    ) -> Result<(), runtime::Error> {
        let count = (range.len() / PAGE_SIZE) as u64;
        if !shared
            && eager
            && permissions != Permissions::NoAccess
            && range.len() <= EAGER_ANON_BYTES
        {
            let frames = Rc::new(self.native.task().allocate(count, FRAME_RIGHTS)?);
            self.tasks
                .map(&frames, 0, count, range.start, permissions)?;
            let mut state = self.state.borrow_mut();
            state.insert_vma(Vma {
                start: range.start,
                end: range.end,
                permissions,
                readable,
                kind: VmaKind::Anonymous,
                origin,
                file_offset: 0,
                file: None,
                huge: false,
                fault_growth: FaultGrowth::default(),
                advice,
                lock: Default::default(),
                shared_pages: None,
            });
            state.insert_span(Span {
                start: range.start,
                end: range.end,
                frames: SpanFrames::new(frames, 0, count),
                mapped_permissions: permissions,
                cow: false,
                huge: false,
            });
            return Ok(());
        }
        self.state.borrow_mut().insert_vma(Vma {
            start: range.start,
            end: range.end,
            permissions,
            readable,
            kind: if shared {
                VmaKind::new_shared()
            } else {
                VmaKind::Anonymous
            },
            origin,
            file_offset: 0,
            file: None,
            huge: false,
            fault_growth: FaultGrowth::default(),
            advice,
            lock: Default::default(),
            shared_pages: shared.then(Default::default),
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn install_file(
        &self,
        address: Option<usize>,
        exact: bool,
        replace: bool,
        length: usize,
        (permissions, readable): (Permissions, bool),
        file_offset: u64,
        origin: Option<Rc<Origin>>,
        view: files::View,
        lock: super::MappingLock,
    ) -> Result<usize, runtime::Error> {
        let kind = if view.file.shared && !view.file.writable {
            VmaKind::ReadOnlyFile
        } else {
            VmaKind::File
        };
        self.with_target(address, length, PAGE_SIZE, exact, replace, |start| {
            let active_len = view
                .size
                .saturating_sub(file_offset as usize)
                .min(length)
                .next_multiple_of(PAGE_SIZE);
            let mut state = self.state.borrow_mut();
            if active_len > 0 {
                state.insert_vma(Vma {
                    start,
                    end: start + active_len,
                    permissions,
                    readable,
                    kind,
                    origin: origin.clone(),
                    file_offset,
                    file: Some(view.clone()),
                    huge: false,
                    fault_growth: FaultGrowth::default(),
                    advice: Default::default(),
                    lock: Default::default(),
                    shared_pages: None,
                });
            }
            if active_len < length {
                state.insert_vma(Vma {
                    start: start + active_len,
                    end: start + length,
                    permissions,
                    readable,
                    kind: VmaKind::BeyondEof,
                    origin,
                    file_offset: file_offset + active_len as u64,
                    file: Some(view),
                    huge: false,
                    fault_growth: FaultGrowth::default(),
                    advice: Default::default(),
                    lock: Default::default(),
                    shared_pages: None,
                });
            }
            drop(state);
            if lock.mode.active() {
                self.lock_new_mapping(start..start + length, lock)?;
            }
            Ok(())
        })
    }

    pub(crate) fn install_huge(
        &self,
        blocks: &[HugeBlock],
        replace: bool,
        readable: bool,
    ) -> Result<(), runtime::Error> {
        let first = blocks
            .first()
            .ok_or(runtime::Error::Kernel(KernelError::InvalidArgument))?;
        let length = blocks
            .len()
            .checked_mul(HUGE_PAGE_SIZE)
            .ok_or(runtime::Error::Kernel(KernelError::NoMemory))?;
        self.with_target(
            Some(first.address),
            length,
            HUGE_PAGE_SIZE,
            true,
            replace,
            |_| {
                for block in blocks {
                    let effective = if block.kind == VmaKind::BeyondEof {
                        Permissions::NoAccess
                    } else {
                        block.permissions
                    };
                    self.tasks
                        .map_huge(&block.frames, 0, HUGE_FRAMES, block.address, effective)?;
                    let mut state = self.state.borrow_mut();
                    state.insert_vma(Vma {
                        start: block.address,
                        end: block.address + HUGE_PAGE_SIZE,
                        permissions: block.permissions,
                        readable,
                        kind: block.kind,
                        origin: None,
                        file_offset: 0,
                        file: None,
                        huge: true,
                        fault_growth: FaultGrowth::default(),
                        advice: Default::default(),
                        lock: Default::default(),
                        shared_pages: None,
                    });
                    state.insert_span(Span {
                        start: block.address,
                        end: block.address + HUGE_PAGE_SIZE,
                        frames: SpanFrames::new(Rc::clone(&block.frames), 0, HUGE_FRAMES),
                        mapped_permissions: effective,
                        cow: false,
                        huge: true,
                    });
                }
                Ok(())
            },
        )?;
        Ok(())
    }

    pub fn unmap(&self, range: Range<usize>) -> Result<(), runtime::Error> {
        if range.end > self.bounds.end {
            return Err(runtime::Error::Kernel(KernelError::InvalidArgument));
        }
        let range = range.start.max(self.bounds.start)..range.end.min(self.bounds.end);
        self.detach_range(range)?;
        Ok(())
    }

    pub fn protect(
        &self,
        range: Range<usize>,
        permissions: Permissions,
        readable: bool,
    ) -> Result<(), runtime::Error> {
        if range.start < self.bounds.start || range.end > self.bounds.end {
            return Err(runtime::Error::Kernel(KernelError::BadAddress));
        }
        let changes = self.plan_protect(&range, permissions)?;
        self.tasks.protect_batch(&changes)?;
        let mut state = self.state.borrow_mut();
        for (sub, _, next) in changes {
            state.split_span(sub.start);
            state.split_span(sub.end);
            for (_, span) in state.spans.range_mut(sub.start..sub.end) {
                span.mapped_permissions = next;
            }
        }
        let old = state.remove_vmas(range);
        for mut vma in old {
            vma.permissions = permissions;
            vma.readable = readable;
            vma.fault_growth = FaultGrowth::default();
            state.insert_vma(vma);
        }
        Ok(())
    }

    fn plan_protect(
        &self,
        range: &Range<usize>,
        permissions: Permissions,
    ) -> Result<Vec<(Range<usize>, Permissions, Permissions)>, runtime::Error> {
        let state = self.state.borrow();
        let mut changes = Vec::new();
        let mut cursor = range.start;
        while cursor < range.end {
            let vma = state
                .find_vma(cursor)
                .ok_or(runtime::Error::Kernel(KernelError::BadAddress))?;
            if (vma.kind == VmaKind::ReadOnlyFile
                || vma
                    .file
                    .as_ref()
                    .is_some_and(|view| view.file.shared && !view.file.writable))
                && permissions.writable()
            {
                return Err(runtime::Error::Kernel(KernelError::Denied));
            }
            let vma_end = vma.end.min(range.end);
            if vma.huge
                && (!cursor.is_multiple_of(HUGE_PAGE_SIZE)
                    || !vma_end.is_multiple_of(HUGE_PAGE_SIZE))
            {
                return Err(runtime::Error::Kernel(KernelError::InvalidArgument));
            }
            let first_span = state
                .spans
                .range(..=cursor)
                .next_back()
                .filter(|(_, span)| span.end > cursor)
                .map_or(cursor, |(&start, _)| start);
            for (_, span) in state.spans.range(first_span..vma_end) {
                let sub = span.start.max(cursor)..span.end.min(vma_end);
                if sub.is_empty() {
                    continue;
                }
                let next = if vma.kind == VmaKind::BeyondEof {
                    Permissions::NoAccess
                } else if span.cow {
                    strip_write(permissions)
                } else {
                    permissions
                };
                if next != span.mapped_permissions {
                    changes.push((sub, span.mapped_permissions, next));
                }
            }
            cursor = vma_end;
        }
        Ok(changes)
    }

    pub fn advise_mapping(
        &self,
        range: Range<usize>,
        change: super::MappingAdvice,
    ) -> Result<(), runtime::Error> {
        use super::MappingAdvice;
        let mut state = self.state.borrow_mut();
        let mut cursor = range.start;
        let mut changed = false;
        while cursor < range.end {
            let vma = state
                .find_vma(cursor)
                .ok_or(runtime::Error::Kernel(KernelError::BadAddress))?;
            let end = vma.end.min(range.end);
            let differs = vma.advice.with(change) != vma.advice;
            changed |= differs;
            if matches!(change, MappingAdvice::Wipe(true))
                && (vma.kind != VmaKind::Anonymous || vma.file.is_some() || vma.huge)
                || vma.huge
                    && differs
                    && (!cursor.is_multiple_of(HUGE_PAGE_SIZE)
                        || !end.is_multiple_of(HUGE_PAGE_SIZE))
            {
                return Err(runtime::Error::Kernel(KernelError::InvalidArgument));
            }
            cursor = end;
        }
        if !changed {
            return Ok(());
        }
        for boundary in [range.start, range.end] {
            if state
                .find_vma(boundary)
                .is_some_and(|vma| vma.advice.with(change) != vma.advice)
            {
                state.split_vma(boundary);
            }
        }
        for (_, vma) in state.vmas.range_mut(range.clone()) {
            vma.advice = vma.advice.with(change);
        }
        let boundaries: Vec<usize> = state
            .vmas
            .range(range.start..=range.end)
            .map(|(&start, _)| start)
            .collect();
        for boundary in boundaries {
            state.coalesce_around(boundary);
        }
        Ok(())
    }

    /// Warms mapped file windows without installing guest page-table entries.
    pub fn prefetch_mapping(&self, range: Range<usize>) -> Result<(), runtime::Error> {
        use super::space::FILE_FAULT_PAGES;

        let mut remaining = FILE_FAULT_PAGES * PAGE_SIZE;
        let mut cursor = range.start;
        let mut has_hole = false;
        while cursor < range.end {
            let mapping = {
                let state = self.state.borrow();
                state.find_vma(cursor).cloned().ok_or_else(|| {
                    state
                        .vmas
                        .range(cursor..range.end)
                        .next()
                        .map_or(range.end, |(&start, _)| start)
                })
            };
            let vma = match mapping {
                Ok(vma) => vma,
                Err(next) => {
                    has_hole = true;
                    cursor = next;
                    continue;
                }
            };
            let length = (vma.end.min(range.end) - cursor).min(remaining);
            if let Some(view) = vma.file.as_ref().filter(|_| !vma.huge && length != 0) {
                let source = &view.file.source;
                let offset = vma.file_offset as usize + (cursor - vma.start);
                let (size, _) = source.state().map_err(files::fs_error)?;
                let end = offset.saturating_add(length).min(size);
                let mut next = offset;
                while next < end {
                    let Ok(slice) = source.map_block(next, false) else {
                        // Readahead is best-effort. A later demand fault handles I/O errors.
                        break;
                    };
                    next = slice.base + slice.pages as usize * PAGE_SIZE;
                }
                remaining -= length;
            }
            cursor = vma.end;
        }
        if has_hole {
            return Err(runtime::Error::Kernel(KernelError::BadAddress));
        }
        Ok(())
    }

    pub fn discard(&self, range: Range<usize>) -> Result<(), runtime::Error> {
        if range.start < self.bounds.start || range.end > self.bounds.end {
            return Err(runtime::Error::Kernel(KernelError::BadAddress));
        }
        let discardable = {
            let state = self.state.borrow();
            let mut ranges = Vec::new();
            let mut cursor = range.start;
            while cursor < range.end {
                let vma = state
                    .find_vma(cursor)
                    .ok_or(runtime::Error::Kernel(KernelError::BadAddress))?;
                let end = vma.end.min(range.end);
                if vma.lock.active() {
                    return Err(runtime::Error::Kernel(KernelError::InvalidArgument));
                }
                if vma.huge {
                    return Err(runtime::Error::Kernel(KernelError::Unsupported));
                }
                if vma.kind == VmaKind::Anonymous || vma.file.is_some() {
                    ranges.push(cursor..end);
                } else if matches!(
                    vma.kind,
                    VmaKind::File | VmaKind::ReadOnlyFile | VmaKind::BeyondEof
                ) {
                    // ELF segments without a mapping source cannot be faulted back in.
                    return Err(runtime::Error::Kernel(KernelError::Unsupported));
                }
                cursor = end;
            }
            ranges
        };
        for sub in discardable {
            if sub.len() <= DISCARD_ZERO_BYTES && self.unique_writable(&sub) {
                self.native
                    .task()
                    .write_memory(sub.start, &DISCARD_ZERO.0[..sub.len()])?;
            } else {
                self.tasks.unmap_range(&self.state, sub.clone())?;
                self.state.borrow_mut().remove_spans(sub);
            }
        }
        Ok(())
    }

    fn unique_writable(&self, range: &Range<usize>) -> bool {
        let state = self.state.borrow();
        (range.start..range.end).step_by(PAGE_SIZE).all(|page| {
            let Some(vma) = state.find_vma(page) else {
                return false;
            };
            let Some(span) = state.find_span(page) else {
                return false;
            };
            vma.kind == VmaKind::Anonymous
                && vma.file.is_none()
                && vma.permissions.writable()
                && !span.cow
                && !span.huge
                && span.mapped_permissions.writable()
                && span.frames.is_unique((page - span.start) / PAGE_SIZE)
        })
    }

    pub fn msync(&self, range: Range<usize>, invalidate: bool) -> Result<(), runtime::Error> {
        if range.start < self.bounds.start || range.end > self.bounds.end {
            return Err(runtime::Error::Kernel(KernelError::BadAddress));
        }
        let sources = {
            let state = self.state.borrow();
            let mut sources = Vec::new();
            let mut cursor = range.start;
            while cursor < range.end {
                let vma = state
                    .find_vma(cursor)
                    .ok_or(runtime::Error::Kernel(KernelError::BadAddress))?;
                if invalidate && vma.lock.active() {
                    return Err(runtime::Error::Kernel(KernelError::Busy));
                }
                if let Some(view) = &vma.file
                    && view.file.shared
                    && view.file.writable
                    && !sources
                        .iter()
                        .any(|file: &Rc<files::File>| Rc::ptr_eq(file, &view.file))
                {
                    sources.push(Rc::clone(&view.file));
                }
                cursor = vma.end.min(range.end);
            }
            sources
        };
        for file in sources {
            file.source.sync().map_err(|_| runtime::Error::Protocol)?;
        }
        if invalidate {
            self.invalidate_file_spans(range)?;
        }
        Ok(())
    }

    fn invalidate_file_spans(&self, range: Range<usize>) -> Result<(), runtime::Error> {
        let ranges: Vec<_> = {
            let state = self.state.borrow();
            state
                .spans
                .values()
                .filter(|span| {
                    span.start < range.end
                        && span.end > range.start
                        && span.frames.is_external()
                        && !span.huge
                })
                .map(|span| span.start.max(range.start)..span.end.min(range.end))
                .collect()
        };
        for sub in ranges {
            self.tasks.unmap_range(&self.state, sub.clone())?;
            self.state.borrow_mut().remove_spans(sub);
        }
        Ok(())
    }

    /// Validates the source mapping and checks the budget for any locked extension.
    pub(crate) fn validate_remap(
        &self,
        old: &Range<usize>,
        extra: usize,
        lock_limit: usize,
    ) -> Result<Option<RemapExtension>, runtime::Error> {
        let state = self.state.borrow();
        if state.has_partial_huge(old, HUGE_PAGE_SIZE) {
            return Err(runtime::Error::Kernel(KernelError::BadAddress));
        }
        let mut cursor = old.start;
        let mut first = None;
        while cursor < old.end {
            let vma = state
                .find_vma(cursor)
                .ok_or(runtime::Error::Kernel(KernelError::BadAddress))?;
            if vma.huge {
                return Err(runtime::Error::Kernel(KernelError::BadAddress));
            }
            if extra > 0 {
                let file_like = matches!(
                    vma.kind,
                    VmaKind::File
                        | VmaKind::ReadOnlyFile
                        | VmaKind::BeyondEof
                        | VmaKind::SystemV { .. }
                );
                let extension = RemapExtension {
                    permissions: vma.permissions,
                    readable: vma.readable,
                    shared: matches!(vma.kind, VmaKind::Shared { .. }),
                    lock: vma.lock,
                };
                match first {
                    None if file_like => {
                        return Err(runtime::Error::Kernel(KernelError::NoMemory));
                    }
                    None => first = Some(extension),
                    Some(initial) if file_like || initial != extension => {
                        return Err(runtime::Error::Kernel(KernelError::BadAddress));
                    }
                    Some(_) => {}
                }
            }
            cursor = vma.end.min(old.end);
        }
        if first.is_some_and(|extension| extension.lock.active())
            && state.locked_bytes().saturating_add(extra) > lock_limit
        {
            return Err(runtime::Error::Kernel(KernelError::WouldBlock));
        }
        Ok(first)
    }

    pub fn try_expand(
        &self,
        end: usize,
        extra: usize,
        extension: RemapExtension,
    ) -> Result<bool, runtime::Error> {
        let Some(new_end) = end.checked_add(extra) else {
            return Ok(false);
        };
        if new_end > self.bounds.end || self.state.borrow().overlaps_any(&(end..new_end)) {
            return Ok(false);
        }
        let (origin, advice) = self
            .state
            .borrow()
            .find_vma(end - PAGE_SIZE)
            .map(|vma| (vma.origin.clone(), vma.advice))
            .unwrap_or_default();
        match self.install_anonymous_policy(
            end..new_end,
            (extension.permissions, extension.readable),
            extension.shared,
            origin,
            true,
            advice,
        ) {
            Ok(()) => {
                if let Err(error) = self.lock_remap_extension(end..new_end, extension) {
                    self.detach_range(end..new_end)?;
                    return Err(error);
                }
                Ok(true)
            }
            Err(runtime::Error::Kernel(
                KernelError::Busy | KernelError::InvalidArgument | KernelError::NoMemory,
            )) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn relocate_remap(
        &self,
        old: Range<usize>,
        new_length: usize,
        fixed_dest: Option<usize>,
        extension: Option<RemapExtension>,
    ) -> Result<usize, runtime::Error> {
        let (dest, saved) = match fixed_dest {
            Some(addr) => (addr, Some(self.detach_range(addr..addr + new_length)?)),
            None => {
                let gap = self
                    .state
                    .borrow()
                    .find_gap(&self.bounds, new_length, PAGE_SIZE, None)
                    .ok_or(runtime::Error::Kernel(KernelError::NoMemory))?;
                (gap.start, None)
            }
        };
        if let Err(error) = self.install_relocated(&old, dest, new_length, extension) {
            let _ = self.detach_range(dest..dest + new_length);
            if let Some(saved) = saved {
                let _ = self.restore_detached(saved);
            }
            return Err(error);
        }
        Ok(dest)
    }

    fn install_relocated(
        &self,
        old: &Range<usize>,
        dest: usize,
        new_length: usize,
        extension: Option<RemapExtension>,
    ) -> Result<(), runtime::Error> {
        let moved = old.len().min(new_length);
        let source = old.start..old.start + moved;
        let (vmas, spans) = self.snapshot_slice(&source, dest);
        let ext_origin = vmas.first().and_then(|vma| vma.origin.clone());
        let advice = vmas
            .last()
            .map_or_else(VmaAdvice::default, |vma| vma.advice);
        for span in spans {
            self.tasks.map(
                span.frames.handle(),
                span.frames.offset(),
                span.frames.count(),
                span.start,
                span.mapped_permissions,
            )?;
            self.state.borrow_mut().insert_span(span);
        }
        {
            let mut state = self.state.borrow_mut();
            for vma in vmas {
                state.insert_vma(vma);
            }
        }
        if new_length > moved {
            let extension =
                extension.ok_or(runtime::Error::Kernel(KernelError::InvalidArgument))?;
            let range = dest + moved..dest + new_length;
            self.install_anonymous_policy(
                range.clone(),
                (extension.permissions, extension.readable),
                extension.shared,
                ext_origin,
                true,
                advice,
            )?;
            self.lock_remap_extension(range, extension)?;
        }
        self.detach_range(old.clone())?;
        Ok(())
    }

    fn lock_remap_extension(
        &self,
        range: Range<usize>,
        extension: RemapExtension,
    ) -> Result<(), runtime::Error> {
        if extension.lock.active() {
            self.lock_new_mapping(
                range,
                super::MappingLock {
                    mode: extension.lock,
                    limit: usize::MAX,
                },
            )?;
        }
        Ok(())
    }

    fn snapshot_slice(&self, source: &Range<usize>, dest: usize) -> (Vec<Vma>, Vec<Span>) {
        let state = self.state.borrow();
        let mut vmas = Vec::new();
        let mut cursor = source.start;
        while cursor < source.end {
            let vma = state.find_vma(cursor).unwrap();
            let end = vma.end.min(source.end);
            let delta = cursor - vma.start;
            vmas.push(Vma {
                start: dest + (cursor - source.start),
                end: dest + (end - source.start),
                permissions: vma.permissions,
                readable: vma.readable,
                kind: vma.kind.shift(delta),
                origin: vma.origin.clone(),
                file_offset: if vma.has_file_offset() {
                    vma.file_offset + delta as u64
                } else {
                    0
                },
                file: vma.file.clone(),
                huge: vma.huge,
                fault_growth: FaultGrowth::default(),
                advice: vma.advice,
                lock: vma.lock,
                shared_pages: vma.shared_pages.clone(),
            });
            cursor = end;
        }
        let first_span = state
            .spans
            .range(..=source.start)
            .next_back()
            .filter(|(_, span)| span.end > source.start)
            .map_or(source.start, |(&start, _)| start);
        let mut spans = Vec::new();
        for (_, span) in state.spans.range(first_span..source.end) {
            let sub = span.start.max(source.start)..span.end.min(source.end);
            if !sub.is_empty() {
                let mut sliced = span.slice_clone(sub.clone());
                sliced.start = dest + (sub.start - source.start);
                sliced.end = dest + (sub.end - source.start);
                spans.push(sliced);
            }
        }
        (vmas, spans)
    }

    pub fn fork(&self, parent: &Handle<Task>) -> Result<Self, runtime::Error> {
        self.clone_space(parent, false)
    }

    /// Creates a `CLONE_VM` sibling task sharing this virtual address space.
    pub fn fork_shared(&self, parent: &Handle<Task>) -> Result<Self, runtime::Error> {
        self.clone_space(parent, true)
    }

    fn clone_space(&self, parent: &Handle<Task>, share: bool) -> Result<Self, runtime::Error> {
        let child_native = Rc::new(SupervisedTask::new_restricted(parent)?);
        let task_tag = next_address_space_id();
        if share {
            map_spans_into(&child_native, self.state.borrow().spans.values())?;
            self.tasks.add_peer(&child_native);
            return Ok(Self {
                id: self.id,
                task_tag,
                native: child_native,
                tasks: Rc::clone(&self.tasks),
                bounds: self.bounds.clone(),
                state: Rc::clone(&self.state),
                registry: Rc::clone(&self.registry),
                stack_origin: Rc::clone(&self.stack_origin),
                heap_origin: Rc::clone(&self.heap_origin),
                executable: self.executable.clone(),
            });
        }
        // Downgrade private parent spans to CoW read-only before cloning them into the child.
        self.mark_private_spans_cow()?;
        let child_tasks = SharedTasks::new(&child_native);
        let child_state = Rc::new(core::cell::RefCell::new(super::space::SpaceState::default()));
        {
            let parent_state = self.state.borrow();
            let mut dst = child_state.borrow_mut();
            dst.guards = parent_state.guards.clone();
            dst.heap = parent_state.heap.clone();
            dst.stack_limit = parent_state.stack_limit;
            dst.address_space_limit = parent_state.address_space_limit;
            dst.stack_top = parent_state.stack_top;
            dst.stack_payload = parent_state.stack_payload;
            dst.free_cursor.set(parent_state.free_cursor.get());
            dst.mapped_bytes = parent_state.mapped_bytes;
            let mut filter_spans = false;
            for (&start, vma) in &parent_state.vmas {
                filter_spans |= vma.advice.omit_on_fork || vma.advice.wipe_on_fork;
                if vma.advice.omit_on_fork {
                    dst.mapped_bytes -= vma.end - start;
                    dst.release_gap(start);
                    continue;
                }
                let mut vma = vma.clone();
                vma.fault_growth = FaultGrowth::default();
                vma.lock = super::LockMode::None;
                dst.vmas.insert(start, vma);
            }
            if filter_spans {
                for span in parent_state.spans.values() {
                    if dst
                        .find_vma(span.start)
                        .is_some_and(|vma| !vma.advice.wipe_on_fork)
                    {
                        dst.insert_span(span.clone());
                    }
                }
                map_spans_into(&child_native, dst.spans.values())?;
            } else {
                map_spans_into(&child_native, parent_state.spans.values())?;
                dst.spans = parent_state.spans.clone();
                dst.resident_bytes = parent_state.resident_bytes;
            }
        }
        self.registry.register(&child_tasks, &child_state);
        Ok(Self {
            id: task_tag,
            task_tag,
            native: child_native,
            tasks: child_tasks,
            bounds: self.bounds.clone(),
            state: child_state,
            registry: Rc::clone(&self.registry),
            stack_origin: Rc::clone(&self.stack_origin),
            heap_origin: Rc::clone(&self.heap_origin),
            executable: self.executable.clone(),
        })
    }

    fn mark_private_spans_cow(&self) -> Result<(), runtime::Error> {
        let mut to_protect: Vec<(Range<usize>, Permissions, Permissions)> = Vec::new();
        let mut to_cow_starts: Vec<usize> = Vec::new();
        {
            let mut state = self.state.borrow_mut();
            let boundaries: Vec<usize> = state.vmas.keys().copied().collect();
            for boundary in boundaries {
                state.split_span(boundary);
            }
            let ends: Vec<usize> = state.vmas.values().map(|vma| vma.end).collect();
            for end in ends {
                state.split_span(end);
            }
            for (&start, span) in &state.spans {
                let Some(vma) = state.find_vma(start) else {
                    continue;
                };
                if !vma.advice.omit_on_fork
                    && !vma.advice.wipe_on_fork
                    && vma.kind.is_private_cow(vma.file.as_ref())
                {
                    if !span.cow && span.mapped_permissions.writable() {
                        to_protect.push((
                            span.start..span.end,
                            span.mapped_permissions,
                            strip_write(span.mapped_permissions),
                        ));
                    } else {
                        to_cow_starts.push(start);
                    }
                }
            }
            for start in to_cow_starts {
                if let Some(span) = state.spans.get_mut(&start) {
                    span.cow = true;
                }
            }
        }
        self.tasks.protect_batch(&to_protect)?;
        for (range, _, ro) in to_protect {
            if let Some(span) = self.state.borrow_mut().spans.get_mut(&range.start) {
                span.mapped_permissions = ro;
                span.cow = true;
            }
        }
        Ok(())
    }
}

fn map_spans_into<'a>(
    task: &SupervisedTask,
    spans: impl Iterator<Item = &'a Span>,
) -> Result<(), runtime::Error> {
    use runtime::memory::{MAX_BATCH, MapMode, MapRequest};
    let mut requests = Vec::new();
    requests
        .try_reserve_exact(MAX_BATCH)
        .map_err(|_| runtime::Error::Kernel(KernelError::NoMemory))?;
    for span in spans {
        requests.push(MapRequest {
            allocation: span.frames.handle().borrow().raw(),
            frame_offset: span.frames.offset(),
            frame_count: span.frames.count(),
            address: span.start as u64,
            mode: MapMode {
                permissions: span.mapped_permissions,
                leaf_level: u8::from(span.huge),
            },
        });
        if requests.len() == MAX_BATCH {
            task.map_batch(&requests).map_err(|error| error.error)?;
            requests.clear();
        }
    }
    if !requests.is_empty() {
        task.map_batch(&requests).map_err(|error| error.error)?;
    }
    Ok(())
}
