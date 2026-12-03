// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Exclusive context storage and its creation, restoration, and switching capability.

use core::{alloc::Layout, convert::Infallible, sync::atomic::AtomicU64};

use crate::memory::{self, HeapAllocation, MemoryError, VirtRange};

use super::{BindError, Slot, cpu::InterruptState};

const MAX_CONTEXT_SIZE: usize = 4096;

static SLOT: Slot<&'static dyn Execution> = Slot::new();

/// Context identity (its stable storage address) owning the scalar FPU on the single supported processor.
/// Architecture code must save a dirty owner before replacing it, with interrupts disabled.
pub static FPU_OWNER: AtomicU64 = AtomicU64::new(0);

/// Scalar floating-point storage kept independently of the trap frame.
#[repr(C)]
pub struct FloatingState {
    pub registers: [u64; 32],
    pub control: usize,
    pub conditions: [u8; 8],
    pub dirty: bool,
    pub used: bool,
}

impl FloatingState {
    pub const fn new() -> Self {
        Self {
            registers: [0; 32],
            control: 0,
            conditions: [0; 8],
            dirty: false,
            used: false,
        }
    }
}

impl Default for FloatingState {
    fn default() -> Self {
        Self::new()
    }
}

pub fn bind(execution: &'static dyn Execution) -> Result<(), BindError> {
    SLOT.bind(execution)
}

pub fn execution() -> &'static dyn Execution {
    SLOT.get()
}

pub type KernelEntry = extern "C" fn(usize) -> !;

#[derive(Clone, Copy, Debug)]
pub struct UserEntry {
    pub pc: usize,
    pub stack_pointer: usize,
    pub thread_pointer: usize,
    pub argument: usize,
}

pub use abi::register::Write as RegisterWrite;

#[derive(Clone, Copy, Debug)]
pub enum ContextStart {
    /// Provides a save location for the current control flow; cannot be restored before the first switch-out.
    Current,
    Kernel {
        stack: VirtRange,
        entry: KernelEntry,
        argument: usize,
    },
    User {
        stack: VirtRange,
        entry: UserEntry,
    },
    Restricted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionError {
    InvalidLayout,
    InvalidEntry,
    InvalidStack,
    InvalidState,
    InvalidRegisterGroup,
    NotInstalled,
    InterruptsEnabled,
    ExtensionsEnabled,
    Memory(MemoryError),
}

pub struct ContextStorage {
    allocation: HeapAllocation,
}

impl ContextStorage {
    pub fn address(&self) -> usize {
        self.allocation.address()
    }

    pub fn layout(&self) -> Layout {
        self.allocation.layout()
    }
}

#[derive(Clone, Copy)]
pub struct ContextTarget {
    address: usize,
    layout: Layout,
}

impl ContextTarget {
    pub fn address(self) -> usize {
        self.address
    }

    pub fn layout(self) -> Layout {
        self.layout
    }

    /// Switches from the processor's currently active context to this target.
    ///
    /// # Safety
    ///
    /// Both the departing and target contexts and their privileged stacks must remain alive until the switch completes, with local interrupts disabled and no locks held across the switch.
    pub(crate) fn switch_from_current(self) -> Result<(), ExecutionError> {
        check_interrupts()?;
        execution().switch_current(self)
    }
}

pub struct Context {
    storage: ContextStorage,
}

impl Drop for Context {
    fn drop(&mut self) {
        let _interrupts = super::cpu::InterruptGuard::new();
        // Clear ownership before the storage address can be reused by another context.
        execution().retire_context(&self.storage);
    }
}

impl Context {
    pub(crate) fn target(&self) -> ContextTarget {
        ContextTarget {
            address: self.storage.address(),
            layout: self.storage.layout(),
        }
    }

    pub fn user_entry(&self) -> Result<UserEntry, ExecutionError> {
        check_interrupts()?;
        execution().user_entry(&self.storage)
    }

    pub fn read_registers(&self, group: u64, output: &mut [u8]) -> Result<(), ExecutionError> {
        check_interrupts()?;
        execution().read_registers(&self.storage, group, output)
    }

    pub fn active_register_groups(&self) -> Result<u64, ExecutionError> {
        check_interrupts()?;
        execution().active_register_groups(&self.storage)
    }

    pub fn set_registers(
        &self,
        groups: &[RegisterWrite<'_>],
        validate: &mut dyn FnMut(UserEntry) -> Result<(), ExecutionError>,
    ) -> Result<(), ExecutionError> {
        check_interrupts()?;
        execution().set_registers(&self.storage, groups, validate)
    }

    pub fn set_syscall_return(&self, successor: usize, value: u64) -> Result<(), ExecutionError> {
        check_interrupts()?;
        execution().set_syscall_return(&self.storage, successor, value)
    }

    pub fn write_general_bytes(
        &self,
        bytes: &[u8; abi::register::General::SIZE],
    ) -> Result<(), ExecutionError> {
        check_interrupts()?;
        execution().write_general_bytes(&self.storage, bytes)
    }

    pub fn swap_restricted_enter(
        &self,
        backup: &Self,
        guest: &Self,
        successor: usize,
    ) -> Result<(), ExecutionError> {
        check_interrupts()?;
        execution().swap_restricted_enter(&self.storage, &backup.storage, &guest.storage, successor)
    }

    pub fn swap_restricted_exit(
        &self,
        backup: &Self,
        guest: &Self,
        status: usize,
        values: [usize; 2],
    ) -> Result<(), ExecutionError> {
        check_interrupts()?;
        execution().swap_restricted_exit(
            &self.storage,
            &backup.storage,
            &guest.storage,
            status,
            values,
        )
    }

    /// # Safety
    ///
    /// The context must always be used on the same processor.
    /// Its privileged stack, kernel entry, and user address space must stay alive until execution stops.
    /// The privileged stack must be exclusive and remain mapped with the context storage in the page table used for switching.
    pub fn new(start: ContextStart) -> Result<Self, ExecutionError> {
        check_interrupts()?;
        let provider = execution();
        let layout = provider.context_layout();
        if layout.size() == 0
            || layout.size() > MAX_CONTEXT_SIZE
            || layout.align() > MAX_CONTEXT_SIZE
        {
            return Err(ExecutionError::InvalidLayout);
        }
        let storage = ContextStorage {
            allocation: memory::manager()
                .allocate_heap(layout)
                .map_err(ExecutionError::Memory)?,
        };
        provider.initialize(&storage, start)?;
        Ok(Self { storage })
    }

    /// Returns when the current control flow is resumed again; on failure both contexts remain unchanged.
    ///
    /// # Safety
    ///
    /// The current control flow must exclusively own the current stack, no locks or cross-thread borrows may be held while switching, and local interrupts must be disabled.
    /// The caller selects the page table and current Thread before switching; the departing active stack must be reclaimed by another control flow.
    pub fn switch_to(&self, next: &Self) -> Result<(), ExecutionError> {
        check_interrupts()?;
        execution().switch(&self.storage, &next.storage)
    }

    /// # Safety
    ///
    /// The execution environment is as for switch_to; the current context and its stack must be held by the resumer until the switch-out completes.
    pub fn switch_from_current(&self) -> Result<(), ExecutionError> {
        self.target().switch_from_current()
    }

    /// Abandons the current control flow and restores next; the abandoned context is no longer usable.
    ///
    /// # Safety
    ///
    /// The calling environment is as for switch_to; the current control flow is not resumed, and its active stack must be reclaimed later.
    pub fn restore(&self, next: &Self) -> Result<Infallible, ExecutionError> {
        check_interrupts()?;
        execution().restore(&self.storage, &next.storage)
    }
}

fn check_interrupts() -> Result<(), ExecutionError> {
    if super::cpu().interrupt_state() != InterruptState::Disabled {
        return Err(ExecutionError::InterruptsEnabled);
    }
    Ok(())
}

/// # Safety
///
/// Implementations may interpret only storage or `ContextTarget` addresses matching their declared layout while retained by the caller; all validation must complete before switching, and failure must not modify entry state or registers.
/// A resident FPU owner may reference initialized context storage until `Context::drop` clears ownership before freeing it.
/// A switch must not retain pointers to the `Context` wrapper object and may run only on the same processor with interrupts and scalar floating-point disabled.
pub trait Execution: Sync {
    fn context_layout(&self) -> Layout;
    fn register_groups(&self) -> &'static [u64];
    fn register_size(&self, group: u64) -> Result<usize, ExecutionError>;
    /// Returns initialized register group bits that a user context copy must preserve.
    fn active_register_groups(&self, storage: &ContextStorage) -> Result<u64, ExecutionError>;
    fn user_entry(&self, storage: &ContextStorage) -> Result<UserEntry, ExecutionError>;
    fn read_registers(
        &self,
        storage: &ContextStorage,
        group: u64,
        output: &mut [u8],
    ) -> Result<(), ExecutionError>;
    /// Validates every group and the prospective entry before calling `validate`.
    /// The callback must not access this context. Failure preserves all groups.
    /// The implementation commits the batch only after the callback succeeds.
    fn set_registers(
        &self,
        storage: &ContextStorage,
        groups: &[RegisterWrite<'_>],
        validate: &mut dyn FnMut(UserEntry) -> Result<(), ExecutionError>,
    ) -> Result<(), ExecutionError>;
    /// Validates the saved user entry with the supplied successor, then updates
    /// only the PC and syscall return register. Failure preserves the context.
    fn set_syscall_return(
        &self,
        storage: &ContextStorage,
        successor: usize,
        value: u64,
    ) -> Result<(), ExecutionError>;
    fn initialize(
        &self,
        storage: &ContextStorage,
        start: ContextStart,
    ) -> Result<(), ExecutionError>;
    fn validate_switch(&self) -> Result<(), ExecutionError>;
    /// Saves and releases the resident owner before privileged code enables scalar floating point.
    fn flush_floating(&self) -> Result<(), ExecutionError>;
    fn switch(&self, current: &ContextStorage, next: &ContextStorage)
    -> Result<(), ExecutionError>;
    fn switch_current(&self, next: ContextTarget) -> Result<(), ExecutionError>;
    fn restore(
        &self,
        current: &ContextStorage,
        next: &ContextStorage,
    ) -> Result<Infallible, ExecutionError>;
    fn retire_context(&self, _storage: &ContextStorage) {}
    fn write_general_bytes(
        &self,
        _storage: &ContextStorage,
        _bytes: &[u8; abi::register::General::SIZE],
    ) -> Result<(), ExecutionError> {
        Err(ExecutionError::InvalidState)
    }
    fn swap_restricted_enter(
        &self,
        _current: &ContextStorage,
        _backup: &ContextStorage,
        _guest: &ContextStorage,
        _successor: usize,
    ) -> Result<(), ExecutionError> {
        Err(ExecutionError::InvalidState)
    }
    fn swap_restricted_exit(
        &self,
        _current: &ContextStorage,
        _backup: &ContextStorage,
        _guest: &ContextStorage,
        _status: usize,
        _values: [usize; 2],
    ) -> Result<(), ExecutionError> {
        Err(ExecutionError::InvalidState)
    }
}
