// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Operations implemented by each mounted filesystem backend.
//!
//! A [`Backend`] is the mounted filesystem and a [`File`] is an open node. Both are used
//! through trait objects in the namespace, so a backend states each operation once and
//! operations it cannot provide default to [`Error::Unsupported`].

use crate::{Attributes, CreateOwner, DirEntry, Error, Metadata, Statistics};
use alloc::{boxed::Box, rc::Rc, vec::Vec};
use core::cell::RefCell;
use runtime::{Handle, Memory};

pub(crate) trait Backend {
    fn sync(&self) -> Result<(), Error> {
        Ok(())
    }

    fn reconfigure_tmpfs(
        &self,
        _capacity: Option<usize>,
        _read_only: Option<bool>,
        _prepare: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<(), Error> {
        Err(Error::Unsupported)
    }

    fn statistics(&self) -> Result<Statistics, Error>;

    fn busy(&self) -> bool;
    fn unmount(&self) -> Result<(), Error>;

    fn remount_read_only(
        &self,
        _read_only: bool,
        _prepare: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<(), Error> {
        Err(Error::Unsupported)
    }

    fn open_path(&self, path: &[u8]) -> Result<Box<dyn File>, Error> {
        self.open_bytes(path)
    }

    fn open_bytes(&self, path: &[u8]) -> Result<Box<dyn File>, Error>;

    fn open_directory(&self, path: &[u8]) -> Result<Box<dyn File>, Error>;

    fn inode_mount(&self) -> Option<u64> {
        None
    }

    fn open_inode(&self, _inode: u64) -> Result<Box<dyn File>, Error> {
        Err(Error::Unsupported)
    }

    fn create(&self, path: &[u8]) -> Result<Box<dyn File>, Error> {
        self.create_with_permissions(path, 0o644)
    }

    fn create_with_permissions(
        &self,
        path: &[u8],
        permissions: u16,
    ) -> Result<Box<dyn File>, Error>;

    fn create_with_owner(
        &self,
        path: &[u8],
        permissions: u16,
        _owner: Option<CreateOwner<'_>>,
        _timestamp: Option<crate::Timestamp>,
    ) -> Result<Box<dyn File>, Error> {
        self.create_with_permissions(path, permissions)
    }

    fn create_special(
        &self,
        _path: &[u8],
        _mode: u16,
        _rdev: u32,
        _owner: CreateOwner<'_>,
    ) -> Result<(), Error> {
        Err(Error::Unsupported)
    }

    fn create_socket(
        &self,
        _path: &[u8],
        _permissions: u16,
        _owner: CreateOwner<'_>,
    ) -> Result<Box<dyn File>, Error> {
        Err(Error::Unsupported)
    }

    fn metadata(&self, path: &[u8]) -> Result<Metadata, Error>;

    fn hard_link(&self, _source: &[u8], _target: &[u8]) -> Result<(), Error> {
        Err(Error::Unsupported)
    }

    fn symlink(&self, _target: &[u8], _path: &[u8]) -> Result<(), Error> {
        Err(Error::Unsupported)
    }

    fn read_link(&self, _path: &[u8]) -> Result<Vec<u8>, Error> {
        Err(Error::Unsupported)
    }

    fn mkdir_with_permissions(&self, _path: &[u8], _permissions: u16) -> Result<(), Error> {
        Err(Error::Unsupported)
    }

    fn mkdir_with_owner(
        &self,
        path: &[u8],
        permissions: u16,
        _owner: Option<CreateOwner<'_>>,
    ) -> Result<(), Error> {
        self.mkdir_with_permissions(path, permissions)
    }

    fn unlink(&self, _path: &[u8]) -> Result<(), Error> {
        Err(Error::Unsupported)
    }

    fn rename(&self, _source: &[u8], _target: &[u8]) -> Result<(), Error> {
        Err(Error::Unsupported)
    }

    fn read_dir(&self, _path: &[u8]) -> Result<Vec<DirEntry>, Error> {
        Err(Error::Unsupported)
    }
}

pub(crate) fn append_prefix(offset: usize, bytes: &[u8], maximum: usize) -> Result<&[u8], Error> {
    let available = maximum.saturating_sub(offset);
    if available == 0 && !bytes.is_empty() {
        return Err(Error::FileTooLarge);
    }
    Ok(&bytes[..bytes.len().min(available)])
}

pub trait File: crate::ReadAt {
    /// Returns the next data or hole offset, with a dense-file fallback.
    fn seek_data_or_hole(&self, offset: usize, data: bool) -> Option<usize> {
        let length = self.len();
        (offset < length).then_some(if data { offset } else { length })
    }

    fn statistics(&self) -> Result<Statistics, Error>;

    fn path(&self) -> Result<Vec<u8>, Error>;

    fn check_writable(&self) -> Result<(), Error>;

    fn read_dir(&self) -> Result<Vec<DirEntry>, Error>;

    fn metadata(&self) -> Result<Metadata, Error>;

    /// Allocation unit when block counts follow logical EOF, or zero for physical allocation counts.
    fn metadata_allocation_unit(&self) -> usize {
        0
    }

    fn parent_metadata(&self) -> Result<Option<Metadata>, Error>;

    fn set_attributes(&self, attributes: Attributes) -> Result<(), Error>;

    fn xattr(
        &self,
        _owner: CreateOwner<'_>,
        _operation: crate::Xattr<'_>,
        _changed: Option<crate::Timestamp>,
    ) -> Result<Vec<u8>, Error> {
        Err(Error::Unsupported)
    }

    fn append(&self, bytes: &[u8]) -> Result<(usize, usize), Error>;

    /// Appends as much as fits below the caller's exclusive file size limit.
    fn append_bounded(&self, bytes: &[u8], maximum: usize) -> Result<(usize, usize), Error> {
        self.append(append_prefix(self.len(), bytes, maximum)?)
    }

    fn fsync(&self) -> Result<(), Error>;

    /// Writes cached data for pages intersecting the half-open byte range.
    fn writeback_range(&self, _offset: usize, _end: usize) -> Result<(), Error> {
        Ok(())
    }

    /// Submits backend changes staged by writeback without a durability flush.
    fn submit_writeback(&self) -> Result<(), Error> {
        Ok(())
    }

    fn write_at(&self, offset: usize, bytes: &[u8]) -> Result<usize, Error>;

    /// Persists bytes already accepted under a writable file or mapping grant.
    fn writeback_at(&self, offset: usize, input: &[u8]) -> Result<usize, Error> {
        self.write_at(offset, input)
    }

    fn truncate(&self, size: usize) -> Result<(), Error>;

    fn punch_hole(&self, _offset: usize, _end: usize) -> Result<(), Error> {
        Err(Error::Unsupported)
    }

    fn allocate_range(&self, _offset: usize, _end: usize, _keep_size: bool) -> Result<(), Error> {
        Err(Error::Unsupported)
    }

    fn reopen_regular(&self) -> Result<Box<dyn File>, Error> {
        Err(Error::Unsupported)
    }

    fn seals(&self) -> Option<u32> {
        None
    }

    fn add_seals(&self, _seals: u32) -> Result<u32, Error> {
        Err(Error::InvalidRequest)
    }

    /// Reserves volume capacity for accepted writes without changing the visible file length.
    fn prepare_write(&self, _offset: usize, _length: usize) -> Result<(), Error> {
        Err(Error::Unsupported)
    }

    fn shared_content(&self) -> Option<Rc<RefCell<crate::content::Content>>> {
        None
    }

    fn window_epoch(&self) -> u64 {
        0
    }

    fn mapping_state(
        &self,
        _pool: &crate::records::RecordPool,
    ) -> Result<crate::records::RecordGrant, Error> {
        Err(Error::Unsupported)
    }

    /// Shares completed byte-window EOF separately from authoritative mapping state.
    fn completion_state(
        &self,
        _pool: &crate::records::RecordPool,
        _writable: bool,
    ) -> Result<crate::records::RecordGrant, Error> {
        Err(Error::Unsupported)
    }

    /// Grants a bounded contiguous slice, retaining shared mmap backing when requested.
    fn map_pages(
        &self,
        _task: &'static Handle<runtime::Task>,
        _offset: usize,
        _pages: usize,
        _writable: bool,
        _persistent: bool,
    ) -> Result<crate::FrameSlice, Error> {
        Err(Error::Unsupported)
    }

    /// Monotonic content token for immutable or cached regular files, or zero when uncacheable.
    fn content_revision(&self) -> u64 {
        0
    }

    /// Huge page size exposed by this file, or zero for ordinary files.
    fn hugepage_size(&self) -> u64 {
        0
    }

    /// Returns the huge page block that contains `offset`.
    fn map_huge(&self, _offset: usize) -> Result<Handle<Memory>, Error> {
        Err(Error::Unsupported)
    }
}
