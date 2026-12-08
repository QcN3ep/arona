// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Mount management, file sessions, and request dispatch.

mod detached;
mod image;
mod path;
mod text;
mod window;
mod xattr;

use crate::{
    Error, Metadata, ReadAt,
    archive::Archive,
    block::Disk,
    namespace::{Directory, File, MountOwner, MountSource, Namespace, OpenInode},
    protocol,
    records::RecordPool,
};
use alloc::{collections::BTreeMap, rc::Rc, vec, vec::Vec};
use runtime::{
    Channel, Handle, KernelError, Memory, Port, Rights,
    ipc::{self, Message, PEER_CLOSED, PortPacket, READABLE, ReceivedMessage, WaitItem, WaitMode},
};

const PAGE_SIZE: usize = 4096;
const KEY_CONTROL: u64 = 1;
const TAG_CLIENT: u64 = 1 << 62;
const TAG_MOUNT: u64 = 2 << 62;
const TAG_FILE: u64 = 3 << 62;
const KEY_MASK: u64 = (1 << 62) - 1;

/// Task capabilities required to run the file service.
pub const REQUIRED_RIGHTS: Rights = runtime::process::REQUIRED_RIGHTS
    .union(Rights::CREATE_EVENT)
    .union(Rights::CREATE_PORT);

struct ClientSession {
    pool: RecordPool,
    channel: Handle<Channel>,
    foreign_mounts: Vec<Vec<u8>>,
}

struct MountChannel {
    client: Option<u64>,
    channel: Handle<Channel>,
    id: u64,
}

struct FileSession {
    pool: RecordPool,
    channel: Handle<Channel>,
    node: Rc<Node>,
}

enum Node {
    File(File, FileAccess),
    Path(File),
    Directory(Rc<Directory>),
}

struct FileAccess {
    writable: bool,
    inode: text::Inode,
    lease: core::cell::RefCell<Option<text::Lease>>,
}

struct TrackedEntry {
    opened: crate::dentry::Name,
    entry: Rc<crate::dentry::Entry>,
}

struct ServiceState {
    port: Handle<Port>,
    next_key: u64,
    clients: BTreeMap<u64, ClientSession>,
    mounts: BTreeMap<u64, MountChannel>,
    detached: BTreeMap<u64, detached::Detached>,
    next_mount: u64,
    files: BTreeMap<u64, FileSession>,
    sessions: BTreeMap<(u64, u64), Rc<Node>>,
    session_entries: BTreeMap<(u64, u64), TrackedEntry>,
    directories: BTreeMap<u64, Rc<Directory>>,
    anonymous: crate::tmpfs::Tmpfs,
    text_access: text::TextAccess,
    images: Vec<image::Claim>,
}

impl ServiceState {
    fn new(task: &Handle<runtime::Task>, control: &Handle<Channel>) -> Result<Self, Error> {
        let port = task.port(Rights::READ | Rights::WRITE | Rights::WAIT)?;
        port.bind(control, KEY_CONTROL, READABLE | PEER_CLOSED, false)?;
        Ok(Self {
            port,
            next_key: 1,
            clients: BTreeMap::new(),
            mounts: BTreeMap::new(),
            detached: BTreeMap::new(),
            next_mount: 0,
            files: BTreeMap::new(),
            sessions: BTreeMap::new(),
            session_entries: BTreeMap::new(),
            directories: BTreeMap::new(),
            anonymous: crate::tmpfs::Tmpfs::new()?,
            text_access: text::TextAccess::default(),
            images: Vec::new(),
        })
    }

    fn alloc_key(&mut self, tag: u64) -> Result<u64, Error> {
        let id = self.next_key;
        if id > KEY_MASK {
            return Err(Error::NoSpace);
        }
        self.next_key = id + 1;
        Ok(tag | id)
    }

    fn add_client(&mut self, channel: Handle<Channel>) -> Result<u64, Error> {
        let key = self.alloc_key(TAG_CLIENT)?;
        self.port
            .bind(&channel, key, READABLE | PEER_CLOSED, false)?;
        self.clients.insert(
            key,
            ClientSession {
                pool: RecordPool::default(),
                channel,
                foreign_mounts: Vec::new(),
            },
        );
        Ok(key)
    }

    fn add_mount(&mut self, channel: Handle<Channel>, client: Option<u64>) -> Result<(), Error> {
        let key = self.alloc_key(TAG_MOUNT)?;
        self.port
            .bind(&channel, key, READABLE | PEER_CLOSED, false)?;
        let id = self.next_mount;
        self.next_mount += 1;
        self.mounts.insert(
            key,
            MountChannel {
                client,
                channel,
                id,
            },
        );
        Ok(())
    }

    fn add_file(&mut self, session: FileSession) -> Result<(), Error> {
        let key = self.alloc_key(TAG_FILE)?;
        self.port
            .bind(&session.channel, key, READABLE | PEER_CLOSED, false)?;
        if let Node::Directory(directory) = session.node.as_ref() {
            self.directories.insert(directory.id, Rc::clone(directory));
        }
        self.files.insert(key, session);
        Ok(())
    }

    fn release_node(&mut self, node: Rc<Node>, namespace: &Namespace) -> Result<(), Error> {
        if let Node::Directory(directory) = node.as_ref()
            && Rc::strong_count(&node) == 1
        {
            self.directories.remove(&directory.id);
        }
        let identity = match node.as_ref() {
            Node::File(_, access) => Some(access.inode),
            Node::Path(file) => file.metadata().ok().map(|m| (m.device, m.inode)),
            Node::Directory(_) => None,
        };
        drop(node);
        if let Some(identity) = identity {
            namespace.close_cached(identity);
        }
        namespace.reclaim_files()
    }

    fn remove_file(&mut self, key: u64, namespace: &Namespace) -> Result<(), Error> {
        let _ = self.port.unbind(key);
        if let Some(session) = self.files.remove(&key) {
            self.release_node(session.node, namespace)?;
        }
        Ok(())
    }

    fn file_node(&self, file: File, writable: bool, truncate: bool) -> Result<Node, Error> {
        let info = file.metadata()?;
        let inode = (info.device, info.inode);
        let lease = if writable || truncate {
            Some(self.text_access.acquire(inode, true)?)
        } else {
            None
        };
        if truncate {
            file.truncate(0)?;
        }
        let lease = if writable { lease } else { None };
        Ok(Node::File(
            file,
            FileAccess {
                writable,
                inode,
                lease: core::cell::RefCell::new(lease),
            },
        ))
    }

    fn add_session(&mut self, owner: u64, id: u64, node: Node) -> Result<(), Error> {
        if id == 0 || self.sessions.contains_key(&(owner, id)) {
            return Err(Error::InvalidRequest);
        }
        if let Node::Directory(directory) = &node {
            self.directories.insert(directory.id, Rc::clone(directory));
        }
        self.sessions.insert((owner, id), Rc::new(node));
        Ok(())
    }

    fn close_session(&mut self, owner: u64, id: u64, namespace: &Namespace) -> Result<(), Error> {
        self.session_entries.remove(&(owner, id));
        if let Some(node) = self.sessions.remove(&(owner, id)) {
            self.release_node(node, namespace)?;
        }
        Ok(())
    }

    fn remove_client(&mut self, key: u64, namespace: &Namespace) -> Result<(), Error> {
        let _ = self.port.unbind(key);
        self.clients.remove(&key);
        let ids: Vec<_> = self
            .sessions
            .range((key, 0)..=(key, u64::MAX))
            .map(|(key, _)| key.1)
            .collect();
        for id in ids {
            self.close_session(key, id, namespace)?;
        }
        Ok(())
    }

    fn check_mount_writers(&self, device: u64) -> Result<(), Error> {
        let nodes = self
            .sessions
            .values()
            .chain(self.files.values().map(|session| &session.node));
        for node in nodes {
            if let Node::File(_, access) = node.as_ref()
                && access.writable
                && access.inode.0 == device
            {
                return Err(Error::Busy);
            }
        }
        Ok(())
    }

    fn reclaim_closed(
        &mut self,
        task: &'static Handle<runtime::Task>,
        namespace: &Namespace,
    ) -> Result<(), Error> {
        detached::reclaim_closed(self);
        // A client may close a file session just before sending an unmount request.
        let mut closed = Vec::new();
        for (&key, session) in &self.files {
            let item = WaitItem::new(&session.channel, READABLE | PEER_CLOSED);
            match ipc::wait_many(&[item], WaitMode::Poll) {
                Ok(ready) if ready.ready == PEER_CLOSED => closed.push(key),
                Ok(_) | Err(runtime::Error::Kernel(KernelError::WouldBlock)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        for key in closed {
            self.remove_file(key, namespace)?;
        }
        let closed: Vec<_> = self
            .clients
            .iter()
            .filter_map(|(&key, session)| {
                ipc::wait_many(
                    &[WaitItem::new(&session.channel, READABLE | PEER_CLOSED)],
                    WaitMode::Poll,
                )
                .ok()
                .filter(|ready| ready.ready & PEER_CLOSED != 0)
                .map(|_| key)
            })
            .collect();
        for key in closed {
            drain_client(task, namespace, self, key)?;
        }
        Ok(())
    }
}

pub fn run(task: &'static Handle<runtime::Task>, control: Handle<Channel>) -> Result<(), Error> {
    let mut startup = control.receive(WaitMode::Forever)?;
    let reply = startup.take_reply().ok_or(Error::InvalidRequest)?;
    let archive = match load_archive(startup) {
        Ok(archive) => archive,
        Err(error) => {
            protocol::respond(reply, Err(error))?;
            return Err(error);
        }
    };
    protocol::respond(reply, Ok(Message::new(protocol::SUCCESS, &[])?))?;
    let namespace = Namespace::new(archive);
    serve(task, control, &namespace)
}

fn load_archive(mut startup: ReceivedMessage) -> Result<Archive, Error> {
    if startup.tag != protocol::START || startup.handles().len() != 1 {
        return Err(Error::InvalidRequest);
    }
    let [length] = *startup.words() else {
        return Err(Error::InvalidRequest);
    };
    let frames = take_frames(&mut startup, Rights::READ)?;
    Archive::new(
        frames,
        usize::try_from(length).map_err(|_| Error::InvalidRequest)?,
    )
}

pub(crate) fn serve(
    task: &'static Handle<runtime::Task>,
    control: Handle<Channel>,
    namespace: &Namespace,
) -> Result<(), Error> {
    let mut state = ServiceState::new(task, &control)?;
    let mut packets = [PortPacket { key: 0, signals: 0 }; 32];
    loop {
        let count = state.port.wait(&mut packets, WaitMode::Forever)?;
        for packet in &packets[..count] {
            if packet.key == KEY_CONTROL {
                if drain_control(task, &control, namespace, &mut state)? {
                    drop(state);
                    return namespace.shutdown();
                }
                continue;
            }
            match packet.key & !KEY_MASK {
                TAG_FILE => drain_file(task, namespace, &mut state, packet.key)?,
                TAG_CLIENT => drain_client(task, namespace, &mut state, packet.key)?,
                TAG_MOUNT if state.detached.contains_key(&packet.key) => {
                    detached::drain(namespace, &mut state, packet.key)?;
                }
                TAG_MOUNT => drain_mount(task, namespace, &mut state, packet.key)?,
                _ => {}
            }
        }
    }
}

fn drain_control(
    task: &'static Handle<runtime::Task>,
    control: &Handle<Channel>,
    namespace: &Namespace,
    state: &mut ServiceState,
) -> Result<bool, Error> {
    loop {
        match control.receive(WaitMode::Poll) {
            Ok(mut request) => {
                if let Some(reply) = request.take_reply() {
                    if request.tag == protocol::UNMOUNT {
                        let clients: Vec<_> = state.clients.keys().copied().collect();
                        for key in clients {
                            drain_client(task, namespace, state, key)?;
                        }
                        state.reclaim_closed(task, namespace)?;
                    }
                    let response = admin(task, namespace, state, request);
                    protocol::respond(reply, namespace.observe_error(response))?;
                }
            }
            Err(runtime::Error::Kernel(KernelError::WouldBlock)) => return Ok(false),
            Err(runtime::Error::Kernel(KernelError::EndOfStream)) => return Ok(true),
            Err(error) => return Err(error.into()),
        }
    }
}

fn drain_mount(
    task: &'static Handle<runtime::Task>,
    namespace: &Namespace,
    state: &mut ServiceState,
    key: u64,
) -> Result<(), Error> {
    loop {
        let Some(mount) = state.mounts.get(&key) else {
            return Ok(());
        };
        let id = mount.id;
        let client = mount.client;
        match mount.channel.receive(WaitMode::Poll) {
            Ok(mut request) => {
                if let Some(reply) = request.take_reply() {
                    if matches!(
                        request.tag,
                        protocol::UNMOUNT_MEMORY
                            | protocol::EXPIRE_MOUNT
                            | protocol::REMOUNT_MEMORY
                            | protocol::RECONFIGURE_MOUNT
                    ) {
                        state.reclaim_closed(task, namespace)?;
                        // File closes travel on a different channel from the mount request.
                        let clients: Vec<_> = state.clients.keys().copied().collect();
                        for client in clients {
                            drain_client(task, namespace, state, client)?;
                        }
                    }
                    protocol::respond(
                        reply,
                        namespace.observe_error(mount_admin(
                            task, namespace, state, id, client, request,
                        )),
                    )?;
                }
            }
            Err(runtime::Error::Kernel(KernelError::WouldBlock)) => return Ok(()),
            Err(runtime::Error::Kernel(KernelError::EndOfStream)) => {
                let _ = state.port.unbind(key);
                if let Some(mount) = state.mounts.remove(&key) {
                    detached::release_owner(state, mount.id);
                    namespace.release_user_mounts(mount.id);
                }
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn drain_file(
    task: &'static Handle<runtime::Task>,
    namespace: &Namespace,
    state: &mut ServiceState,
    key: u64,
) -> Result<(), Error> {
    loop {
        let Some(session) = state.files.get(&key) else {
            return Ok(());
        };
        match session.channel.receive(WaitMode::Poll) {
            Ok(mut request) => {
                if let Some(reply) = request.take_reply() {
                    // An exported inode channel does not carry authority to assert a Unix identity.
                    let response = if request.tag == protocol::XATTR {
                        Err(Error::Unsupported)
                    } else if let Node::Directory(directory) = session.node.as_ref() {
                        let directory = Rc::clone(directory);
                        path::directory(task, namespace, &directory, &session.pool, request)
                    } else {
                        node_request(task, namespace, &session.node, &session.pool, request)
                    };
                    protocol::respond(reply, namespace.observe_error(response))?;
                }
            }
            Err(runtime::Error::Kernel(KernelError::WouldBlock)) => return Ok(()),
            Err(runtime::Error::Kernel(KernelError::EndOfStream)) => {
                return state.remove_file(key, namespace);
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn drain_client(
    task: &'static Handle<runtime::Task>,
    namespace: &Namespace,
    state: &mut ServiceState,
    key: u64,
) -> Result<(), Error> {
    loop {
        let received = match state.clients.get(&key) {
            Some(session) => session.channel.receive(WaitMode::Poll),
            None => return Ok(()),
        };
        match received {
            Ok(mut request) => {
                let id = request.tag >> 8;
                request.tag &= 0xff;
                if request.tag == protocol::CLOSE
                    && request.words().is_empty()
                    && request.handles().is_empty()
                {
                    state.close_session(key, id, namespace)?;
                    continue;
                }
                if let Some(reply) = request.take_reply() {
                    let opens = matches!(
                        request.tag,
                        protocol::OPEN
                            | protocol::CREATE
                            | protocol::OPEN_DIRECTORY
                            | protocol::CREATE_ANONYMOUS
                            | protocol::REOPEN_FILE
                            | protocol::OPEN_INODE
                    ) || request.tag == protocol::RELATIVE
                        && request.words().first().is_some_and(|op| {
                            matches!(
                                *op & 0xff,
                                protocol::OPEN | protocol::OPEN_DIRECTORY | protocol::CREATE_SOCKET
                            ) || *op & 0xff == protocol::RESOLVE && *op >> 32 == 1
                        });
                    let response = if opens && (id == 0 || state.sessions.contains_key(&(key, id)))
                    {
                        Err(Error::InvalidRequest)
                    } else if id != 0 && !opens {
                        session_request(task, namespace, state, key, id, request)
                    } else {
                        if request.tag == protocol::STATFS
                            || request.tag == protocol::RELATIVE
                                && request
                                    .words()
                                    .first()
                                    .is_some_and(|op| *op & 0xff == protocol::STATFS)
                        {
                            state.reclaim_closed(task, namespace)?;
                        }
                        client_request(task, namespace, state, key, id, request)
                    };
                    protocol::respond(reply, namespace.observe_error(response))?;
                }
            }
            Err(runtime::Error::Kernel(KernelError::WouldBlock)) => return Ok(()),
            Err(runtime::Error::Kernel(KernelError::EndOfStream)) => {
                state.remove_client(key, namespace)?;
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn admin(
    task: &'static Handle<runtime::Task>,
    namespace: &Namespace,
    state: &mut ServiceState,
    mut request: ReceivedMessage,
) -> Result<Message, Error> {
    let words = request.words().to_vec();
    match (request.tag, words.as_slice()) {
        (protocol::CONNECT, []) if request.handles().len() == 1 => {
            state.add_client(take_channel(&mut request, Rights::READ | Rights::WAIT)?)?;
        }
        (protocol::CONNECT_MOUNT, []) if matches!(request.handles().len(), 1 | 2) => {
            let mount = take_channel(&mut request, Rights::READ_WRITE | Rights::WAIT)?;
            let client = if request.handles().is_empty() {
                None
            } else {
                Some(state.add_client(take_channel(&mut request, Rights::READ | Rights::WAIT)?)?)
            };
            if let Err(error) = state.add_mount(mount, client) {
                if let Some(key) = client {
                    state.remove_client(key, namespace)?;
                }
                return Err(error);
            }
        }
        (protocol::MOUNT, [length, start, size, inline @ ..]) => {
            let path = decode_path(&mut request, *length, inline, 1)?;
            let channel = take_channel(&mut request, protocol::CHANNEL_RIGHTS)?;
            let session = devmgr::block::Session::from_channel(channel)?;
            let disk = Rc::new(Disk::new(task, session)?);
            namespace.mount(&path, disk, *start, *size)?;
        }
        (protocol::MOUNT_HUGEPAGES, [length, capacity, inline @ ..]) => {
            let path = decode_path(&mut request, *length, inline, 0)?;
            namespace.mount_hugepages(
                task,
                &path,
                MountOwner::Service,
                usize::try_from(*capacity).map_err(|_| Error::InvalidRequest)?,
                MountSource::default(),
            )?;
        }
        (protocol::TMPFS, [length, capacity, inline @ ..]) => {
            let capacity = usize::try_from(*capacity).map_err(|_| Error::InvalidRequest)?;
            let path = decode_path(&mut request, *length, inline, 0)?;
            namespace.mount_tmpfs(&path, capacity)?;
        }
        (protocol::UNMOUNT, [length, inline @ ..]) => {
            let path = decode_path(&mut request, *length, inline, 0)?;
            namespace.unmount(&path)?;
        }
        _ => return Err(Error::InvalidRequest),
    }
    Ok(Message::new(protocol::SUCCESS, &[])?)
}

fn mount_admin(
    task: &'static Handle<runtime::Task>,
    namespace: &Namespace,
    state: &mut ServiceState,
    channel: u64,
    client: Option<u64>,
    mut request: ReceivedMessage,
) -> Result<Message, Error> {
    if request.tag == protocol::PREPARE_TMPFS {
        return detached::prepare(task, state, channel, request);
    }
    if matches!(request.tag, protocol::MOUNT_IMAGE | protocol::PREPARE_IMAGE) {
        detached::reclaim_closed(state);
        return image::mount(
            task,
            namespace,
            state,
            channel,
            client.ok_or(Error::InvalidRequest)?,
            request,
        );
    }
    let words = request.words().to_vec();
    match (request.tag, words.as_slice()) {
        (protocol::MOUNT_HUGEPAGES, [length, capacity, inline @ ..]) => {
            let (path, source) = decode_mount_target(&mut request, *length, inline, 0)?;
            namespace.mount_hugepages(
                task,
                &path,
                MountOwner::User(channel),
                usize::try_from(*capacity).map_err(|_| Error::InvalidRequest)?,
                source,
            )?;
        }
        (
            protocol::MOUNT_TMPFS | protocol::MOUNT_TMPFS_READ_ONLY,
            [length, capacity, inline @ ..],
        ) => {
            let (path, source) = decode_mount_target(&mut request, *length, inline, 0)?;
            namespace.mount_tmpfs_user(
                &path,
                channel,
                usize::try_from(*capacity).map_err(|_| Error::InvalidRequest)?,
                request.tag == protocol::MOUNT_TMPFS_READ_ONLY,
                source,
            )?;
        }
        (protocol::RECONFIGURE_MOUNT, [device, inode, capacity, flags @ 0..=5])
            if request.handles().is_empty() =>
        {
            let capacity = usize::try_from(*capacity).map_err(|_| Error::InvalidRequest)?;
            namespace.reconfigure_mount(
                (*device, *inode),
                channel,
                (flags & 1 != 0).then_some(capacity),
                (flags & 6 != 0).then_some(flags & 4 != 0),
                |device| state.check_mount_writers(device),
            )?;
        }
        (protocol::REMOUNT_MEMORY, [length, flags @ 0..=3, inline @ ..]) => {
            let path = decode_path(&mut request, *length, inline, 0)?;
            namespace.remount_user_memory(
                &path,
                channel,
                flags & 1 != 0,
                flags & 2 != 0,
                |device| state.check_mount_writers(device),
            )?;
        }
        (protocol::MOUNT_BLOCK, [length, start, size, kind, inline @ ..])
            if request.handles().len() == 2 =>
        {
            let (path, source) = decode_mount_target(&mut request, *length, inline, 1)?;
            let device_channel = take_channel(&mut request, protocol::CHANNEL_RIGHTS)?;
            let session = devmgr::block::Session::from_channel(device_channel)?;
            let (kind, read_only) = protocol::decode_block_mount_options(*kind)?;
            let mut disk = Disk::new(task, session)?;
            if read_only {
                disk.restrict_writes();
            }
            namespace.mount_block(
                &path,
                Rc::new(disk),
                *start..start.checked_add(*size).ok_or(Error::InvalidData)?,
                MountOwner::User(channel),
                kind,
                source,
            )?;
        }
        (protocol::UNMOUNT_MEMORY | protocol::EXPIRE_MOUNT, [length, inline @ ..]) => {
            let (report, inline) = match inline {
                [u64::MAX] => (true, &[][..]),
                _ => (false, inline),
            };
            let path = decode_path(&mut request, *length, inline, 0)?;
            let device = namespace.unmount_user_memory(
                &path,
                channel,
                request.tag == protocol::EXPIRE_MOUNT,
            )?;
            if report {
                return Ok(Message::new(protocol::SUCCESS, &[device])?);
            }
        }
        _ => return Err(Error::InvalidRequest),
    }
    Ok(Message::new(protocol::SUCCESS, &[])?)
}

fn client_request(
    task: &'static Handle<runtime::Task>,
    namespace: &Namespace,
    state: &mut ServiceState,
    client_key: u64,
    id: u64,
    request: ReceivedMessage,
) -> Result<Message, Error> {
    if request.tag == protocol::SET_FOREIGN_MOUNTS {
        return set_foreign_mounts(state, client_key, request);
    }
    if request.tag == protocol::VOLUME_INFO {
        let mut request = request;
        let [index] = *request.words() else {
            return Err(Error::InvalidRequest);
        };
        if request.handles().len() != 1 {
            return Err(Error::InvalidRequest);
        }
        let index = usize::try_from(index).map_err(|_| Error::InvalidRequest)?;
        let mut output = take_frames(&mut request, Rights::WRITE)?;
        let Some(volume) = namespace.volume(index)? else {
            return Ok(Message::new(protocol::SUCCESS, &[0])?);
        };
        let bytes = volume.encode();
        output.write(0, &bytes)?;
        return Ok(Message::new(protocol::SUCCESS, &[bytes.len() as u64])?);
    }
    if request.tag == protocol::SYNC {
        if !request.words().is_empty() || !request.handles().is_empty() {
            return Err(Error::InvalidRequest);
        }
        namespace.sync()?;
        return Ok(Message::new(protocol::SUCCESS, &[])?);
    }
    if request.tag == protocol::RELATIVE {
        return path::relative(task, namespace, state, client_key, id, request);
    }
    if matches!(
        request.tag,
        protocol::OPEN
            | protocol::CREATE
            | protocol::OPEN_DIRECTORY
            | protocol::CREATE_ANONYMOUS
            | protocol::REOPEN_FILE
            | protocol::OPEN_INODE
    ) {
        let node = if request.tag == protocol::OPEN_INODE {
            open_inode(namespace, state, &request)?
        } else if request.tag == protocol::REOPEN_FILE {
            let [source, mode @ 0..=7] = *request.words() else {
                return Err(Error::InvalidRequest);
            };
            if !request.handles().is_empty() || mode & 1 != 0 && mode != 1 {
                return Err(Error::InvalidRequest);
            }
            let source = state
                .sessions
                .get(&(client_key, source))
                .ok_or(Error::NotFound)?;
            let file = match source.as_ref() {
                Node::File(file, _) | Node::Path(file) => file.reopen_regular()?,
                Node::Directory(_) => return Err(Error::IsDirectory),
            };
            if mode & 6 != 0 {
                file.check_writable()?;
            }
            if mode & 1 != 0 {
                Node::Path(file)
            } else {
                state.file_node(file, mode & 2 != 0, mode & 4 != 0)?
            }
        } else if request.tag == protocol::CREATE_ANONYMOUS {
            let [mode, uid, gid, seals] = *request.words() else {
                return Err(Error::InvalidRequest);
            };
            if !request.handles().is_empty() {
                return Err(Error::InvalidRequest);
            }
            let mode = u16::try_from(mode).map_err(|_| Error::InvalidRequest)?;
            let uid = u32::try_from(uid).map_err(|_| Error::InvalidRequest)?;
            let gid = u32::try_from(gid).map_err(|_| Error::InvalidRequest)?;
            let seals = u32::try_from(seals).map_err(|_| Error::InvalidRequest)?;
            if seals & !crate::SUPPORTED_SEALS != 0 {
                return Err(Error::InvalidRequest);
            }
            let file = namespace.create_anonymous(&state.anonymous, mode, uid, gid, seals)?;
            state.file_node(file, true, false)?
        } else {
            open(namespace, state, request)?
        };
        let response = session_response(
            &state
                .clients
                .get(&client_key)
                .ok_or(Error::InvalidRequest)?
                .pool,
            &node,
            None,
        )?;
        state.add_session(client_key, id, node)?;
        return Ok(response);
    }
    directory(task, namespace, request)
}

fn open_inode(
    namespace: &Namespace,
    state: &ServiceState,
    request: &ReceivedMessage,
) -> Result<Node, Error> {
    let [mount, inode, mode @ 0..=15] = *request.words() else {
        return Err(Error::InvalidRequest);
    };
    if !request.handles().is_empty() || mode & 1 != 0 && mode & 6 != 0 {
        return Err(Error::InvalidRequest);
    }
    let node = match namespace.open_inode(mount, inode)? {
        OpenInode::File(file) => {
            if mode & 1 == 0
                && crate::FileType::from_mode(file.metadata()?.mode)
                    == crate::FileType::SymbolicLink
            {
                return Err(Error::TooManyLinks);
            }
            if mode & 8 != 0 {
                return Err(Error::NotDirectory);
            }
            if mode & 1 != 0 {
                Node::Path(file)
            } else {
                if mode & 6 != 0 {
                    file.check_writable()?;
                }
                state.file_node(file, mode & 2 != 0, mode & 4 != 0)?
            }
        }
        OpenInode::Directory(directory) => {
            if mode & 6 != 0 {
                return Err(Error::IsDirectory);
            }
            Node::Directory(directory)
        }
    };
    Ok(node)
}

fn set_foreign_mounts(
    state: &mut ServiceState,
    client_key: u64,
    mut request: ReceivedMessage,
) -> Result<Message, Error> {
    let [count, total_bytes] = *request.words() else {
        return Err(Error::InvalidRequest);
    };
    if count > 32 || total_bytes > PAGE_SIZE as u64 || request.handles().len() != 1 {
        return Err(Error::InvalidRequest);
    }
    let total = total_bytes as usize;
    let input = take_frames(&mut request, Rights::READ)?;
    if total as u64 > input.frames()?.saturating_mul(PAGE_SIZE as u64) {
        return Err(Error::InvalidRequest);
    }
    let mut raw = vec![0u8; total];
    input.read(0, &mut raw)?;
    let mut cursor = 0;
    let mut mounts = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let header = raw.get(cursor..cursor + 2).ok_or(Error::InvalidRequest)?;
        let len = u16::from_le_bytes([header[0], header[1]]) as usize;
        cursor += 2;
        let slice = raw.get(cursor..cursor + len).ok_or(Error::InvalidRequest)?;
        cursor += len;
        let normalized = crate::path::normalize(slice)?;
        if normalized.is_empty() {
            return Err(Error::InvalidRequest);
        }
        mounts.push(normalized);
    }
    if cursor != total {
        return Err(Error::InvalidRequest);
    }
    if let Some(session) = state.clients.get_mut(&client_key) {
        session.foreign_mounts = mounts;
    }
    Ok(Message::new(protocol::SUCCESS, &[])?)
}

fn directory(
    task: &'static Handle<runtime::Task>,
    namespace: &Namespace,
    mut request: ReceivedMessage,
) -> Result<Message, Error> {
    let words = request.words().to_vec();
    match (request.tag, words.as_slice()) {
        (protocol::MKDIR | protocol::UNLINK, [length, inline @ ..]) => {
            let name = decode_path(&mut request, *length, inline, 0)?;
            if request.tag == protocol::MKDIR {
                namespace.mkdir(&name)?;
            } else {
                namespace.unlink(&name)?;
            }
        }
        (protocol::RENAME | protocol::HARD_LINK | protocol::SYMLINK, [first, second])
            if request.handles().len() == 2 =>
        {
            let source = decode_path(&mut request, *first, &[], 1)?;
            let target = decode_path(&mut request, *second, &[], 0)?;
            match request.tag {
                protocol::HARD_LINK => namespace.hard_link(&source, &target)?,
                protocol::SYMLINK => namespace.symlink(&source, &target)?,
                _ => namespace.rename(&source, &target)?,
            }
        }
        (protocol::METADATA, [length, inline @ ..]) => {
            let name = decode_path(&mut request, *length, inline, 0)?;
            return metadata_response(task, namespace.metadata(&name)?);
        }
        (protocol::READ_LINK, [length, inline @ ..]) => {
            let name = decode_path(&mut request, *length, inline, 1)?;
            let mut output = take_frames(&mut request, Rights::WRITE)?;
            let bytes = namespace.read_link(&name)?;
            output.write(0, &bytes)?;
            return Ok(Message::new(protocol::SUCCESS, &[bytes.len() as u64])?);
        }
        (protocol::LIST, [length, start, inline @ ..]) => {
            let name = decode_path(&mut request, *length, inline, 1)?;
            let mut output = take_frames(&mut request, Rights::WRITE)?;
            return list(namespace.read_dir(&name)?, *start, &mut output);
        }
        _ => return Err(Error::InvalidRequest),
    }
    Ok(Message::new(protocol::SUCCESS, &[])?)
}

pub(super) fn metadata_response(
    task: &'static Handle<runtime::Task>,
    metadata: Metadata,
) -> Result<Message, Error> {
    if let Some(words) = metadata.encode_inline() {
        return Ok(Message::new(protocol::SUCCESS, &words)?);
    }
    let mut output = task.allocate(1, Rights::READ_WRITE | Rights::TRANSFER)?;
    output.write(0, &metadata.encode())?;
    let mut message = Message::new(protocol::SUCCESS, &[])?;
    protocol::transfer(&mut message, output, Rights::READ)?;
    Ok(message)
}

fn list(
    entries: Vec<crate::DirEntry>,
    start: u64,
    output: &mut Handle<Memory>,
) -> Result<Message, Error> {
    if output.frames()? == 0 {
        return Err(Error::InvalidRequest);
    }
    let start = usize::try_from(start).map_err(|_| Error::InvalidRequest)?;
    let mut bytes = [0; PAGE_SIZE];
    let (mut done, mut count) = (0, 0);
    for entry in entries.iter().skip(start) {
        let Some(length) = entry.encode_into(&mut bytes[done..])? else {
            break;
        };
        done += length;
        count += 1;
    }
    output.write(0, &bytes[..done])?;
    Ok(Message::new(protocol::SUCCESS, &[count, done as u64])?)
}

fn node_request(
    task: &'static Handle<runtime::Task>,
    namespace: &Namespace,
    node: &Node,
    pool: &RecordPool,
    request: ReceivedMessage,
) -> Result<Message, Error> {
    if let Node::Path(file) = node
        && request.tag == protocol::MAPPING_INFO
    {
        return file_request(task, file, pool, false, request);
    }
    if let Node::File(file, access) = node
        && matches!(
            request.tag,
            protocol::WINDOW
                | protocol::WRITE
                | protocol::APPEND
                | protocol::TRUNCATE
                | protocol::FILE_INFO
                | protocol::MAPPING_INFO
                | protocol::MAP_PAGE
                | protocol::HUGEPAGE_INFO
        )
    {
        return file_request(task, file, pool, access.writable, request);
    }
    node_request_common(task, namespace, node, pool, request)
}

fn node_request_common(
    task: &'static Handle<runtime::Task>,
    namespace: &Namespace,
    node: &Node,
    pool: &RecordPool,
    mut request: ReceivedMessage,
) -> Result<Message, Error> {
    if matches!(node, Node::Path(_))
        && !matches!(
            request.tag,
            protocol::METADATA
                | protocol::STATFS
                | protocol::READ_LINK
                | protocol::SET_ATTRIBUTES
                | protocol::XATTR
        )
    {
        return Err(Error::InvalidRequest);
    }
    match (request.tag, request.words()) {
        (protocol::LIST, [start, 1]) if request.handles().len() == 1 => {
            let start = *start;
            let Node::Directory(directory) = node else {
                return Err(Error::NotDirectory);
            };
            let mut output = take_frames(&mut request, Rights::WRITE)?;
            list(directory.read_dir_all()?, start, &mut output)
        }
        (protocol::SEEK_DATA_OR_HOLE, [offset, data @ 0..=1]) if request.handles().is_empty() => {
            let Node::File(file, _) = node else {
                return Err(Error::InvalidRequest);
            };
            let offset = usize::try_from(*offset).map_err(|_| Error::InvalidRequest)?;
            let position = file
                .seek_data_or_hole(offset, *data != 0)
                .map(|offset| offset as u64);
            Ok(Message::new(protocol::SUCCESS, position.as_slice())?)
        }
        (protocol::WRITEBACK_RANGE, [offset, end]) if request.handles().is_empty() => {
            let Node::File(file, _) = node else {
                return Err(Error::InvalidRequest);
            };
            if offset >= end || *end > i64::MAX as u64 + 1 {
                return Err(Error::InvalidRequest);
            }
            file.writeback_range(*offset as usize, *end as usize)?;
            Ok(Message::new(protocol::SUCCESS, &[])?)
        }
        (protocol::SYNCFS, []) if request.handles().is_empty() => {
            let result = match node {
                Node::File(file, _) | Node::Path(file) => {
                    let written = namespace.writeback_device(file.metadata()?.device);
                    written.and(file.fsync())
                }
                Node::Directory(directory) => {
                    let written = namespace.writeback_device(directory.metadata()?.device);
                    written.and(directory.fsync())
                }
            };
            result?;
            Ok(Message::new(protocol::SUCCESS, &[])?)
        }
        (protocol::FSYNC, []) if request.handles().is_empty() => {
            match node {
                Node::File(file, _) | Node::Path(file) => file.fsync()?,
                Node::Directory(directory) => directory.fsync()?,
            }
            Ok(Message::new(protocol::SUCCESS, &[])?)
        }
        (protocol::METADATA, []) if request.handles().is_empty() => {
            let metadata = match node {
                Node::File(file, _) | Node::Path(file) => file.metadata()?,
                Node::Directory(directory) => directory.metadata()?,
            };
            metadata_response(task, metadata)
        }
        (protocol::STATFS, []) if request.handles().len() == 1 => {
            let mut output = take_frames(&mut request, Rights::WRITE)?;
            let mut statistics = match node {
                Node::File(file, _) | Node::Path(file) => file.statistics()?,
                Node::Directory(directory) => directory.statistics()?,
            };
            namespace.apply_mount_statistics(&mut statistics);
            output.write(0, &statistics.encode())?;
            Ok(Message::new(protocol::SUCCESS, &[])?)
        }
        (protocol::READ_LINK, []) if request.handles().len() == 1 => {
            let Node::Path(file) = node else {
                return Err(Error::InvalidRequest);
            };
            let bytes = file.read_link()?;
            let mut output = take_frames(&mut request, Rights::WRITE)?;
            output.write(0, &bytes)?;
            Ok(Message::new(protocol::SUCCESS, &[bytes.len() as u64])?)
        }
        (protocol::SET_ATTRIBUTES, _) => set_node_attributes(node, request),
        (protocol::XATTR, [code, limit, length]) => {
            xattr::Request::read([*code, *limit, *length], &mut request)?.apply(
                |owner, operation, changed| match node {
                    Node::File(file, _) | Node::Path(file) => file.xattr(owner, operation, changed),
                    Node::Directory(directory) => directory.xattr(owner, operation, changed),
                },
            )
        }
        (protocol::LIST, [start]) if request.handles().len() == 1 => {
            let start = *start;
            let Node::Directory(directory) = node else {
                return Err(Error::NotDirectory);
            };
            let mut output = take_frames(&mut request, Rights::WRITE)?;
            list(directory.read_dir()?, start, &mut output)
        }
        _ => match node {
            Node::File(file, access) => file_request(task, file, pool, access.writable, request),
            Node::Path(file) => file_request(task, file, pool, false, request),
            Node::Directory(_) => Err(Error::IsDirectory),
        },
    }
}

fn set_node_attributes(node: &Node, mut request: ReceivedMessage) -> Result<Message, Error> {
    let observed = matches!(request.words(), [_, _, _, _, _, _, 1]);
    apply_node_attributes(node, &mut request, observed)?;
    Ok(Message::new(protocol::SUCCESS, &[])?)
}

fn apply_node_attributes(
    node: &Node,
    request: &mut ReceivedMessage,
    observed: bool,
) -> Result<(), Error> {
    let mut bytes = [0u8; crate::Attributes::SIZE];
    if request.words().len() == 6 + usize::from(observed) && request.handles().is_empty() {
        for (chunk, &word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(request.words()) {
            chunk.copy_from_slice(&word.to_le_bytes());
        }
    } else if request.words().is_empty() && request.handles().len() == 1 {
        let input = take_frames(request, Rights::READ)?;
        input.read(0, &mut bytes)?;
    } else {
        return Err(Error::InvalidRequest);
    }
    let attributes = crate::Attributes::decode(&bytes)?;
    match node {
        Node::File(file, _) | Node::Path(file) => file.set_attributes(attributes)?,
        Node::Directory(directory) => directory.set_attributes(attributes)?,
    }
    Ok(())
}

fn file_request(
    task: &'static Handle<runtime::Task>,
    file: &File,
    pool: &RecordPool,
    authority: bool,
    request: ReceivedMessage,
) -> Result<Message, Error> {
    if !authority
        && (matches!(
            request.tag,
            protocol::WRITE
                | protocol::APPEND
                | protocol::TRUNCATE
                | protocol::ADD_SEALS
                | protocol::ALLOCATE_RANGE
                | protocol::TOUCH_WRITE
        ) || request.tag == protocol::WINDOW
            && request.words().get(2).is_some_and(|mode| mode & 1 != 0)
            || request.tag == protocol::MAP_PAGE && request.words().get(1) == Some(&1))
    {
        return Err(Error::ReadOnly);
    }
    let completion_authority = authority && file.check_writable().is_ok();
    if request.tag == protocol::WINDOW {
        return window::acquire(task, file, pool, completion_authority, request);
    }
    file_operation(file, pool, completion_authority, request)
}

fn file_operation(
    file: &File,
    pool: &RecordPool,
    completion_authority: bool,
    mut request: ReceivedMessage,
) -> Result<Message, Error> {
    match (request.tag, request.words()) {
        (protocol::WRITE | protocol::APPEND, [offset, length, tail @ ..])
            if request.handles().len() == 1
                && (tail.is_empty() || request.tag == protocol::APPEND && tail.len() == 1) =>
        {
            let offset = usize::try_from(*offset).map_err(|_| Error::InvalidRequest)?;
            let length = usize::try_from(*length).map_err(|_| Error::InvalidRequest)?;
            let maximum = tail
                .first()
                .copied()
                .unwrap_or(i64::MAX as u64)
                .min(i64::MAX as u64) as usize;
            if request.tag == protocol::APPEND && offset != 0 {
                return Err(Error::InvalidRequest);
            }
            offset
                .checked_add(length)
                .filter(|end| *end <= i64::MAX as usize)
                .ok_or(Error::FileTooLarge)?;
            let input = take_frames(&mut request, Rights::READ)?;
            if length as u64 > input.frames()?.saturating_mul(PAGE_SIZE as u64) {
                return Err(Error::InvalidRequest);
            }
            let mut bytes = vec![0; length];
            input.read(0, &mut bytes)?;
            if request.tag == protocol::APPEND {
                let (offset, count) = file.append_bounded(&bytes, maximum)?;
                return Ok(Message::new(
                    protocol::SUCCESS,
                    &[count as u64, file.len() as u64, offset as u64],
                )?);
            }
            let count = file.write_at(offset, &bytes)?;
            Ok(Message::new(
                protocol::SUCCESS,
                &[count as u64, file.len() as u64],
            )?)
        }
        (protocol::TOUCH_WRITE, [seconds, nanoseconds]) if request.handles().is_empty() => {
            let time = crate::Timestamp {
                seconds: *seconds as i64,
                nanoseconds: u32::try_from(*nanoseconds).map_err(|_| Error::InvalidRequest)?,
            };
            let mut attributes = file.metadata()?.attributes();
            attributes.modified = time;
            attributes.changed = time;
            file.set_attributes(attributes)?;
            Ok(Message::new(protocol::SUCCESS, &[])?)
        }
        (protocol::ALLOCATE_RANGE, [offset, end, mode @ (0 | 1 | 3)])
            if request.handles().is_empty() =>
        {
            let offset = usize::try_from(*offset).map_err(|_| Error::InvalidRequest)?;
            let end = usize::try_from(*end).map_err(|_| Error::InvalidRequest)?;
            if offset >= end || end > i64::MAX as usize {
                return Err(Error::InvalidRequest);
            }
            if *mode == 3 {
                file.punch_hole(offset, end)?;
            } else {
                file.allocate_range(offset, end, *mode == 1)?;
            }
            Ok(Message::new(protocol::SUCCESS, &[])?)
        }
        (protocol::ADD_SEALS, [seals]) if request.handles().is_empty() => {
            let seals = u32::try_from(*seals).map_err(|_| Error::InvalidRequest)?;
            Ok(Message::new(
                protocol::SUCCESS,
                &[u64::from(file.add_seals(seals)?)],
            )?)
        }
        (protocol::TRUNCATE, [size]) if request.handles().is_empty() => {
            let size = usize::try_from(*size).map_err(|_| Error::InvalidRequest)?;
            file.truncate(size)?;
            Ok(Message::new(protocol::SUCCESS, &[size as u64])?)
        }
        (protocol::FILE_INFO, []) if request.handles().is_empty() => {
            Ok(Message::new(protocol::SUCCESS, &[file.len() as u64])?)
        }
        (protocol::MAPPING_INFO, []) if request.handles().is_empty() => {
            let metadata = file.metadata()?;
            let status = file.mapping_state(pool)?;
            let completion = file.completion_state(pool, completion_authority)?;
            let mut response = Message::new(
                protocol::SUCCESS,
                &[
                    file.hugepage_size(),
                    metadata.device,
                    metadata.inode,
                    status.offset as u64,
                    completion.offset as u64,
                ],
            )?;
            protocol::transfer(&mut response, status.frames, Rights::READ | Rights::MAP)?;
            protocol::transfer(&mut response, completion.frames, Rights::READ | Rights::MAP)?;
            Ok(response)
        }
        (protocol::MAP_PAGE, [offset, writable])
            if request.handles().is_empty() && *writable <= 1 =>
        {
            let offset = usize::try_from(*offset).map_err(|_| Error::InvalidRequest)?;
            if offset >= file.len() {
                return Err(Error::InvalidRequest);
            }
            if file.hugepage_size() == 0 {
                return Err(Error::InvalidRequest);
            }
            let slice = crate::FrameSlice::new(
                file.map_huge(offset)?,
                0,
                (file.hugepage_size() / PAGE_SIZE as u64).max(1),
            )?;
            let rights = (if *writable != 0 {
                Rights::READ_WRITE
            } else {
                Rights::READ
            }) | Rights::MAP
                | Rights::EXECUTE;
            let mut response = Message::new(protocol::SUCCESS, &[slice.first, slice.pages])?;
            protocol::transfer(
                &mut response,
                Rc::try_unwrap(slice.frames).map_err(|_| Error::InvalidData)?,
                rights,
            )?;
            Ok(response)
        }
        (protocol::HUGEPAGE_INFO, []) if request.handles().is_empty() => {
            Ok(Message::new(protocol::SUCCESS, &[file.hugepage_size()])?)
        }
        _ => Err(Error::InvalidRequest),
    }
}

fn open(
    namespace: &Namespace,
    state: &ServiceState,
    mut request: ReceivedMessage,
) -> Result<Node, Error> {
    let words = request.words().to_vec();
    let [length, inline @ ..] = words.as_slice() else {
        return Err(Error::InvalidRequest);
    };
    let path = decode_path(&mut request, *length, inline, 0)?;
    Ok(match request.tag {
        protocol::CREATE => state.file_node(namespace.create(&path)?, true, false)?,
        protocol::OPEN_DIRECTORY => Node::Directory(Rc::new(namespace.open_directory(&path)?)),
        protocol::OPEN => {
            let file = namespace.open_bytes(&path)?;
            let writable = file.check_writable().is_ok();
            state.file_node(file, writable, false)?
        }
        _ => return Err(Error::InvalidRequest),
    })
}

fn dentry_response(
    task: &Handle<runtime::Task>,
    name: crate::dentry::Name,
    unlinked: bool,
) -> Result<Message, Error> {
    let len = name.basename.len();
    let mut words = vec![
        name.parent.0,
        name.parent.1,
        len as u64 | (u64::from(unlinked) << 32),
    ];
    if len <= (ipc::MESSAGE_WORDS - 3) * 8 {
        for chunk in name.basename.chunks(8) {
            let mut bytes = [0; 8];
            bytes[..chunk.len()].copy_from_slice(chunk);
            words.push(u64::from_le_bytes(bytes));
        }
        Ok(Message::new(protocol::SUCCESS, &words)?)
    } else {
        let mut frame = task.allocate(1, Rights::WRITE | Rights::READ | Rights::TRANSFER)?;
        frame.write(0, &name.basename)?;
        let mut response = Message::new(protocol::SUCCESS, &words)?;
        protocol::transfer(&mut response, frame, Rights::READ)?;
        Ok(response)
    }
}

fn session_request(
    task: &'static Handle<runtime::Task>,
    namespace: &Namespace,
    state: &mut ServiceState,
    owner: u64,
    id: u64,
    mut request: ReceivedMessage,
) -> Result<Message, Error> {
    let node = Rc::clone(
        state
            .sessions
            .get(&(owner, id))
            .ok_or(Error::InvalidRequest)?,
    );
    if request.tag == protocol::SET_ATTRIBUTES && matches!(request.words(), [_, _, _, _, _, _, 1]) {
        apply_node_attributes(&node, &mut request, true)?;
        if let Some(entry) = state.session_entries.get(&(owner, id)) {
            let (name, unlinked) = entry.entry.current();
            return dentry_response(task, name, unlinked);
        }
        return Ok(Message::new(protocol::SUCCESS, &[])?);
    }
    if request.tag == protocol::SESSION_DENTRY {
        let [original @ 0..=1] = *request.words() else {
            return Err(Error::InvalidRequest);
        };
        if !request.handles().is_empty() {
            return Err(Error::InvalidRequest);
        }
        let Some(entry) = state.session_entries.get(&(owner, id)) else {
            return Ok(Message::new(protocol::SUCCESS, &[])?);
        };
        let (name, unlinked) = if original == 1 {
            (entry.opened.clone(), false)
        } else {
            entry.entry.current()
        };
        return dentry_response(task, name, unlinked);
    }
    if request.tag == protocol::EXEC_METADATA {
        if !request.words().is_empty() || !request.handles().is_empty() {
            return Err(Error::InvalidRequest);
        }
        let Node::File(file, access) = node.as_ref() else {
            return Err(Error::InvalidRequest);
        };
        if access.writable {
            return Err(Error::TextBusy);
        }
        let metadata = file.metadata()?;
        let mut lease = access.lease.borrow_mut();
        if lease.is_none() {
            *lease = Some(state.text_access.acquire(access.inode, false)?);
        }
        return Ok(Message::new(
            protocol::SUCCESS,
            &[
                metadata.size,
                file.content_revision(),
                metadata.device,
                metadata.inode,
                u64::from(metadata.mode),
                u64::from(metadata.uid),
                u64::from(metadata.gid),
            ],
        )?);
    }
    if request.tag == protocol::EXPORT {
        if !request.words().is_empty() || request.handles().len() != 1 {
            return Err(Error::InvalidRequest);
        }
        let channel = take_channel(&mut request, Rights::READ | Rights::WAIT)?;
        state.add_file(FileSession {
            channel,
            node,
            pool: RecordPool::default(),
        })?;
        return Ok(Message::new(protocol::SUCCESS, &[])?);
    }
    match node.as_ref() {
        Node::Directory(directory) => path::directory(
            task,
            namespace,
            directory,
            &state.clients.get(&owner).ok_or(Error::InvalidRequest)?.pool,
            request,
        ),
        _ => node_request(
            task,
            namespace,
            &node,
            &state.clients.get(&owner).ok_or(Error::InvalidRequest)?.pool,
            request,
        ),
    }
}

pub(super) fn decode_path(
    request: &mut ReceivedMessage,
    length: u64,
    inline: &[u64],
    remaining_handles: usize,
) -> Result<Vec<u8>, Error> {
    let length = usize::try_from(length).map_err(|_| Error::InvalidRequest)?;
    if length == 0 || length > 4096 {
        return Err(Error::InvalidRequest);
    }
    if !inline.is_empty() {
        if request.handles().len() != remaining_handles {
            return Err(Error::InvalidRequest);
        }
        return protocol::unpack_inline(inline, length);
    }
    if request.handles().len() != remaining_handles + 1 {
        return Err(Error::InvalidRequest);
    }
    let frames = take_frames(request, Rights::READ)?;
    if length as u64 > frames.frames()?.saturating_mul(PAGE_SIZE as u64) {
        return Err(Error::InvalidRequest);
    }
    let mut path = vec![0; length];
    frames.read(0, &mut path)?;
    Ok(path)
}

fn decode_mount_target(
    request: &mut ReceivedMessage,
    lengths: u64,
    inline: &[u64],
    remaining_handles: usize,
) -> Result<(Vec<u8>, MountSource), Error> {
    let path_len = lengths as u32 as usize;
    let source_len = ((lengths & !protocol::MOUNT_NO_SYMLINK_FOLLOW) >> 32) as usize;
    let no_symlink_follow = lengths & protocol::MOUNT_NO_SYMLINK_FOLLOW != 0;
    if source_len == 0 {
        return Ok((
            decode_path(request, path_len as u64, inline, remaining_handles)?,
            MountSource {
                name: Vec::new(),
                no_symlink_follow,
            },
        ));
    }
    if !(1..=4096).contains(&path_len)
        || source_len >= 4096
        || !inline.is_empty()
        || request.handles().len() != remaining_handles + 1
    {
        return Err(Error::InvalidRequest);
    }
    let frames = take_frames(request, Rights::READ)?;
    if (path_len + source_len) as u64 > frames.frames()?.saturating_mul(PAGE_SIZE as u64) {
        return Err(Error::InvalidRequest);
    }
    let mut path = vec![0; path_len];
    let mut source = vec![0; source_len];
    frames.read(0, &mut path)?;
    frames.read(path_len, &mut source)?;
    if source.contains(&0) {
        return Err(Error::InvalidRequest);
    }
    Ok((
        path,
        MountSource {
            name: source,
            no_symlink_follow,
        },
    ))
}

fn take_frames(request: &mut ReceivedMessage, rights: Rights) -> Result<Handle<Memory>, Error> {
    let frames = request
        .take_handle(0)
        .ok_or(Error::InvalidRequest)?
        .downcast::<Memory>()
        .map_err(|_| Error::InvalidRequest)?;
    if !frames.info()?.rights.contains(rights) {
        return Err(Error::InvalidRequest);
    }
    Ok(frames)
}

fn take_channel(request: &mut ReceivedMessage, rights: Rights) -> Result<Handle<Channel>, Error> {
    let channel = request
        .take_handle(0)
        .ok_or(Error::InvalidRequest)?
        .downcast::<Channel>()
        .map_err(|_| Error::InvalidRequest)?;
    if !channel.info()?.rights.contains(rights) {
        return Err(Error::InvalidRequest);
    }
    Ok(channel)
}

fn session_response(pool: &RecordPool, node: &Node, path: Option<usize>) -> Result<Message, Error> {
    if let Node::File(file, _) | Node::Path(file) = node {
        let size = file.len() as u64;
        let revision = file.content_revision();
        let (device, inode) = match node {
            Node::File(_, access) => access.inode,
            _ => {
                let info = file.metadata()?;
                (info.device, info.inode)
            }
        };
        if let Ok(status) = file.mapping_state(pool)
            && let Ok(completion) = file.completion_state(
                pool,
                matches!(node, Node::File(_, access) if access.writable)
                    && file.check_writable().is_ok(),
            )
        {
            let mut response = Message::new(
                protocol::SUCCESS,
                &session_words(
                    &[
                        size,
                        revision,
                        device,
                        inode,
                        1 | ((status.offset as u64) << 8),
                        1 | ((completion.offset as u64) << 8),
                    ],
                    path,
                ),
            )?;
            protocol::transfer(&mut response, status.frames, Rights::READ | Rights::MAP)?;
            protocol::transfer(&mut response, completion.frames, Rights::READ | Rights::MAP)?;
            return Ok(response);
        }
        return Ok(Message::new(
            protocol::SUCCESS,
            &session_words(&[size, revision, device, inode, 0, 0], path),
        )?);
    }
    let Node::Directory(directory) = node else {
        unreachable!()
    };
    let info = directory.metadata()?;
    Ok(Message::new(
        protocol::SUCCESS,
        &session_words(&[u64::MAX, directory.id, info.device, info.inode], path),
    )?)
}

fn session_words(words: &[u64], path: Option<usize>) -> Vec<u64> {
    let mut words = words.to_vec();
    if let Some(length) = path {
        words.extend([length as u64, 4]);
    }
    words
}
