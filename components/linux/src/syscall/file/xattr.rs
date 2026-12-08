// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux pathname and descriptor interfaces for extended attributes.

use super::{
    Pending, completion, fd, filesystem_error, open::creation_owner, outcome, resolve::Prepared,
};
use crate::{
    Services,
    file::OpenFileDescription,
    process::Process,
    syscall::{
        Outcome,
        abi::{self, E2BIG, EBADF, EFAULT, EINVAL, EOPNOTSUPP, ERANGE, Errno, SyscallResult},
    },
};
use alloc::{boxed::Box, rc::Rc, vec, vec::Vec};
use fs::{MAX_XATTR_NAME, MAX_XATTR_SIZE, Xattr, XattrMode, client::XattrRequest};

pub(in crate::syscall) struct Attribute<'a> {
    request: fs::client::PendingXattr,
    output: usize,
    _description: Option<Rc<OpenFileDescription<'a>>>,
}

pub(super) fn start<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    services: &Services<'_>,
    number: usize,
    args: [usize; 6],
    paths: &mut Prepared<'a>,
) -> Outcome<'a> {
    outcome((|| {
        let owner = creation_owner(process);
        let name;
        let value;
        let (operation, output, capacity) = match number {
            abi::LISTXATTR | abi::LLISTXATTR | abi::FLISTXATTR => {
                (Xattr::List, args[1], args[2].min(MAX_XATTR_SIZE))
            }
            abi::SETXATTR | abi::LSETXATTR | abi::FSETXATTR => {
                let mode = match args[4] as u32 {
                    0 => XattrMode::Upsert,
                    1 => XattrMode::Create,
                    2 => XattrMode::Replace,
                    _ => return Err(EINVAL),
                };
                name = read_name(process, args[1])?;
                if args[3] > MAX_XATTR_SIZE {
                    return Err(E2BIG);
                }
                value = read_value(process, args[2], args[3])?;
                (
                    Xattr::Set {
                        name: &name,
                        value: &value,
                        mode,
                    },
                    0,
                    0,
                )
            }
            abi::REMOVEXATTR | abi::LREMOVEXATTR | abi::FREMOVEXATTR => {
                name = read_name(process, args[1])?;
                (Xattr::Remove(&name), 0, 0)
            }
            _ => {
                name = read_name(process, args[1])?;
                (Xattr::Get(&name), args[2], args[3].min(MAX_XATTR_SIZE))
            }
        };
        let changed = if matches!(operation, Xattr::Set { .. } | Xattr::Remove(_)) {
            services.realtime().ok().map(|(time, _)| fs::Timestamp {
                seconds: time.seconds,
                nanoseconds: time.nanoseconds,
            })
        } else {
            None
        };
        let input = XattrRequest {
            owner,
            operation,
            capacity,
            changed,
        };
        let (request, description) = if matches!(
            number,
            abi::FSETXATTR | abi::FGETXATTR | abi::FLISTXATTR | abi::FREMOVEXATTR
        ) {
            let descriptor = process.files.get(fd(args[0])?).ok_or(EBADF)?;
            if descriptor.description.path_only() {
                return Err(EBADF);
            }
            let request = match descriptor.description.as_ref() {
                OpenFileDescription::Regular { file, .. }
                | OpenFileDescription::Pipe {
                    node: Some(crate::file::pipe::NamedNode { file, .. }),
                    ..
                } => file.start_xattr(input),
                OpenFileDescription::Directory { session, .. } => session.start_xattr(input),
                _ => return Err(EOPNOTSUPP),
            };
            (request, Some(Rc::clone(&descriptor.description)))
        } else {
            let resolved = paths.take()?;
            if resolved.local {
                return Err(if resolved.info.is_some() {
                    EOPNOTSUPP
                } else {
                    abi::ENOENT
                });
            }
            let lookup = resolved.lookup;
            let follow = !matches!(
                number,
                abi::LSETXATTR | abi::LGETXATTR | abi::LLISTXATTR | abi::LREMOVEXATTR
            );
            let request = files.start_xattr_at(lookup.directory(), &lookup.name, follow, input);
            (request, lookup.anchor)
        };
        Ok(Pending::Xattr(Box::new(Attribute {
            request: request.map_err(filesystem_error)?,
            output,
            _description: description,
        })))
    })())
}

fn read_name(process: &Process<'_>, mut address: usize) -> Result<Vec<u8>, Errno> {
    const PAGE_SIZE: usize = 4096;
    let mut name = Vec::new();
    let mut buffer = [0; MAX_XATTR_NAME + 1];
    while name.len() < buffer.len() {
        let count = (buffer.len() - name.len()).min(PAGE_SIZE - address % PAGE_SIZE);
        process
            .address_space
            .read(address, &mut buffer[..count])
            .map_err(|_| EFAULT)?;
        if let Some(end) = buffer[..count].iter().position(|byte| *byte == 0) {
            name.extend_from_slice(&buffer[..end]);
            return if name.is_empty() {
                Err(ERANGE)
            } else {
                Ok(name)
            };
        }
        name.extend_from_slice(&buffer[..count]);
        address = address.checked_add(count).ok_or(EFAULT)?;
    }
    Err(ERANGE)
}

fn read_value(process: &Process<'_>, address: usize, length: usize) -> Result<Vec<u8>, Errno> {
    let mut value = vec![0; length];
    if length != 0 {
        process
            .address_space
            .read(address, &mut value)
            .map_err(|_| EFAULT)?;
    }
    Ok(value)
}

impl Attribute<'_> {
    pub(super) fn wait(&self) -> Option<runtime::ipc::WaitItem<'_>> {
        self.request.wait_item()
    }

    pub(super) fn poll(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        let result = completion(self.request.try_complete())?;
        Some((|| {
            let (length, bytes) = result.map_err(filesystem_error)?;
            if !bytes.is_empty() {
                process
                    .address_space
                    .write(self.output, &bytes)
                    .map_err(|_| EFAULT)?;
            }
            Ok(length)
        })())
    }
}
