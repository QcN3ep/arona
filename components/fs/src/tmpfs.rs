// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! In-memory filesystem with byte-addressed file contents.

use crate::backend::{Backend, File as BackendFile};
use crate::content::Content;
use crate::memory::{Context, FileData, MemoryFile, MemoryVolume};
use crate::{Attributes, DirEntry, Error, Metadata, ReadAt, Statistics};
use alloc::boxed::Box;
use alloc::{rc::Rc, vec::Vec};
use core::cell::RefCell;

const BLOCK_SIZE: usize = 4096;
const DEFAULT_CAPACITY: usize = (i64::MAX as usize) & !4095;

pub struct Tmpfs {
    inner: MemoryVolume<Bytes>,
}

pub struct File {
    inner: MemoryFile<Bytes>,
}

struct Bytes(Rc<RefCell<Content>>);

impl FileData for Bytes {
    const MAGIC: u64 = 0x0102_1994;
    type Config = ();
    const DIRECTORY_SIZE: u64 = 0;
    const SYMLINK_LIMIT: usize = 4095;

    fn symlink_charge(_size: usize) -> usize {
        0
    }

    fn inode_counts(_linked: u64, retained: u64) -> (u64, u64) {
        const FREE: u64 = 1 << 20;
        (FREE + retained, FREE)
    }

    fn new((): ()) -> Self {
        Self(Rc::new(RefCell::new(Content::default())))
    }
    fn size(&self) -> u64 {
        self.0.borrow().len() as u64
    }
    fn data_size(&self) -> usize {
        self.0
            .borrow()
            .len()
            .max(self.0.borrow().reserved)
            .div_ceil(BLOCK_SIZE)
            * BLOCK_SIZE
    }
    fn has_writable_grants(&self) -> Result<bool, Error> {
        for block in self.0.borrow().blocks.values() {
            if block.has_writable_grant()? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn blocks(&self) -> u64 {
        let content = self.0.borrow();
        let pages = if content.explicit_allocation {
            content.allocated_pages()
        } else {
            content.len().div_ceil(BLOCK_SIZE)
        };
        (pages * BLOCK_SIZE / 512) as u64
    }

    fn write(
        &mut self,
        context: &mut Context<'_>,
        offset: u64,
        input: &[u8],
    ) -> Result<usize, Error> {
        if input.is_empty() {
            return Ok(0);
        }
        let end = offset
            .checked_add(input.len() as u64)
            .filter(|end| *end <= crate::memory::MAX_FILE_SIZE)
            .ok_or(Error::FileTooLarge)? as usize;
        let before = self.data_size();
        let after = (end.div_ceil(BLOCK_SIZE) * BLOCK_SIZE).max(before);
        context.reserve(after - before)?;
        if let Err(error) = self.0.borrow_mut().write(offset as usize, input) {
            context.release(after - before);
            return Err(error);
        }
        Ok(input.len())
    }

    fn reserve(&mut self, context: &mut Context<'_>, end: usize) -> Result<(), Error> {
        if end as u64 > crate::memory::MAX_FILE_SIZE {
            return Err(Error::FileTooLarge);
        }
        let after = end.div_ceil(BLOCK_SIZE) * BLOCK_SIZE;
        context.reserve(after.saturating_sub(self.data_size()))?;
        let mut content = self.0.borrow_mut();
        content.reserved = content.reserved.max(after);
        Ok(())
    }

    fn allocate_range(
        &mut self,
        context: &mut Context<'_>,
        offset: usize,
        end: usize,
        keep_size: bool,
    ) -> Result<(), Error> {
        let before = self.data_size();
        let after = end.div_ceil(BLOCK_SIZE) * BLOCK_SIZE;
        let charge = after.saturating_sub(before);
        context.reserve(charge)?;
        let mut content = self.0.borrow_mut();
        if let Err(error) = content.allocate(offset, end, keep_size) {
            context.release(charge);
            return Err(error);
        }
        content.reserved = content.reserved.max(after);
        Ok(())
    }

    fn punch_hole(&mut self, offset: usize, end: usize) -> Result<(), Error> {
        self.0.borrow_mut().punch_hole(offset, end)
    }

    fn truncate(&mut self, context: &mut Context<'_>, size: u64) -> Result<(), Error> {
        if size > crate::memory::MAX_FILE_SIZE {
            return Err(Error::FileTooLarge);
        }
        let size = size as usize;
        let before = self.data_size();
        let after = size.div_ceil(BLOCK_SIZE) * BLOCK_SIZE;
        if after > before {
            context.reserve(after - before)?;
        }
        let discarded = match self.0.borrow_mut().resize(size) {
            Ok(discarded) => discarded,
            Err(error) => {
                context.release(after.saturating_sub(before));
                return Err(error);
            }
        };
        self.0.borrow_mut().reserved = after;
        let retained = retire(context, discarded);
        if after < before {
            context.release((before - after).saturating_sub(retained));
        }
        Ok(())
    }

    fn read(&self, offset: u64, output: &mut [u8]) -> Result<usize, Error> {
        self.0.borrow().read(offset as usize, output)
    }

    fn release(&mut self, context: &mut Context<'_>) {
        let charged = self.data_size();
        let discarded = self.0.borrow_mut().resize(0).expect("empty truncation");
        let retained = retire(context, discarded);
        context.release(charged.saturating_sub(retained));
    }

    fn shared_content(&self) -> Option<Rc<RefCell<Content>>> {
        Some(Rc::clone(&self.0))
    }
}

fn retire(context: &mut Context<'_>, discarded: Vec<crate::content::Page>) -> usize {
    let mut retained = 0;
    for page in discarded {
        if let Some(frames) = page.into_retained() {
            context.retire_page(frames, BLOCK_SIZE);
            retained += BLOCK_SIZE;
        }
    }
    retained
}

impl Tmpfs {
    pub fn new() -> Result<Self, Error> {
        Self::with_capacity(DEFAULT_CAPACITY)
    }
    pub fn with_capacity(capacity: usize) -> Result<Self, Error> {
        Ok(Self {
            inner: MemoryVolume::with_capacity((), capacity)?,
        })
    }
    pub fn statistics(&self) -> Result<Statistics, Error> {
        self.inner.statistics()
    }
    pub fn unmount(&self) -> Result<(), Error> {
        self.inner.unmount()
    }
    pub fn metadata(&self, path: &[u8]) -> Result<Metadata, Error> {
        self.inner.metadata(path)
    }
    pub fn read_dir(&self, path: &[u8]) -> Result<Vec<DirEntry>, Error> {
        self.inner.read_dir(path)
    }
    pub fn mkdir(&self, path: &[u8]) -> Result<(), Error> {
        self.mkdir_with_permissions(path, 0o755)
    }
    pub fn mkdir_with_permissions(&self, path: &[u8], permissions: u16) -> Result<(), Error> {
        self.inner.mkdir_with_permissions(path, permissions)
    }
    /// Creates a socket node and returns its stable inode identity.
    pub fn create_socket(
        &self,
        path: &[u8],
        permissions: u16,
        owner: crate::CreateOwner<'_>,
    ) -> Result<Metadata, Error> {
        self.inner
            .create_socket(path, permissions, owner)?
            .metadata()
    }

    pub fn unlink(&self, path: &[u8]) -> Result<(), Error> {
        self.inner.unlink(path)
    }
    pub fn rename(&self, source: &[u8], target: &[u8]) -> Result<(), Error> {
        self.inner.rename(source, target)
    }
    pub fn hard_link(&self, source: &[u8], target: &[u8]) -> Result<(), Error> {
        self.inner.hard_link(source, target)
    }
    pub fn symlink(&self, target: &[u8], path: &[u8]) -> Result<(), Error> {
        self.inner.symlink(target, path)
    }
    pub fn read_link(&self, path: &[u8]) -> Result<Vec<u8>, Error> {
        self.inner.read_link(path)
    }
    pub fn open_bytes(&self, path: &[u8]) -> Result<File, Error> {
        Ok(File {
            inner: self.inner.open_node(path, false, false)?,
        })
    }
    pub fn open_directory(&self, path: &[u8]) -> Result<File, Error> {
        Ok(File {
            inner: self.inner.open_node(path, true, false)?,
        })
    }
    pub fn open_path(&self, path: &[u8]) -> Result<File, Error> {
        Ok(File {
            inner: self.inner.open_node(path, false, true)?,
        })
    }
    /// Creates a regular inode held by its open session without a directory entry.
    pub fn create_anonymous(&self, permissions: u16, uid: u32, gid: u32) -> Result<File, Error> {
        Ok(File {
            inner: self.inner.create_anonymous(permissions, uid, gid)?,
        })
    }

    pub fn create(&self, path: &[u8]) -> Result<File, Error> {
        self.create_with_permissions(path, 0o644)
    }
    pub fn create_with_permissions(&self, path: &[u8], permissions: u16) -> Result<File, Error> {
        Ok(File {
            inner: self.inner.create_file(path, permissions)?,
        })
    }
}

impl File {
    pub fn statistics(&self) -> Result<Statistics, Error> {
        self.inner.statistics()
    }
    pub fn path(&self) -> Result<Vec<u8>, Error> {
        self.inner.path()
    }
    pub fn check_writable(&self) -> Result<(), Error> {
        self.inner.check_writable()
    }
    pub fn read_dir(&self) -> Result<Vec<DirEntry>, Error> {
        self.inner.read_dir()
    }
    pub fn metadata(&self) -> Result<Metadata, Error> {
        self.inner.metadata()
    }
    pub fn parent_metadata(&self) -> Result<Option<Metadata>, Error> {
        self.inner.parent_metadata()
    }
    pub fn set_attributes(&self, attributes: Attributes) -> Result<(), Error> {
        self.inner.set_attributes(attributes)
    }
    pub fn append(&self, bytes: &[u8]) -> Result<(usize, usize), Error> {
        self.inner.append(bytes)
    }
    pub fn fsync(&self) -> Result<(), Error> {
        self.inner.fsync()
    }
    pub fn write_at(&self, offset: usize, bytes: &[u8]) -> Result<usize, Error> {
        self.inner.write_at(offset, bytes)
    }
    pub fn truncate(&self, size: usize) -> Result<(), Error> {
        self.inner.truncate(size)
    }
}
impl ReadAt for File {
    fn len(&self) -> usize {
        self.inner.len()
    }
    fn read_at(&self, offset: usize, output: &mut [u8]) -> Result<usize, Error> {
        self.inner.read_at(offset, output)
    }
}

impl Backend for Tmpfs {
    fn inode_mount(&self) -> Option<u64> {
        Some(self.inner.mount_id())
    }

    fn open_inode(&self, inode: u64) -> Result<Box<dyn BackendFile>, Error> {
        Ok(Box::new(File {
            inner: self.inner.open_inode(inode)?,
        }))
    }
    fn create_special(
        &self,
        path: &[u8],
        mode: u16,
        rdev: u32,
        owner: crate::CreateOwner<'_>,
    ) -> Result<(), Error> {
        self.inner.create_special(path, mode, rdev, owner)
    }
    fn open_path(&self, path: &[u8]) -> Result<Box<dyn crate::backend::File>, Error> {
        Tmpfs::open_path(self, path).map(|file| Box::new(file) as Box<dyn crate::backend::File>)
    }

    fn statistics(&self) -> Result<Statistics, Error> {
        Tmpfs::statistics(self)
    }

    fn busy(&self) -> bool {
        self.inner.busy()
    }

    fn unmount(&self) -> Result<(), Error> {
        Tmpfs::unmount(self)
    }

    fn reconfigure_tmpfs(
        &self,
        capacity: Option<usize>,
        read_only: Option<bool>,
        prepare: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.inner.reconfigure(
            capacity.map(|capacity| {
                if capacity == 0 {
                    DEFAULT_CAPACITY
                } else {
                    capacity
                }
            }),
            read_only,
            prepare,
        )
    }

    fn remount_read_only(
        &self,
        read_only: bool,
        prepare: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.inner.remount_read_only(read_only, prepare)
    }

    fn open_bytes(&self, path: &[u8]) -> Result<Box<dyn crate::backend::File>, Error> {
        Tmpfs::open_bytes(self, path).map(|file| Box::new(file) as Box<dyn crate::backend::File>)
    }

    fn open_directory(&self, path: &[u8]) -> Result<Box<dyn crate::backend::File>, Error> {
        Tmpfs::open_directory(self, path)
            .map(|file| Box::new(file) as Box<dyn crate::backend::File>)
    }

    fn create_with_permissions(
        &self,
        path: &[u8],
        permissions: u16,
    ) -> Result<Box<dyn crate::backend::File>, Error> {
        Tmpfs::create_with_permissions(self, path, permissions)
            .map(|file| Box::new(file) as Box<dyn crate::backend::File>)
    }

    fn create_with_owner(
        &self,
        path: &[u8],
        permissions: u16,
        owner: Option<crate::CreateOwner<'_>>,
        timestamp: Option<crate::Timestamp>,
    ) -> Result<Box<dyn crate::backend::File>, Error> {
        Ok(Box::new(File {
            inner: self
                .inner
                .create_file_with_owner(path, permissions, owner, timestamp)?,
        }))
    }

    fn create_socket(
        &self,
        path: &[u8],
        permissions: u16,
        owner: crate::CreateOwner<'_>,
    ) -> Result<Box<dyn crate::backend::File>, Error> {
        self.inner.create_socket(path, permissions, owner)
    }

    fn metadata(&self, path: &[u8]) -> Result<Metadata, Error> {
        Tmpfs::metadata(self, path)
    }

    fn hard_link(&self, source: &[u8], target: &[u8]) -> Result<(), Error> {
        Tmpfs::hard_link(self, source, target)
    }

    fn symlink(&self, target: &[u8], path: &[u8]) -> Result<(), Error> {
        Tmpfs::symlink(self, target, path)
    }

    fn read_link(&self, path: &[u8]) -> Result<Vec<u8>, Error> {
        Tmpfs::read_link(self, path)
    }

    fn mkdir_with_permissions(&self, path: &[u8], permissions: u16) -> Result<(), Error> {
        Tmpfs::mkdir_with_permissions(self, path, permissions)
    }

    fn mkdir_with_owner(
        &self,
        path: &[u8],
        permissions: u16,
        owner: Option<crate::CreateOwner<'_>>,
    ) -> Result<(), Error> {
        self.inner.mkdir_with_owner(path, permissions, owner)
    }

    fn unlink(&self, path: &[u8]) -> Result<(), Error> {
        Tmpfs::unlink(self, path)
    }

    fn rename(&self, source: &[u8], target: &[u8]) -> Result<(), Error> {
        Tmpfs::rename(self, source, target)
    }

    fn read_dir(&self, path: &[u8]) -> Result<Vec<DirEntry>, Error> {
        Tmpfs::read_dir(self, path)
    }
}

impl crate::backend::File for File {
    fn punch_hole(&self, offset: usize, end: usize) -> Result<(), Error> {
        self.inner.punch_hole(offset, end)
    }

    fn allocate_range(&self, offset: usize, end: usize, keep_size: bool) -> Result<(), Error> {
        self.inner.allocate_range(offset, end, keep_size)
    }

    fn prepare_write(&self, offset: usize, length: usize) -> Result<(), Error> {
        self.inner.prepare_write(offset, length)
    }
    fn shared_content(&self) -> Option<Rc<RefCell<Content>>> {
        self.inner.shared_content()
    }
    fn statistics(&self) -> Result<Statistics, Error> {
        File::statistics(self)
    }

    fn path(&self) -> Result<Vec<u8>, Error> {
        File::path(self)
    }

    fn check_writable(&self) -> Result<(), Error> {
        File::check_writable(self)
    }

    fn read_dir(&self) -> Result<Vec<DirEntry>, Error> {
        File::read_dir(self)
    }

    fn metadata(&self) -> Result<Metadata, Error> {
        File::metadata(self)
    }

    fn parent_metadata(&self) -> Result<Option<Metadata>, Error> {
        File::parent_metadata(self)
    }

    fn set_attributes(&self, attributes: Attributes) -> Result<(), Error> {
        File::set_attributes(self, attributes)
    }

    fn xattr(
        &self,
        owner: crate::CreateOwner<'_>,
        operation: crate::Xattr<'_>,
        changed: Option<crate::Timestamp>,
    ) -> Result<Vec<u8>, Error> {
        self.inner.xattr(owner, operation, changed)
    }

    fn append(&self, bytes: &[u8]) -> Result<(usize, usize), Error> {
        File::append(self, bytes)
    }

    fn fsync(&self) -> Result<(), Error> {
        File::fsync(self)
    }

    fn write_at(&self, offset: usize, bytes: &[u8]) -> Result<usize, Error> {
        File::write_at(self, offset, bytes)
    }

    fn truncate(&self, size: usize) -> Result<(), Error> {
        File::truncate(self, size)
    }
}
