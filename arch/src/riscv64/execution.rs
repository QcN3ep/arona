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

const SIE: usize = 1 << 1;
const SPIE: usize = 1 << 5;
const SPP: usize = 1 << 8;
const VS: usize = 3 << 9;
const FS: usize = 3 << 13;
const FS_CLEAN: usize = 2 << 13;
const SUM: usize = 1 << 18;
const MXR: usize = 1 << 19;

crate::declare_hardware!(static EXECUTION: RiscvExecution = RiscvExecution => kernel::hardware::execution::bind);

type Context = SavedContext<TrapFrame, KernelContinuation>;

#[derive(Default)]
#[repr(C)]
struct KernelContinuation {
    ra: usize,
    sp: usize,
    gp: usize,
    tp: usize,
    saved: [usize; 12],
}

struct RiscvExecution;

fn user_entry_from_registers(
    general: &abi::register::General,
) -> Result<UserEntry, ExecutionError> {
    if general.registers[0] != 0 {
        return Err(ExecutionError::InvalidState);
    }
    validate_user_entry(
        UserEntry {
            pc: general.pc as usize,
            stack_pointer: general.registers[2] as usize,
            thread_pointer: general.registers[4] as usize,
            argument: general.registers[10] as usize,
        },
        2,
    )
}

impl Execution for RiscvExecution {
    fn context_layout(&self) -> Layout {
        Layout::new::<Context>()
    }

    fn register_groups(&self) -> &'static [u64] {
        &[abi::register::GENERAL, abi::register::FLOAT]
    }

    fn register_size(&self, group: u64) -> Result<usize, ExecutionError> {
        let byte_length = match group {
            abi::register::GENERAL => abi::register::General::SIZE,
            abi::register::FLOAT => abi::register::ScalarFloat::RISCV_SIZE,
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
            && (floating.control & !0xff != 0
                || floating.control >> 5 > 4
                || floating.conditions != [0; 8])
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
            frame.status &= !FS;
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
                stack_pointer: frame.registers[2],
                thread_pointer: frame.registers[4],
                argument: value as usize,
            },
            2,
        )?;
        frame.pc = successor;
        frame.registers[10] = value as usize;
        Ok(())
    }

    fn initialize(
        &self,
        storage: &ContextStorage,
        start: ContextStart,
    ) -> Result<(), ExecutionError> {
        check_environment()?;
        let destination = pointer::<Context>(storage)?;
        // SAFETY: The entry state must be exclusively held by the current processor with interrupts disabled.
        let state = unsafe { &mut *core::ptr::addr_of_mut!(trap::STATE) };
        if matches!(start, ContextStart::Current) && !state.context.is_null() {
            return Err(ExecutionError::InvalidState);
        }
        let entry = EntryContext::initial(start, size_of::<TrapFrame>(), 2)?;
        let (status, gp, tp): (usize, usize, usize);
        // SAFETY: The current processor must allow reading the privileged status and kernel ABI registers.
        unsafe {
            asm!(
                "csrr {status}, sstatus",
                "mv {gp}, gp",
                "mv {tp}, tp",
                status = out(reg) status,
                gp = out(reg) gp,
                tp = out(reg) tp,
                options(nomem, nostack),
            );
        }
        let mut frame = TrapFrame {
            registers: [0; 32],
            pc: 0,
            status: (status & !(FS | VS | SIE | SPIE | SUM | MXR)) | SPP,
            cause: 0,
            address: 0,
            reason: crate::trap::EntryReason::Normal,
        };
        let mut continuation = KernelContinuation {
            gp,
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
                frame.status = (frame.status & !SPP) | SPIE;
                frame.pc = entry.pc;
                frame.registers[2] = entry.stack_pointer;
                frame.registers[4] = entry.thread_pointer;
                frame.registers[10] = entry.argument;
            }
            ContextStart::Restricted => {
                frame.status = (frame.status & !SPP) | SPIE;
            }
        }
        // SAFETY: destination must be stable storage exclusively owned by this context and allocated according to the declared layout.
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
            (*cur).frame.registers[10] = status;
            (*cur).frame.registers[11] = values[0];
            (*cur).frame.registers[12] = values[1];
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
    // SAFETY: The context and entry state must be exclusively held by the current processor with interrupts disabled.
    unsafe {
        validate_user_access(
            context,
            (*context).status,
            &*core::ptr::addr_of!(trap::STATE),
        )?;
        if (*context).frame.status & SPP != 0 {
            return Err(ExecutionError::InvalidState);
        }
    }
    Ok(context)
}

fn check_environment() -> Result<(), ExecutionError> {
    if CPU.interrupt_state() != InterruptState::Disabled {
        return Err(ExecutionError::InterruptsEnabled);
    }
    let status: usize;
    // SAFETY: The current processor must allow reading sstatus.
    unsafe {
        asm!("csrr {}, sstatus", out(reg) status, options(nomem, nostack));
    }
    if status & (FS | VS) != 0 {
        return Err(ExecutionError::ExtensionsEnabled);
    }
    // SAFETY: The entry state must be exclusively held by the current processor, and interrupts must be disabled during access.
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
        if (*frame).status & SPP == 0 {
            if !context.is_null() {
                let fp = crate::execution::floating_ptr(context);
                if FPU_OWNER.load(Ordering::Relaxed) == fp as u64 {
                    (*fp).dirty |= (*frame).status & FS == FS;
                }
            }
        } else if (*frame).status & FS != 0 {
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
            && (*frame).status & SPP == 0
            && (*frame).cause == 2
            && (*frame).status & FS == 0
        {
            // stval may omit the instruction. Retry once with FS enabled; a genuine illegal
            // instruction traps again with FS enabled and reaches the ordinary handler.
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
        if (*frame).status & SPP == 0 {
            let context = (*core::ptr::addr_of!(trap::STATE)).context;
            let owner = !context.is_null() && {
                let ctx = context.cast::<Context>();
                FPU_OWNER.load(Ordering::Relaxed) == crate::execution::floating_ptr(ctx) as u64
            };
            (*frame).status = ((*frame).status & !FS) | if owner { FS_CLEAN } else { 0 };
        } else if (*frame).status & FS != 0 {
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
        "sd ra, 0(a0)",
        "sd sp, 8(a0)",
        "sd gp, 16(a0)",
        "sd tp, 24(a0)",
        "sd s0, 32(a0)",
        "sd s1, 40(a0)",
        "sd s2, 48(a0)",
        "sd s3, 56(a0)",
        "sd s4, 64(a0)",
        "sd s5, 72(a0)",
        "sd s6, 80(a0)",
        "sd s7, 88(a0)",
        "sd s8, 96(a0)",
        "sd s9, 104(a0)",
        "sd s10, 112(a0)",
        "sd s11, 120(a0)",
        "mv a0, a1",
        "tail {restore}",
        restore = sym restore,
    );
}

// REFERENCE: https://docs.riscv.org/reference/isa/unpriv/zalrsc.html

/// # Safety
///
/// The target frame and its stack must be accessible, the entry state must already match the target, and interrupts and floating point must be disabled.
#[unsafe(naked)]
unsafe extern "C" fn restore(_next: *const Context) -> ! {
    naked_asm!(
        ".option push",
        ".option arch, +a",
        "sc.d zero, zero, (a0)",
        "addi a0, a0, {continuation}",
        "ld ra, 0(a0)",
        "ld sp, 8(a0)",
        "ld gp, 16(a0)",
        "ld tp, 24(a0)",
        "ld s0, 32(a0)",
        "ld s1, 40(a0)",
        "ld s2, 48(a0)",
        "ld s3, 56(a0)",
        "ld s4, 64(a0)",
        "ld s5, 72(a0)",
        "ld s6, 80(a0)",
        "ld s7, 88(a0)",
        "ld s8, 96(a0)",
        "ld s9, 104(a0)",
        "ld s10, 112(a0)",
        "ld s11, 120(a0)",
        "ret",
        ".option pop",
        continuation = const offset_of!(Context, continuation),
    );
}

#[unsafe(naked)]
extern "C" fn start_kernel() -> ! {
    naked_asm!("mv a0, s1", "jr s0",);
}

#[unsafe(naked)]
extern "C" fn start_user() -> ! {
    naked_asm!(
        "mv a0, s0",
        "call {prepare_return}",
        "mv sp, s0",
        "mv a0, sp",
        "tail {restore}",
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
        asm!("csrc sstatus, {}", in(reg) FS, options(nomem, nostack));
    }
}

/// # Safety
///
/// The scalar state must be valid and exclusively held on this processor with interrupts and floating point disabled.
#[unsafe(naked)]
unsafe extern "C" fn save_floating(_state: *mut FloatingState) {
    naked_asm!(
        ".option push",
        ".option arch, +f, +d",
        "li t0, 0x6000",
        "csrs sstatus, t0",
        "frcsr t0",
        "sd t0, {control}(a0)",
        "fsd f0, 0(a0)",
        "fsd f1, 8(a0)",
        "fsd f2, 16(a0)",
        "fsd f3, 24(a0)",
        "fsd f4, 32(a0)",
        "fsd f5, 40(a0)",
        "fsd f6, 48(a0)",
        "fsd f7, 56(a0)",
        "fsd f8, 64(a0)",
        "fsd f9, 72(a0)",
        "fsd f10, 80(a0)",
        "fsd f11, 88(a0)",
        "fsd f12, 96(a0)",
        "fsd f13, 104(a0)",
        "fsd f14, 112(a0)",
        "fsd f15, 120(a0)",
        "fsd f16, 128(a0)",
        "fsd f17, 136(a0)",
        "fsd f18, 144(a0)",
        "fsd f19, 152(a0)",
        "fsd f20, 160(a0)",
        "fsd f21, 168(a0)",
        "fsd f22, 176(a0)",
        "fsd f23, 184(a0)",
        "fsd f24, 192(a0)",
        "fsd f25, 200(a0)",
        "fsd f26, 208(a0)",
        "fsd f27, 216(a0)",
        "fsd f28, 224(a0)",
        "fsd f29, 232(a0)",
        "fsd f30, 240(a0)",
        "fsd f31, 248(a0)",
        "li t0, 0x6000",
        "csrc sstatus, t0",
        "ret",
        ".option pop",
        control = const offset_of!(FloatingState, control),
    );
}

/// # Safety
///
/// The scalar state must be valid and exclusively held on this processor with interrupts and floating point disabled.
#[unsafe(naked)]
unsafe extern "C" fn restore_floating(_state: *const FloatingState) {
    naked_asm!(
        ".option push",
        ".option arch, +f, +d",
        "li t0, 0x6000",
        "csrs sstatus, t0",
        "ld t0, {control}(a0)",
        "fscsr t0",
        "fld f0, 0(a0)",
        "fld f1, 8(a0)",
        "fld f2, 16(a0)",
        "fld f3, 24(a0)",
        "fld f4, 32(a0)",
        "fld f5, 40(a0)",
        "fld f6, 48(a0)",
        "fld f7, 56(a0)",
        "fld f8, 64(a0)",
        "fld f9, 72(a0)",
        "fld f10, 80(a0)",
        "fld f11, 88(a0)",
        "fld f12, 96(a0)",
        "fld f13, 104(a0)",
        "fld f14, 112(a0)",
        "fld f15, 120(a0)",
        "fld f16, 128(a0)",
        "fld f17, 136(a0)",
        "fld f18, 144(a0)",
        "fld f19, 152(a0)",
        "fld f20, 160(a0)",
        "fld f21, 168(a0)",
        "fld f22, 176(a0)",
        "fld f23, 184(a0)",
        "fld f24, 192(a0)",
        "fld f25, 200(a0)",
        "fld f26, 208(a0)",
        "fld f27, 216(a0)",
        "fld f28, 224(a0)",
        "fld f29, 232(a0)",
        "fld f30, 240(a0)",
        "fld f31, 248(a0)",
        "li t0, 0x6000",
        "csrc sstatus, t0",
        "ret",
        ".option pop",
        control = const offset_of!(FloatingState, control),
    );
}

/// # Safety
///
/// sp and the first argument must point to the same valid frame, the entry state must already match the target, and interrupts must be disabled.
#[unsafe(naked)]
pub(super) unsafe extern "C" fn restore_frame(_frame: &TrapFrame) -> ! {
    naked_asm!(
        ".option push",
        ".option arch, +a",
        // Clear the LR/SC reservation left by the previous context; the written x0 slot is always zero.
        "sc.d zero, zero, (sp)",
        "ld t0, {pc}(sp)",
        "csrw sepc, t0",
        "ld t0, {status}(sp)",
        "csrw sstatus, t0",
        "ld ra, 8(sp)",
        "ld gp, 24(sp)",
        "ld tp, 32(sp)",
        "ld t1, 48(sp)",
        "ld t2, 56(sp)",
        "ld s0, 64(sp)",
        "ld s1, 72(sp)",
        "ld a0, 80(sp)",
        "ld a1, 88(sp)",
        "ld a2, 96(sp)",
        "ld a3, 104(sp)",
        "ld a4, 112(sp)",
        "ld a5, 120(sp)",
        "ld a6, 128(sp)",
        "ld a7, 136(sp)",
        "ld s2, 144(sp)",
        "ld s3, 152(sp)",
        "ld s4, 160(sp)",
        "ld s5, 168(sp)",
        "ld s6, 176(sp)",
        "ld s7, 184(sp)",
        "ld s8, 192(sp)",
        "ld s9, 200(sp)",
        "ld s10, 208(sp)",
        "ld s11, 216(sp)",
        "ld t3, 224(sp)",
        "ld t4, 232(sp)",
        "ld t5, 240(sp)",
        "ld t6, 248(sp)",
        "ld t0, 40(sp)",
        "ld sp, 16(sp)",
        "sret",
        ".option pop",
        pc = const offset_of!(TrapFrame, pc),
        status = const offset_of!(TrapFrame, status),
    );
}
