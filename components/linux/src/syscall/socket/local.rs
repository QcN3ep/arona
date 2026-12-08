// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Unix socket creation and local socket I/O.

use super::{DONTWAIT, NOSIGNAL, Output, check_flags, message, peer_output};
use crate::{
    file::{
        Descriptor, O_NONBLOCK, OpenFileDescription,
        socketpair::{Kind, PollWake, SendError, SocketPair},
    },
    process::Process,
    syscall::{
        abi::*,
        file::{Buffer, O_CLOEXEC, buffer::IoVectors},
        wait::{self, Deadline},
    },
};
use alloc::{
    boxed::Box,
    rc::{Rc, Weak},
    vec::Vec,
};
use core::cell::Cell;
use runtime::ipc::WaitItem;

const EOR: usize = 0x80;
const WAITALL: usize = 0x100;
const MORE: usize = 0x8000;

pub(crate) struct Operation<'a> {
    description: Rc<OpenFileDescription<'a>>,
    action: LocalAction,
    nonblocking: bool,
    deadline: Deadline,
    stream_wake: Option<Rc<PollWake>>,
}

enum LocalAction {
    Send(message::Send),
    SendDatagram(message::Send, Weak<SocketPair>),
    Receive(Receive),
}

struct Receive {
    buffers: IoVectors,
    peer: Option<Output>,
    header: Option<usize>,
    flags: usize,
}

/// Handle `socketpair(2)` for an `AF_UNIX` pair.
pub(super) fn create(process: &mut Process<'_>, args: [usize; 6]) -> SyscallResult {
    let raw = args[1] as u32;
    let kind = match raw & 0xf {
        1 => Kind::Stream,
        // Linux exposes Unix raw sockets as datagram sockets.
        2 | 3 => Kind::Datagram,
        5 => Kind::SeqPacket,
        _ => return Err(EPROTONOSUPPORT),
    };
    if !matches!(args[2] as i32, 0 | 1) {
        return Err(EPROTONOSUPPORT);
    }
    let (first, second) = SocketPair::pair(kind).map_err(|()| ENOMEM)?;
    let first = process
        .files
        .insert(descriptor(Rc::new(first), raw), 0)
        .ok_or(EMFILE)?;
    let Some(second) = process.files.insert(descriptor(Rc::new(second), raw), 0) else {
        process.files.close(first);
        return Err(EMFILE);
    };
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(&(first as i32).to_le_bytes());
    bytes[4..].copy_from_slice(&(second as i32).to_le_bytes());
    if process.address_space.write(args[3], &bytes).is_err() {
        process.files.close(first);
        process.files.close(second);
        return Err(EFAULT);
    }
    Ok(0)
}

pub(super) fn create_socket(process: &mut Process<'_>, args: [usize; 6]) -> SyscallResult {
    let flags = args[1] as u32;
    let kind = match flags & 0xf {
        1 => Kind::Stream,
        2 | 3 => Kind::Datagram,
        5 => Kind::SeqPacket,
        _ => return Err(EPROTONOSUPPORT),
    };
    if !matches!(args[2] as i32, 0 | 1) {
        return Err(EPROTONOSUPPORT);
    }
    let state = SocketPair::unbound(kind).map_err(|()| ENOMEM)?;
    process
        .files
        .insert(descriptor(Rc::new(state), flags), 0)
        .ok_or(EMFILE)
}

pub(super) fn descriptor<'a>(state: Rc<SocketPair>, flags: u32) -> Descriptor<'a> {
    Descriptor {
        node: None,
        description: Rc::new(OpenFileDescription::SocketPair {
            state,
            flags: Cell::new(2 | flags & O_NONBLOCK),
        }),
        close_on_exec: flags & O_CLOEXEC != 0,
    }
}

pub(super) fn dispatch<'a>(
    process: &Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    number: usize,
    args: [usize; 6],
) -> Result<super::Pending<'a>, Errno> {
    let state = SocketPair::state(&description);
    if !state.connected() {
        if state.kind() == Kind::Datagram && matches!(number, LISTEN | ACCEPT | ACCEPT4 | CONNECT) {
            return Err(EOPNOTSUPP);
        }
        match number {
            LISTEN => {
                return state
                    .listen((args[1] as i32).clamp(0, 4096) as usize)
                    .then_some(super::Pending::Done)
                    .ok_or(EINVAL);
            }
            BIND | CONNECT | ACCEPT | ACCEPT4 => {
                return super::pathname::start(process, description, number, args);
            }
            RECVFROM | RECVMSG if state.kind() != Kind::Datagram => {
                return Err(unconnected_receive(state.kind()));
            }
            GETPEERNAME => return Err(ENOTCONN),
            _ => {}
        }
    }
    match number {
        BIND => super::pathname::start(process, description, number, args),
        LISTEN | ACCEPT | ACCEPT4 if state.kind() == Kind::SeqPacket => Err(EINVAL),
        LISTEN | ACCEPT | ACCEPT4 => Err(EOPNOTSUPP),
        CONNECT => Err(EISCONN),
        GETSOCKNAME | GETPEERNAME => endpoint(process, &description, number == GETPEERNAME, args),
        SENDTO => sendto(process, description, args),
        RECVFROM => recvfrom(process, description, args),
        SENDMSG => sendmsg(process, description, args),
        RECVMSG => recvmsg(process, description, args),
        SHUTDOWN => shutdown(&description, args),
        SETSOCKOPT | GETSOCKOPT => options(process, &description, args, number == SETSOCKOPT),
        _ => Err(EOPNOTSUPP),
    }
}

fn unconnected_receive(kind: Kind) -> Errno {
    if kind == Kind::SeqPacket {
        ENOTCONN
    } else {
        EINVAL
    }
}

pub(super) fn io<'a>(
    process: &Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    buffer: Buffer,
    offset: Option<usize>,
    write: bool,
) -> Result<super::Pending<'a>, Errno> {
    if offset.is_some() {
        return Err(ESPIPE);
    }
    let pair = SocketPair::state(&description);
    if !write && !pair.connected() && pair.kind() != Kind::Datagram {
        return Err(unconnected_receive(pair.kind()));
    }
    let kind = pair.kind();
    let action = if write {
        send(process, &description, buffer, 0, 0)?
    } else {
        let receive = Receive::new(process, buffer, None, 0, kind)?;
        if receive.buffers.total_length() == 0 {
            return Ok(super::Pending::Done);
        }
        LocalAction::Receive(receive)
    };
    Ok(super::Pending::Local(Box::new(Operation::new(
        description,
        action,
        false,
        process,
    )?)))
}

fn sendto<'a>(
    process: &Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    args: [usize; 6],
) -> Result<super::Pending<'a>, Errno> {
    let buffer = Buffer::Slice {
        address: args[1],
        length: args[2],
    };
    if args[4] != 0 && SocketPair::state(&description).kind() == Kind::Datagram {
        return super::pathname::send_datagram(
            process,
            description,
            buffer,
            (args[4], args[5]),
            args[3],
        );
    }
    let action = send(process, &description, buffer, args[4], args[3])?;
    Ok(super::Pending::Local(Box::new(Operation::new(
        description,
        action,
        args[3] & DONTWAIT != 0,
        process,
    )?)))
}

fn recvfrom<'a>(
    process: &Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    args: [usize; 6],
) -> Result<super::Pending<'a>, Errno> {
    let kind = SocketPair::state(&description).kind();
    let receive = Receive::new(
        process,
        Buffer::Slice {
            address: args[1],
            length: args[2],
        },
        peer_output(process, args[4], args[5])?,
        args[3],
        kind,
    )?;
    Ok(super::Pending::Local(Box::new(Operation::new(
        description,
        LocalAction::Receive(receive),
        args[3] & DONTWAIT != 0,
        process,
    )?)))
}

fn sendmsg<'a>(
    process: &Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    args: [usize; 6],
) -> Result<super::Pending<'a>, Errno> {
    let header = message::header(process, args[1])?;
    let kind = SocketPair::state(&description).kind();
    if header.name != 0 {
        if kind == Kind::Datagram {
            return super::pathname::send_datagram(
                process,
                description,
                header.buffer,
                (header.name, header.length),
                args[2],
            );
        }
        if kind != Kind::SeqPacket {
            return Err(EISCONN);
        }
    }
    let action = send(process, &description, header.buffer, 0, args[2])?;
    Ok(super::Pending::Local(Box::new(Operation::new(
        description,
        action,
        args[2] & DONTWAIT != 0,
        process,
    )?)))
}

fn recvmsg<'a>(
    process: &Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    args: [usize; 6],
) -> Result<super::Pending<'a>, Errno> {
    let header = message::header(process, args[1])?;
    let peer = (header.name != 0)
        .then(|| Output::with_capacity(header.name, header.address + 8, header.length));
    let mut receive = Receive::new(
        process,
        header.buffer,
        peer,
        args[2],
        SocketPair::state(&description).kind(),
    )?;
    receive.header = Some(header.address);
    Ok(super::Pending::Local(Box::new(Operation::new(
        description,
        LocalAction::Receive(receive),
        args[2] & DONTWAIT != 0,
        process,
    )?)))
}

fn send(
    process: &Process<'_>,
    description: &OpenFileDescription<'_>,
    buffer: Buffer,
    peer: usize,
    flags: usize,
) -> Result<LocalAction, Errno> {
    let pair = SocketPair::state(description);
    let seqpacket = pair.kind() == Kind::SeqPacket;
    // MSG_EOR and MSG_MORE have no effect on Unix sequenced packet records.
    let ignored = if seqpacket { EOR | MORE } else { 0 };
    check_flags(flags, DONTWAIT | NOSIGNAL | ignored)?;
    if !pair.connected() {
        return Err(if peer != 0 && !seqpacket {
            EOPNOTSUPP
        } else {
            ENOTCONN
        });
    }
    if peer != 0 && !seqpacket {
        return Err(EISCONN);
    }
    let buffers = buffer.import(process)?;
    match pair.kind() {
        Kind::Datagram | Kind::SeqPacket => Ok(LocalAction::Send(message::Send::snapshot(
            gather_record(process, pair, buffers)?,
        ))),
        Kind::Stream => Ok(LocalAction::Send(message::Send::stream(process, buffers)?)),
    }
}

fn gather_record(
    process: &Process<'_>,
    socket: &SocketPair,
    buffers: IoVectors,
) -> Result<Vec<u8>, Errno> {
    let total = buffers.total_length();
    if total > socket.max_message() {
        return Err(EMSGSIZE);
    }
    let bytes = buffers.gather(process, total)?;
    if bytes.len() != total {
        return Err(EFAULT);
    }
    Ok(bytes)
}

pub(super) fn prepare_datagram(
    process: &Process<'_>,
    socket: &SocketPair,
    buffer: Buffer,
    flags: usize,
) -> Result<Vec<u8>, Errno> {
    check_flags(flags, DONTWAIT | NOSIGNAL)?;
    gather_record(process, socket, buffer.import(process)?)
}

fn shutdown<'a>(
    description: &OpenFileDescription<'a>,
    args: [usize; 6],
) -> Result<super::Pending<'a>, Errno> {
    let direction = match args[1] as i32 {
        0 => net::Shutdown::Read,
        1 => net::Shutdown::Write,
        2 => net::Shutdown::Both,
        _ => return Err(EINVAL),
    };
    let pair = SocketPair::state(description);
    if pair.connected() || pair.kind() == Kind::Datagram {
        pair.shutdown(direction);
    }
    Ok(super::Pending::Done)
}

fn endpoint<'a>(
    process: &Process<'_>,
    description: &OpenFileDescription<'a>,
    peer: bool,
    args: [usize; 6],
) -> Result<super::Pending<'a>, Errno> {
    let output = Output::new(process, args[1], args[2])?;
    let address = SocketPair::state(description).address(peer);
    output.unix_address(process, address.as_deref())?;
    Ok(super::Pending::Done)
}

fn options<'a>(
    process: &Process<'a>,
    description: &OpenFileDescription<'a>,
    args: [usize; 6],
    write: bool,
) -> Result<super::Pending<'a>, Errno> {
    let pair = SocketPair::state(description);
    let level = args[1] as u32;
    let name = args[2] as u32;
    if level == 1 && matches!(name, 20 | 21) {
        return super::options::timeout(
            process,
            &pair.receive_timeout,
            &pair.send_timeout,
            args,
            write,
        );
    }
    if write {
        if level != 1 || !matches!(name, 7 | 8) {
            return Err(EOPNOTSUPP);
        }
        if args[4] < 4 {
            return Err(EINVAL);
        }
        let bytes = wait::read_bytes(process, args[3], 4)?;
        let value = i32::from_le_bytes(bytes.try_into().unwrap());
        if value < 0 {
            return Err(EINVAL);
        }
        let capacity = (value as usize)
            .saturating_mul(2)
            .clamp(if name == 7 { 4608 } else { 256 }, i32::MAX as usize);
        pair.set_capacity(name == 8, capacity).map_err(|_| ENOMEM)?;
        return Ok(super::Pending::Done);
    }
    let value = match (level, name) {
        (1, 3) => match pair.kind() {
            Kind::Stream => 1,
            Kind::Datagram => 2,
            Kind::SeqPacket => 5,
        },
        (1, 4) => {
            let output = Output::new(process, args[3], args[4])?;
            let error = pair.pending_error.take().map_or(0, Errno::number);
            return Ok(super::Pending::Value(output, error));
        }
        (1, 38) => 0,
        (1, 30) => usize::from(pair.listening()),
        (1, 39) => 1,
        (1, 7) => pair.send_capacity(),
        (1, 8) => pair.capacity(),
        _ => return Err(ENOPROTOOPT),
    };
    Ok(super::Pending::Value(
        Output::new(process, args[3], args[4])?,
        value,
    ))
}

impl<'a> Operation<'a> {
    pub(super) fn send_bytes(
        process: &Process<'a>,
        description: Rc<OpenFileDescription<'a>>,
        bytes: Vec<u8>,
    ) -> Result<Self, Errno> {
        if !SocketPair::state(&description).connected() {
            return Err(ENOTCONN);
        }
        Self::new(
            description,
            LocalAction::Send(message::Send::snapshot(bytes)),
            false,
            process,
        )
    }

    pub(super) fn send_datagram(
        process: &Process<'_>,
        description: Rc<OpenFileDescription<'a>>,
        bytes: Vec<u8>,
        target: Weak<SocketPair>,
        flags: usize,
    ) -> Result<Self, Errno> {
        Self::new(
            description,
            LocalAction::SendDatagram(message::Send::snapshot(bytes), target),
            flags & DONTWAIT != 0,
            process,
        )
    }

    fn new(
        description: Rc<OpenFileDescription<'a>>,
        action: LocalAction,
        nonblocking: bool,
        process: &Process<'_>,
    ) -> Result<Self, Errno> {
        let pair = SocketPair::state(&description);
        let duration = if nonblocking || description.flags() & O_NONBLOCK != 0 {
            None
        } else {
            match action {
                LocalAction::Receive(_) => pair.receive_timeout.get(),
                LocalAction::Send(_) | LocalAction::SendDatagram(..) => pair.send_timeout.get(),
            }
        };
        Ok(Self {
            description,
            action,
            nonblocking,
            deadline: Deadline::new(process.supervisor, duration)?,
            stream_wake: None,
        })
    }

    pub fn deadline(&self) -> Option<u64> {
        self.deadline.deadline()
    }

    pub(super) fn watch_blocked(&mut self, process: &Process<'_>) {
        let pair = SocketPair::state(&self.description);
        if self.stream_wake.is_some() || pair.kind() != Kind::Stream {
            return;
        }
        let wake = Rc::new(PollWake {
            pid: process.pid,
            queue: Rc::clone(&process.namespace.woken),
        });
        if pair.watch_stream_poll(&wake) {
            self.stream_wake = Some(wake);
        }
    }

    pub(super) fn needs_broad_poll(&self) -> bool {
        self.stream_wake.is_none()
    }

    pub(super) fn send_length(&self) -> Option<usize> {
        match &self.action {
            LocalAction::Send(send) | LocalAction::SendDatagram(send, _) => Some(send.length()),
            LocalAction::Receive(_) => None,
        }
    }
    pub fn interrupt(&self) -> Option<(bool, SyscallResult)> {
        Some((self.deadline.deadline().is_none(), self.failure(EINTR)))
    }

    pub fn waits<'b>(&'b self, items: &mut Vec<WaitItem<'b>>) {
        self.deadline.waits(items);
    }

    fn failure(&self, error: Errno) -> SyscallResult {
        match &self.action {
            LocalAction::Send(send) | LocalAction::SendDatagram(send, _) => send.result(error),
            _ => Err(error),
        }
    }

    pub(super) fn poll(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        let pair = SocketPair::state(&self.description);
        let nonblocking = self.nonblocking || self.description.flags() & O_NONBLOCK != 0;
        loop {
            let attempt = match &mut self.action {
                LocalAction::Send(send) => {
                    let kind = pair.kind();
                    let error = (kind == Kind::SeqPacket)
                        .then(|| pair.pending_error.take())
                        .flatten();
                    if let Some(error) = error {
                        Some(Err(error))
                    } else if pair.write_broken() {
                        Some(Err(EPIPE))
                    } else if kind == Kind::Stream {
                        let count = pair.send_stream(&send.bytes[send.offset..]);
                        if count == 0 && send.offset != send.bytes.len() {
                            None
                        } else {
                            match send.advance(process, count) {
                                Ok(true) => Some(Ok(send.transferred)),
                                Ok(false) if nonblocking => Some(Ok(send.transferred)),
                                Ok(false) => continue,
                                Err(error) => Some(Err(error)),
                            }
                        }
                    } else {
                        enqueue(send, |bytes| pair.send_message(bytes))
                    }
                }
                LocalAction::SendDatagram(send, target) => match target.upgrade() {
                    Some(target) => enqueue(send, |bytes| pair.send_datagram(&target, bytes)),
                    None => Some(Err(ECONNREFUSED)),
                },
                LocalAction::Receive(receive) => receive.attempt(process, pair),
            };
            if let Some(result) = attempt {
                return Some(result.or_else(|error| self.failure(error)));
            }
            if nonblocking {
                return Some(self.failure(EAGAIN));
            }
            return match self.deadline.expired() {
                Ok(true) => Some(self.failure(EAGAIN)),
                Ok(false) => None,
                Err(error) => Some(self.failure(error)),
            };
        }
    }
}

fn enqueue(
    send: &mut message::Send,
    submit: impl FnOnce(&mut Vec<u8>) -> Result<(), SendError>,
) -> Option<SyscallResult> {
    let length = send.bytes.len();
    match submit(&mut send.bytes) {
        Ok(()) => Some(Ok(length)),
        Err(SendError::WouldBlock) => None,
        Err(SendError::TooLarge) => Some(Err(EMSGSIZE)),
        Err(SendError::NoMemory) => Some(Err(ENOMEM)),
        Err(SendError::Shutdown) => Some(Err(EPIPE)),
        Err(SendError::Denied) => Some(Err(EPERM)),
    }
}

impl Receive {
    fn new(
        process: &Process<'_>,
        buffer: Buffer,
        peer: Option<Output>,
        flags: usize,
        kind: Kind,
    ) -> Result<Self, Errno> {
        check_flags(
            flags,
            DONTWAIT
                | message::PEEK
                | match kind {
                    Kind::Stream => 0,
                    Kind::Datagram => message::TRUNC,
                    Kind::SeqPacket => message::TRUNC | WAITALL,
                },
        )?;
        Ok(Self {
            buffers: buffer.import(process)?,
            peer,
            header: None,
            flags,
        })
    }

    fn attempt(&self, process: &Process<'_>, pair: &SocketPair) -> Option<SyscallResult> {
        if let Some(error) = pair.pending_error.take() {
            return Some(Err(error));
        }
        let kind = pair.kind();
        if pair.read_closed() && kind != Kind::SeqPacket {
            return Some(self.output(process, false, None).map(|()| 0));
        }
        if !pair.has_data() {
            if pair.peer_closed() || pair.read_closed() {
                return Some(self.output(process, false, None).map(|()| 0));
            }
            return None;
        }
        let available = pair.available();
        let length = self.buffers.total_length();
        let count = length.min(available);
        let bytes = pair.snapshot(count);
        let copied = match self.buffers.scatter(process, &bytes) {
            Ok(copied) => copied,
            Err(error) => return Some(Err(error)),
        };
        if kind != Kind::Stream && copied != count {
            return Some(Err(EFAULT));
        }
        let truncated = kind != Kind::Stream && length < available;
        let address = pair.sender_address();
        if let Err(error) = self.output(process, truncated, address.as_deref()) {
            return Some(Err(error));
        }
        if self.flags & message::PEEK == 0 {
            pair.consume(copied);
        }
        Some(Ok(
            if kind != Kind::Stream && self.flags & message::TRUNC != 0 {
                available
            } else {
                copied
            },
        ))
    }

    fn output(
        &self,
        process: &Process<'_>,
        truncated: bool,
        address: Option<&[u8]>,
    ) -> Result<(), Errno> {
        if let Some(peer) = &self.peer {
            if address.is_some() {
                peer.unix_address(process, address)?;
            } else {
                peer.bytes(process, &[])?;
            }
        }
        if let Some(header) = self.header {
            if self.peer.is_none() {
                wait::write_bytes(process, header + 8, &0u32.to_le_bytes())?;
            }
            wait::write_bytes(process, header + 40, &0u64.to_le_bytes())?;
            wait::write_bytes(
                process,
                header + 48,
                &(if truncated { message::TRUNC as u32 } else { 0 }).to_le_bytes(),
            )?;
        }
        Ok(())
    }
}
