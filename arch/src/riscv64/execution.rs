// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use core::{
    arch::{asm, naked_asm},
    mem::offset_of,
    sync::atomic::Ordering,
};

use kernel::hardware::{
    cpu::{Cpu, InterruptState},
    execution::{ContextStart, ExecutionError},
};

use super::{
    cpu::CPU,
    trap::{self, TrapFrame},
};
use crate::{
    execution::{
        ExecutionArch, ExecutionBackend, FPU_OWNER, FloatingState, SavedContext, claim_floating,
        floating_ptr, flush_floating,
    },
    trap::EntryState,
};

const SIE: usize = 1 << 1;
const SPIE: usize = 1 << 5;
const SPP: usize = 1 << 8;
const VS: usize = 3 << 9;
const FS: usize = 3 << 13;
const FS_CLEAN: usize = 2 << 13;
const SUM: usize = 1 << 18;
const MXR: usize = 1 << 19;

crate::declare_hardware!(
    static EXECUTION: ExecutionBackend<RiscvArch> = ExecutionBackend::new()
        => kernel::hardware::execution::bind
);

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

struct RiscvArch;

impl ExecutionArch for RiscvArch {
    type Frame = TrapFrame;
    type Continuation = KernelContinuation;

    const FLOAT_REGISTER_SIZE: usize = abi::register::ScalarFloat::RISCV_SIZE;
    const PC_ALIGNMENT: usize = 2;
    const SP_REG: usize = 2;
    const TP_REG: usize = 4;
    const ARG_REG: usize = 10;

    const SAVE_FLOATING: unsafe extern "C" fn(*mut FloatingState) = save_floating;
    const SWITCH: unsafe extern "C" fn(*mut KernelContinuation, *const Context) = switch;
    const RESTORE: unsafe extern "C" fn(*const Context) -> ! = restore;

    fn trap_state() -> *mut EntryState {
        core::ptr::addr_of_mut!(trap::STATE)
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

    fn is_user_frame(frame: &TrapFrame) -> bool {
        frame.status & SPP == 0
    }

    fn frame_pc(frame: &TrapFrame) -> usize {
        frame.pc
    }

    fn set_frame_pc(frame: &mut TrapFrame, pc: usize) {
        frame.pc = pc;
    }

    fn frame_registers(frame: &TrapFrame) -> &[usize; 32] {
        &frame.registers
    }

    fn frame_registers_mut(frame: &mut TrapFrame) -> &mut [usize; 32] {
        &mut frame.registers
    }

    fn validate_floating(floating: &abi::register::ScalarFloat) -> Result<(), ExecutionError> {
        if floating.control & !0xff != 0
            || floating.control >> 5 > 4
            || floating.conditions != [0; 8]
        {
            return Err(ExecutionError::InvalidState);
        }
        Ok(())
    }

    fn clear_frame_floating(frame: &mut TrapFrame) {
        frame.status &= !FS;
    }

    fn init_context(
        destination: *mut Context,
        start: ContextStart,
    ) -> (TrapFrame, KernelContinuation) {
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
        (frame, continuation)
    }
}

// Traps installed before the first execution context still preserve privileged FPU use.
static mut KERNEL_FLOATING: FloatingState = FloatingState::new();

pub(super) fn capture_floating(frame: *mut TrapFrame) {
    // SAFETY: The entry has disabled interrupts and floating point; the frame and installed context belong exclusively to this processor.
    unsafe {
        let state = &*core::ptr::addr_of!(trap::STATE);
        let context = state.context.cast::<Context>();
        if (*frame).status & SPP == 0 {
            if !context.is_null() {
                let fp = floating_ptr(context);
                if FPU_OWNER.load(Ordering::Relaxed) == fp as u64 {
                    (*fp).dirty |= (*frame).status & FS == FS;
                }
            }
        } else if (*frame).status & FS != 0 {
            save_floating(core::ptr::addr_of_mut!(KERNEL_FLOATING));
        }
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
            claim_floating(context, save_floating, restore_floating);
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
                FPU_OWNER.load(Ordering::Relaxed) == floating_ptr(ctx) as u64
            };
            (*frame).status = ((*frame).status & !FS) | if owner { FS_CLEAN } else { 0 };
        } else if (*frame).status & FS != 0 {
            flush_floating(save_floating);
            restore_floating(core::ptr::addr_of!(KERNEL_FLOATING));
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
