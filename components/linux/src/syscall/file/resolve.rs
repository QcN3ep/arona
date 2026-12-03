// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-late

//! Resolve pathname arguments before starting a filesystem operation.

use super::{Pending, open, path::Lookup};
use crate::{
    Services,
    file::OpenFileDescription,
    process::Process,
    syscall::{
        Operation as SyscallOperation, Outcome,
        abi::{self, EINVAL, Errno, SyscallResult},
    },
    vfs::{Resolved, Walk},
};
use alloc::{boxed::Box, collections::VecDeque, vec::Vec};
use runtime::{Call, Handle};

pub(in crate::syscall) struct Prepared<'a>(VecDeque<Resolved<'a>>);

impl<'a> Prepared<'a> {
    pub fn empty() -> Self {
        Self(VecDeque::new())
    }
    pub fn take(&mut self) -> Result<Resolved<'a>, Errno> {
        self.0.pop_front().ok_or(EINVAL)
    }
    pub fn first(&self) -> Option<&Resolved<'a>> {
        self.0.front()
    }
}

pub(in crate::syscall) struct Resolve<'a> {
    number: usize,
    arguments: [usize; 6],
    walks: VecDeque<Walk<'a>>,
    prepared: Prepared<'a>,
    inner: Option<Box<Pending<'a>>>,
    node: Option<fs::Metadata>,
    cache_key: Option<(Vec<u8>, bool)>,
}

pub(super) fn start<'a>(
    process: &mut Process<'a>,
    index: usize,
    files: &fs::Client<'a>,
    services: &Services<'a>,
    number: usize,
    args: [usize; 6],
) -> Option<Outcome<'a>> {
    if matches!(number, abi::MOUNT | abi::UMOUNT2)
        && let Err(error) = super::mount::check_privileged(process)
    {
        return Some(Outcome::Complete(Err(error)));
    }
    if (number == abi::FCHMODAT2 && args[3] as u32 & !(0x100 | 0x1000) != 0)
        || (number == abi::FCHOWNAT && args[4] as u32 & !(0x100 | 0x1000) != 0)
    {
        return Some(Outcome::Complete(Err(EINVAL)));
    }
    let flags = if number == abi::OPENAT {
        match open::validate_flags(args[2]) {
            Ok(flags) => flags,
            Err(error) => return Some(Outcome::Complete(Err(error))),
        }
    } else {
        0
    };
    if let Some((key, follow)) = stat_cache_key(process, number, args)
        && let Some(info) = process.stat_cache.borrow().get(&key, follow)
    {
        return Some(Outcome::Complete(super::metadata::write_stat_result(
            process, number, args, info,
        )));
    }
    let specifications = specifications(number, args, flags)?;
    let credentials = if matches!(number, abi::FACCESSAT | abi::FACCESSAT2)
        && (number == abi::FACCESSAT || args[3] as u32 & 0x200 == 0)
    {
        process.credentials.real()
    } else {
        process.credentials.effective()
    };
    let operation = (|| {
        let mut walks = VecDeque::new();
        for (directory, address, follow, missing) in specifications {
            if address == 0 && matches!(number, abi::NEWFSTATAT | abi::STATX) {
                continue;
            }
            let name = open::path_bytes(process, address)?;
            if name.is_empty() {
                if !matches!(
                    number,
                    abi::READLINKAT
                        | abi::NEWFSTATAT
                        | abi::STATX
                        | abi::FACCESSAT
                        | abi::FACCESSAT2
                        | abi::FCHMODAT2
                        | abi::FCHOWNAT
                        | abi::UTIMENSAT
                ) {
                    return Err(abi::ENOENT);
                }
                continue;
            }
            let lookup = Lookup::from_name(process, directory, name)?;
            let mut walk = if matches!(
                number,
                abi::MKDIRAT | abi::UNLINKAT | abi::RENAMEAT | abi::RENAMEAT2
            ) {
                Walk::new_trimmed(lookup, follow, missing, walk_credentials(&credentials))?
            } else {
                Walk::new(lookup, follow, missing, walk_credentials(&credentials))?
            };
            if number == abi::OPENAT && credentials.uid == 0 && !open::is_tmpfile(flags) {
                walk.operation = open::resolve_action(flags, args[3], process.umask);
            }
            if number == abi::UNLINKAT && credentials.uid == 0 {
                walk.operation = Some(fs::client::ResolveAction::Unlink {
                    directory: args[2] as u32 & 0x200 != 0,
                    trailing: walk.raw_name().ends_with(b"/"),
                });
            }
            if number == abi::UNLINKAT {
                if args[2] as u32 & !0x200 != 0 {
                    return Err(EINVAL);
                }
                super::path::check_remove(walk.raw_name(), args[2])?;
            }
            walks.push_back(walk);
        }
        let cache_key = stat_cache_key(process, number, args);
        Ok(Resolve {
            number,
            arguments: args,
            walks,
            prepared: Prepared::empty(),
            inner: None,
            node: None,
            cache_key,
        })
    })();
    Some(match operation {
        Ok(mut resolve) => {
            if resolve.walks.iter().all(Walk::starts_local)
                && let Some(result) = resolve.poll(process, index, files, services)
            {
                Outcome::Complete(result)
            } else {
                super::outcome(Ok(Pending::Resolve(Box::new(resolve))))
            }
        }
        Err(error) => Outcome::Complete(Err(error)),
    })
}

fn stat_cache_key(
    process: &Process<'_>,
    number: usize,
    args: [usize; 6],
) -> Option<(Vec<u8>, bool)> {
    if !matches!(number, abi::NEWFSTATAT | abi::STATX) || process.credentials.effective().uid != 0 {
        return None;
    }
    if number == abi::NEWFSTATAT {
        if args[3] as u32 & !(0x100 | 0x800 | 0x1000) != 0 {
            return None;
        }
    } else {
        let flags = args[2] as u32;
        let mask = args[3] as u32;
        if flags & !(0x100 | 0x800 | 0x1000 | 0x6000) != 0
            || flags & 0x6000 == 0x6000
            || mask & 0x8000_0000 != 0
            || args[4] == 0
        {
            return None;
        }
    }
    let directory = args[0];
    let address = args[1];
    if address == 0 {
        return None;
    }
    let name = open::path_bytes(process, address).ok()?;
    if name.is_empty() || name.split(|byte| *byte == b'/').any(|part| part == b"..") {
        return None;
    }
    let follow = args[if number == abi::STATX { 2 } else { 3 }] & 0x100 == 0;
    let key = if name.starts_with(b"/") {
        if crate::vfs::local::contains(&name) {
            return None;
        }
        name
    } else if crate::syscall::is_at_fdcwd(directory) {
        let cwd_path = match process.cwd.as_ref().map(AsRef::as_ref) {
            Some(OpenFileDescription::VirtualDirectory { path, .. }) => path.as_slice(),
            None => b"/",
            _ => return None,
        };
        if name.contains(&b'/') {
            return None;
        }
        let mut key = Vec::with_capacity(cwd_path.len() + 1 + name.len());
        key.extend_from_slice(cwd_path);
        if key != b"/" {
            key.push(b'/');
        }
        key.extend_from_slice(&name);
        if crate::vfs::local::contains(&key) {
            return None;
        }
        key
    } else {
        return None;
    };
    Some((key, follow))
}

fn walk_credentials(
    identity: &crate::process::AccessIdentity,
) -> Option<crate::process::AccessIdentity> {
    (identity.uid != 0).then(|| identity.clone())
}

fn specifications(
    number: usize,
    args: [usize; 6],
    flags: u32,
) -> Option<Vec<(usize, usize, bool, bool)>> {
    let at = crate::syscall::AT_FDCWD;
    Some(match number {
        abi::OPENAT => {
            let (follow, missing) = if flags & 0x410000 == 0x410000 {
                (flags & 0x20000 == 0, false)
            } else {
                (
                    flags & 0x20000 == 0 && flags & 0xc0 != 0xc0,
                    flags & 0x40 != 0,
                )
            };
            alloc::vec![(args[0], args[1], follow, missing)]
        }
        abi::CHDIR => alloc::vec![(at, args[0], true, false)],
        abi::FCHMODAT => alloc::vec![(args[0], args[1], true, false)],
        abi::FCHMODAT2 => alloc::vec![(args[0], args[1], args[3] & 0x100 == 0, false)],
        abi::FCHOWNAT => alloc::vec![(args[0], args[1], args[4] & 0x100 == 0, false)],
        abi::MKDIRAT => alloc::vec![(args[0], args[1], false, true)],
        abi::UNLINKAT | abi::READLINKAT => alloc::vec![(args[0], args[1], false, false)],
        abi::SYMLINKAT => alloc::vec![(args[1], args[2], false, true)],
        abi::RENAMEAT | abi::RENAMEAT2 | abi::LINKAT => alloc::vec![
            (
                args[0],
                args[1],
                number == abi::LINKAT && args[4] & 0x400 != 0,
                false
            ),
            (args[2], args[3], false, true)
        ],
        abi::NEWFSTATAT | abi::STATX => alloc::vec![(
            args[0],
            args[1],
            args[if number == abi::STATX { 2 } else { 3 }] & 0x100 == 0,
            false
        )],
        abi::FACCESSAT | abi::FACCESSAT2 => alloc::vec![(
            args[0],
            args[1],
            number == abi::FACCESSAT || args[3] & 0x100 == 0,
            false
        )],
        abi::UTIMENSAT => alloc::vec![(args[0], args[1], args[3] & 0x100 == 0, false)],
        abi::STATFS => alloc::vec![(at, args[0], true, false)],
        abi::MOUNT => alloc::vec![(at, args[1], true, false)],
        abi::UMOUNT2 => alloc::vec![(at, args[0], true, false)],
        _ => return None,
    })
}

impl<'a> Resolve<'a> {
    pub fn call(&self) -> Option<&Handle<Call>> {
        self.walks.front().and_then(Walk::call)
    }
    pub fn deadline(&self) -> Option<u64> {
        self.inner.as_ref().and_then(|inner| inner.deadline())
    }
    pub fn waits<'b>(&'b self, items: &mut Vec<runtime::ipc::WaitItem<'b>>) {
        if let Some(inner) = self.inner.as_ref() {
            inner.waits(items);
        }
    }
    pub fn interrupt(&self, process: &Process<'_>) -> Option<(bool, SyscallResult)> {
        self.inner
            .as_ref()
            .and_then(|inner| inner.interrupt(process))
    }
    pub fn poll(
        &mut self,
        process: &mut Process<'a>,
        index: usize,
        files: &fs::Client<'a>,
        services: &Services<'a>,
    ) -> Option<SyscallResult> {
        let result = self.poll_inner(process, index, files, services)?;
        if let (Ok(fd), Some(mut info)) = (result, self.node)
            && let Some(descriptor) = process.files.get_mut(fd)
        {
            if let Some(crate::file::OpenFileDescription::VirtualFile { metadata, .. }) =
                alloc::rc::Rc::get_mut(&mut descriptor.description)
            {
                info.size = metadata.size;
                info.blocks = metadata.blocks;
                *metadata = info;
            }
            descriptor.node = Some(info);
        }
        Some(result)
    }
    fn poll_inner(
        &mut self,
        process: &mut Process<'a>,
        index: usize,
        files: &fs::Client<'a>,
        services: &Services<'a>,
    ) -> Option<SyscallResult> {
        if let Some(inner) = self.inner.as_mut() {
            return inner.poll(process, index, files, services);
        }
        while let Some(walk) = self.walks.front_mut() {
            match walk.poll(process, files, services)? {
                Ok(resolved) => {
                    if self.number == abi::OPENAT && resolved.local {
                        self.node = resolved.info;
                    }
                    if matches!(self.number, abi::NEWFSTATAT | abi::STATX)
                        && !resolved.local
                        && let Some(info) = resolved.info
                        && let Some((key, follow)) = self.cache_key.take()
                    {
                        process.stat_cache.borrow_mut().insert(key, follow, info);
                    }
                    self.prepared.0.push_back(resolved);
                }
                Err(error) => return Some(Err(error)),
            }
            self.walks.pop_front();
        }
        if matches!(
            self.number,
            abi::FCHMODAT
                | abi::FCHMODAT2
                | abi::FCHOWNAT
                | abi::UTIMENSAT
                | abi::MKDIRAT
                | abi::RENAMEAT
                | abi::RENAMEAT2
                | abi::LINKAT
                | abi::SYMLINKAT
                | abi::UNLINKAT
                | abi::MOUNT
                | abi::UMOUNT2
        ) || (self.number == abi::OPENAT
            && self.arguments[2] as u32 & (3 | 0x40 | 0x200 | 0x400000) != 0)
        {
            process.stat_cache.borrow_mut().invalidate();
        }
        match super::dispatch_resolved(
            process,
            index,
            files,
            services,
            self.number,
            self.arguments,
            &mut self.prepared,
        )? {
            Outcome::Complete(result) => Some(result),
            Outcome::Pending(SyscallOperation::File(pending)) => {
                self.inner = Some(Box::new(pending));
                self.inner
                    .as_mut()
                    .unwrap()
                    .poll(process, index, files, services)
            }
            _ => unreachable!(),
        }
    }
}
