// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use crate::Error;
use alloc::{collections::VecDeque, vec::Vec};

/// Traversal options for whole-path resolution in [`crate::namespace::Namespace`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ResolveOptions {
    pub follow: bool,
    pub missing: bool,
    pub directory: bool,
    pub links: usize,
    /// Preserve mount expiry marks during an unmount lookup.
    pub unmount: bool,
}

impl ResolveOptions {
    pub(crate) fn encode(self) -> Result<u64, Error> {
        if self.links > 40 {
            return Err(Error::TooManyLinks);
        }
        Ok(u64::from(self.follow)
            | (u64::from(self.missing) << 1)
            | (u64::from(self.directory) << 2)
            | (u64::from(self.unmount) << 3)
            | ((self.links as u64) << 8))
    }

    pub(crate) fn decode(raw: u64) -> Result<Self, Error> {
        if raw & !0xff0f != 0 {
            return Err(Error::InvalidRequest);
        }
        let links = ((raw >> 8) & 0xff) as usize;
        if links > 40 {
            return Err(Error::TooManyLinks);
        }
        Ok(Self {
            follow: raw & 1 != 0,
            missing: raw & 2 != 0,
            directory: raw & 4 != 0,
            links,
            unmount: raw & 8 != 0,
        })
    }
}

/// Outcome of resolving a path that may cross into a client-managed mount.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResolveOutcome {
    Complete {
        path: Vec<u8>,
        info: Option<crate::Metadata>,
    },
    Partial {
        path: Vec<u8>,
        remaining: Vec<u8>,
        directory: bool,
        links: usize,
    },
}

pub(crate) fn is_canonical_absolute(path: &[u8]) -> bool {
    if path == b"/" {
        return true;
    }
    path.starts_with(b"/")
        && !path.ends_with(b"/")
        && path.len() < 4096
        && !path.contains(&0)
        && path[1..]
            .split(|&byte| byte == b'/')
            .all(|part| !part.is_empty() && part != b"." && part != b".." && part.len() <= 255)
}

pub(crate) fn components(path: &[u8]) -> Result<Vec<&[u8]>, Error> {
    if path.is_empty() || path.len() > 4096 || path.contains(&0) {
        return Err(Error::InvalidRequest);
    }
    let mut result = Vec::new();
    for part in path.split(|byte| *byte == b'/') {
        if part.is_empty() || part == b"." {
            continue;
        }
        if part == b".." || part.len() > 255 {
            return Err(Error::InvalidRequest);
        }
        result.push(part);
    }
    Ok(result)
}

pub(crate) fn normalize(path: &[u8]) -> Result<Vec<u8>, Error> {
    let parts = components(path)?;
    Ok(parts.join(&b'/'))
}

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/fs/namei.c?h=v6.12
impl crate::namespace::Namespace {
    pub(crate) fn resolve(
        &self,
        base: &[u8],
        path: &[u8],
        follow: bool,
        missing: bool,
    ) -> Result<Vec<u8>, Error> {
        match self.resolve_client(
            base,
            path,
            ResolveOptions {
                follow,
                missing,
                directory: false,
                links: 0,
                unmount: false,
            },
            &[],
        )? {
            ResolveOutcome::Complete { path, .. } => Ok(path),
            ResolveOutcome::Partial { .. } => Err(Error::InvalidData),
        }
    }

    pub(crate) fn resolve_client(
        &self,
        base: &[u8],
        path: &[u8],
        options: ResolveOptions,
        foreign_mounts: &[Vec<u8>],
    ) -> Result<ResolveOutcome, Error> {
        if path.is_empty() || path.contains(&0) {
            return Err(Error::InvalidRequest);
        }
        if path.len() >= 4096 {
            return Err(Error::NameTooLong);
        }
        if options.links > 40 {
            return Err(Error::TooManyLinks);
        }
        let mut state = WalkState {
            resolved: if path.starts_with(b"/") {
                Vec::new()
            } else {
                components(base)?.into_iter().map(<[u8]>::to_vec).collect()
            },
            pending: path
                .split(|byte| *byte == b'/')
                .filter(|part| !part.is_empty())
                .map(<[u8]>::to_vec)
                .collect(),
            directory: options.directory || path.ends_with(b"/"),
            links: options.links,
            current_info: None,
        };
        if let Some(partial) = self.check_foreign(&state, foreign_mounts) {
            return Ok(partial);
        }
        while let Some(part) = state.pending.pop_front() {
            if let Some(outcome) = self.step_component(&mut state, part, options, foreign_mounts)? {
                return Ok(outcome);
            }
        }
        let name = absolute(&state.resolved);
        let info = match state.current_info {
            Some(info) => info,
            None => self.lookup_metadata(&name, !options.unmount)?,
        };
        if state.directory && crate::FileType::from_mode(info.mode) != crate::FileType::Directory {
            return Err(Error::NotDirectory);
        }
        Ok(ResolveOutcome::Complete {
            path: name,
            info: Some(info),
        })
    }

    fn step_component(
        &self,
        state: &mut WalkState,
        part: Vec<u8>,
        options: ResolveOptions,
        foreign_mounts: &[Vec<u8>],
    ) -> Result<Option<ResolveOutcome>, Error> {
        if part.len() > 255 {
            return Err(Error::NameTooLong);
        }
        if part == b"." {
            return Ok(None);
        }
        if part == b".." {
            state.resolved.pop();
            state.current_info = None;
            return Ok(self.check_foreign(state, foreign_mounts));
        }
        state.resolved.push(part);
        let name = absolute(&state.resolved);
        if name.len() >= 4096 {
            return Err(Error::NameTooLong);
        }
        if self.should_yield_foreign(state, foreign_mounts) {
            return Ok(Some(ResolveOutcome::Partial {
                path: name,
                remaining: join_pending(&state.pending),
                directory: state.directory,
                links: state.links,
            }));
        }
        let info = match self.lookup_metadata(&name, !options.unmount) {
            Err(Error::NotFound)
                if options.missing && state.pending.is_empty() && !state.directory =>
            {
                return Ok(Some(ResolveOutcome::Complete {
                    path: name,
                    info: None,
                }));
            }
            result => result?,
        };
        if crate::FileType::from_mode(info.mode) == crate::FileType::SymbolicLink
            && (options.follow || !state.pending.is_empty() || state.directory)
        {
            self.check_symlink_traversal(&name)?;
            state.links += 1;
            if state.links > 40 {
                return Err(Error::TooManyLinks);
            }
            let target = self.lookup_link(&name, !options.unmount)?;
            if target.is_empty() {
                return Err(Error::NotFound);
            }
            if target.len() >= 4096 {
                return Err(Error::NameTooLong);
            }
            state.resolved.pop();
            state.current_info = None;
            if target.starts_with(b"/") {
                state.resolved.clear();
            }
            if state.pending.is_empty() && target.ends_with(b"/") {
                state.directory = true;
            }
            for next in target
                .split(|byte| *byte == b'/')
                .filter(|part| !part.is_empty())
                .rev()
            {
                state.pending.push_front(next.to_vec());
            }
            return Ok(self.check_foreign(state, foreign_mounts));
        }
        if (!state.pending.is_empty() || state.directory)
            && crate::FileType::from_mode(info.mode) != crate::FileType::Directory
        {
            return Err(Error::NotDirectory);
        }
        state.current_info = Some(info);
        Ok(None)
    }

    fn check_foreign(
        &self,
        state: &WalkState,
        foreign_mounts: &[Vec<u8>],
    ) -> Option<ResolveOutcome> {
        self.should_yield_foreign(state, foreign_mounts)
            .then(|| ResolveOutcome::Partial {
                path: absolute(&state.resolved),
                remaining: join_pending(&state.pending),
                directory: state.directory,
                links: state.links,
            })
    }

    fn should_yield_foreign(&self, state: &WalkState, foreign_mounts: &[Vec<u8>]) -> bool {
        let normalized = state.resolved.join(&b'/');
        if !self.is_foreign(&normalized, foreign_mounts) {
            return false;
        }
        if foreign_mounts
            .iter()
            .any(|mount| mount.as_slice() == normalized.as_slice())
            && let Some(next) = state.pending.iter().find(|part| part.as_slice() != b".")
            && next.as_slice() != b".."
        {
            let mut child = normalized;
            child.push(b'/');
            child.extend_from_slice(next);
            if !self.is_foreign(&child, foreign_mounts) {
                return false;
            }
        }
        true
    }
}

struct WalkState {
    resolved: Vec<Vec<u8>>,
    pending: VecDeque<Vec<u8>>,
    directory: bool,
    links: usize,
    current_info: Option<crate::Metadata>,
}

fn absolute(parts: &[Vec<u8>]) -> Vec<u8> {
    let mut path = alloc::vec![b'/'];
    path.extend(parts.join(&b'/'));
    path
}

fn join_pending(pending: &VecDeque<Vec<u8>>) -> Vec<u8> {
    let mut out = Vec::new();
    for (index, part) in pending.iter().enumerate() {
        if index > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(part);
    }
    out
}
