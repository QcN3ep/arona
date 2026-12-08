// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Timestamp updates for paths and descriptors.

use super::super::{
    Outcome,
    abi::{EBADF, EINVAL, ENOENT, EPERM, Errno, SyscallResult},
};
use super::{Pending, completion, filesystem_error, open, outcome};
use crate::{
    Services,
    file::OpenFileDescription,
    process::{AccessIdentity, Process},
};
use alloc::{rc::Rc, vec::Vec};
use runtime::{Call, Handle};

/// A requested timestamp field.
enum Time {
    Now,
    Omit,
    At(fs::Timestamp),
}

/// The node whose timestamps are updated.
enum Target<'a> {
    Path {
        directory: Option<Rc<OpenFileDescription<'a>>>,
        name: Vec<u8>,
        follow: bool,
    },
    Descriptor(Rc<OpenFileDescription<'a>>),
}

/// An in-flight timestamp update.
pub(in crate::syscall) struct Utimens<'a> {
    target: Target<'a>,
    times: [Time; 2],
    now: fs::Timestamp,
    phase: Phase,
    identity: AccessIdentity,
}

enum Phase {
    Metadata(fs::client::PendingMetadata),
    Mount(fs::client::PendingStatistics, fs::Metadata),
    Update(fs::client::Pending<()>),
    UpdatePath(fs::client::PendingOp),
}

const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
const AT_EMPTY_PATH: u32 = 0x1000;
const UTIME_NOW: i64 = 0x3fff_ffff;
const UTIME_OMIT: i64 = 0x3fff_fffe;

pub(in crate::syscall) fn start<'a>(
    process: &Process<'a>,
    files: &fs::Client<'a>,
    services: &Services<'_>,
    arguments: [usize; 6],
    paths: &mut super::resolve::Prepared<'a>,
) -> Outcome<'a> {
    let prepared = (|| {
        let flags = arguments[3] as u32;
        if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
            return Err(EINVAL);
        }
        let times = read_times(process, arguments[2])?;
        let path = open::path_bytes(process, arguments[1])?;
        let target = if path.is_empty() {
            if flags & AT_EMPTY_PATH == 0 {
                return Err(ENOENT);
            }
            if crate::syscall::is_at_fdcwd(arguments[0]) {
                Target::Path {
                    directory: process.cwd.clone(),
                    name: b".".to_vec(),
                    follow: true,
                }
            } else {
                descriptor(process, arguments[0])?
            }
        } else {
            let resolved = paths.take()?;
            if resolved.local {
                if matches!(times, [Time::Omit, Time::Omit]) && resolved.info.is_some() {
                    return Ok(Pending::Completed(Ok(0)));
                }
                return Err(super::super::abi::EROFS);
            }
            let lookup = resolved.lookup;
            Target::Path {
                directory: lookup.anchor,
                name: lookup.name,
                follow: flags & AT_SYMLINK_NOFOLLOW == 0,
            }
        };
        let now = if matches!(times, [Time::Omit, Time::Omit]) {
            fs::Timestamp::default()
        } else {
            let (timestamp, _) = services.realtime()?;
            fs::Timestamp {
                seconds: timestamp.seconds,
                nanoseconds: timestamp.nanoseconds,
            }
        };
        let phase = start_target(&target, files)?;
        Ok(Pending::Utimens(alloc::boxed::Box::new(Utimens {
            target,
            times,
            now,
            phase,
            identity: process.credentials.effective(),
        })))
    })();
    outcome(prepared)
}

fn descriptor<'a>(process: &Process<'a>, raw: usize) -> Result<Target<'a>, Errno> {
    let index = usize::try_from(raw as i32).map_err(|_| EBADF)?;
    let description = Rc::clone(&process.files.get(index).ok_or(EBADF)?.description);
    if !matches!(
        description.as_ref(),
        OpenFileDescription::Regular { .. } | OpenFileDescription::Directory { .. }
    ) {
        return Err(EINVAL);
    }
    Ok(Target::Descriptor(description))
}

fn read_times(process: &Process<'_>, address: usize) -> Result<[Time; 2], Errno> {
    if address == 0 {
        return Ok([Time::Now, Time::Now]);
    }
    let mut bytes = [0; 32];
    process
        .address_space
        .read(address, &mut bytes)
        .map_err(|_| super::super::abi::EFAULT)?;
    let parse = |offset: usize| {
        let seconds = i64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
        let nanoseconds = i64::from_le_bytes(bytes[offset + 8..offset + 16].try_into().unwrap());
        match nanoseconds {
            UTIME_NOW => Ok(Time::Now),
            UTIME_OMIT => Ok(Time::Omit),
            _ if !(0..1_000_000_000).contains(&nanoseconds) || seconds < 0 => Err(EINVAL),
            _ => Ok(Time::At(fs::Timestamp {
                seconds,
                nanoseconds: nanoseconds as u32,
            })),
        }
    };
    Ok([parse(0)?, parse(16)?])
}

fn start_target<'a>(target: &Target<'a>, files: &fs::Client<'a>) -> Result<Phase, Errno> {
    if let Target::Path {
        directory,
        name,
        follow,
    } = target
    {
        let request = files
            .start_metadata_at(anchor_directory(directory), name, *follow)
            .map_err(filesystem_error)?;
        return Ok(Phase::Metadata(request));
    }
    Ok(Phase::Metadata(metadata(target)?))
}

fn anchor_directory<'a, 'b>(
    directory: &'b Option<Rc<OpenFileDescription<'a>>>,
) -> Option<&'b fs::Directory<'a>> {
    directory.as_ref().and_then(|anchor| match anchor.as_ref() {
        OpenFileDescription::Directory { session, .. } => Some(session),
        _ => None,
    })
}

fn metadata(target: &Target<'_>) -> Result<fs::client::PendingMetadata, Errno> {
    match target {
        Target::Descriptor(description) => match description.as_ref() {
            OpenFileDescription::Regular { file, .. } => file.start_metadata(),
            OpenFileDescription::Directory { session, .. } => session.start_metadata(),
            _ => unreachable!(),
        },
        Target::Path { .. } => unreachable!(),
    }
    .map_err(filesystem_error)
}

impl<'a> Utimens<'a> {
    pub fn call(&self) -> Option<&Handle<Call>> {
        match &self.phase {
            Phase::Metadata(request) => request.call(),
            Phase::Mount(request, _) => Some(request.call()),
            Phase::Update(request) => Some(request.call()),
            Phase::UpdatePath(request) => Some(request.call()),
        }
    }

    pub fn poll(&mut self, files: &fs::Client<'_>) -> Option<SyscallResult> {
        match &mut self.phase {
            Phase::Metadata(request) => {
                let info = match completion(request.try_complete())? {
                    Ok(info) => info,
                    Err(error) => return Some(Err(filesystem_error(error))),
                };
                if matches!(self.times, [Time::Omit, Time::Omit]) {
                    return Some(Ok(0));
                }
                let request = match &self.target {
                    Target::Path {
                        directory,
                        name,
                        follow,
                    } => files
                        .start_statistics_following_at(anchor_directory(directory), name, *follow)
                        .map_err(filesystem_error),
                    Target::Descriptor(description) => {
                        super::statistics::native_descriptor(description)
                            .and_then(|request| request.ok_or(EINVAL))
                    }
                };
                match request {
                    Ok(request) => self.phase = Phase::Mount(request, info),
                    Err(error) => return Some(Err(error)),
                }
                None
            }
            Phase::Mount(request, info) => {
                if let Err(error) = super::statistics::check_writable(request)? {
                    return Some(Err(error));
                }
                if self.identity.uid != 0 && self.identity.uid != info.uid {
                    if !matches!(self.times, [Time::Now, Time::Now]) {
                        return Some(Err(EPERM));
                    }
                    if let Err(error) =
                        super::access::permit(info, super::access::W_OK, &self.identity)
                    {
                        return Some(Err(error));
                    }
                }
                let now = self.now;
                let resolve = |time: &Time, current: fs::Timestamp| match time {
                    Time::Now => now,
                    Time::Omit => current,
                    Time::At(timestamp) => *timestamp,
                };
                let attributes = fs::Attributes {
                    permissions: info.mode & 0o7777,
                    uid: info.uid,
                    gid: info.gid,
                    accessed: resolve(&self.times[0], info.accessed),
                    modified: resolve(&self.times[1], info.modified),
                    changed: now,
                };
                let request = match begin_update(&self.target, attributes, files) {
                    Ok(request) => request,
                    Err(error) => return Some(Err(error)),
                };
                self.phase = request;
                None
            }
            Phase::Update(request) => Some(
                completion(request.try_complete())?
                    .map(|()| 0)
                    .map_err(filesystem_error),
            ),
            Phase::UpdatePath(request) => Some(
                completion(request.try_complete())?
                    .map(|()| 0)
                    .map_err(filesystem_error),
            ),
        }
    }
}

fn begin_update(
    target: &Target<'_>,
    attributes: fs::Attributes,
    files: &fs::Client<'_>,
) -> Result<Phase, Errno> {
    if let Target::Path {
        directory,
        name,
        follow,
    } = target
    {
        return files
            .start_set_attributes_at(anchor_directory(directory), name, attributes, *follow)
            .map(Phase::UpdatePath)
            .map_err(filesystem_error);
    }
    start_update(target, attributes).map(Phase::Update)
}

fn start_update(
    target: &Target<'_>,
    attributes: fs::Attributes,
) -> Result<fs::client::Pending<()>, Errno> {
    match target {
        Target::Descriptor(description) => match description.as_ref() {
            OpenFileDescription::Regular { file, .. } => file.start_set_attributes(attributes),
            OpenFileDescription::Directory { session, .. } => {
                session.start_set_attributes(attributes)
            }
            _ => unreachable!(),
        },
        Target::Path { .. } => unreachable!(),
    }
    .map_err(filesystem_error)
}
