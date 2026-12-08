// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Mounted volume identities, roots, and capacity information.

use crate::{BlockFsType, Error, Metadata, Statistics, protocol};
use alloc::vec::Vec;

pub struct Volume {
    pub path: Vec<u8>,
    pub root: Metadata,
    pub statistics: Statistics,
    pub source: Vec<u8>,
    pub block_type: Option<BlockFsType>,
}

impl Volume {
    pub(crate) const MAX_BYTES: usize = 3 * 4096;
    const RECORDS: usize = Metadata::SIZE + Statistics::SIZE;
    const HEADER: usize = Self::RECORDS + 16;

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut bytes = self.root.encode().to_vec();
        bytes.extend_from_slice(&self.statistics.encode());
        bytes.extend_from_slice(&protocol::encode_block_fs_type(self.block_type).to_le_bytes());
        bytes.extend_from_slice(&(self.path.len() as u64).to_le_bytes());
        bytes.extend_from_slice(&self.path);
        bytes.extend_from_slice(&self.source);
        bytes
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() <= Self::HEADER || bytes.len() >= Self::MAX_BYTES {
            return Err(Error::InvalidData);
        }
        let block_type = protocol::decode_block_fs_type(u64::from_le_bytes(
            bytes[Self::RECORDS..Self::RECORDS + 8].try_into().unwrap(),
        ))
        .map_err(|_| Error::InvalidData)?;
        let path_len =
            u64::from_le_bytes(bytes[Self::RECORDS + 8..Self::HEADER].try_into().unwrap());
        let (path, source) = bytes[Self::HEADER..]
            .split_at_checked(usize::try_from(path_len).map_err(|_| Error::InvalidData)?)
            .ok_or(Error::InvalidData)?;
        if !path.starts_with(b"/")
            || path.len() > 4097
            || path.contains(&0)
            || source.len() >= 4096
            || source.contains(&0)
        {
            return Err(Error::InvalidData);
        }
        let root = Metadata::decode(bytes[..Metadata::SIZE].try_into().unwrap())?;
        if crate::FileType::from_mode(root.mode) != crate::FileType::Directory {
            return Err(Error::InvalidData);
        }
        Ok(Self {
            path: path.to_vec(),
            root,
            block_type,
            source: source.to_vec(),
            statistics: Statistics::decode(
                bytes[Metadata::SIZE..Self::RECORDS].try_into().unwrap(),
            )?,
        })
    }
}
