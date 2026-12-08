// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Directory entries and Linux mount-point overlays.

use super::local;
use crate::{Services, process::Process, syscall::abi::Errno};
use alloc::{format, vec::Vec};

#[derive(Clone)]
pub(crate) struct Entry {
    pub name: Vec<u8>,
    pub inode: u64,
    pub kind: u8,
}

impl From<fs::DirEntry> for Entry {
    fn from(entry: fs::DirEntry) -> Self {
        Self {
            name: entry.name,
            inode: entry.inode,
            kind: match entry.kind {
                fs::FileType::Unknown => 0,
                fs::FileType::Directory => 4,
                fs::FileType::Regular => 8,
                fs::FileType::SymbolicLink => 10,
                fs::FileType::Socket => 12,
                fs::FileType::Fifo => 1,
                fs::FileType::CharacterDevice => 2,
                fs::FileType::BlockDevice => 6,
            },
        }
    }
}

pub(crate) fn entries(
    process: &Process<'_>,
    services: &Services<'_>,
    path: &[u8],
) -> Result<Vec<Entry>, Errno> {
    let mut names: Vec<Vec<u8>> = match path {
        b"/dev" => [
            b"null".as_slice(),
            b"zero",
            b"full",
            b"random",
            b"urandom",
            b"tty",
            b"console",
            b"ptmx",
            b"pts",
            b"mqueue",
            b"misc",
            b"rtc",
            b"rtc0",
            b"loop-control",
        ]
        .into_iter()
        .map(<[u8]>::to_vec)
        .collect(),
        b"/dev/misc" => alloc::vec![b"rtc".to_vec()],
        b"/dev/pts" => process
            .namespace
            .ptys
            .live()
            .iter()
            .map(|pair| format!("{}", pair.number()).into_bytes())
            .collect(),
        b"/dev/mqueue" => process
            .namespace
            .mqueues
            .list()
            .iter()
            .map(|queue| queue.name().to_vec())
            .collect(),
        b"/proc" => {
            let mut names = [
                b"self".as_slice(),
                b"thread-self",
                b"net",
                b"sys",
                b"sysvipc",
                b"cpuinfo",
                b"diskstats",
                b"meminfo",
                b"uptime",
                b"version",
                b"mounts",
            ]
            .into_iter()
            .map(<[u8]>::to_vec)
            .collect::<Vec<_>>();
            names.extend(
                process
                    .namespace
                    .processes
                    .borrow()
                    .keys()
                    .map(|id| format!("{id}").into_bytes()),
            );
            names
        }
        b"/proc/net" => [
            b"dev".as_slice(),
            b"route",
            b"tcp",
            b"tcp6",
            b"udp",
            b"udp6",
            b"unix",
        ]
        .into_iter()
        .map(<[u8]>::to_vec)
        .collect(),
        path if super::procfs::fdinfo_path(path).is_some_and(|(_, fd)| fd.is_none()) => {
            let (owner, _) = super::procfs::fdinfo_path(path).ok_or(crate::syscall::abi::ENOENT)?;
            super::procfs::fd_table(process, owner)?
                .borrow()
                .iter()
                .filter(|(_, entry)| entry.info.is_some())
                .map(|(id, _)| format!("{id}").into_bytes())
                .collect()
        }
        path if super::procfs::fd_path(path).is_some_and(|(_, fd)| fd.is_none()) => {
            let (owner, _) = super::procfs::fd_path(path).ok_or(crate::syscall::abi::ENOENT)?;
            super::procfs::fd_table(process, owner)?
                .borrow()
                .keys()
                .map(|id| format!("{id}").into_bytes())
                .collect()
        }
        b"/proc/sys" => alloc::vec![b"fs".to_vec(), b"kernel".to_vec()],
        b"/proc/sys/fs" => alloc::vec![b"nr_open".to_vec(), b"pipe-max-size".to_vec()],
        b"/proc/sys/kernel" => alloc::vec![
            b"pid_max".to_vec(),
            b"shmall".to_vec(),
            b"shmmax".to_vec(),
            b"shmmni".to_vec(),
        ],
        b"/proc/sysvipc" => alloc::vec![b"msg".to_vec(), b"sem".to_vec(), b"shm".to_vec()],
        b"/sys" => alloc::vec![b"block".to_vec(), b"devices".to_vec(), b"kernel".to_vec()],
        b"/sys/block" => process.loops.names().collect(),
        path if crate::file::loop_device::sysfs_device(path).is_some() => {
            let minor = crate::file::loop_device::sysfs_device(path).unwrap();
            let mut names = alloc::vec![b"stat".to_vec(), b"size".to_vec(), b"ro".to_vec()];
            if process.loops.attributes_inode(minor).is_some() {
                names.push(b"loop".to_vec());
            }
            names
        }
        path if crate::file::loop_device::sysfs_attributes(path).is_some() => [
            b"autoclear".as_slice(),
            b"backing_file",
            b"offset",
            b"sizelimit",
        ]
        .into_iter()
        .map(<[u8]>::to_vec)
        .collect(),
        b"/sys/devices" => alloc::vec![b"system".to_vec()],
        b"/sys/devices/system" => alloc::vec![b"cpu".to_vec()],
        b"/sys/devices/system/cpu" => alloc::vec![b"online".to_vec()],
        b"/sys/kernel" => alloc::vec![b"osrelease".to_vec()],
        _ => {
            let info = local::metadata(process, services, path)?;
            if info.mode & 0o170000 != 0o040000 {
                return Err(crate::syscall::abi::ENOTDIR);
            }
            if let Some(directory) = super::procfs::task_directory(process, path) {
                directory.entries(process)?
            } else {
                let mut names = alloc::vec![
                    b"cmdline".to_vec(),
                    b"mounts".to_vec(),
                    b"mountinfo".to_vec(),
                    b"stat".to_vec(),
                    b"comm".to_vec(),
                    b"exe".to_vec(),
                    b"task".to_vec()
                ];
                if let Some(owner) = path.strip_prefix(b"/proc/")
                    && super::procfs::fd_table(process, owner).is_ok()
                {
                    names.extend([b"fd".to_vec(), b"fdinfo".to_vec()]);
                }
                if path
                    .strip_prefix(b"/proc/")
                    .and_then(local::pid)
                    .and_then(|id| process.namespace.process_id(id))
                    == Some(process.pid)
                {
                    names.extend([b"status".to_vec(), b"maps".to_vec(), b"smaps".to_vec()]);
                }
                names
            }
        }
    };
    if path == b"/dev" {
        names.extend(process.loops.names());
        if let Some(blocks) = services.blocks.as_ref() {
            names.extend(blocks.nodes().iter().map(|node| node.name.clone()));
        }
    }
    names.sort_unstable();
    let mut entries = Vec::new();
    for name in names {
        let mut full = path.to_vec();
        full.push(b'/');
        full.extend_from_slice(&name);
        let info = local::metadata(process, services, &full)?;
        entries.push(Entry {
            name,
            inode: info.inode,
            kind: (info.mode >> 12) as u8,
        });
    }
    let info = local::metadata(process, services, path)?;
    let parent = path
        .iter()
        .rposition(|byte| *byte == b'/')
        .unwrap_or(0)
        .max(1);
    let parent_inode = if parent == 1 {
        0
    } else {
        local::metadata(process, services, &path[..parent])?.inode
    };
    entries.insert(
        0,
        Entry {
            name: b"..".to_vec(),
            inode: parent_inode,
            kind: 4,
        },
    );
    entries.insert(
        0,
        Entry {
            name: b".".to_vec(),
            inode: info.inode,
            kind: 4,
        },
    );
    Ok(entries)
}

pub(crate) fn overlay(entries: &mut Vec<Entry>, name: &[u8], info: fs::Metadata) {
    entries.retain(|entry| entry.name != name);
    entries.push(Entry {
        name: name.to_vec(),
        inode: info.inode,
        kind: (info.mode >> 12) as u8,
    });
}
