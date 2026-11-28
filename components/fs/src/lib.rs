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
mod directory_entry;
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
pub use control::{BlockFsType, Control, MountControl};
pub use metadata::{Attributes, Metadata, Timestamp};
pub use open::OpenOptions;
pub use path::{ResolveOptions, ResolveOutcome};
pub use statistics::Statistics;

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
    ReadOnly,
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
}

impl FileType {
    pub(crate) fn from_mode(mode: u32) -> Self {
        match mode & 0o170000 {
            0o100000 => Self::Regular,
            0o040000 => Self::Directory,
            0o120000 => Self::SymbolicLink,
            _ => Self::Unknown,
        }
    }
}
