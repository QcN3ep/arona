// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Path operations anchored to directory sessions.

use super::{
    Node, PAGE_SIZE, ServiceState, decode_path, metadata_response, node_request, session_response,
    take_frames,
};
use crate::{
    Error, Metadata, ResolveOptions, ResolveOutcome,
    namespace::{Directory, Namespace},
    protocol,
};
use alloc::{collections::BTreeMap, rc::Rc, vec, vec::Vec};
use runtime::{
    Handle, Memory, Rights,
    ipc::{Message, ReceivedMessage},
};

fn base_path(
    directories: &BTreeMap<u64, Rc<Directory>>,
    anchor: u64,
    path: &[u8],
) -> Result<Vec<u8>, Error> {
    if path.starts_with(b"/") || anchor == 0 {
        return Ok(vec![b'/']);
    }
    directories.get(&anchor).ok_or(Error::NotFound)?.path()
}

fn resolve(
    namespace: &Namespace,
    directories: &BTreeMap<u64, Rc<Directory>>,
    anchor: u64,
    path: &[u8],
    follow: bool,
    missing: bool,
) -> Result<Vec<u8>, Error> {
    let base = base_path(directories, anchor, path)?;
    namespace.resolve(&base, path, follow, missing)
}

pub(super) fn directory(
    task: &'static Handle<runtime::Task>,
    namespace: &Namespace,
    directory: &Rc<Directory>,
    pool: &crate::records::RecordPool,
    mut request: ReceivedMessage,
) -> Result<Message, Error> {
    if request.tag != protocol::DIRECTORY_PATH {
        return node_request(
            task,
            namespace,
            &Node::Directory(Rc::clone(directory)),
            pool,
            request,
        );
    }
    if !request.words().is_empty() || request.handles().len() != 1 {
        return Err(Error::InvalidRequest);
    }
    let mut output = take_frames(&mut request, Rights::WRITE)?;
    let path = directory.path()?;
    if path.len() >= PAGE_SIZE {
        return Err(Error::NameTooLong);
    }
    output.write(0, &path)?;
    Ok(Message::new(protocol::SUCCESS, &[path.len() as u64])?)
}

pub(super) fn relative(
    task: &'static Handle<runtime::Task>,
    namespace: &Namespace,
    state: &mut ServiceState,
    client_key: u64,
    id: u64,
    request: ReceivedMessage,
) -> Result<Message, Error> {
    let words = request.words().to_vec();
    let [op, anchor, rest @ ..] = words.as_slice() else {
        return Err(Error::InvalidRequest);
    };
    for candidate in core::iter::once(*anchor).chain(
        (matches!(*op & 0xff, protocol::RENAME | protocol::HARD_LINK))
            .then(|| rest.get(2).copied())
            .flatten(),
    ) {
        if candidate != 0 && !state.sessions.range((client_key, 0)..=(client_key, u64::MAX)).any(|(_, node)| matches!(node.as_ref(), Node::Directory(directory) if directory.id == candidate)) {
            return Err(Error::InvalidRequest);
        }
    }
    let method = *op & 0xff;
    let flags = *op >> 8;
    match method {
        protocol::RESOLVE => resolve_at(
            task,
            namespace,
            state,
            (client_key, id),
            (*anchor, flags),
            rest,
            request,
        ),
        protocol::STATFS | protocol::METADATA | protocol::READ_LINK => read_at(
            task,
            namespace,
            &state.directories,
            (method, *anchor, flags),
            rest,
            request,
        ),
        protocol::OPEN | protocol::OPEN_DIRECTORY => open_at(
            task,
            namespace,
            state,
            (client_key, id),
            (method, *anchor, flags),
            rest,
            request,
        ),
        protocol::XATTR if flags <= 1 => {
            let [path_length, code, limit, length, inline @ ..] = rest else {
                return Err(Error::InvalidRequest);
            };
            let mut request = request;
            let path = decode_path(
                &mut request,
                *path_length,
                inline,
                1 + usize::from(*limit != 0),
            )?;
            let request = super::xattr::Request::read([*code, *limit, *length], &mut request)?;
            let path = resolve(
                namespace,
                &state.directories,
                *anchor,
                &path,
                flags == 1,
                false,
            )?;
            let owner = request.owner();
            if owner.uid != 0 {
                check_search(namespace, &path, owner)?;
            }
            request.apply(
                |owner, operation, changed| match namespace.open_path(&path) {
                    Ok(file) => file.xattr(owner, operation, changed),
                    Err(Error::IsDirectory) => namespace
                        .open_directory(&path)?
                        .xattr(owner, operation, changed),
                    Err(error) => Err(error),
                },
            )
        }
        protocol::MAKE_NODE => {
            let [length_and_mode, rdev, tail @ ..] = rest else {
                return Err(Error::InvalidRequest);
            };
            let mode = u16::try_from(*length_and_mode >> 32).map_err(|_| Error::InvalidRequest)?;
            let rdev = u32::try_from(*rdev).map_err(|_| Error::InvalidRequest)?;
            let (identity, inline) = creation_identity(flags, tail)?;
            let identity = identity.ok_or(Error::InvalidRequest)?;
            let count = usize::try_from(flags >> protocol::CREATE_GROUP_COUNT_SHIFT)
                .map_err(|_| Error::InvalidRequest)?;
            if count > protocol::MAX_CREATE_GROUPS {
                return Err(Error::InvalidRequest);
            }
            let mut request = request;
            let path = decode_path(
                &mut request,
                *length_and_mode & 0xffff_ffff,
                inline,
                usize::from(count != 0),
            )?;
            entry_name(&path)?;
            let groups = creation_groups(&mut request, count)?;
            let path = resolve(namespace, &state.directories, *anchor, &path, false, true)?;
            let owner = create_owner(identity, &groups);
            check_create(namespace, &path, Some(owner))?;
            namespace.make_node(&path, mode, rdev, owner)?;
            Ok(Message::new(protocol::SUCCESS, &[])?)
        }
        protocol::CREATE_SOCKET if flags == protocol::CREATE_OWNER => {
            let [length_and_permissions, identity, inline @ ..] = rest else {
                return Err(Error::InvalidRequest);
            };
            let permissions =
                u16::try_from(*length_and_permissions >> 32).map_err(|_| Error::InvalidRequest)?;
            let mut request = request;
            let path = decode_path(
                &mut request,
                *length_and_permissions & 0xffff_ffff,
                inline,
                0,
            )?;
            entry_name(&path)?;
            let path = resolve(namespace, &state.directories, *anchor, &path, false, true)?;
            let file = namespace.create_socket(&path, permissions, create_owner(*identity, &[]))?;
            let response = metadata_response(task, file.metadata()?)?;
            state.add_session(client_key, id, Node::Path(file))?;
            Ok(response)
        }
        protocol::SET_ATTRIBUTES | protocol::MKDIR | protocol::UNLINK => update_at(
            namespace,
            &state.directories,
            method,
            *anchor,
            flags,
            rest,
            request,
        ),
        protocol::RENAME | protocol::HARD_LINK | protocol::SYMLINK => link_at(
            namespace,
            &state.directories,
            method,
            *anchor,
            flags,
            rest,
            request,
        ),
        _ => Err(Error::InvalidRequest),
    }
}

fn resolve_at(
    task: &'static Handle<runtime::Task>,
    namespace: &Namespace,
    state: &mut ServiceState,
    (client_key, id): (u64, u64),
    (anchor, flags): (u64, u64),
    words: &[u64],
    mut request: ReceivedMessage,
) -> Result<Message, Error> {
    if flags & !0x301_ff0f != 0 {
        return Err(Error::InvalidRequest);
    }
    let has_output = flags & 0x1_0000 != 0;
    let options = ResolveOptions::decode(flags & 0xffff)?;
    let action = flags >> 24;
    let [length, rest @ ..] = words else {
        return Err(Error::InvalidRequest);
    };
    let (arguments, inline) = match action {
        0 => (&[][..], rest),
        1 if !rest.is_empty() && rest[0] & 0x200 != 0 && rest.len() >= 5 => rest.split_at(5),
        1 if rest.len() >= 2 && rest[0] & 0x200 == 0 => rest.split_at(2),
        2 if !rest.is_empty() => rest.split_at(1),
        _ => return Err(Error::InvalidRequest),
    };
    let input_path = decode_path(&mut request, *length, inline, usize::from(has_output))?;
    if action == 2 {
        entry_name(&input_path)?;
    }
    let base = base_path(&state.directories, anchor, &input_path)?;
    let foreign = state
        .clients
        .get(&client_key)
        .map_or(&[][..], |session| session.foreign_mounts.as_slice());
    let outcome = namespace.resolve_client(&base, &input_path, options, foreign)?;
    if action != 0
        && let ResolveOutcome::Complete { path, info } = &outcome
        && !(action == 1
            && info.is_some_and(|info| {
                matches!(
                    crate::FileType::from_mode(info.mode),
                    crate::FileType::CharacterDevice
                        | crate::FileType::BlockDevice
                        | crate::FileType::Socket
                        | crate::FileType::Fifo
                )
            }))
    {
        if !has_output {
            return Err(Error::InvalidRequest);
        }
        let mut output = take_frames(&mut request, Rights::WRITE)?;
        output.write(0, path)?;
        if action == 1 {
            let options = crate::OpenOptions::decode(arguments[0] & 0xff, arguments[1])?;
            if arguments[0] & !0x3ff != 0 {
                return Err(Error::InvalidRequest);
            }
            let (owner, timestamp) = if arguments[0] & 0x200 != 0 {
                let uid = arguments[2] as u32;
                let gid = (arguments[2] >> 32) as u32;
                let nanoseconds = u32::try_from(arguments[4]).map_err(|_| Error::InvalidRequest)?;
                if nanoseconds >= 1_000_000_000 {
                    return Err(Error::InvalidRequest);
                }
                (
                    Some(crate::CreateOwner {
                        uid,
                        gid,
                        groups: &[],
                    }),
                    Some(crate::Timestamp {
                        seconds: arguments[3] as i64,
                        nanoseconds,
                    }),
                )
            } else {
                (None, None)
            };
            let (node, _) = open_node(
                namespace,
                state,
                path,
                options,
                arguments[0] & 0x100 != 0,
                owner,
                timestamp,
            )?;
            let response = session_response(
                &state
                    .clients
                    .get(&client_key)
                    .ok_or(Error::InvalidRequest)?
                    .pool,
                &node,
                Some(path.len()),
            )?;
            let entry = namespace.retain_dentry(path)?;
            state.add_session(client_key, id, node)?;
            if let Some(entry) = entry {
                let (opened, _) = entry.current();
                state
                    .session_entries
                    .insert((client_key, id), super::TrackedEntry { opened, entry });
            }
            return Ok(response);
        }
        if arguments[0] > 3 {
            return Err(Error::InvalidRequest);
        }
        let directory = info.is_some_and(|info| {
            crate::FileType::from_mode(info.mode) == crate::FileType::Directory
        });
        if arguments[0] & 2 != 0 && !directory {
            return Err(Error::NotDirectory);
        }
        if directory != (arguments[0] & 1 != 0) {
            return Err(if directory {
                Error::IsDirectory
            } else {
                Error::NotDirectory
            });
        }
        namespace.unlink(path)?;
        return Ok(Message::new(protocol::SUCCESS, &[5, path.len() as u64])?);
    }
    if !has_output {
        if let ResolveOutcome::Complete { ref path, info } = outcome
            && anchor == 0
            && path == &input_path
        {
            if info.is_none() {
                return Ok(Message::new(protocol::SUCCESS, &[])?);
            }
            if let Some(inline_words) = info.and_then(Metadata::encode_inline) {
                return Ok(Message::new(protocol::SUCCESS, &inline_words)?);
            }
        }
        return encode_resolve_allocated(task, &outcome);
    }
    let mut output = take_frames(&mut request, Rights::WRITE)?;
    let capacity = output.frames()?.saturating_mul(PAGE_SIZE as u64);
    if resolve_payload_len(&outcome) as u64 > capacity {
        return encode_resolve_allocated(task, &outcome);
    }
    let header = write_resolve_payload(&outcome, &mut output)?;
    Ok(Message::new(protocol::SUCCESS, &header)?)
}

fn resolve_payload_len(outcome: &ResolveOutcome) -> usize {
    match outcome {
        ResolveOutcome::Complete { path, info: None } => path.len(),
        ResolveOutcome::Complete {
            path,
            info: Some(_),
        } => Metadata::SIZE + path.len(),
        ResolveOutcome::Partial {
            path, remaining, ..
        } => path.len() + remaining.len(),
    }
}

fn write_resolve_payload(
    outcome: &ResolveOutcome,
    output: &mut Handle<Memory>,
) -> Result<[u64; 4], Error> {
    match outcome {
        ResolveOutcome::Complete { path, info: None } => {
            output.write(0, path)?;
            Ok([0, path.len() as u64, 0, 0])
        }
        ResolveOutcome::Complete {
            path,
            info: Some(info),
        } => {
            let mut bytes = Vec::with_capacity(Metadata::SIZE + path.len());
            bytes.extend_from_slice(&info.encode());
            bytes.extend_from_slice(path);
            output.write(0, &bytes)?;
            Ok([1, path.len() as u64, 0, 0])
        }
        ResolveOutcome::Partial {
            path,
            remaining,
            directory,
            links,
        } => {
            let mut bytes = Vec::with_capacity(path.len() + remaining.len());
            bytes.extend_from_slice(path);
            bytes.extend_from_slice(remaining);
            output.write(0, &bytes)?;
            Ok([
                2 + u64::from(*directory),
                path.len() as u64,
                remaining.len() as u64,
                *links as u64,
            ])
        }
    }
}

fn encode_resolve_allocated(
    task: &'static Handle<runtime::Task>,
    outcome: &ResolveOutcome,
) -> Result<Message, Error> {
    let needed = resolve_payload_len(outcome).div_ceil(PAGE_SIZE).max(1) as u64;
    let mut output = task.allocate(needed, Rights::READ_WRITE | Rights::TRANSFER)?;
    let header = write_resolve_payload(outcome, &mut output)?;
    let mut message = Message::new(protocol::SUCCESS, &header)?;
    protocol::transfer(&mut message, output, Rights::READ)?;
    Ok(message)
}

fn read_at(
    task: &'static Handle<runtime::Task>,
    namespace: &Namespace,
    directories: &BTreeMap<u64, Rc<Directory>>,
    (method, anchor, flags): (u64, u64, u64),
    words: &[u64],
    mut request: ReceivedMessage,
) -> Result<Message, Error> {
    let [length, inline @ ..] = words else {
        return Err(Error::InvalidRequest);
    };
    match method {
        protocol::STATFS if flags <= 1 => {
            let name = decode_path(&mut request, *length, inline, 1)?;
            let name = resolve(namespace, directories, anchor, &name, flags == 0, false)?;
            let mut output = take_frames(&mut request, Rights::WRITE)?;
            output.write(0, &namespace.statistics_resolved(&name)?.encode())?;
            Ok(Message::new(protocol::SUCCESS, &[])?)
        }
        protocol::METADATA if flags <= 1 => {
            let path = decode_path(&mut request, *length, inline, 0)?;
            let path = resolve(namespace, directories, anchor, &path, flags == 1, false)?;
            metadata_response(task, namespace.metadata(&path)?)
        }
        protocol::READ_LINK if flags == 0 => {
            let path = decode_path(&mut request, *length, inline, 1)?;
            let path = resolve(namespace, directories, anchor, &path, false, false)?;
            let mut output = take_frames(&mut request, Rights::WRITE)?;
            let bytes = namespace.read_link(&path)?;
            output.write(0, &bytes)?;
            Ok(Message::new(protocol::SUCCESS, &[bytes.len() as u64])?)
        }
        _ => Err(Error::InvalidRequest),
    }
}

fn update_at(
    namespace: &Namespace,
    directories: &BTreeMap<u64, Rc<Directory>>,
    method: u64,
    anchor: u64,
    flags: u64,
    words: &[u64],
    mut request: ReceivedMessage,
) -> Result<Message, Error> {
    let [first, inline @ ..] = words else {
        return Err(Error::InvalidRequest);
    };
    match method {
        protocol::SET_ATTRIBUTES if flags <= 3 => {
            let observed = flags & protocol::OBSERVE_ATTRIBUTES != 0;
            let (expected, inline) = if observed {
                let [device, inode, inline @ ..] = inline else {
                    return Err(Error::InvalidRequest);
                };
                (Some((*device, *inode)), inline)
            } else {
                (None, inline)
            };
            let path = decode_path(&mut request, *first, inline, 1 + usize::from(observed))?;
            let path = resolve(namespace, directories, anchor, &path, flags & 1 != 0, false)?;
            if let Some(expected) = expected {
                let info = namespace.metadata(&path)?;
                if (info.device, info.inode) != expected {
                    return Err(Error::Retry);
                }
                let mut report = take_frames(&mut request, Rights::WRITE)?;
                write_entry(namespace, &path, &mut report)?;
            }
            let input = take_frames(&mut request, Rights::READ)?;
            let mut bytes = [0; crate::Attributes::SIZE];
            input.read(0, &mut bytes)?;
            namespace.set_attributes(&path, crate::Attributes::decode(&bytes)?)?;
            Ok(Message::new(protocol::SUCCESS, &[])?)
        }
        protocol::MKDIR if flags & 1 == 0 => {
            let length = *first & 0xffff_ffff;
            let permissions = u16::try_from(*first >> 32).map_err(|_| Error::InvalidRequest)?;
            let (identity, inline) = creation_identity(flags, inline)?;
            let count = group_count(flags)?;
            let mut path = decode_path(&mut request, length, inline, usize::from(count != 0))?;
            let groups = creation_groups(&mut request, count)?;
            trim_slashes(&mut path);
            let path = resolve(namespace, directories, anchor, &path, false, true)?;
            let owner = identity.map(|word| create_owner(word, &groups));
            check_create(namespace, &path, owner)?;
            namespace.mkdir_with_owner(&path, permissions, owner)?;
            Ok(Message::new(protocol::SUCCESS, &[])?)
        }
        protocol::UNLINK => remove(
            namespace,
            directories,
            anchor,
            flags,
            &mut request,
            *first,
            inline,
        ),
        _ => Err(Error::InvalidRequest),
    }
}

fn link_at(
    namespace: &Namespace,
    directories: &BTreeMap<u64, Rc<Directory>>,
    method: u64,
    anchor: u64,
    flags: u64,
    words: &[u64],
    mut request: ReceivedMessage,
) -> Result<Message, Error> {
    let observe = method == protocol::RENAME && flags & protocol::OBSERVE_RENAME != 0;
    let flags = if observe {
        flags & !protocol::OBSERVE_RENAME
    } else {
        flags
    };
    let count = group_count(flags)?;
    let group_handle = usize::from(count != 0);
    let follow = flags & 1 != 0;
    match (method, words) {
        (
            protocol::RENAME | protocol::HARD_LINK,
            [first, second, target_anchor, credentials @ ..],
        ) => {
            if method == protocol::RENAME && follow {
                return Err(Error::InvalidRequest);
            }
            let (identity, remaining) = creation_identity(flags, credentials)?;
            if !remaining.is_empty() {
                return Err(Error::InvalidRequest);
            }
            let source = decode_path(&mut request, *first, &[], 1 + group_handle)?;
            let target = decode_path(&mut request, *second, &[], group_handle)?;
            let groups = creation_groups(&mut request, count)?;
            let owner = identity.map(|word| create_owner(word, &groups));
            if method == protocol::RENAME {
                entry_name(&source)?;
            }
            entry_name(&target)?;
            let source = resolve(namespace, directories, anchor, &source, follow, false)?;
            let target = resolve(namespace, directories, *target_anchor, &target, false, true)?;
            if method == protocol::RENAME {
                check_mutation(namespace, &source, owner, true)?;
                check_mutation(namespace, &target, owner, true)?;
                if observe {
                    let report = rename_report(namespace, &source, &target)?;
                    namespace.rename(&source, &target)?;
                    return Ok(Message::new(
                        protocol::SUCCESS,
                        report.as_ref().map_or(&[], |words| &words[..]),
                    )?);
                }
                namespace.rename(&source, &target)?;
            } else {
                if let Some(owner) = owner.filter(|owner| owner.uid != 0) {
                    check_search(namespace, &source, owner)?;
                }
                check_create(namespace, &target, owner)?;
                namespace.hard_link(&source, &target)?;
            }
            Ok(Message::new(protocol::SUCCESS, &[])?)
        }
        (protocol::SYMLINK, [first, second, credentials @ ..]) if !follow => {
            let (identity, remaining) = creation_identity(flags, credentials)?;
            if !remaining.is_empty() {
                return Err(Error::InvalidRequest);
            }
            let target = decode_path(&mut request, *first, &[], 1 + group_handle)?;
            let path = decode_path(&mut request, *second, &[], group_handle)?;
            let groups = creation_groups(&mut request, count)?;
            let path = resolve(namespace, directories, anchor, &path, false, true)?;
            check_create(
                namespace,
                &path,
                identity.map(|word| create_owner(word, &groups)),
            )?;
            namespace.symlink(&target, &path)?;
            Ok(Message::new(protocol::SUCCESS, &[])?)
        }
        _ => Err(Error::InvalidRequest),
    }
}

fn parent_and_name(path: &[u8]) -> (&[u8], &[u8]) {
    path.iter()
        .rposition(|byte| *byte == b'/')
        .map_or((b"/", path), |slash| {
            (&path[..slash.max(1)], &path[slash + 1..])
        })
}

fn write_entry(
    namespace: &Namespace,
    path: &[u8],
    report: &mut Handle<Memory>,
) -> Result<(), Error> {
    let (parent, name) = parent_and_name(path);
    report.write(0, &(name.len() as u64).to_le_bytes())?;
    if !name.is_empty() {
        let parent = namespace.metadata(parent)?;
        report.write(8, &parent.device.to_le_bytes())?;
        report.write(16, &parent.inode.to_le_bytes())?;
        report.write(24, name)?;
    }
    Ok(())
}

fn rename_report(
    namespace: &Namespace,
    source: &[u8],
    target: &[u8],
) -> Result<Option<[u64; 6]>, Error> {
    let moved = namespace.metadata(source)?;
    let replaced = match namespace.metadata(target) {
        Ok(info) => Some(info),
        Err(Error::NotFound) => None,
        Err(error) => return Err(error),
    };
    if replaced.is_some_and(|info| (info.device, info.inode) == (moved.device, moved.inode)) {
        return Ok(None);
    }
    let from = namespace.metadata(parent_and_name(source).0)?;
    let to = namespace.metadata(parent_and_name(target).0)?;
    let directory = |info: Metadata| info.mode & 0o170000 == 0o040000;
    let flags = u64::from(directory(moved))
        | if let Some(info) = replaced {
            2 | (u64::from(directory(info) || info.links == 1) << 2)
        } else {
            0
        };
    Ok(Some([
        moved.device,
        from.inode,
        to.inode,
        moved.inode,
        replaced.map_or(0, |info| info.inode),
        flags,
    ]))
}

fn open_at(
    _task: &'static Handle<runtime::Task>,
    namespace: &Namespace,
    state: &mut ServiceState,
    (owner, id): (u64, u64),
    (method, anchor, flags): (u64, u64, u64),
    words: &[u64],
    mut request: ReceivedMessage,
) -> Result<Message, Error> {
    let track = flags & protocol::TRACK_DENTRY != 0;
    let flags = flags & !protocol::TRACK_DENTRY;
    let (node, path) = match (method, words) {
        (protocol::OPEN_DIRECTORY, [length, inline @ ..]) if flags <= 1 => {
            let path = decode_path(&mut request, *length, inline, 0)?;
            let path = resolve(
                namespace,
                &state.directories,
                anchor,
                &path,
                flags == 1,
                false,
            )?;
            (
                Node::Directory(Rc::new(namespace.open_directory(&path)?)),
                path,
            )
        }
        (protocol::OPEN, [length_and_perms, open_flags, inline @ ..]) => {
            let length = *length_and_perms & 0xffff_ffff;
            let permissions = *length_and_perms >> 32;
            let observe = *open_flags & protocol::OBSERVE_CREATE != 0;
            let options = crate::OpenOptions::decode(
                *open_flags & !(protocol::OPEN_CREATE_TIME | protocol::OBSERVE_CREATE),
                permissions,
            )?;
            if observe && !options.create {
                return Err(Error::InvalidRequest);
            }
            if flags > 1 && !options.create {
                return Err(Error::InvalidRequest);
            }
            let (timestamp, inline) = if *open_flags & protocol::OPEN_CREATE_TIME != 0 {
                let [seconds, nanoseconds, remaining @ ..] = inline else {
                    return Err(Error::InvalidRequest);
                };
                if !options.create
                    || flags & protocol::CREATE_OWNER == 0
                    || *nanoseconds >= 1_000_000_000
                {
                    return Err(Error::InvalidRequest);
                }
                (
                    Some(crate::Timestamp {
                        seconds: *seconds as i64,
                        nanoseconds: *nanoseconds as u32,
                    }),
                    remaining,
                )
            } else {
                (None, inline)
            };
            let (identity, inline) = creation_identity(flags, inline)?;
            let count = usize::try_from(flags >> protocol::CREATE_GROUP_COUNT_SHIFT)
                .map_err(|_| Error::InvalidRequest)?;
            if count > protocol::MAX_CREATE_GROUPS {
                return Err(Error::InvalidRequest);
            }
            let path = decode_path(
                &mut request,
                length,
                inline,
                usize::from(count != 0) + usize::from(observe),
            )?;
            let groups = creation_groups(&mut request, count)?;
            let follow = flags & 1 != 0 && !(options.create && options.exclusive);
            let path = resolve(
                namespace,
                &state.directories,
                anchor,
                &path,
                follow,
                options.create,
            )?;
            let mut report = if observe {
                Some(take_frames(&mut request, Rights::WRITE)?)
            } else {
                None
            };
            let (node, created) = open_node(
                namespace,
                state,
                &path,
                options,
                false,
                identity.map(|word| create_owner(word, &groups)),
                timestamp,
            )?;
            if let Some(report) = &mut report {
                if created {
                    write_entry(namespace, &path, report)?;
                } else {
                    report.write(0, &0u64.to_le_bytes())?;
                }
            }
            (node, path)
        }
        _ => return Err(Error::InvalidRequest),
    };
    let response = session_response(
        &state.clients.get(&owner).ok_or(Error::InvalidRequest)?.pool,
        &node,
        None,
    )?;
    let entry = if track {
        namespace.retain_dentry(&path)?
    } else {
        None
    };
    state.add_session(owner, id, node)?;
    if let Some(entry) = entry {
        let (opened, _) = entry.current();
        state
            .session_entries
            .insert((owner, id), super::TrackedEntry { opened, entry });
    }
    Ok(response)
}

fn creation_identity(flags: u64, words: &[u64]) -> Result<(Option<u64>, &[u64]), Error> {
    if flags & protocol::CREATE_OWNER != 0 {
        let (identity, inline) = words.split_first().ok_or(Error::InvalidRequest)?;
        Ok((Some(*identity), inline))
    } else if flags <= 1 {
        Ok((None, words))
    } else {
        Err(Error::InvalidRequest)
    }
}

fn group_count(flags: u64) -> Result<usize, Error> {
    let count = usize::try_from(flags >> protocol::CREATE_GROUP_COUNT_SHIFT)
        .map_err(|_| Error::InvalidRequest)?;
    if count > protocol::MAX_CREATE_GROUPS {
        return Err(Error::InvalidRequest);
    }
    Ok(count)
}

fn check_create(
    namespace: &Namespace,
    path: &[u8],
    owner: Option<crate::CreateOwner<'_>>,
) -> Result<(), Error> {
    let Some(owner) = owner.filter(|owner| owner.uid != 0) else {
        return Ok(());
    };
    let parent = check_search(namespace, path, owner)?;
    match namespace.metadata(path) {
        Ok(_) => Err(Error::AlreadyExists),
        Err(Error::NotFound) if permits(owner, &parent, 2) => Ok(()),
        Err(Error::NotFound) => Err(Error::AccessDenied),
        Err(error) => Err(error),
    }
}

fn check_mutation(
    namespace: &Namespace,
    path: &[u8],
    owner: Option<crate::CreateOwner<'_>>,
    sticky: bool,
) -> Result<(), Error> {
    let Some(owner) = owner.filter(|owner| owner.uid != 0) else {
        return Ok(());
    };
    let parent = check_search(namespace, path, owner)?;
    if !permits(owner, &parent, 2) {
        return Err(Error::AccessDenied);
    }
    if sticky && parent.mode & 0o1000 != 0 && parent.uid != owner.uid {
        match namespace.metadata(path) {
            Ok(victim) if victim.uid != owner.uid => return Err(Error::OperationNotPermitted),
            Ok(_) | Err(Error::NotFound) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn check_search(
    namespace: &Namespace,
    path: &[u8],
    owner: crate::CreateOwner<'_>,
) -> Result<Metadata, Error> {
    let mut parent = namespace.metadata(b"/")?;
    if !permits(owner, &parent, 1) {
        return Err(Error::AccessDenied);
    }
    for (index, _) in path
        .iter()
        .enumerate()
        .skip(1)
        .filter(|(_, byte)| **byte == b'/')
    {
        parent = namespace.metadata(&path[..index])?;
        if crate::FileType::from_mode(parent.mode) != crate::FileType::Directory {
            return Err(Error::NotDirectory);
        }
        if !permits(owner, &parent, 1) {
            return Err(Error::AccessDenied);
        }
    }
    Ok(parent)
}

fn permits(owner: crate::CreateOwner<'_>, info: &Metadata, access: u32) -> bool {
    owner.permits(info.mode, info.uid, info.gid, access)
}

fn creation_groups(request: &mut ReceivedMessage, count: usize) -> Result<Vec<u32>, Error> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let frame = take_frames(request, Rights::READ)?;
    let mut bytes = alloc::vec![0; count * 4];
    frame.read(0, &mut bytes)?;
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| u32::from_le_bytes(*word))
        .collect())
}

fn create_owner(word: u64, groups: &[u32]) -> crate::CreateOwner<'_> {
    crate::CreateOwner {
        uid: word as u32,
        gid: (word >> 32) as u32,
        groups,
    }
}

fn trim_slashes(path: &mut Vec<u8>) {
    while path.len() > 1 && path.last() == Some(&b'/') {
        path.pop();
    }
}

fn entry_name(path: &[u8]) -> Result<(), Error> {
    match path
        .rsplit(|byte| *byte == b'/')
        .find(|part| !part.is_empty())
    {
        None | Some(b"." | b"..") => Err(Error::InvalidRequest),
        Some(_) => Ok(()),
    }
}

fn remove(
    namespace: &Namespace,
    directories: &BTreeMap<u64, Rc<Directory>>,
    anchor: u64,
    flags: u64,
    request: &mut ReceivedMessage,
    length: u64,
    inline: &[u64],
) -> Result<Message, Error> {
    let observe = flags & protocol::OBSERVE_UNLINK != 0;
    let flags = flags & !protocol::OBSERVE_UNLINK;
    let (identity, inline) = creation_identity(flags, inline)?;
    let count = group_count(flags)?;
    let mut path = decode_path(request, length, inline, usize::from(count != 0))?;
    let groups = creation_groups(request, count)?;
    let remove_directory = flags & 1 != 0;
    let trailing = path.ends_with(b"/");
    trim_slashes(&mut path);
    entry_name(&path)?;
    let path = resolve(namespace, directories, anchor, &path, false, false)?;
    let info = namespace.metadata(&path)?;
    if trailing && crate::FileType::from_mode(info.mode) != crate::FileType::Directory {
        return Err(Error::NotDirectory);
    }
    let directory = crate::FileType::from_mode(info.mode) == crate::FileType::Directory;
    if directory != remove_directory {
        return Err(if directory {
            Error::IsDirectory
        } else {
            Error::NotDirectory
        });
    }
    check_mutation(
        namespace,
        &path,
        identity.map(|word| create_owner(word, &groups)),
        true,
    )?;
    let observed = if observe {
        let parent = namespace.lookup_metadata(parent_and_name(&path).0, false)?;
        Some([
            info.device,
            info.inode,
            parent.device,
            parent.inode,
            u64::from(directory) | (u64::from(directory || info.links == 1) << 1),
        ])
    } else {
        None
    };
    namespace.unlink(&path)?;
    Ok(Message::new(
        protocol::SUCCESS,
        observed.as_ref().map_or(&[], |words| &words[..]),
    )?)
}

fn open_node(
    namespace: &Namespace,
    state: &ServiceState,
    path: &[u8],
    options: crate::OpenOptions,
    directory: bool,
    owner: Option<crate::CreateOwner<'_>>,
    timestamp: Option<crate::Timestamp>,
) -> Result<(Node, bool), Error> {
    if options.create
        && let Some(owner) = owner.filter(|owner| owner.uid != 0)
    {
        let parent = check_search(namespace, path, owner)?;
        match namespace.metadata(path) {
            Ok(_) if options.exclusive => return Err(Error::AlreadyExists),
            Ok(_) => {}
            Err(Error::NotFound) if permits(owner, &parent, 2) => {}
            Err(Error::NotFound) => return Err(Error::AccessDenied),
            Err(error) => return Err(error),
        }
    }
    if directory {
        return Ok((
            Node::Directory(Rc::new(namespace.open_directory(path)?)),
            false,
        ));
    }
    Ok({
        if !options.path_only
            && namespace.metadata(path).is_ok_and(|info| {
                crate::FileType::from_mode(info.mode) == crate::FileType::SymbolicLink
            })
        {
            return Err(if options.create && options.exclusive {
                Error::AlreadyExists
            } else {
                Error::TooManyLinks
            });
        }
        let without_truncate = crate::OpenOptions {
            truncate: false,
            ..options
        };
        match namespace.open_with_owner(path, without_truncate, owner, timestamp) {
            Ok((file, created)) if options.path_only => (Node::Path(file), created),
            Ok((file, created)) => {
                if options.truncate && !options.write {
                    file.check_writable()?;
                }
                (
                    state.file_node(file, options.write, options.truncate)?,
                    created,
                )
            }
            Err(Error::IsDirectory) if !options.write && !options.create && !options.truncate => (
                Node::Directory(Rc::new(namespace.open_directory(path)?)),
                false,
            ),
            Err(error) => return Err(error),
        }
    })
}
