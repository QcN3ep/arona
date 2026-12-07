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

crate::declare_hardware!(
    static EXECUTION: ExecutionBackend<LoongArchArch> = ExecutionBackend::new()
        => kernel::hardware::execution::bind
);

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

struct LoongArchArch;

impl ExecutionArch for LoongArchArch {
    type Frame = TrapFrame;
    type Continuation = KernelContinuation;

    const FLOAT_REGISTER_SIZE: usize = abi::register::ScalarFloat::LOONGARCH_SIZE;
    const PC_ALIGNMENT: usize = 4;
    const SP_REG: usize = 3;
    const TP_REG: usize = 2;
    const ARG_REG: usize = 4;

    const SAVE_FLOATING: unsafe extern "C" fn(*mut FloatingState) = save_floating;
    const SWITCH: unsafe extern "C" fn(*mut KernelContinuation, *const Context) = switch;
    const RESTORE: unsafe extern "C" fn(*const Context) -> ! = restore;

    fn trap_state() -> *mut EntryState {
        trap::state_ptr()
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
        // SAFETY: The entry state must be exclusively held by the current processor, and interrupts must be disabled during access.
        unsafe { trap::check_entry_state() }
    }

    fn is_user_frame(frame: &TrapFrame) -> bool {
        frame.status & 3 == 3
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
        if floating.control & !0x1f1f_031f != 0
            || floating.conditions.iter().any(|condition| *condition > 1)
        {
            return Err(ExecutionError::InvalidState);
        }
        Ok(())
    }

    fn clear_frame_floating(frame: &mut TrapFrame) {
        frame.extensions &= !1;
    }

    fn init_context(
        destination: *mut Context,
        start: ContextStart,
    ) -> (TrapFrame, KernelContinuation) {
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
        (frame, continuation)
    }
}

// Traps installed before the first execution context still preserve privileged FPU use.
static mut KERNEL_FLOATING: FloatingState = FloatingState::new();

pub(super) extern "C" fn capture(frame: *mut TrapFrame) -> *mut TrapFrame {
    // SAFETY: The entry has disabled interrupts and floating point; the frame and installed context belong exclusively to this processor.
    unsafe {
        let context = trap::active_context::<Context>();
        if (*frame).status & 3 != 0 {
            if !context.is_null() {
                let fp = floating_ptr(context);
                if FPU_OWNER.load(Ordering::Relaxed) == fp as u64 {
                    (*fp).dirty |= (*frame).extensions & 1 != 0;
                }
            }
        } else if (*frame).extensions & 1 != 0 {
            save_floating(core::ptr::addr_of_mut!(KERNEL_FLOATING));
        }
        capture_frame(frame)
    }
}

/// # Safety
///
/// `frame` must be the valid frame of the current entry, and the active context must be null or point to exclusive context storage beginning with `TrapFrame`.
unsafe fn capture_frame(frame: *mut TrapFrame) -> *mut TrapFrame {
    // SAFETY: The entry state is exclusively held by the current processor with interrupts disabled.
    let active = unsafe { trap::is_normal_active() };
    // SAFETY: The entry state is exclusively held by the current processor with interrupts disabled.
    let destination = unsafe { trap::active_context::<TrapFrame>() };
    if !active || destination.is_null() {
        return frame;
    }
    // SAFETY: Both frames must be valid and non-overlapping, and the entry state must be exclusively held by the current processor.
    unsafe { frame.copy_to_nonoverlapping(destination, 1) };
    destination
}

pub(super) fn handle_floating(frame: *mut TrapFrame) -> bool {
    // SAFETY: The normal trap entry owns this frame and its live context, with interrupts and floating point disabled.
    unsafe {
        let context = trap::active_context::<Context>();
        if !context.is_null()
            && (*frame).status & 3 != 0
            && ((*frame).cause >> 16) & 0x3f == 15
            && (*frame).extensions & 1 == 0
        {
            // FPD belongs to lazy switching and must be consumed before TrapPort forwarding.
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
        if (*frame).status & 3 != 0 {
            let context = trap::active_context::<Context>();
            let owner = !context.is_null()
                && FPU_OWNER.load(Ordering::Relaxed) == floating_ptr(context) as u64;
            (*frame).extensions = usize::from(owner);
        } else if (*frame).extensions & 1 != 0 {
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
