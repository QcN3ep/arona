// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Anonymous and file demand paging with fault-around and copy-on-write resolution.

use alloc::rc::Rc;
use core::ops::Range;
use runtime::{
    Handle, KernelError, Memory, Rights,
    memory::{HUGE_PAGE_SIZE, Permissions, PermissionsExt},
};

use super::{
    AddressSpace, HUGE_FRAMES, files,
    frames::{FRAME_RIGHTS, Span, SpanFrames, strip_write},
    space::{FILE_FAULT_PAGES, SharedPages, VmaKind},
};
use crate::elf::PAGE_SIZE;
use crate::file::ReadAdvice;

const HUGE_RIGHTS: Rights = FRAME_RIGHTS
    .union(Rights::DUPLICATE)
    .union(Rights::TRANSFER);

enum FaultPlan {
    Demand {
        window: Range<usize>,
        page: usize,
        permissions: Permissions,
    },
    SharedDemand {
        page: usize,
        offset: usize,
        pages: SharedPages,
        permissions: Permissions,
    },
    FileDemand {
        window: Range<usize>,
        offset: usize,
        file: Rc<files::File>,
        permissions: Permissions,
    },
    Upgrade {
        range: Range<usize>,
        from: Permissions,
        to: Permissions,
    },
    CopyPage {
        page: usize,
        frames: Rc<Handle<Memory>>,
        frame_index: u64,
        mapped_permissions: Permissions,
        permissions: Permissions,
    },
    CopyHuge {
        block: usize,
        frames: Rc<Handle<Memory>>,
        source_offset: u64,
        mapped_permissions: Permissions,
        permissions: Permissions,
    },
}

impl AddressSpace {
    /// Resolves a demand-zero, file, or copy-on-write fault permitted by the VMA.
    pub fn resolve_fault(&self, address: usize, access: u64) -> Result<bool, runtime::Error> {
        if access > 2 || address < self.bounds.start || address >= self.bounds.end {
            return Ok(false);
        }
        let page = address & !(PAGE_SIZE - 1);
        if !self.contains(address) {
            self.grow_stack(page);
        }
        let Some(plan) = self.plan_fault(address, page, access) else {
            return Ok(false);
        };
        match plan {
            FaultPlan::Demand {
                window,
                page,
                permissions,
            } => self.materialize_demand(window, page, permissions),
            FaultPlan::SharedDemand {
                page,
                offset,
                pages,
                permissions,
            } => self.materialize_shared(page, offset, &pages, permissions),
            FaultPlan::FileDemand {
                window,
                offset,
                file,
                permissions,
            } => {
                self.materialize_file(window, offset, &file, page, permissions)?;
                if access == 1 && !file.shared {
                    self.resolve_fault(page, access)
                } else {
                    Ok(true)
                }
            }
            FaultPlan::Upgrade { range, from, to } => self.upgrade_cow(range, from, to),
            FaultPlan::CopyPage {
                page,
                frames,
                frame_index,
                mapped_permissions,
                permissions,
            } => self.copy_cow_page(page, &frames, frame_index, mapped_permissions, permissions),
            FaultPlan::CopyHuge {
                block,
                frames,
                source_offset,
                mapped_permissions,
                permissions,
            } => self.copy_cow_huge(
                block,
                &frames,
                source_offset,
                mapped_permissions,
                permissions,
            ),
        }
    }

    fn plan_fault(&self, address: usize, page: usize, access: u64) -> Option<FaultPlan> {
        let state = self.state.borrow();
        let vma = state.find_vma(address)?;
        if vma.kind == VmaKind::BeyondEof || (vma.permissions as u64 & (1 << access)) == 0 {
            return None;
        }
        if vma
            .origin
            .as_ref()
            .is_some_and(|origin| Rc::ptr_eq(origin, &self.stack_origin))
            && state.find_span(page).is_none()
            && page
                < state
                    .stack_top
                    .saturating_sub(state.stack_limit.saturating_add(state.stack_payload))
        {
            return None;
        }
        let vma_range = vma.start..vma.end;
        let permissions = vma.permissions;
        let kind = vma.kind;
        let huge = vma.huge;
        let fault_pages = vma.fault_growth.pages(page);
        if let Some(span) = state.find_span(page) {
            if access != 1 || !span.cow {
                return None;
            }
            if span.huge {
                let block = address & !(HUGE_PAGE_SIZE - 1);
                let rel = (block - span.start) / PAGE_SIZE;
                if (0..HUGE_FRAMES as usize).all(|idx| span.frames.is_unique(rel + idx)) {
                    return Some(FaultPlan::Upgrade {
                        range: block..block + HUGE_PAGE_SIZE,
                        from: span.mapped_permissions,
                        to: permissions,
                    });
                }
                return Some(FaultPlan::CopyHuge {
                    block,
                    frames: Rc::clone(span.frames.handle()),
                    source_offset: span.frames.offset() + rel as u64,
                    mapped_permissions: span.mapped_permissions,
                    permissions,
                });
            }
            let rel = (page - span.start) / PAGE_SIZE;
            if span.frames.is_unique(rel) {
                return Some(FaultPlan::Upgrade {
                    range: unique_run(span, vma_range, page),
                    from: span.mapped_permissions,
                    to: permissions,
                });
            }
            return Some(FaultPlan::CopyPage {
                page,
                frames: Rc::clone(span.frames.handle()),
                frame_index: span.frames.offset() + rel as u64,
                mapped_permissions: span.mapped_permissions,
                permissions,
            });
        }
        if huge {
            return None;
        }
        if let Some(view) = &vma.file {
            let window = fault_window(&state, vma_range, page, vma.advice.read);
            return Some(FaultPlan::FileDemand {
                offset: vma.file_offset as usize + (window.start - vma.start),
                window,
                file: Rc::clone(&view.file),
                permissions,
            });
        }
        if let VmaKind::Shared { offset, .. } = kind {
            return Some(FaultPlan::SharedDemand {
                page,
                offset: offset + (page - vma.start),
                pages: vma.shared_pages.clone()?,
                permissions,
            });
        }
        if kind != VmaKind::Anonymous {
            return None;
        }
        let window = if vma.fault_growth.is_backward(page) {
            let start = (page + PAGE_SIZE)
                .saturating_sub(fault_pages * PAGE_SIZE)
                .max(vma_range.start);
            let start = state
                .spans
                .range(..page)
                .next_back()
                .filter(|(_, span)| span.end > start)
                .map_or(start, |(_, span)| span.end);
            start..page + PAGE_SIZE
        } else {
            let end = page
                .saturating_add(fault_pages * PAGE_SIZE)
                .min(vma_range.end);
            let end = state
                .spans
                .range(page..end)
                .next()
                .map_or(end, |(&next, _)| next);
            page..end
        };
        Some(FaultPlan::Demand {
            window,
            page,
            permissions,
        })
    }

    fn materialize_shared(
        &self,
        page: usize,
        offset: usize,
        pages: &SharedPages,
        permissions: Permissions,
    ) -> Result<bool, runtime::Error> {
        let mut pages = pages.borrow_mut();
        let frames = match pages.get(&offset) {
            Some(frames) => Rc::clone(frames),
            None => {
                let frames = Rc::new(self.native.task().allocate(1, FRAME_RIGHTS)?);
                pages.insert(offset, Rc::clone(&frames));
                frames
            }
        };
        self.tasks.map(&frames, 0, 1, page, permissions)?;
        self.state.borrow_mut().insert_span(Span {
            start: page,
            end: page + PAGE_SIZE,
            frames: SpanFrames::new(frames, 0, 1),
            mapped_permissions: permissions,
            cow: false,
            huge: false,
        });
        Ok(true)
    }

    fn materialize_demand(
        &self,
        window: Range<usize>,
        page: usize,
        permissions: Permissions,
    ) -> Result<bool, runtime::Error> {
        let mapped = match self.map_demand_range(window.clone(), permissions) {
            Ok(()) => window,
            Err(runtime::Error::Kernel(KernelError::NoMemory)) if window.len() > PAGE_SIZE => {
                let single = page..page + PAGE_SIZE;
                self.map_demand_range(single.clone(), permissions)?;
                single
            }
            Err(error) => return Err(error),
        };
        if let Some(vma) = self.state.borrow_mut().find_vma_mut(page) {
            vma.fault_growth.committed(&mapped, page);
        }
        Ok(true)
    }

    fn materialize_file(
        &self,
        window: Range<usize>,
        offset: usize,
        file: &files::File,
        page: usize,
        permissions: Permissions,
    ) -> Result<(), runtime::Error> {
        let at = offset + (page - window.start);
        let slice = file
            .source
            .map_block(at, file.writable)
            .map_err(files::fs_error)?;
        let begin = offset.max(slice.base);
        let end = (offset + window.len()).min(slice.base + slice.pages as usize * PAGE_SIZE);
        let range = window.start + begin - offset..window.start + end - offset;
        let mapped = match self.map_file_slice(range.clone(), begin, &slice, file, permissions) {
            Ok(()) => range,
            Err(runtime::Error::Kernel(KernelError::NoMemory)) if range.len() > PAGE_SIZE => {
                self.map_file_slice(page..page + PAGE_SIZE, at, &slice, file, permissions)?;
                page..page + PAGE_SIZE
            }
            Err(error) => return Err(error),
        };
        if slice.pages == 1 {
            return Ok(());
        }
        for range in [window.start..mapped.start, mapped.end..window.end] {
            let mut start = range.start;
            while start < range.end {
                let at = offset + start - window.start;
                let Ok(slice) = file.source.map_block(at, file.writable) else {
                    break;
                };
                let end = range
                    .end
                    .min(start + slice.base + slice.pages as usize * PAGE_SIZE - at);
                if self
                    .map_file_slice(start..end, at, &slice, file, permissions)
                    .is_err()
                {
                    break;
                }
                start = end;
            }
        }
        Ok(())
    }

    fn map_file_slice(
        &self,
        range: Range<usize>,
        offset: usize,
        slice: &fs::FrameSlice,
        file: &files::File,
        permissions: Permissions,
    ) -> Result<(), runtime::Error> {
        let cow = !file.shared;
        let mapped_permissions = if cow {
            strip_write(permissions)
        } else {
            permissions
        };
        let first = slice.first + ((offset - slice.base) / PAGE_SIZE) as u64;
        let count = (range.len() / PAGE_SIZE) as u64;
        self.tasks
            .map(&slice.frames, first, count, range.start, mapped_permissions)?;
        self.state.borrow_mut().insert_span(Span {
            start: range.start,
            end: range.end,
            frames: SpanFrames::external(Rc::clone(&slice.frames), first, count),
            mapped_permissions,
            cow,
            huge: false,
        });
        Ok(())
    }

    fn map_demand_range(
        &self,
        range: Range<usize>,
        permissions: Permissions,
    ) -> Result<(), runtime::Error> {
        let count = (range.len() / PAGE_SIZE) as u64;
        let frames = self.native.task().allocate(count, FRAME_RIGHTS)?;
        self.tasks
            .map(&frames, 0, count, range.start, permissions)?;
        self.state.borrow_mut().insert_span(Span {
            start: range.start,
            end: range.end,
            frames: SpanFrames::new(Rc::new(frames), 0, count),
            mapped_permissions: permissions,
            cow: false,
            huge: false,
        });
        Ok(())
    }

    fn upgrade_cow(
        &self,
        range: Range<usize>,
        from: Permissions,
        to: Permissions,
    ) -> Result<bool, runtime::Error> {
        self.tasks.protect(range.clone(), from, to)?;
        let mut state = self.state.borrow_mut();
        state.split_span(range.start);
        state.split_span(range.end);
        if let Some(updated) = state.spans.get_mut(&range.start) {
            updated.mapped_permissions = to;
            updated.cow = false;
        }
        Ok(true)
    }

    fn copy_cow_page(
        &self,
        page: usize,
        source: &Handle<Memory>,
        frame_index: u64,
        mapped_permissions: Permissions,
        permissions: Permissions,
    ) -> Result<bool, runtime::Error> {
        let replacement =
            self.native
                .task()
                .clone_frames(source, frame_index, 1, FRAME_RIGHTS, 0)?;
        let replacement = Rc::new(replacement);
        self.tasks
            .unmap_range(&self.state, page..page + PAGE_SIZE)?;
        if let Err(error) = self.tasks.map(&replacement, 0, 1, page, permissions) {
            let _ = self
                .tasks
                .map(source, frame_index, 1, page, mapped_permissions);
            return Err(error);
        }
        let mut state = self.state.borrow_mut();
        state.remove_spans(page..page + PAGE_SIZE);
        state.insert_span(Span {
            start: page,
            end: page + PAGE_SIZE,
            frames: SpanFrames::new(replacement, 0, 1),
            mapped_permissions: permissions,
            cow: false,
            huge: false,
        });
        Ok(true)
    }

    fn copy_cow_huge(
        &self,
        block: usize,
        source: &Handle<Memory>,
        source_offset: u64,
        mapped_permissions: Permissions,
        permissions: Permissions,
    ) -> Result<bool, runtime::Error> {
        let range = block..block + HUGE_PAGE_SIZE;
        let replacement = copy_huge_frames(self.native.task(), source, source_offset)?;
        self.tasks.unmap_range(&self.state, range.clone())?;
        if let Err(error) = self
            .tasks
            .map_huge(&replacement, 0, HUGE_FRAMES, block, permissions)
        {
            let _ = self.tasks.map_huge(
                source,
                source_offset,
                HUGE_FRAMES,
                block,
                mapped_permissions,
            );
            return Err(error);
        }
        let mut state = self.state.borrow_mut();
        state.remove_spans(range.clone());
        state.insert_span(Span {
            start: range.start,
            end: range.end,
            frames: SpanFrames::new(replacement, 0, HUGE_FRAMES),
            mapped_permissions: permissions,
            cow: false,
            huge: true,
        });
        Ok(true)
    }

    /// Materializes lazy pages and breaks CoW across `[address .. address + length)`.
    pub(crate) fn ensure_range(
        &self,
        address: usize,
        length: usize,
        write: bool,
    ) -> Result<(), runtime::Error> {
        if length == 0 {
            return Ok(());
        }
        let end = address
            .checked_add(length)
            .ok_or(runtime::Error::Kernel(KernelError::BadAddress))?;
        if address < self.bounds.start || end > self.bounds.end {
            return Err(runtime::Error::Kernel(KernelError::BadAddress));
        }
        let access = u64::from(write);
        let mut cursor = address & !(PAGE_SIZE - 1);
        while cursor < end {
            let ready_end = {
                let state = self.state.borrow();
                state.find_span(cursor).and_then(|span| {
                    let ok = if write {
                        span.mapped_permissions.writable()
                    } else {
                        !matches!(
                            span.mapped_permissions,
                            Permissions::NoAccess | Permissions::ExecuteOnly
                        )
                    };
                    ok.then_some(span.end)
                })
            };
            if let Some(next) = ready_end {
                cursor = next;
                continue;
            }
            if !self.resolve_fault(cursor, access)? {
                return Err(runtime::Error::Kernel(KernelError::BadAddress));
            }
        }
        Ok(())
    }
}

fn fault_window(
    state: &super::space::SpaceState,
    vma: Range<usize>,
    page: usize,
    advice: ReadAdvice,
) -> Range<usize> {
    let chunk = FILE_FAULT_PAGES * PAGE_SIZE;
    let window = match advice {
        ReadAdvice::Random => return page..page + PAGE_SIZE,
        ReadAdvice::Sequential => page,
        ReadAdvice::Normal => page & !(chunk - 1),
    };
    let mut start = window.max(vma.start);
    let mut end = window.saturating_add(chunk).min(vma.end);
    if let Some((_, prev)) = state.spans.range(..=page).next_back()
        && prev.end > start
    {
        start = prev.end;
    }
    if let Some((&next_start, _)) = state.spans.range((page + PAGE_SIZE)..end).next() {
        end = next_start;
    }
    start..end
}

fn unique_run(span: &Span, vma: Range<usize>, page: usize) -> Range<usize> {
    let low = span.start.max(vma.start);
    let high = span.end.min(vma.end);
    let mut start = page;
    while start > low
        && span
            .frames
            .is_unique((start - PAGE_SIZE - span.start) / PAGE_SIZE)
    {
        start -= PAGE_SIZE;
    }
    let mut end = page + PAGE_SIZE;
    while end < high && span.frames.is_unique((end - span.start) / PAGE_SIZE) {
        end += PAGE_SIZE;
    }
    start..end
}

pub(super) fn copy_huge_frames(
    task: &Handle<runtime::Task>,
    source: &Handle<Memory>,
    source_offset: u64,
) -> Result<Rc<Handle<Memory>>, runtime::Error> {
    let frames = task.clone_frames(
        source,
        source_offset,
        HUGE_FRAMES,
        HUGE_RIGHTS,
        HUGE_PAGE_SIZE,
    )?;
    Ok(Rc::new(frames))
}
