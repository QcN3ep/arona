// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Resolve a pathname and resize the opened file after checking its ownership and mode.

use super::{Outcome, Pending, access, completion, filesystem_error, outcome, resolve};
use crate::{
    file::OpenFileDescription,
    process::{AccessIdentity, Process},
    syscall::abi::{EFBIG, EINVAL, EISDIR, ENOENT, EROFS, Errno, SyscallResult},
};
use alloc::{boxed::Box, rc::Rc};
use runtime::ipc::{READABLE, WaitItem};

pub(in crate::syscall) struct PathTruncate<'a> {
    stage: Stage<'a>,
    file: Option<fs::File<'a>>,
    identity: AccessIdentity,
    length: usize,
    limit: Option<usize>,
}

enum Stage<'a> {
    Open {
        request: fs::client::PendingNode<'a>,
        _anchor: Option<Rc<OpenFileDescription<'a>>>,
    },
    Check(fs::client::PendingMetadata),
    Resize(fs::client::PendingTruncate),
}

pub(super) fn start<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    length: usize,
    paths: &mut resolve::Prepared<'a>,
) -> Outcome<'a> {
    outcome((|| {
        let resolved = paths.take()?;
        let info = resolved.info.ok_or(ENOENT)?;
        check_type(&info)?;
        if resolved.local {
            return Err(EROFS);
        }
        let request = files
            .start_open_at(
                resolved.lookup.directory(),
                &resolved.lookup.name,
                fs::OpenOptions {
                    path_only: false,
                    write: true,
                    create: false,
                    exclusive: false,
                    truncate: false,
                    permissions: 0,
                },
                true,
                false,
            )
            .map_err(filesystem_error)?;
        Ok(Pending::PathTruncate(Box::new(PathTruncate {
            stage: Stage::Open {
                request,
                _anchor: resolved.lookup.anchor,
            },
            file: None,
            identity: process.credentials.effective(),
            length,
            limit: process.limits.file_size(),
        })))
    })())
}

fn check_type(info: &fs::Metadata) -> Result<(), Errno> {
    match info.mode & 0o170000 {
        0o100000 => Ok(()),
        0o040000 => Err(EISDIR),
        _ => Err(EINVAL),
    }
}

impl PathTruncate<'_> {
    pub fn wait(&self) -> Option<WaitItem<'_>> {
        let call = match &self.stage {
            Stage::Open { request, .. } => return request.wait_item(),
            Stage::Check(request) => request.call(),
            Stage::Resize(request) => Some(request.call()),
        };
        call.map(|call| WaitItem::new(call, READABLE))
    }

    pub fn poll(&mut self) -> Option<SyscallResult> {
        if let Stage::Open { request, .. } = &mut self.stage {
            let node = match completion(request.try_complete())? {
                Ok(node) => node,
                Err(error) => return Some(Err(filesystem_error(error))),
            };
            let fs::client::OpenedNode::File(file) = node else {
                return Some(Err(EISDIR));
            };
            match file.start_metadata() {
                Ok(request) => {
                    self.stage = Stage::Check(request);
                    self.file = Some(file);
                }
                Err(error) => return Some(Err(filesystem_error(error))),
            }
        }
        if let Stage::Check(request) = &mut self.stage {
            let next = completion(request.try_complete())?
                .map_err(filesystem_error)
                .and_then(|info| {
                    check_type(&info)?;
                    access::permit(&info, access::W_OK, &self.identity)?;
                    if self.limit.is_some_and(|limit| self.length > limit) {
                        return Err(EFBIG);
                    }
                    self.file
                        .as_ref()
                        .unwrap()
                        .start_truncate(self.length)
                        .map_err(filesystem_error)
                });
            let request = match next {
                Ok(request) => request,
                Err(error) => return Some(Err(error)),
            };
            self.stage = Stage::Resize(request);
        }
        let Stage::Resize(request) = &mut self.stage else {
            unreachable!()
        };
        Some(
            completion(request.try_complete())?
                .map(|()| 0)
                .map_err(filesystem_error),
        )
    }
}
