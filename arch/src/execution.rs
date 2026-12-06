// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use core::{
    alloc::Layout,
    convert::Infallible,
    marker::PhantomData,
    mem::size_of,
    sync::atomic::{AtomicU64, Ordering},
};

use kernel::{
    hardware::{
        self,
        execution::{
            ContextStart, ContextStorage, ContextTarget, Execution, ExecutionError, RegisterWrite,
            UserEntry,
        },
    },
    memory::VirtRange,
};

use crate::trap::EntryState;

/// Context identity (its stable storage address) owning the scalar FPU on the single supported processor.
/// Architecture code must save a dirty owner before replacing it, with interrupts disabled.
pub(crate) static FPU_OWNER: AtomicU64 = AtomicU64::new(0);

/// Scalar floating-point storage kept independently of the trap frame.
#[repr(C)]
pub(crate) struct FloatingState {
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

#[repr(C)]
pub(crate) struct SavedContext<F, C> {
    pub frame: F,
    // The kernel call continuation must not overwrite the user frame of a suspended handler.
    pub continuation: C,
    entry: EntryContext,
    status: ContextStatus,
    pub floating: FloatingState,
    pub active_floating: *mut FloatingState,
}

pub(crate) trait ExecutionArch {
    type Frame;
    type Continuation: Default;

    const FLOAT_REGISTER_SIZE: usize;
    const PC_ALIGNMENT: usize;
    const SP_REG: usize;
    const TP_REG: usize;
    const ARG_REG: usize;

    const SAVE_FLOATING: unsafe extern "C" fn(*mut FloatingState);
    const SWITCH: unsafe extern "C" fn(
        *mut Self::Continuation,
        *const SavedContext<Self::Frame, Self::Continuation>,
    );
    const RESTORE: unsafe extern "C" fn(*const SavedContext<Self::Frame, Self::Continuation>) -> !;

    fn trap_state() -> *mut EntryState;
    fn check_environment() -> Result<(), ExecutionError>;
    fn is_user_frame(frame: &Self::Frame) -> bool;
    fn frame_pc(frame: &Self::Frame) -> usize;
    fn set_frame_pc(frame: &mut Self::Frame, pc: usize);
    fn frame_registers(frame: &Self::Frame) -> &[usize; 32];
    fn frame_registers_mut(frame: &mut Self::Frame) -> &mut [usize; 32];
    fn validate_floating(floating: &abi::register::ScalarFloat) -> Result<(), ExecutionError>;
    fn clear_frame_floating(frame: &mut Self::Frame);
    fn init_context(
        destination: *mut SavedContext<Self::Frame, Self::Continuation>,
        start: ContextStart,
    ) -> (Self::Frame, Self::Continuation);
}

pub(crate) struct ExecutionBackend<A>(PhantomData<fn() -> A>);

impl<A> ExecutionBackend<A> {
    pub const fn new() -> Self {
        Self(PhantomData)
    }
}

impl<A: ExecutionArch> Execution for ExecutionBackend<A> {
    fn context_layout(&self) -> Layout {
        Layout::new::<SavedContext<A::Frame, A::Continuation>>()
    }

    fn register_groups(&self) -> &'static [u64] {
        &[abi::register::GENERAL, abi::register::FLOAT]
    }

    fn register_size(&self, group: u64) -> Result<usize, ExecutionError> {
        let byte_length = match group {
            abi::register::GENERAL => abi::register::General::SIZE,
            abi::register::FLOAT => A::FLOAT_REGISTER_SIZE,
            _ => return Err(ExecutionError::InvalidRegisterGroup),
        };
        Ok(byte_length)
    }

    fn active_register_groups(&self, storage: &ContextStorage) -> Result<u64, ExecutionError> {
        A::check_environment()?;
        let context = user_context::<A>(storage)?;
        // SAFETY: The context is retained on this processor with interrupts disabled.
        let used = unsafe { (*floating_ptr(context)).used };
        Ok(abi::register::GENERAL_ACTIVE | if used { abi::register::FLOAT_ACTIVE } else { 0 })
    }

    fn user_entry(&self, storage: &ContextStorage) -> Result<UserEntry, ExecutionError> {
        A::check_environment()?;
        let context = user_context::<A>(storage)?;
        // SAFETY: The context is exclusively held on this processor with interrupts disabled.
        let frame = unsafe { &(*context).frame };
        user_entry_from_registers::<A>(&frame_general::<A>(frame))
    }

    fn read_registers(
        &self,
        storage: &ContextStorage,
        group: u64,
        output: &mut [u8],
    ) -> Result<(), ExecutionError> {
        A::check_environment()?;
        let layout = self.register_size(group)?;
        if output.len() != layout {
            return Err(ExecutionError::InvalidState);
        }
        let context = user_context::<A>(storage)?;
        // SAFETY: The context is exclusively held on this processor with interrupts disabled.
        let frame = unsafe { &(*context).frame };
        if group == abi::register::GENERAL {
            output.copy_from_slice(&frame_general::<A>(frame).encode());
        } else {
            // SAFETY: The owner and target are live contexts on this processor with interrupts and floating point disabled.
            unsafe { sync_floating(context, A::SAVE_FLOATING) };
            // SAFETY: The scalar state is initialized independently of whether this context has used the FPU.
            let state = unsafe { &*floating_ptr(context) };
            let floating = abi::register::ScalarFloat {
                registers: state.registers,
                control: state.control as u32,
                conditions: state.conditions,
            };
            let (bytes, length) = floating
                .encode(layout)
                .map_err(|_| ExecutionError::InvalidState)?;
            output.copy_from_slice(&bytes[..length]);
        }
        Ok(())
    }

    fn set_registers(
        &self,
        storage: &ContextStorage,
        groups: &[RegisterWrite<'_>],
        validate: &mut dyn FnMut(UserEntry) -> Result<(), ExecutionError>,
    ) -> Result<(), ExecutionError> {
        A::check_environment()?;
        if groups.len() > self.register_groups().len() {
            return Err(ExecutionError::InvalidRegisterGroup);
        }
        let context = user_context::<A>(storage)?;
        // SAFETY: The context is exclusively held on this processor with interrupts disabled.
        let frame = unsafe { &mut (*context).frame };
        let (general, general_written, floating) =
            decode_registers(groups, frame_general::<A>(frame), |group| {
                self.register_size(group)
            })?;
        if let Some(floating) = &floating {
            A::validate_floating(floating)?;
        }
        let entry = user_entry_from_registers::<A>(&general)?;
        validate(entry)?;
        if general_written {
            A::set_frame_pc(frame, general.pc as usize);
            *A::frame_registers_mut(frame) = general.registers.map(|register| register as usize);
        }
        if let Some(floating) = floating {
            // Invalidate resident registers only after the entire update has passed validation.
            // SAFETY: The context is exclusively held on this processor with interrupts disabled.
            let fp = unsafe { floating_ptr(context) };
            let _ = FPU_OWNER.compare_exchange(fp as u64, 0, Ordering::Relaxed, Ordering::Relaxed);
            // SAFETY: This context is exclusively held, and ownership has been revoked before replacing its saved scalar state.
            unsafe {
                *fp = FloatingState {
                    registers: floating.registers,
                    control: floating.control as usize,
                    conditions: floating.conditions,
                    dirty: false,
                    used: true,
                };
            }
            A::clear_frame_floating(frame);
        }
        Ok(())
    }

    fn set_syscall_return(
        &self,
        storage: &ContextStorage,
        successor: usize,
        value: u64,
    ) -> Result<(), ExecutionError> {
        A::check_environment()?;
        let context = user_context::<A>(storage)?;
        // SAFETY: The context is exclusively held on this processor with interrupts disabled.
        let frame = unsafe { &mut (*context).frame };
        let regs = A::frame_registers(frame);
        validate_user_entry(
            UserEntry {
                pc: successor,
                stack_pointer: regs[A::SP_REG],
                thread_pointer: regs[A::TP_REG],
                argument: value as usize,
            },
            A::PC_ALIGNMENT,
        )?;
        A::set_frame_pc(frame, successor);
        A::frame_registers_mut(frame)[A::ARG_REG] = value as usize;
        Ok(())
    }

    fn initialize(
        &self,
        storage: &ContextStorage,
        start: ContextStart,
    ) -> Result<(), ExecutionError> {
        A::check_environment()?;
        let destination = pointer::<SavedContext<A::Frame, A::Continuation>>(storage)?;
        // SAFETY: The entry state must be exclusively held by the current processor with interrupts disabled.
        let state = unsafe { &mut *A::trap_state() };
        if matches!(start, ContextStart::Current) && !state.context.is_null() {
            return Err(ExecutionError::InvalidState);
        }
        let entry = EntryContext::initial(start, size_of::<A::Frame>(), A::PC_ALIGNMENT)?;
        let (frame, continuation) = A::init_context(destination, start);
        // SAFETY: destination must be stable storage exclusively owned by this context and allocated according to the declared layout.
        unsafe {
            destination.write(SavedContext {
                frame,
                continuation,
                entry,
                status: ContextStatus::initial(start),
                floating: FloatingState::new(),
                active_floating: core::ptr::null_mut(),
            });
        }
        if matches!(start, ContextStart::Current) {
            state.context = destination.cast();
        }
        Ok(())
    }

    fn flush_floating(&self) -> Result<(), ExecutionError> {
        A::check_environment()?;
        // SAFETY: The owner is retained by its Context, with interrupts and floating point disabled on this processor.
        unsafe { flush_floating(A::SAVE_FLOATING) };
        Ok(())
    }

    fn retire_context(&self, storage: &ContextStorage) {
        let Ok(context) = pointer::<SavedContext<A::Frame, A::Continuation>>(storage) else {
            return;
        };
        // SAFETY: The storage is being dropped/retired, so we clear FPU ownership if it matched this context's floating state.
        unsafe {
            let fp = core::ptr::addr_of_mut!((*context).floating) as u64;
            let _ = FPU_OWNER.compare_exchange(fp, 0, Ordering::Relaxed, Ordering::Relaxed);
        }
    }

    fn write_general_bytes(
        &self,
        storage: &ContextStorage,
        bytes: &[u8; abi::register::General::SIZE],
    ) -> Result<(), ExecutionError> {
        A::check_environment()?;
        let context = user_context::<A>(storage)?;
        let general = abi::register::General::decode(bytes);
        user_entry_from_registers::<A>(&general)?;
        // SAFETY: The context is exclusively held on this processor with interrupts disabled.
        unsafe {
            A::set_frame_pc(&mut (*context).frame, general.pc as usize);
            *A::frame_registers_mut(&mut (*context).frame) = general.registers.map(|r| r as usize);
        }
        Ok(())
    }

    fn swap_restricted_enter(
        &self,
        current: &ContextStorage,
        backup: &ContextStorage,
        guest: &ContextStorage,
        successor: usize,
    ) -> Result<(), ExecutionError> {
        A::check_environment()?;
        let cur = user_context::<A>(current)?;
        let bak = pointer::<SavedContext<A::Frame, A::Continuation>>(backup)?;
        let gst = pointer::<SavedContext<A::Frame, A::Continuation>>(guest)?;
        if cur == bak || cur == gst || bak == gst {
            return Err(ExecutionError::InvalidState);
        }
        // SAFETY: The pointers are valid, pairwise distinct, and exclusive.
        unsafe {
            A::set_frame_pc(&mut (*cur).frame, successor);
            core::ptr::copy_nonoverlapping(&(*cur).frame, &mut (*bak).frame, 1);
            core::ptr::copy_nonoverlapping(&(*gst).frame, &mut (*cur).frame, 1);
            (*cur).active_floating = core::ptr::addr_of_mut!((*gst).floating);
        }
        Ok(())
    }

    fn swap_restricted_exit(
        &self,
        current: &ContextStorage,
        backup: &ContextStorage,
        guest: &ContextStorage,
        status: usize,
        values: [usize; 2],
    ) -> Result<(), ExecutionError> {
        A::check_environment()?;
        let cur = user_context::<A>(current)?;
        let bak = pointer::<SavedContext<A::Frame, A::Continuation>>(backup)?;
        let gst = pointer::<SavedContext<A::Frame, A::Continuation>>(guest)?;
        if cur == bak || cur == gst || bak == gst {
            return Err(ExecutionError::InvalidState);
        }
        // SAFETY: The pointers are valid, pairwise distinct, and exclusive.
        unsafe {
            core::ptr::copy_nonoverlapping(&(*cur).frame, &mut (*gst).frame, 1);
            core::ptr::copy_nonoverlapping(&(*bak).frame, &mut (*cur).frame, 1);
            let regs = A::frame_registers_mut(&mut (*cur).frame);
            regs[A::ARG_REG] = status;
            regs[A::ARG_REG + 1] = values[0];
            regs[A::ARG_REG + 2] = values[1];
            (*cur).active_floating = core::ptr::null_mut();
        }
        Ok(())
    }

    fn validate_switch(&self) -> Result<(), ExecutionError> {
        A::check_environment()
    }

    fn switch(
        &self,
        current: &ContextStorage,
        next: &ContextStorage,
    ) -> Result<(), ExecutionError> {
        A::check_environment()?;
        // SAFETY: The environment check excludes concurrent entry-state access; Execution retains both contexts and stacks.
        unsafe { switch_context(current, next, A::trap_state(), A::SWITCH) }
    }

    fn switch_current(&self, next: ContextTarget) -> Result<(), ExecutionError> {
        A::check_environment()?;
        // SAFETY: The current entry state identifies the initialized context, and the target storage remains alive.
        unsafe { switch_current_context(next, A::trap_state(), A::SWITCH) }
    }

    fn restore(
        &self,
        current: &ContextStorage,
        next: &ContextStorage,
    ) -> Result<Infallible, ExecutionError> {
        A::check_environment()?;
        // SAFETY: Execution retains both initialized contexts and the target stack through the non-returning restore.
        unsafe { restore_context(current, next, A::trap_state(), A::RESTORE) }
    }
}

fn frame_general<A: ExecutionArch>(frame: &A::Frame) -> abi::register::General {
    abi::register::General {
        pc: A::frame_pc(frame) as u64,
        registers: A::frame_registers(frame).map(|register| register as u64),
    }
}

fn user_entry_from_registers<A: ExecutionArch>(
    general: &abi::register::General,
) -> Result<UserEntry, ExecutionError> {
    if general.registers[0] != 0 {
        return Err(ExecutionError::InvalidState);
    }
    validate_user_entry(
        UserEntry {
            pc: general.pc as usize,
            stack_pointer: general.registers[A::SP_REG] as usize,
            thread_pointer: general.registers[A::TP_REG] as usize,
            argument: general.registers[A::ARG_REG] as usize,
        },
        A::PC_ALIGNMENT,
    )
}

fn user_context<A: ExecutionArch>(
    storage: &ContextStorage,
) -> Result<*mut SavedContext<A::Frame, A::Continuation>, ExecutionError> {
    let context = pointer::<SavedContext<A::Frame, A::Continuation>>(storage)?;
    // SAFETY: The context and entry state must be exclusively held by the current processor with interrupts disabled.
    unsafe {
        validate_user_access(context, (*context).status, &*A::trap_state())?;
        if !A::is_user_frame(&(*context).frame) {
            return Err(ExecutionError::InvalidState);
        }
    }
    Ok(context)
}

/// # Safety
///
/// `context` must be non-null and point to a valid, exclusively accessed `SavedContext`.
pub(crate) unsafe fn floating_ptr<F, C>(context: *mut SavedContext<F, C>) -> *mut FloatingState {
    // SAFETY: The caller guarantees context is non-null and points to a valid SavedContext.
    unsafe {
        if (*context).active_floating.is_null() {
            core::ptr::addr_of_mut!((*context).floating)
        } else {
            (*context).active_floating
        }
    }
}

/// # Safety
///
/// The owner must identify live context storage of this layout on the current processor.
/// Interrupts and floating point must be disabled; `save` must enable the FPU only for the transfer.
unsafe fn sync_floating<F, C>(
    context: *mut SavedContext<F, C>,
    save: unsafe extern "C" fn(*mut FloatingState),
) {
    // SAFETY: The caller guarantees context is non-null and points to a valid SavedContext.
    unsafe {
        if !context.is_null() && FPU_OWNER.load(Ordering::Relaxed) == floating_ptr(context) as u64 {
            // SAFETY: The owning context remains allocated until ownership is cleared by Context::drop.
            let fp = floating_ptr(context);
            if (*fp).dirty {
                save(fp);
                (*fp).dirty = false;
            }
        }
    }
}

/// # Safety
///
/// The owner must identify live context storage of this layout, and interrupts and floating point must be disabled.
/// `save` must preserve all scalar state and disable the FPU after the transfer.
pub(crate) unsafe fn flush_floating(save: unsafe extern "C" fn(*mut FloatingState)) {
    let owner = FPU_OWNER.load(Ordering::Relaxed) as *mut FloatingState;
    if !owner.is_null() {
        // SAFETY: The caller guarantees the resident owner's layout and exclusive access.
        unsafe {
            if (*owner).dirty {
                save(owner);
                (*owner).dirty = false;
            }
        }
    }
    FPU_OWNER.store(0, Ordering::Relaxed);
}

/// # Safety
///
/// The current context and owner must be live storage of this layout, exclusively held on this processor.
/// Interrupts and floating point must be disabled; transfer functions must disable the FPU before returning.
pub(crate) unsafe fn claim_floating<F, C>(
    context: *mut SavedContext<F, C>,
    save: unsafe extern "C" fn(*mut FloatingState),
    restore: unsafe extern "C" fn(*const FloatingState),
) {
    // SAFETY: The caller retains exclusive context storage on this processor.
    unsafe {
        let fp = floating_ptr(context);
        (*fp).used = true;
        if FPU_OWNER.load(Ordering::Relaxed) != fp as u64 {
            // SAFETY: The caller retains both contexts, and the transfers access only their scalar state.
            flush_floating(save);
            restore(fp);
            FPU_OWNER.store(fp as u64, Ordering::Relaxed);
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ContextStatus {
    Running,
    Suspended,
    Retired,
}

impl ContextStatus {
    fn initial(start: ContextStart) -> Self {
        if matches!(start, ContextStart::Current) {
            Self::Running
        } else {
            Self::Suspended
        }
    }
}

#[derive(Clone, Copy)]
struct EntryContext {
    stack: VirtRange,
    active: usize,
}

impl EntryContext {
    fn capture(state: &EntryState) -> Self {
        Self {
            stack: VirtRange {
                start: state.stack_start,
                end: state.stack_end,
            },
            active: state.active,
        }
    }

    fn apply(self, state: &mut EntryState) {
        state.stack_start = self.stack.start;
        state.stack_end = self.stack.end;
        state.active = self.active;
    }

    fn initial(
        start: ContextStart,
        frame_size: usize,
        pc_alignment: usize,
    ) -> Result<Self, ExecutionError> {
        let stack = match start {
            ContextStart::Current | ContextStart::Restricted => {
                return Ok(Self {
                    stack: VirtRange { start: 0, end: 0 },
                    active: 0,
                });
            }
            ContextStart::Kernel { stack, entry, .. } => {
                if !valid_address(entry as usize, false)
                    || !(entry as usize).is_multiple_of(pc_alignment)
                {
                    return Err(ExecutionError::InvalidEntry);
                }
                stack
            }
            ContextStart::User { stack, entry } => {
                if entry.pc == 0
                    || !valid_address(entry.pc, true)
                    || !entry.pc.is_multiple_of(pc_alignment)
                    || !valid_address(entry.thread_pointer, true)
                {
                    return Err(ExecutionError::InvalidEntry);
                }
                if entry.stack_pointer == 0
                    || !valid_address(entry.stack_pointer, true)
                    || !entry.stack_pointer.is_multiple_of(size_of::<usize>())
                {
                    return Err(ExecutionError::InvalidStack);
                }
                stack
            }
        };
        if !valid_address(stack.start, false) || !valid_address(stack.end, false) {
            return Err(ExecutionError::InvalidStack);
        }
        EntryState::validate_stack(stack, frame_size).map_err(|_| ExecutionError::InvalidStack)?;
        Ok(Self { stack, active: 0 })
    }
}

fn pointer_from<T>(address: usize, layout: Layout) -> Result<*mut T, ExecutionError> {
    if layout != Layout::new::<T>() {
        return Err(ExecutionError::InvalidLayout);
    }
    Ok(address as *mut T)
}

fn pointer<T>(storage: &ContextStorage) -> Result<*mut T, ExecutionError> {
    pointer_from(storage.address(), storage.layout())
}

fn validate_user_entry(entry: UserEntry, pc_alignment: usize) -> Result<UserEntry, ExecutionError> {
    if entry.pc == 0
        || !valid_address(entry.pc, true)
        || !entry.pc.is_multiple_of(pc_alignment)
        || !valid_address(entry.thread_pointer, true)
    {
        return Err(ExecutionError::InvalidEntry);
    }
    if entry.stack_pointer == 0
        || !valid_address(entry.stack_pointer, true)
        || !entry.stack_pointer.is_multiple_of(size_of::<usize>())
    {
        return Err(ExecutionError::InvalidStack);
    }
    Ok(entry)
}

fn validate_user_access<F, C>(
    context: *const SavedContext<F, C>,
    status: ContextStatus,
    state: &EntryState,
) -> Result<(), ExecutionError> {
    match status {
        ContextStatus::Suspended => Ok(()),
        ContextStatus::Running
            if state.context == context.cast_mut().cast() && state.active == 1 =>
        {
            Ok(())
        }
        _ => Err(ExecutionError::InvalidState),
    }
}

/// # Safety
///
/// Both contexts must be exclusive and initialized, and the entry state must be exclusively held by the current processor with interrupts disabled.
unsafe fn activate<F, C>(
    current: *mut SavedContext<F, C>,
    next: *mut SavedContext<F, C>,
    state: &mut EntryState,
    leaving: ContextStatus,
) -> Result<(), ExecutionError> {
    if current.is_null() || current == next || state.context != current.cast() {
        return Err(ExecutionError::InvalidState);
    }
    // SAFETY: The current and target storage must be valid and non-overlapping.
    unsafe {
        if (*current).status != ContextStatus::Running || (*next).status != ContextStatus::Suspended
        {
            return Err(ExecutionError::InvalidState);
        }
        (*current).entry = EntryContext::capture(state);
        (*next).entry.apply(state);
        (*current).status = leaving;
        (*next).status = ContextStatus::Running;
    }
    state.context = next.cast();
    Ok(())
}

/// # Safety
///
/// frame must be the valid frame of the current entry, and state.context must be null or point to exclusive context storage beginning with F.
#[cfg(target_arch = "loongarch64")]
pub(crate) unsafe fn capture_frame<F>(frame: *mut F, state: &EntryState) -> *mut F {
    if state.active != 1 || state.context.is_null() {
        return frame;
    }
    let destination = state.context.cast::<F>();
    // SAFETY: Both frames must be valid and non-overlapping, and the entry state must be exclusively held by the current processor.
    unsafe { frame.copy_to_nonoverlapping(destination, 1) };
    destination
}

fn valid_address(address: usize, user: bool) -> bool {
    (address <= isize::MAX as usize) == user && hardware::mmu().is_valid_virtual_address(address)
}

/// # Safety
///
/// The entry state and initialized contexts must be exclusive to this processor with interrupts and extensions disabled. The switch function must use their declared layout and retain both stacks.
unsafe fn switch_context<F, C>(
    current: &ContextStorage,
    next: &ContextStorage,
    state: *mut EntryState,
    switch: unsafe extern "C" fn(*mut C, *const SavedContext<F, C>),
) -> Result<(), ExecutionError> {
    let current = pointer::<SavedContext<F, C>>(current)?;
    let next = pointer::<SavedContext<F, C>>(next)?;
    // SAFETY: The caller retains the entry state and both initialized context layouts.
    unsafe {
        activate(current, next, &mut *state, ContextStatus::Suspended)?;
        switch(core::ptr::addr_of_mut!((*current).continuation), next);
    }
    Ok(())
}

/// # Safety
///
/// The entry state and initialized contexts must be exclusive to this processor with interrupts and extensions disabled. The switch function must use their declared layout and retain both stacks.
unsafe fn switch_current_context<F, C>(
    next: ContextTarget,
    state: *mut EntryState,
    switch: unsafe extern "C" fn(*mut C, *const SavedContext<F, C>),
) -> Result<(), ExecutionError> {
    let next = pointer_from::<SavedContext<F, C>>(next.address(), next.layout())?;
    // SAFETY: The caller retains the entry state and both initialized context layouts.
    unsafe {
        let current: *mut SavedContext<F, C> = (*state).context.cast();
        activate(current, next, &mut *state, ContextStatus::Suspended)?;
        switch(core::ptr::addr_of_mut!((*current).continuation), next);
    }
    Ok(())
}

/// # Safety
///
/// The entry state and initialized contexts must be exclusive to this processor with interrupts and extensions disabled. The restore function must use their declared layout, and the target stack must remain mapped.
unsafe fn restore_context<F, C>(
    current: &ContextStorage,
    next: &ContextStorage,
    state: *mut EntryState,
    restore: unsafe extern "C" fn(*const SavedContext<F, C>) -> !,
) -> Result<Infallible, ExecutionError> {
    let current = pointer::<SavedContext<F, C>>(current)?;
    let next = pointer::<SavedContext<F, C>>(next)?;
    // SAFETY: The caller retains both initialized contexts and the target stack through restoration.
    unsafe {
        activate(current, next, &mut *state, ContextStatus::Retired)?;
        restore(next)
    }
}

fn decode_registers(
    groups: &[RegisterWrite<'_>],
    mut general: abi::register::General,
    size: impl Fn(u64) -> Result<usize, ExecutionError>,
) -> Result<
    (
        abi::register::General,
        bool,
        Option<abi::register::ScalarFloat>,
    ),
    ExecutionError,
> {
    let mut general_written = false;
    let mut floating = None;
    for group in groups {
        let layout = size(group.group)?;
        if group.bytes.len() != layout {
            return Err(ExecutionError::InvalidState);
        }
        if group.group == abi::register::GENERAL {
            if general_written {
                return Err(ExecutionError::InvalidRegisterGroup);
            }
            general = abi::register::General::decode(
                group
                    .bytes
                    .try_into()
                    .map_err(|_| ExecutionError::InvalidState)?,
            );
            general_written = true;
        } else {
            if floating.is_some() {
                return Err(ExecutionError::InvalidRegisterGroup);
            }
            floating = Some(
                abi::register::ScalarFloat::decode(group.bytes)
                    .map_err(|_| ExecutionError::InvalidState)?,
            );
        }
    }
    Ok((general, general_written, floating))
}
