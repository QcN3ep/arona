// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use crate::{
    Client, Error,
    client::Pending,
    protocol::{self, CHANNEL_RIGHTS, call, response_result, transfer},
};
use runtime::{Channel, Handle, Memory, Rights, Task, ipc::Message};

/// Administrative control channel used by init for disk volumes and startup mounts.
pub struct Control<'a> {
    task: &'a Handle<Task>,
    channel: Handle<Channel>,
}

impl<'a> Control<'a> {
    pub fn start(
        task: &'a Handle<Task>,
        channel: Handle<Channel>,
        frames: Handle<Memory>,
        length: usize,
        deadline: u64,
    ) -> Result<Self, Error> {
        let mut request = Message::new(protocol::START, &[length as u64])?;
        transfer(&mut request, frames, Rights::READ)?;
        empty(call(&channel, &mut request, deadline)?)?;
        Ok(Self { task, channel })
    }

    pub fn connect(&self, deadline: u64) -> Result<Client<'a>, Error> {
        let mut request = Message::new(protocol::CONNECT, &[])?;
        let client = self.client_endpoint(&mut request)?;
        empty(call(&self.channel, &mut request, deadline)?)?;
        Ok(client)
    }

    fn client_endpoint(&self, request: &mut Message) -> Result<Client<'a>, Error> {
        let (channel, server) = self.task.channel(
            CHANNEL_RIGHTS | Rights::TRANSFER,
            Rights::READ | Rights::WAIT | Rights::TRANSFER,
        )?;
        transfer(request, server, Rights::READ | Rights::WAIT)?;
        Ok(Client::from_channel(self.task, channel))
    }

    pub fn mount(
        &self,
        path: &[u8],
        session: devmgr::block::Session,
        start: u64,
        length: u64,
        deadline: u64,
    ) -> Result<(), Error> {
        let mut request = Message::new(protocol::MOUNT, &[path.len() as u64, start, length])?;
        transfer(&mut request, self.path(path)?, Rights::READ)?;
        transfer(&mut request, session.into_channel(), CHANNEL_RIGHTS)?;
        empty(call(&self.channel, &mut request, deadline)?)
    }

    /// Mounts an in-memory filesystem; zero capacity selects the default.
    pub fn mount_tmpfs(&self, path: &[u8], capacity: usize, deadline: u64) -> Result<(), Error> {
        let mut request = Message::new(protocol::TMPFS, &[path.len() as u64, capacity as u64])?;
        transfer(&mut request, self.path(path)?, Rights::READ)?;
        empty(call(&self.channel, &mut request, deadline)?)
    }

    /// Mounts a huge page volume owned by the service, such as the startup
    /// `/dev/hugepages` mount.
    ///
    /// The mount-control channel cannot remove this volume; the administrative control
    /// channel and namespace shutdown still unmount it.
    pub fn mount_hugepages(&self, path: &[u8], deadline: u64) -> Result<(), Error> {
        self.mount_hugepages_with_capacity(path, 0, deadline)
    }

    pub fn mount_hugepages_with_capacity(
        &self,
        path: &[u8],
        capacity: usize,
        deadline: u64,
    ) -> Result<(), Error> {
        let mut request = Message::new(
            protocol::MOUNT_HUGEPAGES,
            &[path.len() as u64, capacity as u64],
        )?;
        transfer(&mut request, self.path(path)?, Rights::READ)?;
        empty(call(&self.channel, &mut request, deadline)?)
    }

    pub fn unmount(&self, path: &[u8], deadline: u64) -> Result<(), Error> {
        let mut request = Message::new(protocol::UNMOUNT, &[path.len() as u64])?;
        transfer(&mut request, self.path(path)?, Rights::READ)?;
        empty(call(&self.channel, &mut request, deadline)?)
    }

    /// Opens a dedicated mount-control channel for client-owned volumes.
    ///
    /// The service accepts tmpfs, huge page, and block mount creation and client
    /// unmounting on this channel. It cannot unmount service-owned startup or
    /// administrative disk mounts.
    pub fn mount_control(&self, deadline: u64) -> Result<MountControl<'a>, Error> {
        let mut request = Message::new(protocol::CONNECT_MOUNT, &[])?;
        let mounts = self.mount_endpoint(&mut request)?;
        empty(call(&self.channel, &mut request, deadline)?)?;
        Ok(mounts)
    }

    /// Delegates mount control over images held by the accompanying file connection.
    pub fn connect_with_mounts(
        &self,
        deadline: u64,
    ) -> Result<(Client<'a>, MountControl<'a>), Error> {
        let mut request = Message::new(protocol::CONNECT_MOUNT, &[])?;
        let mounts = self.mount_endpoint(&mut request)?;
        let files = self.client_endpoint(&mut request)?;
        empty(call(&self.channel, &mut request, deadline)?)?;
        Ok((files, mounts))
    }

    fn mount_endpoint(&self, request: &mut Message) -> Result<MountControl<'a>, Error> {
        let (channel, server) = self.task.channel(
            CHANNEL_RIGHTS | Rights::DUPLICATE | Rights::TRANSFER,
            Rights::READ_WRITE | Rights::WAIT | Rights::TRANSFER,
        )?;
        transfer(request, server, Rights::READ_WRITE | Rights::WAIT)?;
        Ok(MountControl {
            task: self.task,
            channel,
        })
    }

    fn path(&self, path: &[u8]) -> Result<Handle<Memory>, Error> {
        path_frames(self.task, path)
    }
}

/// Filesystem format expected when mounting a block device via [`MountControl`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockFsType {
    Ext2,
    Ext3,
    Ext4,
    Fat32,
}

/// A mount point and the source name published in volume information.
pub struct MountTarget<'a> {
    pub path: &'a [u8],
    pub source: &'a [u8],
    pub no_symlink_follow: bool,
}

impl<'a> From<&'a [u8]> for MountTarget<'a> {
    fn from(path: &'a [u8]) -> Self {
        Self {
            path,
            source: b"",
            no_symlink_follow: false,
        }
    }
}

impl MountTarget<'_> {
    fn encode(&self, task: &Handle<Task>) -> Result<(u64, Handle<Memory>), Error> {
        crate::path::components(self.path)?;
        if self.source.len() >= 4096 || self.source.contains(&0) {
            return Err(Error::InvalidRequest);
        }
        let pages = (self.path.len() + self.source.len()).div_ceil(4096).max(1);
        let mut frames = task.allocate(pages as u64, Rights::READ_WRITE | Rights::TRANSFER)?;
        frames.write(0, self.path)?;
        if !self.source.is_empty() {
            frames.write(self.path.len(), self.source)?;
        }
        // Mount requests carry both strings in the same frame allocation.
        let lengths = self.path.len() as u64
            | (self.source.len() as u64) << 32
            | (u64::from(self.no_symlink_follow) * protocol::MOUNT_NO_SYMLINK_FOLLOW);
        Ok((lengths, frames))
    }
}

/// Mount and unmount requests for client-owned volumes issued by a client such as the
/// Linux compatibility layer.
///
/// The service creates the dedicated channel for [`Control::mount_control`] and
/// derives mount ownership from that channel, so a client cannot forge a
/// service-owned mount. Only mounts created through this handle can be unmounted
/// through it.
pub struct MountControl<'a> {
    task: &'a Handle<Task>,
    channel: Handle<Channel>,
}

/// A prepared tmpfs root and the capability that owns it until attachment.
pub struct DetachedMount<'a> {
    task: &'a Handle<Task>,
    channel: Handle<Channel>,
    pub root: crate::Metadata,
}

pub type PendingDetachedMount<'a> = Pending<DetachedMount<'a>, (&'a Handle<Task>, Handle<Channel>)>;

pub type PendingDetachedStatistics = Pending<crate::Statistics, Handle<Memory>>;

/// Filesystem parameters for a detached tmpfs.
pub struct TmpfsOptions<'a> {
    pub source: &'a [u8],
    pub capacity: usize,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
}

impl DetachedMount<'_> {
    pub fn start_statistics(
        &self,
        read_only: bool,
        no_symlink_follow: bool,
    ) -> Result<PendingDetachedStatistics, Error> {
        let flags = u64::from(read_only) | (u64::from(no_symlink_follow) << 1);
        let mut request = Message::new(protocol::STATFS, &[flags])?;
        let output = self
            .task
            .allocate(1, Rights::READ_WRITE | Rights::DUPLICATE | Rights::TRANSFER)?;
        transfer(
            &mut request,
            output.try_clone(Rights::WRITE | Rights::TRANSFER)?,
            Rights::WRITE,
        )?;
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            output,
            |output, response| {
                empty(response_result(response)?)?;
                let mut bytes = [0; crate::Statistics::SIZE];
                output.read(0, &mut bytes)?;
                crate::Statistics::decode(&bytes)
            },
        ))
    }

    pub fn start_attach(
        &self,
        path: &[u8],
        target: (u64, u64),
        read_only: bool,
        no_symlink_follow: bool,
    ) -> Result<Pending<()>, Error> {
        let flags = u64::from(read_only) | (u64::from(no_symlink_follow) << 1);
        let mut request = Message::new(
            protocol::ATTACH_TMPFS,
            &[path.len() as u64, target.0, target.1, flags],
        )?;
        transfer(&mut request, path_frames(self.task, path)?, Rights::READ)?;
        empty_call(&self.channel, request)
    }
}

impl<'a> MountControl<'a> {
    pub fn from_channel(task: &'a Handle<Task>, channel: Handle<Channel>) -> Result<Self, Error> {
        if !channel
            .info()?
            .rights
            .contains(Rights::READ_WRITE | Rights::WAIT | Rights::DUPLICATE)
        {
            return Err(Error::InvalidRequest);
        }
        Ok(Self { task, channel })
    }

    pub fn mount_block(
        &self,
        path: &[u8],
        device: devmgr::block::Session,
        start: u64,
        length: u64,
        fs_type: Option<BlockFsType>,
        deadline: u64,
    ) -> Result<(), Error> {
        let mut request = block_mount_request(
            self.task,
            path.into(),
            device,
            start,
            length,
            fs_type,
            false,
        )?;
        empty(call(&self.channel, &mut request, deadline)?)
    }

    pub fn start_mount_block(
        &self,
        path: &[u8],
        device: devmgr::block::Session,
        start: u64,
        length: u64,
        fs_type: Option<BlockFsType>,
    ) -> Result<Pending<()>, Error> {
        self.start_mount_block_with_access(path, device, start, length, fs_type, false)
    }

    pub fn start_mount_block_with_access(
        &self,
        path: &[u8],
        device: devmgr::block::Session,
        start: u64,
        length: u64,
        fs_type: Option<BlockFsType>,
        read_only: bool,
    ) -> Result<Pending<()>, Error> {
        self.start_mount_block_at(path.into(), device, start, length, fs_type, read_only)
    }

    pub fn start_mount_block_at(
        &self,
        target: MountTarget<'_>,
        device: devmgr::block::Session,
        start: u64,
        length: u64,
        fs_type: Option<BlockFsType>,
        read_only: bool,
    ) -> Result<Pending<()>, Error> {
        let request =
            block_mount_request(self.task, target, device, start, length, fs_type, read_only)?;
        empty_call(&self.channel, request)
    }

    /// Mounts a bounded byte range of a regular file from the paired connection.
    /// The returned channel observes peer closure when the service releases the image.
    pub fn start_mount_image(
        &self,
        files: &Client<'_>,
        file: &crate::File<'_>,
        target: &[u8],
        range: core::ops::Range<u64>,
        kind: BlockFsType,
        read_only: bool,
    ) -> Result<(Pending<()>, Handle<Channel>), Error> {
        self.start_mount_image_at(files, file, target.into(), range, kind, read_only)
    }

    pub fn start_mount_image_at(
        &self,
        files: &Client<'_>,
        file: &crate::File<'_>,
        target: MountTarget<'_>,
        range: core::ops::Range<u64>,
        kind: BlockFsType,
        read_only: bool,
    ) -> Result<(Pending<()>, Handle<Channel>), Error> {
        self.start_accounted_image_at(files, (file, None), target, range, kind, read_only)
    }

    /// Prepares a filesystem backed by the paired file session.
    pub fn start_prepare_image(
        &self,
        files: &Client<'_>,
        backing: (&crate::File<'_>, Option<&crate::disk_stats::DiskStats>),
        source: &[u8],
        range: core::ops::Range<u64>,
        kind: BlockFsType,
        read_only: bool,
    ) -> Result<(PendingDetachedMount<'a>, Handle<Channel>), Error> {
        let (channel, server) = self.task.channel(
            CHANNEL_RIGHTS,
            Rights::READ | Rights::WAIT | Rights::TRANSFER,
        )?;
        let target = MountTarget {
            path: b"/",
            source,
            no_symlink_follow: false,
        };
        let (mut request, lifetime) = self.image_request(
            files,
            backing,
            target,
            range,
            (kind, read_only),
            Some(server),
        )?;
        Ok((
            Pending::new(
                self.channel.start_call(&mut request)?,
                (self.task, channel),
                |(task, channel), response| {
                    let root = crate::client::response::complete_metadata(response)?;
                    Ok(DetachedMount {
                        task,
                        channel,
                        root,
                    })
                },
            ),
            lifetime,
        ))
    }

    pub fn start_accounted_image_at(
        &self,
        files: &Client<'_>,
        (file, stats): (&crate::File<'_>, Option<&crate::disk_stats::DiskStats>),
        target: MountTarget<'_>,
        range: core::ops::Range<u64>,
        kind: BlockFsType,
        read_only: bool,
    ) -> Result<(Pending<()>, Handle<Channel>), Error> {
        let (request, lifetime) =
            self.image_request(files, (file, stats), target, range, (kind, read_only), None)?;
        Ok((empty_call(&self.channel, request)?, lifetime))
    }

    fn image_request(
        &self,
        files: &Client<'_>,
        (file, stats): (&crate::File<'_>, Option<&crate::disk_stats::DiskStats>),
        target: MountTarget<'_>,
        range: core::ops::Range<u64>,
        (kind, read_only): (BlockFsType, bool),
        detached: Option<Handle<Channel>>,
    ) -> Result<(Message, Handle<Channel>), Error> {
        let id = file.channel().same_channel_id(files)?;
        let (device, inode) = file.inode_identity().ok_or(Error::InvalidRequest)?;
        let format = protocol::block_mount_options(Some(kind), read_only);
        let (lengths, frames) = target.encode(self.task)?;
        let mut request = Message::new(
            if detached.is_some() {
                protocol::PREPARE_IMAGE
            } else {
                protocol::MOUNT_IMAGE
            },
            &[lengths, id, device, inode, range.start, range.end, format],
        )?;
        transfer(&mut request, frames, Rights::READ)?;
        let (lifetime, retained) = self
            .task
            .channel(Rights::WAIT, Rights::WAIT | Rights::TRANSFER)?;
        transfer(&mut request, retained, Rights::WAIT)?;
        if let Some(server) = detached {
            transfer(&mut request, server, Rights::READ | Rights::WAIT)?;
        }
        if let Some(stats) = stats {
            transfer(
                &mut request,
                stats.grant()?,
                Rights::READ_WRITE | Rights::MAP,
            )?;
        }
        Ok((request, lifetime))
    }

    /// Creates the filesystem without publishing it in the mount namespace.
    pub fn start_prepare_tmpfs(
        &self,
        options: TmpfsOptions<'_>,
    ) -> Result<PendingDetachedMount<'a>, Error> {
        if options.source.is_empty() || options.source.len() >= 4096 || options.source.contains(&0)
        {
            return Err(Error::InvalidRequest);
        }
        let mut request = Message::new(
            protocol::PREPARE_TMPFS,
            &[
                options.capacity as u64,
                u64::from(options.mode),
                u64::from(options.uid) | (u64::from(options.gid) << 32),
                options.source.len() as u64,
            ],
        )?;
        let mut source = self
            .task
            .allocate(1, Rights::READ_WRITE | Rights::TRANSFER)?;
        source.write(0, options.source)?;
        transfer(&mut request, source, Rights::READ)?;
        let (channel, server) = self.task.channel(
            CHANNEL_RIGHTS,
            Rights::READ | Rights::WAIT | Rights::TRANSFER,
        )?;
        transfer(&mut request, server, Rights::READ | Rights::WAIT)?;
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            (self.task, channel),
            |(task, channel), response| {
                let root = crate::client::response::complete_metadata(response)?;
                Ok(DetachedMount {
                    task,
                    channel,
                    root,
                })
            },
        ))
    }

    pub fn start_mount_tmpfs(&self, path: &[u8]) -> Result<Pending<()>, Error> {
        self.start_mount_tmpfs_with_capacity(path, 0)
    }

    pub fn start_mount_tmpfs_with_capacity(
        &self,
        path: &[u8],
        capacity: usize,
    ) -> Result<Pending<()>, Error> {
        self.start_mount_tmpfs_with_access(path, capacity, false)
    }

    pub fn start_mount_tmpfs_with_access(
        &self,
        path: &[u8],
        capacity: usize,
        read_only: bool,
    ) -> Result<Pending<()>, Error> {
        self.start_mount_tmpfs_at(path.into(), capacity, read_only)
    }

    pub fn start_mount_tmpfs_at(
        &self,
        target: MountTarget<'_>,
        capacity: usize,
        read_only: bool,
    ) -> Result<Pending<()>, Error> {
        let operation = if read_only {
            protocol::MOUNT_TMPFS_READ_ONLY
        } else {
            protocol::MOUNT_TMPFS
        };
        let (lengths, frames) = target.encode(self.task)?;
        let mut request = Message::new(operation, &[lengths, capacity as u64])?;
        transfer(&mut request, frames, Rights::READ)?;
        empty_call(&self.channel, request)
    }

    /// Validates or reconfigures a mount by its retained root inode.
    pub fn start_reconfigure_mount(
        &self,
        (device, inode): (u64, u64),
        capacity: Option<usize>,
        read_only: Option<bool>,
    ) -> Result<Pending<()>, Error> {
        let flags = u64::from(capacity.is_some())
            | match read_only {
                None => 0,
                Some(false) => 2,
                Some(true) => 4,
            };
        empty_call(
            &self.channel,
            Message::new(
                protocol::RECONFIGURE_MOUNT,
                &[device, inode, capacity.unwrap_or(0) as u64, flags],
            )?,
        )
    }

    pub fn start_remount_memory(&self, path: &[u8], read_only: bool) -> Result<Pending<()>, Error> {
        self.start_remount(path, read_only, false)
    }

    pub fn start_remount(
        &self,
        path: &[u8],
        read_only: bool,
        no_symlink_follow: bool,
    ) -> Result<Pending<()>, Error> {
        let flags = u64::from(read_only) | (u64::from(no_symlink_follow) << 1);
        let mut request = Message::new(protocol::REMOUNT_MEMORY, &[path.len() as u64, flags])?;
        transfer(&mut request, path_frames(self.task, path)?, Rights::READ)?;
        empty_call(&self.channel, request)
    }

    pub fn start_mount_hugepages(&self, path: &[u8]) -> Result<Pending<()>, Error> {
        self.start_mount_hugepages_with_capacity(path, 0)
    }

    pub fn start_mount_hugepages_with_capacity(
        &self,
        path: &[u8],
        capacity: usize,
    ) -> Result<Pending<()>, Error> {
        self.start_mount_hugepages_at(path.into(), capacity)
    }

    pub fn start_mount_hugepages_at(
        &self,
        target: MountTarget<'_>,
        capacity: usize,
    ) -> Result<Pending<()>, Error> {
        let (lengths, frames) = target.encode(self.task)?;
        let mut request = Message::new(protocol::MOUNT_HUGEPAGES, &[lengths, capacity as u64])?;
        transfer(&mut request, frames, Rights::READ)?;
        empty_call(&self.channel, request)
    }

    pub fn unmount(&self, path: &[u8], deadline: u64) -> Result<(), Error> {
        let mut request = Message::new(protocol::UNMOUNT_MEMORY, &[path.len() as u64])?;
        transfer(&mut request, path_frames(self.task, path)?, Rights::READ)?;
        empty(call(&self.channel, &mut request, deadline)?)
    }

    pub fn start_unmount_memory(&self, path: &[u8]) -> Result<Pending<()>, Error> {
        self.start_unmount(path, false)
    }

    pub fn start_expire_mount(&self, path: &[u8]) -> Result<Pending<()>, Error> {
        self.start_unmount(path, true)
    }

    /// Unmounts a filesystem and returns the device identity removed by the service.
    pub fn start_observed_unmount(&self, path: &[u8], expire: bool) -> Result<Pending<u64>, Error> {
        let method = if expire {
            protocol::EXPIRE_MOUNT
        } else {
            protocol::UNMOUNT_MEMORY
        };
        let mut request = Message::new(method, &[path.len() as u64, u64::MAX])?;
        transfer(&mut request, path_frames(self.task, path)?, Rights::READ)?;
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            (),
            |(), response| match response_result(response)?.words() {
                &[device] => Ok(device),
                _ => Err(Error::InvalidData),
            },
        ))
    }

    fn start_unmount(&self, path: &[u8], expire: bool) -> Result<Pending<()>, Error> {
        let method = if expire {
            protocol::EXPIRE_MOUNT
        } else {
            protocol::UNMOUNT_MEMORY
        };
        let mut request = Message::new(method, &[path.len() as u64])?;
        transfer(&mut request, path_frames(self.task, path)?, Rights::READ)?;
        empty_call(&self.channel, request)
    }

    /// Duplicates the mount-control channel so a pending request can own it.
    pub fn try_clone(&self) -> Result<Self, Error> {
        Ok(Self {
            task: self.task,
            channel: self
                .channel
                .try_clone(Rights::READ_WRITE | Rights::WAIT | Rights::DUPLICATE)?,
        })
    }

    pub fn into_channel(self) -> Handle<Channel> {
        self.channel
    }
}

fn block_mount_request(
    task: &Handle<Task>,
    target: MountTarget<'_>,
    device: devmgr::block::Session,
    start: u64,
    length: u64,
    fs_type: Option<BlockFsType>,
    read_only: bool,
) -> Result<Message, Error> {
    let (lengths, frames) = target.encode(task)?;
    let mut request = Message::new(
        protocol::MOUNT_BLOCK,
        &[
            lengths,
            start,
            length,
            protocol::block_mount_options(fs_type, read_only),
        ],
    )?;
    transfer(&mut request, frames, Rights::READ)?;
    transfer(&mut request, device.into_channel(), CHANNEL_RIGHTS)?;
    Ok(request)
}

fn path_frames(task: &Handle<Task>, path: &[u8]) -> Result<Handle<Memory>, Error> {
    crate::path::components(path)?;
    let mut frames = task.allocate(1, Rights::READ_WRITE | Rights::TRANSFER)?;
    frames.write(0, path)?;
    Ok(frames)
}

fn empty(response: runtime::ipc::ReceivedMessage) -> Result<(), Error> {
    if response.words().is_empty() {
        Ok(())
    } else {
        Err(Error::InvalidData)
    }
}

fn empty_call(channel: &Handle<Channel>, mut request: Message) -> Result<Pending<()>, Error> {
    Ok(Pending::new(
        channel.start_call(&mut request)?,
        (),
        |(), response| empty(response_result(response)?),
    ))
}
