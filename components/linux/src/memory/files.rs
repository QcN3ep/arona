// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Mapped file identities and truncation updates across guest address spaces.

use alloc::{
    rc::{Rc, Weak},
    vec::Vec,
};
use core::cell::{Cell, RefCell};
use runtime::{
    Handle, Memory, Rights,
    memory::{HUGE_PAGE_SIZE, Permissions},
    process::SupervisedTask,
};

use super::{
    HUGE_FRAMES, LockMode, PAGE_SIZE, SharedTasks,
    frames::{FRAME_RIGHTS, Span, SpanFrames},
    space::{FaultGrowth, SpaceState, Vma, VmaKind},
};

pub(crate) struct File {
    pub source: Rc<fs::client::MappingSource>,
    pub shared: bool,
    pub writable: bool,
    pub _memfd_mapping: Option<crate::file::MemfdMapping>,
    pub _inotify_lifetime: Option<Rc<crate::file::inotify::Lifetime>>,
    pub observed: Cell<(usize, u64)>,
}

#[derive(Clone)]
pub(crate) struct View {
    pub file: Rc<File>,
    pub generation: u64,
    pub size: usize,
}

type SpaceEntry = (Weak<SharedTasks>, Weak<RefCell<SpaceState>>);

#[derive(Default)]
pub(crate) struct Registry {
    spaces: RefCell<Vec<SpaceEntry>>,
    files: RefCell<Vec<Weak<File>>>,
}

impl Registry {
    pub(super) fn register(&self, tasks: &Rc<SharedTasks>, state: &Rc<RefCell<SpaceState>>) {
        let mut spaces = self.spaces.borrow_mut();
        spaces.retain(|(_, state)| state.strong_count() != 0);
        spaces.push((Rc::downgrade(tasks), Rc::downgrade(state)));
    }

    pub fn track(&self, file: &Rc<File>) {
        let mut files = self.files.borrow_mut();
        files.retain(|entry| entry.strong_count() != 0);
        files.push(Rc::downgrade(file));
    }

    pub fn synchronize(&self) -> Result<(), runtime::Error> {
        if self.files.borrow().is_empty() {
            return Ok(());
        }
        let mut changes = Vec::new();
        for file in self.files.borrow().iter().filter_map(Weak::upgrade) {
            let state = file.source.state().map_err(fs_error)?;
            if state != file.observed.get() {
                changes.push((file, state));
            }
        }
        if changes.is_empty() {
            return Ok(());
        }
        let entries = self.spaces.borrow().clone();
        for (tasks, state) in entries {
            if let (Some(tasks), Some(state)) = (tasks.upgrade(), state.upgrade()) {
                synchronize_space(&tasks, &state)?;
            }
        }
        for (file, state) in changes {
            file.observed.set(state);
        }
        Ok(())
    }
}

fn synchronize_space(
    tasks: &SharedTasks,
    state: &RefCell<SpaceState>,
) -> Result<(), runtime::Error> {
    let candidates: Vec<Vma> = state
        .borrow()
        .vmas
        .values()
        .filter(|vma| vma.file.is_some())
        .cloned()
        .collect();
    for vma in candidates {
        let Some(view) = &vma.file else {
            continue;
        };
        let (size, generation) = view.file.source.state().map_err(fs_error)?;
        if size == view.size && generation == view.generation {
            continue;
        }
        synchronize_vma(tasks, state, &vma, view, size, generation)?;
    }
    Ok(())
}

fn synchronize_vma(
    tasks: &SharedTasks,
    state: &RefCell<SpaceState>,
    vma: &Vma,
    view: &View,
    size: usize,
    generation: u64,
) -> Result<(), runtime::Error> {
    let granule = if vma.huge { HUGE_PAGE_SIZE } else { PAGE_SIZE };
    let next_view = View {
        file: Rc::clone(&view.file),
        generation,
        size,
    };
    let active_kind = if view.file.shared && !view.file.writable {
        VmaKind::ReadOnlyFile
    } else {
        VmaKind::File
    };
    for address in (vma.start..vma.end).step_by(granule) {
        let range = address..address + granule;
        let file_offset = vma.file_offset + (address - vma.start) as u64;
        let kind = if file_offset as usize >= size {
            revoke_unit(tasks, state, &range, vma.huge)?;
            VmaKind::BeyondEof
        } else if vma.kind == VmaKind::BeyondEof
            || (view.file.shared && generation != view.generation)
        {
            let keep_resident = match vma.lock {
                LockMode::None => false,
                LockMode::Eager => vma.permissions != Permissions::NoAccess,
                LockMode::OnFault => state.borrow().find_span(address).is_some(),
            };
            if vma.huge || keep_resident {
                refresh_unit(
                    tasks,
                    state,
                    &range,
                    vma.permissions,
                    vma.huge,
                    &view.file,
                    file_offset as usize,
                )?;
            } else {
                revoke_unit(tasks, state, &range, false)?;
            }
            active_kind
        } else {
            vma.kind
        };
        let mut guard = state.borrow_mut();
        guard.remove_vmas(range.clone());
        guard.insert_vma(Vma {
            start: range.start,
            end: range.end,
            permissions: vma.permissions,
            readable: vma.readable,
            kind,
            origin: vma.origin.clone(),
            file_offset,
            file: Some(next_view.clone()),
            huge: vma.huge,
            fault_growth: FaultGrowth::default(),
            advice: vma.advice,
            lock: vma.lock,
            shared_pages: vma.shared_pages.clone(),
        });
    }
    Ok(())
}

fn revoke_unit(
    tasks: &SharedTasks,
    state: &RefCell<SpaceState>,
    range: &core::ops::Range<usize>,
    huge: bool,
) -> Result<(), runtime::Error> {
    if huge {
        let prev = state
            .borrow()
            .find_span(range.start)
            .map_or(Permissions::NoAccess, |span| span.mapped_permissions);
        tasks.protect(range.clone(), prev, Permissions::NoAccess)?;
        let mut guard = state.borrow_mut();
        guard.split_span(range.start);
        guard.split_span(range.end);
        if let Some(span) = guard.spans.get_mut(&range.start) {
            span.mapped_permissions = Permissions::NoAccess;
        }
    } else {
        tasks.unmap_range(state, range.clone())?;
        state.borrow_mut().remove_spans(range.clone());
    }
    Ok(())
}

fn refresh_unit(
    tasks: &SharedTasks,
    state: &RefCell<SpaceState>,
    range: &core::ops::Range<usize>,
    permissions: Permissions,
    huge: bool,
    file: &File,
    file_offset: usize,
) -> Result<(), runtime::Error> {
    let source = file
        .source
        .map(file_offset, file.writable)
        .map_err(fs_error)?;
    let Some(primary) = tasks.primary() else {
        return Ok(());
    };
    let first = if file.shared { source.first } else { 0 };
    let frames = if file.shared {
        source.frames
    } else {
        copy_at(
            &primary,
            &source.frames,
            source.first as usize * PAGE_SIZE,
            range.len(),
        )?
    };
    tasks.unmap_range(state, range.clone())?;
    let old_spans = state.borrow_mut().remove_spans(range.clone());
    let count = (range.len() / PAGE_SIZE) as u64;
    let mapped = if huge {
        tasks.map_huge(&frames, first, HUGE_FRAMES, range.start, permissions)
    } else {
        tasks.map(&frames, first, count, range.start, permissions)
    };
    if let Err(failure) = mapped {
        for old in old_spans {
            let restored = if old.huge {
                tasks.map_huge(
                    old.frames.handle(),
                    old.frames.offset(),
                    old.frames.count(),
                    old.start,
                    old.mapped_permissions,
                )
            } else {
                tasks.map(
                    old.frames.handle(),
                    old.frames.offset(),
                    old.frames.count(),
                    old.start,
                    old.mapped_permissions,
                )
            };
            if restored.is_ok() {
                state.borrow_mut().insert_span(old);
            }
        }
        return Err(failure);
    }
    state.borrow_mut().insert_span(Span {
        start: range.start,
        end: range.end,
        frames: if file.shared {
            SpanFrames::external(frames, first, count)
        } else {
            SpanFrames::new(frames, first, count)
        },
        mapped_permissions: permissions,
        cow: false,
        huge,
    });
    Ok(())
}

pub(crate) fn copy(
    native: &SupervisedTask,
    source: &Handle<Memory>,
    length: usize,
) -> Result<Rc<Handle<Memory>>, runtime::Error> {
    copy_at(native, source, 0, length)
}

fn copy_at(
    native: &SupervisedTask,
    source: &Handle<Memory>,
    first: usize,
    length: usize,
) -> Result<Rc<Handle<Memory>>, runtime::Error> {
    let frames = if length == HUGE_PAGE_SIZE {
        let rights = FRAME_RIGHTS
            .union(Rights::DUPLICATE)
            .union(Rights::TRANSFER);
        native.clone_frames(
            source,
            (first / PAGE_SIZE) as u64,
            (length / PAGE_SIZE) as u64,
            rights,
            HUGE_PAGE_SIZE,
        )?
    } else {
        native.clone_frames(
            source,
            (first / PAGE_SIZE) as u64,
            (length / PAGE_SIZE) as u64,
            FRAME_RIGHTS,
            0,
        )?
    };
    Ok(Rc::new(frames))
}

pub(super) fn fs_error(error: fs::Error) -> runtime::Error {
    match error {
        fs::Error::Runtime(error) => error,
        fs::Error::NoSpace => runtime::Error::Kernel(runtime::KernelError::NoMemory),
        _ => runtime::Error::Protocol,
    }
}
