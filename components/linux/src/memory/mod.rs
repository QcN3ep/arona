// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Guest virtual memory areas, demand paging, copy-on-write, and ELF image caching.

pub(crate) mod cache;
mod fault;
pub(crate) mod files;
mod frames;
mod lock;
mod ops;
mod space;

use alloc::{
    rc::{Rc, Weak},
    vec::Vec,
};
use core::{
    cell::RefCell,
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};
use runtime::{
    Handle, KernelError, Memory, Rights, Task,
    memory::{HUGE_PAGE_SIZE, Permissions, PermissionsExt},
    process::SupervisedTask,
    thread::UserEntry,
};

pub(crate) use lock::{LockError, LockMode, MappingLock};
pub(crate) use ops::{AnonymousOptions, RemapExtension};
pub(crate) use space::{MappingAdvice, VmaKind};

use crate::{
    Error,
    elf::{ImageSet, PAGE_SIZE},
    protocol::Arguments,
};
use cache::{ExecutableCache, ImageKey, SegmentKey};
use frames::{FRAME_RIGHTS, Span, SpanFrames};
use space::{FaultGrowth, SpaceState, Vma, same_origin};

const HUGE_FRAMES: u64 = (HUGE_PAGE_SIZE / PAGE_SIZE) as u64;
const EAGER_ANON_BYTES: usize = 16 * PAGE_SIZE;

static NEXT_ADDRESS_SPACE_ID: AtomicU64 = AtomicU64::new(1);
static ATTACHED_TASK_TAG: AtomicU64 = AtomicU64::new(0);

pub(super) fn next_address_space_id() -> u64 {
    NEXT_ADDRESS_SPACE_ID.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn set_attached_task(tag: u64) {
    ATTACHED_TASK_TAG.store(tag, Ordering::Relaxed);
}

/// Active native Tasks sharing one [`SpaceState`] (`CLONE_VM` / `vfork`).
pub(crate) struct SharedTasks {
    peers: RefCell<Vec<Weak<SupervisedTask>>>,
}

impl SharedTasks {
    pub(super) fn new(primary: &Rc<SupervisedTask>) -> Rc<Self> {
        Rc::new(Self {
            peers: RefCell::new(alloc::vec![Rc::downgrade(primary)]),
        })
    }

    pub(super) fn add_peer(&self, peer: &Rc<SupervisedTask>) {
        let mut peers = self.peers.borrow_mut();
        peers.retain(|entry| entry.strong_count() != 0);
        peers.push(Rc::downgrade(peer));
    }

    pub(super) fn primary(&self) -> Option<Rc<SupervisedTask>> {
        self.peers.borrow().iter().find_map(Weak::upgrade)
    }

    fn live(&self) -> Vec<Rc<SupervisedTask>> {
        self.peers
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .collect()
    }

    pub(super) fn map(
        &self,
        frames: &Handle<Memory>,
        offset: u64,
        count: u64,
        address: usize,
        permissions: Permissions,
    ) -> Result<(), runtime::Error> {
        let live = self.live();
        for (idx, task) in live.iter().enumerate() {
            if let Err(error) = task.map(frames, offset, count, Some(address), permissions) {
                let end = address + count as usize * PAGE_SIZE;
                for prev in &live[..idx] {
                    let _ = prev.unmap(address..end);
                }
                return Err(error);
            }
        }
        Ok(())
    }

    pub(super) fn map_huge(
        &self,
        frames: &Handle<Memory>,
        offset: u64,
        count: u64,
        address: usize,
        permissions: Permissions,
    ) -> Result<(), runtime::Error> {
        let live = self.live();
        for (idx, task) in live.iter().enumerate() {
            if let Err(error) = task.map_huge(frames, offset, count, Some(address), permissions) {
                let end = address + count as usize * PAGE_SIZE;
                for prev in &live[..idx] {
                    let _ = prev.unmap(address..end);
                }
                return Err(error);
            }
        }
        Ok(())
    }

    pub(super) fn unmap_range(
        &self,
        state: &RefCell<SpaceState>,
        range: Range<usize>,
    ) -> Result<(), runtime::Error> {
        let (native_ranges, saved) = {
            let guard = state.borrow();
            let native_ranges = guard.native_ranges_in(&range);
            if native_ranges.is_empty() {
                return Ok(());
            }
            (native_ranges, snapshot_saved_spans(&guard, &range))
        };
        let live = self.live();
        for (task_idx, task) in live.iter().enumerate() {
            for (sub_idx, sub) in native_ranges.iter().enumerate() {
                if let Err(error) = task.unmap(sub.clone()) {
                    for prev_sub in &native_ranges[..sub_idx] {
                        remap_saved_in(task, &saved, prev_sub);
                    }
                    for prev_task in &live[..task_idx] {
                        remap_saved_in(prev_task, &saved, &range);
                    }
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    pub(super) fn protect(
        &self,
        range: Range<usize>,
        previous: Permissions,
        permissions: Permissions,
    ) -> Result<(), runtime::Error> {
        let live = self.live();
        for (idx, task) in live.iter().enumerate() {
            if let Err(error) = task.protect(range.clone(), permissions) {
                for prev in &live[..idx] {
                    let _ = prev.protect(range.clone(), previous);
                }
                return Err(error);
            }
        }
        Ok(())
    }
    pub(super) fn protect_batch(
        &self,
        changes: &[(Range<usize>, Permissions, Permissions)],
    ) -> Result<(), runtime::Error> {
        let live = self.live();
        for (index, task) in live.iter().enumerate() {
            if let Err(error) = protect_changes(task, changes, false) {
                let mut rollback_failed =
                    protect_changes(task, &changes[..error.completed], true).is_err();
                for previous in &live[..index] {
                    rollback_failed |= protect_changes(previous, changes, true).is_err();
                }
                return Err(if rollback_failed {
                    runtime::Error::Kernel(KernelError::InvalidState)
                } else {
                    error.error
                });
            }
        }
        Ok(())
    }
}

fn protect_changes(
    task: &SupervisedTask,
    changes: &[(Range<usize>, Permissions, Permissions)],
    restore: bool,
) -> Result<(), runtime::memory::BatchError> {
    use runtime::memory::{MAX_BATCH, ProtectRequest};
    let mut requests = [ProtectRequest {
        address: 0,
        length: 0,
        permissions: Permissions::NoAccess,
    }; MAX_BATCH];
    for (batch, chunk) in changes.chunks(MAX_BATCH).enumerate() {
        for (output, (range, previous, next)) in requests.iter_mut().zip(chunk) {
            *output = ProtectRequest {
                address: range.start as u64,
                length: range.len() as u64,
                permissions: if restore { *previous } else { *next },
            };
        }
        task.protect_batch(&requests[..chunk.len()])
            .map_err(|mut error| {
                error.completed += batch * MAX_BATCH;
                error
            })?;
    }
    Ok(())
}

struct SavedSpan {
    frames: Rc<Handle<Memory>>,
    offset: u64,
    count: u64,
    start: usize,
    end: usize,
    permissions: Permissions,
    huge: bool,
}

fn snapshot_saved_spans(state: &SpaceState, range: &Range<usize>) -> Vec<SavedSpan> {
    let first = state
        .spans
        .range(..=range.start)
        .next_back()
        .filter(|(_, span)| span.end > range.start)
        .map_or(range.start, |(&start, _)| start);
    let mut out = Vec::new();
    for (_, span) in state.spans.range(first..range.end) {
        let start = span.start.max(range.start);
        let end = span.end.min(range.end);
        if start < end {
            let rel = ((start - span.start) / PAGE_SIZE) as u64;
            out.push(SavedSpan {
                frames: Rc::clone(span.frames.handle()),
                offset: span.frames.offset() + rel,
                count: ((end - start) / PAGE_SIZE) as u64,
                start,
                end,
                permissions: span.mapped_permissions,
                huge: span.huge,
            });
        }
    }
    out
}

fn remap_saved_in(task: &SupervisedTask, saved: &[SavedSpan], window: &Range<usize>) {
    for entry in saved {
        if entry.start >= window.start && entry.end <= window.end {
            let _ = if entry.huge {
                task.map_huge(
                    &entry.frames,
                    entry.offset,
                    entry.count,
                    Some(entry.start),
                    entry.permissions,
                )
            } else {
                task.map(
                    &entry.frames,
                    entry.offset,
                    entry.count,
                    Some(entry.start),
                    entry.permissions,
                )
            };
        }
    }
}

pub(crate) struct AddressSpace {
    id: u64,
    pub(super) task_tag: u64,
    pub(super) native: Rc<SupervisedTask>,
    pub(super) tasks: Rc<SharedTasks>,
    pub(super) bounds: Range<usize>,
    pub(super) state: Rc<RefCell<SpaceState>>,
    pub(super) registry: Rc<files::Registry>,
    pub(super) stack_origin: Rc<Origin>,
    pub(super) heap_origin: Rc<Origin>,
    executable: Option<Rc<fs::client::FileConnection>>,
}

impl Drop for AddressSpace {
    fn drop(&mut self) {
        if ATTACHED_TASK_TAG.load(Ordering::Relaxed) == self.task_tag {
            ATTACHED_TASK_TAG.store(0, Ordering::Relaxed);
        }
    }
}

/// Owns a reserved virtual range until installation releases it.
pub(crate) struct Reservation {
    state: Rc<RefCell<SpaceState>>,
    range: Option<Range<usize>>,
}

impl Reservation {
    fn new(state: Rc<RefCell<SpaceState>>, range: Range<usize>) -> Self {
        let mut guard = state.borrow_mut();
        let index = guard
            .pending
            .partition_point(|entry| entry.start < range.start);
        guard.pending.insert(index, range.clone());
        drop(guard);
        Self {
            state,
            range: Some(range),
        }
    }

    pub fn range(&self) -> Option<Range<usize>> {
        self.range.clone()
    }

    pub fn release(&mut self) -> Result<(), runtime::Error> {
        if let Some(range) = self.range.take() {
            let mut state = self.state.borrow_mut();
            state.pending.retain(|entry| *entry != range);
            state.release_gap(range.start);
        }
        Ok(())
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

/// Source of a page range, rendered in `/proc/self/maps`.
#[derive(Clone)]
pub(crate) enum Origin {
    File(Rc<Vec<u8>>),
    Stack,
    Heap,
    Vdso,
    Vvar,
}

fn native_readable(permissions: Permissions) -> bool {
    !matches!(
        permissions,
        Permissions::NoAccess | Permissions::ExecuteOnly
    )
}

/// A contiguous mapped range with uniform permissions and origin.
pub(crate) struct Region {
    pub start: usize,
    pub end: usize,
    pub permissions: Permissions,
    pub readable: bool,
    pub shared: bool,
    pub huge: bool,
    pub origin: Option<Rc<Origin>>,
    pub file_offset: u64,
    has_file_offset: bool,
    pub resident: usize,
    pub locked: bool,
}

/// One fully materialized 2 MiB block of a huge mapping.
pub(crate) struct HugeBlock {
    pub address: usize,
    pub frames: Rc<Handle<Memory>>,
    pub permissions: Permissions,
    pub kind: VmaKind,
}

pub(crate) struct LoadContext<'a> {
    pub keys: (Option<ImageKey>, Option<ImageKey>),
    pub cache: &'a RefCell<ExecutableCache>,
    pub random: Option<&'a [u8; 16]>,
    pub stack: usize,
    pub address_space_limit: Option<usize>,
    pub registry: Rc<files::Registry>,
    pub vdso: Option<&'a crate::vdso::Vdso>,
}

type PendingSegmentCache = Vec<(ImageKey, SegmentKey, SpanFrames)>;

impl AddressSpace {
    pub fn retain_executable(&mut self, file: Rc<fs::client::FileConnection>) {
        self.executable = Some(file);
    }

    pub fn load(
        parent: &Handle<Task>,
        images: &ImageSet<'_>,
        arguments: &Arguments,
        ctx: LoadContext<'_>,
    ) -> Result<(Self, usize), Error> {
        let segments = collect_segments(images, arguments, ctx.keys)?;
        let native = Rc::new(SupervisedTask::new_restricted(parent)?);
        let bounds = native.task().address_range()?;
        let heap_start = validate_segments(
            &segments,
            &bounds,
            ctx.stack.min(crate::stack::INITIAL_ALLOWANCE),
            ctx.address_space_limit,
        )?;
        let tasks = SharedTasks::new(&native);
        let state = Rc::new(RefCell::new(SpaceState {
            heap: heap_start..heap_start,
            address_space_limit: ctx.address_space_limit,
            ..SpaceState::default()
        }));
        ctx.registry.register(&tasks, &state);
        let id = next_address_space_id();
        let space = Self {
            id,
            task_tag: id,
            native,
            tasks,
            bounds,
            state,
            registry: ctx.registry,
            stack_origin: Rc::new(Origin::Stack),
            heap_origin: Rc::new(Origin::Heap),
            executable: None,
        };
        let mut cached_segments = Vec::new();
        for (segment, path, image_key) in segments {
            space.load_segment(
                parent,
                segment,
                path,
                image_key,
                ctx.cache,
                &mut cached_segments,
            )?;
        }
        let stack = crate::stack::build(
            &space,
            &images.image,
            images.interpreter.as_ref().map_or(0, |image| image.base),
            arguments,
            ctx.random,
            ctx.stack,
            ctx.vdso,
        )?;
        if ctx
            .address_space_limit
            .is_some_and(|limit| space.mapped() > limit)
        {
            return Err(Error::NoMemory);
        }
        if !cached_segments.is_empty() {
            let mut cache = ctx.cache.borrow_mut();
            for (img_key, seg_key, frames) in cached_segments {
                cache.insert_segment(img_key, seg_key, frames);
            }
        }
        Ok((space, stack))
    }

    fn load_segment(
        &self,
        parent: &Handle<Task>,
        segment: &crate::elf::Segment<'_>,
        path: Rc<Vec<u8>>,
        image_key: Option<ImageKey>,
        cache: &RefCell<ExecutableCache>,
        cached_segments: &mut PendingSegmentCache,
    ) -> Result<(), Error> {
        let range = segment.pages();
        if range.start < self.bounds.start
            || range.end > self.bounds.end
            || self.state.borrow().overlaps_any(&range)
        {
            return Err(Error::InvalidExecutable);
        }
        let file_offset = (segment.offset - (segment.memory.start - range.start)) as u64;
        let origin = Some(Rc::new(Origin::File(path)));
        if !segment.permissions.writable() {
            return self.load_readonly_segment(
                parent,
                segment,
                range,
                file_offset,
                origin,
                image_key,
                cache,
                cached_segments,
            );
        }
        let data_end = (segment.memory.start + segment.data.len())
            .next_multiple_of(PAGE_SIZE)
            .max(range.start);
        let eager_end = if range.end - data_end <= EAGER_ANON_BYTES {
            range.end
        } else {
            data_end
        };
        if eager_end > range.start {
            let count = ((eager_end - range.start) / PAGE_SIZE) as u64;
            let mut frames = parent.allocate(count, FRAME_RIGHTS)?;
            if !segment.data.is_empty() {
                frames.write(segment.memory.start - range.start, segment.data)?;
            }
            self.map_frames(
                Rc::new(frames),
                0,
                count,
                range.start,
                segment.permissions,
                VmaKind::File,
                origin,
                file_offset,
            )?;
        }
        if eager_end < range.end {
            self.state.borrow_mut().insert_vma(Vma {
                start: eager_end,
                end: range.end,
                permissions: segment.permissions,
                readable: native_readable(segment.permissions),
                kind: VmaKind::Anonymous,
                origin: None,
                file_offset: 0,
                file: None,
                huge: false,
                fault_growth: FaultGrowth::default(),
                advice: Default::default(),
                lock: Default::default(),
                shared_pages: None,
            });
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn load_readonly_segment(
        &self,
        parent: &Handle<Task>,
        segment: &crate::elf::Segment<'_>,
        range: Range<usize>,
        file_offset: u64,
        origin: Option<Rc<Origin>>,
        image_key: Option<ImageKey>,
        cache: &RefCell<ExecutableCache>,
        cached_segments: &mut PendingSegmentCache,
    ) -> Result<(), Error> {
        let count = (range.len() / PAGE_SIZE) as u64;
        let data_end = (segment.memory.start + segment.data.len())
            .next_multiple_of(PAGE_SIZE)
            .max(range.start);
        let cacheable_key = image_key.filter(|_| range.end - data_end <= EAGER_ANON_BYTES);
        let seg_key = SegmentKey {
            start: range.start,
            end: range.end,
            file_offset: segment.offset,
            data_start: segment.memory.start,
            data_len: segment.data.len(),
            permissions: segment.permissions as u64,
        };
        let span_frames = if let Some(img_key) = cacheable_key
            && let Some(cached) = cache.borrow().get_segment(img_key, seg_key)
        {
            cached
        } else {
            let mut frames = parent.allocate(count, FRAME_RIGHTS)?;
            if !segment.data.is_empty() {
                frames.write(segment.memory.start - range.start, segment.data)?;
            }
            let created = SpanFrames::new(Rc::new(frames), 0, count);
            if let Some(img_key) = cacheable_key {
                cached_segments.push((img_key, seg_key, created.clone()));
            }
            created
        };
        self.tasks.map(
            span_frames.handle(),
            span_frames.offset(),
            count,
            range.start,
            segment.permissions,
        )?;
        let mut state = self.state.borrow_mut();
        state.insert_vma(Vma {
            start: range.start,
            end: range.end,
            permissions: segment.permissions,
            readable: native_readable(segment.permissions),
            kind: VmaKind::File,
            origin,
            file_offset,
            file: None,
            huge: false,
            fault_growth: FaultGrowth::default(),
            advice: Default::default(),
            lock: Default::default(),
            shared_pages: None,
        });
        state.insert_span(Span {
            start: range.start,
            end: range.end,
            frames: span_frames,
            mapped_permissions: segment.permissions,
            cow: cacheable_key.is_some(),
            huge: false,
        });
        Ok(())
    }

    pub fn registry(&self) -> Rc<files::Registry> {
        Rc::clone(&self.registry)
    }

    pub fn synchronize_files(&self) -> Result<(), runtime::Error> {
        self.registry.synchronize()
    }

    pub fn bounds(&self) -> Range<usize> {
        self.bounds.clone()
    }

    pub fn allocate(&self, count: u64, rights: Rights) -> Result<Handle<Memory>, runtime::Error> {
        self.native.task().allocate(count, rights)
    }

    pub fn allocate_contiguous(
        &self,
        count: u64,
        alignment: usize,
        rights: Rights,
    ) -> Result<Handle<Memory>, runtime::Error> {
        self.native
            .task()
            .allocate_contiguous(count, alignment, rights)
    }

    pub fn copy_frames(
        &self,
        source: &Handle<Memory>,
        length: usize,
    ) -> Result<Rc<Handle<Memory>>, runtime::Error> {
        files::copy(&self.native, source, length)
    }

    pub fn mapped(&self) -> usize {
        self.state.borrow().mapped_bytes
    }

    pub fn resident_bytes(&self) -> usize {
        self.state.borrow().resident_bytes
    }

    pub fn contains(&self, address: usize) -> bool {
        self.state.borrow().find_vma(address).is_some()
    }

    pub(crate) fn add_guard(&self, range: Range<usize>) -> Result<(), runtime::Error> {
        if range.start < self.bounds.start
            || range.end > self.bounds.end
            || self.state.borrow().overlaps_any(&range)
        {
            return Err(runtime::Error::Kernel(KernelError::Busy));
        }
        self.state
            .borrow_mut()
            .guards
            .insert(range.start, range.end);
        Ok(())
    }

    pub(crate) fn set_stack_limit(&self, limit: usize) {
        self.state.borrow_mut().stack_limit = limit;
    }

    pub(crate) fn set_address_space_limit(&self, limit: Option<usize>) {
        self.state.borrow_mut().address_space_limit = limit;
    }

    pub(crate) fn set_stack_top(&self, top: usize, payload: usize) {
        let mut state = self.state.borrow_mut();
        state.stack_top = top;
        state.stack_payload = payload;
    }

    pub(super) fn grow_stack(&self, page: usize) -> bool {
        let mut state = self.state.borrow_mut();
        let Some((&start, vma)) = state.vmas.range(page..).next() else {
            return false;
        };
        if start <= page
            || !vma
                .origin
                .as_ref()
                .is_some_and(|origin| Rc::ptr_eq(origin, &self.stack_origin))
        {
            return false;
        }
        if state.vmas.range(..start).any(|(_, vma)| {
            vma.origin
                .as_ref()
                .is_some_and(|origin| Rc::ptr_eq(origin, &self.stack_origin))
        }) {
            return false;
        }
        let minimum = state
            .stack_top
            .saturating_sub(state.stack_limit.saturating_add(state.stack_payload));
        if page < minimum || page < self.bounds.start + PAGE_SIZE {
            return false;
        }
        if state
            .address_space_limit
            .is_some_and(|limit| state.mapped_bytes.saturating_add(start - page) > limit)
        {
            return false;
        }
        let guard = page - PAGE_SIZE;
        // Replace only the guard immediately below this stack; other mappings keep their gaps.
        let old_guard = start - PAGE_SIZE;
        let removed = state.guards.remove(&old_guard);
        if state.overlaps_any(&(guard..start)) {
            if let Some(end) = removed {
                state.guards.insert(old_guard, end);
            }
            return false;
        }
        let mut vma = state.vmas.remove(&start).unwrap();
        state.mapped_bytes += start - page;
        vma.start = page;
        state.vmas.insert(page, vma);
        state.guards.insert(guard, page);
        state.free_cursor.set(None);
        true
    }

    pub(crate) fn map_stack(
        &self,
        full: Range<usize>,
        materialized_start: usize,
        frames: Handle<Memory>,
    ) -> Result<(), runtime::Error> {
        if full.start < self.bounds.start
            || full.end > self.bounds.end
            || self.state.borrow().overlaps_any(&full)
        {
            return Err(runtime::Error::Kernel(KernelError::Busy));
        }
        let count = ((full.end - materialized_start) / PAGE_SIZE) as u64;
        let frames = Rc::new(frames);
        self.tasks.map(
            &frames,
            0,
            count,
            materialized_start,
            Permissions::ReadWrite,
        )?;
        let mut state = self.state.borrow_mut();
        state.insert_vma(Vma {
            start: full.start,
            end: full.end,
            permissions: Permissions::ReadWrite,
            readable: true,
            kind: VmaKind::Anonymous,
            origin: Some(Rc::clone(&self.stack_origin)),
            file_offset: 0,
            file: None,
            huge: false,
            fault_growth: FaultGrowth::default(),
            advice: Default::default(),
            lock: Default::default(),
            shared_pages: None,
        });
        state.insert_span(Span {
            start: materialized_start,
            end: full.end,
            frames: SpanFrames::new(frames, 0, count),
            mapped_permissions: Permissions::ReadWrite,
            cow: false,
            huge: false,
        });
        Ok(())
    }

    pub fn task_tag(&self) -> u64 {
        self.task_tag
    }

    pub fn is_attached(&self) -> bool {
        ATTACHED_TASK_TAG.load(Ordering::Relaxed) == self.task_tag
    }

    pub fn create_restricted(
        &self,
        entry: UserEntry,
    ) -> Result<Handle<runtime::Restricted>, runtime::Error> {
        self.prepare_entry(entry)?;
        self.native
            .create_restricted(Rights::READ_SET_STATE | Rights::DUPLICATE)
    }

    pub fn bind_fast_page(
        &self,
        allocation: Option<&Handle<Memory>>,
    ) -> Result<(), runtime::Error> {
        self.native.bind_fast_page(allocation)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn bind_fast_window(
        &self,
        slot: u8,
        writable: bool,
        tag: u64,
        allocation: Option<&Handle<Memory>>,
        first_page: u64,
        byte_len: u64,
        base_offset: u64,
    ) -> Result<(), Error> {
        self.native
            .task()
            .bind_fast_window(
                slot,
                writable,
                tag,
                allocation,
                first_page,
                byte_len,
                base_offset,
            )
            .map_err(Into::into)
    }

    fn is_span_mapped(&self, address: usize, length: usize, write: bool) -> bool {
        if !self.is_attached() || length == 0 {
            return false;
        }
        let Some(end) = address.checked_add(length) else {
            return false;
        };
        let state = self.state.borrow();
        let mut cursor = address;
        while cursor < end {
            let Some(span) = state.find_span(cursor) else {
                return false;
            };
            let ok = if write {
                span.mapped_permissions.writable() && !span.cow
            } else {
                !matches!(
                    span.mapped_permissions,
                    Permissions::NoAccess | Permissions::ExecuteOnly
                )
            };
            if !ok {
                return false;
            }
            cursor = span.end.min(end);
        }
        true
    }

    fn prepare_entry(&self, entry: UserEntry) -> Result<(), runtime::Error> {
        let _ = self.resolve_fault(entry.pc as usize, 2)?;
        if let Some(sp) = (entry.stack_pointer as usize).checked_sub(1) {
            let _ = self.resolve_fault(sp, 1)?;
        }
        if entry.thread_pointer != 0 {
            let _ = self.resolve_fault(entry.thread_pointer as usize, 0)?;
        }
        Ok(())
    }

    pub fn read(&self, address: usize, output: &mut [u8]) -> Result<(), runtime::Error> {
        if output.is_empty() {
            return Ok(());
        }
        if self.is_span_mapped(address, output.len(), false)
            && runtime::restricted::read_attached_guest(address, output).is_ok()
        {
            return Ok(());
        }
        match self.native.task().read_memory(address, output) {
            Ok(()) => Ok(()),
            Err(runtime::Error::Kernel(KernelError::BadAddress)) => {
                self.ensure_range(address, output.len(), false)?;
                self.native.task().read_memory(address, output)
            }
            Err(error) => Err(error),
        }
    }

    /// Reads resident backing retained by Linux after native exit reclaimed the Task.
    pub fn cleanup_read(
        &self,
        mut address: usize,
        mut output: &mut [u8],
    ) -> Result<(), runtime::Error> {
        if self.native.task().state()?.0 == runtime::thread::Lifecycle::Live {
            return self.read(address, output);
        }
        let state = self.state.borrow();
        while !output.is_empty() {
            let span = state
                .find_span(address)
                .filter(|span| {
                    !matches!(
                        span.mapped_permissions,
                        Permissions::NoAccess | Permissions::ExecuteOnly
                    )
                })
                .ok_or(runtime::Error::Kernel(KernelError::BadAddress))?;
            let length = output.len().min(span.end - address);
            let offset = span.frames.offset() as usize * PAGE_SIZE + address - span.start;
            span.frames.handle().read(offset, &mut output[..length])?;
            output = &mut output[length..];
            address += length;
        }
        Ok(())
    }

    /// Changes a resident futex atomically after the native Task has completed exit.
    pub fn cleanup_compare_exchange(
        &self,
        address: usize,
        expected: u32,
        value: u32,
    ) -> Result<Option<u32>, runtime::Error> {
        if self.native.task().state()?.0 == runtime::thread::Lifecycle::Live {
            return self.compare_exchange(address, expected, value);
        }
        let (frames, page, offset) = {
            let state = self.state.borrow();
            let span = state
                .find_span(address)
                .filter(|span| span.mapped_permissions.writable() && !span.cow)
                .ok_or(runtime::Error::Kernel(KernelError::BadAddress))?;
            (
                Rc::clone(span.frames.handle()),
                span.frames.offset() + ((address - span.start) / PAGE_SIZE) as u64,
                address % PAGE_SIZE,
            )
        };
        let mapping = runtime::memory::MappedPages::map(&frames, page, 1, Permissions::ReadWrite)?;
        let previous = mapping.compare_exchange_u32(offset, expected, value)?;
        Ok((previous == expected).then_some(previous))
    }

    pub fn write(&self, address: usize, input: &[u8]) -> Result<(), runtime::Error> {
        if input.is_empty() {
            return Ok(());
        }
        if self.is_span_mapped(address, input.len(), true)
            && runtime::restricted::write_attached_guest(address, input).is_ok()
        {
            return Ok(());
        }
        match self.native.task().write_memory(address, input) {
            Ok(()) => Ok(()),
            Err(runtime::Error::Kernel(KernelError::BadAddress)) => {
                self.ensure_range(address, input.len(), true)?;
                self.native.task().write_memory(address, input)
            }
            Err(error) => Err(error),
        }
    }

    /// Copies a retained native mapping through the guest Task's checked memory interface.
    pub fn copy_mapping(
        &self,
        mapping: &runtime::memory::MappedPages,
        offset: usize,
        address: usize,
        length: usize,
        to_guest: bool,
    ) -> Result<(), runtime::Error> {
        if length == 0 {
            return Ok(());
        }
        let direct_copy = || {
            if self.is_span_mapped(address, length, to_guest) {
                if to_guest {
                    mapping.copy_to_attached_guest(offset, address, length)
                } else {
                    mapping.copy_from_attached_guest(offset, address, length)
                }
            } else {
                Err(runtime::Error::Kernel(KernelError::BadAddress))
            }
        };
        if direct_copy().is_ok() {
            return Ok(());
        }
        let copy = || {
            if to_guest {
                mapping.write_to_task(offset, self.native.task(), address, length)
            } else {
                mapping.read_from_task(offset, self.native.task(), address, length)
            }
        };
        match copy() {
            Err(runtime::Error::Kernel(KernelError::BadAddress)) => {
                self.ensure_range(address, length, to_guest)?;
                if direct_copy().is_ok() {
                    Ok(())
                } else {
                    copy()
                }
            }
            result => result,
        }
    }

    pub fn compare_exchange(
        &self,
        address: usize,
        expected: u32,
        new: u32,
    ) -> Result<Option<u32>, runtime::Error> {
        if address.is_multiple_of(4)
            && self.is_span_mapped(address, 4, true)
            && let Ok(result) =
                runtime::restricted::compare_exchange_attached_guest_u32(address, expected, new)
        {
            return Ok(result);
        }
        match self
            .native
            .task()
            .compare_exchange_memory(address, expected, new)
        {
            Ok(result) => Ok(result),
            Err(runtime::Error::Kernel(KernelError::BadAddress)) => {
                self.ensure_range(address, 4, true)?;
                self.native
                    .task()
                    .compare_exchange_memory(address, expected, new)
            }
            Err(error) => Err(error),
        }
    }

    pub fn record_file(
        &self,
        range: Range<usize>,
        view: files::View,
        offset: u64,
        origin: Option<Rc<Origin>>,
    ) {
        let mut state = self.state.borrow_mut();
        state.split_vma(range.start);
        state.split_vma(range.end);
        for (_, vma) in state.vmas.range_mut(range.start..range.end) {
            vma.file = Some(view.clone());
            vma.file_offset = offset + (vma.start - range.start) as u64;
            vma.origin = origin.clone();
        }
    }

    pub fn regions(&self) -> Result<Vec<Region>, runtime::Error> {
        let state = self.state.borrow();
        let mut regions: Vec<Region> = Vec::new();
        for vma in state.vmas.values() {
            let has_file_offset = vma.has_file_offset();
            let resident = state
                .spans
                .range(..vma.end)
                .rev()
                .take_while(|(_, span)| span.end > vma.start)
                .map(|(_, span)| span.end.min(vma.end) - span.start.max(vma.start))
                .sum::<usize>();
            if let Some(last) = regions.last_mut()
                && last.end == vma.start
                && last.permissions == vma.permissions
                && last.readable == vma.readable
                && last.shared == vma.shared()
                && last.huge == vma.huge
                && last.has_file_offset == has_file_offset
                && last.locked == vma.lock.active()
                && same_origin(last.origin.as_ref(), vma.origin.as_ref())
                && vma.file_offset
                    == if has_file_offset {
                        last.file_offset + (vma.start - last.start) as u64
                    } else {
                        0
                    }
            {
                last.end = vma.end;
                last.resident += resident;
                continue;
            }
            regions.push(Region {
                start: vma.start,
                end: vma.end,
                permissions: vma.permissions,
                readable: vma.readable,
                shared: vma.shared(),
                huge: vma.huge,
                origin: vma.origin.clone(),
                file_offset: vma.file_offset,
                has_file_offset,
                resident,
                locked: vma.lock.active(),
            });
        }
        Ok(regions)
    }

    pub(crate) fn reserve_huge(
        &self,
        length: usize,
        address: Option<usize>,
    ) -> Result<Reservation, runtime::Error> {
        let range = self
            .state
            .borrow()
            .find_gap(&self.bounds, length, HUGE_PAGE_SIZE, address)
            .ok_or(runtime::Error::Kernel(KernelError::NoMemory))?;
        Ok(Reservation::new(Rc::clone(&self.state), range))
    }

    pub(crate) fn find_free_range(
        &self,
        length: usize,
        alignment: usize,
    ) -> Result<usize, runtime::Error> {
        self.state
            .borrow()
            .find_gap(&self.bounds, length, alignment, None)
            .map(|range| range.start)
            .ok_or(runtime::Error::Kernel(KernelError::NoMemory))
    }

    // REFERENCE: https://man7.org/linux/man-pages/man2/brk.2.html
    pub fn brk(
        &self,
        address: usize,
        limit: Option<usize>,
        lock_limit: usize,
    ) -> Result<usize, runtime::Error> {
        let heap = self.state.borrow().heap.clone();
        if address < heap.start {
            return Ok(heap.end);
        }
        let Some(end) = address.checked_next_multiple_of(PAGE_SIZE) else {
            return Ok(heap.end);
        };
        let previous = heap.end.next_multiple_of(PAGE_SIZE);
        if let Some(limit) = limit
            && end > previous
            && self.mapped().saturating_add(end - previous) > limit
        {
            return Ok(heap.end);
        }
        let changed = match end.cmp(&previous) {
            core::cmp::Ordering::Less => self.unmap(end..previous).is_ok(),
            core::cmp::Ordering::Equal => true,
            core::cmp::Ordering::Greater => self.grow_heap(previous..end, lock_limit)?,
        };
        if changed {
            self.state.borrow_mut().heap.end = address;
            return Ok(address);
        }
        Ok(heap.end)
    }

    fn grow_heap(&self, range: Range<usize>, lock_limit: usize) -> Result<bool, runtime::Error> {
        if range.end > self.bounds.end || self.state.borrow().overlaps_any(&range) {
            return Ok(false);
        }
        self.state.borrow_mut().insert_vma(Vma {
            start: range.start,
            end: range.end,
            permissions: Permissions::ReadWrite,
            readable: true,
            kind: VmaKind::Anonymous,
            origin: Some(Rc::clone(&self.heap_origin)),
            file_offset: 0,
            file: None,
            huge: false,
            fault_growth: FaultGrowth::default(),
            advice: Default::default(),
            lock: Default::default(),
            shared_pages: None,
        });
        let mode = self.future_lock();
        if mode.active()
            && self
                .lock_new_mapping(
                    range.clone(),
                    MappingLock {
                        mode,
                        limit: lock_limit,
                    },
                )
                .is_err()
        {
            self.unmap(range)?;
            return Ok(false);
        }
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn map_frames(
        &self,
        frames: Rc<Handle<Memory>>,
        offset: u64,
        count: u64,
        address: usize,
        permissions: Permissions,
        kind: VmaKind,
        origin: Option<Rc<Origin>>,
        file_offset: u64,
    ) -> Result<(), runtime::Error> {
        let length = (count as usize)
            .checked_mul(PAGE_SIZE)
            .ok_or(runtime::Error::Kernel(KernelError::InvalidArgument))?;
        let end = address
            .checked_add(length)
            .ok_or(runtime::Error::Kernel(KernelError::InvalidArgument))?;
        if address < self.bounds.start || end > self.bounds.end {
            return Err(runtime::Error::Kernel(KernelError::BadAddress));
        }
        if self.state.borrow().overlaps_any(&(address..end)) {
            return Err(runtime::Error::Kernel(KernelError::Busy));
        }
        self.tasks
            .map(&frames, offset, count, address, permissions)?;
        let file_backed = matches!(origin.as_deref(), Some(Origin::File(_)));
        let mut state = self.state.borrow_mut();
        state.insert_vma(Vma {
            start: address,
            end,
            permissions,
            readable: native_readable(permissions),
            kind,
            origin,
            file_offset: if file_backed { file_offset } else { 0 },
            file: None,
            huge: false,
            fault_growth: FaultGrowth::default(),
            advice: Default::default(),
            lock: Default::default(),
            shared_pages: None,
        });
        state.insert_span(Span {
            start: address,
            end,
            frames: SpanFrames::new(frames, offset, count),
            mapped_permissions: permissions,
            cow: false,
            huge: false,
        });
        Ok(())
    }

    pub fn map_code(&self, bytes: &[u8]) -> Result<usize, runtime::Error> {
        let count = bytes.len().div_ceil(PAGE_SIZE) as u64;
        let length = count as usize * PAGE_SIZE;
        let mut frames = self.native.task().allocate(count, FRAME_RIGHTS)?;
        frames.write(0, bytes)?;
        let address = self.find_free_range(length, PAGE_SIZE)?;
        self.map_frames(
            Rc::new(frames),
            0,
            count,
            address,
            Permissions::ReadExecute,
            VmaKind::File,
            None,
            0,
        )?;
        Ok(address)
    }

    pub fn bus_fault(&self, address: usize, access: u64) -> bool {
        self.state.borrow().find_vma(address).is_some_and(|vma| {
            vma.kind == VmaKind::BeyondEof
                && access <= 2
                && (vma.permissions as u64 & (1 << access)) != 0
        })
    }

    pub fn unmap_system_v(&self, range: Range<usize>, id: usize) -> Result<(), runtime::Error> {
        let subranges: Vec<Range<usize>> = {
            let state = self.state.borrow();
            let first = state
                .vmas
                .range(..=range.start)
                .next_back()
                .filter(|(_, vma)| vma.end > range.start)
                .map_or(range.start, |(&start, _)| start);
            state
                .vmas
                .range(first..range.end)
                .filter(
                    |(_, vma)| matches!(vma.kind, VmaKind::SystemV { id: seg, .. } if seg == id),
                )
                .map(|(_, vma)| vma.start.max(range.start)..vma.end.min(range.end))
                .collect()
        };
        for sub in subranges {
            self.unmap(sub)?;
        }
        Ok(())
    }

    pub fn has_system_v(&self, range: Range<usize>, id: usize) -> bool {
        let state = self.state.borrow();
        let first = state
            .vmas
            .range(..=range.start)
            .next_back()
            .filter(|(_, vma)| vma.end > range.start)
            .map_or(range.start, |(&start, _)| start);
        state
            .vmas
            .range(first..range.end)
            .any(|(_, vma)| matches!(vma.kind, VmaKind::SystemV { id: seg, .. } if seg == id))
    }

    pub fn futex_key(
        &self,
        address: usize,
        private: bool,
    ) -> Result<(crate::process::futex::Key, u32), crate::syscall::abi::Errno> {
        use crate::syscall::abi::{EFAULT, EINVAL};
        if address & 3 != 0 {
            return Err(EINVAL);
        }
        let mut value = [0; 4];
        self.read(address, &mut value).map_err(|_| EFAULT)?;
        let word = u32::from_le_bytes(value);
        Ok((self.futex_identity(address, private)?, word))
    }

    pub fn futex_identity(
        &self,
        address: usize,
        private: bool,
    ) -> Result<crate::process::futex::Key, crate::syscall::abi::Errno> {
        use crate::{process::futex::Key, syscall::abi::EFAULT};
        if private {
            return Ok(Key::Private(self.id, address));
        }
        let state = self.state.borrow();
        let vma = state.find_vma(address).ok_or(EFAULT)?;
        let in_vma = address - vma.start;
        // REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/tree/kernel/futex/core.c
        // Private mappings always key by virtual address space identity so private
        // and non-private futex operations, including CLONE_CHILD_CLEARTID, match.
        let key = if let Some(view) = &vma.file
            && view.file.shared
        {
            Key::File(
                view.file.source.device,
                view.file.source.inode,
                vma.file_offset + in_vma as u64,
            )
        } else if let VmaKind::SystemV { id, offset } = vma.kind {
            Key::SystemV(id, offset + in_vma)
        } else if let VmaKind::Shared { id, offset } = vma.kind {
            Key::Shared(id, offset + in_vma)
        } else {
            Key::Private(self.id, address)
        };
        Ok(key)
    }

    pub fn prepare_clear_tid(&self, address: usize) -> Option<crate::process::futex::ClearTid> {
        if address == 0 || address & 3 != 0 {
            return None;
        }
        self.ensure_range(address, 4, true).ok()?;
        let (shared, _) = self.futex_key(address, false).ok()?;
        let private = crate::process::futex::Key::Private(self.id, address);
        let page = address & !(PAGE_SIZE - 1);
        let state = self.state.borrow();
        let span = state.find_span(page)?;
        let frame_index = span.frames.offset() as usize + (page - span.start) / PAGE_SIZE;
        Some(crate::process::futex::ClearTid {
            shared,
            private,
            frames: Rc::clone(span.frames.handle()),
            offset: frame_index * PAGE_SIZE + address % PAGE_SIZE,
        })
    }
}

type SegmentWithOrigin<'a> = (&'a crate::elf::Segment<'a>, Rc<Vec<u8>>, Option<ImageKey>);

fn validate_segments(
    segments: &[SegmentWithOrigin<'_>],
    bounds: &Range<usize>,
    stack: usize,
    limit: Option<usize>,
) -> Result<usize, Error> {
    let heap_start = segments
        .last()
        .ok_or(Error::InvalidExecutable)?
        .0
        .pages()
        .end;
    let mut total_bytes = 0usize;
    for (segment, _, _) in segments {
        let range = segment.pages();
        if range.start < bounds.start || range.end > bounds.end {
            return Err(Error::InvalidExecutable);
        }
        total_bytes = total_bytes.saturating_add(range.len());
    }
    if limit.is_some_and(|limit| total_bytes.saturating_add(stack) > limit) {
        return Err(Error::NoMemory);
    }
    Ok(heap_start)
}

fn collect_segments<'a>(
    images: &'a ImageSet<'a>,
    arguments: &Arguments,
    keys: (Option<ImageKey>, Option<ImageKey>),
) -> Result<Vec<SegmentWithOrigin<'a>>, Error> {
    let main_path = Rc::new(arguments.path.clone());
    let mut segments: Vec<SegmentWithOrigin<'a>> = images
        .image
        .segments
        .iter()
        .map(|segment| (segment, Rc::clone(&main_path), keys.0))
        .collect();
    if let Some(interpreter) = &images.interpreter {
        let path = images
            .image
            .interpreter
            .map(|raw| Rc::new(raw.to_vec()))
            .ok_or(Error::InvalidExecutable)?;
        segments.extend(
            interpreter
                .segments
                .iter()
                .map(|segment| (segment, Rc::clone(&path), keys.1)),
        );
    }
    segments.sort_unstable_by_key(|(segment, _, _)| segment.memory.start);
    for pair in segments.windows(2) {
        if pair[0].0.pages().end > pair[1].0.pages().start {
            return Err(Error::InvalidExecutable);
        }
    }
    Ok(segments)
}
