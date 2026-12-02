// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux syscall dispatch and asynchronous completion.

pub(crate) mod abi;

/// Linux `AT_FDCWD`, the directory descriptor value used for relative paths.
pub(crate) const AT_FDCWD: usize = (-100i32) as usize;

/// Returns whether `raw` represents `AT_FDCWD`, including 32-bit unsigned `0xffff_ff9c`.
pub(crate) fn is_at_fdcwd(raw: usize) -> bool {
    raw as i32 == -100
}
pub(crate) mod file;
mod memory;
pub(crate) mod mqueue;
mod process;
mod rusage;
mod shm;
mod signal;
pub(crate) mod socket;
mod system;
mod wait;

use alloc::boxed::Box;
use runtime::trap::{Trap, UserState};

use crate::{Error, elf::Machine, process::Process};

use abi::{ENOSYS, SyscallResult};

pub(crate) struct Context {
    machine: Machine,
    pub(crate) trap: runtime::trap::TrapHandle,
    pub(crate) state: UserState,
    pub(crate) dirty_full_regs: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct Restart {
    arguments: [usize; 6],
    deadline: (u64, bool),
}

pub(crate) struct Pending<'a> {
    context: Box<Context>,
    operation: Operation<'a>,
}

enum Outcome<'a> {
    Complete(SyscallResult),
    Pending(Operation<'a>),
    Vfork {
        wait: alloc::rc::Rc<crate::process::Vfork>,
    },
    Terminated,
    Restored,
    Restart,
}

enum Operation<'a> {
    Exec(Box<process::exec::Pending<'a>>),
    WaitChild(process::wait::Pending),
    Futex(process::futex::Pending),
    Signal(signal::Pending),
    File(file::Pending<'a>),
    Socket(socket::Pending<'a>),
    Memory(memory::Pending<'a>),
    System(system::Pending),
    Mqueue(mqueue::Pending<'a>),
}

impl<'a> Operation<'a> {
    fn needs_broad_poll(&self) -> bool {
        match self {
            Self::File(operation) => operation.needs_broad_poll(),
            Self::Signal(_) | Self::Socket(_) | Self::Mqueue(_) => true,
            Self::WaitChild(_)
            | Self::Futex(_)
            | Self::Exec(_)
            | Self::Memory(_)
            | Self::System(_) => false,
        }
    }

    fn waits<'b>(&'b self, items: &mut alloc::vec::Vec<runtime::ipc::WaitItem<'b>>) {
        match self {
            Self::Exec(operation) => {
                if let Some(call) = operation.call() {
                    items.push(runtime::ipc::WaitItem::new(call, runtime::ipc::READABLE));
                }
            }
            Self::WaitChild(_) => {}
            Self::Signal(operation) => operation.waits(items),
            Self::Futex(operation) => operation.waits(items),
            Self::File(operation) => operation.waits(items),
            Self::Socket(operation) => operation.waits(items),
            Self::System(operation) => operation.waits(items),
            Self::Mqueue(operation) => operation.waits(items),
            Self::Memory(operation) => {
                if let Some(call) = operation.call() {
                    items.push(runtime::ipc::WaitItem::new(call, runtime::ipc::READABLE));
                }
            }
        }
    }
    /// Earliest deadline among the operations that wait for another service.
    fn deadline(&self) -> Option<u64> {
        match self {
            Self::Memory(operation) => operation.deadline(),
            Self::Futex(futex) => futex.deadline(),
            Self::Signal(signal) => signal.deadline(),
            Self::File(file) => file.deadline(),
            Self::Socket(socket) => socket.deadline(),
            Self::System(system) => system.deadline(),
            Self::Mqueue(mqueue) => mqueue.deadline(),
            Self::WaitChild(_) | Self::Exec(_) => None,
        }
    }

    fn poll(
        &mut self,
        process: &mut Process<'a>,
        index: usize,
        files: &fs::Client<'a>,
        services: &crate::Services<'a>,
    ) -> Option<SyscallResult> {
        match self {
            Self::Exec(_) => unreachable!(),
            Self::WaitChild(operation) => operation.poll(process),
            Self::Signal(operation) => operation.poll(process, index),
            Self::Futex(operation) => operation.poll(process),
            Self::File(operation) => operation.poll(process, index, files, services),
            Self::Socket(operation) => operation.poll(process),
            Self::System(operation) => operation.poll(process, services),
            Self::Mqueue(operation) => operation.poll(process),
            Self::Memory(operation) => operation.poll(process),
        }
    }
}

pub(crate) fn dispatch<'a>(
    process: &mut Process<'a>,
    index: usize,
    trap: Trap,
    files: &fs::Client<'a>,
    services: &crate::Services<'a>,
) -> Result<bool, Error> {
    let mut context = Context::from_trap(process.machine, trap)?;
    context.dirty_full_regs = false;
    let outcome = decode(process, index, &mut context, files, services)?;
    finish(process, index, context, outcome)
}

fn decode<'a>(
    process: &mut Process<'a>,
    index: usize,
    context: &mut Context,
    files: &fs::Client<'a>,
    services: &crate::Services<'a>,
) -> Result<Outcome<'a>, Error> {
    let (number, arguments) = context.machine.syscall(&context.state);
    if !matches!(number, abi::FUTEX | abi::RT_SIGRETURN) {
        process.threads[index].signals.borrow_mut().restart = None;
    }
    if let Err(error) = signal::temporary_mask(process, index, number, arguments) {
        return Ok(Outcome::Complete(Err(error)));
    }
    if let Some(outcome) = signal::dispatch(process, index, context, number, arguments) {
        return Ok(outcome);
    }
    if let Some(outcome) = socket::dispatch(process, services, number, arguments) {
        return Ok(outcome);
    }
    if let Some(outcome) = mqueue::dispatch(process, services, number, arguments) {
        return Ok(outcome);
    }
    if let Some(outcome) = file::dispatch(process, index, files, services, number, arguments) {
        return Ok(outcome);
    }
    if let Some(outcome) = system::dispatch(process, index, services, number, arguments) {
        return Ok(outcome);
    }
    if let Some(outcome) = process::dispatch(process, index, context, number, arguments, services) {
        return Ok(outcome);
    }
    Ok(match number {
        abi::EXECVE => process::exec::start(process, files, arguments),
        abi::EXIT => process::exit(process, index, arguments[0])?,
        abi::EXIT_GROUP => process::exit_group(process, arguments[0])?,
        abi::BRK => Outcome::Complete(Ok(process
            .address_space
            .brk(arguments[0], process.limits.address_space())?)),
        abi::MMAP => memory::mmap(process, arguments),
        abi::MADVISE => Outcome::Complete(memory::madvise(&process.address_space, arguments)),
        abi::MUNMAP => {
            let result = memory::munmap(&process.address_space, arguments[0], arguments[1]);
            if result.is_ok() {
                process
                    .detach_shared_range(arguments[0], arguments[0].saturating_add(arguments[1]));
            }
            Outcome::Complete(result)
        }
        abi::MREMAP => {
            let result = memory::mremap(&process.address_space, arguments);
            if let Ok(destination) = result {
                if destination != arguments[0]
                    && let Some(mut attach) = process.attaches.remove(&arguments[0])
                {
                    attach.mapped_length = arguments[2]
                        .checked_next_multiple_of(crate::elf::PAGE_SIZE)
                        .unwrap_or(attach.mapped_length);
                    process.attaches.insert(destination, attach);
                }
                process
                    .detach_shared_range(arguments[0], arguments[0].saturating_add(arguments[1]));
            }
            Outcome::Complete(result)
        }
        abi::MPROTECT => Outcome::Complete(memory::mprotect(
            &process.address_space,
            arguments[0],
            arguments[1],
            arguments[2],
        )),
        abi::MSYNC => Outcome::Complete(memory::msync(
            &process.address_space,
            arguments[0],
            arguments[1],
            arguments[2],
        )),
        abi::SHMGET | abi::SHMAT | abi::SHMDT | abi::SHMCTL => {
            Outcome::Complete(shm::dispatch(process, number, arguments))
        }
        _ => Outcome::Complete(Err(ENOSYS)),
    })
}

fn finish<'a>(
    process: &mut Process<'a>,
    index: usize,
    context: Context,
    outcome: Outcome<'a>,
) -> Result<bool, Error> {
    let result = match outcome {
        Outcome::Complete(result) => context.complete(process, index, result),
        Outcome::Restored => crate::process::signal::delivery::resume(process, index, context),
        Outcome::Restart => {
            if crate::process::signal::delivery::next(process, index).is_some_and(|(_, action)| {
                action.handler != 0 && action.flags & crate::process::signal::RESTART == 0
            }) {
                context.complete(process, index, Err(abi::EINTR))
            } else {
                crate::process::signal::delivery::resume(process, index, context)
            }
        }
        Outcome::Pending(operation) => {
            process.waits_dirty = true;
            process.threads[index].pending = Some(Pending {
                context: Box::new(context),
                operation,
            });
            return Ok(true);
        }
        Outcome::Vfork { wait } => {
            process.waits_dirty = true;
            // The parent thread resumes only after the child execs or exits.
            process.threads[index].vfork = Some(wait);
            process.threads[index].held = Some(context);
            Ok(())
        }
        Outcome::Terminated => Ok(()),
    };
    result.map(|()| false)
}

pub(crate) fn poll<'a>(
    process: &mut Process<'a>,
    index: usize,
    files: &fs::Client<'a>,
    services: &crate::Services<'a>,
) -> Result<bool, Error> {
    let Some(mut pending) = process.threads[index].pending.take() else {
        return Ok(false);
    };
    let selected = crate::process::signal::delivery::next(process, index);
    if let Some((_, action)) = selected
        && let Some((restartable, result)) = pending.operation.interrupt(process)
    {
        let restart = match &pending.operation {
            Operation::Futex(futex) => futex.restart_info(),
            _ => None,
        };
        let context = *pending.context;
        drop(pending.operation);
        if restartable && action.flags & crate::process::signal::RESTART != 0 {
            let arguments = context.machine.syscall(&context.state).1;
            process.threads[index].signals.borrow_mut().restart = restart.map(|deadline| Restart {
                arguments,
                deadline,
            });
            crate::process::signal::delivery::resume(process, index, context)?;
        } else {
            context.complete(process, index, result)?;
        }
        return Ok(true);
    }
    if let Operation::Exec(exec) = &mut pending.operation {
        match exec.poll(process, index, files, services) {
            None => {
                process.threads[index].pending = Some(pending);
                return Ok(false);
            }
            Some(Err(error)) => (*pending.context).complete(process, index, Err(error))?,
            Some(Ok(())) => {}
        }
        return Ok(true);
    }
    let Some(result) = pending.operation.poll(process, index, files, services) else {
        let mut progress =
            selected.is_none() && crate::process::signal::delivery::next(process, index).is_some();
        if let Operation::Socket(socket) = &mut pending.operation {
            progress |= socket.take_progress();
        }
        process.threads[index].pending = Some(pending);
        return Ok(progress);
    };
    (*pending.context).complete(process, index, result)?;
    Ok(true)
}

impl Pending<'_> {
    pub fn needs_broad_poll(&self) -> bool {
        self.operation.needs_broad_poll()
    }

    pub fn waits<'b>(&'b self, items: &mut alloc::vec::Vec<runtime::ipc::WaitItem<'b>>) {
        self.operation.waits(items);
    }

    pub fn deadline(&self) -> Option<u64> {
        self.operation.deadline()
    }
}

impl Context {
    pub(crate) fn from_trap(machine: Machine, trap: Trap) -> Result<Self, Error> {
        let (trap, state) = trap.into_state()?;
        Ok(Self {
            machine,
            trap,
            state,
            dirty_full_regs: true,
        })
    }

    fn syscall_reply(&self) -> Option<u64> {
        if self.dirty_full_regs
            || self.state.floating.is_some()
            || self.trap.info.kind != runtime::trap::TrapInfo::SYSCALL
            || self.state.pc != self.trap.info.successor as usize
        {
            return None;
        }
        let register = match self.machine {
            Machine::Riscv64 => 10,
            Machine::LoongArch64 => 4,
        };
        Some(self.state.registers[register] as u64)
    }

    pub(crate) fn resume(&mut self) -> Result<(), runtime::Error> {
        if let Some(value) = self.syscall_reply() {
            self.trap.reply(value)
        } else {
            self.trap.resume(&self.state)
        }
    }

    pub(crate) fn resume_and_wait(
        &mut self,
        receiver: &mut runtime::trap::Receiver,
        mode: runtime::ipc::WaitMode,
    ) -> Result<Trap, runtime::Error> {
        if let Some(value) = self.syscall_reply() {
            receiver.reply_handle_and_wait(&mut self.trap, value, mode)
        } else {
            receiver.resume_handle_and_wait(&mut self.trap, &self.state, mode)
        }
    }

    pub(crate) fn complete(
        mut self,
        process: &mut Process<'_>,
        index: usize,
        result: SyscallResult,
    ) -> Result<(), Error> {
        let (number, arguments) = self.machine.syscall(&self.state);
        let suppress_sigpipe = (number == abi::SENDTO && arguments[3] & 0x4000 != 0)
            || (number == abi::SENDMSG && arguments[2] & 0x4000 != 0);
        if matches!(result, Err(error) if error == abi::EPIPE) && !suppress_sigpipe {
            process.threads[index]
                .signals
                .borrow_mut()
                .pending
                .push(crate::process::signal::Info {
                    number: 13,
                    code: 0,
                    sender: process.pid,
                    uid: process.credentials.uid,
                    address: 0,
                    value: 0,
                })
                .map_err(|_| Error::NoMemory)?;
        }
        self.machine
            .complete(&mut self.state, self.trap.info.successor as usize, result);
        crate::process::signal::delivery::resume(process, index, self)
    }
}

impl Operation<'_> {
    fn interrupt(&mut self, process: &Process<'_>) -> Option<(bool, SyscallResult)> {
        let result = match self {
            Self::WaitChild(_) | Self::Futex(_) => return Some((true, Err(abi::EINTR))),
            Self::Exec(_) | Self::Signal(_) => return Some((false, Err(abi::EINTR))),
            Self::File(file) => return file.interrupt(process),
            Self::Socket(socket) => return socket.interrupt(),
            Self::System(system) => system.interrupt(process)?,
            Self::Mqueue(_) => return Some((false, Err(abi::EINTR))),
            Self::Memory(_) => return None,
        };
        Some((false, result))
    }
}
