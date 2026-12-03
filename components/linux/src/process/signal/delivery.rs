// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Handoff between signals and forwarded user traps.

use super::{Action, Info, KILL, NODEFER, RESETHAND, STOP, bit, frame, ignored};
use crate::{
    Error, ExitStatus,
    process::{Process, namespace::ChildChange},
    syscall::Context,
};

pub fn next(process: &Process<'_>, index: usize) -> Option<(Info, Action)> {
    loop {
        let thread = process.threads[index].signals.borrow();
        let signals = process.signals.borrow();
        let pending = thread.pending.mask() | signals.pending.mask();
        if pending == 0 {
            return None;
        }
        let mask = if signals.stopped {
            bit(KILL)
        } else {
            !thread.mask
        };
        if pending & mask == 0 {
            return None;
        }
        let mask = if pending & bit(KILL) != 0 {
            bit(KILL)
        } else {
            mask
        };
        let info = thread
            .pending
            .first(mask)
            .or_else(|| signals.pending.first(mask))?;
        let action = signals.actions[usize::from(info.number) - 1];
        drop(signals);
        drop(thread);
        if ignored(info.number, action)
            || action.handler == 0
                && matches!(info.number, 20..=22)
                && process
                    .namespace
                    .orphaned(process.namespace.group(process.pid))
        {
            take(process, index, info.number);
        } else {
            return Some((info, action));
        }
    }
}

fn take(process: &Process<'_>, index: usize, number: u8) {
    if process.threads[index]
        .signals
        .borrow_mut()
        .pending
        .take(bit(number))
        .is_none()
    {
        process.signals.borrow_mut().pending.take(bit(number));
    }
}

pub fn terminate(process: &mut Process<'_>, signal: u8) -> Result<(), Error> {
    let status = ExitStatus { code: 0, signal };
    process.terminate_threads(status.encode())?;
    process.group_status = Some(status);
    Ok(())
}

fn stop(process: &Process<'_>, signal: u8) {
    if !process.signals.borrow().stopped {
        process.signals.borrow_mut().stopped = true;
        process
            .namespace
            .change(process.pid, ChildChange::Stopped(signal));
    }
}

pub fn poll(process: &mut Process<'_>, index: usize) -> Result<bool, Error> {
    if let Some(vfork) = process.threads[index].vfork.clone() {
        if !vfork.done() {
            return Ok(false);
        }
        let child = vfork.child();
        process.threads[index].vfork = None;
        let context = process.threads[index]
            .held
            .take()
            .ok_or(Error::Runtime(runtime::Error::Protocol))?;
        context.complete(process, index, Ok(child))?;
        return Ok(true);
    }
    let selected = next(process, index);
    if let Some((info, action)) = selected {
        if info.number == KILL || action.handler == 0 && !matches!(info.number, STOP | 20 | 21 | 22)
        {
            take(process, index, info.number);
            terminate(process, info.number)?;
            return Ok(true);
        }
        if action.handler == 0 && matches!(info.number, STOP | 20 | 21 | 22) {
            take(process, index, info.number);
            stop(process, info.number);
            return Ok(true);
        }
    }
    let stopped = process.signals.borrow().stopped;
    if !stopped && let Some(context) = process.threads[index].held.take() {
        resume(process, index, context)?;
        return Ok(true);
    }
    if (stopped || selected.is_some())
        && process.threads[index].pending.is_none()
        && process.threads[index].held.is_none()
        && process.threads[index].next_enter.is_some()
    {
        return deliver_paused(process, index);
    }
    Ok(false)
}

fn deliver_paused(process: &mut Process<'_>, index: usize) -> Result<bool, Error> {
    let context = materialize_paused(process, index)?;
    resume(process, index, context)?;
    Ok(true)
}

fn materialize_paused(process: &mut Process<'_>, index: usize) -> Result<Context, Error> {
    let enter = process.threads[index]
        .next_enter
        .take()
        .ok_or(Error::Runtime(runtime::Error::Protocol))?;
    let info = process.threads[index]
        .last_info
        .unwrap_or(runtime::trap::TrapInfo {
            thread: 0,
            kind: runtime::trap::TrapInfo::INTERRUPTED,
            pc: 0,
            successor: 0,
            detail: 0,
            address: 0,
            active_groups: runtime::register::FLOAT_ACTIVE,
        });
    let state = match enter {
        crate::process::EnterMode::Full(state) => *state,
        crate::process::EnterMode::Reply(value) => {
            let mut state = process.threads[index].restricted.read_general()?;
            let register = match process.machine {
                crate::elf::Machine::Riscv64 => 10,
                crate::elf::Machine::LoongArch64 => 4,
            };
            state.pc = info.successor as usize;
            state.registers[register] = value as usize;
            state
        }
        crate::process::EnterMode::Resume => process.threads[index].restricted.read_general()?,
    };
    Ok(Context::from_restricted(process.machine, info, state))
}

pub fn resume(process: &mut Process<'_>, index: usize, mut context: Context) -> Result<(), Error> {
    process.address_space.synchronize_files()?;
    if process.signals.borrow().stopped {
        process.threads[index].held = Some(context);
        return Ok(());
    }
    if let Some((info, action)) = next(process, index) {
        take(process, index, info.number);
        if action.handler == 0 {
            if matches!(info.number, STOP | 20 | 21 | 22) {
                stop(process, info.number);
                process.threads[index].held = Some(context);
                return Ok(());
            }
            return terminate(process, info.number);
        }
        if install(process, index, &mut context, info, action).is_err() {
            return terminate(process, 11);
        }
    } else {
        restore_mask(process, index);
    }
    process.threads[index].next_enter = Some(context.into_enter_mode());
    Ok(())
}

pub fn restore_mask(process: &Process<'_>, index: usize) {
    let mut signals = process.threads[index].signals.borrow_mut();
    if let Some(mask) = signals.suspended_mask.take() {
        signals.mask = mask;
    }
}

fn install(
    process: &mut Process<'_>,
    index: usize,
    context: &mut Context,
    info: Info,
    action: Action,
) -> Result<(), runtime::Error> {
    context.dirty_full_regs = true;
    let loaded_floating = context.state.floating.is_none();
    process.threads[index].load_floating(&mut context.state, &context.info)?;
    let trampoline = if let Some(address) = process.signal_return {
        address
    } else {
        let address = process
            .address_space
            .map_code(&frame::trampoline(process.machine))?;
        process.signal_return = Some(address);
        address
    };
    let mut thread = process.threads[index].signals.borrow_mut();
    let mask = thread.suspended_mask.take().unwrap_or(thread.mask);
    frame::install(
        &process.address_space,
        process.machine,
        &mut context.state,
        frame::Delivery {
            info,
            action,
            mask,
            altstack: thread.altstack,
            trampoline,
        },
    )
    .map_err(|_| runtime::Error::Kernel(runtime::KernelError::BadAddress))?;
    // Installation only changes general registers; freshly queried FLOAT still matches the native state.
    if loaded_floating {
        context.state.floating = None;
    }
    let frame = frame::stack_pointer(process.machine, &context.state);
    thread
        .restart_frames
        .retain(|(address, _)| *address != frame);
    if let Some(restart) = thread.restart.take() {
        thread
            .restart_frames
            .try_reserve(1)
            .map_err(|_| runtime::Error::Kernel(runtime::KernelError::NoMemory))?;
        thread.restart_frames.push((frame, restart));
    }
    thread.mask |= action.mask
        | if action.flags & NODEFER == 0 {
            bit(info.number)
        } else {
            0
        };
    if action.flags & RESETHAND != 0 {
        process.signals.borrow_mut().actions[usize::from(info.number) - 1] = Action::default();
    }
    Ok(())
}

pub fn fault(process: &mut Process<'_>, index: usize, mut context: Context) -> Result<(), Error> {
    let info = fault_info(&process.address_space, &context.info);
    let action = process.signals.borrow().actions[usize::from(info.number) - 1];
    if action.handler <= 1 || process.threads[index].signals.borrow().mask & bit(info.number) != 0 {
        return terminate(process, info.number);
    }
    if install(process, index, &mut context, info, action).is_err() {
        return terminate(process, 11);
    }
    resume(process, index, context)
}

// REFERENCE: https://man7.org/linux/man-pages/man7/signal.7.html
const SIGILL: u8 = 4;
const SIGTRAP: u8 = 5;
const SIGBUS: u8 = 7;
const SIGFPE: u8 = 8;
const SIGSEGV: u8 = 11;

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/asm-generic/siginfo.h?h=v6.12
const ILL_ILLOPC: i32 = 1;
const ILL_PRVOPC: i32 = 5;
const TRAP_BRKPT: i32 = 1;
const FPE_INTDIV: i32 = 1;
const BUS_ADRALN: i32 = 1;
const BUS_ADRERR: i32 = 2;
const SEGV_MAPERR: i32 = 1;
const SEGV_ACCERR: i32 = 2;
const SEGV_BNDERR: i32 = 3;

fn fault_info(space: &crate::memory::AddressSpace, trap: &runtime::trap::TrapInfo) -> Info {
    use runtime::trap::TrapInfo;
    let address = trap.address as usize;
    let (number, code, address) = match trap.kind {
        TrapInfo::ILLEGAL_INSTRUCTION => (SIGILL, ILL_ILLOPC, trap.pc as usize),
        TrapInfo::PAGE_FAULT if space.bus_fault(address, trap.detail) => {
            (SIGBUS, BUS_ADRERR, address)
        }
        TrapInfo::PAGE_FAULT => {
            let mapped = space.contains(address);
            (
                SIGSEGV,
                if mapped { SEGV_ACCERR } else { SEGV_MAPERR },
                address,
            )
        }
        TrapInfo::EXCEPTION => exception(trap.detail, trap.pc as usize, address),
        _ => (SIGSEGV, SEGV_MAPERR, address),
    };
    Info {
        number,
        code,
        address,
        sender: 0,
        uid: 0,
        value: 0,
    }
}

fn exception(detail: u64, pc: usize, address: usize) -> (u8, i32, usize) {
    use runtime::trap::ExceptionClass;
    match ExceptionClass::from_raw(detail) {
        Some(ExceptionClass::Breakpoint) => (SIGTRAP, TRAP_BRKPT, pc),
        // The class does not distinguish integer and floating-point errors; report integer division by zero.
        Some(ExceptionClass::Arithmetic) => (SIGFPE, FPE_INTDIV, pc),
        Some(ExceptionClass::MisalignedAddress) => (SIGBUS, BUS_ADRALN, address),
        Some(ExceptionClass::AccessFault) => (SIGSEGV, SEGV_ACCERR, address),
        Some(ExceptionClass::BoundsCheck) => (SIGSEGV, SEGV_BNDERR, address),
        Some(ExceptionClass::Privilege) => (SIGILL, ILL_PRVOPC, pc),
        Some(ExceptionClass::Unknown) | None => (SIGSEGV, SEGV_MAPERR, address),
    }
}
