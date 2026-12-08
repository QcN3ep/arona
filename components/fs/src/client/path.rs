// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Relative path requests for directory sessions.

use super::pending::{metadata_call, op_call, statistics_call};
use super::request::{encode_path_request, output_request};
use super::response::{complete_directory, complete_open, complete_read_held};
use super::scratch::{ScratchBuffer, ScratchHold, ScratchPool};
use super::{
    Client, Directory, File, PAGE_SIZE, Pending, PendingBytes, PendingMetadata, PendingOp,
};
use crate::{
    CreateOwner, Error, Metadata, OpenOptions, ResolveOptions, ResolveOutcome,
    protocol::{self, response_result, transfer},
};
use alloc::{rc::Rc, sync::Arc, vec::Vec};
use runtime::{
    Handle, Memory, Rights, Task,
    ipc::{Message, ReceivedMessage},
};

pub enum OpenedNode<'a> {
    File(File<'a>),
    Directory(Directory<'a>),
}

pub type PendingNode<'a> = super::PathRequest<
    OpenedNode<'a>,
    (
        &'a Handle<Task>,
        Rc<super::FileConnection>,
        Arc<()>,
        Rc<ScratchPool>,
        ScratchHold,
        Option<ScratchBuffer>,
    ),
>;

/// Retained buffers and canonical fast-path state for an in-flight [`Client::start_resolve_at`] call.
pub struct ResolveState {
    pub(super) canonical: Option<Vec<u8>>,
    pub(super) hold: ScratchHold,
    pub(super) output: Option<ScratchBuffer>,
}

pub type PendingResolve = super::PathRequest<ResolveOutcome, ResolveState>;

/// A created socket inode and the session that prevents its identity from being reused.
pub type PendingSocket =
    Pending<(Metadata, Rc<super::FileConnection>), (Rc<super::FileConnection>, ScratchHold)>;

/// The parent and basename captured during a committed pathname operation.
pub struct NamedEntry {
    pub parent: (u64, u64),
    pub name: Vec<u8>,
}

pub type PendingObservedAttributes = Pending<Option<NamedEntry>, (ScratchHold, ScratchBuffer)>;

/// Ownership, timestamp, and optional creation reporting for a new file.
pub struct CreateOptions<'a> {
    pub owner: CreateOwner<'a>,
    pub timestamp: Option<crate::Timestamp>,
    pub observe: bool,
}

/// Inodes captured by the service in the same request as a committed rename.
pub struct Rename {
    pub from: (u64, u64),
    pub to: (u64, u64),
    pub moved: (u64, u64),
    pub directory: bool,
    pub replaced: Option<((u64, u64), bool)>,
}

pub type PendingRename = Pending<Option<Rename>, ScratchHold>;

/// The inode and parent affected by a committed unlink.
pub struct Unlink {
    pub inode: (u64, u64),
    pub parent: (u64, u64),
    pub directory: bool,
    pub last_link: bool,
}

pub type PendingUnlink = Pending<Unlink, ScratchHold>;

impl<'a> Client<'a> {
    /// Opens a linked inode in a particular mounted filesystem instance.
    pub fn start_open_inode(
        &self,
        mount: u64,
        inode: u64,
        options: OpenOptions,
        require_directory: bool,
    ) -> Result<PendingNode<'a>, Error> {
        if options.create || options.exclusive {
            return Err(Error::InvalidRequest);
        }
        let mode = u64::from(options.path_only)
            | (u64::from(options.write) << 1)
            | (u64::from(options.truncate) << 2)
            | (u64::from(require_directory) << 3);
        let channel = self.file_connection()?;
        let mut request = Message::new(protocol::OPEN_INODE, &[mount, inode, mode])?;
        channel.address(&mut request);
        super::PathRequest::start(
            &self.channel,
            request,
            (
                self.task,
                channel,
                Arc::clone(&self.identity),
                Rc::clone(&self.scratch),
                ScratchHold::default(),
                None,
            ),
            |(task, channel, identity, scratch, hold, _), response| {
                complete_node((task, channel, identity, scratch, hold), response)
            },
        )
    }

    pub fn start_resolve_at(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        options: ResolveOptions,
    ) -> Result<PendingResolve, Error> {
        check_path(path)?;
        let anchor = self.anchor_id(directory)?;
        let canonical =
            (anchor == 0 && crate::path::is_canonical_absolute(path)).then(|| path.to_vec());
        let has_output = canonical.is_none();
        let flags = options.encode()? | (u64::from(has_output) << 16);
        let header = [protocol::RESOLVE | (flags << 8), anchor, path.len() as u64];
        let (mut request, hold) =
            encode_path_request(&self.scratch, self.task, protocol::RELATIVE, &header, path)?;
        let output = if has_output {
            let (buffer, handle) = self.scratch.output(self.task, PAGE_SIZE)?;
            transfer(&mut request, handle, Rights::WRITE)?;
            Some(buffer)
        } else {
            None
        };
        super::PathRequest::start(
            &self.channel,
            request,
            ResolveState {
                canonical,
                hold,
                output,
            },
            complete_resolve,
        )
    }

    pub fn start_statistics_at(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
    ) -> Result<super::PendingStatistics, Error> {
        self.start_statistics_following_at(directory, path, true)
    }

    pub fn start_statistics_following_at(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        follow: bool,
    ) -> Result<super::PendingStatistics, Error> {
        let (request, hold) =
            self.relative_path(protocol::STATFS, directory, u64::from(!follow), path, &[])?;
        statistics_call(&self.scratch, self.task, &self.channel, request, hold)
    }

    pub fn start_open_at(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        options: OpenOptions,
        follow: bool,
        require_directory: bool,
    ) -> Result<PendingNode<'a>, Error> {
        self.start_open_with_owner(directory, path, options, follow, require_directory, None)
    }

    pub fn start_open_with_owner(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        options: OpenOptions,
        follow: bool,
        require_directory: bool,
        owner: Option<CreateOwner<'_>>,
    ) -> Result<PendingNode<'a>, Error> {
        let creation = owner.map(|owner| CreateOptions {
            owner,
            timestamp: None,
            observe: false,
        });
        self.start_open_with_creation(
            directory,
            path,
            options,
            follow,
            (require_directory, false),
            creation,
        )
    }

    /// Opens a file and supplies the ownership and timestamp for any newly created inode.
    pub fn start_open_with_creation(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        options: OpenOptions,
        follow: bool,
        (require_directory, track): (bool, bool),
        creation: Option<CreateOptions<'_>>,
    ) -> Result<PendingNode<'a>, Error> {
        options.validate()?;
        if creation.is_some() && (!options.create || require_directory) {
            return Err(Error::InvalidRequest);
        }
        check_path(path)?;
        let anchor = self.anchor_id(directory)?;
        let channel = self.file_connection()?;
        let [mut open_flags, permissions] = options.encode();
        let observe = creation.as_ref().is_some_and(|creation| creation.observe);
        if observe {
            open_flags |= protocol::OBSERVE_CREATE;
        }
        let path_flags = u64::from(follow) | if track { protocol::TRACK_DENTRY } else { 0 };
        let (mut request, hold) = if require_directory {
            let header = [
                protocol::OPEN_DIRECTORY | (path_flags << 8),
                anchor,
                path.len() as u64,
            ];
            encode_path_request(&self.scratch, self.task, protocol::RELATIVE, &header, path)?
        } else {
            let mut header = [
                protocol::OPEN | (path_flags << 8),
                anchor,
                (path.len() as u64) | (permissions << 32),
                open_flags,
                0,
                0,
                0,
            ];
            match creation {
                Some(CreateOptions {
                    owner,
                    timestamp: Some(time),
                    ..
                }) => {
                    header[3] |= protocol::OPEN_CREATE_TIME;
                    header[4] = time.seconds as u64;
                    header[5] = u64::from(time.nanoseconds);
                    self.creation_request(&mut header, path, owner)?
                }
                Some(CreateOptions {
                    owner,
                    timestamp: None,
                    ..
                }) => self.creation_request(&mut header[..5], path, owner)?,
                None => encode_path_request(
                    &self.scratch,
                    self.task,
                    protocol::RELATIVE,
                    &header[..4],
                    path,
                )?,
            }
        };
        let report = if observe {
            let (buffer, handle) = self.scratch.output(self.task, PAGE_SIZE)?;
            transfer(&mut request, handle, Rights::WRITE)?;
            Some(buffer)
        } else {
            None
        };
        channel.address(&mut request);
        super::PathRequest::start(
            &self.channel,
            request,
            (
                self.task,
                channel,
                Arc::clone(&self.identity),
                Rc::clone(&self.scratch),
                hold,
                report,
            ),
            |(task, channel, identity, scratch, hold, report), response| {
                let mut node = complete_node((task, channel, identity, scratch, hold), response)?;
                if let Some(report) = report
                    && let OpenedNode::File(file) = &mut node
                {
                    file.creation = complete_named_entry(report)?;
                }
                Ok(node)
            },
        )
    }

    pub fn start_metadata_at(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        follow: bool,
    ) -> Result<PendingMetadata, Error> {
        let (request, hold) =
            self.relative_path(protocol::METADATA, directory, u64::from(follow), path, &[])?;
        metadata_call(&self.channel, request, hold)
    }

    pub fn start_set_attributes_at(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        attributes: crate::Attributes,
        follow: bool,
    ) -> Result<PendingOp, Error> {
        attributes.validate()?;
        let (mut request, mut hold) = self.relative_path(
            protocol::SET_ATTRIBUTES,
            directory,
            u64::from(follow),
            path,
            &[],
        )?;
        let (attr_buf, attr_handle) = self.scratch.input(self.task, &attributes.encode())?;
        transfer(&mut request, attr_handle, Rights::READ)?;
        hold.push(attr_buf);
        op_call(&self.channel, request, hold)
    }

    /// Updates the resolved inode if its identity still matches the caller's lookup.
    pub fn start_observed_attributes_at(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        attributes: crate::Attributes,
        follow: bool,
        (device, inode): (u64, u64),
    ) -> Result<PendingObservedAttributes, Error> {
        attributes.validate()?;
        let (request, mut hold) = self.relative_path(
            protocol::SET_ATTRIBUTES,
            directory,
            u64::from(follow) | protocol::OBSERVE_ATTRIBUTES,
            path,
            &[device, inode],
        )?;
        let (attr_buf, attr_handle) = self.scratch.input(self.task, &attributes.encode())?;
        let (mut request, report) = output_request(&self.scratch, self.task, request, PAGE_SIZE)?;
        // The service consumes the output before the attribute input.
        transfer(&mut request, attr_handle, Rights::READ)?;
        hold.push(attr_buf);
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            (hold, report),
            |(hold, report), response| {
                super::response::complete_op(hold, response)?;
                complete_named_entry(report)
            },
        ))
    }

    pub fn start_mkdir_at(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        permissions: u16,
    ) -> Result<PendingOp, Error> {
        self.start_mkdir_with_owner(directory, path, permissions, None)
    }

    pub fn start_mkdir_with_owner(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        permissions: u16,
        owner: Option<CreateOwner<'_>>,
    ) -> Result<PendingOp, Error> {
        check_path(path)?;
        let anchor = self.anchor_id(directory)?;
        let mut header = [
            protocol::MKDIR,
            anchor,
            (path.len() as u64) | (u64::from(permissions) << 32),
            0,
        ];
        let (request, hold) = if let Some(owner) = owner {
            self.creation_request(&mut header, path, owner)?
        } else {
            encode_path_request(
                &self.scratch,
                self.task,
                protocol::RELATIVE,
                &header[..3],
                path,
            )?
        };
        op_call(&self.channel, request, hold)
    }

    fn creation_request(
        &self,
        header: &mut [u64],
        path: &[u8],
        owner: CreateOwner<'_>,
    ) -> Result<(Message, ScratchHold), Error> {
        encode_identity(header, owner)?;
        let (mut request, mut hold) =
            encode_path_request(&self.scratch, self.task, protocol::RELATIVE, header, path)?;
        self.attach_groups(&mut request, &mut hold, owner.groups)?;
        Ok((request, hold))
    }

    fn attach_groups(
        &self,
        request: &mut Message,
        hold: &mut ScratchHold,
        groups: &[u32],
    ) -> Result<(), Error> {
        if !groups.is_empty() {
            let bytes: Vec<u8> = groups.iter().flat_map(|gid| gid.to_le_bytes()).collect();
            let (groups, handle) = self.scratch.input(self.task, &bytes)?;
            transfer(request, handle, Rights::READ)?;
            hold.push(groups);
        }
        Ok(())
    }

    pub fn start_make_node_at(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        mode: u16,
        rdev: u32,
        owner: CreateOwner<'_>,
    ) -> Result<PendingOp, Error> {
        check_path(path)?;
        let anchor = self.anchor_id(directory)?;
        let mut header = [
            protocol::MAKE_NODE,
            anchor,
            (path.len() as u64) | (u64::from(mode) << 32),
            u64::from(rdev),
            0,
        ];
        let (request, hold) = self.creation_request(&mut header, path, owner)?;
        op_call(&self.channel, request, hold)
    }

    pub fn start_create_socket_at(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        permissions: u16,
        owner: CreateOwner<'_>,
    ) -> Result<PendingSocket, Error> {
        check_path(path)?;
        let anchor = self.anchor_id(directory)?;
        let channel = self.file_connection()?;
        let mut header = [
            protocol::CREATE_SOCKET,
            anchor,
            (path.len() as u64) | (u64::from(permissions) << 32),
            0,
        ];
        let (mut request, hold) = self.creation_request(
            &mut header,
            path,
            CreateOwner {
                groups: &[],
                ..owner
            },
        )?;
        channel.address(&mut request);
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            (channel, hold),
            |(channel, hold), response| {
                let metadata = super::response::complete_metadata_held(hold, response)?;
                Ok((metadata, channel))
            },
        ))
    }

    pub fn start_unlink_at(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        remove_directory: bool,
    ) -> Result<PendingOp, Error> {
        self.start_unlink_as(directory, path, remove_directory, None)
    }

    pub fn start_unlink_as(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        remove_directory: bool,
        owner: Option<CreateOwner<'_>>,
    ) -> Result<PendingOp, Error> {
        let (request, hold) =
            self.unlink_request(directory, path, remove_directory, owner, false)?;
        op_call(&self.channel, request, hold)
    }

    pub fn start_observed_unlink(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        remove_directory: bool,
        owner: Option<CreateOwner<'_>>,
    ) -> Result<PendingUnlink, Error> {
        let (mut request, hold) =
            self.unlink_request(directory, path, remove_directory, owner, true)?;
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            hold,
            |hold, response| {
                hold.recycle();
                let [device, inode, parent_device, parent_inode, flags @ 0..=3] =
                    *response_result(response)?.words()
                else {
                    return Err(Error::InvalidData);
                };
                Ok(Unlink {
                    inode: (device, inode),
                    parent: (parent_device, parent_inode),
                    directory: flags & 1 != 0,
                    last_link: flags & 2 != 0,
                })
            },
        ))
    }

    fn unlink_request(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        remove_directory: bool,
        owner: Option<CreateOwner<'_>>,
        observe: bool,
    ) -> Result<(Message, ScratchHold), Error> {
        let mask = u64::from(remove_directory) | if observe { protocol::OBSERVE_UNLINK } else { 0 };
        if let Some(owner) = owner {
            check_path(path)?;
            let anchor = self.anchor_id(directory)?;
            let mut header = [protocol::UNLINK | (mask << 8), anchor, path.len() as u64, 0];
            self.creation_request(&mut header, path, owner)
        } else {
            self.relative_path(protocol::UNLINK, directory, mask, path, &[])
        }
    }

    pub fn start_rename_at(
        &self,
        source: (Option<&Directory<'_>>, &[u8]),
        target: (Option<&Directory<'_>>, &[u8]),
    ) -> Result<PendingOp, Error> {
        self.start_link_as(source, target, None, None)
    }

    pub fn start_hard_link_at(
        &self,
        source: (Option<&Directory<'_>>, &[u8]),
        target: (Option<&Directory<'_>>, &[u8]),
        follow: bool,
    ) -> Result<PendingOp, Error> {
        self.start_link_as(source, target, Some(follow), None)
    }

    /// Requests a hard link with the chosen source following mode, or a rename.
    pub fn start_link_as(
        &self,
        source: (Option<&Directory<'_>>, &[u8]),
        target: (Option<&Directory<'_>>, &[u8]),
        follow_link: Option<bool>,
        owner: Option<CreateOwner<'_>>,
    ) -> Result<PendingOp, Error> {
        let (request, hold) = self.link_request(source, target, follow_link, owner, false)?;
        op_call(&self.channel, request, hold)
    }

    pub fn start_observed_rename(
        &self,
        source: (Option<&Directory<'_>>, &[u8]),
        target: (Option<&Directory<'_>>, &[u8]),
        owner: Option<CreateOwner<'_>>,
    ) -> Result<PendingRename, Error> {
        let (mut request, hold) = self.link_request(source, target, None, owner, true)?;
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            hold,
            |hold, response| {
                hold.recycle();
                match response_result(response)?.words() {
                    [] => Ok(None),
                    &[device, from, to, moved, replaced, flags] => Ok(Some(Rename {
                        from: (device, from),
                        to: (device, to),
                        moved: (device, moved),
                        directory: flags & 1 != 0,
                        replaced: (flags & 2 != 0).then_some(((device, replaced), flags & 4 != 0)),
                    })),
                    _ => Err(Error::InvalidData),
                }
            },
        ))
    }

    fn link_request(
        &self,
        source: (Option<&Directory<'_>>, &[u8]),
        target: (Option<&Directory<'_>>, &[u8]),
        follow_link: Option<bool>,
        owner: Option<CreateOwner<'_>>,
        observe: bool,
    ) -> Result<(Message, ScratchHold), Error> {
        let method = if follow_link.is_some() {
            protocol::HARD_LINK
        } else {
            protocol::RENAME
        };
        check_path(source.1)?;
        check_path(target.1)?;
        let source_anchor = self.anchor_id(source.0)?;
        let target_anchor = self.anchor_id(target.0)?;
        let (first_buf, first_handle) = self.scratch.input(self.task, source.1)?;
        let (second_buf, second_handle) = self.scratch.input(self.task, target.1)?;
        let mut words = [
            method
                | ((u64::from(follow_link.unwrap_or(false))
                    | if observe { protocol::OBSERVE_RENAME } else { 0 })
                    << 8),
            source_anchor,
            source.1.len() as u64,
            target.1.len() as u64,
            target_anchor,
            0,
        ];
        let mut request = Message::new(protocol::RELATIVE, identity_words(&mut words, owner)?)?;
        transfer(&mut request, first_handle, Rights::READ)?;
        transfer(&mut request, second_handle, Rights::READ)?;
        let mut hold = ScratchHold::default();
        hold.push(first_buf);
        hold.push(second_buf);
        if let Some(owner) = owner {
            self.attach_groups(&mut request, &mut hold, owner.groups)?;
        }
        Ok((request, hold))
    }

    pub fn start_symlink_at(
        &self,
        target: &[u8],
        directory: Option<&Directory<'_>>,
        path: &[u8],
    ) -> Result<PendingOp, Error> {
        self.start_symlink_as(target, directory, path, None)
    }

    pub fn start_symlink_as(
        &self,
        target: &[u8],
        directory: Option<&Directory<'_>>,
        path: &[u8],
        owner: Option<CreateOwner<'_>>,
    ) -> Result<PendingOp, Error> {
        check_path(target)?;
        check_path(path)?;
        let anchor = self.anchor_id(directory)?;
        let (target_buf, target_handle) = self.scratch.input(self.task, target)?;
        let (path_buf, path_handle) = self.scratch.input(self.task, path)?;
        let mut words = [
            protocol::SYMLINK,
            anchor,
            target.len() as u64,
            path.len() as u64,
            0,
        ];
        let mut request = Message::new(protocol::RELATIVE, identity_words(&mut words, owner)?)?;
        transfer(&mut request, target_handle, Rights::READ)?;
        transfer(&mut request, path_handle, Rights::READ)?;
        let mut hold = ScratchHold::default();
        hold.push(target_buf);
        hold.push(path_buf);
        if let Some(owner) = owner {
            self.attach_groups(&mut request, &mut hold, owner.groups)?;
        }
        op_call(&self.channel, request, hold)
    }

    pub fn start_read_link_at(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
    ) -> Result<PendingBytes, Error> {
        let (request, hold) = self.relative_path(protocol::READ_LINK, directory, 0, path, &[])?;
        let (mut request, output) = output_request(&self.scratch, self.task, request, PAGE_SIZE)?;
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            (output, PAGE_SIZE - 1, hold),
            complete_read_held,
        ))
    }

    pub(super) fn anchor_id(&self, directory: Option<&Directory<'_>>) -> Result<u64, Error> {
        let Some(directory) = directory else {
            return Ok(0);
        };
        if !Arc::ptr_eq(&self.identity, &directory.owner) {
            return Err(Error::InvalidRequest);
        }
        Ok(directory.id)
    }

    pub(super) fn relative_path(
        &self,
        method: u64,
        directory: Option<&Directory<'_>>,
        flags: u64,
        path: &[u8],
        extra: &[u64],
    ) -> Result<(Message, ScratchHold), Error> {
        check_path(path)?;
        let anchor = self.anchor_id(directory)?;
        let mut header = Vec::with_capacity(3 + extra.len());
        header.extend_from_slice(&[method | (flags << 8), anchor, path.len() as u64]);
        header.extend_from_slice(extra);
        encode_path_request(&self.scratch, self.task, protocol::RELATIVE, &header, path)
    }
}

fn identity_words<'a>(
    words: &'a mut [u64],
    owner: Option<CreateOwner<'_>>,
) -> Result<&'a [u64], Error> {
    if let Some(owner) = owner {
        encode_identity(words, owner)?;
        Ok(words)
    } else {
        Ok(&words[..words.len() - 1])
    }
}

fn encode_identity(words: &mut [u64], owner: CreateOwner<'_>) -> Result<(), Error> {
    if owner.groups.len() > protocol::MAX_CREATE_GROUPS {
        return Err(Error::InvalidRequest);
    }
    words[0] |= (protocol::CREATE_OWNER
        | (owner.groups.len() as u64) << protocol::CREATE_GROUP_COUNT_SHIFT)
        << 8;
    *words.last_mut().unwrap() = u64::from(owner.uid) | (u64::from(owner.gid) << 32);
    Ok(())
}

impl Directory<'_> {
    pub fn start_path(&self) -> Result<PendingBytes, Error> {
        start_directory_path(&self.file.channel, &self.file.scratch, self.file.task)
    }
}

impl Client<'_> {
    /// Reads the current path of a retained directory session.
    pub fn start_directory_path(
        &self,
        directory: &super::FileConnection,
    ) -> Result<PendingBytes, Error> {
        start_directory_path(directory, &self.scratch, self.task)
    }
}

fn start_directory_path(
    directory: &super::FileConnection,
    scratch: &Rc<ScratchPool>,
    task: &Handle<Task>,
) -> Result<PendingBytes, Error> {
    let (mut request, output) = output_request(
        scratch,
        task,
        Message::new(protocol::DIRECTORY_PATH, &[])?,
        PAGE_SIZE,
    )?;
    Ok(Pending::new(
        directory.start_call(&mut request)?,
        (output, PAGE_SIZE - 1, ScratchHold::default()),
        complete_read_held,
    ))
}

pub(super) fn check_path(path: &[u8]) -> Result<(), Error> {
    if path.is_empty() || path.len() >= PAGE_SIZE || path.contains(&0) {
        return Err(Error::InvalidRequest);
    }
    Ok(())
}

fn complete_named_entry(report: ScratchBuffer) -> Result<Option<NamedEntry>, Error> {
    let mut header = [0; 24];
    report.read(0, &mut header)?;
    let [length, device, inode] = header.as_chunks::<8>().0 else {
        unreachable!()
    };
    let length = u64::from_le_bytes(*length);
    if length > 255 {
        return Err(Error::InvalidData);
    }
    let creation = if length != 0 {
        let mut name = alloc::vec![0; length as usize];
        report.read(24, &mut name)?;
        Some(NamedEntry {
            parent: (u64::from_le_bytes(*device), u64::from_le_bytes(*inode)),
            name,
        })
    } else {
        None
    };
    report.recycle();
    Ok(creation)
}

pub(super) fn complete_node<'a>(
    state: (
        &'a Handle<Task>,
        Rc<super::FileConnection>,
        Arc<()>,
        Rc<ScratchPool>,
        ScratchHold,
    ),
    response: ReceivedMessage,
) -> Result<OpenedNode<'a>, Error> {
    if response.words().first() == Some(&u64::MAX) {
        complete_directory(state, response).map(OpenedNode::Directory)
    } else {
        complete_open((state.0, state.1, state.3, state.4), response).map(OpenedNode::File)
    }
}

pub(super) fn complete_resolve(
    state: ResolveState,
    response: ReceivedMessage,
) -> Result<ResolveOutcome, Error> {
    state.hold.recycle();
    let mut response = match protocol::response_status(response) {
        Ok(response) => response,
        Err(error) => {
            if let Some(output) = state.output {
                output.recycle();
            }
            return Err(error);
        }
    };
    if response.handles().len() == 1 {
        if let Some(output) = state.output {
            output.recycle();
        }
        let Ok(words) = <[u64; 4]>::try_from(response.words()) else {
            return Err(Error::InvalidData);
        };
        let frames = response
            .take_handle(0)
            .ok_or(Error::InvalidData)?
            .downcast::<Memory>()
            .map_err(|_| Error::InvalidData)?;
        return decode_resolve_payload(&words, |len| {
            let mut bytes = alloc::vec![0u8; len];
            frames.read(0, &mut bytes)?;
            Ok(bytes)
        });
    }
    if !response.handles().is_empty() {
        if let Some(output) = state.output {
            output.recycle();
        }
        return Err(Error::InvalidData);
    }
    let Some(output) = state.output else {
        let Some(path) = state.canonical else {
            return Err(Error::InvalidData);
        };
        if response.words().is_empty() {
            return Ok(ResolveOutcome::Complete { path, info: None });
        }
        let words: &[u64; 8] = response
            .words()
            .try_into()
            .map_err(|_| Error::InvalidData)?;
        let info = Metadata::decode_inline(words).map_err(|_| Error::InvalidData)?;
        return Ok(ResolveOutcome::Complete {
            path,
            info: Some(info),
        });
    };
    let result = decode_resolve_payload(response.words(), |len| {
        if len > PAGE_SIZE {
            return Err(Error::InvalidData);
        }
        let mut bytes = alloc::vec![0u8; len];
        output.read(0, &mut bytes)?;
        Ok(bytes)
    });
    output.recycle();
    result
}

fn decode_resolve_payload(
    words: &[u64],
    read: impl FnOnce(usize) -> Result<Vec<u8>, Error>,
) -> Result<ResolveOutcome, Error> {
    let [kind, path_len, rem_len, links] = *words else {
        return Err(Error::InvalidData);
    };
    let path_len = usize::try_from(path_len).map_err(|_| Error::InvalidData)?;
    let rem_len = usize::try_from(rem_len).map_err(|_| Error::InvalidData)?;
    if path_len == 0 || path_len >= PAGE_SIZE || rem_len >= PAGE_SIZE {
        return Err(Error::InvalidData);
    }
    match kind {
        0 if rem_len == 0 && links == 0 => {
            let path = read(path_len)?;
            Ok(ResolveOutcome::Complete { path, info: None })
        }
        1 if rem_len == 0 && links == 0 => {
            let bytes = read(Metadata::SIZE + path_len)?;
            let meta: &[u8; Metadata::SIZE] = bytes[..Metadata::SIZE].try_into().unwrap();
            let info = Metadata::decode(meta).map_err(|_| Error::InvalidData)?;
            Ok(ResolveOutcome::Complete {
                path: bytes[Metadata::SIZE..].to_vec(),
                info: Some(info),
            })
        }
        2 | 3 if links <= 40 => {
            let bytes = read(path_len + rem_len)?;
            Ok(ResolveOutcome::Partial {
                path: bytes[..path_len].to_vec(),
                remaining: bytes[path_len..].to_vec(),
                directory: kind == 3,
                links: links as usize,
            })
        }
        _ => Err(Error::InvalidData),
    }
}
