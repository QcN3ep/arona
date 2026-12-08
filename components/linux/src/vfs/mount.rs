// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! The Linux mount view over native volumes and local filesystem providers.

use alloc::{collections::BTreeMap, vec::Vec};

#[derive(Clone, Copy)]
pub(crate) enum Backend {
    Native,
    Proc,
    Sys,
    Device,
    Pty,
    Mqueue,
}

pub(crate) struct Mount {
    pub path: &'static [u8],
    pub backend: Backend,
    pub name: &'static str,
    pub magic: u64,
    pub readonly: bool,
}

pub(crate) const MOUNTS: &[Mount] = &[
    Mount {
        path: b"/",
        backend: Backend::Native,
        name: "",
        magic: 0,
        readonly: false,
    },
    Mount {
        path: b"/dev",
        backend: Backend::Device,
        name: "devfs",
        magic: 0x1373,
        readonly: false,
    },
    Mount {
        path: b"/proc",
        backend: Backend::Proc,
        name: "proc",
        magic: 0x9fa0,
        readonly: true,
    },
    Mount {
        path: b"/sys",
        backend: Backend::Sys,
        name: "sysfs",
        magic: 0x6265_6572,
        readonly: true,
    },
    Mount {
        path: b"/dev/pts",
        backend: Backend::Pty,
        name: "devpts",
        magic: 0x1cd1,
        readonly: false,
    },
    Mount {
        path: b"/dev/mqueue",
        backend: Backend::Mqueue,
        name: "mqueue",
        magic: 0x1980_0202,
        readonly: false,
    },
    Mount {
        path: b"/dev/shm",
        backend: Backend::Native,
        name: "",
        magic: 0,
        readonly: false,
    },
    Mount {
        path: b"/dev/hugepages",
        backend: Backend::Native,
        name: "",
        magic: 0,
        readonly: false,
    },
];

pub(crate) fn at(path: &[u8]) -> &'static Mount {
    MOUNTS
        .iter()
        .filter(|mount| {
            mount.path == b"/"
                || path == mount.path
                || path
                    .strip_prefix(mount.path)
                    .is_some_and(|tail| tail.starts_with(b"/"))
        })
        .max_by_key(|mount| mount.path.len())
        .unwrap()
}

pub(crate) fn statistics(path: &[u8]) -> fs::Statistics {
    let mount = at(path);
    fs::Statistics {
        kind: mount.magic,
        device: identity(path),
        block_size: 4096,
        name_length: 255,
        flags: u64::from(mount.readonly),
        ..fs::Statistics::default()
    }
}

pub(crate) fn identity(path: &[u8]) -> u64 {
    0x8000_0000_0000_0000 | at(path).magic
}

#[derive(Clone, Copy)]
pub(crate) enum Format {
    Mounts,
    MountInfo,
}

struct Record {
    id: u64,
    device: u64,
    kind: &'static str,
    source: Vec<u8>,
    readonly: bool,
    no_symlink_follow: bool,
}

#[derive(Default)]
pub(crate) struct Table(BTreeMap<Vec<u8>, Record>);

impl Table {
    pub fn insert_volume(&mut self, volume: fs::Volume) {
        if !matches!(at(&volume.path).backend, Backend::Native) {
            return;
        }
        let kind = match volume.block_type {
            Some(fs::BlockFsType::Ext2) => "ext2",
            Some(fs::BlockFsType::Ext3) => "ext3",
            Some(fs::BlockFsType::Ext4) => "ext4",
            Some(fs::BlockFsType::Fat32) => "vfat",
            None => match volume.statistics.kind {
                0x0102_1994 => "tmpfs",
                0x9584_58f6 => "hugetlbfs",
                0x8584_58f6 => "ramfs",
                _ => "archive",
            },
        };
        self.0.insert(
            volume.path,
            Record {
                id: volume.root.mount,
                device: volume.root.device,
                kind,
                source: volume.source,
                readonly: volume.statistics.flags & 1 != 0,
                no_symlink_follow: volume.statistics.flags & fs::Statistics::NO_SYMLINK_FOLLOW != 0,
            },
        );
    }

    pub fn render(&mut self, format: Format) -> Vec<u8> {
        for mount in MOUNTS
            .iter()
            .filter(|mount| !matches!(mount.backend, Backend::Native))
        {
            self.0.insert(
                mount.path.to_vec(),
                Record {
                    id: identity(mount.path),
                    device: super::local::device_id(mount.path),
                    kind: mount.name,
                    source: Vec::new(),
                    readonly: mount.readonly,
                    no_symlink_follow: false,
                },
            );
        }
        let mut output = Vec::new();
        for (path, record) in &self.0 {
            let access = if record.readonly { "ro" } else { "rw" };
            let symlink_option = if record.no_symlink_follow {
                ",nosymfollow"
            } else {
                ""
            };
            let source = if record.source.is_empty() {
                record.kind.as_bytes()
            } else {
                &record.source
            };
            match format {
                Format::Mounts => {
                    append_path(&mut output, source);
                    output.push(b' ');
                    append_path(&mut output, path);
                    output.extend_from_slice(
                        alloc::format!(" {} {access}{symlink_option},relatime 0 0\n", record.kind)
                            .as_bytes(),
                    );
                }
                Format::MountInfo => {
                    let parent = self.parent(path).map_or(record.id, |parent| parent.id);
                    let (major, minor) = device_parts(record.device);
                    // REFERENCE: https://man7.org/linux/man-pages/man5/proc_pid_mountinfo.5.html
                    output.extend_from_slice(
                        alloc::format!("{} {parent} {major}:{minor} / ", record.id).as_bytes(),
                    );
                    append_path(&mut output, path);
                    output.extend_from_slice(
                        alloc::format!(" {access}{symlink_option},relatime - {} ", record.kind)
                            .as_bytes(),
                    );
                    append_path(&mut output, source);
                    output.extend_from_slice(alloc::format!(" {access}\n").as_bytes());
                }
            }
        }
        output
    }

    fn parent(&self, mut path: &[u8]) -> Option<&Record> {
        while path != b"/" {
            path = split(path).0;
            if let Some(record) = self.0.get(path) {
                return Some(record);
            }
        }
        None
    }
}

fn append_path(output: &mut Vec<u8>, path: &[u8]) {
    for &byte in path {
        match byte {
            b' ' => output.extend_from_slice(b"\\040"),
            b'\t' => output.extend_from_slice(b"\\011"),
            b'\n' => output.extend_from_slice(b"\\012"),
            b'\\' => output.extend_from_slice(b"\\134"),
            _ => output.push(byte),
        }
    }
}

pub(crate) fn split(path: &[u8]) -> (&[u8], &[u8]) {
    let end = path.iter().rposition(|byte| *byte == b'/').unwrap_or(0);
    (&path[..end.max(1)], &path[end + 1..])
}

pub(crate) fn device_parts(device: u64) -> (u32, u32) {
    (
        ((device >> 8) & 0xfff | (device >> 32) & 0xffff_f000) as u32,
        (device & 0xff | (device >> 12) & 0xffff_ff00) as u32,
    )
}
