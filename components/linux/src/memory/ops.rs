// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Address space mapping, protection, remapping, and CoW fork operations.

use alloc::{rc::Rc, vec::Vec};
use core::ops::Range;
use runtime::{
    FrameAllocation, Handle, KernelError, Task, TrapPort,
    memory::{HUGE_PAGE_SIZE, Permissions, PermissionsExt},
    process::SupervisedTask,
};

use super::{
    AddressSpace, EAGER_ANON_BYTES, HUGE_FRAMES, HugeBlock, Origin, SharedTasks, files,
    frames::{FRAME_RIGHTS, Span, SpanFrames, strip_write},
    next_address_space_id,
    space::{MIN_FAULT_PAGES, Vma, VmaKind},
};
use crate::elf::PAGE_SIZE;

pub(crate) struct AnonymousOptions {
    pub exact: bool,
    pub replace: bool,
    pub shared: bool,
    pub noreserve: bool,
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
                    permissions,
                    options.shared,
                    None,
                    !options.noreserve,
                )
            },
        )
    }

    pub(super) fn install_anonymous(
        &self,
        range: Range<usize>,
        permissions: Permissions,
        shared: bool,
        origin: Option<Rc<Origin>>,
    ) -> Result<(), runtime::Error> {
        self.install_anonymous_policy(range, permissions, shared, origin, true)
    }

    fn install_anonymous_policy(
        &self,
        range: Range<usize>,
        permissions: Permissions,
        shared: bool,
        origin: Option<Rc<Origin>>,
        eager: bool,
    ) -> Result<(), runtime::Error> {
        let count = (range.len() / PAGE_SIZE) as u64;
        if shared
            || (eager && permissions != Permissions::NoAccess && range.len() <= EAGER_ANON_BYTES)
        {
            let frames = Rc::new(self.native.task().allocate(count, FRAME_RIGHTS)?);
            self.tasks
                .map(&frames, 0, count, range.start, permissions)?;
            let mut state = self.state.borrow_mut();
            state.insert_vma(Vma {
                start: range.start,
                end: range.end,
                permissions,
                kind: if shared {
                    VmaKind::new_shared()
                } else {
                    VmaKind::Anonymous
                },
                origin,
                file_offset: 0,
                file: None,
                huge: false,
                fault_pages: MIN_FAULT_PAGES,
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
            kind: VmaKind::Anonymous,
            origin,
            file_offset: 0,
            file: None,
            huge: false,
            fault_pages: MIN_FAULT_PAGES,
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn install_private_file(
        &self,
        address: Option<usize>,
        exact: bool,
        replace: bool,
        length: usize,
        permissions: Permissions,
        file_offset: u64,
        origin: Option<Rc<Origin>>,
        frames: Option<Handle<FrameAllocation>>,
        page_count: usize,
    ) -> Result<usize, runtime::Error> {
        self.with_target(address, length, PAGE_SIZE, exact, replace, |start| {
            let mapped_len = page_count * PAGE_SIZE;
            if let Some(frames) = frames
                && page_count > 0
            {
                let frames = Rc::new(frames);
                let count = page_count as u64;
                self.tasks.map(&frames, 0, count, start, permissions)?;
                let mut state = self.state.borrow_mut();
                state.insert_vma(Vma {
                    start,
                    end: start + mapped_len,
                    permissions,
                    kind: VmaKind::File,
                    origin: origin.clone(),
                    file_offset,
                    file: None,
                    huge: false,
                    fault_pages: MIN_FAULT_PAGES,
                });
                state.insert_span(Span {
                    start,
                    end: start + mapped_len,
                    frames: SpanFrames::new(frames, 0, count),
                    mapped_permissions: permissions,
                    cow: false,
                    huge: false,
                });
            }
            if mapped_len < length {
                self.state.borrow_mut().insert_vma(Vma {
                    start: start + mapped_len,
                    end: start + length,
                    permissions,
                    kind: VmaKind::BeyondEof,
                    origin,
                    file_offset: file_offset + mapped_len as u64,
                    file: None,
                    huge: false,
                    fault_pages: MIN_FAULT_PAGES,
                });
            }
            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn install_shared_file(
        &self,
        address: Option<usize>,
        exact: bool,
        replace: bool,
        length: usize,
        permissions: Permissions,
        file_offset: u64,
        origin: Option<Rc<Origin>>,
        view: files::View,
        pages: Vec<Handle<FrameAllocation>>,
    ) -> Result<usize, runtime::Error> {
        let kind = if view.file.writable {
            VmaKind::File
        } else {
            VmaKind::ReadOnlyFile
        };
        self.with_target(address, length, PAGE_SIZE, exact, replace, |start| {
            let mapped_len = pages.len() * PAGE_SIZE;
            for (index, frame) in pages.into_iter().enumerate() {
                let page_addr = start + index * PAGE_SIZE;
                let frame = Rc::new(frame);
                self.tasks.map(&frame, 0, 1, page_addr, permissions)?;
                self.state.borrow_mut().insert_span(Span {
                    start: page_addr,
                    end: page_addr + PAGE_SIZE,
                    frames: SpanFrames::new(frame, 0, 1),
                    mapped_permissions: permissions,
                    cow: false,
                    huge: false,
                });
            }
            let mut state = self.state.borrow_mut();
            if mapped_len > 0 {
                state.insert_vma(Vma {
                    start,
                    end: start + mapped_len,
                    permissions,
                    kind,
                    origin: origin.clone(),
                    file_offset,
                    file: Some(view.clone()),
                    huge: false,
                    fault_pages: MIN_FAULT_PAGES,
                });
            }
            if mapped_len < length {
                state.insert_vma(Vma {
                    start: start + mapped_len,
                    end: start + length,
                    permissions,
                    kind: VmaKind::BeyondEof,
                    origin,
                    file_offset: file_offset + mapped_len as u64,
                    file: Some(view),
                    huge: false,
                    fault_pages: MIN_FAULT_PAGES,
                });
            }
            Ok(())
        })
    }

    pub(crate) fn install_huge(
        &self,
        blocks: &[HugeBlock],
        replace: bool,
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
                        kind: block.kind,
                        origin: None,
                        file_offset: 0,
                        file: None,
                        huge: true,
                        fault_pages: MIN_FAULT_PAGES,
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

    pub fn discard(&self, range: Range<usize>) -> Result<(), runtime::Error> {
        if range.start < self.bounds.start || range.end > self.bounds.end {
            return Err(runtime::Error::Kernel(KernelError::BadAddress));
        }
        let anon_ranges = {
            let state = self.state.borrow();
            let mut anon = Vec::new();
            let mut cursor = range.start;
            while cursor < range.end {
                let vma = state
                    .find_vma(cursor)
                    .ok_or(runtime::Error::Kernel(KernelError::BadAddress))?;
                if vma.huge
                    || matches!(
                        vma.kind,
                        VmaKind::File | VmaKind::ReadOnlyFile | VmaKind::BeyondEof
                    )
                {
                    return Err(runtime::Error::Kernel(KernelError::Unsupported));
                }
                let end = vma.end.min(range.end);
                if vma.kind == VmaKind::Anonymous {
                    anon.push(cursor..end);
                }
                cursor = end;
            }
            anon
        };
        for sub in anon_ranges {
            self.tasks.unmap_range(&self.state, sub.clone())?;
            self.state.borrow_mut().remove_spans(sub);
        }
        Ok(())
    }

    pub fn msync(&self, range: Range<usize>) -> Result<(), runtime::Error> {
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
        Ok(())
    }

    /// Validates `old` for `mremap` and returns `(permissions, shared)` when growing.
    pub(crate) fn validate_remap(
        &self,
        old: &Range<usize>,
        grow: bool,
    ) -> Result<Option<(Permissions, bool)>, runtime::Error> {
        let state = self.state.borrow();
        if state.has_partial_huge(old, HUGE_PAGE_SIZE) {
            return Err(runtime::Error::Kernel(KernelError::BadAddress));
        }
        let mut cursor = old.start;
        let mut first: Option<(Permissions, bool)> = None;
        while cursor < old.end {
            let vma = state
                .find_vma(cursor)
                .ok_or(runtime::Error::Kernel(KernelError::BadAddress))?;
            if vma.huge {
                return Err(runtime::Error::Kernel(KernelError::BadAddress));
            }
            if grow {
                let file_like = matches!(
                    vma.kind,
                    VmaKind::File
                        | VmaKind::ReadOnlyFile
                        | VmaKind::BeyondEof
                        | VmaKind::SystemV { .. }
                );
                let shared = matches!(vma.kind, VmaKind::Shared { .. });
                match first {
                    None if file_like => {
                        return Err(runtime::Error::Kernel(KernelError::NoMemory));
                    }
                    None => first = Some((vma.permissions, shared)),
                    Some((perm, is_shared))
                        if file_like || vma.permissions != perm || shared != is_shared =>
                    {
                        return Err(runtime::Error::Kernel(KernelError::BadAddress));
                    }
                    Some(_) => {}
                }
            }
            cursor = vma.end.min(old.end);
        }
        Ok(first)
    }

    pub fn try_expand(
        &self,
        end: usize,
        extra: usize,
        permissions: Permissions,
        shared: bool,
    ) -> Result<bool, runtime::Error> {
        let Some(new_end) = end.checked_add(extra) else {
            return Ok(false);
        };
        if new_end > self.bounds.end || self.state.borrow().overlaps_any(&(end..new_end)) {
            return Ok(false);
        }
        let origin = self
            .state
            .borrow()
            .find_vma(end - PAGE_SIZE)
            .and_then(|vma| vma.origin.clone());
        match self.install_anonymous(end..new_end, permissions, shared, origin) {
            Ok(()) => Ok(true),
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
        extension: Option<(Permissions, bool)>,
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
        extension: Option<(Permissions, bool)>,
    ) -> Result<(), runtime::Error> {
        let moved = old.len().min(new_length);
        let source = old.start..old.start + moved;
        let (vmas, spans, ext_origin) = self.snapshot_slice(&source, dest);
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
            let (permissions, shared) =
                extension.ok_or(runtime::Error::Kernel(KernelError::InvalidArgument))?;
            self.install_anonymous(
                dest + moved..dest + new_length,
                permissions,
                shared,
                ext_origin,
            )?;
        }
        self.detach_range(old.clone())?;
        Ok(())
    }

    fn snapshot_slice(
        &self,
        source: &Range<usize>,
        dest: usize,
    ) -> (Vec<Vma>, Vec<Span>, Option<Rc<Origin>>) {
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
                kind: vma.kind.shift(delta),
                origin: vma.origin.clone(),
                file_offset: if vma.has_file_offset() {
                    vma.file_offset + delta as u64
                } else {
                    0
                },
                file: vma.file.clone(),
                huge: vma.huge,
                fault_pages: vma.fault_pages,
            });
            cursor = end;
        }
        let ext_origin = vmas.first().and_then(|vma| vma.origin.clone());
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
        (vmas, spans, ext_origin)
    }

    pub fn fork(
        &self,
        parent: &Handle<Task>,
        port: &Handle<TrapPort>,
    ) -> Result<Self, runtime::Error> {
        self.clone_space(parent, port, false)
    }

    /// Creates a `CLONE_VM` sibling task sharing this virtual address space.
    pub fn fork_shared(
        &self,
        parent: &Handle<Task>,
        port: &Handle<TrapPort>,
    ) -> Result<Self, runtime::Error> {
        self.clone_space(parent, port, true)
    }

    fn clone_space(
        &self,
        parent: &Handle<Task>,
        port: &Handle<TrapPort>,
        share: bool,
    ) -> Result<Self, runtime::Error> {
        let child_native = Rc::new(SupervisedTask::new(parent, port)?);
        if share {
            map_spans_into(&child_native, self.state.borrow().spans.values())?;
            self.tasks.add_peer(&child_native);
            return Ok(Self {
                id: self.id,
                native: child_native,
                tasks: Rc::clone(&self.tasks),
                bounds: self.bounds.clone(),
                state: Rc::clone(&self.state),
                registry: Rc::clone(&self.registry),
                stack_origin: Rc::clone(&self.stack_origin),
                heap_origin: Rc::clone(&self.heap_origin),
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
            dst.mapped_bytes = parent_state.mapped_bytes;
            dst.resident_bytes = parent_state.resident_bytes;
            for (&start, vma) in &parent_state.vmas {
                dst.vmas.insert(start, vma.clone());
            }
            map_spans_into(&child_native, parent_state.spans.values())?;
            dst.spans = parent_state.spans.clone();
        }
        self.registry.register(&child_tasks, &child_state);
        Ok(Self {
            id: next_address_space_id(),
            native: child_native,
            tasks: child_tasks,
            bounds: self.bounds.clone(),
            state: child_state,
            registry: Rc::clone(&self.registry),
            stack_origin: Rc::clone(&self.stack_origin),
            heap_origin: Rc::clone(&self.heap_origin),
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
                if vma.kind.is_private_cow(vma.file.as_ref()) {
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
