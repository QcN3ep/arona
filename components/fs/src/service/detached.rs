// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Detached filesystem volumes owned by mount-control channels.

use super::{
    Channel, Error, Handle, KernelError, Message, PEER_CLOSED, READABLE, ReceivedMessage, Rights,
    ServiceState, TAG_MOUNT, WaitMode, decode_path, metadata_response, protocol, take_channel,
};
use crate::{
    backend::File,
    namespace::{MountSource, Mounted, Namespace},
    tmpfs::Tmpfs,
};
use alloc::{boxed::Box, vec::Vec};
use runtime::Task;

pub(super) struct Detached {
    channel: Handle<Channel>,
    owner: u64,
    volume: Option<Mounted>,
    source: MountSource,
    root: Option<Box<dyn File>>,
    block_type: Option<crate::BlockFsType>,
    attached: bool,
}

pub(super) fn prepare(
    task: &'static Handle<Task>,
    state: &mut ServiceState,
    owner: u64,
    mut request: ReceivedMessage,
) -> Result<Message, Error> {
    let [capacity, mode @ 0..=0o7777, identity, length @ 1..=4095] = *request.words() else {
        return Err(Error::InvalidRequest);
    };
    let source = decode_path(&mut request, length, &[], 1)?;
    if source.contains(&0) {
        return Err(Error::InvalidRequest);
    }
    let channel = take_channel(&mut request, Rights::READ | Rights::WAIT)?;
    let volume = if capacity == 0 {
        Tmpfs::new()?
    } else {
        Tmpfs::with_capacity(usize::try_from(capacity).map_err(|_| Error::InvalidRequest)?)?
    };
    let root = volume.open_directory(b"/")?;
    root.set_attributes(crate::Attributes {
        permissions: mode as u32,
        uid: identity as u32,
        gid: (identity >> 32) as u32,
        ..root.metadata()?.attributes()
    })?;
    drop(root);
    register(
        task,
        state,
        owner,
        channel,
        Box::new(volume),
        MountSource {
            name: source,
            no_symlink_follow: false,
        },
        None,
    )
}

pub(super) fn register(
    task: &'static Handle<Task>,
    state: &mut ServiceState,
    owner: u64,
    channel: Handle<Channel>,
    volume: Mounted,
    source: MountSource,
    block_type: Option<crate::BlockFsType>,
) -> Result<Message, Error> {
    let mut mount = Detached {
        channel,
        owner,
        volume: Some(volume),
        source,
        root: None,
        block_type,
        attached: false,
    };
    mount.root = Some(mount.volume.as_ref().unwrap().open_directory(b"/")?);
    let response = metadata_response(task, mount.root.as_ref().unwrap().metadata()?)?;
    let key = state.alloc_key(TAG_MOUNT)?;
    state
        .port
        .bind(&mount.channel, key, READABLE | PEER_CLOSED, false)?;
    state.detached.insert(key, mount);
    Ok(response)
}

pub(super) fn release_owner(state: &mut ServiceState, owner: u64) {
    let keys: Vec<_> = state
        .detached
        .iter()
        .filter_map(|(&key, mount)| (mount.owner == owner).then_some(key))
        .collect();
    for key in keys {
        let _ = state.port.unbind(key);
        state.detached.remove(&key);
    }
}

pub(super) fn reclaim_closed(state: &mut ServiceState) {
    let keys: Vec<_> = state
        .detached
        .iter()
        .filter_map(|(&key, mount)| {
            let item = super::WaitItem::new(&mount.channel, READABLE | PEER_CLOSED);
            super::ipc::wait_many(&[item], WaitMode::Poll)
                .is_ok_and(|ready| ready.ready == PEER_CLOSED)
                .then_some(key)
        })
        .collect();
    for key in keys {
        let _ = state.port.unbind(key);
        state.detached.remove(&key);
    }
}

pub(super) fn drain(
    namespace: &Namespace,
    state: &mut ServiceState,
    key: u64,
) -> Result<(), Error> {
    loop {
        let Some(mount) = state.detached.get_mut(&key) else {
            return Ok(());
        };
        match mount.channel.receive(WaitMode::Poll) {
            Ok(mut request) => {
                if let Some(reply) = request.take_reply() {
                    let response = mount.request(namespace, request);
                    protocol::respond(reply, namespace.observe_error(response))?;
                }
            }
            Err(runtime::Error::Kernel(KernelError::WouldBlock)) => return Ok(()),
            Err(runtime::Error::Kernel(KernelError::EndOfStream)) => {
                let _ = state.port.unbind(key);
                state.detached.remove(&key);
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        }
    }
}

impl Detached {
    fn request(
        &mut self,
        namespace: &Namespace,
        mut request: ReceivedMessage,
    ) -> Result<Message, Error> {
        if request.tag == protocol::STATFS {
            let [flags @ 0..=3] = *request.words() else {
                return Err(Error::InvalidRequest);
            };
            if request.handles().len() != 1 {
                return Err(Error::InvalidRequest);
            }
            let mut output = super::take_frames(&mut request, Rights::WRITE)?;
            let mut stats = self.root.as_ref().unwrap().statistics()?;
            if self.attached {
                namespace.apply_mount_statistics(&mut stats);
            } else {
                stats.flags |= flags & 1;
                if flags & 2 != 0 {
                    stats.flags |= crate::Statistics::NO_SYMLINK_FOLLOW;
                }
            }
            output.write(0, &stats.encode())?;
            return Ok(Message::new(protocol::SUCCESS, &[])?);
        }
        self.attach(namespace, request)
    }

    fn attach(
        &mut self,
        namespace: &Namespace,
        mut request: ReceivedMessage,
    ) -> Result<Message, Error> {
        let (protocol::ATTACH_TMPFS, &[length, device, inode, flags @ 0..=3]) =
            (request.tag, request.words())
        else {
            return Err(Error::InvalidRequest);
        };
        let path = decode_path(&mut request, length, &[], 0)?;
        self.source.no_symlink_follow = flags & 2 != 0;
        namespace.attach_detached(
            &path,
            (device, inode),
            self.owner,
            &mut self.volume,
            &mut self.source,
            (self.block_type, flags & 1 != 0),
        )?;
        self.attached = true;
        Ok(Message::new(protocol::SUCCESS, &[])?)
    }
}

impl Drop for Detached {
    fn drop(&mut self) {
        self.root.take();
        if let Some(volume) = &self.volume {
            let _ = volume.unmount();
        }
    }
}
