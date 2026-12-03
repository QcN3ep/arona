// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use core::{
    alloc::Layout,
    arch::{asm, naked_asm},
    convert::Infallible,
    mem::{offset_of, size_of},
    sync::atomic::Ordering,
};

use kernel::hardware::{
    cpu::{Cpu, InterruptState},
    execution::{
        ContextStart, ContextStorage, ContextTarget, Execution, ExecutionError, FPU_OWNER,
        FloatingState, RegisterWrite, UserEntry,
    },
};

use super::{
    cpu::CPU,
    trap::{self, TrapFrame},
};
use crate::execution::{
    ContextStatus, EntryContext, SavedContext, capture_frame, pointer, validate_user_access,
    validate_user_entry,
};

crate::declare_hardware!(static EXECUTION: LoongArchExecution = LoongArchExecution => kernel::hardware::execution::bind);

type Context = SavedContext<TrapFrame, KernelContinuation>;

#[derive(Default)]
#[repr(C)]
struct KernelContinuation {
    ra: usize,
    tp: usize,
    sp: usize,
    r21: usize,
    fp: usize,
    saved: [usize; 9],
}

struct LoongArchExecution;

fn user_entry_from_registers(
    general: &abi::register::General,
) -> Result<UserEntry, ExecutionError> {
    if general.registers[0] != 0 {
        return Err(ExecutionError::InvalidState);
    }
    validate_user_entry(
        UserEntry {
            pc: general.pc as usize,
            stack_pointer: general.registers[3] as usize,
            thread_pointer: general.registers[2] as usize,
            argument: general.registers[4] as usize,
        },
        4,
    )
}

impl Execution for LoongArchExecution {
    fn context_layout(&self) -> Layout {
        Layout::new::<Context>()
    }

    fn register_groups(&self) -> &'static [u64] {
        &[abi::register::GENERAL, abi::register::FLOAT]
    }

    fn register_size(&self, group: u64) -> Result<usize, ExecutionError> {
        let byte_length = match group {
            abi::register::GENERAL => abi::register::General::SIZE,
            abi::register::FLOAT => abi::register::ScalarFloat::LOONGARCH_SIZE,
            _ => return Err(ExecutionError::InvalidRegisterGroup),
        };
        Ok(byte_length)
    }

    fn active_register_groups(&self, storage: &ContextStorage) -> Result<u64, ExecutionError> {
        check_environment()?;
        let context = user_context(storage)?;
        // SAFETY: The context is retained on this processor with interrupts disabled.
        let used = unsafe { (*crate::execution::floating_ptr(context)).used };
        Ok(abi::register::GENERAL_ACTIVE | if used { abi::register::FLOAT_ACTIVE } else { 0 })
    }

    fn user_entry(&self, storage: &ContextStorage) -> Result<UserEntry, ExecutionError> {
        check_environment()?;
        let context = user_context(storage)?;
        // SAFETY: The context is exclusively held on this processor with interrupts disabled.
        let frame = unsafe { &(*context).frame };
        user_entry_from_registers(&abi::register::General {
            pc: frame.pc as u64,
            registers: frame.registers.map(|register| register as u64),
        })
    }

    fn read_registers(
        &self,
        storage: &ContextStorage,
        group: u64,
        output: &mut [u8],
    ) -> Result<(), ExecutionError> {
        check_environment()?;
        let layout = self.register_size(group)?;
        if output.len() != layout {
            return Err(ExecutionError::InvalidState);
        }
        let context = user_context(storage)?;
        // SAFETY: The context is exclusively held on this processor with interrupts disabled.
        let frame = unsafe { &(*context).frame };
        if group == abi::register::GENERAL {
            output.copy_from_slice(
                &abi::register::General {
                    pc: frame.pc as u64,
                    registers: frame.registers.map(|register| register as u64),
                }
                .encode(),
            );
        } else {
            // SAFETY: The owner and target are live contexts on this processor with interrupts and floating point disabled.
            unsafe { crate::execution::sync_floating(context, save_floating) };
            // SAFETY: The scalar state is initialized independently of whether this context has used the FPU.
            let state = unsafe { &*crate::execution::floating_ptr(context) };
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
        check_environment()?;
        if groups.len() > self.register_groups().len() {
            return Err(ExecutionError::InvalidRegisterGroup);
        }
        let context = user_context(storage)?;
        // SAFETY: The context is exclusively held on this processor with interrupts disabled.
        let frame = unsafe { &mut (*context).frame };
        let (general, general_written, floating) = crate::execution::decode_registers(
            groups,
            abi::register::General {
                pc: frame.pc as u64,
                registers: frame.registers.map(|register| register as u64),
            },
            |group| self.register_size(group),
        )?;
        if let Some(floating) = &floating
            && (floating.control & !0x1f1f_031f != 0
                || floating.conditions.iter().any(|condition| *condition > 1))
        {
            return Err(ExecutionError::InvalidState);
        }
        let entry = user_entry_from_registers(&general)?;
        validate(entry)?;
        if general_written {
            frame.pc = general.pc as usize;
            frame.registers = general.registers.map(|register| register as usize);
        }
        if let Some(floating) = floating {
            // Invalidate resident registers only after the entire update has passed validation.
            // SAFETY: The context is exclusively held on this processor with interrupts disabled.
            let fp = unsafe { core::ptr::addr_of_mut!((*context).floating) };
            let _ = FPU_OWNER.compare_exchange(fp as u64, 0, Ordering::Relaxed, Ordering::Relaxed);
            // SAFETY: This context is exclusively held, and ownership has been revoked before replacing its saved scalar state.
            unsafe {
                (*context).floating = FloatingState {
                    registers: floating.registers,
                    control: floating.control as usize,
                    conditions: floating.conditions,
                    dirty: false,
                    used: true,
                };
            }
            frame.extensions &= !1;
        }
        Ok(())
    }

    fn set_syscall_return(
        &self,
        storage: &ContextStorage,
        successor: usize,
        value: u64,
    ) -> Result<(), ExecutionError> {
        check_environment()?;
        let context = user_context(storage)?;
        // SAFETY: The context is exclusively held on this processor with interrupts disabled.
        let frame = unsafe { &mut (*context).frame };
        validate_user_entry(
            UserEntry {
                pc: successor,
                stack_pointer: frame.registers[3],
                thread_pointer: frame.registers[2],
                argument: value as usize,
            },
            4,
        )?;
        frame.pc = successor;
        frame.registers[4] = value as usize;
        Ok(())
    }

    fn initialize(
        &self,
        storage: &ContextStorage,
        start: ContextStart,
    ) -> Result<(), ExecutionError> {
        check_environment()?;
        let destination = pointer::<Context>(storage)?;
        // SAFETY: The entry state must be exclusively owned by the current processor while interrupts are disabled.
        let state = unsafe { &mut *core::ptr::addr_of_mut!(trap::STATE) };
        if matches!(start, ContextStart::Current) && !state.context.is_null() {
            return Err(ExecutionError::InvalidState);
        }
        let entry = EntryContext::initial(start, size_of::<TrapFrame>(), 4)?;
        let tp: usize;
        // SAFETY: The current processor must follow the kernel ABI.
        unsafe {
            asm!("move {}, $tp", out(reg) tp, options(nomem, nostack));
        }
        let mut frame = TrapFrame {
            registers: [0; 32],
            pc: 0,
            status: 0,
            cause: 0,
            address: 0,
            instruction: 0,
            interrupt_mask: 0,
            extensions: 0,
            reason: crate::trap::EntryReason::Normal,
        };
        let mut continuation = KernelContinuation {
            tp,
            ..KernelContinuation::default()
        };
        match start {
            ContextStart::Current => {}
            ContextStart::Kernel {
                stack,
                entry,
                argument,
            } => {
                continuation.ra = start_kernel as *const () as usize;
                continuation.sp = stack.end;
                continuation.saved[0] = entry as usize;
                continuation.saved[1] = argument;
            }
            ContextStart::User { stack, entry } => {
                continuation.ra = start_user as *const () as usize;
                continuation.sp = stack.end;
                continuation.saved[0] = destination as usize;
                frame.pc = entry.pc;
                frame.status = 3 | (1 << 2);
                frame.registers[2] = entry.thread_pointer;
                frame.registers[3] = entry.stack_pointer;
                frame.registers[4] = entry.argument;
            }
            ContextStart::Restricted => {
                frame.status = 3 | (1 << 2);
            }
        }
        // SAFETY: `destination` must be stable storage exclusively owned by this context and allocated according to the declared layout.
        unsafe {
            destination.write(Context {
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
        check_environment()?;
        // SAFETY: The owner is retained by its Context, with interrupts and floating point disabled on this processor.
        unsafe { crate::execution::flush_floating::<TrapFrame, KernelContinuation>(save_floating) };
        Ok(())
    }

    fn retire_context(&self, storage: &ContextStorage) {
        let context = match pointer::<Context>(storage) {
            Ok(c) => c,
            Err(_) => return,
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
        check_environment()?;
        let context = user_context(storage)?;
        let general = abi::register::General::decode(bytes);
        user_entry_from_registers(&general)?;
        // SAFETY: The context is exclusively held on this processor with interrupts disabled.
        unsafe {
            (*context).frame.pc = general.pc as usize;
            (*context).frame.registers = general.registers.map(|r| r as usize);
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
        check_environment()?;
        let cur = user_context(current)?;
        let bak = pointer::<Context>(backup)?;
        let gst = pointer::<Context>(guest)?;
        // SAFETY: The pointers are valid and exclusive.
        unsafe {
            (*cur).frame.pc = successor;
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
        check_environment()?;
        let cur = user_context(current)?;
        let bak = pointer::<Context>(backup)?;
        let gst = pointer::<Context>(guest)?;
        // SAFETY: The pointers are valid and exclusive.
        unsafe {
            core::ptr::copy_nonoverlapping(&(*cur).frame, &mut (*gst).frame, 1);
            core::ptr::copy_nonoverlapping(&(*bak).frame, &mut (*cur).frame, 1);
            (*cur).frame.registers[4] = status;
            (*cur).frame.registers[5] = values[0];
            (*cur).frame.registers[6] = values[1];
            (*cur).active_floating = core::ptr::null_mut();
        }
        Ok(())
    }

    fn validate_switch(&self) -> Result<(), ExecutionError> {
        check_environment()
    }

    fn switch(
        &self,
        current: &ContextStorage,
        next: &ContextStorage,
    ) -> Result<(), ExecutionError> {
        check_environment()?;
        // SAFETY: The environment check excludes concurrent entry-state access; Execution retains both contexts and stacks.
        unsafe {
            crate::execution::switch_context(
                current,
                next,
                core::ptr::addr_of_mut!(trap::STATE),
                switch,
            )
        }
    }

    fn switch_current(&self, next: ContextTarget) -> Result<(), ExecutionError> {
        check_environment()?;
        // SAFETY: The current entry state identifies the initialized context, and the target storage remains alive.
        unsafe {
            crate::execution::switch_current_context(
                next,
                core::ptr::addr_of_mut!(trap::STATE),
                switch,
            )
        }
    }

    fn restore(
        &self,
        current: &ContextStorage,
        next: &ContextStorage,
    ) -> Result<Infallible, ExecutionError> {
        check_environment()?;
        // SAFETY: Execution retains both initialized contexts and the target stack through the non-returning restore.
        unsafe {
            crate::execution::restore_context(
                current,
                next,
                core::ptr::addr_of_mut!(trap::STATE),
                restore,
            )
        }
    }
}

fn user_context(storage: &ContextStorage) -> Result<*mut Context, ExecutionError> {
    let context = pointer::<Context>(storage)?;
    // SAFETY: The context and entry state must be exclusively owned by the current processor while interrupts are disabled.
    unsafe {
        validate_user_access(
            context,
            (*context).status,
            &*core::ptr::addr_of!(trap::STATE),
        )?;
        if (*context).frame.status & 3 != 3 {
            return Err(ExecutionError::InvalidState);
        }
    }
    Ok(context)
}

fn check_environment() -> Result<(), ExecutionError> {
    if CPU.interrupt_state() != InterruptState::Disabled {
        return Err(ExecutionError::InterruptsEnabled);
    }
    let extensions: usize;
    // SAFETY: The current processor must be allowed to read EUEN.
    unsafe {
        asm!("csrrd {}, 0x2", out(reg) extensions, options(nomem, nostack));
    }
    if extensions & 7 != 0 {
        return Err(ExecutionError::ExtensionsEnabled);
    }
    // SAFETY: The entry state must be exclusively owned by the current processor, and interrupts must be disabled during access.
    let state = unsafe { &*core::ptr::addr_of!(trap::STATE) };
    if state.handler.is_none() {
        return Err(ExecutionError::NotInstalled);
    }
    if state.active > 1 {
        return Err(ExecutionError::InvalidState);
    }
    Ok(())
}

// Traps installed before the first execution context still preserve privileged FPU use.
static mut KERNEL_FLOATING: FloatingState = FloatingState::new();

pub(super) extern "C" fn capture(frame: *mut TrapFrame) -> *mut TrapFrame {
    // SAFETY: The entry has disabled interrupts and floating point; the frame and installed context belong exclusively to this processor.
    unsafe {
        let state = &*core::ptr::addr_of!(trap::STATE);
        let context = state.context.cast::<Context>();
        if (*frame).status & 3 != 0 {
            if !context.is_null() {
                let fp = crate::execution::floating_ptr(context);
                if FPU_OWNER.load(Ordering::Relaxed) == fp as u64 {
                    (*fp).dirty |= (*frame).extensions & 1 != 0;
                }
            }
        } else if (*frame).extensions & 1 != 0 {
            let floating = if context.is_null() {
                core::ptr::addr_of_mut!(KERNEL_FLOATING)
            } else {
                crate::execution::floating_ptr(context)
            };
            save_floating(floating);
        }
        capture_frame(frame, state)
    }
}

pub(super) fn handle_floating(frame: *mut TrapFrame) -> bool {
    // SAFETY: The normal trap entry owns this frame and its live context, with interrupts and floating point disabled.
    unsafe {
        let context = (*core::ptr::addr_of!(trap::STATE))
            .context
            .cast::<Context>();
        if !context.is_null()
            && (*frame).status & 3 != 0
            && ((*frame).cause >> 16) & 0x3f == 15
            && (*frame).extensions & 1 == 0
        {
            // FPD belongs to lazy switching and must be consumed before TrapPort forwarding.
            crate::execution::claim_floating(context, save_floating, restore_floating);
            return true;
        }
    }
    false
}

pub(super) extern "C" fn prepare_return(frame: *mut TrapFrame) {
    // SAFETY: The current entry or initial user continuation owns this frame with interrupts disabled, and all resident scalar storage is live.
    unsafe {
        disable_floating();
        if (*frame).status & 3 != 0 {
            let context = (*core::ptr::addr_of!(trap::STATE)).context;
            let owner = !context.is_null() && {
                let ctx = context.cast::<Context>();
                FPU_OWNER.load(Ordering::Relaxed) == crate::execution::floating_ptr(ctx) as u64
            };
            (*frame).extensions = usize::from(owner);
        } else if (*frame).extensions & 1 != 0 {
            crate::execution::flush_floating::<TrapFrame, KernelContinuation>(save_floating);
            let context = (*core::ptr::addr_of!(trap::STATE))
                .context
                .cast::<Context>();
            let floating = if context.is_null() {
                core::ptr::addr_of!(KERNEL_FLOATING)
            } else {
                crate::execution::floating_ptr(context)
            };
            restore_floating(floating);
        }
    }
}

/// # Safety
///
/// Both contexts and their stacks must remain alive and mapped, and interrupts and floating point must be disabled.
#[unsafe(naked)]
unsafe extern "C" fn switch(_current: *mut KernelContinuation, _next: *const Context) {
    naked_asm!(
        "st.d $ra, $a0, 0",
        "st.d $tp, $a0, 8",
        "st.d $sp, $a0, 16",
        "st.d $r21, $a0, 24",
        "st.d $fp, $a0, 32",
        "st.d $s0, $a0, 40",
        "st.d $s1, $a0, 48",
        "st.d $s2, $a0, 56",
        "st.d $s3, $a0, 64",
        "st.d $s4, $a0, 72",
        "st.d $s5, $a0, 80",
        "st.d $s6, $a0, 88",
        "st.d $s7, $a0, 96",
        "st.d $s8, $a0, 104",
        "move $a0, $a1",
        "b {restore}",
        restore = sym restore,
    );
}

// REFERENCE: https://loongson.github.io/LoongArch-Documentation/LoongArch-Vol1-EN.html

/// # Safety
///
/// The target frame and its stack must be accessible, the entry state must already match the target, and interrupts and floating point must be disabled.
#[unsafe(naked)]
unsafe extern "C" fn restore(_next: *const Context) -> ! {
    naked_asm!(
        "li.w $t0, 2",
        "csrwr $t0, 0x60",
        "addi.d $a0, $a0, {continuation}",
        "ld.d $ra, $a0, 0",
        "ld.d $tp, $a0, 8",
        "ld.d $sp, $a0, 16",
        "ld.d $r21, $a0, 24",
        "ld.d $fp, $a0, 32",
        "ld.d $s0, $a0, 40",
        "ld.d $s1, $a0, 48",
        "ld.d $s2, $a0, 56",
        "ld.d $s3, $a0, 64",
        "ld.d $s4, $a0, 72",
        "ld.d $s5, $a0, 80",
        "ld.d $s6, $a0, 88",
        "ld.d $s7, $a0, 96",
        "ld.d $s8, $a0, 104",
        "jirl $zero, $ra, 0",
        continuation = const offset_of!(Context, continuation),
    );
}

#[unsafe(naked)]
extern "C" fn start_kernel() -> ! {
    naked_asm!("move $a0, $s1", "jirl $zero, $s0, 0",);
}

#[unsafe(naked)]
extern "C" fn start_user() -> ! {
    naked_asm!(
        "move $a0, $s0",
        "bl {prepare_return}",
        "move $sp, $s0",
        "move $a0, $sp",
        "b {restore}",
        restore = sym restore_frame,
        prepare_return = sym prepare_return,
    );
}

/// # Safety
///
/// Interrupts must be disabled, and no floating-point instructions may run until explicitly enabled.
unsafe fn disable_floating() {
    // SAFETY: The current processor permits privileged extension control.
    unsafe {
        asm!("csrxchg $zero, {}, 0x2", in(reg) 1usize, options(nomem, nostack));
    }
}

/// # Safety
///
/// The scalar state must be valid and exclusively held on this processor with interrupts and floating point disabled.
#[unsafe(naked)]
unsafe extern "C" fn save_floating(_state: *mut FloatingState) {
    naked_asm!(
        "addi.d $t0, $zero, 1",
        "csrxchg $t0, $t0, 0x2",
        "movfcsr2gr $t0, $fcsr0",
        "st.d $t0, $a0, {control}",
        "movcf2gr $t0, $fcc0",
        "st.b $t0, $a0, {conditions}+0",
        "movcf2gr $t0, $fcc1",
        "st.b $t0, $a0, {conditions}+1",
        "movcf2gr $t0, $fcc2",
        "st.b $t0, $a0, {conditions}+2",
        "movcf2gr $t0, $fcc3",
        "st.b $t0, $a0, {conditions}+3",
        "movcf2gr $t0, $fcc4",
        "st.b $t0, $a0, {conditions}+4",
        "movcf2gr $t0, $fcc5",
        "st.b $t0, $a0, {conditions}+5",
        "movcf2gr $t0, $fcc6",
        "st.b $t0, $a0, {conditions}+6",
        "movcf2gr $t0, $fcc7",
        "st.b $t0, $a0, {conditions}+7",
        "fst.d $f0, $a0, 0",
        "fst.d $f1, $a0, 8",
        "fst.d $f2, $a0, 16",
        "fst.d $f3, $a0, 24",
        "fst.d $f4, $a0, 32",
        "fst.d $f5, $a0, 40",
        "fst.d $f6, $a0, 48",
        "fst.d $f7, $a0, 56",
        "fst.d $f8, $a0, 64",
        "fst.d $f9, $a0, 72",
        "fst.d $f10, $a0, 80",
        "fst.d $f11, $a0, 88",
        "fst.d $f12, $a0, 96",
        "fst.d $f13, $a0, 104",
        "fst.d $f14, $a0, 112",
        "fst.d $f15, $a0, 120",
        "fst.d $f16, $a0, 128",
        "fst.d $f17, $a0, 136",
        "fst.d $f18, $a0, 144",
        "fst.d $f19, $a0, 152",
        "fst.d $f20, $a0, 160",
        "fst.d $f21, $a0, 168",
        "fst.d $f22, $a0, 176",
        "fst.d $f23, $a0, 184",
        "fst.d $f24, $a0, 192",
        "fst.d $f25, $a0, 200",
        "fst.d $f26, $a0, 208",
        "fst.d $f27, $a0, 216",
        "fst.d $f28, $a0, 224",
        "fst.d $f29, $a0, 232",
        "fst.d $f30, $a0, 240",
        "fst.d $f31, $a0, 248",
        "addi.d $t0, $zero, 1",
        "csrxchg $zero, $t0, 0x2",
        "jirl $zero, $ra, 0",
        control = const offset_of!(FloatingState, control),
        conditions = const offset_of!(FloatingState, conditions),
    );
}

/// # Safety
///
/// The scalar state must be valid and exclusively held on this processor with interrupts and floating point disabled.
#[unsafe(naked)]
unsafe extern "C" fn restore_floating(_state: *const FloatingState) {
    naked_asm!(
        "addi.d $t0, $zero, 1",
        "csrxchg $t0, $t0, 0x2",
        "ld.d $t0, $a0, {control}",
        "movgr2fcsr $fcsr0, $t0",
        "ld.bu $t0, $a0, {conditions}+0",
        "movgr2cf $fcc0, $t0",
        "ld.bu $t0, $a0, {conditions}+1",
        "movgr2cf $fcc1, $t0",
        "ld.bu $t0, $a0, {conditions}+2",
        "movgr2cf $fcc2, $t0",
        "ld.bu $t0, $a0, {conditions}+3",
        "movgr2cf $fcc3, $t0",
        "ld.bu $t0, $a0, {conditions}+4",
        "movgr2cf $fcc4, $t0",
        "ld.bu $t0, $a0, {conditions}+5",
        "movgr2cf $fcc5, $t0",
        "ld.bu $t0, $a0, {conditions}+6",
        "movgr2cf $fcc6, $t0",
        "ld.bu $t0, $a0, {conditions}+7",
        "movgr2cf $fcc7, $t0",
        "fld.d $f0, $a0, 0",
        "fld.d $f1, $a0, 8",
        "fld.d $f2, $a0, 16",
        "fld.d $f3, $a0, 24",
        "fld.d $f4, $a0, 32",
        "fld.d $f5, $a0, 40",
        "fld.d $f6, $a0, 48",
        "fld.d $f7, $a0, 56",
        "fld.d $f8, $a0, 64",
        "fld.d $f9, $a0, 72",
        "fld.d $f10, $a0, 80",
        "fld.d $f11, $a0, 88",
        "fld.d $f12, $a0, 96",
        "fld.d $f13, $a0, 104",
        "fld.d $f14, $a0, 112",
        "fld.d $f15, $a0, 120",
        "fld.d $f16, $a0, 128",
        "fld.d $f17, $a0, 136",
        "fld.d $f18, $a0, 144",
        "fld.d $f19, $a0, 152",
        "fld.d $f20, $a0, 160",
        "fld.d $f21, $a0, 168",
        "fld.d $f22, $a0, 176",
        "fld.d $f23, $a0, 184",
        "fld.d $f24, $a0, 192",
        "fld.d $f25, $a0, 200",
        "fld.d $f26, $a0, 208",
        "fld.d $f27, $a0, 216",
        "fld.d $f28, $a0, 224",
        "fld.d $f29, $a0, 232",
        "fld.d $f30, $a0, 240",
        "fld.d $f31, $a0, 248",
        "addi.d $t0, $zero, 1",
        "csrxchg $zero, $t0, 0x2",
        "jirl $zero, $ra, 0",
        control = const offset_of!(FloatingState, control),
        conditions = const offset_of!(FloatingState, conditions),
    );
}

/// # Safety
///
/// `sp` and the first argument must point to the same valid frame, the entry state must already match the target, and interrupts must be disabled.
#[unsafe(naked)]
pub(super) unsafe extern "C" fn restore_frame(_frame: &TrapFrame) -> ! {
    naked_asm!(
        // WCLLB writes 1 to clear LLBit while keeping KLO at 0.
        "li.w $t0, 2",
        "csrwr $t0, 0x60",
        "ld.d $t0, $sp, {extensions}",
        "csrwr $t0, 0x2",
        "ld.d $t0, $sp, {pc}",
        "csrwr $t0, 0x6",
        "ld.d $t0, $sp, {status}",
        "csrwr $t0, 0x1",
        "ld.d $r1, $sp, 8",
        "ld.d $r2, $sp, 16",
        "ld.d $r4, $sp, 32",
        "ld.d $r5, $sp, 40",
        "ld.d $r6, $sp, 48",
        "ld.d $r7, $sp, 56",
        "ld.d $r8, $sp, 64",
        "ld.d $r9, $sp, 72",
        "ld.d $r10, $sp, 80",
        "ld.d $r11, $sp, 88",
        "ld.d $r13, $sp, 104",
        "ld.d $r14, $sp, 112",
        "ld.d $r15, $sp, 120",
        "ld.d $r16, $sp, 128",
        "ld.d $r17, $sp, 136",
        "ld.d $r18, $sp, 144",
        "ld.d $r19, $sp, 152",
        "ld.d $r20, $sp, 160",
        "ld.d $r21, $sp, 168",
        "ld.d $r22, $sp, 176",
        "ld.d $r23, $sp, 184",
        "ld.d $r24, $sp, 192",
        "ld.d $r25, $sp, 200",
        "ld.d $r26, $sp, 208",
        "ld.d $r27, $sp, 216",
        "ld.d $r28, $sp, 224",
        "ld.d $r29, $sp, 232",
        "ld.d $r30, $sp, 240",
        "ld.d $r31, $sp, 248",
        "ld.d $t0, $sp, 96",
        "ld.d $sp, $sp, 24",
        "ertn",
        pc = const offset_of!(TrapFrame, pc),
        status = const offset_of!(TrapFrame, status),
        extensions = const offset_of!(TrapFrame, extensions),
    );
}
