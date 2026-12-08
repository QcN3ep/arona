// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Open path references to existing mount and inode objects.

use super::{O_CLOEXEC, fd, open, outcome, resolve::Prepared};
use crate::{
    Services,
    file::{Descriptor, O_PATH, OpenFileDescription},
    process::Process,
    syscall::{Outcome, abi::*, is_at_fdcwd},
};
use alloc::{rc::Rc, vec::Vec};

const OPEN_TREE_CLONE: u32 = 1;
const AT_RECURSIVE: u32 = 0x8000;
const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
const AT_NO_AUTOMOUNT: u32 = 0x800;
pub(super) const AT_EMPTY_PATH: usize = 0x1000;

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/fs/namespace.c?h=v6.12
pub(super) fn validate(raw: usize) -> Result<(), Errno> {
    let flags = raw as u32;
    let valid = OPEN_TREE_CLONE
        | O_CLOEXEC
        | AT_EMPTY_PATH as u32
        | AT_NO_AUTOMOUNT
        | AT_RECURSIVE
        | AT_SYMLINK_NOFOLLOW;
    if flags & !valid != 0 || flags & (AT_RECURSIVE | OPEN_TREE_CLONE) == AT_RECURSIVE {
        return Err(EINVAL);
    }

    Ok(())
}

pub(super) fn clones(raw: usize) -> bool {
    raw as u32 & OPEN_TREE_CLONE != 0
}

pub(super) fn follows(raw: usize) -> bool {
    raw as u32 & AT_SYMLINK_NOFOLLOW == 0
}

pub(super) fn resolve_action() -> fs::client::ResolveAction {
    fs::client::ResolveAction::Open {
        options: fs::OpenOptions {
            path_only: true,
            write: false,
            create: false,
            exclusive: false,
            truncate: false,
            permissions: 0,
        },
        directory: false,
        create: None,
    }
}

pub(super) fn open<'a>(
    process: &mut Process<'a>,
    files: &fs::Client<'a>,
    services: &Services<'_>,
    arguments: [usize; 6],
    paths: &mut Prepared<'a>,
) -> Outcome<'a> {
    if clones(arguments[2]) {
        let result = if paths.first().is_none() && !is_at_fdcwd(arguments[0]) {
            fd(arguments[0])
                .and_then(|fd| process.files.get(fd).ok_or(EBADF))
                .and(Err(EOPNOTSUPP))
        } else {
            Err(EOPNOTSUPP)
        };
        return Outcome::Complete(result);
    }
    let flags = O_PATH | arguments[2] as u32 & O_CLOEXEC;
    if paths.first().is_some() {
        let flags = flags
            | if follows(arguments[2]) {
                0
            } else {
                open::O_NOFOLLOW
            };
        return open::openat(process, files, services, flags as usize, 0, paths);
    }
    reference(process, files, arguments[0], flags)
        .unwrap_or_else(|error| Outcome::Complete(Err(error)))
}

fn reference<'a>(
    process: &mut Process<'a>,
    files: &fs::Client<'a>,
    directory: usize,
    flags: u32,
) -> Result<Outcome<'a>, Errno> {
    let (source, node) = if is_at_fdcwd(directory) {
        (Rc::clone(process.cwd.as_ref().ok_or(ENOENT)?), None)
    } else {
        let descriptor = process.files.get(fd(directory)?).ok_or(EBADF)?;
        (Rc::clone(&descriptor.description), descriptor.node)
    };
    let close_on_exec = flags & O_CLOEXEC != 0;
    let descriptor = if source.path_only() {
        Descriptor {
            description: source,
            node,
            close_on_exec,
        }
    } else {
        match source.as_ref() {
            OpenFileDescription::Directory { session, path, .. } => {
                return Ok(Outcome::Complete(open::install_directory(
                    process,
                    session.retain(),
                    path.clone(),
                    flags,
                )));
            }
            OpenFileDescription::Regular { .. }
            | OpenFileDescription::Pipe { node: Some(_), .. } => {
                return Ok(outcome(open::reopen_path(files, source, flags)));
            }
            OpenFileDescription::VirtualDirectory {
                path,
                inode,
                process,
                ..
            } => Descriptor::local_directory(
                path.clone(),
                *inode,
                O_PATH,
                close_on_exec,
                process.clone(),
            ),
            OpenFileDescription::VirtualFile { metadata, .. } => Descriptor::snapshot_node(
                Vec::new(),
                node.unwrap_or(*metadata),
                O_PATH,
                close_on_exec,
            ),
            _ => Descriptor::snapshot_node(
                Vec::new(),
                node.ok_or(EOPNOTSUPP)?,
                O_PATH,
                close_on_exec,
            ),
        }
    };
    Ok(Outcome::Complete(
        process.files.insert(descriptor, 0).ok_or(EMFILE),
    ))
}
