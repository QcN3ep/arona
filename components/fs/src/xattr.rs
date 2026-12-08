// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Extended attribute requests and the tmpfs namespace policy.

use crate::{CreateOwner, Error, FileType, Metadata};
use alloc::vec::Vec;

pub const MAX_XATTR_NAME: usize = 255;
pub const MAX_XATTR_SIZE: usize = 65536;

#[derive(Clone, Copy)]
pub enum XattrMode {
    Upsert,
    Create,
    Replace,
}

#[derive(Clone, Copy)]
pub enum Xattr<'a> {
    Get(&'a [u8]),
    List,
    Set {
        name: &'a [u8],
        value: &'a [u8],
        mode: XattrMode,
    },
    Remove(&'a [u8]),
}

impl Xattr<'_> {
    pub(crate) fn name(&self) -> Option<&[u8]> {
        match self {
            Self::List => None,
            Self::Get(name) | Self::Remove(name) | Self::Set { name, .. } => Some(name),
        }
    }

    pub(crate) fn mutates(&self) -> bool {
        matches!(self, Self::Set { .. } | Self::Remove(_))
    }

    pub(crate) fn validate(&self) -> Result<(), Error> {
        if let Some(name) = self.name() {
            if name.len() > MAX_XATTR_NAME {
                return Err(Error::BufferTooSmall);
            }
            if name.is_empty() || name.contains(&0) {
                return Err(Error::InvalidRequest);
            }
        }
        if let Self::Set { value, .. } = self
            && value.len() > MAX_XATTR_SIZE
        {
            return Err(Error::TooBig);
        }
        Ok(())
    }
}

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/fs/xattr.c?h=v6.12
pub(crate) fn permit(op: Xattr<'_>, owner: CreateOwner<'_>, info: Metadata) -> Result<(), Error> {
    let Some(name) = op.name() else {
        return Ok(());
    };
    let write = op.mutates();
    let denied = if write {
        Error::OperationNotPermitted
    } else {
        Error::NoAttribute
    };
    if name.starts_with(b"trusted.") && name.len() > b"trusted.".len() {
        return if owner.uid == 0 { Ok(()) } else { Err(denied) };
    }
    if !name.starts_with(b"user.") || name.len() == b"user.".len() {
        return Err(Error::Unsupported);
    }
    let kind = FileType::from_mode(info.mode);
    if !matches!(kind, FileType::Regular | FileType::Directory) {
        return Err(denied);
    }
    if write
        && kind == FileType::Directory
        && info.mode & 0o1000 != 0
        && owner.uid != 0
        && owner.uid != info.uid
    {
        return Err(Error::OperationNotPermitted);
    }
    if !owner.permits(info.mode, info.uid, info.gid, if write { 2 } else { 4 }) {
        return Err(Error::AccessDenied);
    }
    Ok(())
}

pub(crate) fn list(
    attributes: &alloc::collections::BTreeMap<Vec<u8>, Vec<u8>>,
    owner: CreateOwner<'_>,
) -> Result<Vec<u8>, Error> {
    let mut names = Vec::new();
    for name in attributes.keys() {
        if owner.uid != 0 && name.starts_with(b"trusted.") {
            continue;
        }
        if names.len() + name.len() + 1 > MAX_XATTR_SIZE {
            return Err(Error::TooBig);
        }
        names.extend_from_slice(name);
        names.push(0);
    }
    Ok(names)
}

pub(crate) const HEADER_SIZE: usize = 5 * 8;

impl Xattr<'_> {
    pub(crate) fn code(self) -> u64 {
        match self {
            Self::Get(_) => 0,
            Self::List => 1,
            Self::Set {
                mode: XattrMode::Upsert,
                ..
            } => 2,
            Self::Set {
                mode: XattrMode::Create,
                ..
            } => 3,
            Self::Set {
                mode: XattrMode::Replace,
                ..
            } => 4,
            Self::Remove(_) => 5,
        }
    }

    pub(crate) fn decode<'a>(
        code: u64,
        name: &'a [u8],
        value: &'a [u8],
    ) -> Result<Xattr<'a>, Error> {
        let operation = match code {
            0 if value.is_empty() => Xattr::Get(name),
            1 if name.is_empty() && value.is_empty() => Xattr::List,
            2..=4 => Xattr::Set {
                name,
                value,
                mode: match code {
                    2 => XattrMode::Upsert,
                    3 => XattrMode::Create,
                    _ => XattrMode::Replace,
                },
            },
            5 if value.is_empty() => Xattr::Remove(name),
            _ => return Err(Error::InvalidRequest),
        };
        operation.validate()?;
        Ok(operation)
    }
}
