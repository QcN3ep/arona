// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! File open, create, and truncate options.

use crate::Error;

#[derive(Clone, Copy, Debug)]
pub struct OpenOptions {
    pub path_only: bool,
    pub write: bool,
    pub create: bool,
    pub exclusive: bool,
    pub truncate: bool,
    pub permissions: u16,
}

impl OpenOptions {
    pub(crate) fn validate(self) -> Result<(), Error> {
        if self.path_only && (self.write || self.create || self.exclusive || self.truncate) {
            return Err(Error::InvalidRequest);
        }
        if self.permissions & !0o7777 != 0 || self.exclusive && !self.create {
            return Err(Error::InvalidRequest);
        }
        Ok(())
    }

    pub(crate) fn encode(self) -> [u64; 2] {
        [
            u64::from(self.write)
                | u64::from(self.create) << 1
                | u64::from(self.exclusive) << 2
                | u64::from(self.truncate) << 3
                | u64::from(self.path_only) << 4,
            u64::from(self.permissions),
        ]
    }

    pub(crate) fn decode(flags: u64, permissions: u64) -> Result<Self, Error> {
        if flags & !31 != 0 || permissions > u64::from(u16::MAX) {
            return Err(Error::InvalidRequest);
        }
        let options = Self {
            path_only: flags & 16 != 0,
            write: flags & 1 != 0,
            create: flags & 2 != 0,
            exclusive: flags & 4 != 0,
            truncate: flags & 8 != 0,
            permissions: permissions as u16,
        };
        options.validate()?;
        Ok(options)
    }
}

/// Identity used by the file service to initialize a newly created inode.
#[derive(Clone, Copy, Debug)]
pub struct CreateOwner<'a> {
    pub uid: u32,
    pub gid: u32,
    pub groups: &'a [u32],
}

impl CreateOwner<'_> {
    /// Checks permission bits using this identity's effective filesystem credentials.
    pub fn permits(self, mode: u32, uid: u32, gid: u32, requested: u32) -> bool {
        if self.uid == 0 {
            return requested & 1 == 0 || mode & 0o170000 == 0o040000 || mode & 0o111 != 0;
        }
        let shift = if uid == self.uid {
            6
        } else if gid == self.gid || self.groups.contains(&gid) {
            3
        } else {
            0
        };
        (mode >> shift) & requested == requested
    }
}

// REFERENCE: https://github.com/torvalds/linux/blob/v6.12/fs/inode.c
pub(crate) fn creation_metadata(
    mut permissions: u16,
    directory: bool,
    owner: Option<CreateOwner<'_>>,
    parent_mode: u16,
    parent_gid: u32,
) -> (u16, u32, u32) {
    let Some(owner) = owner else {
        return (permissions, 0, 0);
    };
    let gid = if parent_mode & 0o2000 != 0 {
        if directory {
            permissions |= 0o2000;
        } else if permissions & 0o2010 == 0o2010
            && owner.uid != 0
            && parent_gid != owner.gid
            && !owner.groups.contains(&parent_gid)
        {
            permissions &= !0o2000;
        }
        parent_gid
    } else {
        owner.gid
    };
    (permissions, owner.uid, gid)
}
