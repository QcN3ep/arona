// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Resumable pathname traversal delegating native subpaths to the file service.

use super::{Lookup, local};
use crate::{
    Services,
    file::OpenFileDescription,
    process::{AccessIdentity, Process},
    syscall::{
        abi::{ELOOP, ENAMETOOLONG, ENOENT, ENOTDIR, Errno},
        file::{completion, filesystem_error},
    },
};
use alloc::{collections::VecDeque, rc::Rc, vec::Vec};
use runtime::{
    Channel, Handle,
    ipc::{PEER_CLOSED, READABLE, WRITABLE, WaitItem},
};

pub(crate) struct Resolved<'a> {
    pub lookup: Lookup<'a>,
    pub raw_name: Vec<u8>,
    pub path: Vec<u8>,
    pub info: Option<fs::Metadata>,
    pub local: bool,
    pub opened: Option<fs::client::OpenedNode<'a>>,
    pub removed: bool,
}

pub(crate) struct Walk<'a> {
    anchor: Option<Rc<OpenFileDescription<'a>>>,
    raw_name: Vec<u8>,
    path: Vec<u8>,
    pending: VecDeque<Vec<u8>>,
    follow: bool,
    pub retain_proc_fd: bool,
    pub unmount: bool,
    pub caller_tid: Option<usize>,
    missing: bool,
    directory: bool,
    links: usize,
    credentials: Option<AccessIdentity>,
    checks: VecDeque<Vec<u8>>,
    resolved: Option<Resolved<'a>>,
    attempted: Option<Vec<u8>>,
    deny_error: Option<Errno>,
    phase: Phase<'a>,
    pub operation: Option<fs::client::ResolveAction>,
}

enum Phase<'a> {
    Local,
    Check(Rc<Handle<Channel>>),
    Remote(fs::client::PendingResolve),
    Operation(fs::client::PendingResolvedOperation<'a>),
    Permit(fs::client::PendingMetadata),
}

impl<'a> Walk<'a> {
    pub fn raw_name(&self) -> &[u8] {
        &self.raw_name
    }
    pub fn new(
        lookup: Lookup<'a>,
        follow: bool,
        missing: bool,
        credentials: Option<AccessIdentity>,
    ) -> Result<Self, Errno> {
        Self::with_options(lookup, follow, missing, credentials, false)
    }

    pub fn new_trimmed(
        lookup: Lookup<'a>,
        follow: bool,
        missing: bool,
        credentials: Option<AccessIdentity>,
    ) -> Result<Self, Errno> {
        Self::with_options(lookup, follow, missing, credentials, true)
    }

    fn with_options(
        lookup: Lookup<'a>,
        follow: bool,
        missing: bool,
        credentials: Option<AccessIdentity>,
        trim_trailing: bool,
    ) -> Result<Self, Errno> {
        let (anchor, path) = match lookup.anchor.as_deref() {
            Some(OpenFileDescription::VirtualDirectory { path, .. }) => (None, path.clone()),
            Some(OpenFileDescription::Directory { .. }) => (lookup.anchor, Vec::new()),
            _ => (None, b"/".to_vec()),
        };
        let mut trimmed = lookup.name.as_slice();
        if trim_trailing {
            while trimmed.len() > 1 && trimmed.last() == Some(&b'/') {
                trimmed = &trimmed[..trimmed.len() - 1];
            }
        }
        let pending = split_components(trimmed);
        let directory = trimmed.ends_with(b"/");
        Ok(Self {
            anchor,
            raw_name: lookup.name,
            path,
            pending,
            follow,
            retain_proc_fd: false,
            unmount: false,
            caller_tid: None,
            missing,
            directory,
            links: 0,
            credentials,
            checks: VecDeque::new(),
            resolved: None,
            attempted: None,
            deny_error: None,
            phase: Phase::Local,
            operation: None,
        })
    }

    pub fn wait(&self) -> Option<WaitItem<'_>> {
        match &self.phase {
            Phase::Local => None,
            Phase::Check(channel) => Some(WaitItem::new(channel, WRITABLE | PEER_CLOSED)),
            Phase::Remote(request) => request.wait_item(),
            Phase::Operation(request) => request.wait_item(),
            Phase::Permit(request) => request.call().map(|call| WaitItem::new(call, READABLE)),
        }
    }

    pub fn poll(
        &mut self,
        process: &Process<'a>,
        files: &fs::Client<'a>,
        services: &Services<'_>,
    ) -> Option<Result<Resolved<'a>, Errno>> {
        loop {
            match self.step(process, files, services) {
                Ok(Some(result)) => return Some(Ok(result)),
                Ok(None) if matches!(self.phase, Phase::Local) => {}
                Ok(None) => return None,
                Err(error) => return Some(Err(error)),
            }
        }
    }

    fn step(
        &mut self,
        process: &Process<'a>,
        files: &fs::Client<'a>,
        services: &Services<'_>,
    ) -> Result<Option<Resolved<'a>>, Errno> {
        if let Phase::Check(_) = self.phase {
            return self.advance_checks(process, files, services);
        }
        if let Phase::Permit(request) = &mut self.phase {
            let Some(result) = completion(request.try_complete()) else {
                return Ok(None);
            };
            let info = result.map_err(filesystem_error)?;
            permit_directory(&info, self.credentials.as_ref().unwrap())?;
            self.phase = Phase::Local;
            return self.advance_checks(process, files, services);
        }
        if let Phase::Operation(request) = &mut self.phase {
            let Some(result) = completion(request.try_complete()) else {
                return Ok(None);
            };
            let result = result.map_err(filesystem_error)?;
            return self.complete_remote(
                process,
                files,
                services,
                result.outcome,
                result.opened,
                result.removed,
            );
        }
        if let Phase::Remote(request) = &mut self.phase {
            let Some(result) = completion(request.try_complete()) else {
                return Ok(None);
            };
            return match result {
                Ok(result) => self.complete_remote(process, files, services, result, None, false),
                Err(error) => self.deny(process, files, services, filesystem_error(error)),
            };
        }

        if self.anchor.is_some() {
            return self.start_anchored_remote(files);
        }
        let name = self.pending.pop_front().unwrap_or_else(|| b".".to_vec());
        if name.len() > 255 {
            return Err(ENAMETOOLONG);
        }
        let candidate = join(&self.path, &name);
        if candidate.len() >= 4096 {
            return Err(ENAMETOOLONG);
        }
        if local::contains(&candidate) {
            return self.eval_local(process, files, services, candidate);
        }
        if candidate == b"/" && !self.pending.is_empty() {
            self.path = candidate;
            return Ok(None);
        }
        let query = build_query(candidate, &mut self.pending)?;
        self.attempted = Some(query.clone());
        self.start_remote(files, query)
    }

    fn start_anchored_remote(
        &mut self,
        files: &fs::Client<'a>,
    ) -> Result<Option<Resolved<'a>>, Errno> {
        let query = if self.pending.is_empty() {
            b".".to_vec()
        } else {
            build_query(self.pending.pop_front().unwrap(), &mut self.pending)?
        };
        self.start_remote(files, query)
    }

    fn complete_remote(
        &mut self,
        process: &Process<'a>,
        files: &fs::Client<'a>,
        services: &Services<'_>,
        outcome: fs::ResolveOutcome,
        opened: Option<fs::client::OpenedNode<'a>>,
        removed: bool,
    ) -> Result<Option<Resolved<'a>>, Errno> {
        match outcome {
            fs::ResolveOutcome::Complete { path, info } => {
                let resolved = Resolved {
                    lookup: Lookup {
                        name: path.clone(),
                        anchor: None,
                    },
                    raw_name: core::mem::take(&mut self.raw_name),
                    path,
                    info,
                    local: false,
                    opened,
                    removed,
                };
                self.finish(resolved, process, files, services)
            }
            fs::ResolveOutcome::Partial {
                path,
                remaining,
                directory,
                links,
            } => {
                self.anchor = None;
                self.directory = directory;
                self.links = links;
                self.pending = split_components(&remaining);
                self.phase = Phase::Local;
                self.eval_local(process, files, services, path)
            }
        }
    }

    fn start_remote(
        &mut self,
        files: &fs::Client<'a>,
        query: Vec<u8>,
    ) -> Result<Option<Resolved<'a>>, Errno> {
        let session = match self.anchor.as_deref() {
            Some(OpenFileDescription::Directory { session, .. }) => Some(session),
            _ => None,
        };
        let options = fs::ResolveOptions {
            follow: self.follow,
            missing: self.missing,
            directory: self.directory,
            links: self.links,
            unmount: self.unmount,
        };
        let request = match self.operation {
            Some(action) => files
                .start_resolved_operation(session, &query, options, action)
                .map(Phase::Operation),
            None => files
                .start_resolve_at(session, &query, options)
                .map(Phase::Remote),
        };
        self.phase = request.map_err(filesystem_error)?;
        Ok(None)
    }

    fn eval_local(
        &mut self,
        process: &Process<'a>,
        files: &fs::Client<'a>,
        services: &Services<'_>,
        candidate: Vec<u8>,
    ) -> Result<Option<Resolved<'a>>, Errno> {
        let result = local::metadata(process, services, &candidate);
        if let Ok(info) = result
            && info.mode & 0o170000 == 0o120000
            && (self.follow || self.directory || !self.pending.is_empty())
            && !(self.retain_proc_fd
                && self.pending.is_empty()
                && super::procfs::fd_path(&candidate).is_some_and(|(_, fd)| fd.is_some()))
        {
            let target = if candidate == b"/proc/thread-self" {
                alloc::format!("{}", self.caller_tid.unwrap_or(process.pid)).into_bytes()
            } else {
                local::link(process, &candidate).ok_or(ENOENT)?
            };
            self.path = parent_of(&candidate);
            self.expand(target)?;
            return Ok(None);
        }
        let last = self.pending.is_empty();
        let info = match result {
            Err(ENOENT) if last && self.missing && !self.directory => None,
            other => Some(other?),
        };
        if (!last || self.directory) && info.is_none_or(|info| info.mode & 0o170000 != 0o040000) {
            return Err(ENOTDIR);
        }
        if last {
            let resolved = Resolved {
                lookup: Lookup {
                    name: candidate.clone(),
                    anchor: None,
                },
                raw_name: core::mem::take(&mut self.raw_name),
                path: candidate,
                info,
                local: true,
                opened: None,
                removed: false,
            };
            return self.finish(resolved, process, files, services);
        }
        self.path = candidate;
        self.phase = Phase::Local;
        Ok(None)
    }

    /// Re-checks the ancestors of a failed lookup: a missing entry below a
    /// directory without search permission reports `EACCES`, not `ENOENT`.
    fn deny(
        &mut self,
        process: &Process<'a>,
        files: &fs::Client<'a>,
        services: &Services<'_>,
        error: Errno,
    ) -> Result<Option<Resolved<'a>>, Errno> {
        if self.credentials.is_none() {
            return Err(error);
        }
        let Some(path) = self.attempted.take() else {
            return Err(error);
        };
        let checks = search_directories(&path, self.directory);
        if checks.is_empty() {
            return Err(error);
        }
        self.checks = checks;
        self.resolved = None;
        self.deny_error = Some(error);
        self.advance_checks(process, files, services)
    }

    /// Starts the directory search checks that apply to `resolved` before the
    /// walk hands it back to the syscall implementation.
    fn finish(
        &mut self,
        resolved: Resolved<'a>,
        process: &Process<'a>,
        files: &fs::Client<'a>,
        services: &Services<'_>,
    ) -> Result<Option<Resolved<'a>>, Errno> {
        if self.credentials.is_none() {
            return Ok(Some(resolved));
        }
        self.checks = search_directories(&resolved.path, self.directory);
        if self.checks.is_empty() {
            return Ok(Some(resolved));
        }
        self.resolved = Some(resolved);
        self.advance_checks(process, files, services)
    }

    fn advance_checks(
        &mut self,
        process: &Process<'a>,
        files: &fs::Client<'a>,
        services: &Services<'_>,
    ) -> Result<Option<Resolved<'a>>, Errno> {
        let identity = self.credentials.clone().unwrap_or(AccessIdentity::root());
        loop {
            let Some(next) = self.checks.pop_front() else {
                self.phase = Phase::Local;
                if let Some(error) = self.deny_error.take() {
                    return Err(error);
                }
                return Ok(self.resolved.take());
            };
            if local::contains(&next) {
                let info = local::metadata(process, services, &next)?;
                permit_directory(&info, &identity)?;
                continue;
            }
            self.phase = match files.start_metadata_at(None, &next, true) {
                Ok(request) => Phase::Permit(request),
                Err(fs::Error::Runtime(runtime::Error::Kernel(
                    runtime::KernelError::WouldBlock,
                ))) => {
                    self.checks.push_front(next);
                    Phase::Check(files.shared_channel())
                }
                Err(error) => return Err(filesystem_error(error)),
            };
            return Ok(None);
        }
    }

    fn expand(&mut self, target: Vec<u8>) -> Result<(), Errno> {
        self.links += 1;
        if self.links > 40 {
            return Err(ELOOP);
        }
        if target.is_empty() {
            return Err(ENOENT);
        }
        if target.len() >= 4096 {
            return Err(ENAMETOOLONG);
        }
        if target.starts_with(b"/") {
            self.path = b"/".to_vec();
            self.anchor = None;
        }
        if self.pending.is_empty() && target.ends_with(b"/") {
            self.directory = true;
        }
        for part in target
            .split(|byte| *byte == b'/')
            .filter(|part| !part.is_empty())
            .rev()
        {
            self.pending.push_front(part.to_vec());
        }
        self.phase = Phase::Local;
        Ok(())
    }
}

fn split_components(path: &[u8]) -> VecDeque<Vec<u8>> {
    path.split(|byte| *byte == b'/')
        .filter(|part| !part.is_empty())
        .map(<[u8]>::to_vec)
        .collect()
}

fn build_query(mut query: Vec<u8>, pending: &mut VecDeque<Vec<u8>>) -> Result<Vec<u8>, Errno> {
    if query.len() > 255 && !query.starts_with(b"/") {
        return Err(ENAMETOOLONG);
    }
    while let Some(part) = pending.pop_front() {
        if part.len() > 255 {
            return Err(ENAMETOOLONG);
        }
        if query != b"/" {
            query.push(b'/');
        }
        query.extend_from_slice(&part);
        if query.len() >= 4096 {
            return Err(ENAMETOOLONG);
        }
    }
    Ok(query)
}

fn parent_of(path: &[u8]) -> Vec<u8> {
    let end = path.iter().rposition(|byte| *byte == b'/').unwrap_or(0);
    path[..end.max(1)].to_vec()
}

fn join(base: &[u8], name: &[u8]) -> Vec<u8> {
    if name == b"." {
        return base.to_vec();
    }
    if name == b".." {
        return parent_of(base);
    }
    let mut path = base.to_vec();
    if path != b"/" {
        path.push(b'/');
    }
    path.extend_from_slice(name);
    path
}

fn permit_directory(info: &fs::Metadata, identity: &AccessIdentity) -> Result<(), Errno> {
    if info.mode & 0o170000 != 0o040000 {
        return Err(ENOTDIR);
    }
    crate::syscall::file::access::permit(info, crate::syscall::file::access::X_OK, identity)
        .map(|_| ())
}

/// Lists the directories a path traversal must search: every ancestor, plus the
/// path itself when it is opened as a directory (a trailing slash).
fn search_directories(path: &[u8], directory: bool) -> VecDeque<Vec<u8>> {
    let mut directories = VecDeque::new();
    if !path.starts_with(b"/") {
        return directories;
    }
    let components: Vec<&[u8]> = path
        .split(|byte| *byte == b'/')
        .filter(|part| !part.is_empty())
        .collect();
    let mut prefix = Vec::new();
    for (index, part) in components.iter().enumerate() {
        prefix.push(b'/');
        prefix.extend_from_slice(part);
        let is_final = index + 1 == components.len();
        if !is_final || directory {
            directories.push_back(prefix.clone());
        }
    }
    directories
}
