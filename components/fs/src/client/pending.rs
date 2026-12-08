// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use alloc::{rc::Rc, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};
use runtime::{Handle, Rights, Task, ipc::Message};

use super::request::{attributes_request, output_request};
use super::response::{
    complete_append, complete_directory, complete_empty, complete_metadata_held, complete_op,
    complete_open, complete_read_held, complete_size, complete_truncate, directory_entries,
};
use super::scratch::{ScratchBuffer, ScratchHold, ScratchPool};
use super::{Client, Directory, File, PAGE_SIZE};
use crate::{
    Error, Metadata,
    protocol::{self, CHANNEL_RIGHTS, response_result},
};

pub type Pending<T, S = ()> = runtime::ipc::PendingCall<T, S, Error>;
pub type PendingOp = Pending<(), ScratchHold>;

/// File identity, extent, and permission fields captured under an executable lease.
pub struct ExecutableMetadata {
    pub size: u64,
    pub revision: u64,
    pub device: u64,
    pub inode: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

pub type PendingExecutableMetadata = Pending<ExecutableMetadata, Arc<AtomicUsize>>;
pub type PendingOpen<'a> = Pending<
    File<'a>,
    (
        &'a Handle<Task>,
        Rc<super::FileConnection>,
        Rc<ScratchPool>,
        ScratchHold,
    ),
>;
pub type PendingReopen<'a> = Pending<
    File<'a>,
    (
        &'a Handle<Task>,
        Rc<super::FileConnection>,
        Rc<ScratchPool>,
        ScratchHold,
        bool,
    ),
>;

fn reopen_file<'a>(
    (task, channel, scratch, hold, serial_writes): (
        &'a Handle<Task>,
        Rc<super::FileConnection>,
        Rc<ScratchPool>,
        ScratchHold,
        bool,
    ),
    response: runtime::ipc::ReceivedMessage,
) -> Result<File<'a>, Error> {
    let mut file = complete_open((task, channel, scratch, hold), response)?;
    file.serial_writes = serial_writes;
    Ok(file)
}

pub type PendingDirectory<'a> = Pending<
    Directory<'a>,
    (
        &'a Handle<Task>,
        Rc<super::FileConnection>,
        Arc<()>,
        Rc<ScratchPool>,
        ScratchHold,
    ),
>;
use super::{PendingRead, PendingWrite};
pub type PendingBytes = Pending<Vec<u8>, (ScratchBuffer, usize, ScratchHold)>;
/// A coherent local metadata snapshot or a service query for nodes without shared status.
#[must_use = "The metadata operation must be completed or canceled"]
pub enum PendingMetadata {
    Ready(Option<Metadata>),
    Rpc(Pending<Metadata, ScratchHold>),
    Refresh(Pending<Metadata, MetadataRefresh>),
}

pub struct MetadataRefresh(Rc<super::window::DataCache>);

impl PendingMetadata {
    pub fn call(&self) -> Option<&Handle<runtime::Call>> {
        match self {
            Self::Ready(_) => None,
            Self::Rpc(request) => Some(request.call()),
            Self::Refresh(request) => Some(request.call()),
        }
    }

    pub fn cancel(&self) -> Result<(), Error> {
        match self {
            Self::Ready(_) => Ok(()),
            Self::Rpc(request) => request.cancel(),
            Self::Refresh(request) => request.cancel(),
        }
    }

    pub fn try_complete(&mut self) -> Result<Metadata, Error> {
        match self {
            Self::Ready(metadata) => metadata
                .take()
                .ok_or_else(|| runtime::Error::Kernel(runtime::KernelError::InvalidState).into()),
            Self::Rpc(request) => request.try_complete(),
            Self::Refresh(request) => request.try_complete(),
        }
    }

    pub fn wait(&mut self, mode: runtime::ipc::WaitMode) -> Result<Metadata, Error> {
        match self {
            Self::Ready(_) => self.try_complete(),
            Self::Rpc(request) => request.wait(mode),
            Self::Refresh(request) => request.wait(mode),
        }
    }
}
pub struct PrefetchState(Rc<super::window::DataCache>, usize);
pub type PendingPrefetch = Pending<(), PrefetchState>;

pub type PendingStatistics = Pending<crate::Statistics, (ScratchBuffer, ScratchHold)>;
pub type PendingHugepageInfo = Pending<usize>;
pub type PendingPageMap = Pending<crate::FrameSlice>;
pub struct MappingState {
    channel: Rc<super::FileConnection>,
    data: Rc<super::window::DataCache>,
}
pub type PendingMapping = Pending<super::MappingSource, MappingState>;
pub type PendingAppend = Pending<(usize, usize), (Arc<AtomicUsize>, usize, ScratchBuffer)>;
pub type PendingSize = Pending<usize, Arc<AtomicUsize>>;
pub struct TruncateState {
    length: Arc<AtomicUsize>,
    size: usize,
    data: Option<Rc<super::window::DataCache>>,
}
pub type PendingTruncate = Pending<(), TruncateState>;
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

    /// Opens a fresh anonymous regular file in the file service's private tmpfs.
    pub fn start_create_anonymous(
        &self,
        mode: u16,
        uid: u32,
        gid: u32,
        seals: u32,
    ) -> Result<PendingOpen<'a>, Error> {
        let channel = self.file_connection()?;
        let mut request = Message::new(
            protocol::CREATE_ANONYMOUS,
            &[
                u64::from(mode),
                u64::from(uid),
                u64::from(gid),
                u64::from(seals),
            ],
        )?;
        channel.address(&mut request);
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            (
                self.task,
                channel,
                Rc::clone(&self.scratch),
                ScratchHold::default(),
            ),
            |state, response| {
                let mut file = complete_open(state, response)?;
                file.serial_writes = true;
                Ok(file)
            },
        ))
    }

    /// Opens an independently authorized session for a retained regular inode.
    pub fn start_reopen_regular(
        &self,
        source: &super::FileConnection,
        path_only: bool,
        write: bool,
        truncate: bool,
        serial_writes: bool,
    ) -> Result<PendingReopen<'a>, Error> {
        let source = source.same_channel_id(self)?;
        let channel = self.file_connection()?;
        let mode = u64::from(path_only) | (u64::from(write) << 1) | (u64::from(truncate) << 2);
        let mut request = Message::new(protocol::REOPEN_FILE, &[source, mode])?;
        channel.address(&mut request);
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            (
                self.task,
                channel,
                Rc::clone(&self.scratch),
                ScratchHold::default(),
                serial_writes,
            ),
            reopen_file,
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

    pub fn start_read_link(&self, path: &[u8]) -> Result<PendingBytes, Error> {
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
    ) -> Result<
        (
            Handle<runtime::Call>,
            Rc<super::FileConnection>,
            ScratchHold,
        ),
        Error,
    > {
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

impl<'a> File<'a> {
    pub fn start_read_link(&self) -> Result<PendingBytes, Error> {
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

    /// Acquires executable access and snapshots the protected inode.
    pub fn start_exec_metadata(&self) -> Result<PendingExecutableMetadata, Error> {
        Ok(Pending::new(
            self.channel
                .start_call(&mut Message::new(protocol::EXEC_METADATA, &[])?)?,
            Arc::clone(&self.length),
            |length, response| {
                let response = protocol::response_status(response)?;
                let [size, revision, device, inode, mode, uid, gid] = *response.words() else {
                    return Err(Error::InvalidData);
                };
                if !response.handles().is_empty() {
                    return Err(Error::InvalidData);
                }
                let metadata = ExecutableMetadata {
                    size,
                    revision,
                    device,
                    inode,
                    mode: u32::try_from(mode).map_err(|_| Error::InvalidData)?,
                    uid: u32::try_from(uid).map_err(|_| Error::InvalidData)?,
                    gid: u32::try_from(gid).map_err(|_| Error::InvalidData)?,
                };
                length.store(
                    usize::try_from(size).map_err(|_| Error::FileTooLarge)?,
                    Ordering::Relaxed,
                );
                Ok(metadata)
            },
        ))
    }

    pub fn start_metadata(&self) -> Result<PendingMetadata, Error> {
        if let Some(metadata) = self.local_metadata()? {
            return Ok(PendingMetadata::Ready(Some(metadata)));
        }
        if let Some(data) = self.data.borrow().as_ref().filter(|data| data.has_status()) {
            return Ok(PendingMetadata::Refresh(Pending::new(
                self.channel
                    .start_call(&mut Message::new(protocol::MAPPING_INFO, &[])?)?,
                MetadataRefresh(Rc::clone(data)),
                |MetadataRefresh(data), response| {
                    let mut response = protocol::response_status(response)?;
                    let [granule, _, _, status, completion] = *response.words() else {
                        return Err(Error::InvalidData);
                    };
                    if response.handles().len() != 2 || !matches!(granule, 0 | 2097152) {
                        return Err(Error::InvalidData);
                    }
                    let state = super::response::complete_frame(&mut response)?;
                    let completed = super::response::complete_frame(&mut response)?;
                    data.install_status(&state, status as usize, &completed, completion as usize)?;
                    data.metadata()?.ok_or(Error::InvalidData)
                },
            )));
        }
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

    pub fn start_touch_write(&self, time: crate::Timestamp) -> Result<Pending<()>, Error> {
        empty_call(
            &self.channel,
            Message::new(
                protocol::TOUCH_WRITE,
                &[time.seconds as u64, u64::from(time.nanoseconds)],
            )?,
        )
    }

    pub fn start_read_at(&self, offset: usize, length: usize) -> Result<PendingRead, Error> {
        PendingRead::file(self, offset, length, false)
    }

    /// Reads the requested bytes and allows a cold window to cover following pages.
    pub fn start_sequential_read_at(
        &self,
        offset: usize,
        length: usize,
    ) -> Result<PendingRead, Error> {
        PendingRead::file(self, offset, length, true)
    }

    /// Warms one bounded cache window without reading bytes into a client buffer.
    pub fn start_prefetch_at(
        &self,
        offset: usize,
        length: usize,
    ) -> Result<Option<PendingPrefetch>, Error> {
        let limit = super::window::MAX_TRANSFER;
        let length = if length == 0 { limit } else { length };
        let length = length
            .min(limit - offset % limit)
            .min((i64::MAX as usize).saturating_sub(offset));
        if length == 0 {
            return Ok(None);
        }
        let cache = self.data();
        let Some(missing) = cache.first_missing(offset, length, false)? else {
            return Ok(None);
        };
        let mut request = cache.request(missing, length - (missing - offset), false)?;
        Ok(Some(Pending::new(
            self.channel.start_call(&mut request)?,
            PrefetchState(cache, missing),
            |PrefetchState(cache, missing), response| cache.receive(response, missing, false),
        )))
    }

    pub fn start_write_at(&self, offset: usize, input: &[u8]) -> Result<PendingWrite<'a>, Error> {
        PendingWrite::file(self, offset, input)
    }

    pub fn start_append(&self, input: &[u8]) -> Result<PendingAppend, Error> {
        self.start_append_bounded(input, None)
    }

    /// Applies the optional file size limit at the end offset selected by the service.
    pub fn start_append_bounded(
        &self,
        input: &[u8],
        maximum: Option<usize>,
    ) -> Result<PendingAppend, Error> {
        let (mut request, buffer) = self.write_message(protocol::APPEND, 0, input, maximum)?;
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            (Arc::clone(&self.length), input.len(), buffer),
            |(length, limit, buffer), response| {
                buffer.recycle();
                complete_append((&length, limit), response)
            },
        ))
    }

    /// Applies a Linux-compatible file allocation mode to the requested byte range.
    pub fn start_allocate_range(
        &self,
        offset: usize,
        end: usize,
        mode: u32,
    ) -> Result<Pending<()>, Error> {
        empty_call(
            &self.channel,
            Message::new(
                protocol::ALLOCATE_RANGE,
                &[offset as u64, end as u64, u64::from(mode)],
            )?,
        )
    }

    pub fn start_add_seals(&self, seals: u32) -> Result<Pending<u32>, Error> {
        let mut request = Message::new(protocol::ADD_SEALS, &[u64::from(seals)])?;
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            (),
            |(), response| {
                let response = response_result(response)?;
                let [seals] = *response.words() else {
                    return Err(Error::InvalidData);
                };
                u32::try_from(seals).map_err(|_| Error::InvalidData)
            },
        ))
    }

    pub fn start_truncate(&self, size: usize) -> Result<PendingTruncate, Error> {
        Ok(Pending::new(
            self.channel
                .start_call(&mut Message::new(protocol::TRUNCATE, &[size as u64])?)?,
            TruncateState {
                length: Arc::clone(&self.length),
                size,
                data: self.data.borrow().clone(),
            },
            |state, response| {
                complete_truncate((&state.length, state.size), response)?;
                if let Some(cache) = state.data {
                    cache.size()?;
                }
                Ok(())
            },
        ))
    }

    /// Seeks to the next data or hole offset. A missing offset is returned as `None`.
    pub fn start_seek_data_or_hole(
        &self,
        offset: usize,
        data: bool,
    ) -> Result<Pending<Option<usize>>, Error> {
        let mut request = Message::new(
            protocol::SEEK_DATA_OR_HOLE,
            &[offset as u64, u64::from(data)],
        )?;
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            (),
            |(), response| {
                let response = response_result(response)?;
                if !response.handles().is_empty() {
                    return Err(Error::InvalidData);
                }
                match response.words() {
                    [] => Ok(None),
                    [position] => usize::try_from(*position)
                        .map(Some)
                        .map_err(|_| Error::InvalidData),
                    _ => Err(Error::InvalidData),
                }
            },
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

    /// Starts writeback of the filesystem containing this open inode.
    pub fn start_syncfs(&self) -> Result<Pending<()>, Error> {
        empty_call(&self.channel, Message::new(protocol::SYNCFS, &[])?)
    }

    /// Starts writeback of cached pages intersecting the half-open byte range.
    pub fn start_writeback_range(&self, offset: usize, end: usize) -> Result<Pending<()>, Error> {
        empty_call(
            &self.channel,
            Message::new(protocol::WRITEBACK_RANGE, &[offset as u64, end as u64])?,
        )
    }

    pub fn start_mapping_source(&self) -> Result<PendingMapping, Error> {
        Ok(Pending::new(
            self.channel
                .start_call(&mut Message::new(protocol::MAPPING_INFO, &[])?)?,
            MappingState {
                channel: self.channel.try_clone(CHANNEL_RIGHTS)?,
                data: self.data(),
            },
            |MappingState { channel, data }, response| {
                let mut response = protocol::response_status(response)?;
                let [granule, device, inode, status_offset, completion_offset] = *response.words()
                else {
                    return Err(Error::InvalidData);
                };
                if response.handles().len() != 2 || !matches!(granule, 0 | 2097152) {
                    return Err(Error::InvalidData);
                }
                let state = response
                    .take_handle(0)
                    .unwrap()
                    .downcast()
                    .map_err(|_| Error::InvalidData)?;
                let completion = response
                    .take_handle(0)
                    .unwrap()
                    .downcast()
                    .map_err(|_| Error::InvalidData)?;
                data.install_status(
                    &state,
                    status_offset as usize,
                    &completion,
                    completion_offset as usize,
                )?;
                Ok(super::MappingSource {
                    channel,
                    data,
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

    /// Starts writeback of the filesystem containing this open directory.
    pub fn start_syncfs(&self) -> Result<Pending<()>, Error> {
        self.file.start_syncfs()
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
    channel: &impl protocol::RequestChannel,
    mut request: Message,
) -> Result<Pending<()>, Error> {
    Ok(Pending::new(
        channel.start_call(&mut request)?,
        (),
        |(), response| complete_empty(response),
    ))
}

pub(super) fn op_call(
    channel: &impl protocol::RequestChannel,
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
    channel: &impl protocol::RequestChannel,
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
    channel: &impl protocol::RequestChannel,
    mut request: Message,
    hold: ScratchHold,
) -> Result<PendingMetadata, Error> {
    Ok(PendingMetadata::Rpc(Pending::new(
        channel.start_call(&mut request)?,
        hold,
        complete_metadata_held,
    )))
}
