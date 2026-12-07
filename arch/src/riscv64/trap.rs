// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use core::{
    arch::{asm, naked_asm},
    mem::{offset_of, size_of},
};

use kernel::{
    hardware::{
        cpu::{Cpu, InterruptState},
        execution::ExecutionError,
        trap::{Handler, TrapControl, TrapError},
    },
    memory::VirtRange,
    trap::{ExceptionClass, FaultAccess, Trap, TrapEvent, TrapOrigin, TrapOutcome},
};

use super::{boot::EARLY_CONSOLE, cpu::CPU, execution};
use crate::trap::{EMERGENCY_STACK_SIZE, EmergencyStack, EntryReason, EntryState, STACK_HEADROOM};

crate::declare_hardware!(static TRAP: RiscvTrap = RiscvTrap => kernel::hardware::trap::bind);

static mut STATE: EntryState = EntryState::new();
static mut EMERGENCY_STACK: EmergencyStack = EmergencyStack([0; EMERGENCY_STACK_SIZE]);

pub(super) fn state_ptr() -> *mut EntryState {
    core::ptr::addr_of_mut!(STATE)
}

/// # Safety
///
/// The entry state must be exclusively held by the current processor with interrupts disabled.
pub(super) unsafe fn active_context<T>() -> *mut T {
    // SAFETY: The caller guarantees exclusive processor access with interrupts disabled.
    unsafe { (*core::ptr::addr_of!(STATE)).context.cast() }
}

/// # Safety
///
/// The entry state must be exclusively held by the current processor with interrupts disabled.
pub(super) unsafe fn check_entry_state() -> Result<(), ExecutionError> {
    // SAFETY: The caller guarantees exclusive processor access with interrupts disabled.
    let state = unsafe { &*core::ptr::addr_of!(STATE) };
    if state.handler.is_none() {
        return Err(ExecutionError::NotInstalled);
    }
    if state.active > 1 {
        return Err(ExecutionError::InvalidState);
    }
    Ok(())
}

#[repr(C, align(16))]
pub(super) struct TrapFrame {
    pub(super) registers: [usize; 32],
    pub(super) pc: usize,
    pub(super) status: usize,
    pub(super) cause: usize,
    pub(super) address: usize,
    pub(super) reason: EntryReason,
}

struct RiscvTrap;

impl TrapControl for RiscvTrap {
    fn install(&self, stack: VirtRange, handler: Handler) -> Result<(), TrapError> {
        if CPU.interrupt_state() != InterruptState::Disabled {
            return Err(TrapError::InterruptsEnabled);
        }
        // SAFETY: The current processor must exclusively own the entry state and install it with interrupts disabled.
        let state = unsafe { &mut *core::ptr::addr_of_mut!(STATE) };
        if state.handler.is_some() {
            return Err(TrapError::AlreadyInstalled);
        }
        state.set_stack(stack, size_of::<TrapFrame>())?;
        state.emergency_top = core::ptr::addr_of!(EMERGENCY_STACK) as usize + EMERGENCY_STACK_SIZE;
        state.handler = Some(handler);
        // SAFETY: The entry, its static state, and the stack must remain mapped, and the current processor must exclusively own sscratch.
        unsafe {
            asm!(
                "mv {tp}, tp",
                "mv {gp}, gp",
                tp = out(reg) state.kernel_tp,
                gp = out(reg) state.kernel_gp,
                options(nomem, nostack),
            );
            asm!(
                "csrw sscratch, {state}",
                "csrw stvec, {entry}",
                state = in(reg) core::ptr::addr_of!(STATE),
                entry = in(reg) entry as *const () as usize,
                options(nostack),
            );
        }
        Ok(())
    }

    fn set_stack(&self, stack: VirtRange) -> Result<(), TrapError> {
        if CPU.interrupt_state() != InterruptState::Disabled {
            return Err(TrapError::InterruptsEnabled);
        }
        // SAFETY: The current processor must exclusively own the entry state, and local interrupts must be disabled.
        let state = unsafe { &mut *core::ptr::addr_of_mut!(STATE) };
        if state.handler.is_none() {
            return Err(TrapError::NotInstalled);
        }
        state.set_stack(stack, size_of::<TrapFrame>())
    }
}

// REFERENCE: https://docs.riscv.org/reference/isa/priv/supervisor.html

/// # Safety
///
/// sscratch must point to the current processor's resident entry state, and the entry code and emergency stack must always be accessible.
#[unsafe(naked)]
extern "C" fn entry() -> ! {
    naked_asm!(
        ".balign 4",
        "csrrw t0, sscratch, t0",
        "sd t1, {scratch}+8(t0)",
        "sd t2, {scratch}+16(t0)",
        "sd t3, {scratch}+24(t0)",
        "csrr t1, sscratch",
        "sd t1, {scratch}(t0)",
        "csrw sscratch, t0",
        "ld t1, {active}(t0)",
        "li t2, 2",
        "beq t1, t2, 9f",
        "bnez t1, 6f",
        "csrr t1, sstatus",
        "andi t1, t1, 256",
        "beqz t1, 2f",
        "csrr t1, scause",
        "bgez t1, 4f",
        "mv t1, sp",
        "j 3f",
        "2:",
        "ld t1, {end}(t0)",
        "3:",
        "andi t2, t1, 15",
        "bnez t2, 5f",
        "ld t2, {end}(t0)",
        "bgtu t1, t2, 5f",
        "ld t2, {start}(t0)",
        "bltu t1, t2, 5f",
        "sub t2, t1, t2",
        "li t3, {minimum}",
        "bltu t2, t3, 5f",
        "li t2, 1",
        "sd t2, {active}(t0)",
        "li t3, {normal}",
        // A running context begins with its permanent trap frame. Keep t1 as the handler stack.
        "ld t2, {context}(t0)",
        "bnez t2, 8f",
        "j 7f",
        "4:",
        "li t3, {kernel_exception}",
        "j 11f",
        "5:",
        "li t3, {invalid_stack}",
        "j 11f",
        "6:",
        "li t3, {reentrant}",
        "11:",
        "ld t1, {emergency}(t0)",
        "li t2, 2",
        "sd t2, {active}(t0)",
        "7:",
        "addi t1, t1, -{frame_size}",
        "mv t2, t1",
        "8:",
        "sd sp, 16(t2)",
        "mv sp, t1",
        "sd t3, {reason}(t2)",
        "tail {save_frame}",
        "9:",
        "tail {double_fault}",
        context = const offset_of!(EntryState, context),
        start = const offset_of!(EntryState, stack_start),
        end = const offset_of!(EntryState, stack_end),
        active = const offset_of!(EntryState, active),
        emergency = const offset_of!(EntryState, emergency_top),
        scratch = const offset_of!(EntryState, scratch),
        frame_size = const size_of::<TrapFrame>(),
        minimum = const size_of::<TrapFrame>() + STACK_HEADROOM,
        reason = const offset_of!(TrapFrame, reason),
        normal = const EntryReason::Normal as usize,
        kernel_exception = const EntryReason::KernelException as usize,
        invalid_stack = const EntryReason::InvalidStack as usize,
        reentrant = const EntryReason::Reentrant as usize,
        save_frame = sym save_frame,
        double_fault = sym double_fault,
    );
}

#[unsafe(naked)]
extern "C" fn save_frame() -> ! {
    naked_asm!(
        "sd zero, 0(t2)",
        "sd ra, 8(t2)",
        "sd gp, 24(t2)",
        "sd tp, 32(t2)",
        "sd s0, 64(t2)",
        "sd s1, 72(t2)",
        "sd a0, 80(t2)",
        "sd a1, 88(t2)",
        "sd a2, 96(t2)",
        "sd a3, 104(t2)",
        "sd a4, 112(t2)",
        "sd a5, 120(t2)",
        "sd a6, 128(t2)",
        "sd a7, 136(t2)",
        "sd s2, 144(t2)",
        "sd s3, 152(t2)",
        "sd s4, 160(t2)",
        "sd s5, 168(t2)",
        "sd s6, 176(t2)",
        "sd s7, 184(t2)",
        "sd s8, 192(t2)",
        "sd s9, 200(t2)",
        "sd s10, 208(t2)",
        "sd s11, 216(t2)",
        "sd t4, 232(t2)",
        "sd t5, 240(t2)",
        "sd t6, 248(t2)",
        "ld t1, {scratch}(t0)",
        "sd t1, 40(t2)",
        "ld t1, {scratch}+8(t0)",
        "sd t1, 48(t2)",
        "ld t1, {scratch}+16(t0)",
        "sd t1, 56(t2)",
        "ld t1, {scratch}+24(t0)",
        "sd t1, 224(t2)",
        "csrr t1, sepc",
        "sd t1, {pc}(t2)",
        "csrr t1, sstatus",
        "sd t1, {status}(t2)",
        "csrr t1, scause",
        "sd t1, {cause}(t2)",
        "csrr t1, stval",
        "sd t1, {address}(t2)",
        "ld tp, {tp}(t0)",
        "ld gp, {gp}(t0)",
        "li t1, 0x6000",
        "csrc sstatus, t1",
        "mv a0, t2",
        "call {handle}",
        "csrr t0, sscratch",
        "sd zero, {active}(t0)",
        "mv sp, a0",
        "tail {restore}",
        active = const offset_of!(EntryState, active),
        scratch = const offset_of!(EntryState, scratch),
        tp = const offset_of!(EntryState, kernel_tp),
        gp = const offset_of!(EntryState, kernel_gp),
        pc = const offset_of!(TrapFrame, pc),
        status = const offset_of!(TrapFrame, status),
        cause = const offset_of!(TrapFrame, cause),
        address = const offset_of!(TrapFrame, address),
        handle = sym handle,
        restore = sym execution::restore_frame,
    );
}

#[unsafe(naked)]
extern "C" fn double_fault() -> ! {
    naked_asm!("csrci sstatus, 2", "2:", "wfi", "j 2b");
}

extern "C" fn handle(frame: *mut TrapFrame) -> *const TrapFrame {
    execution::capture_floating(frame);
    // SAFETY: frame must be the valid frame of the current entry.
    let (trap, reason) = unsafe { ((*frame).decode(), (*frame).reason) };
    if reason == EntryReason::Normal {
        if execution::handle_floating(frame) {
            return resume(frame);
        }
        // SAFETY: STATE must already be installed, and local interrupts must be disabled during access.
        let handler = unsafe { (*core::ptr::addr_of!(STATE)).handler }.unwrap();
        match handler(&trap) {
            TrapOutcome::Resume => return resume(frame),
            TrapOutcome::Return { status, values } => {
                if let TrapEvent::Syscall { successor, .. } = trap.event {
                    // SAFETY: After the handler returns, the frame must still be exclusively owned by the current entry.
                    let frame = unsafe { &mut *frame };
                    frame.registers[10..13].copy_from_slice(&[status, values[0], values[1]]);
                    frame.pc = successor;
                    return resume(frame);
                }
            }
            TrapOutcome::Stop => {}
        }
    }
    // SAFETY: Before stopping, the frame must still be exclusively owned by the current entry.
    let frame = unsafe { &*frame };
    EARLY_CONSOLE.emergency_write(format_args!(
        "\nFATAL TRAP: {:?} at {:#x}: {:?}\nsp={:#x} cause={:#x} entry={:?}\n",
        trap.origin, trap.pc, trap.event, frame.registers[2], frame.cause, frame.reason,
    ));
    CPU.halt()
}

fn resume(frame: *mut TrapFrame) -> *const TrapFrame {
    execution::prepare_return(frame);
    frame
}

impl TrapFrame {
    fn decode(&self) -> Trap {
        let origin = if self.status & (1 << 8) == 0 {
            TrapOrigin::User
        } else {
            TrapOrigin::Kernel
        };
        let event = if self.cause >> (usize::BITS - 1) != 0 {
            match self.cause & isize::MAX as usize {
                1 => TrapEvent::SoftwareInterrupt,
                5 => TrapEvent::TimerInterrupt,
                9 => TrapEvent::ExternalInterrupt,
                _ => TrapEvent::OtherInterrupt,
            }
        } else {
            self.exception(origin)
        };
        Trap {
            origin,
            pc: self.pc,
            event,
        }
    }

    fn exception(&self, origin: TrapOrigin) -> TrapEvent {
        match self.cause {
            8 if origin == TrapOrigin::User => TrapEvent::Syscall {
                handle: self.registers[17],
                arguments: self.registers[10..16].try_into().unwrap(),
                successor: self.pc + 4,
            },
            12 | 13 | 15 => TrapEvent::PageFault {
                address: self.address,
                access: match self.cause {
                    12 => FaultAccess::Execute,
                    13 => FaultAccess::Read,
                    _ => FaultAccess::Write,
                },
            },
            2 => TrapEvent::IllegalInstruction {
                instruction: u32::try_from(self.address).ok().filter(|word| *word != 0),
            },
            _ => TrapEvent::OtherException {
                class: match self.cause {
                    0 | 4 | 6 => ExceptionClass::MisalignedAddress,
                    1 | 5 | 7 => ExceptionClass::AccessFault,
                    3 => ExceptionClass::Breakpoint,
                    _ => ExceptionClass::Unknown,
                },
                address: match self.cause {
                    0 | 1 | 4..=7 => Some(self.address),
                    _ => None,
                },
            },
        }
    }
}
