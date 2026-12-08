// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Shared inode and capacity management for in-memory filesystems.
//!
//! The volume owns the inode map, directory entries, metadata, link and session
//! accounting. A backend supplies file contents through [`FileData`], which also decides
//! how bytes are charged against the volume limit and whether blocks can be mapped.

use crate::{Error, ReadAt, Statistics, Timestamp};
use alloc::{collections::BTreeMap, rc::Rc, vec::Vec};
use core::cell::RefCell;
use runtime::{Handle, Memory};

pub(crate) const BLOCK_SIZE: u64 = 4096;
pub(crate) const MAX_FILE_SIZE: u64 = i64::MAX as u64;
const DEFAULT_LIMIT: usize = (i64::MAX as usize) & !4095;
const NAME_LENGTH: u64 = 255;
const ROOT_INODE: u64 = 1;

type InodeRef<F> = Rc<RefCell<Inode<F>>>;

/// Allocation state available to [`FileData`] operations.
pub(crate) struct Context<'a> {
    pub used: &'a mut usize,
    pub limit: usize,
    retired: &'a mut Vec<Retired>,
}

/// A block that a client may still reference after its file stopped accounting for it.
struct Retired {
    frames: RetiredFrames,
    bytes: usize,
}

enum RetiredFrames {
    Exclusive(Handle<Memory>),
    Shared(crate::content::Retained),
}

impl Context<'_> {
    pub(crate) fn reserve(&mut self, bytes: usize) -> Result<(), Error> {
        self.reclaim();
        if self
            .used
            .checked_add(bytes)
            .is_none_or(|used| used > self.limit)
        {
            return Err(Error::NoSpace);
        }
        *self.used += bytes;
        Ok(())
    }

    pub(crate) fn release(&mut self, bytes: usize) {
        *self.used = self.used.saturating_sub(bytes);
    }

    /// Keeps a block charged after its file dropped it while a client may still map it.
    pub(crate) fn retire(&mut self, frames: Handle<Memory>, bytes: usize) {
        self.retired.push(Retired {
            frames: RetiredFrames::Exclusive(frames),
            bytes,
        });
    }

    pub(crate) fn retire_page(&mut self, frames: crate::content::Retained, bytes: usize) {
        self.retired.push(Retired {
            frames: RetiredFrames::Shared(frames),
            bytes,
        });
    }

    /// Releases retired blocks after the last client reference and mapping are gone.
    fn reclaim(&mut self) {
        let mut index = 0;
        while index < self.retired.len() {
            let unused = match &self.retired[index].frames {
                RetiredFrames::Exclusive(frames) => frames
                    .state()
                    .is_ok_and(|state| state.handle_owners == 1 && state.mappings == 0),
                RetiredFrames::Shared(frames) => frames.in_use().is_ok_and(|in_use| !in_use),
            };
            if unused {
                let retired = self.retired.swap_remove(index);
                self.release(retired.bytes);
            } else {
                index += 1;
            }
        }
    }
}

/// File contents of an in-memory volume.
pub(crate) trait FileData: Sized {
    const MAGIC: u64;
    type Config: Copy;
    const DIRECTORY_SIZE: u64 = BLOCK_SIZE;
    const SYMLINK_LIMIT: usize = BLOCK_SIZE as usize - 1;

    fn symlink_charge(size: usize) -> usize {
        size
    }

    fn inode_counts(linked: u64, _retained: u64) -> (u64, u64) {
        let files: u64 = 1 << 20;
        (files, files.saturating_sub(linked))
    }

    fn has_writable_grants(&self) -> Result<bool, Error> {
        Ok(false)
    }

    fn blocks(&self) -> u64 {
        self.size().div_ceil(512)
    }

    fn new(config: Self::Config) -> Self;

    fn size(&self) -> u64;

    /// Bytes charged against the volume limit.
    fn data_size(&self) -> usize;

    fn write(
        &mut self,
        context: &mut Context<'_>,
        offset: u64,
        input: &[u8],
    ) -> Result<usize, Error>;

    fn reserve(&mut self, _context: &mut Context<'_>, _end: usize) -> Result<(), Error> {
        Err(Error::Unsupported)
    }

    fn allocate_range(
        &mut self,
        _context: &mut Context<'_>,
        _offset: usize,
        _end: usize,
        _keep_size: bool,
    ) -> Result<(), Error> {
        Err(Error::Unsupported)
    }

    fn punch_hole(&mut self, _offset: usize, _end: usize) -> Result<(), Error> {
        Err(Error::Unsupported)
    }

    fn truncate(&mut self, context: &mut Context<'_>, size: u64) -> Result<(), Error>;

    /// Drops the contents after the last name and session are gone.
    ///
    /// A backend that handed frames to a client must retire blocks that may still be
    /// mapped instead of refunding them immediately.
    fn release(&mut self, context: &mut Context<'_>) {
        context.release(self.data_size());
    }

    fn read(&self, offset: u64, output: &mut [u8]) -> Result<usize, Error>;

    /// Materializes the block that contains `offset` and returns a handle for mapping it.
    fn map(&mut self, _context: &mut Context<'_>, _offset: u64) -> Result<Handle<Memory>, Error> {
        Err(Error::Unsupported)
    }

    fn shared_content(&self) -> Option<Rc<RefCell<crate::content::Content>>> {
        None
    }

    /// Huge page size exposed to the file client, or zero for byte-addressed files.
    fn hugepage_size() -> u64 {
        0
    }
}

pub(crate) struct MemoryVolume<F: FileData> {
    volume: Rc<RefCell<Volume<F>>>,
}

pub(crate) struct MemoryFile<F: FileData> {
    volume: Rc<RefCell<Volume<F>>>,
    inode: InodeRef<F>,
}

struct Volume<F: FileData> {
    device: u64,
    mount: u64,
    read_only: bool,
    inodes: BTreeMap<u64, InodeRef<F>>,
    next_inode: u64,
    used: usize,
    limit: usize,
    config: F::Config,
    retired: Vec<Retired>,
}

struct Inode<F: FileData> {
    number: u64,
    parent: u64,
    content: Content<F>,
    permissions: u16,
    uid: u32,
    gid: u32,
    links: u32,
    sessions: u32,
    accessed: Timestamp,
    modified: Timestamp,
    changed: Timestamp,
    birth: Timestamp,
    xattrs: BTreeMap<Vec<u8>, Vec<u8>>,
    xattr_bytes: usize,
}

enum Content<F: FileData> {
    File(F),
    Directory(BTreeMap<Vec<u8>, u64>),
    Symlink(Vec<u8>),
    Socket,
    Fifo,
    Device { block: bool, rdev: u32 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    File,
    Directory,
    Symlink,
    Socket,
    Fifo,
    Device(bool, u32),
}

impl<F: FileData> Content<F> {
    fn kind(&self) -> Kind {
        match self {
            Self::File(_) => Kind::File,
            Self::Directory(_) => Kind::Directory,
            Self::Symlink(_) => Kind::Symlink,
            Self::Socket => Kind::Socket,
            Self::Fifo => Kind::Fifo,
            Self::Device { block, rdev } => Kind::Device(*block, *rdev),
        }
    }

    fn size(&self) -> u64 {
        match self {
            Self::File(file) => file.size(),
            Self::Symlink(target) => target.len() as u64,
            Self::Directory(_) => F::DIRECTORY_SIZE,
            Self::Socket | Self::Fifo | Self::Device { .. } => 0,
        }
    }
}

impl<F: FileData> Inode<F> {
    fn new(number: u64, parent: u64, content: Content<F>, permissions: u16, links: u32) -> Self {
        Self {
            number,
            parent,
            content,
            permissions,
            uid: 0,
            gid: 0,
            links,
            sessions: 0,
            accessed: Timestamp::default(),
            modified: Timestamp::default(),
            changed: Timestamp::default(),
            birth: Timestamp::default(),
            xattrs: BTreeMap::new(),
            xattr_bytes: 0,
        }
    }

    fn kind(&self) -> Kind {
        self.content.kind()
    }

    fn metadata(&self, device: u64, mount: u64) -> crate::Metadata {
        let size = self.content.size();
        crate::Metadata {
            device,
            rdev: match self.content {
                Content::Device { rdev, .. } => u64::from(rdev),
                _ => 0,
            },
            mount,
            inode: self.number,
            size,
            blocks: match &self.content {
                Content::File(file) => file.blocks(),
                Content::Symlink(target) => (F::symlink_charge(target.len()) as u64).div_ceil(512),
                Content::Directory(_) => F::DIRECTORY_SIZE.div_ceil(512),
                Content::Socket | Content::Fifo | Content::Device { .. } => 0,
            },
            links: self.links,
            mode: file_type(self.kind()) | u32::from(self.permissions),
            uid: self.uid,
            gid: self.gid,
            accessed: self.accessed,
            modified: self.modified,
            changed: self.changed,
            birth: self.birth,
        }
    }
}

impl<F: FileData> MemoryVolume<F> {
    pub(crate) fn new(config: F::Config) -> Result<Self, Error> {
        Self::with_capacity(config, DEFAULT_LIMIT)
    }

    pub(crate) fn with_capacity(config: F::Config, limit: usize) -> Result<Self, Error> {
        if limit < BLOCK_SIZE as usize || !limit.is_multiple_of(BLOCK_SIZE as usize) {
            return Err(Error::InvalidRequest);
        }
        let device = crate::metadata::device_identity()?;
        let mount = crate::metadata::mount_identity()?;
        let mut inodes = BTreeMap::new();
        inodes.insert(
            ROOT_INODE,
            Rc::new(RefCell::new(Inode::new(
                ROOT_INODE,
                ROOT_INODE,
                Content::Directory(BTreeMap::new()),
                0o755,
                2,
            ))),
        );
        Ok(Self {
            volume: Rc::new(RefCell::new(Volume {
                device,
                mount,
                read_only: false,
                inodes,
                next_inode: ROOT_INODE + 1,
                used: 0,
                limit,
                config,
                retired: Vec::new(),
            })),
        })
    }

    pub(crate) fn remount_read_only(
        &self,
        read_only: bool,
        prepare: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let volume = self.volume.borrow();
        if read_only && !volume.read_only {
            for inode in volume.inodes.values() {
                let inode = inode.borrow();
                if inode.links == 0
                    || matches!(&inode.content, Content::File(file) if file.has_writable_grants()?)
                {
                    return Err(Error::Busy);
                }
            }
        }
        let changing_to_read_only = read_only && !volume.read_only;
        drop(volume);
        if changing_to_read_only {
            prepare()?;
        }
        self.volume.borrow_mut().read_only = read_only;
        Ok(())
    }

    pub(crate) fn reconfigure(
        &self,
        capacity: Option<usize>,
        read_only: Option<bool>,
        prepare: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<(), Error> {
        if let Some(capacity) = capacity {
            let mut volume = self.volume.borrow_mut();
            if !capacity.is_multiple_of(BLOCK_SIZE as usize) || capacity < BLOCK_SIZE as usize {
                return Err(Error::InvalidRequest);
            }
            volume.reclaim_retired();
            if capacity < volume.used {
                return Err(Error::InvalidRequest);
            }
        }
        if let Some(read_only) = read_only {
            self.remount_read_only(read_only, prepare)?;
        }
        if let Some(capacity) = capacity {
            self.volume.borrow_mut().limit = capacity;
        }
        Ok(())
    }

    pub(crate) fn open_node(
        &self,
        path: &[u8],
        directory: bool,
        path_only: bool,
    ) -> Result<MemoryFile<F>, Error> {
        let volume = self.volume.borrow();
        let number = volume.lookup(path)?;
        let inode = volume.inode(number)?;
        let kind = inode.borrow().kind();
        match (kind, directory) {
            (Kind::Directory, true) | (Kind::File, false) => {}
            (Kind::Symlink | Kind::Socket | Kind::Fifo | Kind::Device(..), false) if path_only => {}
            (Kind::Directory, false) => return Err(Error::IsDirectory),
            (_, true) => return Err(Error::NotDirectory),
            (Kind::Symlink, false) => return Err(Error::InvalidRequest),
            (Kind::Socket | Kind::Fifo | Kind::Device(..), false) => {
                return Err(Error::Unavailable);
            }
        }
        self.retain_inode(inode)
    }

    pub(crate) fn open_inode(&self, number: u64) -> Result<MemoryFile<F>, Error> {
        let inode = self.volume.borrow().inode(number)?;
        let valid = {
            let inode = inode.borrow();
            inode.links != 0 && matches!(inode.kind(), Kind::File | Kind::Directory | Kind::Symlink)
        };
        if !valid {
            return Err(Error::NotFound);
        }
        self.retain_inode(inode)
    }

    pub(crate) fn mount_id(&self) -> u64 {
        self.volume.borrow().mount
    }

    fn retain_inode(&self, inode: InodeRef<F>) -> Result<MemoryFile<F>, Error> {
        let mut entry = inode.borrow_mut();
        entry.sessions = entry.sessions.checked_add(1).ok_or(Error::NoSpace)?;
        drop(entry);
        Ok(MemoryFile {
            volume: Rc::clone(&self.volume),
            inode,
        })
    }

    pub(crate) fn create_anonymous(
        &self,
        permissions: u16,
        uid: u32,
        gid: u32,
    ) -> Result<MemoryFile<F>, Error> {
        validate_permissions(permissions)?;
        let mut volume = self.volume.borrow_mut();
        volume.check_writable()?;
        let number = volume.next_inode;
        volume.next_inode = number.checked_add(1).ok_or(Error::NoSpace)?;
        let mut inode = Inode::new(
            number,
            ROOT_INODE,
            Content::File(F::new(volume.config)),
            permissions,
            0,
        );
        inode.uid = uid;
        inode.gid = gid;
        inode.sessions = 1;
        let inode = Rc::new(RefCell::new(inode));
        volume.inodes.insert(number, Rc::clone(&inode));
        Ok(MemoryFile {
            volume: Rc::clone(&self.volume),
            inode,
        })
    }

    pub(crate) fn create_file(
        &self,
        path: &[u8],
        permissions: u16,
    ) -> Result<MemoryFile<F>, Error> {
        self.create_file_with_owner(path, permissions, None, None)
    }

    pub(crate) fn create_file_with_owner(
        &self,
        path: &[u8],
        permissions: u16,
        owner: Option<crate::CreateOwner<'_>>,
        timestamp: Option<Timestamp>,
    ) -> Result<MemoryFile<F>, Error> {
        validate_permissions(permissions)?;
        self.volume
            .borrow_mut()
            .create_node(path, Kind::File, permissions, owner, timestamp)?;
        self.open_node(path, false, false)
    }
}

impl<F: FileData> MemoryFile<F> {
    pub(crate) fn xattr(
        &self,
        owner: crate::CreateOwner<'_>,
        operation: crate::Xattr<'_>,
        changed: Option<Timestamp>,
    ) -> Result<Vec<u8>, Error> {
        use crate::{Xattr, XattrMode};

        operation.validate()?;
        let mut volume = self.volume.borrow_mut();
        if operation.mutates() {
            volume.check_writable()?;
        }
        let mut inode = self.inode.borrow_mut();
        crate::xattr::permit(
            operation,
            owner,
            inode.metadata(volume.device, volume.mount),
        )?;
        match operation {
            Xattr::Get(name) => {
                return inode.xattrs.get(name).cloned().ok_or(Error::NoAttribute);
            }
            Xattr::List => return crate::xattr::list(&inode.xattrs, owner),
            Xattr::Set { name, value, mode } => {
                let old = inode
                    .xattrs
                    .get(name)
                    .map(|value| xattr_charge(name, value));
                match mode {
                    XattrMode::Create if old.is_some() => return Err(Error::AlreadyExists),
                    XattrMode::Replace if old.is_none() => return Err(Error::NoAttribute),
                    _ => {}
                }
                let old = old.unwrap_or(0);
                let charge = xattr_charge(name, value);
                let mut context = volume.context();
                context.reserve(charge.saturating_sub(old))?;
                context.release(old.saturating_sub(charge));
                inode.xattr_bytes = inode.xattr_bytes - old + charge;
                inode.xattrs.insert(name.to_vec(), value.to_vec());
            }
            Xattr::Remove(name) => {
                let value = inode.xattrs.remove(name).ok_or(Error::NoAttribute)?;
                let charge = xattr_charge(name, &value);
                volume.context().release(charge);
                inode.xattr_bytes -= charge;
            }
        }
        if let Some(time) = changed {
            inode.changed = time;
        }
        Ok(Vec::new())
    }
}

fn xattr_charge(name: &[u8], value: &[u8]) -> usize {
    size_of::<(Vec<u8>, Vec<u8>)>() + name.len() + value.len()
}

impl<F: FileData> Volume<F> {
    fn check_writable(&self) -> Result<(), Error> {
        if self.read_only {
            Err(Error::ReadOnly)
        } else {
            Ok(())
        }
    }

    fn create_node(
        &mut self,
        path: &[u8],
        kind: Kind,
        permissions: u16,
        owner: Option<crate::CreateOwner<'_>>,
        timestamp: Option<Timestamp>,
    ) -> Result<u64, Error> {
        self.check_writable()?;
        let directory = kind == Kind::Directory;
        let (parent_number, name) = self.parent(path)?;
        let parent = self.inode(parent_number)?;
        self.check_absent(&parent, &name)?;
        let mut parent = parent.borrow_mut();
        let (permissions, uid, gid) = crate::open::creation_metadata(
            permissions,
            directory,
            owner,
            parent.permissions,
            parent.gid,
        );
        let links_after_create = parent
            .links
            .checked_add(u32::from(directory))
            .ok_or(Error::NoSpace)?;
        let Content::Directory(entries) = &mut parent.content else {
            return Err(Error::NotDirectory);
        };
        let number = self.next_inode;
        self.next_inode = number.checked_add(1).ok_or(Error::NoSpace)?;
        let content = match kind {
            Kind::Directory => Content::Directory(BTreeMap::new()),
            Kind::File => Content::File(F::new(self.config)),
            Kind::Socket => Content::Socket,
            Kind::Fifo => Content::Fifo,
            Kind::Device(block, rdev) => Content::Device { block, rdev },
            Kind::Symlink => unreachable!(),
        };
        let links = if directory { 2 } else { 1 };
        let mut inode = Inode::new(number, parent_number, content, permissions, links);
        inode.uid = uid;
        inode.gid = gid;
        if let Some(time) = timestamp {
            inode.accessed = time;
            inode.modified = time;
            inode.changed = time;
            inode.birth = time;
        }
        self.inodes.insert(number, Rc::new(RefCell::new(inode)));
        entries.insert(name, number);
        parent.links = links_after_create;
        Ok(number)
    }

    fn check_absent(&self, parent: &InodeRef<F>, name: &[u8]) -> Result<(), Error> {
        let parent = parent.borrow();
        let Content::Directory(entries) = &parent.content else {
            return Err(Error::NotDirectory);
        };
        if entries.contains_key(name) {
            return Err(Error::AlreadyExists);
        }
        Ok(())
    }

    fn unlink_path(&mut self, path: &[u8]) -> Result<(), Error> {
        self.check_writable()?;
        let (parent_number, name) = self.parent(path)?;
        let parent = self.inode(parent_number)?;
        let number = {
            let parent = parent.borrow();
            let Content::Directory(entries) = &parent.content else {
                return Err(Error::NotDirectory);
            };
            *entries.get(&name).ok_or(Error::NotFound)?
        };
        let inode = self.inode(number)?;
        self.check_removable(&inode)?;
        let mut parent = parent.borrow_mut();
        let Content::Directory(entries) = &mut parent.content else {
            return Err(Error::NotDirectory);
        };
        entries.remove(&name);
        if inode.borrow().kind() == Kind::Directory {
            parent.links = parent.links.checked_sub(1).ok_or(Error::InvalidData)?;
        }
        drop(parent);
        self.remove_inode_or_link(&inode);
        Ok(())
    }

    fn check_removable(&self, inode: &InodeRef<F>) -> Result<(), Error> {
        let inode = inode.borrow();
        let Content::Directory(entries) = &inode.content else {
            return Ok(());
        };
        if entries.is_empty() {
            Ok(())
        } else {
            Err(Error::NotEmpty)
        }
    }

    fn rename_path(&mut self, source: &[u8], target: &[u8]) -> Result<(), Error> {
        self.check_writable()?;
        let source_path = crate::path::normalize(source)?;
        let target_path = crate::path::normalize(target)?;
        let (old_parent_number, old_name) = self.parent(source)?;
        let (new_parent_number, new_name) = self.parent(target)?;
        let old_parent = self.inode(old_parent_number)?;
        let new_parent = self.inode(new_parent_number)?;
        let number = {
            let old_parent = old_parent.borrow();
            let Content::Directory(entries) = &old_parent.content else {
                return Err(Error::NotDirectory);
            };
            *entries.get(&old_name).ok_or(Error::NotFound)?
        };
        if source_path == target_path {
            return Ok(());
        }
        let inode = self.inode(number)?;
        let directory = inode.borrow().kind() == Kind::Directory;
        if directory
            && target_path.starts_with(&source_path)
            && target_path.get(source_path.len()) == Some(&b'/')
        {
            return Err(Error::InvalidRequest);
        }
        let replacement = {
            let new_parent = new_parent.borrow();
            let Content::Directory(entries) = &new_parent.content else {
                return Err(Error::NotDirectory);
            };
            entries.get(&new_name).copied()
        };
        if replacement == Some(number) {
            return Ok(());
        }
        let replaced = replacement.map(|other| self.inode(other)).transpose()?;
        let replaced_directory = replaced
            .as_ref()
            .is_some_and(|inode| inode.borrow().kind() == Kind::Directory);
        if let Some(replaced) = &replaced {
            if replaced_directory != directory {
                return Err(if directory {
                    Error::NotDirectory
                } else {
                    Error::IsDirectory
                });
            }
            self.check_removable(replaced)?;
        }
        let old_links = old_parent.borrow().links;
        let new_links = new_parent.borrow().links;
        if old_parent_number == new_parent_number {
            let links = new_links
                .checked_sub(u32::from(replaced_directory))
                .ok_or(Error::InvalidData)?;
            let mut parent = old_parent.borrow_mut();
            {
                let Content::Directory(entries) = &mut parent.content else {
                    return Err(Error::NotDirectory);
                };
                entries.remove(&old_name);
                entries.remove(&new_name);
                entries.insert(new_name.clone(), number);
            }
            parent.links = links;
        } else {
            let old_links = old_links
                .checked_sub(u32::from(directory))
                .ok_or(Error::InvalidData)?;
            let new_links = new_links
                .checked_add(u32::from(directory))
                .and_then(|links| links.checked_sub(u32::from(replaced_directory)))
                .ok_or(Error::NoSpace)?;
            {
                let mut parent = old_parent.borrow_mut();
                let Content::Directory(entries) = &mut parent.content else {
                    return Err(Error::NotDirectory);
                };
                entries.remove(&old_name);
                parent.links = old_links;
            }
            let mut parent = new_parent.borrow_mut();
            {
                let Content::Directory(entries) = &mut parent.content else {
                    return Err(Error::NotDirectory);
                };
                entries.remove(&new_name);
                entries.insert(new_name, number);
            }
            parent.links = new_links;
        }
        inode.borrow_mut().parent = new_parent_number;
        if let Some(replaced) = replaced {
            self.remove_inode_or_link(&replaced);
        }
        Ok(())
    }

    fn remove_inode_or_link(&mut self, inode: &InodeRef<F>) {
        let orphaned = {
            let mut inode = inode.borrow_mut();
            inode.links = if inode.kind() == Kind::Directory {
                0
            } else {
                inode.links.saturating_sub(1)
            };
            inode.links == 0 && inode.sessions == 0
        };
        if orphaned {
            self.remove_inode(inode);
        }
    }

    /// Releases an unlinked inode after its last session closes.
    fn close(&mut self, inode: &InodeRef<F>) {
        let orphaned = {
            let mut inode = inode.borrow_mut();
            inode.sessions = inode.sessions.saturating_sub(1);
            inode.links == 0 && inode.sessions == 0
        };
        if orphaned {
            self.remove_inode(inode);
        }
    }

    fn remove_inode(&mut self, inode: &InodeRef<F>) {
        let number = inode.borrow().number;
        self.inodes.remove(&number);
        self.release(inode);
    }

    fn release(&mut self, inode: &InodeRef<F>) {
        let mut context = self.context();
        let mut inode = inode.borrow_mut();
        let bytes = match &mut inode.content {
            Content::File(file) => {
                file.release(&mut context);
                0
            }
            Content::Symlink(target) => F::symlink_charge(target.len()),
            Content::Directory(_) | Content::Socket | Content::Fifo | Content::Device { .. } => 0,
        };
        context.release(bytes + inode.xattr_bytes);
    }

    fn hard_link_path(&mut self, source: &[u8], target: &[u8]) -> Result<(), Error> {
        self.check_writable()?;
        let number = self.lookup(source)?;
        let inode = self.inode(number)?;
        if inode.borrow().kind() == Kind::Directory {
            return Err(Error::IsDirectory);
        }
        let (parent_number, name) = self.parent(target)?;
        let parent = self.inode(parent_number)?;
        self.check_absent(&parent, &name)?;
        {
            let mut inode = inode.borrow_mut();
            inode.links = inode.links.checked_add(1).ok_or(Error::NoSpace)?;
        }
        let mut parent = parent.borrow_mut();
        let Content::Directory(entries) = &mut parent.content else {
            return Err(Error::NotDirectory);
        };
        entries.insert(name, number);
        Ok(())
    }

    fn symlink_path(&mut self, target: &[u8], path: &[u8]) -> Result<(), Error> {
        self.check_writable()?;
        if target.is_empty() || target.len() > F::SYMLINK_LIMIT || target.contains(&0) {
            return Err(Error::InvalidRequest);
        }
        let charge = F::symlink_charge(target.len());
        if self
            .used
            .checked_add(charge)
            .is_none_or(|used| used > self.limit)
        {
            return Err(Error::NoSpace);
        }
        let (parent_number, name) = self.parent(path)?;
        let parent = self.inode(parent_number)?;
        self.check_absent(&parent, &name)?;
        let number = self.next_inode;
        self.next_inode = number.checked_add(1).ok_or(Error::NoSpace)?;
        self.inodes.insert(
            number,
            Rc::new(RefCell::new(Inode::new(
                number,
                parent_number,
                Content::Symlink(target.to_vec()),
                0o777,
                1,
            ))),
        );
        self.used += charge;
        let mut parent = parent.borrow_mut();
        let Content::Directory(entries) = &mut parent.content else {
            return Err(Error::NotDirectory);
        };
        entries.insert(name, number);
        Ok(())
    }

    fn read_link_path(&self, path: &[u8]) -> Result<Vec<u8>, Error> {
        let number = self.lookup(path)?;
        let inode = self.inode(number)?;
        let inode = inode.borrow();
        let Content::Symlink(target) = &inode.content else {
            return Err(Error::InvalidRequest);
        };
        Ok(target.clone())
    }

    fn read_dir_path(&self, path: &[u8]) -> Result<Vec<crate::DirEntry>, Error> {
        let number = self.lookup(path)?;
        let inode = self.inode(number)?;
        let inode = inode.borrow();
        let Content::Directory(entries) = &inode.content else {
            return Err(Error::NotDirectory);
        };
        let mut result = Vec::with_capacity(entries.len());
        for (name, number) in entries {
            result.push(crate::DirEntry {
                name: name.clone(),
                inode: *number,
                kind: entry_type(self.kind(*number)?),
            });
        }
        Ok(result)
    }

    fn set_attributes_of(
        &mut self,
        inode: &InodeRef<F>,
        attributes: crate::Attributes,
    ) -> Result<(), Error> {
        self.check_writable()?;
        attributes.validate()?;
        let mut inode = inode.borrow_mut();
        inode.permissions = attributes.permissions as u16;
        inode.uid = attributes.uid;
        inode.gid = attributes.gid;
        inode.accessed = attributes.accessed;
        inode.modified = attributes.modified;
        inode.changed = attributes.changed;
        Ok(())
    }

    fn write(&mut self, inode: &InodeRef<F>, offset: usize, input: &[u8]) -> Result<usize, Error> {
        self.check_writable()?;
        let mut inode = inode.borrow_mut();
        let Content::File(file) = &mut inode.content else {
            return Err(if inode.kind() == Kind::Directory {
                Error::IsDirectory
            } else {
                Error::InvalidRequest
            });
        };
        let mut context = self.context();
        file.write(&mut context, offset as u64, input)
    }

    fn truncate_inode(&mut self, inode: &InodeRef<F>, size: usize) -> Result<(), Error> {
        self.check_writable()?;
        if size as u64 > MAX_FILE_SIZE {
            return Err(Error::FileTooLarge);
        }
        let mut inode = inode.borrow_mut();
        let Content::File(file) = &mut inode.content else {
            return Err(if inode.kind() == Kind::Directory {
                Error::IsDirectory
            } else {
                Error::InvalidRequest
            });
        };
        let mut context = self.context();
        file.truncate(&mut context, size as u64)
    }

    fn read_inode(
        &self,
        inode: &InodeRef<F>,
        offset: usize,
        output: &mut [u8],
    ) -> Result<usize, Error> {
        let inode = inode.borrow();
        match &inode.content {
            Content::File(file) => file.read(offset as u64, output),
            Content::Directory(_) => Err(Error::IsDirectory),
            Content::Socket | Content::Fifo | Content::Device { .. } => Err(Error::Unavailable),
            Content::Symlink(target) => {
                let start = offset.min(target.len());
                let count = output.len().min(target.len() - start);
                output[..count].copy_from_slice(&target[start..start + count]);
                Ok(count)
            }
        }
    }

    fn map_page(&mut self, inode: &InodeRef<F>, offset: usize) -> Result<Handle<Memory>, Error> {
        let mut inode = inode.borrow_mut();
        let Content::File(file) = &mut inode.content else {
            return Err(if inode.kind() == Kind::Directory {
                Error::IsDirectory
            } else {
                Error::InvalidRequest
            });
        };
        let mut context = self.context();
        file.map(&mut context, offset as u64)
    }

    fn context(&mut self) -> Context<'_> {
        self.reclaim_retired();
        Context {
            used: &mut self.used,
            limit: self.limit,
            retired: &mut self.retired,
        }
    }

    fn reclaim_retired(&mut self) {
        let mut context = Context {
            used: &mut self.used,
            limit: self.limit,
            retired: &mut self.retired,
        };
        context.reclaim();
    }

    fn statistics_value(&self) -> Statistics {
        let blocks = (self.limit as u64).div_ceil(BLOCK_SIZE);
        let free = self.limit.saturating_sub(self.used) as u64 / BLOCK_SIZE;
        let linked = self
            .inodes
            .values()
            .filter(|inode| inode.borrow().links != 0)
            .count() as u64;
        let (files, free_files) = F::inode_counts(linked, self.inodes.len() as u64);
        Statistics {
            kind: F::MAGIC,
            device: self.device,
            block_size: BLOCK_SIZE,
            blocks,
            free_blocks: free,
            available_blocks: free,
            files,
            free_files,
            name_length: NAME_LENGTH,
            flags: u64::from(self.read_only),
        }
    }

    fn inode(&self, number: u64) -> Result<InodeRef<F>, Error> {
        self.inodes.get(&number).cloned().ok_or(Error::NotFound)
    }

    fn kind(&self, number: u64) -> Result<Kind, Error> {
        Ok(self.inode(number)?.borrow().kind())
    }

    fn metadata_of(&self, number: u64) -> Result<crate::Metadata, Error> {
        Ok(self
            .inode(number)?
            .borrow()
            .metadata(self.device, self.mount))
    }

    fn lookup(&self, path: &[u8]) -> Result<u64, Error> {
        let mut number = ROOT_INODE;
        for name in crate::path::components(path)? {
            let inode = self.inode(number)?;
            let inode = inode.borrow();
            let Content::Directory(entries) = &inode.content else {
                return Err(Error::NotDirectory);
            };
            number = *entries.get(name).ok_or(Error::NotFound)?;
        }
        Ok(number)
    }

    fn parent(&self, path: &[u8]) -> Result<(u64, Vec<u8>), Error> {
        let parts = crate::path::components(path)?;
        let (name, parents) = parts.split_last().ok_or(Error::InvalidRequest)?;
        let mut number = ROOT_INODE;
        for part in parents {
            let inode = self.inode(number)?;
            let inode = inode.borrow();
            let Content::Directory(entries) = &inode.content else {
                return Err(Error::NotDirectory);
            };
            number = *entries.get(*part).ok_or(Error::NotFound)?;
        }
        if self.kind(number)? != Kind::Directory {
            return Err(Error::NotDirectory);
        }
        Ok((number, name.to_vec()))
    }

    fn parent_of(&self, number: u64) -> Result<Option<u64>, Error> {
        if number == ROOT_INODE {
            return Ok(None);
        }
        Ok(Some(self.inode(number)?.borrow().parent))
    }

    fn path_of(&self, number: u64) -> Result<Vec<u8>, Error> {
        if number == ROOT_INODE {
            return Ok(Vec::new());
        }
        let mut pending = alloc::vec![(ROOT_INODE, Vec::new())];
        while let Some((parent, prefix)) = pending.pop() {
            let inode = self.inode(parent)?;
            let inode = inode.borrow();
            let Content::Directory(entries) = &inode.content else {
                continue;
            };
            for (name, child) in entries {
                let mut path = prefix.clone();
                if !path.is_empty() {
                    path.push(b'/');
                }
                path.extend_from_slice(name);
                if *child == number {
                    return Ok(path);
                }
                if self.kind(*child)? == Kind::Directory {
                    pending.push((*child, path));
                }
            }
        }
        Err(Error::NotFound)
    }
}

impl<F: FileData + 'static> crate::backend::Backend for MemoryVolume<F> {
    fn statistics(&self) -> Result<Statistics, Error> {
        let mut volume = self.volume.borrow_mut();
        volume.reclaim_retired();
        Ok(volume.statistics_value())
    }

    fn busy(&self) -> bool {
        Rc::strong_count(&self.volume) != 1
    }

    fn unmount(&self) -> Result<(), Error> {
        if self.busy() {
            return Err(Error::Busy);
        }
        Ok(())
    }

    fn open_path(&self, path: &[u8]) -> Result<alloc::boxed::Box<dyn crate::backend::File>, Error> {
        Ok(alloc::boxed::Box::new(self.open_node(path, false, true)?))
    }

    fn open_bytes(
        &self,
        path: &[u8],
    ) -> Result<alloc::boxed::Box<dyn crate::backend::File>, Error> {
        let file = self.open_node(path, false, false)?;
        Ok(alloc::boxed::Box::new(file))
    }

    fn open_directory(
        &self,
        path: &[u8],
    ) -> Result<alloc::boxed::Box<dyn crate::backend::File>, Error> {
        let file = self.open_node(path, true, false)?;
        Ok(alloc::boxed::Box::new(file))
    }

    fn create_with_permissions(
        &self,
        path: &[u8],
        permissions: u16,
    ) -> Result<alloc::boxed::Box<dyn crate::backend::File>, Error> {
        Ok(alloc::boxed::Box::new(self.create_file(path, permissions)?))
    }

    fn create_with_owner(
        &self,
        path: &[u8],
        permissions: u16,
        owner: Option<crate::CreateOwner<'_>>,
        timestamp: Option<Timestamp>,
    ) -> Result<alloc::boxed::Box<dyn crate::backend::File>, Error> {
        Ok(alloc::boxed::Box::new(self.create_file_with_owner(
            path,
            permissions,
            owner,
            timestamp,
        )?))
    }

    fn create_special(
        &self,
        path: &[u8],
        mode: u16,
        rdev: u32,
        owner: crate::CreateOwner<'_>,
    ) -> Result<(), Error> {
        let kind = match mode & 0o170000 {
            0o010000 => Kind::Fifo,
            0o020000 => Kind::Device(false, rdev),
            0o060000 => Kind::Device(true, rdev),
            _ => return Err(Error::InvalidRequest),
        };
        self.volume
            .borrow_mut()
            .create_node(path, kind, mode & 0o7777, Some(owner), None)?;
        Ok(())
    }

    fn create_socket(
        &self,
        path: &[u8],
        permissions: u16,
        owner: crate::CreateOwner<'_>,
    ) -> Result<alloc::boxed::Box<dyn crate::backend::File>, Error> {
        validate_permissions(permissions)?;
        self.volume
            .borrow_mut()
            .create_node(path, Kind::Socket, permissions, Some(owner), None)?;
        Ok(alloc::boxed::Box::new(self.open_node(path, false, true)?))
    }

    fn metadata(&self, path: &[u8]) -> Result<crate::Metadata, Error> {
        let volume = self.volume.borrow();
        let number = volume.lookup(path)?;
        volume.metadata_of(number)
    }

    fn hard_link(&self, source: &[u8], target: &[u8]) -> Result<(), Error> {
        self.volume.borrow_mut().hard_link_path(source, target)
    }

    fn symlink(&self, target: &[u8], path: &[u8]) -> Result<(), Error> {
        self.volume.borrow_mut().symlink_path(target, path)
    }

    fn read_link(&self, path: &[u8]) -> Result<Vec<u8>, Error> {
        self.volume.borrow().read_link_path(path)
    }

    fn mkdir_with_permissions(&self, path: &[u8], permissions: u16) -> Result<(), Error> {
        self.mkdir_with_owner(path, permissions, None)
    }

    fn mkdir_with_owner(
        &self,
        path: &[u8],
        permissions: u16,
        owner: Option<crate::CreateOwner<'_>>,
    ) -> Result<(), Error> {
        validate_permissions(permissions)?;
        self.volume
            .borrow_mut()
            .create_node(path, Kind::Directory, permissions, owner, None)
            .map(|_| ())
    }

    fn unlink(&self, path: &[u8]) -> Result<(), Error> {
        self.volume.borrow_mut().unlink_path(path)
    }

    fn rename(&self, source: &[u8], target: &[u8]) -> Result<(), Error> {
        self.volume.borrow_mut().rename_path(source, target)
    }

    fn read_dir(&self, path: &[u8]) -> Result<Vec<crate::DirEntry>, Error> {
        self.volume.borrow().read_dir_path(path)
    }
}

impl<F: FileData + 'static> crate::backend::File for MemoryFile<F> {
    fn shared_content(&self) -> Option<Rc<RefCell<crate::content::Content>>> {
        match &self.inode.borrow().content {
            Content::File(file) => file.shared_content(),
            _ => None,
        }
    }

    fn statistics(&self) -> Result<Statistics, Error> {
        let mut volume = self.volume.borrow_mut();
        volume.reclaim_retired();
        Ok(volume.statistics_value())
    }

    fn path(&self) -> Result<Vec<u8>, Error> {
        let number = self.inode.borrow().number;
        self.volume.borrow().path_of(number)
    }

    fn check_writable(&self) -> Result<(), Error> {
        self.volume.borrow().check_writable()
    }

    fn read_dir(&self) -> Result<Vec<crate::DirEntry>, Error> {
        let volume = self.volume.borrow();
        let inode = self.inode.borrow();
        let Content::Directory(entries) = &inode.content else {
            return Err(Error::NotDirectory);
        };
        let mut result = Vec::with_capacity(entries.len());
        for (name, number) in entries {
            result.push(crate::DirEntry {
                name: name.clone(),
                inode: *number,
                kind: entry_type(volume.kind(*number)?),
            });
        }
        Ok(result)
    }

    fn metadata(&self) -> Result<crate::Metadata, Error> {
        let volume = self.volume.borrow();
        Ok(self.inode.borrow().metadata(volume.device, volume.mount))
    }

    fn parent_metadata(&self) -> Result<Option<crate::Metadata>, Error> {
        let number = self.inode.borrow().number;
        let volume = self.volume.borrow();
        volume
            .parent_of(number)?
            .map(|parent| volume.metadata_of(parent))
            .transpose()
    }

    fn set_attributes(&self, attributes: crate::Attributes) -> Result<(), Error> {
        self.volume
            .borrow_mut()
            .set_attributes_of(&self.inode, attributes)
    }

    fn append(&self, input: &[u8]) -> Result<(usize, usize), Error> {
        let offset = {
            let inode = self.inode.borrow();
            usize::try_from(inode.content.size()).map_err(|_| Error::FileTooLarge)?
        };
        let count = self.volume.borrow_mut().write(&self.inode, offset, input)?;
        Ok((offset, count))
    }

    fn fsync(&self) -> Result<(), Error> {
        Ok(())
    }

    fn write_at(&self, offset: usize, input: &[u8]) -> Result<usize, Error> {
        self.volume.borrow_mut().write(&self.inode, offset, input)
    }

    fn prepare_write(&self, offset: usize, length: usize) -> Result<(), Error> {
        let end = offset
            .checked_add(length)
            .filter(|end| *end as u64 <= MAX_FILE_SIZE)
            .ok_or(Error::FileTooLarge)?;
        let mut volume = self.volume.borrow_mut();
        volume.check_writable()?;
        let mut inode = self.inode.borrow_mut();
        let Content::File(file) = &mut inode.content else {
            return Err(Error::IsDirectory);
        };
        file.reserve(&mut volume.context(), end)
    }

    fn allocate_range(&self, offset: usize, end: usize, keep_size: bool) -> Result<(), Error> {
        let mut volume = self.volume.borrow_mut();
        volume.check_writable()?;
        let mut inode = self.inode.borrow_mut();
        let Content::File(file) = &mut inode.content else {
            return Err(Error::InvalidRequest);
        };
        file.allocate_range(&mut volume.context(), offset, end, keep_size)
    }

    fn punch_hole(&self, offset: usize, end: usize) -> Result<(), Error> {
        self.volume.borrow().check_writable()?;
        let mut inode = self.inode.borrow_mut();
        let Content::File(file) = &mut inode.content else {
            return Err(Error::InvalidRequest);
        };
        file.punch_hole(offset, end)
    }

    fn truncate(&self, size: usize) -> Result<(), Error> {
        self.volume.borrow_mut().truncate_inode(&self.inode, size)
    }

    fn hugepage_size(&self) -> u64 {
        F::hugepage_size()
    }

    fn map_huge(&self, offset: usize) -> Result<Handle<Memory>, Error> {
        self.volume.borrow_mut().map_page(&self.inode, offset)
    }
}

impl<F: FileData> Drop for MemoryFile<F> {
    fn drop(&mut self) {
        self.volume.borrow_mut().close(&self.inode);
    }
}

impl<F: FileData> ReadAt for MemoryFile<F> {
    fn len(&self) -> usize {
        usize::try_from(self.inode.borrow().content.size()).unwrap_or(usize::MAX)
    }

    fn read_at(&self, offset: usize, output: &mut [u8]) -> Result<usize, Error> {
        self.volume.borrow().read_inode(&self.inode, offset, output)
    }
}

fn validate_permissions(permissions: u16) -> Result<(), Error> {
    if permissions & !0o7777 != 0 {
        Err(Error::InvalidRequest)
    } else {
        Ok(())
    }
}

fn file_type(kind: Kind) -> u32 {
    match kind {
        Kind::File => 0o100000,
        Kind::Directory => 0o040000,
        Kind::Symlink => 0o120000,
        Kind::Socket => 0o140000,
        Kind::Fifo => 0o010000,
        Kind::Device(false, _) => 0o020000,
        Kind::Device(true, _) => 0o060000,
    }
}

fn entry_type(kind: Kind) -> crate::FileType {
    match kind {
        Kind::File => crate::FileType::Regular,
        Kind::Directory => crate::FileType::Directory,
        Kind::Symlink => crate::FileType::SymbolicLink,
        Kind::Socket => crate::FileType::Socket,
        Kind::Fifo => crate::FileType::Fifo,
        Kind::Device(false, _) => crate::FileType::CharacterDevice,
        Kind::Device(true, _) => crate::FileType::BlockDevice,
    }
}
