// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Creation of anonymous regular memory files.

use super::{Pending, completion, filesystem_error, outcome};
use crate::{
    elf::PAGE_SIZE,
    file::{Descriptor, Memfd, OpenFileDescription},
    process::Process,
    syscall::{
        Outcome,
        abi::{EBADF, EBUSY, EFAULT, EINVAL, EMFILE, EOPNOTSUPP, EPERM, Errno, SyscallResult},
    },
};
use alloc::{rc::Rc, vec::Vec};
use runtime::{Call, Handle};

// REFERENCE: https://man7.org/linux/man-pages/man2/memfd_create.2.html
const MFD_CLOEXEC: u32 = 1;
const MFD_ALLOW_SEALING: u32 = 2;
const MFD_HUGETLB: u32 = 4;
const MFD_NOEXEC_SEAL: u32 = 8;
const MFD_EXEC: u32 = 16;
const MFD_HUGE_MASK: u32 = 0x3f << 26;
const NAME_PREFIX: &[u8] = b"memfd:";
const NAME_MAX: usize = 255 - NAME_PREFIX.len();
const O_RDWR: u32 = 2;
const O_LARGEFILE: u32 = 0x8000;

pub(super) fn start<'a>(
    process: &Process<'_>,
    files: &fs::Client<'a>,
    args: [usize; 6],
) -> Outcome<'a> {
    outcome((|| {
        let flags = args[1] as u32;
        let mut allowed =
            MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_HUGETLB | MFD_NOEXEC_SEAL | MFD_EXEC;
        if flags & MFD_HUGETLB != 0 {
            allowed |= MFD_HUGE_MASK;
        }
        if flags & !allowed != 0
            || flags & (MFD_NOEXEC_SEAL | MFD_EXEC) == MFD_NOEXEC_SEAL | MFD_EXEC
        {
            return Err(EINVAL);
        }
        let name = import_name(process, args[0])?;
        // TODO: Add hugetlb-backed memory files and sealing of execute permissions.
        if flags & (MFD_HUGETLB | MFD_NOEXEC_SEAL) != 0 {
            return Err(EOPNOTSUPP);
        }
        let seals = if flags & MFD_ALLOW_SEALING == 0 {
            fs::SEAL_SEAL
        } else {
            0
        };
        let request = files
            .start_create_anonymous(
                0o777,
                process.credentials.euid,
                process.credentials.egid,
                seals,
            )
            .map_err(filesystem_error)?;
        Ok(Pending::Memfd(Create {
            request,
            name,
            flags,
            seals,
        }))
    })())
}

fn import_name(process: &Process<'_>, address: usize) -> Result<Vec<u8>, Errno> {
    let mut bytes = [0; NAME_MAX + 1];
    let mut used = 0;
    while used < bytes.len() {
        let address = address.checked_add(used).ok_or(EFAULT)?;
        let end = used + (bytes.len() - used).min(PAGE_SIZE - address % PAGE_SIZE);
        process
            .address_space
            .read(address, &mut bytes[used..end])
            .map_err(|_| EFAULT)?;
        if let Some(length) = bytes[used..end].iter().position(|byte| *byte == 0) {
            let mut name = b"/".to_vec();
            name.extend_from_slice(NAME_PREFIX);
            name.extend_from_slice(&bytes[..used + length]);
            name.extend_from_slice(b" (deleted)");
            return Ok(name);
        }
        used = end;
    }
    Err(EINVAL)
}

pub(in crate::syscall) struct Create<'a> {
    request: fs::client::PendingOpen<'a>,
    name: Vec<u8>,
    flags: u32,
    seals: u32,
}

impl<'a> Create<'a> {
    pub fn call(&self) -> &Handle<Call> {
        self.request.call()
    }

    pub fn poll(&mut self, process: &mut Process<'a>) -> Option<SyscallResult> {
        let file = completion(self.request.try_complete())?;
        Some(file.map_err(filesystem_error).and_then(|file| {
            let descriptor = Descriptor::memory_file(
                file,
                O_RDWR | O_LARGEFILE,
                self.flags & MFD_CLOEXEC != 0,
                Rc::new(core::mem::take(&mut self.name)),
                self.seals,
            );
            process.files.insert(descriptor, 0).ok_or(EMFILE)
        }))
    }
}

pub(super) const F_ADD_SEALS: u32 = 1033;
pub(super) const F_GET_SEALS: u32 = 1034;
const SUPPORTED_SEALS: u32 = fs::SEAL_SEAL | fs::SEAL_SHRINK | fs::SEAL_GROW | fs::SEAL_WRITE;

pub(super) fn get_seals(description: &OpenFileDescription<'_>) -> SyscallResult {
    let OpenFileDescription::Regular {
        memfd: Some(memfd), ..
    } = description
    else {
        return Err(EINVAL);
    };
    Ok(memfd.seals.get() as usize)
}

pub(super) fn add_seals<'a>(process: &Process<'a>, fd: usize, argument: usize) -> Outcome<'a> {
    outcome((|| {
        let index = super::fd(fd)?;
        let description = &process.files.get(index).ok_or(EBADF)?.description;
        if description.path_only() {
            return Err(EBADF);
        }
        let OpenFileDescription::Regular {
            file,
            memfd: Some(memfd),
            flags,
            ..
        } = description.as_ref()
        else {
            return Err(EINVAL);
        };
        let requested = argument as u32;
        let previous = memfd.seals.get();
        if flags.get() & 3 == 0 || previous & fs::SEAL_SEAL != 0 {
            return Err(EPERM);
        }
        if requested & !SUPPORTED_SEALS != 0 {
            return Err(EINVAL);
        }
        if memfd.sealing.get() || requested & fs::SEAL_WRITE != 0 && memfd.writable_mappings() {
            return Err(EBUSY);
        }
        let request = file.start_add_seals(requested).map_err(filesystem_error)?;
        memfd.sealing.set(true);
        memfd.seals.set(previous | requested);
        Ok(Pending::SealMemfd(Seal {
            request,
            state: Rc::clone(memfd),
            previous,
        }))
    })())
}

pub(in crate::syscall) struct Seal {
    request: fs::client::Pending<u32>,
    state: Rc<Memfd>,
    previous: u32,
}

impl Seal {
    pub fn call(&self) -> &Handle<Call> {
        self.request.call()
    }

    pub fn poll(&mut self) -> Option<SyscallResult> {
        let result = completion(self.request.try_complete())?;
        self.state.seals.set(result.unwrap_or(self.previous));
        Some(result.map(|_| 0).map_err(filesystem_error))
    }
}

impl Drop for Seal {
    fn drop(&mut self) {
        // The file service may already have committed the seals if the caller exited.
        self.state.sealing.set(false);
    }
}
