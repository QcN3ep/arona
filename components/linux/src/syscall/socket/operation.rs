// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Socket attempts, blocking retries, and committed result delivery.

use super::{Output, error, install, local, message::Receive};
use crate::{
    file::{
        O_NONBLOCK, OpenFileDescription,
        socket::{Connection, Lease, Received, Socket, Watch},
    },
    process::Process,
    syscall::{abi::*, wait::Deadline},
};
use alloc::{boxed::Box, rc::Rc, vec::Vec};
use runtime::ipc::{self, WaitItem};

pub(in crate::syscall) enum Pending<'a> {
    Create {
        native: Option<net::Socket<'a>>,
        flags: u32,
    },
    Operation(Box<Operation<'a>>),
    Local(Box<local::Operation<'a>>),
    Fast(Box<super::fast::Operation<'a>>),
    Batch(Box<super::batch::Messages<'a>>),
    Pathname(Box<super::pathname::Operation<'a>>),
    Value(Output, usize),
    Bytes(Output, Vec<u8>),
    Ready(usize),
    Done,
}

pub(in crate::syscall) struct Operation<'a> {
    description: Rc<OpenFileDescription<'a>>,
    action: Action,
    lease: Option<Lease<'a>>,
    watch: Watch,
    waiting: bool,
    started: bool,
    progress: bool,
    nonblocking: bool,
    deadline: Deadline,
}

pub(super) enum Action {
    Bind(net::Endpoint),
    Listen(u32),
    Connect {
        endpoint: net::Endpoint,
        finishing: bool,
    },
    Disconnect,
    Accept {
        peer: Option<Output>,
        flags: u32,
    },
    Send {
        send: super::message::Send,
        peer: Option<net::Endpoint>,
    },
    Receive(Receive),
    Endpoint {
        peer: bool,
        output: Output,
    },
    GetOption {
        name: Option<net::OptionName>,
        output: Output,
        checking: bool,
    },
    SetOption(net::OptionName, u32),
    Shutdown(net::Shutdown),
}

impl<'a> Pending<'a> {
    pub fn deadline(&self) -> Option<u64> {
        match self {
            Self::Operation(op) => op.deadline(),
            Self::Local(op) => op.deadline(),
            Self::Fast(op) => op.deadline(),
            _ => None,
        }
    }

    pub fn sigpipe(&self) -> bool {
        matches!(self, Self::Batch(batch) if batch.sigpipe())
    }

    pub(super) fn send_length(&self) -> Option<usize> {
        match self {
            Self::Operation(operation) => match &operation.action {
                Action::Send { send, .. } => Some(send.length()),
                _ => None,
            },
            Self::Local(operation) => operation.send_length(),
            Self::Fast(operation) => operation.send_length(),
            _ => None,
        }
    }

    pub fn needs_broad_poll(&self) -> bool {
        match self {
            Self::Local(operation) => operation.needs_broad_poll(),
            _ => true,
        }
    }
    pub fn take_progress(&mut self) -> bool {
        match self {
            Self::Operation(operation) => core::mem::take(&mut operation.progress),
            Self::Batch(batch) => batch.take_progress(),
            _ => false,
        }
    }

    pub fn poll(
        &mut self,
        process: &mut Process<'a>,
        files: &fs::Client<'a>,
        services: &crate::Services<'a>,
    ) -> Option<SyscallResult> {
        match self {
            Self::Value(output, value) => Some(output.value(process, *value)),
            Self::Bytes(output, bytes) => Some(output.bytes(process, bytes)),
            Self::Done => Some(Ok(0)),
            Self::Ready(value) => Some(Ok(*value)),
            Self::Operation(operation) => match operation.poll(process) {
                Err(error) => Some(operation.action.failure(error)),
                Ok(value) => value.map(Ok),
            },
            Self::Local(operation) => {
                let result = operation.poll(process);
                if result.is_none() {
                    operation.watch_blocked(process);
                }
                result
            }
            Self::Fast(operation) => operation.poll(process),
            Self::Batch(batch) => batch.poll(process, files, services),
            Self::Pathname(operation) => operation.poll(process, files, services),
            Self::Create { native, flags } => match native.as_mut().unwrap().try_complete() {
                Err(net::Error::WouldBlock) if native.as_ref().unwrap().has_pending() => None,
                Ok(net::Completion::Done) => Some(install(
                    process,
                    native.take().unwrap(),
                    *flags,
                    false,
                    [None; 2],
                )),
                Err(reason) => Some(Err(error(reason))),
                Ok(_) => Some(Err(EIO)),
            },
        }
    }

    pub fn interrupt(&self, process: &Process<'_>) -> Option<(bool, SyscallResult)> {
        if let Self::Batch(batch) = self {
            return batch.interrupt(process);
        }
        self.single_interrupt()
    }

    pub(super) fn single_interrupt(&self) -> Option<(bool, SyscallResult)> {
        if let Self::Local(operation) = self {
            return operation.interrupt();
        }
        if let Self::Fast(operation) = self {
            return operation.interrupt();
        }
        if let Self::Pathname(operation) = self {
            return operation.interrupt();
        }
        let Self::Operation(operation) = self else {
            return None;
        };
        if operation
            .lease
            .as_ref()
            .is_some_and(|lease| lease.native.as_ref().is_some_and(net::Socket::has_pending))
        {
            return None;
        }
        if !operation.action.waitable() {
            return None;
        }
        Some((
            !matches!(operation.action, Action::Connect { .. })
                && operation.deadline.deadline().is_none(),
            operation.action.failure(EINTR),
        ))
    }

    pub fn waits<'b>(&'b self, items: &mut Vec<WaitItem<'b>>) {
        match self {
            Self::Create {
                native: Some(native),
                ..
            } => {
                if let Some(call) = native.call() {
                    items.push(WaitItem::new(call, ipc::READABLE));
                }
            }
            Self::Local(operation) => operation.waits(items),
            Self::Batch(batch) => batch.waits(items),
            Self::Pathname(operation) => operation.waits(items),
            Self::Operation(operation) => operation.waits(items),
            Self::Fast(operation) => operation.waits(items),
            _ => {}
        }
    }
}

impl<'a> Operation<'a> {
    pub fn deadline(&self) -> Option<u64> {
        self.deadline.deadline()
    }

    pub(super) fn waits<'b>(&'b self, items: &mut Vec<WaitItem<'b>>) {
        if self.lease.is_none() {
            self.deadline.waits(items);
        }
        self.watch.waits(items);
        if let Some(call) = self
            .lease
            .as_ref()
            .and_then(|lease| lease.native.as_ref())
            .and_then(net::Socket::call)
        {
            items.push(WaitItem::new(call, ipc::READABLE));
        }
    }
}

impl Action {
    fn failure(&self, error: Errno) -> SyscallResult {
        match self {
            Self::Send { send, .. } => send.result(error),
            _ => Err(error),
        }
    }

    fn waitable(&self) -> bool {
        matches!(
            self,
            Self::Connect { .. } | Self::Accept { .. } | Self::Send { .. } | Self::Receive(_)
        )
    }

    fn ready(&self, ready: net::Readiness) -> bool {
        ready.error
            || ready.closed
            || match self {
                Self::Connect { .. } | Self::Send { .. } => ready.writable || ready.write_closed,
                _ => ready.readable || ready.read_closed,
            }
    }

    fn request(&self, kind: net::SocketKind) -> net::Request<'_> {
        match self {
            Self::Bind(endpoint) => net::Request::Bind(*endpoint),
            Self::Disconnect => net::Request::Disconnect,
            Self::Listen(backlog) => net::Request::Listen(*backlog),
            Self::GetOption { checking: true, .. } => net::Request::PeerEndpoint,
            Self::Connect {
                endpoint,
                finishing: false,
            } => net::Request::Connect(*endpoint),
            Self::Connect {
                finishing: true, ..
            }
            | Self::GetOption { name: None, .. } => net::Request::TakeError,
            Self::Accept { .. } => net::Request::Accept,
            Self::Send { send, peer } => match peer {
                Some(peer) => net::Request::SendTo(&send.bytes[send.offset..], *peer),
                None => net::Request::Send(&send.bytes[send.offset..]),
            },
            Self::Receive(receive) => receive.request(kind),
            Self::Endpoint { peer, .. } => {
                if *peer {
                    net::Request::PeerEndpoint
                } else {
                    net::Request::LocalEndpoint
                }
            }
            Self::GetOption {
                name: Some(name), ..
            } => net::Request::GetOption(*name),
            Self::SetOption(name, value) => net::Request::SetOption(*name, *value),
            Self::Shutdown(direction) => net::Request::Shutdown(*direction),
        }
    }
}

impl<'a> Operation<'a> {
    pub(super) fn new(
        description: Rc<OpenFileDescription<'a>>,
        action: Action,
        nonblocking: bool,
        process: &Process<'_>,
    ) -> Result<Self, Errno> {
        let socket = Socket::state(&description);
        let duration = if nonblocking || description.flags() & O_NONBLOCK != 0 {
            None
        } else {
            match action {
                Action::Receive(_) | Action::Accept { .. } => socket.receive_timeout.get(),
                Action::Send { .. } | Action::Connect { .. } => socket.send_timeout.get(),
                _ => None,
            }
        };
        Ok(Self {
            description,
            action,
            lease: None,
            watch: Watch::default(),
            waiting: false,
            started: false,
            progress: false,
            nonblocking,
            deadline: Deadline::new(process.supervisor, duration)?,
        })
    }

    pub(super) fn poll(&mut self, process: &mut Process<'a>) -> Result<Option<usize>, Errno> {
        self.poll_inner(process)
            .or_else(|error| self.action.failure(error).map(Some))
    }

    fn poll_inner(&mut self, process: &mut Process<'a>) -> Result<Option<usize>, Errno> {
        loop {
            let socket = Socket::state(&self.description);
            if self.lease.is_none()
                && let Action::Receive(receive) = &self.action
            {
                if let Some(error) = socket.pending_error.take() {
                    return Err(error);
                }
                if let Some(count) = receive.buffered(process, socket)? {
                    return Ok(Some(count));
                }
            }
            if let Action::GetOption {
                name: None, output, ..
            } = &self.action
                && self.lease.is_none()
                && let Some(error) = socket.pending_error.take()
            {
                return output.value(process, error.number()).map(Some);
            }
            if self.lease.is_none() {
                if self.waiting && self.deadline.expired()? {
                    return Err(if matches!(self.action, Action::Connect { .. }) {
                        EINPROGRESS
                    } else {
                        EAGAIN
                    });
                }
                // A nonblocking I/O attempt reports readiness itself. After WouldBlock,
                // registering a watch returns the current state and covers subsequent changes.
                if self.waiting || matches!(self.action, Action::Connect { .. }) {
                    let Some(ready) = self
                        .watch
                        .poll(Socket::state(&self.description))
                        .map_err(error)?
                    else {
                        return Ok(None);
                    };
                    if self.waiting && !self.action.ready(ready) {
                        return Ok(None);
                    }
                }
                self.lease = Socket::acquire(&self.description).map_err(error)?;
                if self.lease.is_none() {
                    if self.deadline.expired()? {
                        return Err(if matches!(self.action, Action::Connect { .. }) {
                            EINPROGRESS
                        } else {
                            EAGAIN
                        });
                    }
                    return Ok(None);
                }
            }
            let Some(result) = self.attempt()? else {
                return Ok(None);
            };
            let nonblocking = self.nonblocking || self.description.flags() & O_NONBLOCK != 0;
            let socket = Socket::state(&self.description);
            match result {
                // An empty receive queue on an idle TCP socket has no peer to wait for.
                Err(net::Error::WouldBlock)
                    if matches!(self.action, Action::Receive(_))
                        && socket.kind == net::SocketKind::Tcp
                        && socket.connection.get() == Connection::Initial =>
                {
                    return Err(ENOTCONN);
                }
                Err(net::Error::WouldBlock) if self.action.waitable() && !nonblocking => {
                    self.waiting = true;
                    self.watch.invalidate();
                }
                Err(net::Error::InProgress) if matches!(self.action, Action::Connect { .. }) => {
                    if nonblocking {
                        return Err(EINPROGRESS);
                    }
                    if let Action::Connect { finishing, .. } = &mut self.action {
                        *finishing = true;
                    }
                    self.waiting = true;
                    self.watch.invalidate();
                }
                result => {
                    if let Some(count) = self.finish(process, result)? {
                        return Ok(Some(count));
                    }
                }
            }
        }
    }

    fn attempt(&mut self) -> Result<Option<Result<net::Completion<'a>, net::Error>>, Errno> {
        let lease = self.lease.as_mut().unwrap();
        let native = lease.native.as_mut().unwrap();
        if lease.recovering {
            let result = native.try_complete();
            if matches!(result, Err(net::Error::WouldBlock)) && native.has_pending() {
                return Ok(None);
            }
            if native.has_pending() {
                lease.fail();
                return Err(EIO);
            }
            // The previous thread exited. Drop its committed result before reusing the socket.
            drop(result);
            lease.recovering = false;
        }
        if !self.started {
            if Socket::state(&self.description).kind == net::SocketKind::Tcp
                && matches!(
                    self.action,
                    Action::Connect {
                        finishing: false,
                        ..
                    }
                )
            {
                match Socket::state(&self.description).connection.get() {
                    Connection::Initial => {}
                    Connection::Connecting => {
                        let Some(ready) = self
                            .watch
                            .poll(Socket::state(&self.description))
                            .map_err(error)?
                        else {
                            return Ok(None);
                        };
                        if !self.action.ready(ready) {
                            return Err(EALREADY);
                        }
                        if let Action::Connect { finishing, .. } = &mut self.action {
                            *finishing = true;
                        }
                    }
                    Connection::Connected => return Err(EISCONN),
                }
            }
            native
                .start(self.action.request(Socket::state(&self.description).kind))
                .map_err(error)?;
            self.started = true;
            if Socket::state(&self.description).kind == net::SocketKind::Tcp
                && matches!(
                    self.action,
                    Action::Connect {
                        finishing: false,
                        ..
                    }
                )
            {
                Socket::state(&self.description)
                    .connection
                    .set(Connection::Connecting);
            }
        }
        let result = native.try_complete();
        if matches!(result, Err(net::Error::WouldBlock)) && native.has_pending() {
            return Ok(None);
        }
        if native.has_pending() {
            lease.fail();
            return Err(error(result.err().unwrap_or(net::Error::Io)));
        }
        self.started = false;
        self.lease = None;
        // Revisit other waiters now that this attempt has released the shared socket.
        self.progress = true;
        Ok(Some(result))
    }

    fn finish(
        &mut self,
        process: &mut Process<'a>,
        result: Result<net::Completion<'a>, net::Error>,
    ) -> Result<Option<usize>, Errno> {
        let connection = &Socket::state(&self.description).connection;
        if matches!(self.action, Action::GetOption { name: None, .. }) {
            return self.socket_error(process, result);
        }
        if Socket::state(&self.description).kind == net::SocketKind::Tcp
            && matches!(self.action, Action::Connect { .. })
        {
            connection.set(if result.is_ok() {
                Connection::Connected
            } else {
                Connection::Initial
            });
        }
        let completion = result.map_err(|reason| {
            if Socket::state(&self.description).kind == net::SocketKind::Tcp
                && matches!(self.action, Action::Receive(_))
                && reason == net::Error::ConnectionReset
            {
                Socket::state(&self.description).read_eof.set(true);
            }
            if matches!(self.action, Action::Send { .. }) && reason == net::Error::NotConnected {
                if Socket::state(&self.description).kind == net::SocketKind::Udp {
                    EDESTADDRREQ
                } else {
                    EPIPE
                }
            } else {
                error(reason)
            }
        })?;
        let value = match (&mut self.action, completion) {
            (
                Action::Accept { peer, flags },
                net::Completion::Accepted {
                    socket,
                    peer: endpoint,
                },
            ) => {
                if let Some(output) = peer {
                    output.endpoint(process, endpoint)?;
                }
                let state = Socket::state(&self.description);
                install(
                    process,
                    socket,
                    *flags,
                    true,
                    [state.receive_timeout.get(), state.send_timeout.get()],
                )?
            }
            (Action::Receive(receive), net::Completion::Data(data)) => {
                if data.is_empty() && Socket::state(&self.description).kind == net::SocketKind::Tcp
                {
                    if receive.buffers.total_length() != 0 {
                        Socket::state(&self.description).read_eof.set(true);
                    }
                    receive.empty(process)?;
                    return Ok(Some(0));
                }
                *Socket::state(&self.description).received.borrow_mut() =
                    Some(Received { data, offset: 0 });
                return Ok(None);
            }
            (Action::Send { send, .. }, net::Completion::Count(count)) => {
                let finished = send.advance(process, count)?;
                if !finished && !self.nonblocking && self.description.flags() & O_NONBLOCK == 0 {
                    self.waiting = false;
                    return Ok(None);
                }
                send.transferred
            }
            (Action::SetOption(net::OptionName::Ipv6Only, value), net::Completion::Done) => {
                Socket::state(&self.description).ipv6_only.set(*value != 0);
                0
            }
            (Action::Bind(ep), net::Completion::Done) => {
                let state = Socket::state(&self.description);
                if ep.port != 0 {
                    state.local_endpoint.set(Some(*ep));
                    state.ensure_fast_registered(&process.loopback);
                }
                0
            }
            (Action::Listen(backlog), net::Completion::Done) => {
                let state = Socket::state(&self.description);
                let bl = (*backlog as usize).max(16);
                state.listening_backlog.set(Some(bl));
                if let Some(listener) = state.fast_listener.borrow().as_ref() {
                    listener.set_backlog(bl);
                } else {
                    state.ensure_fast_registered(&process.loopback);
                }
                0
            }
            (Action::Endpoint { peer, output }, net::Completion::Endpoint(endpoint)) => {
                let state = Socket::state(&self.description);
                let res = output.endpoint(process, endpoint)?;
                if !*peer && endpoint.port != 0 {
                    state.local_endpoint.set(Some(endpoint));
                    state.ensure_fast_registered(&process.loopback);
                }
                res
            }
            (Action::GetOption { output, .. }, net::Completion::Value(value)) => {
                output.value(process, value as usize)?
            }
            (
                Action::Connect { .. }
                | Action::Disconnect
                | Action::SetOption(_, _)
                | Action::Shutdown(_),
                net::Completion::Done,
            ) => 0,
            _ => return Err(EIO),
        };
        Ok(Some(value))
    }

    fn socket_error(
        &mut self,
        process: &Process<'_>,
        result: Result<net::Completion<'a>, net::Error>,
    ) -> Result<Option<usize>, Errno> {
        let connection = &Socket::state(&self.description).connection;
        if let Action::GetOption {
            name: None,
            output,
            checking: true,
        } = &self.action
        {
            if matches!(result, Ok(net::Completion::Endpoint(_))) {
                connection.set(Connection::Connected);
            }
            return output.value(process, 0).map(Some);
        }
        if let Action::GetOption {
            name: None, output, ..
        } = &self.action
        {
            let value = match result {
                Ok(net::Completion::Done) => {
                    if connection.get() == Connection::Connecting {
                        if let Action::GetOption { checking, .. } = &mut self.action {
                            *checking = true;
                        }
                        return Ok(None);
                    }
                    0
                }
                Ok(_) => return Err(EIO),
                Err(reason) => {
                    connection.set(Connection::Initial);
                    error(reason).number()
                }
            };
            return output.value(process, value).map(Some);
        }
        unreachable!()
    }
}
