// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux user and group credentials, identity transitions, and access identities.

use alloc::rc::Rc;

use crate::syscall::abi::{EINVAL, EPERM, Errno};

const NO_CHANGE: u32 = u32::MAX;

/// Real, effective, and saved user and group identities inherited by child processes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Credentials {
    pub uid: u32,
    pub euid: u32,
    pub suid: u32,
    pub gid: u32,
    pub egid: u32,
    pub sgid: u32,
    pub groups: Rc<[u32]>,
}

impl Default for Credentials {
    fn default() -> Self {
        Self {
            uid: 0,
            euid: 0,
            suid: 0,
            gid: 0,
            egid: 0,
            sgid: 0,
            groups: Rc::from([]),
        }
    }
}

/// User, primary group, and supplementary groups evaluated for one access check.
#[derive(Clone)]
pub(crate) struct AccessIdentity {
    pub uid: u32,
    pub gid: u32,
    pub groups: Rc<[u32]>,
}

impl AccessIdentity {
    pub fn root() -> Self {
        Self {
            uid: 0,
            gid: 0,
            groups: Rc::from([]),
        }
    }

    pub fn in_group(&self, gid: u32) -> bool {
        self.gid == gid || self.groups.contains(&gid)
    }
}

impl Credentials {
    pub fn effective(&self) -> AccessIdentity {
        AccessIdentity {
            uid: self.euid,
            gid: self.egid,
            groups: Rc::clone(&self.groups),
        }
    }

    pub fn real(&self) -> AccessIdentity {
        AccessIdentity {
            uid: self.uid,
            gid: self.gid,
            groups: Rc::clone(&self.groups),
        }
    }

    pub(crate) fn is_effective_root(&self) -> bool {
        self.euid == 0
    }

    pub(crate) fn set_user(&mut self, value: u32) -> Result<(), Errno> {
        if value == NO_CHANGE {
            return Err(EINVAL);
        }
        if self.is_effective_root() {
            self.uid = value;
            self.euid = value;
            self.suid = value;
            Ok(())
        } else if value == self.uid || value == self.suid {
            self.euid = value;
            Ok(())
        } else {
            Err(EPERM)
        }
    }

    pub(crate) fn set_group(&mut self, value: u32) -> Result<(), Errno> {
        if value == NO_CHANGE {
            return Err(EINVAL);
        }
        if self.is_effective_root() {
            self.gid = value;
            self.egid = value;
            self.sgid = value;
            Ok(())
        } else if value == self.gid || value == self.sgid {
            self.egid = value;
            Ok(())
        } else {
            Err(EPERM)
        }
    }

    // REFERENCE: https://man7.org/linux/man-pages/man2/setreuid.2.html
    pub(crate) fn set_reuid(&mut self, real: u32, effective: u32) -> Result<(), Errno> {
        if !self.is_effective_root()
            && ((real != NO_CHANGE && real != self.uid && real != self.euid)
                || (effective != NO_CHANGE
                    && ![self.uid, self.euid, self.suid].contains(&effective)))
        {
            return Err(EPERM);
        }
        let save = real != NO_CHANGE || (effective != NO_CHANGE && effective != self.uid);
        if real != NO_CHANGE {
            self.uid = real;
        }
        if effective != NO_CHANGE {
            self.euid = effective;
        }
        if save {
            self.suid = self.euid;
        }
        Ok(())
    }

    pub(crate) fn set_regid(&mut self, real: u32, effective: u32) -> Result<(), Errno> {
        if !self.is_effective_root()
            && ((real != NO_CHANGE && real != self.gid && real != self.egid)
                || (effective != NO_CHANGE
                    && ![self.gid, self.egid, self.sgid].contains(&effective)))
        {
            return Err(EPERM);
        }
        let save = real != NO_CHANGE || (effective != NO_CHANGE && effective != self.gid);
        if real != NO_CHANGE {
            self.gid = real;
        }
        if effective != NO_CHANGE {
            self.egid = effective;
        }
        if save {
            self.sgid = self.egid;
        }
        Ok(())
    }

    pub(crate) fn set_resuid(
        &mut self,
        real: u32,
        effective: u32,
        saved: u32,
    ) -> Result<(), Errno> {
        let values = [real, effective, saved];
        if !self.is_effective_root()
            && !values.iter().all(|value| {
                *value == NO_CHANGE
                    || *value == self.uid
                    || *value == self.euid
                    || *value == self.suid
            })
        {
            return Err(EPERM);
        }
        if values[0] != NO_CHANGE {
            self.uid = values[0];
        }
        if values[1] != NO_CHANGE {
            self.euid = values[1];
        }
        if values[2] != NO_CHANGE {
            self.suid = values[2];
        }
        Ok(())
    }

    pub(crate) fn set_resgid(
        &mut self,
        real: u32,
        effective: u32,
        saved: u32,
    ) -> Result<(), Errno> {
        let values = [real, effective, saved];
        if !self.is_effective_root()
            && !values.iter().all(|value| {
                *value == NO_CHANGE
                    || *value == self.gid
                    || *value == self.egid
                    || *value == self.sgid
            })
        {
            return Err(EPERM);
        }
        if values[0] != NO_CHANGE {
            self.gid = values[0];
        }
        if values[1] != NO_CHANGE {
            self.egid = values[1];
        }
        if values[2] != NO_CHANGE {
            self.sgid = values[2];
        }
        Ok(())
    }
}
