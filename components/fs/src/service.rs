// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Mount management, file sessions, and request dispatch.

mod path;
mod window;

use crate::{
    Error, Metadata, ReadAt,
    archive::Archive,
    block::Disk,
    namespace::{Directory, File, MountOwner, Namespace},
    protocol,
    records::RecordPool,
};
use alloc::{collections::BTreeMap, rc::Rc, vec, vec::Vec};
use runtime::{
    Channel, FrameAllocation, Handle, KernelError, Port, Rights,
    ipc::{self, Message, PEER_CLOSED, PortPacket, READABLE, ReceivedMessage, WaitItem, WaitMode},
};

const PAGE_SIZE: usize = 4096;
const KEY_CONTROL: u64 = 1;
const TAG_CLIENT: u64 = 1 << 62;
const TAG_MOUNT: u64 = 2 << 62;
const TAG_FILE: u64 = 3 << 62;
const KEY_MASK: u64 = (1 << 62) - 1;

/// Task capabilities required to run the file service.
pub const REQUIRED_RIGHTS: Rights = runtime::process::REQUIRED_RIGHTS.union(Rights::CREATE_EVENT);

struct ClientSession {
    pool: RecordPool,
    channel: Handle<Channel>,
    foreign_mounts: Vec<Vec<u8>>,
}

struct MountChannel {
    channel: Handle<Channel>,
    id: u64,
}

struct FileSession {
    pool: RecordPool,
    channel: Handle<Channel>,
    node: Rc<Node>,
}

enum Node {
    File(File, bool),
    Path(File),
    Directory(Rc<Directory>),
}

struct ServiceState {
    port: Handle<Port>,
    next_key: u64,
    clients: BTreeMap<u64, ClientSession>,
    mounts: BTreeMap<u64, MountChannel>,
    next_mount: u64,
    files: BTreeMap<u64, FileSession>,
    sessions: BTreeMap<(u64, u64), Rc<Node>>,
    directories: BTreeMap<u64, Rc<Directory>>,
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
            next_mount: 0,
            files: BTreeMap::new(),
            sessions: BTreeMap::new(),
            directories: BTreeMap::new(),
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

    fn add_client(&mut self, channel: Handle<Channel>) -> Result<(), Error> {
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
        Ok(())
    }

    fn add_mount(&mut self, channel: Handle<Channel>) -> Result<(), Error> {
        let key = self.alloc_key(TAG_MOUNT)?;
        self.port
            .bind(&channel, key, READABLE | PEER_CLOSED, false)?;
        let id = self.next_mount;
        self.next_mount += 1;
        self.mounts.insert(key, MountChannel { channel, id });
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
            Node::File(file, _) | Node::Path(file) => {
                file.metadata().ok().map(|m| (m.device, m.inode))
            }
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

    fn reclaim_closed(
        &mut self,
        task: &'static Handle<runtime::Task>,
        namespace: &Namespace,
    ) -> Result<(), Error> {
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
        match mount.channel.receive(WaitMode::Poll) {
            Ok(mut request) => {
                if let Some(reply) = request.take_reply() {
                    if request.tag == protocol::UNMOUNT_MEMORY {
                        state.reclaim_closed(task, namespace)?;
                    }
                    protocol::respond(
                        reply,
                        namespace.observe_error(mount_admin(task, namespace, id, request)),
                    )?;
                }
            }
            Err(runtime::Error::Kernel(KernelError::WouldBlock)) => return Ok(()),
            Err(runtime::Error::Kernel(KernelError::EndOfStream)) => {
                let _ = state.port.unbind(key);
                if let Some(mount) = state.mounts.remove(&key) {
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
                    let response = if let Node::Directory(directory) = session.node.as_ref() {
                        let directory = Rc::clone(directory);
                        path::directory(task, namespace, &directory, &session.pool, request)
                    } else {
                        node_request(task, &session.node, &session.pool, request)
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
                        protocol::OPEN | protocol::CREATE | protocol::OPEN_DIRECTORY
                    ) || request.tag == protocol::RELATIVE
                        && request.words().first().is_some_and(|op| {
                            matches!(*op & 0xff, protocol::OPEN | protocol::OPEN_DIRECTORY)
                                || *op & 0xff == protocol::RESOLVE && *op >> 32 == 1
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
        (protocol::CONNECT_MOUNT, []) if request.handles().len() == 1 => {
            state.add_mount(take_channel(
                &mut request,
                Rights::READ_WRITE | Rights::WAIT,
            )?)?;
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
    channel: u64,
    mut request: ReceivedMessage,
) -> Result<Message, Error> {
    let words = request.words().to_vec();
    match (request.tag, words.as_slice()) {
        (protocol::MOUNT_HUGEPAGES, [length, capacity, inline @ ..]) => {
            let path = decode_path(&mut request, *length, inline, 0)?;
            namespace.mount_hugepages(
                task,
                &path,
                MountOwner::User(channel),
                usize::try_from(*capacity).map_err(|_| Error::InvalidRequest)?,
            )?;
        }
        (protocol::MOUNT_TMPFS, [length, capacity, inline @ ..]) => {
            let path = decode_path(&mut request, *length, inline, 0)?;
            namespace.mount_tmpfs_user(
                &path,
                channel,
                usize::try_from(*capacity).map_err(|_| Error::InvalidRequest)?,
            )?;
        }
        (protocol::MOUNT_BLOCK, [length, start, size, kind, inline @ ..])
            if request.handles().len() == 2 =>
        {
            let path = decode_path(&mut request, *length, inline, 1)?;
            let device_channel = take_channel(&mut request, protocol::CHANNEL_RIGHTS)?;
            let session = devmgr::block::Session::from_channel(device_channel)?;
            let disk = Rc::new(Disk::new(task, session)?);
            namespace.mount_block(
                &path,
                disk,
                *start,
                *size,
                MountOwner::User(channel),
                protocol::decode_block_fs_type(*kind)?,
            )?;
        }
        (protocol::UNMOUNT_MEMORY, [length, inline @ ..]) => {
            let path = decode_path(&mut request, *length, inline, 0)?;
            namespace.unmount_user_memory(&path, channel)?;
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
        protocol::OPEN | protocol::CREATE | protocol::OPEN_DIRECTORY
    ) {
        let node = open(namespace, request)?;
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
    output: &mut Handle<FrameAllocation>,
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
    node: &Node,
    pool: &RecordPool,
    request: ReceivedMessage,
) -> Result<Message, Error> {
    if let Node::File(file, writable) = node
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
        return file_request(task, file, pool, *writable, request);
    }
    node_request_common(task, node, pool, request)
}

fn node_request_common(
    task: &'static Handle<runtime::Task>,
    node: &Node,
    pool: &RecordPool,
    mut request: ReceivedMessage,
) -> Result<Message, Error> {
    if matches!(node, Node::Path(_))
        && !matches!(
            request.tag,
            protocol::METADATA | protocol::STATFS | protocol::READ_LINK | protocol::SET_ATTRIBUTES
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
            let statistics = match node {
                Node::File(file, _) | Node::Path(file) => file.statistics()?,
                Node::Directory(directory) => directory.statistics()?,
            };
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
        (protocol::LIST, [start]) if request.handles().len() == 1 => {
            let start = *start;
            let Node::Directory(directory) = node else {
                return Err(Error::NotDirectory);
            };
            let mut output = take_frames(&mut request, Rights::WRITE)?;
            list(directory.read_dir()?, start, &mut output)
        }
        _ => match node {
            Node::File(file, writable) => file_request(task, file, pool, *writable, request),
            Node::Path(file) => file_request(task, file, pool, false, request),
            Node::Directory(_) => Err(Error::IsDirectory),
        },
    }
}

fn set_node_attributes(node: &Node, mut request: ReceivedMessage) -> Result<Message, Error> {
    let mut bytes = [0u8; crate::Attributes::SIZE];
    if request.words().len() == 6 && request.handles().is_empty() {
        for (chunk, &word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(request.words()) {
            chunk.copy_from_slice(&word.to_le_bytes());
        }
    } else if request.words().is_empty() && request.handles().len() == 1 {
        let input = take_frames(&mut request, Rights::READ)?;
        input.read(0, &mut bytes)?;
    } else {
        return Err(Error::InvalidRequest);
    }
    let attributes = crate::Attributes::decode(&bytes)?;
    match node {
        Node::File(file, _) | Node::Path(file) => file.set_attributes(attributes)?,
        Node::Directory(directory) => directory.set_attributes(attributes)?,
    }
    Ok(Message::new(protocol::SUCCESS, &[])?)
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
            protocol::WRITE | protocol::APPEND | protocol::TRUNCATE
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
        (protocol::WRITE | protocol::APPEND, [offset, length]) if request.handles().len() == 1 => {
            let offset = usize::try_from(*offset).map_err(|_| Error::InvalidRequest)?;
            let length = usize::try_from(*length).map_err(|_| Error::InvalidRequest)?;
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
                let (offset, count) = file.append(&bytes)?;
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
                alloc::rc::Rc::try_unwrap(slice.frames).map_err(|_| Error::InvalidData)?,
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

fn open(namespace: &Namespace, mut request: ReceivedMessage) -> Result<Node, Error> {
    let words = request.words().to_vec();
    let [length, inline @ ..] = words.as_slice() else {
        return Err(Error::InvalidRequest);
    };
    let path = decode_path(&mut request, *length, inline, 0)?;
    Ok(match request.tag {
        protocol::CREATE => Node::File(namespace.create(&path)?, true),
        protocol::OPEN_DIRECTORY => Node::Directory(Rc::new(namespace.open_directory(&path)?)),
        protocol::OPEN => Node::File(namespace.open_bytes(&path)?, true),
        _ => return Err(Error::InvalidRequest),
    })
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

fn take_frames(
    request: &mut ReceivedMessage,
    rights: Rights,
) -> Result<Handle<FrameAllocation>, Error> {
    let frames = request
        .take_handle(0)
        .ok_or(Error::InvalidRequest)?
        .downcast::<FrameAllocation>()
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
        if let Ok(status) = file.mapping_state(pool)
            && let Ok(completion) = file.completion_state(
                pool,
                matches!(node, Node::File(_, true)) && file.check_writable().is_ok(),
            )
        {
            let mut response = Message::new(
                protocol::SUCCESS,
                &session_words(
                    &[
                        size,
                        0,
                        revision,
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
            &session_words(&[size, 0, revision], path),
        )?);
    }
    let Node::Directory(directory) = node else {
        unreachable!()
    };
    Ok(Message::new(
        protocol::SUCCESS,
        &session_words(&[0, directory.id], path),
    )?)
}

fn session_words(words: &[u64], path: Option<usize>) -> Vec<u64> {
    let mut words = words.to_vec();
    if let Some(length) = path {
        words.extend([length as u64, 4]);
    }
    words
}
