// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use runtime::{
    Channel, Handle, Reply, Rights,
    ipc::{Message, ReceivedMessage, Transfer},
};

use crate::Error;

pub const START: u64 = 0;
pub const OPEN: u64 = 1;
pub const WINDOW: u64 = 2;
pub const WINDOW_IMMUTABLE: u64 = 1;
pub const WINDOW_CONTIGUOUS: u64 = 2;
pub const MAX_WINDOW_PAGES: usize = 16;
pub(crate) const STATUS_METADATA_POLICY: usize = 5;
pub(crate) const STATUS_METADATA: usize = 6;
pub(crate) const STATUS_METADATA_VALID: u64 = 1;
pub(crate) const STATUS_LOCAL_GROWTH: u64 = 2;
pub const CONNECT: u64 = 3;
pub const MOUNT: u64 = 4;
pub const UNMOUNT: u64 = 5;
pub const CREATE: u64 = 6;
pub const MKDIR: u64 = 7;
pub const UNLINK: u64 = 8;
pub const RENAME: u64 = 9;
pub const LIST: u64 = 10;
pub const WRITE: u64 = 11;
pub const TRUNCATE: u64 = 12;
pub const FILE_INFO: u64 = 13;
pub const FSYNC: u64 = 14;
pub const METADATA: u64 = 15;
pub const SET_ATTRIBUTES: u64 = 16;
pub(crate) const OBSERVE_ATTRIBUTES: u64 = 2;
pub const HARD_LINK: u64 = 17;
pub const SYMLINK: u64 = 18;
pub const READ_LINK: u64 = 19;
pub const APPEND: u64 = 20;
pub const OPEN_DIRECTORY: u64 = 21;
pub const RELATIVE: u64 = 22;
pub(crate) const CREATE_OWNER: u64 = 2;
pub(crate) const OBSERVE_RENAME: u64 = 1 << 32;
pub(crate) const OBSERVE_UNLINK: u64 = 1 << 32;
pub(crate) const TRACK_DENTRY: u64 = 1 << 32;
pub(crate) const OBSERVE_CREATE: u64 = 1 << 6;
pub(crate) const OPEN_CREATE_TIME: u64 = 1 << 5;
pub(crate) const CREATE_GROUP_COUNT_SHIFT: u32 = 2;
pub(crate) const MAX_CREATE_GROUPS: usize = 65536;
pub const DIRECTORY_PATH: u64 = 23;
pub const STATFS: u64 = 24;
pub const TMPFS: u64 = 25;
pub const SYNC: u64 = 26;
pub const MOUNT_TMPFS: u64 = 27;
pub const CONNECT_MOUNT: u64 = 29;
pub const UNMOUNT_MEMORY: u64 = 30;
pub const MOUNT_HUGEPAGES: u64 = 31;
pub const HUGEPAGE_INFO: u64 = 32;
pub const MAPPING_INFO: u64 = 34;
pub const MAP_PAGE: u64 = 35;
pub const VOLUME_INFO: u64 = 36;
pub const SET_FOREIGN_MOUNTS: u64 = 37;
pub const RESOLVE: u64 = 38;
pub const CLOSE: u64 = 39;
pub const EXPORT: u64 = 40;

pub const MOUNT_BLOCK: u64 = 41;
pub const REMOUNT_MEMORY: u64 = 42;
pub(crate) const MOUNT_NO_SYMLINK_FOLLOW: u64 = 1 << 63;
pub const MOUNT_TMPFS_READ_ONLY: u64 = 43;
pub const CREATE_ANONYMOUS: u64 = 44;
pub const CREATE_SOCKET: u64 = 45;
pub const ADD_SEALS: u64 = 46;
pub const REOPEN_FILE: u64 = 48;
pub const ALLOCATE_RANGE: u64 = 49;
pub const EXEC_METADATA: u64 = 50;
pub const MAKE_NODE: u64 = 51;
pub const MOUNT_IMAGE: u64 = 52;

pub const TOUCH_WRITE: u64 = 53;
pub const WRITEBACK_RANGE: u64 = 54;
pub const XATTR: u64 = 55;
pub const OPEN_INODE: u64 = 56;
pub const SEEK_DATA_OR_HOLE: u64 = 57;
pub const EXPIRE_MOUNT: u64 = 58;
pub const PREPARE_TMPFS: u64 = 59;
pub const ATTACH_TMPFS: u64 = 60;
pub const SYNCFS: u64 = 61;
pub const PREPARE_IMAGE: u64 = 62;
pub const RECONFIGURE_MOUNT: u64 = 63;

pub const SESSION_DENTRY: u64 = 64;

pub const BLOCK_FS_AUTO: u64 = 0;
pub const BLOCK_FS_EXT4: u64 = 1;
pub const BLOCK_FS_FAT32: u64 = 2;
pub const BLOCK_FS_EXT2: u64 = 3;
pub const BLOCK_FS_EXT3: u64 = 4;

pub(crate) fn block_mount_options(fs_type: Option<crate::BlockFsType>, read_only: bool) -> u64 {
    encode_block_fs_type(fs_type) | (u64::from(read_only) << 32)
}

pub(crate) fn decode_block_mount_options(
    raw: u64,
) -> Result<(Option<crate::BlockFsType>, bool), Error> {
    let read_only = match raw >> 32 {
        0 => false,
        1 => true,
        _ => return Err(Error::InvalidRequest),
    };
    Ok((decode_block_fs_type(raw & u64::from(u32::MAX))?, read_only))
}

pub(crate) fn encode_block_fs_type(fs_type: Option<crate::BlockFsType>) -> u64 {
    match fs_type {
        None => BLOCK_FS_AUTO,
        Some(crate::BlockFsType::Ext2) => BLOCK_FS_EXT2,
        Some(crate::BlockFsType::Ext3) => BLOCK_FS_EXT3,
        Some(crate::BlockFsType::Ext4) => BLOCK_FS_EXT4,
        Some(crate::BlockFsType::Fat32) => BLOCK_FS_FAT32,
    }
}

pub(crate) fn decode_block_fs_type(raw: u64) -> Result<Option<crate::BlockFsType>, Error> {
    match raw {
        BLOCK_FS_AUTO => Ok(None),
        BLOCK_FS_EXT2 => Ok(Some(crate::BlockFsType::Ext2)),
        BLOCK_FS_EXT3 => Ok(Some(crate::BlockFsType::Ext3)),
        BLOCK_FS_EXT4 => Ok(Some(crate::BlockFsType::Ext4)),
        BLOCK_FS_FAT32 => Ok(Some(crate::BlockFsType::Fat32)),
        _ => Err(Error::InvalidRequest),
    }
}

pub const SUCCESS: u64 = 0;
macro_rules! statuses {
    ($($name:ident = $value:literal => $error:ident),* $(,)?) => {
        $(pub const $name: u64 = $value;)*

        fn error_tag(error: Error) -> u64 {
            match error {
                $(Error::$error => $name,)*
                _ => UNAVAILABLE,
            }
        }

        pub(crate) fn tag_error(tag: u64) -> Error {
            match tag {
                $($name => Error::$error,)*
                _ => Error::InvalidData,
            }
        }
    };
}

statuses! {
    INVALID_REQUEST = 1 => InvalidRequest,
    NOT_FOUND = 2 => NotFound,
    IS_DIRECTORY = 3 => IsDirectory,
    UNAVAILABLE = 4 => Unavailable,
    BUSY = 5 => Busy,
    READ_ONLY = 6 => ReadOnly,
    NO_SPACE = 7 => NoSpace,
    ALREADY_EXISTS = 8 => AlreadyExists,
    NOT_EMPTY = 9 => NotEmpty,
    CROSS_DEVICE = 10 => CrossDevice,
    NOT_DIRECTORY = 11 => NotDirectory,
    IO = 12 => Io,
    FILE_TOO_LARGE = 13 => FileTooLarge,
    TOO_MANY_LINKS = 14 => TooManyLinks,
    NAME_TOO_LONG = 15 => NameTooLong,
    UNSUPPORTED = 16 => Unsupported,
    INVALID_DATA = 17 => InvalidData,
    SEALED = 18 => Sealed,
    TEXT_BUSY = 19 => TextBusy,
    ACCESS_DENIED = 20 => AccessDenied,
    OPERATION_NOT_PERMITTED = 21 => OperationNotPermitted,
    NO_ATTRIBUTE = 22 => NoAttribute,
    BUFFER_TOO_SMALL = 23 => BufferTooSmall,
    TOO_BIG = 24 => TooBig,
    RETRY = 25 => Retry,
}

pub const CHANNEL_RIGHTS: Rights = Rights::READ_WRITE.union(Rights::WAIT);

pub fn transfer<T: runtime::Object>(
    message: &mut Message,
    handle: Handle<T>,
    rights: Rights,
) -> Result<(), Error> {
    message
        .push(Transfer {
            handle: handle.into(),
            rights,
        })
        .map_err(|_| Error::InvalidRequest)
}

/// Builds an IPC message that appends `bytes` inline after `header` when they fit in message words.
pub(crate) fn message_with_inline(tag: u64, header: &[u64], bytes: &[u8]) -> Option<Message> {
    if bytes.is_empty() {
        return None;
    }
    let inline_words = bytes.len().div_ceil(8);
    let total = header.len().checked_add(inline_words)?;
    if total > runtime::ipc::MESSAGE_WORDS {
        return None;
    }
    let mut words = [0u64; runtime::ipc::MESSAGE_WORDS];
    words[..header.len()].copy_from_slice(header);
    for (index, chunk) in bytes.chunks(8).enumerate() {
        let mut raw = [0u8; 8];
        raw[..chunk.len()].copy_from_slice(chunk);
        words[header.len() + index] = u64::from_le_bytes(raw);
    }
    Message::new(tag, &words[..total]).ok()
}

/// Extracts `length` non-NUL bytes packed by [`message_with_inline`], rejecting non-zero padding.
pub(crate) fn unpack_inline(words: &[u64], length: usize) -> Result<alloc::vec::Vec<u8>, Error> {
    if length == 0 || length > runtime::ipc::MESSAGE_WORDS * 8 || words.len() != length.div_ceil(8)
    {
        return Err(Error::InvalidRequest);
    }
    let mut out = alloc::vec::Vec::with_capacity(length);
    for (index, &word) in words.iter().enumerate() {
        let raw = word.to_le_bytes();
        let take = (length - index * 8).min(8);
        out.extend_from_slice(&raw[..take]);
        if raw[take..].iter().any(|&byte| byte != 0) {
            return Err(Error::InvalidRequest);
        }
    }
    if out.contains(&0) {
        return Err(Error::InvalidRequest);
    }
    Ok(out)
}

/// Sends a request and returns the raw reply.
///
/// The caller validates the status, payload, and transferred handles.
pub(crate) fn call_with_reply(
    channel: &impl RequestChannel,
    message: &mut Message,
    deadline: u64,
) -> Result<ReceivedMessage, Error> {
    if matches!(deadline, 0 | u64::MAX) {
        return Err(Error::InvalidRequest);
    }
    channel.call(message, Some(deadline)).map_err(Error::Call)
}

pub fn call(
    channel: &impl RequestChannel,
    message: &mut Message,
    deadline: u64,
) -> Result<ReceivedMessage, Error> {
    response_result(call_with_reply(channel, message, deadline)?)
}

pub(crate) fn response_result(response: ReceivedMessage) -> Result<ReceivedMessage, Error> {
    let response = response_status(response)?;
    if !response.handles().is_empty() {
        return Err(Error::InvalidData);
    }
    Ok(response)
}

pub(crate) fn response_status(response: ReceivedMessage) -> Result<ReceivedMessage, Error> {
    if response.tag == SUCCESS {
        return Ok(response);
    }
    if !response.words().is_empty() || !response.handles().is_empty() {
        return Err(Error::InvalidData);
    }
    Err(tag_error(response.tag))
}

pub fn respond(reply: Handle<Reply>, result: Result<Message, Error>) -> Result<(), Error> {
    let mut message = match result {
        Ok(message) => message,
        Err(error) => Message::new(error_tag(error), &[])?,
    };
    match reply.send(&mut message) {
        Ok(()) | Err(runtime::Error::Kernel(runtime::KernelError::InvalidState)) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// A native connection or one multiplexed file identity on that connection.
pub trait RequestChannel {
    fn start_call(&self, message: &mut Message) -> Result<Handle<runtime::Call>, runtime::Error>;
    fn call(
        &self,
        message: &mut Message,
        deadline: Option<u64>,
    ) -> Result<ReceivedMessage, runtime::ipc::CallError>;
}

impl RequestChannel for Handle<Channel> {
    fn start_call(&self, message: &mut Message) -> Result<Handle<runtime::Call>, runtime::Error> {
        self.start_call(message)
    }
    fn call(
        &self,
        message: &mut Message,
        deadline: Option<u64>,
    ) -> Result<ReceivedMessage, runtime::ipc::CallError> {
        self.call(message, deadline)
    }
}

impl<T: RequestChannel> RequestChannel for alloc::rc::Rc<T> {
    fn start_call(&self, message: &mut Message) -> Result<Handle<runtime::Call>, runtime::Error> {
        (**self).start_call(message)
    }
    fn call(
        &self,
        message: &mut Message,
        deadline: Option<u64>,
    ) -> Result<ReceivedMessage, runtime::ipc::CallError> {
        (**self).call(message, deadline)
    }
}
