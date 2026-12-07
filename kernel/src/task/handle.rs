// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use core::{mem, ptr};

use super::{Object, ObjectReference, ObjectType, Task, TaskError, TaskState};
pub use abi::{Handle, Rights};
use alloc::vec::Vec;
use arrayvec::ArrayVec;
use spin::Mutex;

use crate::{
    hardware::cpu::InterruptGuard,
    ipc::{MESSAGE_HANDLES, Message, Reply, ReplyReference},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HandleError {
    BadHandle,
    WrongType,
    Denied,
    InvalidArgument,
    NoMemory,
}

/// # Safety
///
/// Operations and drop must retain the kernel mappings required by the memory manager.
pub struct HandleTable {
    state: Mutex<TableState>,
}

#[derive(Default)]
struct TableState {
    slots: Vec<Slot>,
    free: Option<u32>,
    available: usize,
    occupied: usize,
}

struct Slot {
    generation: u32,
    state: SlotState,
}

enum SlotState {
    Vacant(Option<u32>),
    Reserved,
    Occupied(HandleEntry),
    Retired,
}

pub(crate) struct HandleEntry {
    pub(crate) object: Object,
    pub(crate) rights: Rights,
}

#[derive(Clone, Copy, Debug)]
pub struct TransferRequest {
    pub handle: Handle,
    pub rights: Rights,
}

#[must_use]
pub struct PreparedTransfer<'table> {
    source: &'table HandleTable,
    target: &'table HandleTable,
    pending: Vec<PendingTransfer>,
    committed: bool,
}

struct PendingTransfer {
    request: TransferRequest,
    target: Handle,
    order: usize,
}

impl HandleTable {
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(TableState {
                slots: Vec::new(),
                free: None,
                available: 0,
                occupied: 0,
            }),
        }
    }

    pub fn insert(&self, object: Object, rights: Rights) -> Result<Handle, HandleError> {
        let _interrupts = InterruptGuard::new();
        let entry = HandleEntry { object, rights };
        if !entry.object.allowed_rights().contains(rights) {
            return Err(HandleError::InvalidArgument);
        }
        let mut state = self.state.lock();
        state.ensure_available(1)?;
        let handle = state.reserve();
        state.publish(handle, entry);
        Ok(handle)
    }

    pub fn get(
        &self,
        handle: Handle,
        kind: ObjectType,
        rights: Rights,
    ) -> Result<ObjectReference, HandleError> {
        let _interrupts = InterruptGuard::new();
        let state = self.state.lock();
        let entry = state.entry(handle)?;
        if entry.object.kind() != kind {
            return Err(HandleError::WrongType);
        }
        entry.require(rights)?;
        Ok(entry.object.reference())
    }

    pub(crate) fn lookup(&self, handle: Handle) -> Result<(ObjectReference, Rights), HandleError> {
        let _interrupts = InterruptGuard::new();
        let state = self.state.lock();
        let entry = state.entry(handle)?;
        Ok((entry.object.reference(), entry.rights))
    }

    pub(crate) fn handle_count(&self) -> usize {
        let _interrupts = InterruptGuard::new();
        self.state.lock().occupied
    }

    pub fn close(&self, handle: Handle) -> Result<(), HandleError> {
        let _interrupts = InterruptGuard::new();
        drop(self.remove(handle)?);
        Ok(())
    }

    pub(crate) fn remove(&self, handle: Handle) -> Result<HandleEntry, HandleError> {
        let mut state = self.state.lock();
        state.entry(handle)?;
        Ok(state.release(handle).unwrap())
    }

    pub fn duplicate(&self, handle: Handle, rights: Rights) -> Result<Handle, HandleError> {
        let _interrupts = InterruptGuard::new();
        let mut state = self.state.lock();
        state.entry(handle)?.attenuate(Rights::DUPLICATE, rights)?;
        state.ensure_available(1)?;
        let object = state.entry(handle)?.object.try_clone()?;
        let duplicate = state.reserve();
        state.publish(duplicate, HandleEntry { object, rights });
        Ok(duplicate)
    }

    pub fn prepare_transfer<'table>(
        &'table self,
        target: &'table Self,
        requests: &[TransferRequest],
    ) -> Result<PreparedTransfer<'table>, HandleError> {
        let _interrupts = InterruptGuard::new();
        let mut pending = Vec::new();
        self.with_tables(target, |source, target| {
            for request in requests {
                if matches!(source.entry(request.handle)?.object, Object::Reply(_)) {
                    return Err(HandleError::Denied);
                }
                source
                    .entry(request.handle)?
                    .attenuate(Rights::TRANSFER, request.rights)?;
            }
            pending
                .try_reserve_exact(requests.len())
                .map_err(|_| HandleError::NoMemory)?;
            for (order, request) in requests.iter().enumerate() {
                pending.push(PendingTransfer {
                    request: *request,
                    target: Handle::from_raw(0),
                    order,
                });
            }
            pending.sort_unstable_by_key(|transfer| transfer.request.handle.raw());
            if pending
                .windows(2)
                .any(|pair| pair[0].request.handle == pair[1].request.handle)
            {
                return Err(HandleError::InvalidArgument);
            }
            pending.sort_unstable_by_key(|transfer| transfer.order);
            let target = target.unwrap_or(source);
            target.ensure_available(pending.len())?;
            for transfer in &mut pending {
                transfer.target = target.reserve();
            }
            Ok(())
        })?;
        Ok(PreparedTransfer {
            source: self,
            target,
            pending,
            committed: false,
        })
    }

    pub(crate) fn validate_transfer<const N: usize>(
        &self,
        requests: &[TransferRequest],
    ) -> Result<(), HandleError> {
        let _interrupts = InterruptGuard::new();
        self.state.lock().validate_transfer::<N>(requests)
    }

    pub fn info(&self, handle: Handle) -> Result<(ObjectType, Rights), HandleError> {
        let _interrupts = InterruptGuard::new();
        let state = self.state.lock();
        let entry = state.entry(handle)?;
        Ok((entry.object.kind(), entry.rights))
    }

    pub(crate) fn get_any(
        &self,
        handle: Handle,
        rights: Rights,
    ) -> Result<ObjectReference, HandleError> {
        let _interrupts = InterruptGuard::new();
        let state = self.state.lock();
        let entry = state.entry(handle)?;
        entry.require(rights)?;
        Ok(entry.object.reference())
    }

    pub(crate) fn transfer_out<const N: usize, E: From<HandleError>>(
        &self,
        requests: &[TransferRequest],
        prefix: Option<HandleEntry>,
        validate: impl FnOnce(&[&Object]) -> Result<(), E>,
    ) -> Result<ArrayVec<HandleEntry, MESSAGE_HANDLES>, E> {
        let _interrupts = InterruptGuard::new();
        let mut state = self.state.lock();
        state.validate_transfer::<N>(requests)?;
        if requests.is_empty() && prefix.is_none() {
            return Ok(ArrayVec::new());
        }
        let mut objects = ArrayVec::<_, N>::new();
        for request in requests {
            objects.push(&state.entry(request.handle)?.object);
        }
        validate(&objects)?;
        drop(objects);
        let mut entries = ArrayVec::new();
        entries.extend(prefix);
        for request in requests {
            let mut entry = state
                .release(request.handle)
                .expect("missing transfer source");
            entry.rights = request.rights;
            entries.try_push(entry).map_err(|_| HandleError::NoMemory)?;
        }
        Ok(entries)
    }

    pub(crate) fn reserve_handles(
        &self,
        count: usize,
    ) -> Result<ArrayVec<Handle, MESSAGE_HANDLES>, HandleError> {
        if count > MESSAGE_HANDLES {
            return Err(HandleError::InvalidArgument);
        }
        let mut state = self.state.lock();
        state.ensure_available(count)?;
        Ok((0..count).map(|_| state.reserve()).collect())
    }

    pub(crate) fn publish_reserved<const N: usize>(
        &self,
        handles: &[Handle],
        entries: &mut ArrayVec<HandleEntry, N>,
    ) -> Result<(), HandleError> {
        let mut state = self.state.lock();
        state.validate_reserved(handles, entries.iter())?;
        for (handle, entry) in handles.iter().zip(entries.drain(..)) {
            state.publish(*handle, entry);
        }
        Ok(())
    }

    pub(crate) fn publish_received<const N: usize>(
        &self,
        handles: &[Handle],
        entries: &mut ArrayVec<HandleEntry, N>,
    ) -> Result<(), HandleError> {
        let mut state = self.state.lock();
        state.validate_reserved(handles, entries.iter())?;
        for (handle, entry) in handles.iter().zip(entries.drain(..)) {
            state.publish(*handle, entry);
        }
        Ok(())
    }

    pub(crate) fn release_reply_handles(
        &self,
        handles: &[Handle],
    ) -> ArrayVec<HandleEntry, MESSAGE_HANDLES> {
        let mut state = self.state.lock();
        let mut entries = ArrayVec::new();
        for handle in handles {
            let slot = &state.slots[handle.raw_index().unwrap()];
            if slot.generation == handle.raw_generation()
                && matches!(slot.state, SlotState::Reserved | SlotState::Occupied(_))
                && let Some(entry) = state.release(*handle)
            {
                entries.push(entry);
            }
        }
        entries
    }

    pub(crate) fn reply_to_handoff(
        &self,
        handle: Handle,
        reply: &ReplyReference,
        message: Message,
        requests: &[TransferRequest],
    ) -> Result<Option<crate::thread::Waker>, TaskError> {
        let mut source = self.state.lock();
        source.entry(handle)?.require(Rights::WRITE)?;
        source.validate_transfer::<MESSAGE_HANDLES>(requests)?;
        for request in requests {
            if matches!(source.entry(request.handle)?.object, Object::Reply(_)) {
                return Err(HandleError::Denied.into());
            }
        }
        reply
            .complete_handoff(|entries| {
                for request in requests {
                    let mut entry = source.release(request.handle).unwrap();
                    entry.rights = request.rights;
                    entries.push(entry);
                }
                message
            })
            .map_err(Into::into)
    }

    fn with_tables<T>(
        &self,
        target: &Self,
        operation: impl FnOnce(&mut TableState, Option<&mut TableState>) -> T,
    ) -> T {
        // Acquire the lock only once for the same table; for different tables, acquire locks in address order.
        if ptr::eq(self, target) {
            operation(&mut self.state.lock(), None)
        } else if ptr::from_ref(self).addr() < ptr::from_ref(target).addr() {
            let mut source = self.state.lock();
            let mut target = target.state.lock();
            operation(&mut source, Some(&mut target))
        } else {
            let mut target = target.state.lock();
            let mut source = self.state.lock();
            operation(&mut source, Some(&mut target))
        }
    }
}

impl Default for HandleTable {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for HandleTable {
    fn drop(&mut self) {
        let _interrupts = InterruptGuard::new();
        drop(mem::take(self.state.get_mut()));
    }
}

impl PreparedTransfer<'_> {
    /// Target handles are usable only after `commit` succeeds; abandoning the transaction releases the reserved slots.
    pub fn handles(&self) -> impl ExactSizeIterator<Item = Handle> + '_ {
        self.pending.iter().map(|transfer| transfer.target)
    }

    pub fn commit(mut self) -> Result<(), HandleError> {
        let _interrupts = InterruptGuard::new();
        self.source.with_tables(self.target, |source, mut target| {
            for transfer in &self.pending {
                source
                    .entry(transfer.request.handle)?
                    .attenuate(Rights::TRANSFER, transfer.request.rights)?;
            }
            for transfer in &self.pending {
                let mut entry = source
                    .release(transfer.request.handle)
                    .expect("missing transfer source");
                entry.rights = transfer.request.rights;
                target
                    .as_deref_mut()
                    .unwrap_or(source)
                    .publish(transfer.target, entry);
            }
            Ok(())
        })?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for PreparedTransfer<'_> {
    fn drop(&mut self) {
        let _interrupts = InterruptGuard::new();
        if !self.committed {
            let mut target = self.target.state.lock();
            for transfer in &self.pending {
                target.release(transfer.target);
            }
        }
        drop(mem::take(&mut self.pending));
    }
}

impl HandleEntry {
    pub(crate) fn reply(reply: Reply) -> Self {
        Self {
            object: Object::Reply(reply),
            rights: Rights::TRANSFER | Rights::WRITE,
        }
    }

    fn require(&self, rights: Rights) -> Result<(), HandleError> {
        if self.rights.contains(rights) {
            Ok(())
        } else {
            Err(HandleError::Denied)
        }
    }

    fn attenuate(&self, operation: Rights, rights: Rights) -> Result<(), HandleError> {
        self.require(operation)?;
        self.require(rights)
    }
}

impl TableState {
    fn validate_transfer<const N: usize>(
        &self,
        requests: &[TransferRequest],
    ) -> Result<(), HandleError> {
        if requests.len() > N {
            return Err(HandleError::InvalidArgument);
        }
        for (index, request) in requests.iter().enumerate() {
            self.entry(request.handle)?
                .attenuate(Rights::TRANSFER, request.rights)?;
            if requests[..index]
                .iter()
                .any(|previous| previous.handle == request.handle)
            {
                return Err(HandleError::InvalidArgument);
            }
        }
        Ok(())
    }

    fn entry(&self, handle: Handle) -> Result<&HandleEntry, HandleError> {
        let slot = handle
            .raw_index()
            .and_then(|index| self.slots.get(index))
            .ok_or(HandleError::BadHandle)?;
        match &slot.state {
            SlotState::Occupied(entry) if slot.generation == handle.raw_generation() => Ok(entry),
            _ => Err(HandleError::BadHandle),
        }
    }

    fn validate_reserved<'a>(
        &self,
        handles: &[Handle],
        entries: impl ExactSizeIterator<Item = &'a HandleEntry>,
    ) -> Result<(), HandleError> {
        if handles.len() != entries.len() {
            return Err(HandleError::InvalidArgument);
        }
        for (handle, entry) in handles.iter().zip(entries) {
            let slot = handle
                .raw_index()
                .and_then(|index| self.slots.get(index))
                .ok_or(HandleError::BadHandle)?;
            if slot.generation != handle.raw_generation()
                || !matches!(slot.state, SlotState::Reserved)
            {
                return Err(HandleError::BadHandle);
            }
            if !entry.object.allowed_rights().contains(entry.rights) {
                return Err(HandleError::InvalidArgument);
            }
        }
        Ok(())
    }

    fn ensure_available(&mut self, count: usize) -> Result<(), HandleError> {
        let additional = count.saturating_sub(self.available);
        self.slots
            .len()
            .checked_add(additional)
            .filter(|length| *length <= u32::MAX as usize)
            .ok_or(HandleError::NoMemory)?;
        self.slots
            .try_reserve(additional)
            .map_err(|_| HandleError::NoMemory)?;
        for _ in 0..additional {
            let index = self.slots.len() as u32 + 1;
            self.slots.push(Slot {
                generation: 1,
                state: SlotState::Vacant(self.free),
            });
            self.free = Some(index);
            self.available += 1;
        }
        Ok(())
    }

    fn reserve(&mut self) -> Handle {
        let index = self.free.expect("no reserved handle capacity");
        let slot = &mut self.slots[index as usize - 1];
        let SlotState::Vacant(next) = mem::replace(&mut slot.state, SlotState::Reserved) else {
            unreachable!("invalid handle free list");
        };
        self.free = next;
        self.available -= 1;
        Handle::from_raw((u64::from(slot.generation) << 32) | u64::from(index))
    }

    fn publish(&mut self, handle: Handle, entry: HandleEntry) {
        self.slots[handle.raw_index().expect("invalid reserved handle")].state =
            SlotState::Occupied(entry);
        self.occupied += 1;
    }

    fn release(&mut self, handle: Handle) -> Option<HandleEntry> {
        let slot = &mut self.slots[handle.raw_index().expect("invalid released handle")];
        let previous = mem::replace(&mut slot.state, SlotState::Retired);
        if let Some(generation) = slot.generation.checked_add(1) {
            slot.generation = generation;
            slot.state = SlotState::Vacant(self.free);
            self.free = Some(handle.raw() as u32);
            self.available += 1;
        }
        match previous {
            SlotState::Occupied(entry) => {
                self.occupied -= 1;
                Some(entry)
            }
            _ => None,
        }
    }
}

trait SlotHandle {
    fn raw_index(self) -> Option<usize>;
    fn raw_generation(self) -> u32;
}

impl SlotHandle for Handle {
    fn raw_index(self) -> Option<usize> {
        (self.raw() as u32 as usize).checked_sub(1)
    }
    fn raw_generation(self) -> u32 {
        (self.raw() >> 32) as u32
    }
}

pub(crate) struct ReservedHandles {
    pub(crate) task: Task,
    pub(crate) handles: ArrayVec<Handle, MESSAGE_HANDLES>,
}

struct PendingObjects<const N: usize> {
    entries: ArrayVec<HandleEntry, N>,
}

impl<const N: usize> Drop for PendingObjects<N> {
    fn drop(&mut self) {
        for entry in &self.entries {
            match &entry.object {
                Object::Task(task) => task.terminate(0),
                Object::Thread(thread) => {
                    let _ = thread.terminate(0);
                }
                _ => {}
            }
        }
    }
}

impl ReservedHandles {
    pub(super) fn publish_received<const N: usize>(
        &mut self,
        entries: &mut ArrayVec<HandleEntry, N>,
    ) -> Result<(), TaskError> {
        let _interrupts = InterruptGuard::new();
        self.task
            .active_resources()?
            .as_ref()
            .unwrap()
            .handles
            .publish_received(&self.handles, entries)?;
        self.handles.clear();
        Ok(())
    }

    pub(crate) fn publish<const N: usize>(
        &mut self,
        entries: &mut ArrayVec<HandleEntry, N>,
    ) -> Result<(), TaskError> {
        let _interrupts = InterruptGuard::new();
        self.task
            .active_resources()?
            .as_ref()
            .unwrap()
            .handles
            .publish_reserved(&self.handles, entries)?;
        self.handles.clear();
        Ok(())
    }
}

impl Drop for ReservedHandles {
    fn drop(&mut self) {
        let _interrupts = InterruptGuard::new();
        let entries = self
            .task
            .0
            .resources
            .lock()
            .as_ref()
            .map(|resources| resources.handles.release_reply_handles(&self.handles));
        drop(entries);
    }
}

impl Task {
    pub fn insert(&self, object: Object, rights: Rights) -> Result<Handle, TaskError> {
        let _interrupts = InterruptGuard::new();
        let mut entries = ArrayVec::from([HandleEntry { object, rights }]);
        let mut reservation = self.reserve_handles(1)?;
        let handle = reservation.handles[0];
        reservation.publish(&mut entries)?;
        Ok(handle)
    }

    pub(crate) fn create_handles<const N: usize, E: From<TaskError>>(
        &self,
        rights: [Rights; N],
        build: impl FnOnce() -> Result<[Object; N], E>,
    ) -> Result<[Handle; N], E> {
        let _interrupts = InterruptGuard::new();
        let mut reservation = self.reserve_handles(N)?;
        let handles = core::array::from_fn(|index| reservation.handles[index]);
        let objects = build()?;
        let mut pending: PendingObjects<N> = PendingObjects {
            entries: objects
                .into_iter()
                .zip(rights)
                .map(|(object, rights)| HandleEntry { object, rights })
                .collect(),
        };
        reservation.publish(&mut pending.entries)?;
        Ok(handles)
    }

    pub(crate) fn with_handles<T>(
        &self,
        operation: impl FnOnce(&HandleTable) -> T,
    ) -> Result<T, TaskError> {
        let _interrupts = InterruptGuard::new();
        let guard = self.active_resources()?;
        Ok(operation(&guard.as_ref().unwrap().handles))
    }

    pub(crate) fn handle_info(&self, handle: Handle) -> Result<(ObjectType, Rights), TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(self
            .active_resources()?
            .as_ref()
            .unwrap()
            .handles
            .info(handle)?)
    }

    pub fn get(
        &self,
        handle: Handle,
        kind: ObjectType,
        rights: Rights,
    ) -> Result<ObjectReference, TaskError> {
        let _interrupts = InterruptGuard::new();
        let guard = self.active_resources()?;
        Ok(guard.as_ref().unwrap().handles.get(handle, kind, rights)?)
    }

    pub fn close(&self, handle: Handle) -> Result<(), TaskError> {
        let _interrupts = InterruptGuard::new();
        let entry = self
            .active_resources()?
            .as_ref()
            .unwrap()
            .handles
            .remove(handle)?;
        drop(entry);
        Ok(())
    }

    pub fn duplicate(&self, handle: Handle, rights: Rights) -> Result<Handle, TaskError> {
        let _interrupts = InterruptGuard::new();
        let guard = self.active_resources()?;
        Ok(guard.as_ref().unwrap().handles.duplicate(handle, rights)?)
    }

    pub fn install_handle(
        &self,
        source: &Self,
        request: TransferRequest,
    ) -> Result<Handle, TaskError> {
        let _interrupts = InterruptGuard::new();
        // Multiple TaskRecord::resources locks must be acquired in ascending TaskRecord::id order.
        let (target_guard, source_guard) = if self.same(source) {
            (self.active_resources()?, None)
        } else if self.0.id < source.0.id {
            (self.active_resources()?, Some(source.active_resources()?))
        } else {
            let source_guard = source.active_resources()?;
            let target_guard = self.active_resources()?;
            (target_guard, Some(source_guard))
        };
        if self.state() != TaskState::Created {
            return Err(TaskError::InvalidState);
        }
        let target_handles = &target_guard.as_ref().unwrap().handles;
        let source_handles = source_guard
            .as_ref()
            .map_or(target_handles, |guard| &guard.as_ref().unwrap().handles);
        let transfer = source_handles.prepare_transfer(target_handles, &[request])?;
        let handle = transfer.handles().next().unwrap();
        transfer.commit()?;
        Ok(handle)
    }

    pub(crate) fn reserve_handles(&self, count: usize) -> Result<ReservedHandles, TaskError> {
        let _interrupts = InterruptGuard::new();
        Ok(ReservedHandles {
            task: self.clone(),
            handles: self
                .active_resources()?
                .as_ref()
                .unwrap()
                .handles
                .reserve_handles(count)?,
        })
    }
}
