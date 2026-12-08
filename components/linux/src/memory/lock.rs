// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Lock accounting and eager population of guest mappings.

use alloc::vec::Vec;
use core::ops::Range;
use runtime::memory::Permissions;

use super::{AddressSpace, VmaKind, space::SpaceState};
use crate::elf::PAGE_SIZE;

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(crate) enum LockMode {
    #[default]
    None,
    Eager,
    OnFault,
}

impl LockMode {
    pub fn active(self) -> bool {
        self != Self::None
    }
}

pub(crate) enum LockError {
    Unmapped,
    Limit,
    Populate(runtime::Error),
}

pub(crate) struct MappingLock {
    pub mode: LockMode,
    pub limit: usize,
}

impl AddressSpace {
    pub fn locked_bytes(&self) -> usize {
        self.state.borrow().locked_bytes()
    }

    pub fn future_lock(&self) -> LockMode {
        self.state.borrow().future_lock
    }

    pub(super) fn lock_new_mapping(
        &self,
        range: Range<usize>,
        lock: MappingLock,
    ) -> Result<(), runtime::Error> {
        match self.lock_range(range, lock.mode, lock.limit) {
            Ok(()) => Ok(()),
            Err(LockError::Limit) => Err(runtime::Error::Kernel(runtime::KernelError::WouldBlock)),
            Err(LockError::Populate(error)) => Err(error),
            Err(LockError::Unmapped) => {
                Err(runtime::Error::Kernel(runtime::KernelError::BadAddress))
            }
        }
    }

    pub fn lock_range(
        &self,
        range: Range<usize>,
        mode: LockMode,
        limit: usize,
    ) -> Result<(), LockError> {
        if range.is_empty() {
            return Ok(());
        }
        let (ranges, added) = {
            let state = self.state.borrow();
            let mut ranges = Vec::new();
            let mut added = 0;
            let mut start = range.start;
            while start < range.end {
                let vma = state.find_vma(start).ok_or(LockError::Unmapped)?;
                let end = vma.end.min(range.end);
                if !vma.huge {
                    ranges.push(start..end);
                    if !vma.lock.active() {
                        added += end - start;
                    }
                }
                start = end;
            }
            (ranges, added)
        };
        if mode.active() && self.locked_bytes().saturating_add(added) > limit {
            return Err(LockError::Limit);
        }
        if mode == LockMode::Eager {
            {
                let mut state = self.state.borrow_mut();
                state.split_vma(range.start);
                state.split_vma(range.end);
            }
            for portion in &ranges {
                if let Err(error) = self.populate_locked(portion) {
                    self.state.borrow_mut().coalesce_locks(range);
                    return Err(LockError::Populate(error));
                }
            }
        }
        let mut state = self.state.borrow_mut();
        for range in ranges {
            state.change_lock(range, mode);
        }
        Ok(())
    }

    pub fn lock_all(
        &self,
        current: bool,
        future: bool,
        mode: LockMode,
        limit: usize,
    ) -> Result<(), LockError> {
        if current && mode.active() && self.mapped() > limit {
            return Err(LockError::Limit);
        }
        let ranges = if current && mode == LockMode::Eager {
            self.state
                .borrow()
                .vmas
                .values()
                .filter(|vma| !vma.huge)
                .map(|vma| vma.start..vma.end)
                .collect()
        } else {
            Vec::new()
        };
        // Linux makes best effort to populate current mappings after mlockall
        // applies the flags, including mappings whose backing is temporarily unavailable.
        for range in &ranges {
            let _ = self.populate_locked(range);
        }
        let mut state = self.state.borrow_mut();
        state.future_lock = if future { mode } else { LockMode::None };
        if current {
            for vma in state.vmas.values_mut().filter(|vma| !vma.huge) {
                vma.lock = mode;
            }
            state.coalesce_locks(self.bounds.clone());
        }
        Ok(())
    }

    pub fn residency(&self, range: Range<usize>) -> Result<Vec<u8>, LockError> {
        let state = self.state.borrow();
        let mut cursor = range.start;
        while cursor < range.end {
            cursor = state.find_vma(cursor).ok_or(LockError::Unmapped)?.end;
        }
        let mut pages = Vec::new();
        pages
            .try_reserve_exact(range.len() / PAGE_SIZE)
            .map_err(|_| LockError::Limit)?;
        for address in range.step_by(PAGE_SIZE) {
            let vma = state.find_vma(address).ok_or(LockError::Unmapped)?;
            let cached_shared = if let (VmaKind::Shared { offset, .. }, Some(backing)) =
                (vma.kind, &vma.shared_pages)
            {
                backing
                    .borrow()
                    .contains_key(&(offset + address - vma.start))
            } else {
                false
            };
            pages.push(u8::from(
                state.find_span(address).is_some() || cached_shared,
            ));
        }
        Ok(pages)
    }

    fn populate_locked(&self, range: &Range<usize>) -> Result<(), runtime::Error> {
        let mut address = range.start;
        while address < range.end {
            let (access, next) = {
                let state = self.state.borrow();
                let vma = state
                    .find_vma(address)
                    .ok_or(runtime::Error::Kernel(runtime::KernelError::BadAddress))?;
                if vma.permissions == Permissions::NoAccess || vma.kind == VmaKind::BeyondEof {
                    address = vma.end;
                    continue;
                }
                if let Some(span) = state.find_span(address) {
                    address = span.end;
                    continue;
                }
                let permissions = vma.permissions as usize;
                (permissions.trailing_zeros() as u64, address + PAGE_SIZE)
            };
            if !self.resolve_fault(address, access)? {
                return Err(runtime::Error::Kernel(runtime::KernelError::BadAddress));
            }
            address = next;
        }
        Ok(())
    }
}

impl SpaceState {
    pub(super) fn locked_bytes(&self) -> usize {
        self.vmas
            .values()
            .filter(|vma| vma.lock.active())
            .map(|vma| vma.end - vma.start)
            .sum()
    }

    fn change_lock(&mut self, range: Range<usize>, mode: LockMode) {
        self.split_vma(range.start);
        self.split_vma(range.end);
        for (_, vma) in self.vmas.range_mut(range.clone()) {
            vma.lock = mode;
        }
        self.coalesce_locks(range);
    }

    fn coalesce_locks(&mut self, range: Range<usize>) {
        let starts: Vec<_> = self
            .vmas
            .range(range.start..=range.end)
            .map(|(&start, _)| start)
            .collect();
        for start in starts {
            self.coalesce_around(start);
        }
    }
}
