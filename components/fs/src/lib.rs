// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! File access interface and file service.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod archive;
mod backend;
pub mod block;
mod cache;
pub mod client;
mod content;
mod control;
mod dentry;
mod directory_entry;
pub mod disk_stats;
pub mod ext4;
pub mod fat32;
mod hugepages;
mod mapping;
mod memory;
pub use mapping::FrameSlice;
mod metadata;
pub mod namespace;
mod open;
mod path;
mod protocol;
mod records;
pub mod service;
mod statistics;
mod volume;
pub use volume::Volume;
pub mod tmpfs;

pub use client::{Client, Directory, File};
pub use control::{
    BlockFsType, Control, DetachedMount, MountControl, MountTarget, PendingDetachedMount,
    PendingDetachedStatistics, TmpfsOptions,
};
pub use metadata::{Attributes, Metadata, Timestamp};
pub use open::{CreateOwner, OpenOptions};
pub use path::{ResolveOptions, ResolveOutcome};
pub use statistics::Statistics;
mod xattr;
pub use xattr::{MAX_XATTR_NAME, MAX_XATTR_SIZE, Xattr, XattrMode};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidRequest,
    InvalidData,
    NotFound,
    IsDirectory,
    NotDirectory,
    Unsupported,
    Io,
    Busy,
    Retry,
    TextBusy,
    AccessDenied,
    OperationNotPermitted,
    NoAttribute,
    BufferTooSmall,
    TooBig,
    ReadOnly,
    Sealed,
    NoSpace,
    FileTooLarge,
    AlreadyExists,
    NotEmpty,
    CrossDevice,
    TooManyLinks,
    NameTooLong,
    Device(devmgr::Error),
    UnexpectedEof,
    Unavailable,
    Runtime(runtime::Error),
    Call(runtime::ipc::CallError),
}

impl From<devmgr::Error> for Error {
    fn from(error: devmgr::Error) -> Self {
        Self::Device(error)
    }
}

impl From<runtime::Error> for Error {
    fn from(error: runtime::Error) -> Self {
        Self::Runtime(error)
    }
}

/// Disallows adding more seals to an anonymous file.
pub const SEAL_SEAL: u32 = 1;
/// Disallows shrinking an anonymous file.
pub const SEAL_SHRINK: u32 = 2;
/// Disallows growing an anonymous file.
pub const SEAL_GROW: u32 = 4;
/// Disallows writes and writable shared mappings of an anonymous file.
pub const SEAL_WRITE: u32 = 8;
pub(crate) const SUPPORTED_SEALS: u32 = SEAL_SEAL | SEAL_SHRINK | SEAL_GROW | SEAL_WRITE;

pub trait ReadAt {
    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn read_at(&self, offset: usize, output: &mut [u8]) -> Result<usize, Error>;

    fn read_exact_at(&self, mut offset: usize, mut output: &mut [u8]) -> Result<(), Error> {
        while !output.is_empty() {
            let count = self.read_at(offset, output)?;
            if count == 0 {
                return Err(Error::UnexpectedEof);
            }
            if count > output.len() {
                return Err(Error::InvalidData);
            }
            offset = offset.checked_add(count).ok_or(Error::InvalidRequest)?;
            output = &mut output[count..];
        }
        Ok(())
    }
}

pub trait FileSystem {
    type File<'a>: ReadAt
    where
        Self: 'a;

    fn open(&self, path: &str) -> Result<Self::File<'_>, Error>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirEntry {
    pub name: alloc::vec::Vec<u8>,
    pub inode: u64,
    pub kind: FileType,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileType {
    Unknown,
    Regular,
    Directory,
    SymbolicLink,
    Socket,
    Fifo,
    CharacterDevice,
    BlockDevice,
}

impl FileType {
    pub(crate) fn from_mode(mode: u32) -> Self {
        match mode & 0o170000 {
            0o100000 => Self::Regular,
            0o040000 => Self::Directory,
            0o120000 => Self::SymbolicLink,
            0o140000 => Self::Socket,
            0o010000 => Self::Fifo,
            0o020000 => Self::CharacterDevice,
            0o060000 => Self::BlockDevice,
            _ => Self::Unknown,
        }
    }
}
