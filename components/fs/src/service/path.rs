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
    FrameAllocation, Handle, Rights,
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
    _namespace: &Namespace,
    directory: &Rc<Directory>,
    pool: &crate::records::RecordPool,
    mut request: ReceivedMessage,
) -> Result<Message, Error> {
    if request.tag != protocol::DIRECTORY_PATH {
        return node_request(task, &Node::Directory(Rc::clone(directory)), pool, request);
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
    if flags & !0x301_ff07 != 0 {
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
        1 if rest.len() >= 2 => rest.split_at(2),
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
    {
        if !has_output {
            return Err(Error::InvalidRequest);
        }
        let mut output = take_frames(&mut request, Rights::WRITE)?;
        output.write(0, path)?;
        if action == 1 {
            let options = crate::OpenOptions::decode(arguments[0] & 0xff, arguments[1])?;
            if arguments[0] & !0x1ff != 0 {
                return Err(Error::InvalidRequest);
            }
            let node = open_node(namespace, path, options, arguments[0] & 0x100 != 0)?;
            let response = session_response(
                &state
                    .clients
                    .get(&client_key)
                    .ok_or(Error::InvalidRequest)?
                    .pool,
                &node,
                Some(path.len()),
            )?;
            state.add_session(client_key, id, node)?;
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
    output: &mut Handle<FrameAllocation>,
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
        protocol::STATFS if flags == 0 => {
            let name = decode_path(&mut request, *length, inline, 1)?;
            let name = resolve(namespace, directories, anchor, &name, true, false)?;
            let mut output = take_frames(&mut request, Rights::WRITE)?;
            output.write(0, &namespace.statistics(&name)?.encode())?;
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
        protocol::SET_ATTRIBUTES if flags <= 1 => {
            let path = decode_path(&mut request, *first, inline, 1)?;
            let path = resolve(namespace, directories, anchor, &path, flags == 1, false)?;
            let input = take_frames(&mut request, Rights::READ)?;
            let mut bytes = [0; crate::Attributes::SIZE];
            input.read(0, &mut bytes)?;
            namespace.set_attributes(&path, crate::Attributes::decode(&bytes)?)?;
            Ok(Message::new(protocol::SUCCESS, &[])?)
        }
        protocol::MKDIR if flags == 0 => {
            let length = *first & 0xffff_ffff;
            let permissions = u16::try_from(*first >> 32).map_err(|_| Error::InvalidRequest)?;
            let mut path = decode_path(&mut request, length, inline, 0)?;
            trim_slashes(&mut path);
            let path = resolve(namespace, directories, anchor, &path, false, true)?;
            namespace.mkdir_with_permissions(&path, permissions)?;
            Ok(Message::new(protocol::SUCCESS, &[])?)
        }
        protocol::UNLINK if flags <= 1 => remove(
            namespace,
            directories,
            anchor,
            flags == 1,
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
    match (method, words) {
        (protocol::RENAME | protocol::HARD_LINK, [first, second, target_anchor])
            if request.handles().len() == 2 && flags <= 1 =>
        {
            if method == protocol::RENAME && flags != 0 {
                return Err(Error::InvalidRequest);
            }
            let source = decode_path(&mut request, *first, &[], 1)?;
            let target = decode_path(&mut request, *second, &[], 0)?;
            if method == protocol::RENAME {
                entry_name(&source)?;
            }
            entry_name(&target)?;
            let source = resolve(namespace, directories, anchor, &source, flags == 1, false)?;
            let target = resolve(namespace, directories, *target_anchor, &target, false, true)?;
            if method == protocol::RENAME {
                namespace.rename(&source, &target)?;
            } else {
                namespace.hard_link(&source, &target)?;
            }
            Ok(Message::new(protocol::SUCCESS, &[])?)
        }
        (protocol::SYMLINK, [first, second]) if request.handles().len() == 2 && flags == 0 => {
            let target = decode_path(&mut request, *first, &[], 1)?;
            let path = decode_path(&mut request, *second, &[], 0)?;
            let path = resolve(namespace, directories, anchor, &path, false, true)?;
            namespace.symlink(&target, &path)?;
            Ok(Message::new(protocol::SUCCESS, &[])?)
        }
        _ => Err(Error::InvalidRequest),
    }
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
    if flags > 1 {
        return Err(Error::InvalidRequest);
    }
    let node = match (method, words) {
        (protocol::OPEN_DIRECTORY, [length, inline @ ..]) => {
            let path = decode_path(&mut request, *length, inline, 0)?;
            let path = resolve(
                namespace,
                &state.directories,
                anchor,
                &path,
                flags == 1,
                false,
            )?;
            Node::Directory(Rc::new(namespace.open_directory(&path)?))
        }
        (protocol::OPEN, [length_and_perms, open_flags, inline @ ..]) => {
            let length = *length_and_perms & 0xffff_ffff;
            let permissions = *length_and_perms >> 32;
            let options = crate::OpenOptions::decode(*open_flags, permissions)?;
            let path = decode_path(&mut request, length, inline, 0)?;
            let follow = flags == 1 && !(options.create && options.exclusive);
            let path = resolve(
                namespace,
                &state.directories,
                anchor,
                &path,
                follow,
                options.create,
            )?;
            open_node(namespace, &path, options, false)?
        }
        _ => return Err(Error::InvalidRequest),
    };
    let response = session_response(
        &state.clients.get(&owner).ok_or(Error::InvalidRequest)?.pool,
        &node,
        None,
    )?;
    state.add_session(owner, id, node)?;
    Ok(response)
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
    remove_directory: bool,
    request: &mut ReceivedMessage,
    length: u64,
    inline: &[u64],
) -> Result<Message, Error> {
    let mut path = decode_path(request, length, inline, 0)?;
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
    namespace.unlink(&path)?;
    Ok(Message::new(protocol::SUCCESS, &[])?)
}

fn open_node(
    namespace: &Namespace,
    path: &[u8],
    options: crate::OpenOptions,
    directory: bool,
) -> Result<Node, Error> {
    if directory {
        return Ok(Node::Directory(Rc::new(namespace.open_directory(path)?)));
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
        match namespace.open_with(path, options) {
            Ok(file) if options.path_only => Node::Path(file),
            Ok(file) => Node::File(file, options.write || options.truncate),
            Err(Error::IsDirectory) if !options.write && !options.create && !options.truncate => {
                Node::Directory(Rc::new(namespace.open_directory(path)?))
            }
            Err(error) => return Err(error),
        }
    })
}
