// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Resolve Unix socket names for binding, connecting, and sending datagrams.

use super::{Output, Pending, local, peer_output};
use crate::{
    Services,
    file::{
        O_NONBLOCK, OpenFileDescription,
        socketpair::{BindError, ConnectError, Kind, SocketPair},
    },
    process::Process,
    syscall::{
        AT_FDCWD,
        abi::*,
        file::{Buffer, O_CLOEXEC, access, completion, filesystem_error},
        wait,
    },
    vfs::{Lookup, Walk, mount},
};
use alloc::{
    boxed::Box,
    rc::{Rc, Weak},
    vec::Vec,
};
use runtime::ipc::{READABLE, WaitItem};

pub(in crate::syscall) struct Operation<'a> {
    socket: Rc<SocketPair>,
    description: Rc<OpenFileDescription<'a>>,
    action: Action,
    stage: Stage<'a>,
}

enum Action {
    Bind(Rc<[u8]>),
    Connect,
    SendDatagram { bytes: Vec<u8>, flags: usize },
    Accept { output: Option<Output>, flags: u32 },
}

enum Name {
    Pathname(Vec<u8>),
    Abstract(Rc<[u8]>),
}

enum Stage<'a> {
    Resolve(Box<Walk<'a>>),
    Parent(fs::client::PendingMetadata, Vec<u8>),
    Create(fs::client::PendingSocket),
    Connect(Weak<SocketPair>),
    SendDatagram(local::Operation<'a>),
    Accept,
}

pub(super) fn start<'a>(
    process: &Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    number: usize,
    args: [usize; 6],
) -> Result<Pending<'a>, Errno> {
    let OpenFileDescription::SocketPair { state, .. } = description.as_ref() else {
        unreachable!();
    };
    let (action, stage) = if matches!(number, ACCEPT | ACCEPT4) {
        let flags = if number == ACCEPT4 { args[3] as u32 } else { 0 };
        if flags & !(O_NONBLOCK | O_CLOEXEC) != 0 || !state.listening() {
            return Err(EINVAL);
        }
        (
            Action::Accept {
                output: peer_output(process, args[1], args[2])?,
                flags,
            },
            Stage::Accept,
        )
    } else {
        if number == CONNECT && state.listening() {
            return Err(EINVAL);
        }
        let bind = number == BIND;
        match name(process, args[1], args[2])? {
            Name::Abstract(name) if bind => {
                process
                    .namespace
                    .abstract_sockets
                    .bind(state, name)
                    .map_err(|error| match error {
                        BindError::Bound => EINVAL,
                        BindError::Taken => EADDRINUSE,
                    })?;
                return Ok(Pending::Done);
            }
            Name::Abstract(name) => (
                Action::Connect,
                Stage::Connect(lookup_abstract(process, state.kind(), name)?),
            ),
            Name::Pathname(path) => {
                if bind && state.connected() && state.kind() != Kind::SeqPacket {
                    return Err(EOPNOTSUPP);
                }
                let action = if bind {
                    Action::Bind(Rc::from(path.as_slice()))
                } else {
                    Action::Connect
                };
                let walk = lookup_path(process, path, bind)?;
                if bind && !state.begin_bind() {
                    return Err(EINVAL);
                }
                (action, Stage::Resolve(Box::new(walk)))
            }
        }
    };
    Ok(Pending::Pathname(Box::new(Operation {
        socket: Rc::clone(state),
        description,
        action,
        stage,
    })))
}

pub(super) fn send_datagram<'a>(
    process: &Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    buffer: Buffer,
    (address, length): (usize, usize),
    flags: usize,
) -> Result<Pending<'a>, Errno> {
    let OpenFileDescription::SocketPair { state: socket, .. } = description.as_ref() else {
        unreachable!();
    };
    let name = name(process, address, length)?;
    let bytes = local::prepare_datagram(process, socket, buffer, flags)?;
    let walk = match name {
        Name::Pathname(path) => lookup_path(process, path, false)?,
        Name::Abstract(name) => {
            let target = lookup_abstract(process, Kind::Datagram, name)?;
            return Ok(Pending::Local(Box::new(local::Operation::send_datagram(
                process,
                description,
                bytes,
                target,
                flags,
            )?)));
        }
    };
    Ok(Pending::Pathname(Box::new(Operation {
        socket: Rc::clone(socket),
        description,
        action: Action::SendDatagram { bytes, flags },
        stage: Stage::Resolve(Box::new(walk)),
    })))
}

fn name(process: &Process<'_>, address: usize, length: usize) -> Result<Name, Errno> {
    // REFERENCE: https://github.com/torvalds/linux/blob/v6.12/include/uapi/linux/un.h
    if !(3..=110).contains(&length) {
        return Err(EINVAL);
    }
    let mut bytes = wait::read_bytes(process, address, length)?;
    if bytes[..2] != [1, 0] {
        return Err(EAFNOSUPPORT);
    }
    bytes.drain(..2);
    if bytes[0] == 0 {
        return Ok(Name::Abstract(Rc::from(bytes)));
    }
    if let Some(nul) = bytes.iter().position(|&byte| byte == 0) {
        bytes.truncate(nul);
    }
    Ok(Name::Pathname(bytes))
}

fn lookup_path<'a>(process: &Process<'a>, path: Vec<u8>, bind: bool) -> Result<Walk<'a>, Errno> {
    let identity = (process.credentials.euid != 0).then(|| process.credentials.effective());
    Walk::new(
        Lookup::from_name(process, AT_FDCWD, path)?,
        !bind,
        bind,
        identity,
    )
}

fn lookup_abstract(
    process: &Process<'_>,
    kind: Kind,
    name: Rc<[u8]>,
) -> Result<Weak<SocketPair>, Errno> {
    process
        .namespace
        .abstract_sockets
        .lookup(kind, name)
        .ok_or(ECONNREFUSED)
}

impl<'a> Operation<'a> {
    pub fn poll(
        &mut self,
        process: &mut Process<'a>,
        files: &fs::Client<'a>,
        services: &Services<'a>,
    ) -> Option<SyscallResult> {
        let result = match &mut self.stage {
            Stage::Resolve(walk) => match walk.poll(process, files, services)? {
                Ok(resolved) => self.resolved(process, files, resolved),
                Err(error) => Err(error),
            },
            Stage::Parent(request, path) => match completion(request.try_complete())? {
                Ok(info) => access::permit(
                    &info,
                    access::W_OK | access::X_OK,
                    &process.credentials.effective(),
                )
                .and_then(|_| create_node(process, files, path))
                .map(|request| {
                    self.stage = Stage::Create(request);
                    None
                }),
                Err(error) => Err(filesystem_error(error)),
            },
            Stage::Create(request) => match completion(request.try_complete())? {
                Ok((info, node)) => {
                    let mut registry = process.namespace.unix_sockets.borrow_mut();
                    registry.retain(|_, socket| socket.strong_count() != 0);
                    registry.insert((info.device, info.inode), Rc::downgrade(&self.socket));
                    if let Action::Bind(address) = &self.action {
                        self.socket.bind(Rc::clone(address), node);
                    }
                    Ok(Some(0))
                }
                Err(fs::Error::AlreadyExists) => Err(EADDRINUSE),
                Err(error) => Err(filesystem_error(error)),
            },
            Stage::Connect(listener) => match listener.upgrade() {
                Some(listener) => self.connect(&listener),
                None => Err(ECONNREFUSED),
            },
            Stage::SendDatagram(operation) => return operation.poll(process),
            Stage::Accept => self.accept(process),
        };
        match result {
            Ok(result) => result.map(Ok),
            Err(error) => Some(Err(error)),
        }
    }

    fn resolved(
        &mut self,
        process: &Process<'a>,
        files: &fs::Client<'a>,
        resolved: crate::vfs::Resolved<'a>,
    ) -> Result<Option<usize>, Errno> {
        if matches!(self.action, Action::Bind(_)) {
            if resolved.info.is_some() {
                return Err(EADDRINUSE);
            }
            if resolved.local {
                return Err(EROFS);
            }
            let (parent, _) = mount::split(&resolved.path);
            self.stage = Stage::Parent(
                files
                    .start_metadata_at(None, parent, true)
                    .map_err(filesystem_error)?,
                resolved.path,
            );
            return Ok(None);
        }
        let info = resolved.info.ok_or(ENOENT)?;
        if info.mode & 0o170000 != 0o140000 {
            return Err(ECONNREFUSED);
        }
        access::permit(&info, access::W_OK, &process.credentials.effective())?;
        let listener = process
            .namespace
            .unix_sockets
            .borrow()
            .get(&(info.device, info.inode))
            .and_then(Weak::upgrade)
            .ok_or(ECONNREFUSED)?;
        if let Action::SendDatagram { bytes, flags } = &mut self.action {
            if listener.kind() != Kind::Datagram {
                return Err(EPROTOTYPE);
            }
            let mut operation = local::Operation::send_datagram(
                process,
                Rc::clone(&self.description),
                core::mem::take(bytes),
                Rc::downgrade(&listener),
                *flags,
            )?;
            if let Some(result) = operation.poll(process) {
                return result.map(Some);
            }
            self.stage = Stage::SendDatagram(operation);
            return Ok(None);
        }
        let result = self.connect(&listener)?;
        if result.is_none() {
            self.stage = Stage::Connect(Rc::downgrade(&listener));
        }
        Ok(result)
    }

    fn connect(&self, listener: &SocketPair) -> Result<Option<usize>, Errno> {
        if self.socket.connected() {
            return Err(EISCONN);
        }
        match self.socket.connect(listener) {
            Ok(true) => Ok(Some(0)),
            Ok(false) => self.would_block(),
            Err(ConnectError::Refused) => Err(ECONNREFUSED),
            Err(ConnectError::WrongType) => Err(EPROTOTYPE),
            Err(ConnectError::NoMemory) => Err(ENOMEM),
        }
    }

    fn accept(&self, process: &mut Process<'a>) -> Result<Option<usize>, Errno> {
        let Action::Accept { output, flags } = &self.action else {
            unreachable!()
        };
        let Some(connection) = self.socket.pending_connection() else {
            return self.would_block();
        };
        let fd = process
            .files
            .insert(local::descriptor(Rc::clone(&connection), *flags), 0)
            .ok_or(EMFILE)?;
        if let Some(output) = output
            && let Err(error) = output.unix_address(process, connection.address(true).as_deref())
        {
            process.files.close(fd);
            return Err(error);
        }
        self.socket.pop_connection();
        Ok(Some(fd))
    }

    fn would_block(&self) -> Result<Option<usize>, Errno> {
        if self.description.flags() & O_NONBLOCK != 0 {
            Err(EAGAIN)
        } else {
            Ok(None)
        }
    }

    pub fn interrupt(&self) -> Option<(bool, SyscallResult)> {
        match &self.stage {
            Stage::SendDatagram(operation) => operation.interrupt(),
            Stage::Accept => Some((true, Err(EINTR))),
            Stage::Connect(_) => Some((false, Err(EINTR))),
            _ => None,
        }
    }

    pub fn waits<'b>(&'b self, items: &mut Vec<WaitItem<'b>>) {
        let call = match &self.stage {
            Stage::Resolve(walk) => {
                items.extend(walk.wait());
                return;
            }
            Stage::Parent(request, _) => request.call(),
            Stage::Create(request) => Some(request.call()),
            Stage::SendDatagram(operation) => {
                operation.waits(items);
                return;
            }
            _ => None,
        };
        if let Some(call) = call {
            items.push(WaitItem::new(call, READABLE));
        }
    }
}

impl Drop for Operation<'_> {
    fn drop(&mut self) {
        if matches!(self.action, Action::Bind(_)) {
            self.socket.end_bind();
        }
    }
}

fn create_node(
    process: &Process<'_>,
    files: &fs::Client<'_>,
    path: &[u8],
) -> Result<fs::client::PendingSocket, Errno> {
    let owner = fs::CreateOwner {
        uid: process.credentials.euid,
        gid: process.credentials.egid,
        groups: &[],
    };
    files
        .start_create_socket_at(None, path, 0o777 & !process.umask, owner)
        .map_err(filesystem_error)
}
