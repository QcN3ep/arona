// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Terminal input and terminal ioctl.

use super::{Buffer, O_CLOEXEC, Pending, buffer::IoVectors, fd, outcome};
use crate::{
    file::{
        Descriptor, O_NONBLOCK, OpenFileDescription,
        terminal::{Side, Terminal},
    },
    process::{Process, terminal::Access},
    syscall::{
        Outcome,
        abi::{
            EAGAIN, EBADF, EFAULT, EINVAL, EIO, EMFILE, ENOENT, ENOTTY, ESPIPE, Errno,
            SyscallResult,
        },
    },
};
use alloc::{rc::Rc, vec::Vec};

pub(in crate::syscall) struct Read<'a> {
    description: Rc<OpenFileDescription<'a>>,
    buffers: IoVectors,
    tid: usize,
    deadline: Option<super::super::wait::Deadline>,
    mode: Option<ReadMode>,
    received: u64,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ReadMode {
    Canonical,
    Raw { minimum: u8, time: u8 },
}

pub(super) fn read<'a>(
    process: &Process<'a>,
    index: usize,
    raw: usize,
    buffer: Buffer,
) -> Outcome<'a> {
    outcome((|| {
        let description = Rc::clone(&process.files.get(fd(raw)?).ok_or(EBADF)?.description);
        let flags = description.flags();
        if flags & 3 == 1 || description.path_only() {
            return Err(EBADF);
        }
        Ok(Pending::Terminal(Read {
            description,
            buffers: buffer.import(process)?,
            tid: process.threads[index].tid,
            deadline: None,
            mode: None,
            received: 0,
        }))
    })())
}

pub(super) fn write_output<'a>(
    process: &Process<'a>,
    index: usize,
    raw: usize,
    buffer: Buffer,
    offset: Option<usize>,
) -> Outcome<'a> {
    let operation = (|| {
        let description = Rc::clone(&process.files.get(fd(raw)?).ok_or(EBADF)?.description);
        if description.flags() & 3 == 0 {
            return Err(EBADF);
        }
        if offset.is_some() {
            return Err(ESPIPE);
        }
        let OpenFileDescription::Terminal { terminal, .. } = description.as_ref() else {
            unreachable!()
        };
        if !terminal.is_master()
            && !process.namespace.terminal_access(
                process.pid,
                process.threads[index].tid,
                terminal,
                Access::Write,
            )?
        {
            return Ok(Outcome::Restart);
        }
        let input = buffer
            .import(process)?
            .gather(process, devmgr::uart::MAX_BYTES)?;
        if input.is_empty() {
            return Ok(Outcome::Complete(Ok(0)));
        }
        if terminal.is_pty() {
            return Ok(outcome(Ok(Pending::TerminalWrite(Write {
                description,
                bytes: input,
            }))));
        }
        if terminal.stopped() {
            if description.flags() & O_NONBLOCK != 0 {
                return Err(EAGAIN);
            }
            return Ok(outcome(Ok(Pending::TerminalOutput(Output {
                terminal: Rc::clone(terminal),
                input,
                request: None,
                consumed: 0,
            }))));
        }
        let (bytes, consumed) = terminal.output(&input);
        Ok(outcome(Ok(Pending::Output {
            request: terminal
                .uart_output()
                .start_write(&bytes)
                .map_err(|_| EIO)?,
            consumed,
            _description: description,
        })))
    })();
    operation.unwrap_or_else(|error| Outcome::Complete(Err(error)))
}

/// A terminal write stopped by output flow control; it submits once output resumes.
pub(in crate::syscall) struct Output {
    terminal: Rc<Terminal>,
    input: Vec<u8>,
    request: Option<devmgr::device::Pending<usize, usize>>,
    consumed: usize,
}

impl Output {
    pub fn call(&self) -> Option<&runtime::Handle<runtime::Call>> {
        Some(self.request.as_ref()?.call())
    }

    /// The service registers one resume wait per terminal, so a stopped write waits on
    /// nothing itself. Once the write is submitted it can no longer be interrupted,
    /// like an ordinary terminal write.
    pub fn interrupt(&self) -> Option<(bool, SyscallResult)> {
        if self.request.is_none() {
            return Some((true, Err(super::super::abi::EINTR)));
        }
        None
    }

    pub fn poll(&mut self) -> Option<SyscallResult> {
        if self.request.is_none() {
            if self.terminal.stopped() {
                return None;
            }
            let (bytes, consumed) = self.terminal.output(&self.input);
            self.consumed = consumed;
            let request = match self.terminal.uart_output().start_write(&bytes) {
                Ok(request) => request,
                Err(_) => return Some(Err(EIO)),
            };
            self.request = Some(request);
        }
        match self.request.as_mut().unwrap().try_complete() {
            Err(devmgr::Error::Runtime(runtime::Error::Kernel(
                runtime::KernelError::WouldBlock,
            ))) => None,
            Err(_) => Some(Err(EIO)),
            Ok(_) => Some(Ok(self.consumed)),
        }
    }
}

impl Read<'_> {
    pub fn poll(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        if self.buffers.total_length() == 0 {
            return Some(Ok(0));
        }
        let OpenFileDescription::Terminal { terminal, .. } = self.description.as_ref() else {
            unreachable!()
        };
        let terminal = Rc::clone(terminal);
        if !terminal.is_master() {
            match process
                .namespace
                .terminal_access(process.pid, self.tid, &terminal, Access::Read)
            {
                Ok(true) => {}
                Ok(false) => return None,
                Err(error) => return Some(Err(error)),
            }
        }
        let nonblocking = self.description.flags() & O_NONBLOCK != 0;
        let settings = terminal.termios();
        let mode = if settings[12] & 2 != 0 {
            ReadMode::Canonical
        } else {
            ReadMode::Raw {
                minimum: settings[23],
                time: settings[22],
            }
        };
        if self.mode != Some(mode) {
            self.mode = Some(mode);
            self.deadline = None;
        }
        let available = terminal.available();
        let ready = if terminal.is_master() || mode == ReadMode::Canonical {
            terminal.readable()
        } else {
            match self.raw_ready(process, &terminal, available, nonblocking) {
                Ok(ready) => ready,
                Err(error) => return Some(Err(error)),
            }
        };
        if ready || terminal.failed() && available != 0 {
            let bytes = terminal.snapshot(self.buffers.total_length());
            return Some(
                self.buffers
                    .scatter(process, &bytes)
                    .inspect(|&count| terminal.consume(count)),
            );
        }
        if terminal.failed() {
            // A master whose slave side is gone reports I/O failure, while a
            // slave whose master closed observes end-of-file.
            return Some(if terminal.is_master() {
                Err(EIO)
            } else {
                Ok(0)
            });
        }
        if nonblocking {
            return Some(Err(EAGAIN));
        }

        None
    }
    pub fn interrupt(&self, process: &Process<'_>) -> (bool, SyscallResult) {
        let OpenFileDescription::Terminal { terminal, .. } = self.description.as_ref() else {
            unreachable!()
        };
        let foreground = terminal.is_master()
            || process
                .namespace
                .foreground(process.pid, terminal)
                .map_or(true, |(_, group)| {
                    group == process.namespace.group(process.pid)
                });
        if foreground && terminal.termios()[12] & 2 == 0 && terminal.available() != 0 {
            let bytes = terminal.snapshot(self.buffers.total_length());
            return (
                false,
                self.buffers
                    .scatter(process, &bytes)
                    .inspect(|&count| terminal.consume(count)),
            );
        }
        (true, Err(super::super::abi::EINTR))
    }

    fn raw_ready(
        &mut self,
        process: &Process<'_>,
        terminal: &Terminal,
        available: usize,
        nonblocking: bool,
    ) -> Result<bool, Errno> {
        if nonblocking {
            return Ok(available != 0);
        }
        let Some(ReadMode::Raw { minimum, time }) = self.mode else {
            unreachable!()
        };
        let minimum = usize::from(minimum).min(self.buffers.total_length());
        if time == 0 {
            return Ok(available >= minimum);
        }
        if available != 0 && (minimum == 0 || available >= minimum) {
            return Ok(true);
        }
        let received = terminal.received();
        if minimum != 0 && available == 0 {
            self.deadline = None;
            self.received = received;
            return Ok(false);
        }
        if minimum == 0 && self.deadline.is_none()
            || minimum != 0
                && available != 0
                && (self.deadline.is_none() || self.received != received)
        {
            self.deadline = Some(super::super::wait::Deadline::new(
                process.supervisor,
                Some(u64::from(time) * 100_000_000),
            )?);
        }
        self.received = received;
        self.deadline
            .as_ref()
            .map_or(Ok(false), |deadline| deadline.expired())
    }

    pub fn waits<'a>(&'a self, items: &mut alloc::vec::Vec<runtime::ipc::WaitItem<'a>>) {
        if let Some(deadline) = &self.deadline {
            deadline.waits(items);
        }
    }
}

pub(in crate::syscall) struct Change {
    request: Option<devmgr::device::Pending<()>>,
    terminal: Rc<Terminal>,
    settings: Option<[u8; 36]>,
    flush: bool,
}

impl Change {
    pub fn call(&self) -> Option<&runtime::Handle<runtime::Call>> {
        Some(self.request.as_ref()?.call())
    }

    pub fn poll(&mut self) -> Option<SyscallResult> {
        if self.terminal.is_pty() {
            if self.terminal.output_pending() {
                return None;
            }
            if self.flush {
                self.terminal.flush(0);
            }
            if let Some(settings) = self.settings.take() {
                self.terminal.set_termios(settings, false);
            }
            return Some(Ok(0));
        }
        match self.request.as_mut()?.try_complete() {
            Err(devmgr::Error::Runtime(runtime::Error::Kernel(
                runtime::KernelError::WouldBlock,
            ))) => None,
            Err(_) => Some(Err(EIO)),
            Ok(()) => {
                if let Some(settings) = self.settings.take() {
                    self.terminal.set_termios(settings, self.flush);
                }
                Some(Ok(0))
            }
        }
    }
}

pub(super) fn start<'a>(
    process: &mut Process<'a>,
    index: usize,
    raw: usize,
    command: usize,
    address: usize,
) -> Outcome<'a> {
    if command as u32 == 0x5441 {
        return Outcome::Complete(open_peer(process, raw, address));
    }
    if process
        .files
        .get(raw as i32 as usize)
        .is_some_and(|descriptor| descriptor.description.path_only())
    {
        return Outcome::Complete(Err(EBADF));
    }
    if matches!(
        command as u32,
        0x5402..=0x5404 | 0x5409 | 0x540a | 0x540b | 0x5410 | 0x5425
    ) && let Some(descriptor) = process.files.get(raw as i32 as usize)
        && let OpenFileDescription::Terminal { terminal, .. } = descriptor.description.as_ref()
    {
        match process.namespace.terminal_access(
            process.pid,
            process.threads[index].tid,
            terminal,
            Access::Change,
        ) {
            Ok(true) => {}
            Ok(false) => return Outcome::Restart,
            Err(error) => return Outcome::Complete(Err(error)),
        }
    }
    if !matches!(command as u32, 0x5403 | 0x5404 | 0x5409 | 0x5425) {
        return Outcome::Complete(ioctl(process, raw, command, address));
    }
    start_change(process, raw, command as u32, address)
}

fn start_change<'a>(
    process: &Process<'a>,
    raw: usize,
    command: u32,
    address: usize,
) -> Outcome<'a> {
    let operation = (|| {
        let descriptor = process.files.get(fd(raw)?).ok_or(EBADF)?;
        let OpenFileDescription::Terminal { terminal, .. } = descriptor.description.as_ref() else {
            return Err(ENOTTY);
        };
        // Drain requests complete after the output queue empties; the attribute requests
        // apply their settings afterwards, while break-only requests apply nothing.
        let settings = match command {
            0x5403 | 0x5404 => Some(settings(process, address)?),
            _ => None,
        };
        let request = if terminal.is_pty() {
            None
        } else {
            Some(terminal.uart_output().start_flush().map_err(|_| EIO)?)
        };
        Ok(Pending::TerminalChange(Change {
            request,
            terminal: Rc::clone(terminal),
            settings,
            flush: command == 0x5404,
        }))
    })();
    outcome(operation)
}

fn settings(process: &Process<'_>, address: usize) -> Result<[u8; 36], Errno> {
    let mut value = [0; 36];
    process
        .address_space
        .read(address, &mut value)
        .map_err(|_| EFAULT)?;
    Ok(value)
}

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/asm-generic/ioctls.h?h=v6.12
pub(super) fn ioctl(
    process: &Process<'_>,
    raw: usize,
    command: usize,
    address: usize,
) -> SyscallResult {
    let descriptor = process.files.get(fd(raw)?).ok_or(EBADF)?;
    if descriptor.description.path_only() {
        return Err(EBADF);
    }
    if command == 0x5421 {
        let mut value = [0; 4];
        process
            .address_space
            .read(address, &mut value)
            .map_err(|_| EFAULT)?;
        let mut flags = descriptor.description.flags() & !O_NONBLOCK;
        if i32::from_le_bytes(value) != 0 {
            flags |= O_NONBLOCK;
        }
        descriptor.description.set_flags(flags);
        return Ok(0);
    }
    if command == 0x541b {
        let length = match descriptor.description.as_ref() {
            OpenFileDescription::Pipe { end, .. } => end.available(),
            OpenFileDescription::Terminal { terminal, .. } => terminal.available(),
            _ => return Err(ENOTTY),
        };
        process
            .address_space
            .write(address, &(length as i32).to_le_bytes())
            .map_err(|_| EFAULT)?;
        return Ok(0);
    }
    if let OpenFileDescription::Block { device, .. } = descriptor.description.as_ref() {
        return crate::file::block::ioctl(device, command, address, process);
    }
    let OpenFileDescription::Terminal { terminal, .. } = descriptor.description.as_ref() else {
        return Err(ENOTTY);
    };
    terminal_ioctl(process, terminal, command as u32, address)
}

fn terminal_ioctl(
    process: &Process<'_>,
    terminal: &Rc<Terminal>,
    command: u32,
    address: usize,
) -> SyscallResult {
    if let Some(result) = pty_ioctl(process, terminal, command, address) {
        return result;
    }
    match command {
        0x540e => process
            .namespace
            .attach_terminal(process.pid, terminal)
            .map(|()| 0),
        0x540f => {
            let (_, group) = process.namespace.foreground(process.pid, terminal)?;
            write(process, address, &(group as u32).to_le_bytes())
        }
        0x5410 => {
            let mut bytes = [0; 4];
            process
                .address_space
                .read(address, &mut bytes)
                .map_err(|_| EFAULT)?;
            let group = i32::from_le_bytes(bytes);
            if group < 0 {
                return Err(EINVAL);
            }
            process
                .namespace
                .set_foreground(process.pid, terminal, group as usize)
                .map(|()| 0)
        }
        0x5422 => process
            .namespace
            .detach_terminal(process.pid, terminal)
            .map(|()| 0),
        0x5429 => {
            let (session, _) = process.namespace.foreground(process.pid, terminal)?;
            write(process, address, &(session as u32).to_le_bytes())
        }
        0x5401 => write(process, address, &terminal.termios()),
        0x5402 => {
            terminal.set_termios(settings(process, address)?, false);
            Ok(0)
        }
        0x5403 | 0x5404 => {
            terminal.set_termios(settings(process, address)?, true);
            Ok(0)
        }
        0x5413 => write(process, address, &terminal.window()),
        0x5414 => {
            let mut value = [0; 8];
            process
                .address_space
                .read(address, &mut value)
                .map_err(|_| EFAULT)?;
            terminal.set_window(value);
            Ok(0)
        }
        0x540b => match address {
            0 | 2 => {
                terminal.flush(address as u32);
                Ok(0)
            }
            1 if terminal.is_pty() => {
                terminal.flush(1);
                Ok(0)
            }
            1 => Ok(0),
            _ => Err(EINVAL),
        },
        0x540c => {
            terminal.set_exclusive(true);
            Ok(0)
        }
        0x540d => {
            terminal.set_exclusive(false);
            Ok(0)
        }
        0x540a => match address {
            0 => {
                terminal.stop_output();
                Ok(0)
            }
            1 => {
                terminal.start_output();
                Ok(0)
            }
            // Input flow control sends start and stop characters when IXON is enabled,
            // which the discipline currently ignores.
            2 | 3 => Ok(0),
            _ => Err(EINVAL),
        },
        // TIOCOUTQ: the discipline hands output straight to the UART session and queues none.
        0x5411 => write(process, address, &0i32.to_le_bytes()),
        0x5412 => {
            let mut byte = [0; 1];
            process
                .address_space
                .read(address, &mut byte)
                .map_err(|_| EFAULT)?;
            if !Rc::ptr_eq(
                &process.namespace.controlling_terminal(process.pid)?,
                terminal,
            ) {
                return Err(EIO);
            }
            terminal.inject(byte[0]).map_err(|_| EIO)?;
            Ok(0)
        }
        // TIOCGEXCL is `_IOR('T', 0x40, int)`, unlike the plain-number commands above.
        0x8004_5440 => write(
            process,
            address,
            &i32::from(terminal.exclusive()).to_le_bytes(),
        ),
        // No break signal exists on the console device; accept the requests without one.
        0x5427 | 0x5428 => Ok(0),
        _ => Err(ENOTTY),
    }
}

pub(in crate::syscall) struct Write<'a> {
    description: Rc<OpenFileDescription<'a>>,
    bytes: Vec<u8>,
}

impl Write<'_> {
    pub fn poll(&self) -> Option<SyscallResult> {
        let OpenFileDescription::Terminal { terminal, .. } = self.description.as_ref() else {
            unreachable!()
        };
        if terminal.failed() && terminal.is_slave() {
            return Some(Err(EIO));
        }
        if terminal.stopped() && terminal.is_slave() {
            return if self.description.flags() & O_NONBLOCK != 0 {
                Some(Err(EAGAIN))
            } else {
                None
            };
        }
        let count = terminal.write_pty(&self.bytes);
        if count != 0 {
            return Some(Ok(count));
        }
        if self.description.flags() & O_NONBLOCK != 0 {
            Some(Err(EAGAIN))
        } else {
            None
        }
    }
}

/// Opens the slave peer of a pseudo-terminal master without a path lookup.
///
/// The argument carries the descriptor flags, of which only the access mode,
/// `O_NONBLOCK`, and `O_CLOEXEC` are meaningful.
fn open_peer(process: &mut Process<'_>, raw: usize, address: usize) -> Result<usize, Errno> {
    let terminal = {
        let descriptor = process.files.get(fd(raw)?).ok_or(EBADF)?;
        let OpenFileDescription::Terminal { terminal, .. } = descriptor.description.as_ref() else {
            return Err(ENOTTY);
        };
        if !terminal.is_master() {
            return Err(ENOTTY);
        }
        Rc::clone(terminal)
    };
    let number = terminal.pty_number().ok_or(ENOTTY)?;
    let flags = u32::try_from(address).map_err(|_| EINVAL)?;
    if flags & !(3 | O_NONBLOCK | O_CLOEXEC | 0x100) != 0 || flags & 3 == 3 {
        return Err(EINVAL);
    }
    let pair = process.namespace.ptys.slave(number).ok_or(ENOENT)?;
    if !pair.unlocked() {
        return Err(EIO);
    }
    process
        .files
        .insert(
            Descriptor::terminal(
                Rc::new(Terminal::pty(pair, Side::Slave)),
                flags & (3 | O_NONBLOCK),
                flags & O_CLOEXEC != 0,
            ),
            0,
        )
        .ok_or(EMFILE)
}

/// Handles the pseudo-terminal ioctls that only the master accepts.
fn pty_ioctl(
    process: &Process<'_>,
    terminal: &Rc<Terminal>,
    command: u32,
    address: usize,
) -> Option<SyscallResult> {
    if !terminal.is_master() {
        return matches!(command, 0x80045430 | 0x40045431).then_some(Err(ENOTTY));
    }
    match command {
        0x80045430 => match terminal.pty_number() {
            Some(number) => Some(write(process, address, &number.to_le_bytes())),
            None => Some(Err(ENOTTY)),
        },
        0x40045431 => {
            let mut bytes = [0; 4];
            if process.address_space.read(address, &mut bytes).is_err() {
                return Some(Err(EFAULT));
            }
            terminal.set_unlocked(i32::from_le_bytes(bytes) == 0);
            Some(Ok(0))
        }
        _ => None,
    }
}

fn write(process: &Process<'_>, address: usize, bytes: &[u8]) -> Result<usize, Errno> {
    process
        .address_space
        .write(address, bytes)
        .map_err(|_| EFAULT)?;
    Ok(0)
}
