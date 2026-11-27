// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use alloc::{rc::Rc, sync::Arc, vec::Vec};
use core::sync::atomic::AtomicUsize;
use runtime::{Channel, FrameAllocation, Handle, Rights, Task, ipc::Message};

use super::request::{attributes_request, output_request};
use super::response::{
    complete_append, complete_directory, complete_empty, complete_metadata_held, complete_op,
    complete_open, complete_read, complete_read_held, complete_size, complete_truncate,
    complete_write, directory_entries,
};
use super::scratch::{ScratchBuffer, ScratchHold, ScratchPool};
use super::{Client, Directory, File, PAGE_SIZE};
use crate::{
    Error, Metadata,
    protocol::{self, CHANNEL_RIGHTS, response_result},
};

pub type Pending<T, S = ()> = runtime::ipc::PendingCall<T, S, Error>;
pub type PendingOp = Pending<(), ScratchHold>;
pub type PendingOpen<'a> = Pending<
    File<'a>,
    (
        &'a Handle<Task>,
        Handle<Channel>,
        Rc<ScratchPool>,
        ScratchHold,
    ),
>;
pub type PendingDirectory<'a> = Pending<
    Directory<'a>,
    (
        &'a Handle<Task>,
        Handle<Channel>,
        Arc<()>,
        Rc<ScratchPool>,
        ScratchHold,
    ),
>;
pub type PendingRead = Pending<Vec<u8>, (ScratchBuffer, usize, ScratchHold)>;
pub type PendingMetadata = Pending<Metadata, ScratchHold>;
pub type PendingStatistics = Pending<crate::Statistics, (ScratchBuffer, ScratchHold)>;
pub type PendingHugepageInfo = Pending<usize>;
pub type PendingPageMap = Pending<Handle<FrameAllocation>>;
pub type PendingMapping = Pending<super::MappingSource, Handle<Channel>>;
pub type PendingWrite = Pending<usize, (Arc<AtomicUsize>, usize, ScratchBuffer)>;
pub type PendingAppend = Pending<(usize, usize), (Arc<AtomicUsize>, usize, ScratchBuffer)>;
pub type PendingSize = Pending<usize, Arc<AtomicUsize>>;
pub type PendingTruncate = Pending<(), (Arc<AtomicUsize>, usize)>;
pub type PendingVolume = Pending<Option<crate::Volume>, ScratchBuffer>;
pub type PendingDirectoryPage = Pending<Vec<crate::DirEntry>, ScratchBuffer>;

impl<'a> Client<'a> {
    pub fn start_volume(&self, index: usize) -> Result<PendingVolume, Error> {
        let (request, output) = output_request(
            &self.scratch,
            self.task,
            Message::new(protocol::VOLUME_INFO, &[index as u64])?,
            crate::Volume::MAX_BYTES,
        )?;
        let mut request = request;
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            output,
            |output, response| {
                let response = response_result(response)?;
                let [length] = *response.words() else {
                    output.recycle();
                    return Err(Error::InvalidData);
                };
                if length == 0 {
                    output.recycle();
                    return Ok(None);
                }
                let length = usize::try_from(length).map_err(|_| Error::InvalidData)?;
                if length >= crate::Volume::MAX_BYTES {
                    output.recycle();
                    return Err(Error::InvalidData);
                }
                let mut bytes = alloc::vec![0; length];
                output.read(0, &mut bytes)?;
                output.recycle();
                crate::Volume::decode(&bytes).map(Some)
            },
        ))
    }

    pub fn start_open(&self, path: &[u8]) -> Result<PendingOpen<'a>, Error> {
        let (call, channel, hold) = self.open_call(protocol::OPEN, path)?;
        Ok(Pending::new(
            call,
            (self.task, channel, Rc::clone(&self.scratch), hold),
            complete_open,
        ))
    }

    pub fn start_create(&self, path: &[u8]) -> Result<PendingOpen<'a>, Error> {
        let (call, channel, hold) = self.open_call(protocol::CREATE, path)?;
        Ok(Pending::new(
            call,
            (self.task, channel, Rc::clone(&self.scratch), hold),
            complete_open,
        ))
    }

    pub fn start_open_directory(&self, path: &[u8]) -> Result<PendingDirectory<'a>, Error> {
        let (call, channel, hold) = self.open_call(protocol::OPEN_DIRECTORY, path)?;
        Ok(Pending::new(
            call,
            (
                self.task,
                channel,
                Arc::clone(&self.identity),
                Rc::clone(&self.scratch),
                hold,
            ),
            complete_directory,
        ))
    }

    pub fn start_metadata(&self, path: &[u8]) -> Result<PendingMetadata, Error> {
        let (request, hold) = self.path_message(protocol::METADATA, path)?;
        metadata_call(&self.channel, request, hold)
    }

    pub fn start_mkdir(&self, path: &[u8]) -> Result<PendingOp, Error> {
        self.start_path(protocol::MKDIR, path)
    }

    pub fn start_unlink(&self, path: &[u8]) -> Result<PendingOp, Error> {
        self.start_path(protocol::UNLINK, path)
    }

    pub fn start_rename(&self, source: &[u8], target: &[u8]) -> Result<PendingOp, Error> {
        self.start_pair(protocol::RENAME, source, target)
    }

    pub fn start_hard_link(&self, source: &[u8], target: &[u8]) -> Result<PendingOp, Error> {
        self.start_pair(protocol::HARD_LINK, source, target)
    }

    pub fn start_symlink(&self, target: &[u8], path: &[u8]) -> Result<PendingOp, Error> {
        let (request, hold) = self.symlink_message(target, path)?;
        op_call(&self.channel, request, hold)
    }

    pub fn start_read_link(&self, path: &[u8]) -> Result<PendingRead, Error> {
        let (request, hold) = self.path_message(protocol::READ_LINK, path)?;
        let (mut request, buffer) = output_request(&self.scratch, self.task, request, PAGE_SIZE)?;
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            (buffer, PAGE_SIZE - 1, hold),
            complete_read_held,
        ))
    }

    fn open_call(
        &self,
        method: u64,
        path: &[u8],
    ) -> Result<(Handle<runtime::Call>, Handle<Channel>, ScratchHold), Error> {
        let (mut request, channel, hold) = self.open_message(
            method,
            path,
            CHANNEL_RIGHTS | Rights::TRANSFER | Rights::DUPLICATE,
        )?;
        Ok((self.channel.start_call(&mut request)?, channel, hold))
    }

    fn start_path(&self, method: u64, path: &[u8]) -> Result<PendingOp, Error> {
        let (request, hold) = self.path_message(method, path)?;
        op_call(&self.channel, request, hold)
    }

    fn start_pair(&self, method: u64, source: &[u8], target: &[u8]) -> Result<PendingOp, Error> {
        let (request, hold) = self.pair_message(method, source, target)?;
        op_call(&self.channel, request, hold)
    }
}

impl File<'_> {
    pub fn start_read_link(&self) -> Result<PendingRead, Error> {
        let (mut request, buffer) = output_request(
            &self.scratch,
            self.task,
            Message::new(protocol::READ_LINK, &[])?,
            PAGE_SIZE,
        )?;
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            (buffer, PAGE_SIZE, ScratchHold::default()),
            complete_read_held,
        ))
    }

    pub fn start_statistics(&self) -> Result<PendingStatistics, Error> {
        statistics_call(
            &self.scratch,
            self.task,
            &self.channel,
            Message::new(protocol::STATFS, &[])?,
            ScratchHold::default(),
        )
    }

    pub fn start_metadata(&self) -> Result<PendingMetadata, Error> {
        metadata_call(
            &self.channel,
            Message::new(protocol::METADATA, &[])?,
            ScratchHold::default(),
        )
    }

    pub fn start_set_attributes(
        &self,
        attributes: crate::Attributes,
    ) -> Result<Pending<()>, Error> {
        empty_call(&self.channel, attributes_request(attributes)?)
    }

    pub fn start_read_at(&self, offset: usize, length: usize) -> Result<PendingRead, Error> {
        let (mut request, buffer) = self.read_message(offset, length)?;
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            (buffer, length, ScratchHold::default()),
            |(buffer, length, hold), response| {
                hold.recycle();
                complete_read((buffer, length), response)
            },
        ))
    }

    pub fn start_write_at(&self, offset: usize, input: &[u8]) -> Result<PendingWrite, Error> {
        let (mut request, buffer) = self.write_message(protocol::WRITE, offset, input)?;
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            (Arc::clone(&self.length), input.len(), buffer),
            |(length, limit, buffer), response| {
                buffer.recycle();
                complete_write((&length, limit), response)
            },
        ))
    }

    pub fn start_append(&self, input: &[u8]) -> Result<PendingAppend, Error> {
        let (mut request, buffer) = self.write_message(protocol::APPEND, 0, input)?;
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            (Arc::clone(&self.length), input.len(), buffer),
            |(length, limit, buffer), response| {
                buffer.recycle();
                complete_append((&length, limit), response)
            },
        ))
    }

    pub fn start_truncate(&self, size: usize) -> Result<PendingTruncate, Error> {
        Ok(Pending::new(
            self.channel
                .start_call(&mut Message::new(protocol::TRUNCATE, &[size as u64])?)?,
            (Arc::clone(&self.length), size),
            |(length, size), response| complete_truncate((&length, size), response),
        ))
    }

    pub fn start_size(&self) -> Result<PendingSize, Error> {
        Ok(Pending::new(
            self.channel
                .start_call(&mut Message::new(protocol::FILE_INFO, &[])?)?,
            Arc::clone(&self.length),
            |length, response| complete_size(&length, response),
        ))
    }

    pub fn start_fsync(&self) -> Result<Pending<()>, Error> {
        empty_call(&self.channel, Message::new(protocol::FSYNC, &[])?)
    }

    pub fn start_mapping_source(&self) -> Result<PendingMapping, Error> {
        Ok(Pending::new(
            self.channel
                .start_call(&mut Message::new(protocol::MAPPING_INFO, &[])?)?,
            self.channel.try_clone(CHANNEL_RIGHTS)?,
            |channel, response| {
                let mut response = protocol::response_status(response)?;
                let [granule, device, inode] = *response.words() else {
                    return Err(Error::InvalidData);
                };
                if response.handles().len() != 1 || !matches!(granule, 0 | 2097152) {
                    return Err(Error::InvalidData);
                }
                let state = response
                    .take_handle(0)
                    .unwrap()
                    .downcast()
                    .map_err(|_| Error::InvalidData)?;
                Ok(super::MappingSource {
                    channel,
                    state: runtime::memory::AtomicPageReader::new(&state)?,
                    granule: granule as usize,
                    device,
                    inode,
                })
            },
        ))
    }

    /// Probes the huge page size exposed by the file without blocking the caller.
    pub fn start_hugepage_info(&self) -> Result<PendingHugepageInfo, Error> {
        Ok(Pending::new(
            self.channel
                .start_call(&mut Message::new(protocol::HUGEPAGE_INFO, &[])?)?,
            (),
            |(), response| {
                let response = response_result(response)?;
                let [size] = *response.words() else {
                    return Err(Error::InvalidData);
                };
                usize::try_from(size).map_err(|_| Error::InvalidData)
            },
        ))
    }
}

impl Directory<'_> {
    pub fn start_statistics(&self) -> Result<PendingStatistics, Error> {
        self.file.start_statistics()
    }

    pub fn start_fsync(&self) -> Result<Pending<()>, Error> {
        self.file.start_fsync()
    }

    pub fn start_metadata(&self) -> Result<PendingMetadata, Error> {
        self.file.start_metadata()
    }

    pub fn start_set_attributes(
        &self,
        attributes: crate::Attributes,
    ) -> Result<Pending<()>, Error> {
        self.file.start_set_attributes(attributes)
    }

    pub fn start_read_dir(&self, cursor: usize) -> Result<PendingDirectoryPage, Error> {
        self.read_dir_call(&[cursor as u64])
    }

    pub fn start_read_dir_all(&self, cursor: usize) -> Result<PendingDirectoryPage, Error> {
        self.read_dir_call(&[cursor as u64, 1])
    }

    fn read_dir_call(&self, words: &[u64]) -> Result<PendingDirectoryPage, Error> {
        let (mut request, output) = output_request(
            &self.file.scratch,
            self.file.task,
            Message::new(protocol::LIST, words)?,
            PAGE_SIZE,
        )?;
        Ok(Pending::new(
            self.file.channel.start_call(&mut request)?,
            output,
            |output, response| {
                let response = response_result(response)?;
                let [count, length] = *response.words() else {
                    output.recycle();
                    return Err(Error::InvalidData);
                };
                if length > PAGE_SIZE as u64 || count > length / crate::DirEntry::HEADER_SIZE as u64
                {
                    output.recycle();
                    return Err(Error::InvalidData);
                }
                let mut bytes = [0; PAGE_SIZE];
                output.read(0, &mut bytes[..length as usize])?;
                output.recycle();
                directory_entries(&bytes[..length as usize], count as usize)
            },
        ))
    }
}

pub(super) fn empty_call(
    channel: &Handle<Channel>,
    mut request: Message,
) -> Result<Pending<()>, Error> {
    Ok(Pending::new(
        channel.start_call(&mut request)?,
        (),
        |(), response| complete_empty(response),
    ))
}

pub(super) fn op_call(
    channel: &Handle<Channel>,
    mut request: Message,
    hold: ScratchHold,
) -> Result<PendingOp, Error> {
    Ok(Pending::new(
        channel.start_call(&mut request)?,
        hold,
        complete_op,
    ))
}

pub(super) fn statistics_call(
    scratch: &Rc<ScratchPool>,
    task: &Handle<Task>,
    channel: &Handle<Channel>,
    request: Message,
    hold: ScratchHold,
) -> Result<PendingStatistics, Error> {
    let (mut request, output) = output_request(scratch, task, request, crate::Statistics::SIZE)?;
    Ok(Pending::new(
        channel.start_call(&mut request)?,
        (output, hold),
        |(output, hold), response| {
            hold.recycle();
            let response = response_result(response)?;
            if !response.words().is_empty() {
                output.recycle();
                return Err(Error::InvalidData);
            }
            let mut bytes = [0; crate::Statistics::SIZE];
            output.read(0, &mut bytes)?;
            output.recycle();
            crate::Statistics::decode(&bytes)
        },
    ))
}

pub(super) fn metadata_call(
    channel: &Handle<Channel>,
    mut request: Message,
    hold: ScratchHold,
) -> Result<PendingMetadata, Error> {
    Ok(Pending::new(
        channel.start_call(&mut request)?,
        hold,
        complete_metadata_held,
    ))
}
