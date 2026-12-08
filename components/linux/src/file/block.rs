// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Block devices and MBR primary partitions exposed under `/dev`.

use alloc::{rc::Rc, vec::Vec};

use crate::{
    Services,
    process::Process,
    syscall::abi::{EBUSY, EINVAL, EIO, ENOENT, ENOTDIR, ENXIO, EROFS, Errno},
};

const VIRTIO_BLOCK_MAJOR: u32 = 254;
const O_CREAT: u32 = 0x40;
const O_EXCL: u32 = 0x80;
const O_TRUNC: u32 = 0x200;
const O_DIRECTORY: u32 = 0x10000;
const O_CLOEXEC: u32 = 0x80000;
const SEEK_SET: usize = 0;
const SEEK_CUR: usize = 1;
const SEEK_END: usize = 2;

pub(crate) struct BlockDevice<'a> {
    backing: Backing<'a>,
    inode: u64,
    rdev: u64,
}

enum Backing<'a> {
    Disk(fs::block::Disk),
    Loop(super::loop_device::Open<'a>),
}

impl BlockDevice<'_> {
    pub fn capacity(&self) -> u64 {
        match &self.backing {
            Backing::Disk(disk) => disk.capacity(),
            Backing::Loop(device) => device.capacity(),
        }
    }

    pub fn write_length(&self, start: u64, requested: usize) -> Result<usize, Errno> {
        if requested == 0 {
            return Ok(0);
        }
        let available = self.capacity().saturating_sub(start);
        match &self.backing {
            Backing::Loop(_) if available == 0 => Err(crate::syscall::abi::ENOSPC),
            Backing::Loop(_) => Ok(available.min(requested as u64) as usize),
            Backing::Disk(_) if requested as u64 > available => Err(EINVAL),
            Backing::Disk(_) => Ok(requested),
        }
    }

    pub fn block_size(&self) -> u64 {
        match &self.backing {
            Backing::Disk(disk) => disk.block_size(),
            Backing::Loop(device) => device.block_size(),
        }
    }

    fn read_only(&self) -> bool {
        match &self.backing {
            Backing::Disk(disk) => disk.read_only(),
            Backing::Loop(device) => device.read_only(),
        }
    }

    pub fn inode(&self) -> u64 {
        self.inode
    }

    pub fn rdev(&self) -> u64 {
        self.rdev
    }

    pub fn read(&self, offset: u64, output: &mut [u8]) -> Result<usize, Errno> {
        if output.is_empty() {
            return Ok(0);
        }
        let disk = match &self.backing {
            Backing::Disk(disk) => disk,
            Backing::Loop(device) => return device.read(offset, output),
        };
        if offset >= disk.capacity() {
            return Ok(0);
        }
        let count = usize::try_from(
            (disk.capacity() - offset).min(u64::try_from(output.len()).map_err(|_| EINVAL)?),
        )
        .map_err(|_| EINVAL)?;
        let mut done = 0;
        while done < count {
            let position = offset + done as u64;
            let aligned = position & !(disk.block_size() - 1);
            let inside = usize::try_from(position - aligned).map_err(|_| EINVAL)?;
            let mut bytes = [0; fs::block::MAX_BLOCK_SIZE];
            let block_size = disk.block_size() as usize;
            disk.read(aligned, &mut bytes[..block_size])
                .map_err(io_error)?;
            let number = (block_size - inside).min(count - done);
            output[done..done + number].copy_from_slice(&bytes[inside..inside + number]);
            done += number;
        }
        Ok(done)
    }

    pub fn write(&self, offset: u64, input: &[u8]) -> Result<usize, Errno> {
        if input.is_empty() {
            return Ok(0);
        }
        let disk = match &self.backing {
            Backing::Disk(disk) => disk,
            Backing::Loop(device) => return device.write(offset, input),
        };
        if disk.read_only() {
            return Err(EROFS);
        }
        let end = offset
            .checked_add(u64::try_from(input.len()).map_err(|_| EINVAL)?)
            .ok_or(EINVAL)?;
        if offset >= disk.capacity() || end > disk.capacity() {
            return Err(EINVAL);
        }
        let mut done = 0;
        while done < input.len() {
            let position = offset + done as u64;
            let aligned = position & !(disk.block_size() - 1);
            let inside = usize::try_from(position - aligned).map_err(|_| EINVAL)?;
            let number = (disk.block_size() as usize - inside).min(input.len() - done);
            let mut bytes = [0; 4096];
            let block_size = disk.block_size() as usize;
            if inside != 0 || number != block_size {
                disk.read(aligned, &mut bytes[..block_size])
                    .map_err(io_error)?;
            }
            bytes[inside..inside + number].copy_from_slice(&input[done..done + number]);
            disk.write(aligned, &bytes[..block_size])
                .map_err(io_error)?;
            done += number;
        }
        Ok(done)
    }

    pub fn seek(&self, current: u64, displacement: i64, whence: usize) -> Result<u64, Errno> {
        let base = match whence {
            SEEK_SET => 0,
            SEEK_CUR => i128::from(current),
            SEEK_END => i128::from(self.capacity()),
            _ => return Err(EINVAL),
        };
        let position = base + i128::from(displacement);
        if !(0..=i128::from(self.capacity())).contains(&position) {
            return Err(EINVAL);
        }
        u64::try_from(position).map_err(|_| EINVAL)
    }

    pub fn start_writeback_range(
        &self,
        offset: u64,
        end: u64,
    ) -> Result<Option<fs::client::Pending<()>>, Errno> {
        match &self.backing {
            // Physical block I/O goes directly to the device and finishes inline.
            Backing::Disk(_) => Ok(None),
            Backing::Loop(device) => device.start_writeback_range(offset, end),
        }
    }

    pub fn flush(&self) -> Result<(), Errno> {
        match &self.backing {
            Backing::Disk(disk) if disk.supports_flush() => disk.flush().map_err(io_error),
            Backing::Disk(_) => Ok(()),
            Backing::Loop(device) => device.flush(),
        }
    }
}

pub(crate) fn disk_name(mut disk: usize) -> Vec<u8> {
    let mut letters = Vec::new();
    loop {
        letters.push(b'a' + (disk % 26) as u8);
        if disk < 26 {
            break;
        }
        disk = disk / 26 - 1;
    }
    letters.reverse();
    let mut name = b"vd".to_vec();
    name.extend(letters);
    name
}

pub(crate) fn disk_rdev(minor: u64) -> u64 {
    u64::from(VIRTIO_BLOCK_MAJOR) << 8 | minor & 0xff | (minor & !0xff) << 12
}

pub(crate) fn open_mount_session(
    task: &runtime::Handle<runtime::Task>,
    blocks: &crate::client::BlockDevices,
    major: u32,
    minor: u32,
) -> Result<(devmgr::block::Session, u64, u64), Errno> {
    if major != VIRTIO_BLOCK_MAJOR {
        return Err(ENXIO);
    }
    let disk = (minor / 16) as usize;
    let partition = minor % 16;
    let id = *blocks.disks().get(disk).ok_or(ENOENT)?;
    let session = devmgr::block::Session::open_partition(task, blocks.control(), id, partition)
        .map_err(open_error)?;
    let info = session.info().map_err(open_error)?;
    Ok((session, 0, info.capacity))
}

pub(crate) fn open<'a>(
    process: &Process<'a>,
    services: &Services<'_>,
    path: &[u8],
    flags: u32,
) -> Option<Result<super::Descriptor<'a>, Errno>> {
    if let Some(minor) = super::loop_device::number(path) {
        return Some((|| {
            let info = crate::vfs::local::metadata(process, services, path)?;
            let mut descriptor = open_loop(process, minor, flags)?;
            descriptor.node = Some(info);
            Ok(descriptor)
        })());
    }
    let (disk, partition) = parse(path)?;
    Some(open_at(process, services, disk, partition, flags))
}

pub(crate) fn open_device<'a>(
    process: &Process<'a>,
    services: &Services<'_>,
    major: u32,
    minor: u32,
    flags: u32,
) -> Result<super::Descriptor<'a>, Errno> {
    if major == super::loop_device::MAJOR {
        return open_loop(process, minor, flags);
    }
    if major != VIRTIO_BLOCK_MAJOR {
        return Err(ENXIO);
    }
    open_at(
        process,
        services,
        (minor / 16) as usize,
        minor % 16,
        flags & !(O_CREAT | O_EXCL | O_TRUNC),
    )
    .map_err(|error| if error == ENOENT { ENXIO } else { error })
}

fn open_loop<'a>(
    process: &Process<'a>,
    minor: u32,
    flags: u32,
) -> Result<super::Descriptor<'a>, Errno> {
    if flags & O_DIRECTORY != 0 {
        return Err(ENOTDIR);
    }
    Ok(super::Descriptor::block(
        Rc::new(BlockDevice {
            backing: Backing::Loop(process.loops.open(minor, flags & O_EXCL != 0)?),
            inode: super::loop_device::inode(minor),
            rdev: super::loop_device::rdev(minor),
        }),
        flags & (3 | 0x800 | super::O_ASYNC),
        flags & O_CLOEXEC != 0,
    ))
}

fn open_at<'a>(
    process: &Process<'a>,
    services: &Services<'_>,
    disk: usize,
    partition: u32,
    flags: u32,
) -> Result<super::Descriptor<'a>, Errno> {
    if flags & O_DIRECTORY != 0 {
        return Err(ENOTDIR);
    }
    if flags & O_EXCL != 0 {
        return Err(EINVAL);
    }
    let blocks = services.blocks.as_ref().ok_or(ENXIO)?;
    if disk >= blocks.disks().len() {
        return Err(ENOENT);
    }
    let id = blocks.disks()[disk];
    let session =
        devmgr::block::Session::open_partition(process.supervisor, blocks.control(), id, partition)
            .map_err(open_error)?;
    let minor = u32::try_from(disk)
        .ok()
        .and_then(|disk| disk.checked_mul(16))
        .and_then(|minor| minor.checked_add(partition))
        .ok_or(EINVAL)?;
    let rdev = disk_rdev(u64::from(minor));
    Ok(super::Descriptor::block(
        Rc::new(BlockDevice {
            backing: Backing::Disk(
                fs::block::Disk::new(process.supervisor, session).map_err(io_error)?,
            ),
            inode: 0x1000 + u64::try_from(disk).unwrap_or(0) * 16 + u64::from(partition),
            rdev,
        }),
        flags & (3 | 0x800 | super::O_ASYNC),
        flags & O_CLOEXEC != 0,
    ))
}

fn open_error(error: devmgr::Error) -> Errno {
    match error {
        devmgr::Error::NotFound => ENOENT,
        devmgr::Error::InvalidRequest => EINVAL,
        devmgr::Error::Busy
        | devmgr::Error::Runtime(runtime::Error::Kernel(
            runtime::KernelError::Busy | runtime::KernelError::WouldBlock,
        )) => EBUSY,
        devmgr::Error::Unsupported | devmgr::Error::Unavailable => ENXIO,
        _ => EIO,
    }
}

/// Splits `/dev/vdLETTERS[DIGITS]` into a zero-based disk index and partition number.
fn parse(path: &[u8]) -> Option<(usize, u32)> {
    let rest = path.strip_prefix(b"/dev/vd")?;
    let letters = rest
        .iter()
        .take_while(|byte| byte.is_ascii_lowercase())
        .count();
    if letters == 0 || letters > 4 {
        return None;
    }
    let mut disk = 0usize;
    for byte in &rest[..letters] {
        disk = disk
            .checked_mul(26)?
            .checked_add(usize::from(*byte - b'a') + 1)?;
    }
    let disk = disk - 1;
    let digits = &rest[letters..];
    if digits.is_empty() {
        return Some((disk, 0));
    }
    if !digits.iter().all(u8::is_ascii_digit) || digits[0] == b'0' {
        return None;
    }
    let mut partition = 0u32;
    for byte in digits {
        partition = partition
            .checked_mul(10)?
            .checked_add(u32::from(*byte - b'0'))?;
    }
    (partition != 0).then_some((disk, partition))
}

pub(crate) fn ioctl<'a>(
    device: &BlockDevice<'a>,
    flags: u32,
    command: usize,
    address: usize,
    process: &Process<'a>,
) -> Result<usize, Errno> {
    if let Backing::Loop(loop_device) = &device.backing
        && let Some(result) = loop_device.ioctl(process, flags, command, address)
    {
        return result;
    }
    // REFERENCE: https://github.com/torvalds/linux/blob/v6.12/include/uapi/linux/fs.h
    match command {
        // BLKGETSIZE64
        0x8008_1272 => write(process, address, &device.capacity().to_le_bytes()),
        // BLKGETSIZE
        0x1260 => write(process, address, &(device.capacity() / 512).to_le_bytes()),
        // BLKSSZGET
        0x1268 => write(
            process,
            address,
            &(device.block_size() as i32).to_le_bytes(),
        ),
        // BLKROGET
        0x125e => write(
            process,
            address,
            &i32::from(device.read_only()).to_le_bytes(),
        ),
        _ => Err(crate::syscall::abi::ENOTTY),
    }
}

fn write(process: &Process<'_>, address: usize, bytes: &[u8]) -> Result<usize, Errno> {
    process
        .address_space
        .write(address, bytes)
        .map_err(|_| crate::syscall::abi::EFAULT)?;
    Ok(0)
}

fn io_error(error: fs::Error) -> Errno {
    match error {
        fs::Error::ReadOnly => EROFS,
        fs::Error::InvalidRequest => EINVAL,
        _ => EIO,
    }
}
