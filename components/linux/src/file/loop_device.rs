// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux loop block devices backed by retained regular-file descriptions.

use alloc::{collections::BTreeMap, format, rc::Rc, vec::Vec};
use core::{
    cell::{Cell, Ref, RefCell, RefMut},
    fmt::Write,
    sync::atomic::{AtomicU64, Ordering},
};
use fs::disk_stats::{DiskOperation, DiskStats};
use runtime::{
    Channel, Handle,
    ipc::{PEER_CLOSED, WaitItem, WaitMode, wait_many},
};

use crate::{
    file::OpenFileDescription,
    process::Process,
    syscall::{
        abi::{
            EBADF, EBUSY, EEXIST, EFAULT, EINVAL, EIO, ENODEV, ENOSPC, ENOTTY, ENXIO, EOPNOTSUPP,
            EOVERFLOW, EPERM, EROFS, Errno,
        },
        file::filesystem_error,
    },
};

// REFERENCE: https://github.com/torvalds/linux/blob/v6.12/include/uapi/linux/loop.h
const SET_FD: usize = 0x4c00;
const CLR_FD: usize = 0x4c01;
const SET_STATUS: usize = 0x4c02;
const GET_STATUS: usize = 0x4c03;
const SET_STATUS64: usize = 0x4c04;
const GET_STATUS64: usize = 0x4c05;
const CHANGE_FD: usize = 0x4c06;
const SET_CAPACITY: usize = 0x4c07;
const SET_BLOCK_SIZE: usize = 0x4c09;
const CONFIGURE: usize = 0x4c0a;
const CTL_ADD: usize = 0x4c80;
const CTL_REMOVE: usize = 0x4c81;
const CTL_GET_FREE: usize = 0x4c82;
const READ_ONLY: u32 = 1;
const AUTOCLEAR: u32 = 4;
const STATUS64_LEN: usize = 232;
const STATUS_LEN: usize = 160;
const CONFIG_LEN: usize = 304;
const MIN_BLOCK: u64 = 512;
const DEFAULT_COUNT: u32 = 8;
const MAX_MINOR: u32 = (1 << 20) - 1;
pub(crate) const MAJOR: u32 = 7;
pub(crate) const CONTROL_RDEV: u64 = (10 << 8) | 237;
pub(crate) const CONTROL_INODE: u64 = 0x9000_0000;
static NEXT_SYSFS_INODE: AtomicU64 = AtomicU64::new(0x7379_1000);

#[derive(Clone, Copy)]
pub(crate) enum Attribute {
    Size = 2,
    ReadOnly,
    Autoclear,
    BackingFile,
    Offset,
    SizeLimit,
}

pub(crate) struct Devices<'a>(RefCell<BTreeMap<u32, Rc<Device<'a>>>>);

pub(super) struct Device<'a> {
    minor: u32,
    sysfs_inode: u64,
    stats: RefCell<Option<Rc<DiskStats>>>,
    opens: Cell<usize>,
    exclusive: Cell<bool>,
    mounts: Cell<usize>,
    mount_tokens: RefCell<Vec<Handle<Channel>>>,
    backing: RefCell<Option<Backing<'a>>>,
}

pub(super) struct Open<'a>(Rc<Device<'a>>, bool);

/// Pins the loop association and geometry while the filesystem uses its backing file.
pub(crate) struct LoopMount<'a> {
    device: Open<'a>,
    description: Rc<OpenFileDescription<'a>>,
    offset: u64,
    capacity: u64,
    read_only: bool,
}

struct Backing<'a> {
    description: Rc<OpenFileDescription<'a>>,
    identity: fs::Metadata,
    status: Status,
    block_size: u64,
    capacity: u64,
}

struct Status {
    offset: u64,
    limit: u64,
    flags: u32,
    name: [u8; 64],
}

impl Default for Devices<'_> {
    fn default() -> Self {
        Self(RefCell::new(
            (0..DEFAULT_COUNT)
                .map(|minor| (minor, Rc::new(Device::new(minor))))
                .collect(),
        ))
    }
}

impl<'a> Devices<'a> {
    pub(super) fn open(&self, minor: u32, exclusive: bool) -> Result<Open<'a>, Errno> {
        let devices = self.0.borrow();
        let device = devices.get(&minor).ok_or(ENXIO)?;
        device.reap_mounts();
        if exclusive && (device.exclusive.get() || device.mounted()) {
            return Err(EBUSY);
        }
        device
            .opens
            .set(device.opens.get().checked_add(1).ok_or(EBUSY)?);
        if exclusive {
            device.exclusive.set(true);
        }
        Ok(Open(Rc::clone(device), exclusive))
    }

    pub fn mount(&self, minor: u32) -> Result<LoopMount<'a>, Errno> {
        let device = self.open(minor, false)?;
        if device.0.exclusive.get() {
            return Err(EBUSY);
        }
        let (description, offset, capacity, read_only) = {
            let current = device.0.backing.borrow();
            let backing = current.as_ref().ok_or(ENXIO)?;
            (
                Rc::clone(&backing.description),
                backing.status.offset,
                backing.capacity,
                backing.status.flags & READ_ONLY != 0,
            )
        };
        device
            .0
            .mounts
            .set(device.0.mounts.get().checked_add(1).ok_or(EBUSY)?);
        Ok(LoopMount {
            device,
            description,
            offset,
            capacity,
            read_only,
        })
    }

    pub fn names(&self) -> impl Iterator<Item = Vec<u8>> {
        self.0
            .borrow()
            .keys()
            .map(|minor| format!("loop{minor}").into_bytes())
            .collect::<Vec<_>>()
            .into_iter()
    }

    pub fn sysfs_inode(&self, minor: u32) -> Option<u64> {
        self.0.borrow().get(&minor).map(|device| device.sysfs_inode)
    }

    pub fn statistics(&self, minor: u32) -> Result<Rc<DiskStats>, Errno> {
        self.0.borrow().get(&minor).ok_or(ENODEV)?.statistics()
    }

    pub fn attributes_inode(&self, minor: u32) -> Option<u64> {
        let devices = self.0.borrow();
        let device = devices.get(&minor)?;
        device.current().as_ref()?;
        Some(device.sysfs_inode + 8)
    }

    pub fn attribute(&self, minor: u32, attr: Attribute) -> Result<Vec<u8>, Errno> {
        let devices = self.0.borrow();
        let device = devices.get(&minor).ok_or(ENODEV)?;
        let current = device.current();
        Ok(match attr {
            Attribute::Size => format!(
                "{}\n",
                current.as_ref().map_or(0, |b| b.capacity / MIN_BLOCK)
            )
            .into_bytes(),
            Attribute::ReadOnly => format!(
                "{}\n",
                u8::from(
                    current
                        .as_ref()
                        .is_some_and(|b| b.status.flags & READ_ONLY != 0)
                )
            )
            .into_bytes(),
            _ => {
                let backing = current.as_ref().ok_or(crate::syscall::abi::ENOENT)?;
                match attr {
                    Attribute::Autoclear => {
                        format!("{}\n", u8::from(backing.status.flags & AUTOCLEAR != 0))
                            .into_bytes()
                    }
                    Attribute::BackingFile => {
                        let OpenFileDescription::Regular { path, .. } =
                            backing.description.as_ref()
                        else {
                            unreachable!()
                        };
                        let mut name = path.as_deref().cloned().unwrap_or_default();
                        name.push(b'\n');
                        name
                    }
                    Attribute::Offset => format!("{}\n", backing.status.offset).into_bytes(),
                    Attribute::SizeLimit => format!("{}\n", backing.status.limit).into_bytes(),
                    Attribute::Size | Attribute::ReadOnly => unreachable!(),
                }
            }
        })
    }

    pub fn diskstats(&self) -> Vec<u8> {
        let mut output = alloc::string::String::new();
        for (&minor, device) in self.0.borrow().iter() {
            write!(output, "{MAJOR:4} {minor:7} loop{minor}").unwrap();
            let stats = device.stats.borrow();
            append_statistics(&mut output, stats.as_deref());
        }
        output.into_bytes()
    }

    pub fn metadata(&self, path: &[u8]) -> Option<fs::Metadata> {
        let (inode, rdev, mode) = if path == b"/dev/loop-control" {
            (CONTROL_INODE, CONTROL_RDEV, 0o020600)
        } else {
            let minor = number(path)?;
            if !self.0.borrow().contains_key(&minor) {
                return None;
            }
            (inode(minor), rdev(minor), 0o060660)
        };
        Some(fs::Metadata {
            inode,
            rdev,
            mode,
            links: 1,
            ..fs::Metadata::default()
        })
    }

    pub fn control(&self, command: usize, argument: usize) -> Result<usize, Errno> {
        let mut devices = self.0.borrow_mut();
        let minor = |value| {
            u32::try_from(value)
                .ok()
                .filter(|minor| *minor <= MAX_MINOR)
                .ok_or(EINVAL)
        };
        match command {
            CTL_ADD => {
                let minor = minor(argument)?;
                if devices.contains_key(&minor) {
                    return Err(EEXIST);
                }
                devices.insert(minor, Rc::new(Device::new(minor)));
                Ok(minor as usize)
            }
            CTL_REMOVE => {
                let minor = minor(argument)?;
                let device = devices.get(&minor).ok_or(ENODEV)?;
                let configured = device.current().is_some();
                if configured || device.holders() != 0 {
                    return Err(EBUSY);
                }
                devices.remove(&minor);
                Ok(minor as usize)
            }
            CTL_GET_FREE => {
                if let Some((minor, _)) = devices
                    .iter()
                    .find(|(_, device)| device.current().is_none())
                {
                    return Ok(*minor as usize);
                }
                let minor = (0..=MAX_MINOR)
                    .find(|minor| !devices.contains_key(minor))
                    .ok_or(ENOSPC)?;
                devices.insert(minor, Rc::new(Device::new(minor)));
                Ok(minor as usize)
            }
            _ => Err(ENOTTY),
        }
    }
}

impl<'a> Device<'a> {
    fn new(minor: u32) -> Self {
        Self {
            minor,
            sysfs_inode: NEXT_SYSFS_INODE.fetch_add(16, Ordering::Relaxed),
            stats: RefCell::default(),
            opens: Cell::new(0),
            exclusive: Cell::new(false),
            mounts: Cell::new(0),
            mount_tokens: RefCell::default(),
            backing: RefCell::new(None),
        }
    }

    fn statistics(&self) -> Result<Rc<DiskStats>, Errno> {
        let mut stats = self.stats.borrow_mut();
        if let Some(stats) = stats.as_ref() {
            return Ok(Rc::clone(stats));
        }
        let fresh = Rc::new(DiskStats::new().map_err(filesystem_error)?);
        *stats = Some(Rc::clone(&fresh));
        Ok(fresh)
    }

    fn current(&self) -> Ref<'_, Option<Backing<'a>>> {
        self.reap_mounts();
        self.backing.borrow()
    }

    fn current_mut(&self) -> RefMut<'_, Option<Backing<'a>>> {
        self.reap_mounts();
        self.backing.borrow_mut()
    }

    fn mounted(&self) -> bool {
        self.mounts.get() != 0 || !self.mount_tokens.borrow().is_empty()
    }

    fn holders(&self) -> usize {
        self.opens
            .get()
            .saturating_add(self.mount_tokens.borrow().len())
    }

    fn release_idle(&self) {
        if self.holders() == 0 {
            let mut current = self.backing.borrow_mut();
            if current
                .as_ref()
                .is_some_and(|backing| backing.status.flags & AUTOCLEAR != 0)
            {
                *current = None;
            }
        }
    }

    fn reap_mounts(&self) {
        let mut tokens = self.mount_tokens.borrow_mut();
        if tokens.is_empty() {
            return;
        }
        tokens.retain(|token| {
            !wait_many(&[WaitItem::new(token, PEER_CLOSED)], WaitMode::Poll)
                .is_ok_and(|result| result.ready & PEER_CLOSED != 0)
        });
        drop(tokens);
        self.release_idle();
    }
}

impl<'a> LoopMount<'a> {
    pub fn file(&self) -> &fs::File<'a> {
        regular_file(&self.description)
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    pub fn statistics(&self) -> Result<Rc<DiskStats>, Errno> {
        self.device.0.statistics()
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// Converts the submission guard into a holder owned by the remote filesystem.
    pub fn retain_until_closed(self, token: Handle<Channel>) {
        self.device.0.mount_tokens.borrow_mut().push(token);
    }
}

impl Drop for LoopMount<'_> {
    fn drop(&mut self) {
        self.device.0.mounts.set(self.device.0.mounts.get() - 1);
    }
}

impl Drop for Open<'_> {
    fn drop(&mut self) {
        let Self(device, exclusive) = self;
        if *exclusive {
            device.exclusive.set(false);
        }
        device.opens.set(device.opens.get() - 1);
        device.reap_mounts();
        device.release_idle();
    }
}

impl<'a> Open<'a> {
    pub fn capacity(&self) -> u64 {
        self.0
            .current()
            .as_ref()
            .map_or(0, |backing| backing.capacity)
    }

    pub fn block_size(&self) -> u64 {
        self.0
            .current()
            .as_ref()
            .map_or(MIN_BLOCK, |backing| backing.block_size)
    }

    pub fn read_only(&self) -> bool {
        self.0
            .current()
            .as_ref()
            .is_some_and(|backing| backing.status.flags & READ_ONLY != 0)
    }

    pub fn read(&self, offset: u64, output: &mut [u8]) -> Result<usize, Errno> {
        let current = self.0.current();
        let backing = current.as_ref().ok_or(ENXIO)?;
        let count = bounded_count(backing.capacity, offset, output.len());
        if count == 0 {
            return Ok(0);
        }
        let position = backing.position(offset)?;
        let deadline = deadline()?;
        let stats = self.0.statistics()?;
        let mut request = stats.start(DiskOperation::Read);
        let bytes = backing
            .file()
            .read_at(position, &mut output[..count], deadline)
            .map_err(filesystem_error)?;
        request.transferred(bytes);
        Ok(bytes)
    }

    pub fn write(&self, offset: u64, input: &[u8]) -> Result<usize, Errno> {
        let current = self.0.current();
        let backing = current.as_ref().ok_or(ENXIO)?;
        if backing.status.flags & READ_ONLY != 0 {
            return Err(EROFS);
        }
        let count = bounded_count(backing.capacity, offset, input.len());
        if count == 0 {
            return if input.is_empty() { Ok(0) } else { Err(ENOSPC) };
        }
        let input = &input[..count];
        let position = backing.position(offset)?;
        let deadline = deadline()?;
        let stats = self.0.statistics()?;
        let mut request = stats.start(DiskOperation::Write);
        let bytes = backing
            .file()
            .write_at(position, input, deadline)
            .map_err(filesystem_error)?;
        request.transferred(bytes);
        Ok(bytes)
    }

    pub fn start_writeback_range(
        &self,
        offset: u64,
        end: u64,
    ) -> Result<Option<fs::client::Pending<()>>, Errno> {
        let current = self.0.current();
        let backing = current.as_ref().ok_or(ENXIO)?;
        let end = end.min(backing.capacity);
        if offset >= end {
            return Ok(None);
        }
        backing
            .file()
            .start_writeback_range(backing.position(offset)?, backing.position(end)?)
            .map(Some)
            .map_err(filesystem_error)
    }

    pub fn flush(&self) -> Result<(), Errno> {
        let current = self.0.current();
        let backing = current.as_ref().ok_or(ENXIO)?;
        let deadline = deadline()?;
        let stats = self.0.statistics()?;
        let _request = stats.start(DiskOperation::Flush);
        backing.file().fsync(deadline).map_err(filesystem_error)
    }

    pub fn ioctl(
        &self,
        process: &Process<'a>,
        open_flags: u32,
        command: usize,
        arg: usize,
    ) -> Option<Result<usize, Errno>> {
        let result = match command {
            SET_FD => self.attach(process, open_flags, arg, 0, Status::default()),
            CONFIGURE => self.configure(process, open_flags, arg),
            CLR_FD => self.detach(),
            CHANGE_FD => self.change_fd(process, arg),
            GET_STATUS | GET_STATUS64 => self.get_status(process, command, arg),
            SET_STATUS | SET_STATUS64 | SET_CAPACITY | SET_BLOCK_SIZE => {
                if open_flags & 3 == 0 && process.credentials.euid != 0 {
                    return Some(Err(EPERM));
                }
                self.update(process, command, arg)
            }
            _ => return None,
        };
        Some(result.map(|()| 0))
    }

    fn attach(
        &self,
        process: &Process<'a>,
        open_flags: u32,
        fd: usize,
        block_size: u64,
        mut status: Status,
    ) -> Result<(), Errno> {
        let mut current = self.0.current_mut();
        if current.is_some() {
            return Err(EBUSY);
        }
        let descriptor = process.files.get(fd).ok_or(EBADF)?;
        let flags = descriptor.description.flags();
        let OpenFileDescription::Regular { file, .. } = descriptor.description.as_ref() else {
            return Err(EINVAL);
        };
        if descriptor.description.path_only() || flags & 3 == 1 {
            return Err(EBADF);
        }
        let identity = file.metadata(deadline()?).map_err(filesystem_error)?;
        if identity.mode & 0o170000 != 0o100000 {
            return Err(EINVAL);
        }
        if open_flags & 3 == 0 || flags & 3 == 0 {
            status.flags |= READ_ONLY;
        }
        let block_size = if block_size == 0 {
            MIN_BLOCK
        } else {
            valid_block_size(block_size)?
        };
        let capacity = capacity(identity.size, &status);
        *current = Some(Backing {
            description: Rc::clone(&descriptor.description),
            identity,
            status,
            block_size,
            capacity,
        });
        Ok(())
    }

    fn configure(
        &self,
        process: &Process<'a>,
        open_flags: u32,
        address: usize,
    ) -> Result<(), Errno> {
        let bytes: [u8; CONFIG_LEN] = read(process, address)?;
        if bytes[240..].iter().any(|byte| *byte != 0) {
            return Err(EINVAL);
        }
        let status = Status::decode64(&bytes[8..240], READ_ONLY | AUTOCLEAR)?;
        self.attach(
            process,
            open_flags,
            word(&bytes, 0) as usize,
            u64::from(word(&bytes, 4)),
            status,
        )
    }

    fn change_fd(&self, process: &Process<'a>, fd: usize) -> Result<(), Errno> {
        let replacement = &process
            .files
            .get(fd as u32 as usize)
            .ok_or(EBADF)?
            .description;
        let mut current = self.0.current_mut();
        let backing = current.as_mut().ok_or(ENXIO)?;
        if backing.status.flags & READ_ONLY == 0 {
            return Err(EINVAL);
        }
        // Mounted volumes retain a direct reference to the old file and its geometry.
        if self.0.mounted() || self.0.exclusive.get() && !self.1 {
            return Err(EBUSY);
        }
        let OpenFileDescription::Regular { file, .. } = replacement.as_ref() else {
            return Err(EINVAL);
        };
        if replacement.path_only() || replacement.flags() & 3 == 1 {
            return Err(EBADF);
        }
        let deadline = deadline()?;
        let identity = file.metadata(deadline).map_err(filesystem_error)?;
        let old_size = backing.file().size(deadline).map_err(filesystem_error)? as u64;
        if identity.mode & 0o170000 != 0o100000
            || capacity(identity.size, &backing.status) != capacity(old_size, &backing.status)
        {
            return Err(EINVAL);
        }
        backing.description = Rc::clone(replacement);
        backing.identity = identity;
        Ok(())
    }

    fn detach(&self) -> Result<(), Errno> {
        let mut current = self.0.current_mut();
        let backing = current.as_mut().ok_or(ENXIO)?;
        if self.0.holders() > 1 {
            backing.status.flags |= AUTOCLEAR;
        } else {
            *current = None;
        }
        Ok(())
    }

    fn get_status(
        &self,
        process: &Process<'_>,
        command: usize,
        address: usize,
    ) -> Result<(), Errno> {
        let current = self.0.current();
        let backing = current.as_ref().ok_or(ENXIO)?;
        if command == GET_STATUS64 {
            return write(process, address, &backing.encode64(self.0.minor));
        }
        write(process, address, &backing.encode(self.0.minor)?)
    }

    fn update(&self, process: &Process<'_>, command: usize, arg: usize) -> Result<(), Errno> {
        let mut current = self.0.current_mut();
        if self.0.mounted() || self.0.exclusive.get() && !self.1 {
            return Err(EBUSY);
        }
        let backing = current.as_mut().ok_or(ENXIO)?;
        match command {
            SET_BLOCK_SIZE => backing.block_size = valid_block_size(arg as u64)?,
            SET_CAPACITY => {
                let size = backing.file().size(deadline()?).map_err(filesystem_error)?;
                backing.capacity = capacity(size as u64, &backing.status);
            }
            _ => {
                let mut status = if command == SET_STATUS64 {
                    Status::decode64(&read::<STATUS64_LEN>(process, arg)?, READ_ONLY | AUTOCLEAR)?
                } else {
                    Status::decode(&read::<STATUS_LEN>(process, arg)?)?
                };
                status.flags = (status.flags & AUTOCLEAR) | (backing.status.flags & READ_ONLY);
                let size = backing.file().size(deadline()?).map_err(filesystem_error)?;
                backing.capacity = capacity(size as u64, &status);
                backing.status = status;
            }
        }
        Ok(())
    }
}

impl<'a> Backing<'a> {
    fn file(&self) -> &fs::File<'a> {
        regular_file(&self.description)
    }

    fn position(&self, offset: u64) -> Result<usize, Errno> {
        self.status
            .offset
            .checked_add(offset)
            .and_then(|position| usize::try_from(position).ok())
            .ok_or(EOVERFLOW)
    }

    fn encode64(&self, minor: u32) -> [u8; STATUS64_LEN] {
        let mut bytes = [0; STATUS64_LEN];
        for (position, value) in [
            (0, self.identity.device),
            (8, self.identity.inode),
            (16, self.identity.rdev),
            (24, self.status.offset),
            (32, self.status.limit),
        ] {
            bytes[position..position + 8].copy_from_slice(&value.to_le_bytes());
        }
        bytes[40..44].copy_from_slice(&minor.to_le_bytes());
        bytes[52..56].copy_from_slice(&self.status.flags.to_le_bytes());
        bytes[56..120].copy_from_slice(&self.status.name);
        bytes
    }

    fn encode(&self, minor: u32) -> Result<[u8; STATUS_LEN], Errno> {
        let mut bytes = [0; STATUS_LEN];
        for (position, value) in [
            (0, minor),
            (
                4,
                u32::try_from(self.identity.device).map_err(|_| EOVERFLOW)?,
            ),
            (
                16,
                u32::try_from(self.identity.rdev).map_err(|_| EOVERFLOW)?,
            ),
            (
                20,
                i32::try_from(self.status.offset).map_err(|_| EOVERFLOW)? as u32,
            ),
            (32, self.status.flags),
        ] {
            bytes[position..position + 4].copy_from_slice(&value.to_le_bytes());
        }
        bytes[8..16].copy_from_slice(&self.identity.inode.to_le_bytes());
        bytes[36..100].copy_from_slice(&self.status.name);
        Ok(bytes)
    }
}

impl Default for Status {
    fn default() -> Self {
        Self {
            offset: 0,
            limit: 0,
            flags: 0,
            name: [0; 64],
        }
    }
}

impl Status {
    fn decode64(bytes: &[u8], supported: u32) -> Result<Self, Errno> {
        let flags = word(bytes, 52);
        if word(bytes, 44) != 0 || word(bytes, 48) != 0 || flags & !supported != 0 {
            return Err(EOPNOTSUPP);
        }
        let offset = wide(bytes, 24);
        let limit = wide(bytes, 32);
        if offset > i64::MAX as u64 || limit > i64::MAX as u64 {
            return Err(EINVAL);
        }
        Ok(Self {
            offset,
            limit,
            flags,
            name: bytes[56..120].try_into().unwrap(),
        })
    }

    fn decode(bytes: &[u8]) -> Result<Self, Errno> {
        let flags = word(bytes, 32);
        if word(bytes, 24) != 0 || word(bytes, 28) != 0 || flags & !(READ_ONLY | AUTOCLEAR) != 0 {
            return Err(EOPNOTSUPP);
        }
        let offset = u64::try_from(word(bytes, 20) as i32).map_err(|_| EINVAL)?;
        Ok(Self {
            offset,
            limit: 0,
            flags,
            name: bytes[36..100].try_into().unwrap(),
        })
    }
}

fn regular_file<'b, 'a>(description: &'b OpenFileDescription<'a>) -> &'b fs::File<'a> {
    let OpenFileDescription::Regular { file, .. } = description else {
        unreachable!()
    };
    file
}

pub(crate) fn sysfs_device(path: &[u8]) -> Option<u32> {
    parse_minor(path.strip_prefix(b"/sys/block/loop")?)
}

pub(crate) fn sysfs_attributes(path: &[u8]) -> Option<u32> {
    sysfs_device(path.strip_suffix(b"/loop")?)
}

pub(crate) fn sysfs_attribute(path: &[u8]) -> Option<(u32, Attribute, bool)> {
    let separator = path.iter().rposition(|byte| *byte == b'/')?;
    let (directory, name) = path.split_at(separator);
    if let Some(minor) = sysfs_device(directory) {
        let attr = match &name[1..] {
            b"size" => Attribute::Size,
            b"ro" => Attribute::ReadOnly,
            _ => return None,
        };
        return Some((minor, attr, false));
    }
    let minor = sysfs_attributes(directory)?;
    let attr = match &name[1..] {
        b"autoclear" => Attribute::Autoclear,
        b"backing_file" => Attribute::BackingFile,
        b"offset" => Attribute::Offset,
        b"sizelimit" => Attribute::SizeLimit,
        _ => return None,
    };
    Some((minor, attr, true))
}

pub(crate) fn statistics_content(stats: &DiskStats) -> Vec<u8> {
    let mut output = alloc::string::String::new();
    append_statistics(&mut output, Some(stats));
    output.into_bytes()
}

fn append_statistics(output: &mut alloc::string::String, stats: Option<&DiskStats>) {
    for value in stats.map_or([0; 17], DiskStats::snapshot) {
        write!(output, " {value:7}").unwrap();
    }
    output.push('\n');
}

pub(super) fn number(path: &[u8]) -> Option<u32> {
    parse_minor(path.strip_prefix(b"/dev/loop")?)
}

fn parse_minor(digits: &[u8]) -> Option<u32> {
    if digits.is_empty() || digits.len() > 1 && digits[0] == b'0' {
        return None;
    }
    let minor = digits.iter().try_fold(0u32, |minor, &digit| {
        if !digit.is_ascii_digit() {
            return None;
        }
        minor.checked_mul(10)?.checked_add(u32::from(digit - b'0'))
    })?;
    (minor <= MAX_MINOR).then_some(minor)
}

pub(super) fn inode(minor: u32) -> u64 {
    CONTROL_INODE + 1 + u64::from(minor)
}

pub(super) fn rdev(minor: u32) -> u64 {
    u64::from((MAJOR << 8) | (minor & 0xff) | ((minor & !0xff) << 12))
}

fn capacity(size: u64, status: &Status) -> u64 {
    let available = size.saturating_sub(status.offset);
    let size = if status.limit == 0 {
        available
    } else {
        available.min(status.limit)
    };
    size & !(MIN_BLOCK - 1)
}

fn bounded_count(capacity: u64, offset: u64, length: usize) -> usize {
    capacity.saturating_sub(offset).min(length as u64) as usize
}

fn valid_block_size(size: u64) -> Result<u64, Errno> {
    if !(MIN_BLOCK..=crate::elf::PAGE_SIZE as u64).contains(&size) || !size.is_power_of_two() {
        return Err(EINVAL);
    }
    Ok(size)
}

fn deadline() -> Result<u64, Errno> {
    runtime::thread::now_ns()
        .map(|now| now.saturating_add(10_000_000_000))
        .map_err(|_| EIO)
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn wide(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn read<const N: usize>(process: &Process<'_>, address: usize) -> Result<[u8; N], Errno> {
    let mut bytes = [0; N];
    process
        .address_space
        .read(address, &mut bytes)
        .map_err(|_| EFAULT)?;
    Ok(bytes)
}

fn write(process: &Process<'_>, address: usize, bytes: &[u8]) -> Result<(), Errno> {
    process
        .address_space
        .write(address, bytes)
        .map_err(|_| EFAULT)
}
