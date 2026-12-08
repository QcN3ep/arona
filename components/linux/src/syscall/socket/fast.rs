// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Fast loopback TCP and UDP socket operations and request dispatch.

use super::{
    Action, Output, address,
    message::{self, Receive, Send},
};
use crate::{
    file::{
        Descriptor, O_NONBLOCK, OpenFileDescription,
        loopback::TcpListenerHandle,
        socket::{Connection, Socket},
    },
    process::Process,
    syscall::{
        SyscallResult,
        abi::*,
        file::{Buffer, O_CLOEXEC},
        wait,
    },
};
use alloc::{boxed::Box, rc::Rc, vec::Vec};
use core::cell::Cell;
use runtime::ipc::WaitItem;

pub(crate) struct Operation<'a> {
    description: Rc<OpenFileDescription<'a>>,
    action: FastAction,
    nonblocking: bool,
    deadline: wait::Deadline,
}

pub(crate) enum FastAction {
    StreamSend(Send),
    StreamRecv(Receive),
    Accept { peer: Option<Output>, flags: u32 },
    UdpRecv(Receive),
    ConnectRetry { dst: net::Endpoint, until: u64 },
}

fn new_op<'a>(
    description: Rc<OpenFileDescription<'a>>,
    action: FastAction,
    nonblocking: bool,
    process: &Process<'_>,
    is_send: bool,
) -> Result<Operation<'a>, Errno> {
    let state = Socket::state(&description);
    let duration = if nonblocking || description.flags() & O_NONBLOCK != 0 {
        None
    } else if is_send {
        state.send_timeout.get()
    } else {
        state.receive_timeout.get()
    };
    Ok(Operation {
        description,
        action,
        nonblocking,
        deadline: wait::Deadline::new(process.supervisor, duration)?,
    })
}

impl<'a> Operation<'a> {
    pub fn deadline(&self) -> Option<u64> {
        self.deadline.deadline()
    }

    pub fn waits<'b>(&'b self, items: &mut Vec<WaitItem<'b>>) {
        self.deadline.waits(items);
    }

    pub(super) fn send_length(&self) -> Option<usize> {
        match &self.action {
            FastAction::StreamSend(send) => Some(send.length()),
            _ => None,
        }
    }

    pub fn interrupt(&self) -> Option<(bool, SyscallResult)> {
        let res = match &self.action {
            FastAction::StreamSend(send) => send.result(EINTR),
            _ => Err(EINTR),
        };
        Some((self.deadline.deadline().is_none(), res))
    }

    pub fn poll(&mut self, process: &mut Process<'a>) -> Option<SyscallResult> {
        let nonblocking = self.nonblocking || self.description.flags() & O_NONBLOCK != 0;
        let attempt = poll_action(process, &self.description, &mut self.action, nonblocking);
        if let Some(result) = attempt {
            return Some(result.or_else(|err| match &self.action {
                FastAction::StreamSend(send) => send.result(err),
                _ => Err(err),
            }));
        }
        if nonblocking {
            let err = match &self.action {
                FastAction::StreamSend(send) => {
                    if send.transferred > 0 {
                        return Some(Ok(send.transferred));
                    }
                    EAGAIN
                }
                _ => EAGAIN,
            };
            return Some(Err(err));
        }
        match self.deadline.expired() {
            Ok(true) => {
                if matches!(self.action, FastAction::ConnectRetry { .. }) {
                    match wait::Deadline::new(process.supervisor, Some(2_000_000)) {
                        Ok(deadline) => {
                            self.deadline = deadline;
                            return None;
                        }
                        Err(e) => return Some(Err(e)),
                    }
                }
                let err = match &self.action {
                    FastAction::StreamSend(send) => {
                        if send.transferred > 0 {
                            return Some(Ok(send.transferred));
                        }
                        EAGAIN
                    }
                    _ => EAGAIN,
                };
                Some(Err(err))
            }
            Ok(false) => None,
            Err(e) => Some(Err(e)),
        }
    }
}

fn poll_action(
    process: &mut Process<'_>,
    description: &OpenFileDescription<'_>,
    action: &mut FastAction,
    nonblocking: bool,
) -> Option<Result<usize, Errno>> {
    let state = Socket::state(description);
    match action {
        FastAction::StreamSend(send) => poll_stream_send(process, state, send, nonblocking),
        FastAction::StreamRecv(receive) => poll_stream_recv(process, state, receive),
        FastAction::Accept { peer, flags } => poll_accept(process, state, peer.as_ref(), *flags),
        FastAction::UdpRecv(receive) => poll_udp_recv(process, state, receive),
        FastAction::ConnectRetry { dst, until } => poll_connect_retry(process, state, *dst, *until),
    }
}

fn poll_connect_retry(
    process: &Process<'_>,
    state: &Socket<'_>,
    dst: net::Endpoint,
    until: u64,
) -> Option<Result<usize, Errno>> {
    if let Some(Ok(stream)) =
        process
            .loopback
            .borrow_mut()
            .connect_tcp(state.family, state.local_endpoint.get(), dst)
    {
        *state.fast_stream.borrow_mut() = Some(stream);
        state.connection.set(Connection::Connected);
        state.clear_lazy();
        return Some(Ok(0));
    }
    let now_ns = wait::now().unwrap_or(until);
    if now_ns >= until {
        return Some(Err(ECONNREFUSED));
    }
    None
}

fn poll_stream_send(
    process: &Process<'_>,
    state: &Socket<'_>,
    send: &mut Send,
    nonblocking: bool,
) -> Option<Result<usize, Errno>> {
    let stream_rc = state.fast_stream.borrow();
    let stream = stream_rc.as_ref()?;
    let pair = &stream.pair;
    if pair.write_broken() {
        return Some(if send.transferred > 0 {
            Ok(send.transferred)
        } else {
            Err(EPIPE)
        });
    }
    loop {
        let count = pair.send_stream(&send.bytes[send.offset..]);
        if count == 0 && send.offset != send.bytes.len() {
            if send.transferred > 0 {
                return Some(Ok(send.transferred));
            }
            return None;
        }
        match send.advance(process, count) {
            Ok(true) => return Some(Ok(send.transferred)),
            Ok(false) => {
                if nonblocking {
                    return Some(Ok(send.transferred));
                }
            }
            Err(e) => return Some(Err(e)),
        }
    }
}

fn poll_stream_recv(
    process: &Process<'_>,
    state: &Socket<'_>,
    receive: &Receive,
) -> Option<Result<usize, Errno>> {
    let stream_rc = state.fast_stream.borrow();
    let stream = stream_rc.as_ref()?;
    let pair = &stream.pair;
    if pair.read_closed() {
        if let Err(e) = receive.finish_peer(process, None, false) {
            return Some(Err(e));
        }
        return Some(Ok(0));
    }
    if !pair.has_data() && pair.peer_closed() {
        if stream.take_reset() {
            return Some(Err(ECONNRESET));
        }
        if let Err(e) = receive.finish_peer(process, None, false) {
            return Some(Err(e));
        }
        return Some(Ok(0));
    }
    if !pair.has_data() {
        return None;
    }
    let count = receive.buffers.total_length().min(pair.available());
    let copied = match pair.read_stream_with(count, |s1, s2| {
        let copied1 = receive.buffers.scatter_at(process, 0, s1)?;
        if copied1 == s1.len() && !s2.is_empty() {
            match receive.buffers.scatter_at(process, copied1, s2) {
                Ok(copied2) => Ok(copied1 + copied2),
                Err(e) => {
                    if copied1 > 0 {
                        Ok(copied1)
                    } else {
                        Err(e)
                    }
                }
            }
        } else {
            Ok(copied1)
        }
    }) {
        Ok(c) => c,
        Err(e) => return Some(Err(e)),
    };
    if !receive.is_peek() {
        pair.consume(copied);
    }
    if let Err(e) = receive.finish_peer(process, None, false) {
        return Some(Err(e));
    }
    Some(Ok(copied))
}

fn poll_accept(
    process: &mut Process<'_>,
    state: &Socket<'_>,
    peer: Option<&Output>,
    flags: u32,
) -> Option<Result<usize, Errno>> {
    let accepted = state
        .fast_listener
        .borrow()
        .as_ref()
        .and_then(TcpListenerHandle::pop_accept)?;
    if let Some(out) = peer
        && let Err(e) = out.endpoint(process, accepted.peer)
    {
        return Some(Err(e));
    }
    let family = state.family;
    let accepted_socket = Socket::new_fast_stream(family, accepted.stream);
    accepted_socket.ipv6_only.set(state.ipv6_only.get());
    accepted_socket.ipv6_v6only.set(state.ipv6_v6only.get());
    accepted_socket
        .receive_timeout
        .set(state.receive_timeout.get());
    accepted_socket.send_timeout.set(state.send_timeout.get());
    let descriptor = Descriptor {
        node: None,
        description: Rc::new(OpenFileDescription::Socket {
            state: accepted_socket,
            flags: Cell::new(2 | flags & O_NONBLOCK),
        }),
        close_on_exec: flags & O_CLOEXEC != 0,
    };
    Some(process.files.insert(descriptor, 0).ok_or(EMFILE))
}

fn poll_udp_recv(
    process: &Process<'_>,
    state: &Socket<'_>,
    receive: &Receive,
) -> Option<Result<usize, Errno>> {
    let fast_udp = state.fast_udp.borrow();
    let inbox = fast_udp.as_ref()?;
    let result = inbox.peek_with(|src, data| {
        if data.len() > 32768 {
            let pages = u64::try_from(data.len().div_ceil(4096)).map_err(|_| ENOMEM)?;
            process
                .supervisor
                .allocate(pages, runtime::Rights::READ)
                .map_err(|_| ENOMEM)?;
        }
        let total_len = receive.buffers.total_length();
        let len = total_len.min(data.len());
        let copied = receive.buffers.scatter(process, &data[..len])?;
        if copied != len {
            return Err(EFAULT);
        }
        let truncated = data.len() > total_len;
        receive.finish_peer(process, Some(src), truncated)?;
        Ok(if receive.is_trunc() {
            data.len()
        } else {
            copied
        })
    })?;
    if result.is_ok() && !receive.is_peek() {
        inbox.discard();
    }
    Some(result)
}

pub(super) fn dispatch<'a>(
    process: &mut Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    number: usize,
    args: [usize; 6],
) -> Option<Result<super::Pending<'a>, Errno>> {
    let state = Socket::state(&description);
    if state.fast_stream.borrow().is_some() {
        return Some(dispatch_stream(process, description, number, args));
    }
    if number == CONNECT
        && state.kind == net::SocketKind::Tcp
        && state.connection.get() == Connection::Initial
    {
        return dispatch_tcp_connect(process, description, args);
    }
    if matches!(number, ACCEPT | ACCEPT4) && state.fast_listener.borrow().is_some() {
        return Some(dispatch_accept(process, description, number, args));
    }
    if state.kind == net::SocketKind::Udp {
        return dispatch_udp(process, description, number, args);
    }
    None
}

fn dispatch_stream<'a>(
    process: &mut Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    number: usize,
    args: [usize; 6],
) -> Result<super::Pending<'a>, Errno> {
    let state = Socket::state(&description);
    let (local, peer) = {
        let stream = state.fast_stream.borrow();
        let s = stream.as_ref().ok_or(ENOTCONN)?;
        (s.local, s.peer)
    };
    match number {
        GETSOCKNAME => dispatch_stream_name(process, local, args),
        GETPEERNAME => dispatch_stream_name(process, peer, args),
        SHUTDOWN => {
            let stream = state.fast_stream.borrow();
            let s = stream.as_ref().ok_or(ENOTCONN)?;
            dispatch_stream_shutdown(s, args)
        }
        GETSOCKOPT | SETSOCKOPT => dispatch_stream_option(
            process,
            state,
            Rc::clone(&description),
            args,
            number == SETSOCKOPT,
        ),
        CONNECT => Err(EISCONN),
        BIND | LISTEN | ACCEPT | ACCEPT4 => Err(EINVAL),
        SENDTO | SENDMSG => dispatch_stream_send(process, &description, state, number, args),
        RECVFROM | RECVMSG => dispatch_stream_recv(process, &description, state, number, args),
        _ => Err(EOPNOTSUPP),
    }
}

fn dispatch_stream_name<'a>(
    process: &Process<'_>,
    endpoint: net::Endpoint,
    args: [usize; 6],
) -> Result<super::Pending<'a>, Errno> {
    let out = Output::new(process, args[1], args[2])?;
    out.endpoint(process, endpoint)?;
    Ok(super::Pending::Done)
}

fn dispatch_stream_shutdown<'a>(
    s: &crate::file::loopback::FastStream,
    args: [usize; 6],
) -> Result<super::Pending<'a>, Errno> {
    let dir = match args[1] as i32 {
        0 => net::Shutdown::Read,
        1 => net::Shutdown::Write,
        2 => net::Shutdown::Both,
        _ => return Err(EINVAL),
    };
    s.pair.shutdown(dir);
    Ok(super::Pending::Done)
}

fn dispatch_stream_option<'a>(
    process: &Process<'a>,
    state: &Socket<'_>,
    _description: Rc<OpenFileDescription<'a>>,
    args: [usize; 6],
    write: bool,
) -> Result<super::Pending<'a>, Errno> {
    let level = args[1] as u32;
    let name = args[2] as u32;
    if level == 1 && matches!(name, 20 | 21) {
        return super::options::timeout(
            process,
            &state.receive_timeout,
            &state.send_timeout,
            args,
            write,
        );
    }
    if !write && level == 1 && name == 3 {
        return Ok(super::Pending::Value(
            Output::new(process, args[3], args[4])?,
            1,
        ));
    }
    if !write && level == 1 && name == 4 {
        let val = if state
            .fast_stream
            .borrow()
            .as_ref()
            .is_some_and(crate::file::loopback::FastStream::take_reset)
        {
            ECONNRESET.number()
        } else {
            0
        };
        return Ok(super::Pending::Value(
            Output::new(process, args[3], args[4])?,
            val,
        ));
    }
    if write {
        if (args[4] as i32) < 4 {
            return Err(EINVAL);
        }
        let bytes = wait::read_bytes(process, args[3], 4)?;
        let val = i32::from_le_bytes(bytes.try_into().unwrap());
        match (level, name) {
            (1, 2) => state.reuse_addr.set(val != 0),
            (1, 9) => state.keep_alive.set(val != 0),
            (6, 1) => state.tcp_nodelay.set(val != 0),
            (41, 26) if state.family == net::AddressFamily::Ipv6 => state.ipv6_v6only.set(val != 0),
            (1, 7) if val >= 0 => {
                let v = (val as u32).saturating_mul(2).clamp(4608, i32::MAX as u32);
                state.sndbuf.set(v);
            }
            (1, 8) if val >= 0 => {
                let v = (val as u32).saturating_mul(2).clamp(256, i32::MAX as u32);
                state.rcvbuf.set(v);
            }
            (6, 2) => {}
            (6, 4) if val > 0 => state.keep_idle.set(val as u32),
            (6, 5) if val > 0 => state.keep_interval.set(val as u32),
            (6, 6) if val > 0 => state.keep_count.set(val as u32),
            _ => return Err(EINVAL),
        }
        return Ok(super::Pending::Done);
    }
    let get_val = match (level, name) {
        (1, 2) => state.reuse_addr.get() as i32,
        (1, 9) => state.keep_alive.get() as i32,
        (6, 1) => state.tcp_nodelay.get() as i32,
        (41, 26) if state.family == net::AddressFamily::Ipv6 => state.ipv6_v6only.get() as i32,
        (1, 7) => state.sndbuf.get() as i32,
        (1, 8) => state.rcvbuf.get() as i32,
        (6, 2) => 16384,
        (6, 4) => state.keep_idle.get() as i32,
        (6, 5) => state.keep_interval.get() as i32,
        (6, 6) => state.keep_count.get() as i32,
        _ => return Err(ENOPROTOOPT),
    };
    let out = Output::new(process, args[3], args[4])?;
    Ok(super::Pending::Bytes(out, get_val.to_le_bytes().into()))
}

fn fast_stream_send_slice(
    process: &Process<'_>,
    pair: &crate::file::socketpair::SocketPair,
    address: usize,
    length: usize,
) -> Option<usize> {
    if pair.write_broken() || pair.free() == 0 {
        return None;
    }
    let to_copy = length.min(pair.free());
    let mut stack = [0u8; 8192];
    let mut done = 0;
    while done < to_copy {
        let chunk = (to_copy - done).min(stack.len());
        if process
            .address_space
            .read(address + done, &mut stack[..chunk])
            .is_err()
        {
            return (done > 0).then_some(done);
        }
        let n = pair.send_stream(&stack[..chunk]);
        done += n;
        if n < chunk {
            break;
        }
    }
    (done > 0).then_some(done)
}

fn fast_stream_recv_slice(
    process: &Process<'_>,
    pair: &crate::file::socketpair::SocketPair,
    address: usize,
    length: usize,
    is_peek: bool,
) -> Option<usize> {
    if !pair.has_data() || pair.read_closed() {
        return None;
    }
    let to_copy = length.min(pair.available());
    let ok = pair.read_stream_with(to_copy, |s1, s2| {
        process.address_space.write(address, s1).is_ok()
            && (s2.is_empty() || process.address_space.write(address + s1.len(), s2).is_ok())
    });
    if ok {
        if !is_peek {
            pair.consume(to_copy);
        }
        Some(to_copy)
    } else {
        None
    }
}

fn dispatch_stream_send<'a>(
    process: &mut Process<'a>,
    description: &Rc<OpenFileDescription<'a>>,
    state: &Socket<'_>,
    number: usize,
    args: [usize; 6],
) -> Result<super::Pending<'a>, Errno> {
    if number == SENDTO
        && args[4] == 0
        && args[3] & !(super::DONTWAIT | super::NOSIGNAL) == 0
        && args[2] > 0
    {
        let stream_rc = state.fast_stream.borrow();
        if let Some(stream) = stream_rc.as_ref()
            && let Some(n) = fast_stream_send_slice(process, &stream.pair, args[1], args[2])
        {
            return Ok(super::Pending::Ready(n));
        }
    }
    let action = if number == SENDTO {
        let buffer = Buffer::Slice {
            address: args[1],
            length: args[2],
        };
        let peer = address::optional_input(process, args[4], args[5])?;
        message::send(process, state, buffer, peer, args[3])?
    } else {
        message::import(process, state, args[1], args[2], true)?
    };
    let Action::Send { send, .. } = action else {
        return Err(EINVAL);
    };
    let msg_flags = if matches!(number, SENDTO | RECVFROM) {
        args[3]
    } else {
        args[2]
    };
    let nonblocking = description.flags() & O_NONBLOCK != 0 || msg_flags & super::DONTWAIT != 0;
    let op = new_op(
        Rc::clone(description),
        FastAction::StreamSend(send),
        nonblocking,
        process,
        true,
    )?;
    Ok(super::Pending::Fast(Box::new(op)))
}

fn dispatch_stream_recv<'a>(
    process: &mut Process<'a>,
    description: &Rc<OpenFileDescription<'a>>,
    state: &Socket<'_>,
    number: usize,
    args: [usize; 6],
) -> Result<super::Pending<'a>, Errno> {
    if number == RECVFROM
        && args[4] == 0
        && args[3] & !(super::DONTWAIT | message::PEEK) == 0
        && args[2] > 0
    {
        let stream_rc = state.fast_stream.borrow();
        if let Some(stream) = stream_rc.as_ref()
            && let Some(n) = fast_stream_recv_slice(
                process,
                &stream.pair,
                args[1],
                args[2],
                args[3] & message::PEEK != 0,
            )
        {
            return Ok(super::Pending::Ready(n));
        }
    }
    let receive = if number == RECVFROM {
        let buffer = Buffer::Slice {
            address: args[1],
            length: args[2],
        };
        let peer = super::peer_output(process, args[4], args[5])?;
        Receive::new(process, buffer, peer, args[3], state.kind)?
    } else {
        let action = message::import(process, state, args[1], args[2], false)?;
        let Action::Receive(r) = action else {
            return Err(EINVAL);
        };
        r
    };
    let msg_flags = if matches!(number, SENDTO | RECVFROM) {
        args[3]
    } else {
        args[2]
    };
    let nonblocking = description.flags() & O_NONBLOCK != 0 || msg_flags & super::DONTWAIT != 0;
    let op = new_op(
        Rc::clone(description),
        FastAction::StreamRecv(receive),
        nonblocking,
        process,
        false,
    )?;
    Ok(super::Pending::Fast(Box::new(op)))
}

fn dispatch_tcp_connect<'a>(
    process: &mut Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    args: [usize; 6],
) -> Option<Result<super::Pending<'a>, Errno>> {
    let state = Socket::state(&description);
    let dst = address::input(process, args[1], args[2]).ok()?;
    if address::check_family(dst, state).is_err() {
        return None;
    }
    let connect_result =
        process
            .loopback
            .borrow_mut()
            .connect_tcp(state.family, state.local_endpoint.get(), dst);
    if let Some(Ok(stream)) = connect_result {
        *state.fast_stream.borrow_mut() = Some(stream);
        state.connection.set(Connection::Connected);
        state.clear_lazy();
        return Some(Ok(super::Pending::Done));
    }
    if connect_result.is_none()
        && description.flags() & O_NONBLOCK == 0
        && address::is_loopback(dst.address)
    {
        let now_ns = wait::now().ok()?;
        if process
            .loopback
            .borrow_mut()
            .was_recently_listening(dst.port, now_ns)
        {
            let op = Operation {
                description,
                action: FastAction::ConnectRetry {
                    dst,
                    until: now_ns.saturating_add(50_000_000),
                },
                nonblocking: false,
                deadline: wait::Deadline::new(process.supervisor, Some(2_000_000)).ok()?,
            };
            return Some(Ok(super::Pending::Fast(Box::new(op))));
        }
    }
    None
}

fn dispatch_accept<'a>(
    process: &mut Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    number: usize,
    args: [usize; 6],
) -> Result<super::Pending<'a>, Errno> {
    let flags = if number == ACCEPT4 { args[3] as u32 } else { 0 };
    if flags & !(O_NONBLOCK | O_CLOEXEC) != 0 {
        return Err(EINVAL);
    }
    let peer = super::peer_output(process, args[1], args[2])?;
    let op = new_op(
        description,
        FastAction::Accept { peer, flags },
        false,
        process,
        false,
    )?;
    Ok(super::Pending::Fast(Box::new(op)))
}

fn dispatch_udp<'a>(
    process: &mut Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    number: usize,
    args: [usize; 6],
) -> Option<Result<super::Pending<'a>, Errno>> {
    let state = Socket::state(&description);
    match number {
        CONNECT => dispatch_udp_connect(process, state, args),
        GETPEERNAME => dispatch_udp_peer(process, state, args),
        GETSOCKNAME => dispatch_udp_name(process, state, args),
        SENDTO | SENDMSG => dispatch_udp_send(process, state, number, args),
        RECVFROM | RECVMSG => {
            dispatch_udp_recv(process, Rc::clone(&description), state, number, args)
        }
        _ => None,
    }
}

fn ensure_udp_inbox(process: &Process<'_>, state: &Socket<'_>) {
    if state.fast_udp.borrow().is_none() {
        let inbox = crate::file::loopback::Table::register_ephemeral_udp(
            &process.loopback,
            state.family,
            state.ipv6_only.get(),
            state.rcvbuf.get() as usize,
        );
        *state.fast_udp.borrow_mut() = Some(inbox);
    }
}

fn dispatch_udp_connect<'a>(
    process: &mut Process<'_>,
    state: &Socket<'_>,
    args: [usize; 6],
) -> Option<Result<super::Pending<'a>, Errno>> {
    if (args[2] as i32) >= 2
        && let Ok(bytes) = wait::read_bytes(process, args[1], 2)
        && bytes == [0, 0]
    {
        state.fast_udp_peer.set(None);
        if let Some(inbox) = state.fast_udp.borrow().as_ref() {
            inbox.set_peer(None);
        }
        return None;
    }
    let Ok(dst) = address::input(process, args[1], args[2]) else {
        return None;
    };
    if address::check_family(dst, state).is_err() {
        return None;
    }
    if !process.loopback.borrow().has_udp_target(dst) {
        return None;
    }
    ensure_udp_inbox(process, state);
    if let Some(inbox) = state.fast_udp.borrow().as_ref() {
        inbox.set_peer(Some(dst));
    }
    state.fast_udp_peer.set(Some(dst));
    state.connection.set(Connection::Connected);
    Some(Ok(super::Pending::Done))
}

fn dispatch_udp_peer<'a>(
    process: &Process<'_>,
    state: &Socket<'_>,
    args: [usize; 6],
) -> Option<Result<super::Pending<'a>, Errno>> {
    let peer = state.fast_udp_peer.get()?;
    Some((|| {
        let out = Output::new(process, args[1], args[2])?;
        out.endpoint(process, peer)?;
        Ok(super::Pending::Done)
    })())
}

fn dispatch_udp_name<'a>(
    process: &Process<'_>,
    state: &Socket<'_>,
    args: [usize; 6],
) -> Option<Result<super::Pending<'a>, Errno>> {
    if state.local_endpoint.get().is_none() && state.fast_udp.borrow().is_some() {
        Some((|| {
            let out = Output::new(process, args[1], args[2])?;
            let inbox = state.fast_udp.borrow();
            out.endpoint(process, inbox.as_ref().unwrap().local())?;
            Ok(super::Pending::Done)
        })())
    } else {
        None
    }
}

fn send_udp_slice<'a>(
    process: &Process<'_>,
    state: &Socket<'_>,
    args: [usize; 6],
) -> Option<Result<super::Pending<'a>, Errno>> {
    let length = args[2];
    let dst = match address::optional_input(process, args[4], args[5]) {
        Ok(d) => d.or_else(|| state.fast_udp_peer.get()),
        Err(_) => return Some(Err(EFAULT)),
    };
    let Some(dst) = dst else {
        return Some(Err(EDESTADDRREQ));
    };
    if address::check_family(dst, state).is_err() || !process.loopback.borrow().has_udp_target(dst)
    {
        return None;
    }
    ensure_udp_inbox(process, state);
    let src = state.fast_udp.borrow().as_ref().unwrap().local();
    let mut buf = process.loopback.borrow_mut().take_udp_buf(length);
    if buf.capacity() < length && buf.try_reserve_exact(length - buf.len()).is_err() {
        process.loopback.borrow_mut().recycle_udp_buf(buf);
        return Some(Err(ENOMEM));
    }
    buf.resize(length, 0);
    if process.address_space.read(args[1], &mut buf).is_err() {
        process.loopback.borrow_mut().recycle_udp_buf(buf);
        return Some(Err(EFAULT));
    }
    process.loopback.borrow().send_udp(src, dst, buf);
    Some(Ok(super::Pending::Ready(length)))
}

fn dispatch_udp_send<'a>(
    process: &Process<'_>,
    state: &Socket<'_>,
    number: usize,
    args: [usize; 6],
) -> Option<Result<super::Pending<'a>, Errno>> {
    let maximum = if state.family == net::AddressFamily::Ipv4 {
        65507
    } else {
        65487
    };
    if number == SENDTO && args[2] > maximum {
        return Some(Err(EMSGSIZE));
    }
    if number == SENDTO && args[2] > 0 && args[3] & !(super::DONTWAIT | super::NOSIGNAL) == 0 {
        return send_udp_slice(process, state, args);
    }
    let action = if number == SENDTO {
        let buffer = Buffer::Slice {
            address: args[1],
            length: args[2],
        };
        let peer = address::optional_input(process, args[4], args[5]).ok()?;
        message::send(process, state, buffer, peer, args[3]).ok()?
    } else {
        message::import(process, state, args[1], args[2], true).ok()?
    };
    let Action::Send { send, peer } = action else {
        return Some(Err(EINVAL));
    };
    let dst = peer.or_else(|| state.fast_udp_peer.get())?;
    if !process.loopback.borrow().has_udp_target(dst) {
        return None;
    }
    ensure_udp_inbox(process, state);
    let src = state.fast_udp.borrow().as_ref().unwrap().local();
    let len = send.bytes.len();
    process.loopback.borrow().send_udp(src, dst, send.bytes);
    Some(Ok(super::Pending::Ready(len)))
}

fn fast_udp_recv_slice(
    process: &Process<'_>,
    state: &Socket<'_>,
    address: usize,
    length: usize,
    peer_addr: usize,
    peer_len: usize,
    flags: usize,
) -> Option<Result<usize, Errno>> {
    let fast_udp = state.fast_udp.borrow();
    let inbox = fast_udp.as_ref()?;
    let is_peek = flags & message::PEEK != 0;
    let is_trunc = flags & message::TRUNC != 0;
    let result = inbox.peek_with(|src, data| {
        if data.len() > 32768 {
            return None;
        }
        let peer_out = if peer_addr != 0 {
            match super::peer_output(process, peer_addr, peer_len) {
                Ok(Some(out)) => Some(out),
                Ok(None) => return Some(Err(EFAULT)),
                Err(e) => return Some(Err(e)),
            }
        } else {
            None
        };
        let copy_len = length.min(data.len());
        if copy_len > 0
            && process
                .address_space
                .write(address, &data[..copy_len])
                .is_err()
        {
            return Some(Err(EFAULT));
        }
        if let Some(out) = peer_out
            && let Err(e) = out.endpoint(process, src)
        {
            return Some(Err(e));
        }
        Some(Ok(if is_trunc { data.len() } else { copy_len }))
    })??;
    if result.is_ok() && !is_peek {
        inbox.discard();
    }
    Some(result)
}

fn dispatch_udp_recv<'a>(
    process: &mut Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    state: &Socket<'_>,
    number: usize,
    args: [usize; 6],
) -> Option<Result<super::Pending<'a>, Errno>> {
    if state.fast_udp.borrow().is_some() && state.received.borrow().is_none() {
        if number == RECVFROM
            && args[3] & !(super::DONTWAIT | message::PEEK | message::TRUNC) == 0
            && let Some(res) =
                fast_udp_recv_slice(process, state, args[1], args[2], args[4], args[5], args[3])
        {
            return Some(res.map(super::Pending::Ready));
        }
        Some((|| {
            let receive = if number == RECVFROM {
                let buffer = Buffer::Slice {
                    address: args[1],
                    length: args[2],
                };
                let peer = super::peer_output(process, args[4], args[5])?;
                Receive::new(process, buffer, peer, args[3], state.kind)?
            } else {
                let action = message::import(process, state, args[1], args[2], false)?;
                let Action::Receive(r) = action else {
                    return Err(EINVAL);
                };
                r
            };
            let msg_flags = if number == RECVFROM { args[3] } else { args[2] };
            let nonblocking =
                description.flags() & O_NONBLOCK != 0 || msg_flags & super::DONTWAIT != 0;
            let op = new_op(
                description,
                FastAction::UdpRecv(receive),
                nonblocking,
                process,
                false,
            )?;
            Ok(super::Pending::Fast(Box::new(op)))
        })())
    } else {
        None
    }
}

pub(super) fn io<'a>(
    process: &Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    buffer: Buffer,
    _offset: Option<usize>,
    write: bool,
) -> Option<Result<super::Pending<'a>, Errno>> {
    let state = Socket::state(&description);
    if state.fast_stream.borrow().is_some() {
        return io_stream(process, description.clone(), buffer, write, state);
    }
    if state.fast_udp.borrow().is_some() {
        return io_udp(process, description.clone(), buffer, write, state);
    }
    None
}

fn io_stream<'a>(
    process: &Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    buffer: Buffer,
    write: bool,
    state: &Socket<'_>,
) -> Option<Result<super::Pending<'a>, Errno>> {
    if write {
        io_stream_write(process, description, buffer, state)
    } else {
        io_stream_read(process, description, buffer, state)
    }
}

fn io_stream_write<'a>(
    process: &Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    buffer: Buffer,
    state: &Socket<'_>,
) -> Option<Result<super::Pending<'a>, Errno>> {
    let nonblocking = description.flags() & O_NONBLOCK != 0;
    if let Buffer::Slice { address, length } = buffer
        && length > 0
    {
        let stream_rc = state.fast_stream.borrow();
        if let Some(stream) = stream_rc.as_ref()
            && let Some(n) = fast_stream_send_slice(process, &stream.pair, address, length)
        {
            return Some(Ok(super::Pending::Ready(n)));
        }
    }
    let data = buffer.import(process).ok()?;
    let send = Send::stream(process, data).ok()?;
    let op = new_op(
        description,
        FastAction::StreamSend(send),
        nonblocking,
        process,
        true,
    )
    .ok()?;
    Some(Ok(super::Pending::Fast(Box::new(op))))
}

fn io_stream_read<'a>(
    process: &Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    buffer: Buffer,
    state: &Socket<'_>,
) -> Option<Result<super::Pending<'a>, Errno>> {
    let nonblocking = description.flags() & O_NONBLOCK != 0;
    if let Buffer::Slice { address, length } = buffer
        && length > 0
    {
        let stream_rc = state.fast_stream.borrow();
        if let Some(stream) = stream_rc.as_ref()
            && let Some(n) = fast_stream_recv_slice(process, &stream.pair, address, length, false)
        {
            return Some(Ok(super::Pending::Ready(n)));
        }
    }
    if state.fast_stream.borrow().as_ref()?.pair.read_closed() {
        return Some(Ok(super::Pending::Done));
    }
    if buffer.import(process).ok()?.total_length() == 0 {
        return Some(Ok(super::Pending::Done));
    }
    let receive = Receive::new(process, buffer, None, 0, state.kind).ok()?;
    let op = new_op(
        description,
        FastAction::StreamRecv(receive),
        nonblocking,
        process,
        false,
    )
    .ok()?;
    Some(Ok(super::Pending::Fast(Box::new(op))))
}

fn io_udp<'a>(
    process: &Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    buffer: Buffer,
    write: bool,
    state: &Socket<'_>,
) -> Option<Result<super::Pending<'a>, Errno>> {
    if write {
        let dst = state.fast_udp_peer.get()?;
        if !process.loopback.borrow().has_udp_target(dst) {
            return None;
        }
        let src = state.fast_udp.borrow().as_ref()?.local();
        let vectors = buffer.import(process).ok()?;
        let len = vectors.total_length().min(65507);
        let mut bytes = process.loopback.borrow_mut().take_udp_buf(len);
        if bytes.capacity() < len {
            bytes.try_reserve_exact(len - bytes.len()).ok()?;
        }
        bytes.resize(len, 0);
        let Ok(copied) = vectors.read_at(process, 0, &mut bytes) else {
            process.loopback.borrow_mut().recycle_udp_buf(bytes);
            return None;
        };
        bytes.truncate(copied);
        process.loopback.borrow().send_udp(src, dst, bytes);
        return Some(Ok(super::Pending::Ready(copied)));
    }
    if let Buffer::Slice { address, length } = buffer {
        if length == 0 {
            return Some(Ok(super::Pending::Done));
        }
        if state.received.borrow().is_none()
            && let Some(res) = fast_udp_recv_slice(process, state, address, length, 0, 0, 0)
        {
            return Some(res.map(super::Pending::Ready));
        }
    }
    if buffer.import(process).ok()?.total_length() == 0 {
        return Some(Ok(super::Pending::Done));
    }
    let nonblocking = description.flags() & O_NONBLOCK != 0;
    let receive = Receive::new(process, buffer, None, 0, state.kind).ok()?;
    let op = new_op(
        description,
        FastAction::UdpRecv(receive),
        nonblocking,
        process,
        false,
    )
    .ok()?;
    Some(Ok(super::Pending::Fast(Box::new(op))))
}
