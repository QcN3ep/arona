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
    Error, Metadata, OpenOptions, ResolveOptions, ResolveOutcome,
    protocol::{self, CHANNEL_RIGHTS, transfer},
};
use alloc::{rc::Rc, sync::Arc, vec::Vec};
use runtime::{
    Channel, FrameAllocation, Handle, Rights, Task,
    ipc::{Message, ReceivedMessage},
};

pub enum OpenedNode<'a> {
    File(File<'a>),
    Directory(Directory<'a>),
}

pub type PendingNode<'a> = Pending<
    OpenedNode<'a>,
    (
        &'a Handle<Task>,
        Handle<Channel>,
        Arc<()>,
        Rc<ScratchPool>,
        ScratchHold,
    ),
>;

/// Retained buffers and canonical fast-path state for an in-flight [`Client::start_resolve_at`] call.
pub struct ResolveState {
    canonical: Option<Vec<u8>>,
    hold: ScratchHold,
    output: Option<ScratchBuffer>,
}

pub type PendingResolve = Pending<ResolveOutcome, ResolveState>;

impl<'a> Client<'a> {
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
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            ResolveState {
                canonical,
                hold,
                output,
            },
            complete_resolve,
        ))
    }

    pub fn start_statistics_at(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
    ) -> Result<super::PendingStatistics, Error> {
        let (request, hold) = self.relative_path(protocol::STATFS, directory, 0, path, &[])?;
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
        options.validate()?;
        check_path(path)?;
        let anchor = self.anchor_id(directory)?;
        let (channel, server) = self.task.channel(
            CHANNEL_RIGHTS | Rights::TRANSFER | Rights::DUPLICATE,
            Rights::READ | Rights::WAIT | Rights::TRANSFER,
        )?;
        let [open_flags, permissions] = options.encode();
        let (mut request, hold) = if require_directory {
            let header = [
                protocol::OPEN_DIRECTORY | (u64::from(follow) << 8),
                anchor,
                path.len() as u64,
            ];
            encode_path_request(&self.scratch, self.task, protocol::RELATIVE, &header, path)?
        } else {
            let header = [
                protocol::OPEN | (u64::from(follow) << 8),
                anchor,
                (path.len() as u64) | (permissions << 32),
                open_flags,
            ];
            encode_path_request(&self.scratch, self.task, protocol::RELATIVE, &header, path)?
        };
        transfer(&mut request, server, Rights::READ | Rights::WAIT)?;
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            (
                self.task,
                channel,
                Arc::clone(&self.identity),
                Rc::clone(&self.scratch),
                hold,
            ),
            complete_node,
        ))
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

    pub fn start_mkdir_at(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        permissions: u16,
    ) -> Result<PendingOp, Error> {
        check_path(path)?;
        let anchor = self.anchor_id(directory)?;
        let header = [
            protocol::MKDIR,
            anchor,
            (path.len() as u64) | (u64::from(permissions) << 32),
        ];
        let (request, hold) =
            encode_path_request(&self.scratch, self.task, protocol::RELATIVE, &header, path)?;
        op_call(&self.channel, request, hold)
    }

    pub fn start_unlink_at(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        remove_directory: bool,
    ) -> Result<PendingOp, Error> {
        let (request, hold) = self.relative_path(
            protocol::UNLINK,
            directory,
            u64::from(remove_directory),
            path,
            &[],
        )?;
        op_call(&self.channel, request, hold)
    }

    pub fn start_rename_at(
        &self,
        source: (Option<&Directory<'_>>, &[u8]),
        target: (Option<&Directory<'_>>, &[u8]),
    ) -> Result<PendingOp, Error> {
        self.pair_at(protocol::RENAME, source, target, false)
    }

    pub fn start_hard_link_at(
        &self,
        source: (Option<&Directory<'_>>, &[u8]),
        target: (Option<&Directory<'_>>, &[u8]),
        follow: bool,
    ) -> Result<PendingOp, Error> {
        self.pair_at(protocol::HARD_LINK, source, target, follow)
    }

    fn pair_at(
        &self,
        method: u64,
        source: (Option<&Directory<'_>>, &[u8]),
        target: (Option<&Directory<'_>>, &[u8]),
        follow: bool,
    ) -> Result<PendingOp, Error> {
        check_path(source.1)?;
        check_path(target.1)?;
        let source_anchor = self.anchor_id(source.0)?;
        let target_anchor = self.anchor_id(target.0)?;
        let (first_buf, first_handle) = self.scratch.input(self.task, source.1)?;
        let (second_buf, second_handle) = self.scratch.input(self.task, target.1)?;
        let mut request = Message::new(
            protocol::RELATIVE,
            &[
                method | (u64::from(follow) << 8),
                source_anchor,
                source.1.len() as u64,
                target.1.len() as u64,
                target_anchor,
            ],
        )?;
        transfer(&mut request, first_handle, Rights::READ)?;
        transfer(&mut request, second_handle, Rights::READ)?;
        let mut hold = ScratchHold::default();
        hold.push(first_buf);
        hold.push(second_buf);
        op_call(&self.channel, request, hold)
    }

    pub fn start_symlink_at(
        &self,
        target: &[u8],
        directory: Option<&Directory<'_>>,
        path: &[u8],
    ) -> Result<PendingOp, Error> {
        check_path(target)?;
        check_path(path)?;
        let anchor = self.anchor_id(directory)?;
        let (target_buf, target_handle) = self.scratch.input(self.task, target)?;
        let (path_buf, path_handle) = self.scratch.input(self.task, path)?;
        let mut request = Message::new(
            protocol::RELATIVE,
            &[
                protocol::SYMLINK,
                anchor,
                target.len() as u64,
                path.len() as u64,
            ],
        )?;
        transfer(&mut request, target_handle, Rights::READ)?;
        transfer(&mut request, path_handle, Rights::READ)?;
        let mut hold = ScratchHold::default();
        hold.push(target_buf);
        hold.push(path_buf);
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

    fn anchor_id(&self, directory: Option<&Directory<'_>>) -> Result<u64, Error> {
        let Some(directory) = directory else {
            return Ok(0);
        };
        if !Arc::ptr_eq(&self.identity, &directory.owner) {
            return Err(Error::InvalidRequest);
        }
        Ok(directory.id)
    }

    fn relative_path(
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

impl Directory<'_> {
    pub fn start_path(&self) -> Result<PendingBytes, Error> {
        let (mut request, output) = output_request(
            &self.file.scratch,
            self.file.task,
            Message::new(protocol::DIRECTORY_PATH, &[])?,
            PAGE_SIZE,
        )?;
        Ok(Pending::new(
            self.file.channel.start_call(&mut request)?,
            (output, PAGE_SIZE - 1, ScratchHold::default()),
            complete_read_held,
        ))
    }
}

fn check_path(path: &[u8]) -> Result<(), Error> {
    if path.is_empty() || path.len() >= PAGE_SIZE || path.contains(&0) {
        return Err(Error::InvalidRequest);
    }
    Ok(())
}

fn complete_node<'a>(
    state: (
        &'a Handle<Task>,
        Handle<Channel>,
        Arc<()>,
        Rc<ScratchPool>,
        ScratchHold,
    ),
    response: ReceivedMessage,
) -> Result<OpenedNode<'a>, Error> {
    if response.words().len() == 2 {
        complete_directory(state, response).map(OpenedNode::Directory)
    } else {
        complete_open((state.0, state.1, state.3, state.4), response).map(OpenedNode::File)
    }
}

fn complete_resolve(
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
            .downcast::<FrameAllocation>()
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
