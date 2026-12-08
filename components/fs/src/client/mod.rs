// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

mod combined;
mod data;
pub use combined::{PendingResolvedOperation, ResolveAction, ResolvedOperation};
mod session;
pub use session::FileConnection;
mod path;
mod window;
mod xattr;
pub use data::{PendingRead, PendingWrite};
pub use xattr::{PendingXattr, XattrRequest};
mod pending;
mod request;
pub(crate) mod response;
mod scratch;
mod submission;
pub use submission::PathRequest;

pub use path::{
    CreateOptions, NamedEntry, OpenedNode, PendingNode, PendingObservedAttributes, PendingRename,
    PendingResolve, PendingSocket, PendingUnlink, Rename, ResolveState, Unlink,
};
pub use pending::{
    ExecutableMetadata, Pending, PendingAppend, PendingBytes, PendingDirectory,
    PendingDirectoryPage, PendingExecutableMetadata, PendingHugepageInfo, PendingMapping,
    PendingMetadata, PendingOp, PendingOpen, PendingPageMap, PendingPrefetch, PendingReopen,
    PendingSize, PendingStatistics, PendingTruncate, PendingVolume,
};
pub use scratch::{ScratchBuffer, ScratchHold, ScratchPool};

use alloc::{rc::Rc, sync::Arc, vec::Vec};
use core::{
    cell::{Cell, RefCell},
    sync::atomic::{AtomicUsize, Ordering},
};
use runtime::{
    Channel, Handle, Rights, Task,
    ipc::{Message, WaitMode},
};

use crate::{
    Error,
    protocol::{self, CHANNEL_RIGHTS, call, call_with_reply, transfer},
};

const PAGE_SIZE: usize = 4096;
const READ_TIMEOUT_NS: u64 = 10_000_000_000;

pub struct Client<'a> {
    task: &'a Handle<Task>,
    channel: Rc<Handle<Channel>>,
    next_file: Cell<u64>,
    identity: Arc<()>,
    scratch: Rc<ScratchPool>,
}

pub struct File<'a> {
    task: &'a Handle<Task>,
    channel: Rc<FileConnection>,
    length: Arc<AtomicUsize>,
    revision: u64,
    inode_identity: Option<(u64, u64)>,
    serial_writes: bool,
    creation: Option<NamedEntry>,
    data: RefCell<Option<Rc<window::DataCache>>>,
    scratch: Rc<ScratchPool>,
}

pub struct Directory<'a> {
    file: File<'a>,
    id: u64,
    owner: Arc<()>,
}

impl File<'_> {
    /// Take the entry created by this open request, if creation was observed.
    pub fn take_creation(&mut self) -> Option<NamedEntry> {
        self.creation.take()
    }
}

impl<'a> Client<'a> {
    pub fn statfs(&self, path: &[u8], deadline: u64) -> Result<crate::Statistics, Error> {
        self.start_statistics_at(None, path)?
            .wait(WaitMode::Until(deadline))
    }

    pub fn from_channel(task: &'a Handle<Task>, channel: Handle<Channel>) -> Self {
        Self {
            task,
            channel: Rc::new(channel),
            next_file: Cell::new(1),
            identity: Arc::new(()),
            scratch: ScratchPool::new(),
        }
    }

    /// Registers mount prefixes managed outside the file service so [`Self::start_resolve_at`]
    /// yields partial paths when crossing into them.
    pub fn set_foreign_mounts(&self, mounts: &[&[u8]], deadline: u64) -> Result<(), Error> {
        if mounts.len() > 32 {
            return Err(Error::InvalidRequest);
        }
        let mut raw = Vec::new();
        for &mount in mounts {
            crate::path::components(mount)?;
            let len = u16::try_from(mount.len()).map_err(|_| Error::InvalidRequest)?;
            raw.extend_from_slice(&len.to_le_bytes());
            raw.extend_from_slice(mount);
        }
        if raw.len() > PAGE_SIZE {
            return Err(Error::InvalidRequest);
        }
        let (buffer, handle) = self.scratch.input(self.task, &raw)?;
        let mut request = Message::new(
            protocol::SET_FOREIGN_MOUNTS,
            &[mounts.len() as u64, raw.len() as u64],
        )?;
        transfer(&mut request, handle, Rights::READ)?;
        let reply = call(&self.channel, &mut request, deadline)?;
        buffer.recycle();
        response::complete_empty(reply)
    }

    pub fn channel(&self) -> &Handle<Channel> {
        &self.channel
    }

    /// Retains the connection for asynchronous readiness subscriptions.
    pub fn shared_channel(&self) -> Rc<Handle<Channel>> {
        Rc::clone(&self.channel)
    }

    pub fn into_channel(self) -> Result<Handle<Channel>, Error> {
        Rc::try_unwrap(self.channel).map_err(|_| Error::Busy)
    }

    pub fn open(&self, path: &str, deadline: u64) -> Result<File<'a>, Error> {
        self.open_bytes(path.as_bytes(), deadline)
    }

    pub fn open_bytes(&self, path: &[u8], deadline: u64) -> Result<File<'a>, Error> {
        self.open_request(protocol::OPEN, path, deadline)
    }

    pub fn create(&self, path: &str, deadline: u64) -> Result<File<'a>, Error> {
        self.create_bytes(path.as_bytes(), deadline)
    }

    pub fn create_bytes(&self, path: &[u8], deadline: u64) -> Result<File<'a>, Error> {
        self.open_request(protocol::CREATE, path, deadline)
    }

    pub fn open_directory(&self, path: &[u8], deadline: u64) -> Result<Directory<'a>, Error> {
        self.start_open_directory(path)?
            .wait(WaitMode::Until(deadline))
    }

    /// Flushes every mounted filesystem and reports the first flush failure.
    pub fn start_sync(&self) -> Result<Pending<()>, Error> {
        pending::empty_call(&self.channel, Message::new(protocol::SYNC, &[])?)
    }

    pub fn sync(&self, deadline: u64) -> Result<(), Error> {
        self.start_sync()?.wait(WaitMode::Until(deadline))
    }

    pub fn metadata(&self, path: &[u8], deadline: u64) -> Result<crate::Metadata, Error> {
        let (mut request, hold) = self.path_message(protocol::METADATA, path)?;
        let reply = call_with_reply(&self.channel, &mut request, deadline)?;
        hold.recycle();
        response::complete_metadata(reply)
    }

    pub fn hard_link(&self, source: &[u8], target: &[u8], deadline: u64) -> Result<(), Error> {
        self.pair_request(protocol::HARD_LINK, source, target, deadline)
    }

    pub fn symlink(&self, target: &[u8], path: &[u8], deadline: u64) -> Result<(), Error> {
        let (mut request, hold) = self.symlink_message(target, path)?;
        let reply = call(&self.channel, &mut request, deadline)?;
        hold.recycle();
        response::complete_empty(reply)
    }

    pub fn read_link(&self, path: &[u8], deadline: u64) -> Result<Vec<u8>, Error> {
        let (request, hold) = self.path_message(protocol::READ_LINK, path)?;
        let (mut request, output) =
            request::output_request(&self.scratch, self.task, request, PAGE_SIZE)?;
        let reply = call(&self.channel, &mut request, deadline)?;
        hold.recycle();
        response::complete_read((output, PAGE_SIZE - 1), reply)
    }

    fn open_request(&self, method: u64, path: &[u8], deadline: u64) -> Result<File<'a>, Error> {
        let (mut request, file, hold) =
            self.open_message(method, path, CHANNEL_RIGHTS | Rights::TRANSFER)?;
        let reply = call_with_reply(&self.channel, &mut request, deadline)?;
        response::complete_open((self.task, file, Rc::clone(&self.scratch), hold), reply)
    }

    fn path_request(&self, method: u64, path: &[u8], deadline: u64) -> Result<(), Error> {
        let (mut request, hold) = self.path_message(method, path)?;
        let reply = call(&self.channel, &mut request, deadline)?;
        hold.recycle();
        response::complete_empty(reply)
    }

    pub fn mkdir(&self, path: &str, deadline: u64) -> Result<(), Error> {
        self.mkdir_bytes(path.as_bytes(), deadline)
    }
    pub fn unlink(&self, path: &str, deadline: u64) -> Result<(), Error> {
        self.unlink_bytes(path.as_bytes(), deadline)
    }
    pub fn mkdir_bytes(&self, path: &[u8], deadline: u64) -> Result<(), Error> {
        self.path_request(protocol::MKDIR, path, deadline)
    }
    pub fn unlink_bytes(&self, path: &[u8], deadline: u64) -> Result<(), Error> {
        self.path_request(protocol::UNLINK, path, deadline)
    }
    pub fn rename(&self, source: &str, target: &str, deadline: u64) -> Result<(), Error> {
        self.rename_bytes(source.as_bytes(), target.as_bytes(), deadline)
    }
    pub fn rename_bytes(&self, source: &[u8], target: &[u8], deadline: u64) -> Result<(), Error> {
        self.pair_request(protocol::RENAME, source, target, deadline)
    }
    fn pair_request(
        &self,
        method: u64,
        source: &[u8],
        target: &[u8],
        deadline: u64,
    ) -> Result<(), Error> {
        let (mut request, hold) = self.pair_message(method, source, target)?;
        let reply = call(&self.channel, &mut request, deadline)?;
        hold.recycle();
        response::complete_empty(reply)
    }

    pub fn read_dir(&self, path: &str, deadline: u64) -> Result<Vec<crate::DirEntry>, Error> {
        self.read_dir_bytes(path.as_bytes(), deadline)
    }
    pub fn read_dir_bytes(
        &self,
        path: &[u8],
        deadline: u64,
    ) -> Result<Vec<crate::DirEntry>, Error> {
        self.open_directory(path, deadline)?.read_dir(deadline)
    }
}

impl File<'_> {
    fn data(&self) -> Rc<window::DataCache> {
        Rc::clone(
            self.data
                .borrow_mut()
                .get_or_insert_with(|| Rc::new(window::DataCache::new(Arc::clone(&self.length)))),
        )
    }

    /// Copies retained windows synchronously; a missing window returns `None` before copying.
    ///
    /// The callback returns the bytes copied from each bounded mapping range. A short copy
    /// stops the operation and publishes only the completed bytes of a write.
    pub fn copy_mapped_at(
        &self,
        offset: usize,
        length: usize,
        writable: bool,
        copy: impl FnMut(&runtime::memory::MappedPages, usize, usize) -> usize,
    ) -> Result<Option<usize>, Error> {
        if writable && self.serial_writes {
            return Ok(None);
        }
        match self.data.borrow().as_ref() {
            Some(cache) => cache.copy_mapped(offset, length, writable, copy),
            None => Ok(None),
        }
    }

    /// Returns the current shared EOF when this session already holds its status mapping.
    pub fn cached_size(&self) -> Result<Option<usize>, Error> {
        self.data
            .borrow()
            .as_ref()
            .map_or(Ok(None), |data| data.size())
    }

    pub fn with_cached_window<R>(
        &self,
        offset: usize,
        writable: bool,
        f: impl FnOnce(&Handle<runtime::Memory>, u64, usize, usize, bool, usize, u64, bool) -> R,
    ) -> Option<R> {
        self.data().with_cached_window(offset, writable, f)
    }

    pub fn commit_window_length(&self, epoch: u64, end: usize) -> bool {
        self.data
            .borrow()
            .as_ref()
            .is_some_and(|data| data.commit_length(epoch, end).unwrap_or(false))
    }

    /// The device and inode captured when the service opened this session.
    pub fn inode_identity(&self) -> Option<(u64, u64)> {
        self.inode_identity
    }

    pub fn identity(&self) -> Rc<FileConnection> {
        Rc::clone(&self.channel)
    }

    pub fn channel(&self) -> &FileConnection {
        &self.channel
    }

    /// Returns the content revision captured when this file session opened, or zero if uncacheable.
    pub fn content_revision(&self) -> u64 {
        self.revision
    }

    fn local_metadata(&self) -> Result<Option<crate::Metadata>, Error> {
        self.data
            .borrow()
            .as_ref()
            .map_or(Ok(None), |data| data.metadata())
    }

    pub fn metadata(&self, deadline: u64) -> Result<crate::Metadata, Error> {
        if let Some(metadata) = self.local_metadata()? {
            return Ok(metadata);
        }
        self.start_metadata()?.wait(WaitMode::Until(deadline))
    }

    pub fn set_attributes(
        &self,
        attributes: crate::Attributes,
        deadline: u64,
    ) -> Result<(), Error> {
        let mut request = request::attributes_request(attributes)?;
        response::complete_empty(call(&self.channel, &mut request, deadline)?)
    }

    pub fn append(&self, input: &[u8], deadline: u64) -> Result<(usize, usize), Error> {
        if input.is_empty() {
            return Ok((self.size(deadline)?, 0));
        }
        let (mut request, buffer) = self.write_message(protocol::APPEND, 0, input, None)?;
        let response = call(&self.channel, &mut request, deadline)?;
        buffer.recycle();
        response::complete_append((&self.length, input.len()), response)
    }

    /// Reopens a file session whose channel permits duplication for retained asynchronous operations.
    pub fn from_channel(
        task: &Handle<Task>,
        channel: Handle<Channel>,
        deadline: u64,
    ) -> Result<File<'_>, Error> {
        if !channel
            .info()?
            .rights
            .contains(CHANNEL_RIGHTS | Rights::DUPLICATE)
        {
            return Err(Error::InvalidRequest);
        }
        let file = File {
            task,
            channel: Rc::new(FileConnection::restricted(channel)),
            length: Arc::new(AtomicUsize::new(0)),
            revision: 0,
            inode_identity: None,
            serial_writes: false,
            creation: None,
            data: RefCell::new(None),
            scratch: ScratchPool::new(),
        };
        let cache = file.data();
        let mut request = cache.request(0, 1, false)?;
        match cache.receive(
            call_with_reply(&file.channel, &mut request, deadline)?,
            0,
            false,
        ) {
            Ok(()) => {}
            Err(Error::Unsupported | Error::InvalidRequest) => {
                file.size(deadline)?;
            }
            Err(error) => return Err(error),
        }
        Ok(file)
    }

    pub fn into_channel(self) -> Result<Handle<Channel>, Error> {
        self.channel.export(self.task)
    }

    pub fn fsync(&self, deadline: u64) -> Result<(), Error> {
        let response = call(
            &self.channel,
            &mut Message::new(protocol::FSYNC, &[])?,
            deadline,
        )?;
        response::complete_empty(response)
    }

    pub fn write_at(&self, offset: usize, input: &[u8], deadline: u64) -> Result<usize, Error> {
        if self.serial_writes {
            return self
                .start_write_at(offset, input)?
                .wait(WaitMode::Until(deadline));
        }
        let length = input.len();
        if length == 0 {
            return Ok(0);
        }
        if length <= window::MAX_TRANSFER
            && let Some(cache) = self.data.borrow().as_ref()
            && let Some(count) = cache.write(offset, input)?
        {
            return Ok(count);
        }
        if length <= window::MAX_TRANSFER {
            let cache = self.data();
            loop {
                if !cache.can_grow()? && cache.size()?.is_some_and(|size| offset + length > size) {
                    break;
                }
                if let Some(count) = cache.write(offset, input)? {
                    return Ok(count);
                }
                let missing = cache.next_missing(offset, length, true)?;
                let mut request = cache.request(missing, length - (missing - offset), true)?;
                match cache.receive(
                    call_with_reply(&self.channel, &mut request, deadline)?,
                    missing,
                    true,
                ) {
                    Err(Error::Unsupported) => break,
                    result => result?,
                }
            }
        }
        let (mut request, buffer) = self.write_message(protocol::WRITE, offset, input, None)?;
        let response = call(&self.channel, &mut request, deadline)?;
        buffer.recycle();
        response::complete_write((&self.length, length), response)
    }
    pub fn truncate(&self, length: usize, deadline: u64) -> Result<(), Error> {
        let response = call(
            &self.channel,
            &mut Message::new(protocol::TRUNCATE, &[length as u64])?,
            deadline,
        )?;
        response::complete_truncate((&self.length, length), response)?;
        if let Some(cache) = self.data.borrow().as_ref() {
            cache.size()?;
        }
        Ok(())
    }
    pub fn size(&self, deadline: u64) -> Result<usize, Error> {
        let response = call(
            &self.channel,
            &mut Message::new(protocol::FILE_INFO, &[])?,
            deadline,
        )?;
        response::complete_size(&self.length, response)
    }

    pub fn read_at(&self, offset: usize, output: &mut [u8], deadline: u64) -> Result<usize, Error> {
        if output.len() > window::MAX_TRANSFER {
            let mut done = 0;
            while done < output.len() {
                let length = (output.len() - done).min(window::MAX_TRANSFER);
                let count = self.read_at(
                    offset.checked_add(done).ok_or(Error::FileTooLarge)?,
                    &mut output[done..done + length],
                    deadline,
                )?;
                done += count;
                if count < length {
                    break;
                }
            }
            return Ok(done);
        }
        offset
            .checked_add(output.len())
            .ok_or(Error::FileTooLarge)?;
        if output.is_empty() {
            return Ok(0);
        }
        let cache = self.data();
        loop {
            if let Some(count) = cache.read(offset, output)? {
                return Ok(count);
            }
            let missing = cache.next_missing(offset, output.len(), false)?;
            let mut request = cache.request(missing, output.len() - (missing - offset), false)?;
            cache.receive(
                call_with_reply(&self.channel, &mut request, deadline)?,
                missing,
                false,
            )?;
        }
    }
}

impl crate::ReadAt for File<'_> {
    fn len(&self) -> usize {
        self.length.load(Ordering::Relaxed)
    }

    fn read_at(&self, offset: usize, output: &mut [u8]) -> Result<usize, Error> {
        let deadline = runtime::thread::now_ns()?
            .checked_add(READ_TIMEOUT_NS)
            .ok_or(Error::InvalidRequest)?;
        self.read_at(offset, output, deadline)
    }
}

impl Directory<'_> {
    /// Shares the retained directory session and its anchor identity.
    pub fn retain(&self) -> Self {
        Self {
            file: File {
                task: self.file.task,
                channel: Rc::clone(&self.file.channel),
                length: Arc::clone(&self.file.length),
                revision: self.file.revision,
                inode_identity: self.file.inode_identity,
                serial_writes: self.file.serial_writes,
                creation: None,
                data: RefCell::new(self.file.data.borrow().clone()),
                scratch: Rc::clone(&self.file.scratch),
            },
            id: self.id,
            owner: Arc::clone(&self.owner),
        }
    }

    /// Retains this directory session independently of the open description.
    pub fn identity(&self) -> Rc<FileConnection> {
        self.file.identity()
    }

    /// The device and inode captured when the service opened this directory.
    pub fn inode_identity(&self) -> (u64, u64) {
        self.file.inode_identity.unwrap()
    }

    pub fn channel(&self) -> &FileConnection {
        self.file.channel()
    }

    pub fn metadata(&self, deadline: u64) -> Result<crate::Metadata, Error> {
        self.file.metadata(deadline)
    }
    pub fn set_attributes(
        &self,
        attributes: crate::Attributes,
        deadline: u64,
    ) -> Result<(), Error> {
        self.file.set_attributes(attributes, deadline)
    }
    pub fn read_dir(&self, deadline: u64) -> Result<Vec<crate::DirEntry>, Error> {
        let mut result = Vec::new();
        loop {
            let page = self
                .start_read_dir(result.len())?
                .wait(WaitMode::Until(deadline))?;
            if page.is_empty() {
                return Ok(result);
            }
            result.extend(page);
        }
    }
}

/// An open file identity and the state shared with its mapped views.
pub struct MappingSource {
    channel: Rc<FileConnection>,
    data: Rc<window::DataCache>,
    pub granule: usize,
    pub device: u64,
    pub inode: u64,
}

impl MappingSource {
    /// Returns the byte length and truncation generation of the file.
    pub fn state(&self) -> Result<(usize, u64), Error> {
        if let Some(state) = self.data.mapping_state()? {
            return Ok(state);
        }
        let mut response = protocol::response_status(
            self.channel
                .call(&mut Message::new(protocol::MAPPING_INFO, &[])?, None)
                .map_err(Error::Call)?,
        )?;
        let [granule, device, inode, status_offset, completion_offset] = *response.words() else {
            return Err(Error::InvalidData);
        };
        if response.handles().len() != 2
            || granule != self.granule as u64
            || device != self.device
            || inode != self.inode
        {
            return Err(Error::InvalidData);
        }
        let status = response::complete_frame(&mut response)?;
        let completion = response::complete_frame(&mut response)?;
        self.data.install_status(
            &status,
            status_offset as usize,
            &completion,
            completion_offset as usize,
        )?;
        self.data.mapping_state()?.ok_or(Error::Unavailable)
    }

    pub fn start_map(&self, offset: usize, writable: bool) -> Result<PendingPageMap, Error> {
        Ok(Pending::new(
            self.channel.start_call(&mut Message::new(
                protocol::MAP_PAGE,
                &[offset as u64, u64::from(writable)],
            )?)?,
            (),
            |(), response| response::complete_page_map(response),
        ))
    }

    pub fn map(&self, offset: usize, writable: bool) -> Result<crate::FrameSlice, Error> {
        if self.granule == 0 {
            let mut slice = self.map_block(offset, writable)?;
            slice.first += ((offset - slice.base) / PAGE_SIZE) as u64;
            slice.base = offset;
            slice.pages = 1;
            return Ok(slice);
        }
        let deadline = runtime::thread::now_ns()?
            .checked_add(10_000_000_000)
            .ok_or(Error::Unavailable)?;
        self.start_map(offset, writable)?
            .wait(WaitMode::Until(deadline))
    }

    /// Returns a retained authorized block slice for ordinary file mmap.
    pub fn map_block(&self, offset: usize, writable: bool) -> Result<crate::FrameSlice, Error> {
        if offset >= self.state()?.0 {
            return Err(Error::InvalidRequest);
        }
        if let Some(slice) = self.data.mapped_slice(offset, writable)? {
            return Ok(slice);
        }
        let deadline = runtime::thread::now_ns()?
            .checked_add(10_000_000_000)
            .ok_or(Error::Unavailable)?;
        let mut request = self.data.mapping_request(offset, writable)?;
        self.data.receive_mapping(
            call_with_reply(&self.channel, &mut request, deadline)?,
            offset,
            writable,
        )?;
        self.data
            .mapped_slice(offset, writable)?
            .ok_or(Error::InvalidData)
    }

    pub fn sync(&self) -> Result<(), Error> {
        let deadline = runtime::thread::now_ns()?
            .checked_add(10_000_000_000)
            .ok_or(Error::Unavailable)?;
        pending::empty_call(&self.channel, Message::new(protocol::FSYNC, &[])?)?
            .wait(WaitMode::Until(deadline))
    }
}
