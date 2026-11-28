// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

mod data;
mod path;
mod window;
pub use data::{PendingRead, PendingWrite};
mod pending;
mod request;
mod response;
mod scratch;

pub use path::{OpenedNode, PendingNode, PendingResolve, ResolveState};
pub use pending::{
    Pending, PendingAppend, PendingBytes, PendingDirectory, PendingDirectoryPage,
    PendingHugepageInfo, PendingMapping, PendingMetadata, PendingOp, PendingOpen, PendingPageMap,
    PendingSize, PendingStatistics, PendingTruncate, PendingVolume,
};
pub use scratch::{ScratchBuffer, ScratchHold, ScratchPool};

use alloc::{rc::Rc, sync::Arc, vec::Vec};
use core::{
    cell::RefCell,
    sync::atomic::{AtomicUsize, Ordering},
};
use runtime::{
    Channel, FrameAllocation, Handle, Rights, Task,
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
    channel: Handle<Channel>,
    identity: Arc<()>,
    scratch: Rc<ScratchPool>,
}

pub struct File<'a> {
    task: &'a Handle<Task>,
    channel: Handle<Channel>,
    length: Arc<AtomicUsize>,
    revision: u64,
    data: RefCell<Option<Rc<window::DataCache>>>,
    scratch: Rc<ScratchPool>,
}

pub struct Directory<'a> {
    file: File<'a>,
    id: u64,
    owner: Arc<()>,
}

impl<'a> Client<'a> {
    pub fn statfs(&self, path: &[u8], deadline: u64) -> Result<crate::Statistics, Error> {
        self.start_statistics_at(None, path)?
            .wait(WaitMode::Until(deadline))
    }

    pub fn from_channel(task: &'a Handle<Task>, channel: Handle<Channel>) -> Self {
        Self {
            task,
            channel,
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

    pub fn into_channel(self) -> Handle<Channel> {
        self.channel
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
        match self.data.borrow().as_ref() {
            Some(cache) => cache.copy_mapped(offset, length, writable, copy),
            None => Ok(None),
        }
    }

    pub fn channel(&self) -> &Handle<Channel> {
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
        let mut request = Message::new(protocol::METADATA, &[])?;
        response::complete_metadata(call_with_reply(&self.channel, &mut request, deadline)?)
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
        let (mut request, buffer) = self.write_message(protocol::APPEND, 0, input)?;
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
            channel,
            length: Arc::new(AtomicUsize::new(0)),
            revision: 0,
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

    pub fn into_channel(self) -> Handle<Channel> {
        self.channel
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
        let (mut request, buffer) = self.write_message(protocol::WRITE, offset, input)?;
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
    pub fn channel(&self) -> &Handle<Channel> {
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
    channel: Handle<Channel>,
    state: runtime::memory::AtomicPageReader,
    completion: runtime::memory::AtomicPageReader,
    pub granule: usize,
    pub device: u64,
    pub inode: u64,
}

impl MappingSource {
    /// Returns the byte length and truncation generation of the file.
    pub fn state(&self) -> Result<(usize, u64), Error> {
        loop {
            let first = self.state.load_u64(0).ok_or(Error::InvalidData)?;
            if first & 1 != 0 {
                core::hint::spin_loop();
                continue;
            }
            let mut length = self.state.load_u64(1).ok_or(Error::InvalidData)?;
            let epoch = self.state.load_u64(3).ok_or(Error::InvalidData)?;
            let limit = self.state.load_u64(4).ok_or(Error::InvalidData)?;
            let completed = self.completion.load_u64(0).ok_or(Error::InvalidData)?;
            if completed >> 32 == epoch {
                length = length.max((completed as u32 as u64).min(limit));
            }
            let generation = self.state.load_u64(2).ok_or(Error::InvalidData)?;
            if self.state.load_u64(0) == Some(first) {
                return Ok((
                    usize::try_from(length).map_err(|_| Error::FileTooLarge)?,
                    generation,
                ));
            }
            core::hint::spin_loop();
        }
    }

    pub fn start_map(
        &self,
        offset: usize,
        writable: bool,
    ) -> Result<pending::PendingPageMap, Error> {
        Ok(pending::Pending::new(
            self.channel.start_call(&mut Message::new(
                protocol::MAP_PAGE,
                &[offset as u64, u64::from(writable)],
            )?)?,
            (),
            |(), response| response::complete_page_map(response),
        ))
    }

    pub fn map(&self, offset: usize, writable: bool) -> Result<Handle<FrameAllocation>, Error> {
        let deadline = runtime::thread::now_ns()?
            .checked_add(10_000_000_000)
            .ok_or(Error::Unavailable)?;
        self.start_map(offset, writable)?
            .wait(WaitMode::Until(deadline))
    }

    pub fn sync(&self) -> Result<(), Error> {
        let deadline = runtime::thread::now_ns()?
            .checked_add(10_000_000_000)
            .ok_or(Error::Unavailable)?;
        pending::empty_call(&self.channel, Message::new(protocol::FSYNC, &[])?)?
            .wait(WaitMode::Until(deadline))
    }
}
