// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! UTS names shared by every guest process of one Linux service.

/// Linux allows 64 bytes plus the trailing NUL.
pub(crate) const FIELD_SIZE: usize = 65;

pub(crate) struct Names {
    pub hostname: [u8; FIELD_SIZE],
    pub domainname: [u8; FIELD_SIZE],
}

impl Default for Names {
    fn default() -> Self {
        let mut hostname = [0; FIELD_SIZE];
        let mut domainname = [0; FIELD_SIZE];
        let default_hostname = b"arona";
        let default_domainname = b"(none)";
        hostname[..default_hostname.len()].copy_from_slice(default_hostname);
        domainname[..default_domainname.len()].copy_from_slice(default_domainname);
        Self {
            hostname,
            domainname,
        }
    }
}
