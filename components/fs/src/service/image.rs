// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! File-backed disk mounts retain the authorized open inode and its access lease.

use super::{
    Disk, Error, File, MountOwner, Namespace, Node, ServiceState, decode_mount_target, protocol,
};
use crate::{
    ReadAt,
    disk_stats::{DiskOperation, DiskStats},
};
use alloc::{
    boxed::Box,
    rc::{Rc, Weak},
};
use core::ops::Range;
use runtime::{
    Channel, Handle, Rights, Task,
    ipc::{Message, ReceivedMessage},
};

pub(super) struct Claim {
    inode: (u64, u64),
    range: Range<u64>,
    disk: Weak<Disk>,
}

struct Backing {
    node: Rc<Node>,
    _lifetime: Handle<Channel>,
    stats: Option<DiskStats>,
}

impl Backing {
    fn file(&self) -> &File {
        match self.node.as_ref() {
            Node::File(file, _) => file,
            _ => unreachable!(),
        }
    }
}

impl crate::block::Image for Backing {
    fn read(&self, offset: usize, output: &mut [u8]) -> Result<(), Error> {
        let mut request = self
            .stats
            .as_ref()
            .map(|stats| stats.start(DiskOperation::Read));
        let result = self.file().read_exact_at(offset, output);
        if let Some(request) = &mut request
            && result.is_ok()
        {
            request.transferred(output.len());
        }
        result
    }

    fn write(&self, offset: usize, input: &[u8]) -> Result<(), Error> {
        let mut request = self
            .stats
            .as_ref()
            .map(|stats| stats.start(DiskOperation::Write));
        let bytes = self.file().write_at(offset, input)?;
        if let Some(request) = &mut request {
            request.transferred(bytes);
        }
        if bytes == input.len() {
            Ok(())
        } else {
            Err(Error::Io)
        }
    }

    fn writeback_range(&self, offset: usize, end: usize) -> Result<(), Error> {
        self.file().writeback_range(offset, end)
    }

    fn flush(&self) -> Result<(), Error> {
        let _request = self
            .stats
            .as_ref()
            .map(|stats| stats.start(DiskOperation::Flush));
        self.file().fsync()
    }
}

pub(super) fn mount(
    task: &'static Handle<Task>,
    namespace: &Namespace,
    state: &mut ServiceState,
    owner: u64,
    client: u64,
    mut request: ReceivedMessage,
) -> Result<Message, Error> {
    let [path_len, id, device, inode, start, end, format] = *request.words() else {
        return Err(Error::InvalidRequest);
    };
    let detached = request.tag == protocol::PREPARE_IMAGE;
    let channels = 1 + usize::from(detached);
    let has_stats = request.handles().len() == 2 + channels;
    let (path, source) = decode_mount_target(
        &mut request,
        path_len,
        &[],
        channels + usize::from(has_stats),
    )?;
    let lifetime = super::take_channel(&mut request, Rights::WAIT)?;
    let channel = if detached {
        Some(super::take_channel(
            &mut request,
            Rights::READ | Rights::WAIT,
        )?)
    } else {
        None
    };
    let (kind, read_only) = protocol::decode_block_mount_options(format)?;
    let kind = kind.ok_or(Error::InvalidRequest)?;
    let node = state
        .sessions
        .get(&(client, id))
        .ok_or(Error::InvalidRequest)?;
    let Node::File(file, access) = node.as_ref() else {
        return Err(Error::InvalidRequest);
    };
    if access.inode != (device, inode) {
        return Err(Error::InvalidRequest);
    }
    if !read_only {
        if !access.writable {
            return Err(Error::ReadOnly);
        }
        file.check_writable()?;
    }
    let size = end.checked_sub(start).ok_or(Error::InvalidRequest)?;
    if !size.is_multiple_of(512) || end > file.metadata()?.size {
        return Err(Error::InvalidRequest);
    }
    state.images.retain(|claim| claim.disk.strong_count() != 0);
    if state.images.iter().any(|claim| {
        claim.inode == access.inode && start < claim.range.end && claim.range.start < end
    }) {
        return Err(Error::Busy);
    }
    let stats = if has_stats {
        let frames = super::take_frames(&mut request, Rights::READ_WRITE | Rights::MAP)?;
        Some(DiskStats::from_frames(frames)?)
    } else {
        None
    };
    let disk = Rc::new(Disk::from_image(
        Box::new(Backing {
            node: Rc::clone(node),
            _lifetime: lifetime,
            stats,
        }),
        start,
        size,
        read_only,
    ));
    let identity = access.inode;
    let response = if let Some(channel) = channel {
        let (volume, kind) = Namespace::prepare_block(Rc::clone(&disk), 0..size, Some(kind))?;
        super::detached::register(task, state, owner, channel, volume, source, Some(kind))?
    } else {
        namespace.mount_block(
            &path,
            Rc::clone(&disk),
            0..size,
            MountOwner::User(owner),
            Some(kind),
            source,
        )?;
        Message::new(protocol::SUCCESS, &[])?
    };
    state.images.push(Claim {
        inode: identity,
        range: start..end,
        disk: Rc::downgrade(&disk),
    });
    Ok(response)
}
