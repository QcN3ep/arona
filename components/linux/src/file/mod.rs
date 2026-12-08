// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! File descriptors and shared open state.

pub(crate) mod block;
pub(crate) mod epoll;
pub(crate) mod flock;
pub(crate) mod inotify;
pub(crate) mod loop_device;
pub(crate) mod loopback;
pub(crate) mod mount_object;
pub(crate) mod perf_clock;
pub(crate) mod pipe;
pub(crate) mod record_lock;
pub(crate) mod socket;
pub(crate) mod socketpair;
pub(crate) mod terminal;
pub(crate) mod timer;

use alloc::{collections::BTreeMap, rc::Rc, vec::Vec};
use core::cell::{Cell, RefCell};
pub(crate) use timer::TimerState;

use crate::process::mqueue::Queue;

pub(crate) const O_APPEND: u32 = 0x400;
pub(crate) const O_NONBLOCK: u32 = 0x800;
pub(crate) const O_DSYNC: u32 = 0x1000;
pub(crate) const O_ASYNC: u32 = 0x2000;
pub(crate) const O_PATH: u32 = 0x200000;

pub(crate) struct FileTable<'a> {
    entries: BTreeMap<usize, Descriptor<'a>>,
    maximum: usize,
    pub proc_fds: Rc<ProcFds>,
}

pub(crate) type ProcFds = RefCell<BTreeMap<usize, ProcFd>>;

#[derive(Clone)]
pub(crate) struct ProcFd {
    pub name: Rc<Vec<u8>>,
    pub regular: Option<Rc<fs::client::FileConnection>>,
    pub directory: Option<Rc<fs::client::FileConnection>>,
    pub memfd: Option<Rc<Memfd>>,
    pub mode: u32,
    pub info: Option<ProcFdInfo>,
    pub close_on_exec: bool,
}

#[derive(Clone)]
pub(crate) struct ProcFdInfo {
    pub flags: Rc<Cell<u32>>,
    pub pos: Rc<Cell<usize>>,
    pub local: Option<(u64, u64)>,
    pub inotify: Option<alloc::rc::Weak<inotify::Instance>>,
}

pub(crate) struct Descriptor<'a> {
    /// Identity retained when a Linux-local node opens a device or snapshot.
    pub node: Option<fs::Metadata>,
    pub description: Rc<OpenFileDescription<'a>>,
    pub close_on_exec: bool,
}

/// An array map owns zero-initialized storage until its last descriptor closes.
pub(crate) struct ArrayMap {
    pub storage: runtime::Handle<runtime::Memory>,
    pub value_size: usize,
    pub entries: u32,
}

#[derive(Clone, Copy)]
pub(crate) enum Virtual {
    Null,
    Zero,
    Full,
    Random,
    LoopControl,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ReadAdvice {
    #[default]
    Normal,
    Random,
    Sequential,
}

pub(crate) struct Memfd {
    pub seals: Cell<u32>,
    pub sealing: Cell<bool>,
    mappings: Cell<usize>,
}

impl Memfd {
    pub fn new(seals: u32) -> Self {
        Self {
            seals: Cell::new(seals),
            sealing: Cell::new(false),
            mappings: Cell::new(0),
        }
    }

    pub fn writable_mappings(&self) -> bool {
        self.mappings.get() != 0
    }

    pub fn map_writable(self: &Rc<Self>) -> MemfdMapping {
        self.mappings.set(self.mappings.get() + 1);
        MemfdMapping(Rc::clone(self))
    }
}

pub(crate) struct MemfdMapping(Rc<Memfd>);

impl Drop for MemfdMapping {
    fn drop(&mut self) {
        self.0.mappings.set(self.0.mappings.get() - 1);
    }
}

#[allow(clippy::large_enum_variant)]
pub(crate) enum OpenFileDescription<'a> {
    Socket {
        state: socket::Socket<'a>,
        flags: Cell<u32>,
    },
    SocketPair {
        state: Rc<socketpair::SocketPair>,
        flags: Cell<u32>,
    },
    Pipe {
        end: pipe::PipeEnd,
        node: Option<pipe::NamedNode<'a>>,
        flags: Cell<u32>,
    },
    Terminal {
        terminal: Rc<terminal::Terminal>,
        flags: Cell<u32>,
    },
    Directory {
        session: fs::Directory<'a>,
        _lifetime: Rc<inotify::Lifetime>,
        path: Option<Rc<Vec<u8>>>,
        lock: flock::Owner,
        flags: Rc<Cell<u32>>,
        offset: Rc<Cell<usize>>,
        busy: Cell<bool>,
        entries: RefCell<Option<Vec<crate::vfs::Entry>>>,
    },
    Regular {
        file: fs::File<'a>,
        _lifetime: Option<Rc<inotify::Lifetime>>,
        lock: flock::Owner,
        advice: Cell<ReadAdvice>,
        memfd: Option<Rc<Memfd>>,
        /// Mapping identity and huge page granule, reused across mmap calls.
        mapping: RefCell<Option<Rc<fs::client::MappingSource>>>,
        flags: Rc<Cell<u32>>,
        offset: Rc<Cell<usize>>,
        busy: Cell<bool>,
        /// Name used to open the file, kept as the backing path for mappings.
        path: Option<Rc<Vec<u8>>>,
    },
    Block {
        device: Rc<block::BlockDevice<'a>>,
        flags: Cell<u32>,
        offset: Cell<usize>,
    },
    Signalfd {
        mask: Cell<u64>,
        flags: Cell<u32>,
    },
    Pidfd {
        target: Rc<crate::process::pidfd::Pidfd>,
        flags: Cell<u32>,
    },
    Timerfd {
        state: Rc<TimerState>,
        flags: Cell<u32>,
    },
    Eventfd {
        counter: Cell<u64>,
        semaphore: bool,
        read_epoch: Cell<u64>,
        write_epoch: Cell<u64>,
        flags: Cell<u32>,
    },
    BpfMap {
        map: ArrayMap,
        flags: Cell<u32>,
    },
    PerfClock {
        event: perf_clock::Event,
        flags: Cell<u32>,
    },
    Inotify {
        state: Rc<inotify::Instance>,
        flags: Rc<Cell<u32>>,
    },
    Epoll {
        state: Rc<epoll::Epoll<'a>>,
        flags: Cell<u32>,
    },
    MountObject(Rc<mount_object::MountObject<'a>>),
    Virtual {
        kind: Virtual,
        flags: Cell<u32>,
    },
    Rtc {
        flags: Cell<u32>,
    },
    VirtualFile {
        data: RefCell<Vec<u8>>,
        loop_stats: Option<Rc<fs::disk_stats::DiskStats>>,
        metadata: fs::Metadata,
        flags: Cell<u32>,
        offset: Cell<usize>,
        _queue: Option<Rc<Queue>>,
    },
    VirtualDirectory {
        process: Option<Rc<crate::process::pidfd::Pidfd>>,
        inode: u64,
        path: Vec<u8>,
        entries: RefCell<Option<Vec<crate::vfs::Entry>>>,
        flags: Rc<Cell<u32>>,
        offset: Rc<Cell<usize>>,
        busy: Cell<bool>,
    },
    MessageQueue {
        queue: Rc<Queue>,
        flags: Cell<u32>,
    },
    MqueueFile {
        queue: Rc<Queue>,
        flags: Cell<u32>,
        offset: Cell<usize>,
    },
}

pub(crate) struct FilePosition<'a> {
    description: Rc<OpenFileDescription<'a>>,
}

impl<'a> FileTable<'a> {
    pub fn new(terminal: Rc<terminal::Terminal>) -> Self {
        let description = Rc::new(OpenFileDescription::Terminal {
            terminal: Rc::clone(&terminal),
            flags: Cell::new(1),
        });
        let mut table = Self {
            maximum: crate::limits::Limits::default().file_descriptors(),
            proc_fds: Rc::default(),
            entries: [
                (
                    1,
                    Descriptor {
                        node: None,
                        description: Rc::clone(&description),
                        close_on_exec: false,
                    },
                ),
                (
                    2,
                    Descriptor {
                        node: None,
                        description,
                        close_on_exec: false,
                    },
                ),
            ]
            .into_iter()
            .collect(),
        };
        if terminal.has_input() {
            table.entries.insert(
                0,
                Descriptor {
                    node: None,
                    description: Rc::new(OpenFileDescription::Terminal {
                        terminal,
                        flags: Cell::new(0),
                    }),
                    close_on_exec: false,
                },
            );
        }
        table
    }

    pub fn get(&self, fd: usize) -> Option<&Descriptor<'a>> {
        self.entries.get(&fd)
    }

    pub fn get_mut(&mut self, fd: usize) -> Option<&mut Descriptor<'a>> {
        self.entries.get_mut(&fd)
    }

    fn update_proc_fd(&self, fd: usize, descriptor: &Descriptor<'_>) {
        let mut entries = self.proc_fds.borrow_mut();
        let empty = || Rc::new(Vec::new());
        let entry = match descriptor.description.as_ref() {
            OpenFileDescription::Regular {
                file,
                path,
                memfd,
                flags,
                offset,
                ..
            } => ProcFd {
                name: path.clone().unwrap_or_else(empty),
                regular: Some(file.identity()),
                directory: None,
                memfd: memfd.clone(),
                mode: flags.get() & 3,
                info: Some(ProcFdInfo {
                    flags: Rc::clone(flags),
                    pos: Rc::clone(offset),
                    local: None,
                    inotify: None,
                }),
                close_on_exec: descriptor.close_on_exec,
            },
            OpenFileDescription::Directory {
                session,
                path,
                flags,
                offset,
                ..
            } => ProcFd {
                name: path.clone().unwrap_or_else(empty),
                regular: None,
                directory: Some(session.identity()),
                memfd: None,
                mode: 0,
                info: Some(ProcFdInfo {
                    flags: Rc::clone(flags),
                    pos: Rc::clone(offset),
                    local: None,
                    inotify: None,
                }),
                close_on_exec: descriptor.close_on_exec,
            },
            OpenFileDescription::VirtualDirectory {
                path,
                inode,
                flags,
                offset,
                ..
            } => ProcFd {
                name: Rc::new(path.clone()),
                regular: None,
                directory: None,
                memfd: None,
                mode: 0,
                info: Some(ProcFdInfo {
                    flags: Rc::clone(flags),
                    pos: Rc::clone(offset),
                    local: Some((crate::vfs::mount::identity(path), *inode)),
                    inotify: None,
                }),
                close_on_exec: descriptor.close_on_exec,
            },
            OpenFileDescription::SocketPair { state, .. } => ProcFd {
                name: Rc::new(alloc::format!("socket:[{}]", state.inode()).into_bytes()),
                regular: None,
                directory: None,
                memfd: None,
                mode: 0,
                info: None,
                close_on_exec: descriptor.close_on_exec,
            },
            OpenFileDescription::Inotify { state, flags } => {
                let metadata = inotify::metadata();
                ProcFd {
                    name: Rc::new(b"anon_inode:inotify".to_vec()),
                    regular: None,
                    directory: None,
                    memfd: None,
                    mode: 0,
                    info: Some(ProcFdInfo {
                        flags: Rc::clone(flags),
                        pos: Rc::default(),
                        local: Some((metadata.mount, metadata.inode)),
                        inotify: Some(Rc::downgrade(state)),
                    }),
                    close_on_exec: descriptor.close_on_exec,
                }
            }
            OpenFileDescription::Pidfd { flags, .. } => ProcFd {
                name: Rc::new(b"anon_inode:[pidfd]".to_vec()),
                regular: None,
                directory: None,
                memfd: None,
                mode: flags.get() & 3,
                info: None,
                close_on_exec: descriptor.close_on_exec,
            },
            OpenFileDescription::Pipe { end, flags, node } => ProcFd {
                name: node.as_ref().map_or_else(
                    || Rc::new(alloc::format!("pipe:[{}]", end.inode()).into_bytes()),
                    |node| Rc::clone(&node.path),
                ),
                regular: None,
                directory: None,
                memfd: None,
                mode: flags.get() & 3,
                info: None,
                close_on_exec: descriptor.close_on_exec,
            },
            _ => {
                entries.remove(&fd);
                return;
            }
        };
        entries.insert(fd, entry);
    }

    pub fn has_available(&self) -> bool {
        self.available(0).is_some()
    }

    pub fn available(&self, minimum: usize) -> Option<usize> {
        let mut available = minimum;
        for &fd in self.entries.range(minimum..).map(|(fd, _)| fd) {
            if fd != available {
                break;
            }
            available += 1;
        }
        (available < self.maximum).then_some(available)
    }

    pub fn insert(&mut self, descriptor: Descriptor<'a>, minimum: usize) -> Option<usize> {
        let available = self.available(minimum)?;
        self.update_proc_fd(available, &descriptor);
        self.entries.insert(available, descriptor);
        Some(available)
    }

    pub fn set_close_on_exec(&mut self, fd: usize, close_on_exec: bool) {
        if let Some(descriptor) = self.entries.get_mut(&fd) {
            descriptor.close_on_exec = close_on_exec;
        }
        if let Some(entry) = self.proc_fds.borrow_mut().get_mut(&fd) {
            entry.close_on_exec = close_on_exec;
        }
    }

    pub fn replace(&mut self, fd: usize, descriptor: Descriptor<'a>) {
        self.update_proc_fd(fd, &descriptor);
        self.entries.insert(fd, descriptor);
    }

    pub fn close(&mut self, fd: usize) -> bool {
        self.proc_fds.borrow_mut().remove(&fd);
        self.entries.remove(&fd).is_some()
    }
}

impl<'a> Descriptor<'a> {
    pub fn terminal(terminal: Rc<terminal::Terminal>, flags: u32, close_on_exec: bool) -> Self {
        Self {
            node: None,
            description: Rc::new(OpenFileDescription::Terminal {
                terminal,
                flags: Cell::new(flags),
            }),
            close_on_exec,
        }
    }
    pub fn signalfd(mask: u64, flags: u32, close_on_exec: bool) -> Self {
        Self {
            node: None,
            description: Rc::new(OpenFileDescription::Signalfd {
                mask: Cell::new(mask),
                flags: Cell::new(2 | flags),
            }),
            close_on_exec,
        }
    }

    pub fn timerfd(state: Rc<TimerState>, flags: u32, close_on_exec: bool) -> Self {
        Self {
            node: None,
            description: Rc::new(OpenFileDescription::Timerfd {
                state,
                flags: Cell::new(2 | flags),
            }),
            close_on_exec,
        }
    }

    pub fn eventfd(initial: u32, flags: u32, close_on_exec: bool) -> Self {
        Self {
            node: None,
            description: Rc::new(OpenFileDescription::Eventfd {
                counter: Cell::new(u64::from(initial)),
                semaphore: flags & 1 != 0,
                read_epoch: Cell::new(0),
                write_epoch: Cell::new(0),
                flags: Cell::new(2 | (flags & O_NONBLOCK)),
            }),
            close_on_exec,
        }
    }

    pub fn epoll(close_on_exec: bool) -> Self {
        Self {
            node: None,
            description: Rc::new(OpenFileDescription::Epoll {
                state: Rc::new(epoll::Epoll::new()),
                flags: Cell::new(2),
            }),
            close_on_exec,
        }
    }
    pub fn rtc(flags: u32, close_on_exec: bool) -> Self {
        Self {
            node: None,
            description: Rc::new(OpenFileDescription::Rtc {
                flags: Cell::new(flags),
            }),
            close_on_exec,
        }
    }

    pub fn virtual_file(kind: Virtual, flags: u32, close_on_exec: bool) -> Self {
        Self {
            node: None,
            description: Rc::new(OpenFileDescription::Virtual {
                kind,
                flags: Cell::new(flags),
            }),
            close_on_exec,
        }
    }
    pub fn block(device: Rc<block::BlockDevice<'a>>, flags: u32, close_on_exec: bool) -> Self {
        Self {
            node: None,
            description: Rc::new(OpenFileDescription::Block {
                device,
                flags: Cell::new(flags),
                offset: Cell::new(0),
            }),
            close_on_exec,
        }
    }

    pub fn regular(
        file: fs::File<'a>,
        flags: u32,
        close_on_exec: bool,
        path: Option<Rc<Vec<u8>>>,
        namespace: &Rc<crate::process::namespace::PidNamespace>,
    ) -> Self {
        let lifetime = file
            .inode_identity()
            .map(|inode| inotify::Lifetime::new(namespace, inode));
        Self::regular_description(file, flags, close_on_exec, path, None, lifetime)
    }

    pub fn memory_file(
        file: fs::File<'a>,
        flags: u32,
        close_on_exec: bool,
        name: Rc<Vec<u8>>,
        seals: u32,
    ) -> Self {
        Self::regular_with_memfd(
            file,
            flags,
            close_on_exec,
            Some(name),
            Some(Rc::new(Memfd::new(seals))),
        )
    }

    pub(crate) fn regular_with_memfd(
        file: fs::File<'a>,
        flags: u32,
        close_on_exec: bool,
        path: Option<Rc<Vec<u8>>>,
        memfd: Option<Rc<Memfd>>,
    ) -> Self {
        Self::regular_description(file, flags, close_on_exec, path, memfd, None)
    }

    fn regular_description(
        file: fs::File<'a>,
        flags: u32,
        close_on_exec: bool,
        path: Option<Rc<Vec<u8>>>,
        memfd: Option<Rc<Memfd>>,
        lifetime: Option<Rc<inotify::Lifetime>>,
    ) -> Self {
        Self {
            node: None,
            description: Rc::new(OpenFileDescription::Regular {
                file,
                _lifetime: lifetime,
                lock: flock::Owner::default(),
                advice: Cell::new(ReadAdvice::Normal),
                memfd,
                mapping: RefCell::new(None),
                flags: Rc::new(Cell::new(flags)),
                offset: Rc::default(),
                busy: Cell::new(false),
                path,
            }),
            close_on_exec,
        }
    }

    pub fn snapshot(data: Vec<u8>, inode: u64, flags: u32, close_on_exec: bool) -> Self {
        let metadata = fs::Metadata {
            device: 0x7072,
            inode,
            size: data.len() as u64,
            blocks: (data.len() as u64).div_ceil(512),
            links: 1,
            mode: 0o100444,
            ..fs::Metadata::default()
        };
        Self::snapshot_node(data, metadata, flags, close_on_exec)
    }

    pub fn snapshot_node(
        data: Vec<u8>,
        metadata: fs::Metadata,
        flags: u32,
        close_on_exec: bool,
    ) -> Self {
        Self::snapshot_node_with_queue(data, metadata, flags, close_on_exec, None)
    }

    pub fn snapshot_node_with_queue(
        data: Vec<u8>,
        metadata: fs::Metadata,
        flags: u32,
        close_on_exec: bool,
        queue: Option<Rc<Queue>>,
    ) -> Self {
        Self {
            node: None,
            description: Rc::new(OpenFileDescription::VirtualFile {
                data: RefCell::new(data),
                loop_stats: None,
                metadata,
                flags: Cell::new(flags),
                offset: Cell::new(0),
                _queue: queue,
            }),
            close_on_exec,
        }
    }

    pub fn loop_statistics(
        stats: Rc<fs::disk_stats::DiskStats>,
        metadata: fs::Metadata,
        flags: u32,
        close_on_exec: bool,
    ) -> Self {
        Self {
            node: None,
            description: Rc::new(OpenFileDescription::VirtualFile {
                data: RefCell::default(),
                loop_stats: Some(stats),
                metadata,
                flags: Cell::new(flags),
                offset: Cell::new(0),
                _queue: None,
            }),
            close_on_exec,
        }
    }

    pub fn virtual_directory(inode: u64, flags: u32, close_on_exec: bool) -> Self {
        Self::local_directory(b"/dev/mqueue".to_vec(), inode, flags, close_on_exec, None)
    }

    pub fn local_directory(
        path: Vec<u8>,
        inode: u64,
        flags: u32,
        close_on_exec: bool,
        process: Option<Rc<crate::process::pidfd::Pidfd>>,
    ) -> Self {
        Self {
            node: None,
            description: Rc::new(OpenFileDescription::VirtualDirectory {
                process,
                inode,
                path,
                entries: RefCell::new(None),
                flags: Rc::new(Cell::new(flags)),
                offset: Rc::default(),
                busy: Cell::new(false),
            }),
            close_on_exec,
        }
    }

    pub fn message_queue(queue: Rc<Queue>, flags: u32, close_on_exec: bool) -> Self {
        Self {
            node: None,
            description: Rc::new(OpenFileDescription::MessageQueue {
                queue,
                flags: Cell::new(flags),
            }),
            close_on_exec,
        }
    }

    pub fn mqueue_file(queue: Rc<Queue>, flags: u32, close_on_exec: bool) -> Self {
        Self {
            node: None,
            description: Rc::new(OpenFileDescription::MqueueFile {
                queue,
                flags: Cell::new(flags & 3),
                offset: Cell::new(0),
            }),
            close_on_exec,
        }
    }

    pub fn duplicate(&self, close_on_exec: bool) -> Self {
        Self {
            node: self.node,
            description: Rc::clone(&self.description),
            close_on_exec,
        }
    }
}

impl<'a> OpenFileDescription<'a> {
    pub fn flags(&self) -> u32 {
        self.flag_cell().get()
    }

    fn flag_cell(&self) -> &Cell<u32> {
        match self {
            Self::MountObject(object) => &object.flags,
            Self::Directory { flags, .. }
            | Self::Regular { flags, .. }
            | Self::VirtualDirectory { flags, .. }
            | Self::Inotify { flags, .. } => flags,
            Self::Socket { flags, .. }
            | Self::SocketPair { flags, .. }
            | Self::Pipe { flags, .. }
            | Self::Terminal { flags, .. }
            | Self::Block { flags, .. }
            | Self::Eventfd { flags, .. }
            | Self::BpfMap { flags, .. }
            | Self::PerfClock { flags, .. }
            | Self::Epoll { flags, .. }
            | Self::Timerfd { flags, .. }
            | Self::Pidfd { flags, .. }
            | Self::Signalfd { flags, .. }
            | Self::Virtual { flags, .. }
            | Self::VirtualFile { flags, .. }
            | Self::Rtc { flags }
            | Self::MessageQueue { flags, .. }
            | Self::MqueueFile { flags, .. } => flags,
        }
    }

    pub fn set_flags(&self, value: u32) {
        let flags = self.flag_cell();
        let mask = O_APPEND | O_NONBLOCK | O_ASYNC;
        let previous = flags.replace((flags.get() & !mask) | (value & mask));
        if previous & O_NONBLOCK == 0
            && value & O_NONBLOCK != 0
            && let Self::SocketPair { state, .. } = self
        {
            state.wake_stream_waiters();
        }
    }

    /// Whether the description carries only path identity: it answers status queries and
    /// anchors relative operations but permits no I/O, positioning, or directory reads.
    pub fn path_only(&self) -> bool {
        self.flags() & O_PATH != 0
    }

    pub fn inode_identity(&self) -> Option<flock::Inode> {
        match self {
            Self::Regular { file, .. } => file.inode_identity(),
            Self::Directory { session, .. } => Some(session.inode_identity()),
            _ => None,
        }
    }

    pub fn position(self: &Rc<Self>) -> Option<FilePosition<'a>> {
        let (Self::Regular { busy, .. }
        | Self::Directory { busy, .. }
        | Self::VirtualDirectory { busy, .. }) = self.as_ref()
        else {
            return None;
        };
        if busy.replace(true) {
            return None;
        }
        Some(FilePosition {
            description: Rc::clone(self),
        })
    }
}

impl FilePosition<'_> {
    pub fn get(&self) -> usize {
        let (OpenFileDescription::Regular { offset, .. }
        | OpenFileDescription::Directory { offset, .. }
        | OpenFileDescription::VirtualDirectory { offset, .. }) = self.description.as_ref()
        else {
            unreachable!()
        };
        offset.get()
    }

    pub fn set(&self, position: usize) {
        let (OpenFileDescription::Regular { offset, .. }
        | OpenFileDescription::Directory { offset, .. }
        | OpenFileDescription::VirtualDirectory { offset, .. }) = self.description.as_ref()
        else {
            unreachable!()
        };
        offset.set(position);
        if position == 0
            && let OpenFileDescription::Directory { entries, .. }
            | OpenFileDescription::VirtualDirectory { entries, .. } = self.description.as_ref()
        {
            *entries.borrow_mut() = None;
        }
    }
}

impl Drop for FilePosition<'_> {
    fn drop(&mut self) {
        let (OpenFileDescription::Regular { busy, .. }
        | OpenFileDescription::Directory { busy, .. }
        | OpenFileDescription::VirtualDirectory { busy, .. }) = self.description.as_ref()
        else {
            unreachable!()
        };
        busy.set(false);
    }
}

impl FileTable<'_> {
    pub fn fork(&self) -> Self {
        Self {
            entries: self
                .entries
                .iter()
                .map(|(&fd, entry)| (fd, entry.duplicate(entry.close_on_exec)))
                .collect(),
            maximum: self.maximum,
            proc_fds: Rc::new(RefCell::new(self.proc_fds.borrow().clone())),
        }
    }

    /// Applies the `RLIMIT_NOFILE` soft limit to future descriptor allocations.
    pub fn set_maximum(&mut self, maximum: usize) {
        self.maximum = maximum;
    }
}

impl FileTable<'_> {
    pub fn close_on_exec(&mut self, release: impl Fn(flock::Inode)) {
        self.entries.retain(|_, descriptor| {
            if descriptor.close_on_exec {
                if let Some(inode) = descriptor.description.inode_identity() {
                    release(inode);
                }
                false
            } else {
                true
            }
        });
        self.proc_fds
            .borrow_mut()
            .retain(|fd, _| self.entries.contains_key(fd));
    }
}
