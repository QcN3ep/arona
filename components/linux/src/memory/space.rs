// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Disjoint virtual memory area and materialized span maps.

use alloc::{collections::BTreeMap, rc::Rc, vec::Vec};
use core::{
    cell::{Cell, RefCell},
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};
use runtime::{Handle, Memory, memory::Permissions};

use super::{Origin, files, frames::Span};
use crate::file::ReadAdvice;

pub(super) const FILE_FAULT_PAGES: usize = 16;
const MAX_FAULT_PAGES: usize = 128;
const PREFERRED_MMAP_OFFSET: usize = 0x2000_0000;

static NEXT_SHARED_BACKING_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum VmaKind {
    Anonymous,
    Shared { id: u64, offset: usize },
    SystemV { id: usize, offset: usize },
    File,
    ReadOnlyFile,
    BeyondEof,
}

impl VmaKind {
    pub fn new_shared() -> Self {
        Self::Shared {
            id: NEXT_SHARED_BACKING_ID.fetch_add(1, Ordering::Relaxed),
            offset: 0,
        }
    }

    pub fn shift(self, bytes: usize) -> Self {
        match self {
            Self::Shared { id, offset } => Self::Shared {
                id,
                offset: offset + bytes,
            },
            Self::SystemV { id, offset } => Self::SystemV {
                id,
                offset: offset + bytes,
            },
            other => other,
        }
    }

    pub fn is_private_cow(self, file: Option<&files::View>) -> bool {
        file.is_none_or(|view| !view.file.shared)
            && !matches!(
                self,
                Self::Shared { .. } | Self::SystemV { .. } | Self::BeyondEof
            )
    }
}

/// Consecutive demand faults grow the forward or backward allocation window.
#[derive(Clone, Copy, Default)]
pub(super) struct FaultGrowth {
    next: Option<usize>,
    prev: Option<usize>,
    pages: usize,
}

impl FaultGrowth {
    pub fn is_backward(self, page: usize) -> bool {
        self.prev == Some(page)
    }

    pub fn pages(self, page: usize) -> usize {
        if self.next == Some(page) || self.prev == Some(page) {
            if self.pages == 0 {
                1
            } else {
                (self.pages * 8).min(MAX_FAULT_PAGES)
            }
        } else {
            1
        }
    }

    pub fn committed(&mut self, range: &Range<usize>, page: usize) {
        self.pages = self.pages(page);
        self.next = Some(range.end);
        self.prev = range.start.checked_sub(4096);
    }
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(super) struct VmaAdvice {
    pub read: ReadAdvice,
    pub omit_on_fork: bool,
    pub wipe_on_fork: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum MappingAdvice {
    Read(ReadAdvice),
    Omit(bool),
    Wipe(bool),
}

impl VmaAdvice {
    pub fn with(mut self, change: MappingAdvice) -> Self {
        match change {
            MappingAdvice::Read(pattern) => self.read = pattern,
            MappingAdvice::Omit(value) => self.omit_on_fork = value,
            MappingAdvice::Wipe(value) => self.wipe_on_fork = value,
        }
        self
    }
}

pub(super) type SharedPages = Rc<RefCell<BTreeMap<usize, Rc<Handle<Memory>>>>>;

#[derive(Clone)]
pub(super) struct Vma {
    pub start: usize,
    pub end: usize,
    pub permissions: Permissions,
    // Linux PROT_WRITE does not imply PROT_READ in the VMA metadata.
    pub readable: bool,
    pub kind: VmaKind,
    pub origin: Option<Rc<Origin>>,
    pub file_offset: u64,
    pub file: Option<files::View>,
    pub huge: bool,
    pub fault_growth: FaultGrowth,
    pub advice: VmaAdvice,
    pub lock: super::LockMode,
    pub shared_pages: Option<SharedPages>,
}

impl Vma {
    pub fn shared(&self) -> bool {
        self.file.as_ref().is_some_and(|view| view.file.shared)
            || matches!(self.kind, VmaKind::Shared { .. } | VmaKind::SystemV { .. })
    }

    pub fn has_file_offset(&self) -> bool {
        self.file.is_some() || matches!(self.origin.as_deref(), Some(Origin::File(_)))
    }
}

#[derive(Default)]
pub(crate) struct SpaceState {
    pub(super) vmas: BTreeMap<usize, Vma>,
    pub(super) spans: BTreeMap<usize, Span>,
    pub(super) guards: BTreeMap<usize, usize>,
    pub(super) pending: Vec<Range<usize>>,
    pub(super) heap: Range<usize>,
    pub(super) stack_limit: usize,
    pub(super) address_space_limit: Option<usize>,
    pub(super) stack_top: usize,
    pub(super) stack_payload: usize,
    pub(super) mapped_bytes: usize,
    pub(super) resident_bytes: usize,
    pub(super) future_lock: super::LockMode,
    pub(super) free_cursor: Cell<Option<usize>>,
}

impl SpaceState {
    pub(super) fn find_vma(&self, address: usize) -> Option<&Vma> {
        self.vmas
            .range(..=address)
            .next_back()
            .map(|(_, vma)| vma)
            .filter(|vma| address < vma.end)
    }

    pub(super) fn find_vma_mut(&mut self, address: usize) -> Option<&mut Vma> {
        self.vmas
            .range_mut(..=address)
            .next_back()
            .map(|(_, vma)| vma)
            .filter(|vma| address < vma.end)
    }

    pub(super) fn find_span(&self, address: usize) -> Option<&Span> {
        self.spans
            .range(..=address)
            .next_back()
            .map(|(_, span)| span)
            .filter(|span| address < span.end)
    }

    pub(super) fn overlaps_vmas(&self, range: &Range<usize>) -> bool {
        if range.is_empty() {
            return false;
        }
        if self
            .vmas
            .range(..range.end)
            .next_back()
            .is_some_and(|(_, vma)| vma.end > range.start)
        {
            return true;
        }
        false
    }

    pub(super) fn overlaps_guards_or_pending(&self, range: &Range<usize>) -> bool {
        if range.is_empty() {
            return false;
        }
        let guard_hit = self
            .guards
            .range(..range.end)
            .next_back()
            .is_some_and(|(_, end)| *end > range.start);
        guard_hit
            || self
                .pending
                .iter()
                .any(|entry| entry.start < range.end && entry.end > range.start)
    }

    pub(super) fn overlaps_any(&self, range: &Range<usize>) -> bool {
        self.overlaps_vmas(range) || self.overlaps_guards_or_pending(range)
    }

    pub(super) fn has_partial_huge(&self, range: &Range<usize>, huge_size: usize) -> bool {
        for (_, vma) in self.vmas.range(..range.end).rev() {
            if vma.end <= range.start {
                break;
            }
            if vma.huge {
                let start = range.start.max(vma.start);
                let end = range.end.min(vma.end);
                if !start.is_multiple_of(huge_size) || !end.is_multiple_of(huge_size) {
                    return true;
                }
            }
        }
        false
    }

    pub(super) fn find_gap(
        &self,
        bounds: &Range<usize>,
        length: usize,
        alignment: usize,
        hint: Option<usize>,
    ) -> Option<Range<usize>> {
        if length == 0 {
            return None;
        }
        if let Some(addr) = hint
            && addr >= bounds.start
            && addr.is_multiple_of(alignment)
            && let Some(end) = addr.checked_add(length)
            && end <= bounds.end
            && !self.overlaps_any(&(addr..end))
        {
            return Some(addr..end);
        }
        let preferred = self
            .heap
            .start
            .saturating_add(PREFERRED_MMAP_OFFSET)
            .max(PREFERRED_MMAP_OFFSET)
            .clamp(bounds.start, bounds.end);
        let cursor = self
            .free_cursor
            .get()
            .unwrap_or(preferred)
            .clamp(bounds.start, bounds.end);
        let range = self
            .first_gap_in(&(cursor..bounds.end), length, alignment)
            .or_else(|| self.first_gap_in(&(preferred..cursor.max(preferred)), length, alignment))
            .or_else(|| {
                self.first_gap_in(&(bounds.start..preferred.min(cursor)), length, alignment)
            })?;
        self.free_cursor.set(Some(range.end));
        Some(range)
    }

    pub(super) fn release_gap(&self, start: usize) {
        let preferred = self
            .heap
            .start
            .saturating_add(PREFERRED_MMAP_OFFSET)
            .max(PREFERRED_MMAP_OFFSET);
        // Ordinary heap shrinkage must retain the initial mmap window above the heap.
        if start < preferred {
            return;
        }
        if let Some(cursor) = self.free_cursor.get() {
            self.free_cursor.set(Some(cursor.min(start)));
        }
    }

    fn first_gap_in(
        &self,
        window: &Range<usize>,
        length: usize,
        alignment: usize,
    ) -> Option<Range<usize>> {
        let mut candidate = window.start.checked_next_multiple_of(alignment)?;
        if candidate.checked_add(length)? > window.end {
            return None;
        }
        let vma_start = self
            .vmas
            .range(..=candidate)
            .next_back()
            .map_or(candidate, |(&start, _)| start);
        let guard_start = self
            .guards
            .range(..=candidate)
            .next_back()
            .map_or(candidate, |(&start, _)| start);
        let mut vmas = self
            .vmas
            .range(vma_start..window.end)
            .map(|(&start, vma)| (start, vma.end))
            .peekable();
        let mut guards = self
            .guards
            .range(guard_start..window.end)
            .map(|(&start, &end)| (start, end))
            .peekable();
        let pending_start = self.pending.partition_point(|range| range.end <= candidate);
        let mut pending = self.pending[pending_start..]
            .iter()
            .map(|range| (range.start, range.end))
            .peekable();
        loop {
            let end = candidate.checked_add(length)?;
            if end > window.end {
                return None;
            }
            // Each sorted blocker stream is traversed once, including overlapping reservations.
            let next = [
                vmas.peek().copied(),
                guards.peek().copied(),
                pending.peek().copied(),
            ]
            .into_iter()
            .enumerate()
            .filter_map(|(idx, range)| range.map(|range| (idx, range)))
            .min_by_key(|(_, (start, _))| *start);
            let Some((idx, (start, blocker_end))) = next else {
                return Some(candidate..end);
            };
            if start >= end {
                return Some(candidate..end);
            }
            match idx {
                0 => {
                    vmas.next();
                }
                1 => {
                    guards.next();
                }
                _ => {
                    pending.next();
                }
            }
            if blocker_end > candidate {
                candidate = blocker_end.checked_next_multiple_of(alignment)?;
            }
        }
    }

    pub(super) fn split_vma(&mut self, address: usize) {
        let Some((&start, vma)) = self.vmas.range_mut(..address).next_back() else {
            return;
        };
        if address >= vma.end {
            return;
        }
        let delta = address - start;
        let has_offset = vma.has_file_offset();
        let right = Vma {
            start: address,
            end: vma.end,
            permissions: vma.permissions,
            readable: vma.readable,
            kind: vma.kind.shift(delta),
            origin: vma.origin.clone(),
            file_offset: if has_offset {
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
        };
        vma.end = address;
        vma.fault_growth = FaultGrowth::default();
        self.vmas.insert(address, right);
    }

    pub(super) fn coalesce_around(&mut self, boundary: usize) {
        let Some(right) = self.vmas.get(&boundary).cloned() else {
            return;
        };
        let Some((&left_start, left)) = self.vmas.range(..boundary).next_back() else {
            return;
        };
        if left.end != boundary || !can_merge(left, &right) {
            return;
        }
        self.vmas.remove(&boundary);
        let left = self.vmas.get_mut(&left_start).unwrap();
        left.end = right.end;
    }

    pub(super) fn insert_vma(&mut self, vma: Vma) {
        let start = vma.start;
        let end = vma.end;
        self.mapped_bytes += end - start;
        self.vmas.insert(start, vma);
        self.coalesce_around(start);
        self.coalesce_around(end);
    }

    pub(super) fn remove_vmas(&mut self, range: Range<usize>) -> Vec<Vma> {
        if range.is_empty() {
            return Vec::new();
        }
        self.release_gap(range.start);
        self.split_vma(range.start);
        self.split_vma(range.end);
        let keys: Vec<usize> = self
            .vmas
            .range(range.start..range.end)
            .map(|(&start, _)| start)
            .collect();
        let mut removed = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(vma) = self.vmas.remove(&key) {
                self.mapped_bytes -= vma.end - vma.start;
                removed.push(vma);
            }
        }
        removed
    }

    pub(super) fn split_span(&mut self, address: usize) {
        let Some((&start, span)) = self.spans.range_mut(..address).next_back() else {
            return;
        };
        if address <= start || address >= span.end {
            return;
        }
        let right = span.split_at(address);
        self.spans.insert(address, right);
    }

    pub(super) fn insert_span(&mut self, span: Span) {
        self.resident_bytes += span.end - span.start;
        self.spans.insert(span.start, span);
    }

    pub(super) fn remove_spans(&mut self, range: Range<usize>) -> Vec<Span> {
        if range.is_empty() {
            return Vec::new();
        }
        self.split_span(range.start);
        self.split_span(range.end);
        let keys: Vec<usize> = self
            .spans
            .range(range.start..range.end)
            .map(|(&start, _)| start)
            .collect();
        let mut removed = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(span) = self.spans.remove(&key) {
                self.resident_bytes -= span.end - span.start;
                removed.push(span);
            }
        }
        removed
    }

    /// Coalesced native virtual ranges currently materialized inside `range`.
    pub(super) fn native_ranges_in(&self, range: &Range<usize>) -> Vec<Range<usize>> {
        let mut out: Vec<Range<usize>> = Vec::new();
        if range.is_empty() {
            return out;
        }
        let first_key = self
            .spans
            .range(..=range.start)
            .next_back()
            .filter(|(_, span)| span.end > range.start)
            .map_or(range.start, |(&start, _)| start);
        for (_, span) in self.spans.range(first_key..range.end) {
            let start = span.start.max(range.start);
            let end = span.end.min(range.end);
            if start >= end {
                continue;
            }
            if let Some(last) = out.last_mut()
                && last.end == start
            {
                last.end = end;
            } else {
                out.push(start..end);
            }
        }
        out
    }
}

pub(super) fn same_origin(left: Option<&Rc<Origin>>, right: Option<&Rc<Origin>>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => Rc::ptr_eq(left, right),
        _ => false,
    }
}

fn same_file_view(left: Option<&files::View>, right: Option<&files::View>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            Rc::ptr_eq(&left.file, &right.file)
                && left.size == right.size
                && left.generation == right.generation
        }
        _ => false,
    }
}

fn can_merge(left: &Vma, right: &Vma) -> bool {
    if left.huge
        || right.huge
        || left.permissions != right.permissions
        || left.readable != right.readable
        || left.advice != right.advice
        || left.lock != right.lock
        || !same_origin(left.origin.as_ref(), right.origin.as_ref())
        || !same_file_view(left.file.as_ref(), right.file.as_ref())
    {
        return false;
    }
    let left_len = left.end - left.start;
    if left.kind.shift(left_len) != right.kind {
        return false;
    }
    if left.has_file_offset() {
        right.file_offset == left.file_offset + left_len as u64
    } else {
        left.file_offset == 0 && right.file_offset == 0
    }
}
