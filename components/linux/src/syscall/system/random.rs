// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Entropy source reads and userspace buffer copying.

use super::{Pending as Operation, outcome};
use crate::{
    Services,
    process::Process,
    syscall::{
        Outcome,
        abi::{EFAULT, EINTR, EINVAL, EIO, EOPNOTSUPP, Errno, SyscallResult},
    },
};
use runtime::{Call, Handle};

pub(in crate::syscall) struct Pending {
    request: devmgr::rng::PendingRead,
    address: usize,
    length: usize,
    transferred: usize,
}

// REFERENCE: https://man7.org/linux/man-pages/man2/getrandom.2.html
pub(super) fn start<'a>(
    process: &Process<'a>,
    services: &Services<'_>,
    args: [usize; 6],
) -> Outcome<'a> {
    let [address, length, flags, ..] = args;
    if flags as u32 & !7 != 0 || flags & 6 == 6 {
        return Outcome::Complete(Err(EINVAL));
    }
    if length == 0 {
        return Outcome::Complete(Ok(0));
    }
    if length > isize::MAX as usize {
        return Outcome::Complete(Err(EINVAL));
    }
    if services.entropy.is_none() {
        return Outcome::Complete((|| {
            let mut bytes = alloc::vec![0; length.min(devmgr::rng::MAX_BYTES)];
            let generator = services.generator.as_ref().ok_or(EOPNOTSUPP)?;
            let mut transferred = 0;
            while transferred < length {
                let count = bytes.len().min(length - transferred);
                let result = generator
                    .random(&mut bytes[..count])
                    .map_err(|error| match error {
                        runtime::Error::Kernel(runtime::KernelError::InvalidState) => EOPNOTSUPP,
                        _ => EIO,
                    })
                    .and_then(|()| {
                        let target = address.checked_add(transferred).ok_or(EFAULT)?;
                        process
                            .address_space
                            .write(target, &bytes[..count])
                            .map_err(|_| EFAULT)
                    });
                if let Err(error) = result {
                    return if transferred == 0 {
                        Err(error)
                    } else {
                        Ok(transferred)
                    };
                }
                transferred += count;
            }
            Ok(transferred)
        })());
    }
    outcome((|| {
        let entropy = services.entropy.as_ref().ok_or(EOPNOTSUPP)?;
        Ok(Operation::Random(Pending {
            request: entropy
                .start_read(length.min(devmgr::rng::MAX_BYTES))
                .map_err(|_| EIO)?,
            address,
            length,
            transferred: 0,
        }))
    })())
}

impl Pending {
    pub fn call(&self) -> &Handle<Call> {
        self.request.call()
    }
    pub fn interrupt(&self) -> Option<SyscallResult> {
        (self.length > 256).then(|| self.result(EINTR))
    }

    fn result(&self, error: Errno) -> SyscallResult {
        if self.transferred == 0 {
            Err(error)
        } else {
            Ok(self.transferred)
        }
    }

    pub fn poll(
        &mut self,
        process: &Process<'_>,
        services: &Services<'_>,
    ) -> Option<SyscallResult> {
        loop {
            let bytes = match self.request.try_complete() {
                Err(devmgr::Error::Runtime(runtime::Error::Kernel(
                    runtime::KernelError::WouldBlock,
                ))) => return None,
                Err(_) => return Some(self.result(EIO)),
                Ok(bytes) if !bytes.is_empty() => bytes,
                Ok(_) => return Some(self.result(EIO)),
            };
            let result = self
                .address
                .checked_add(self.transferred)
                .ok_or(EFAULT)
                .and_then(|address| {
                    process
                        .address_space
                        .write(address, &bytes)
                        .map_err(|_| EFAULT)
                });
            if let Err(error) = result {
                return Some(self.result(error));
            }
            self.transferred += bytes.len();
            if self.transferred == self.length {
                return Some(Ok(self.transferred));
            }
            self.request = match services
                .entropy
                .as_ref()
                .unwrap()
                .start_read((self.length - self.transferred).min(devmgr::rng::MAX_BYTES))
            {
                Ok(request) => request,
                Err(_) => return Some(self.result(EIO)),
            };
        }
    }
}
