// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Read-only virtual files mounted at `/proc` and `/sys`.

use super::{mount::Format, network as net};
use crate::{
    Services,
    elf::Machine,
    memory::Origin,
    process::{Process, namespace::PID_MAX},
    syscall::abi::{EIO, ENOENT, Errno},
};
use alloc::{string::String, vec::Vec};
use core::fmt::Write;
use runtime::memory::PermissionsExt;

/// Clock ticks per second reported by `/proc/<pid>/stat`.
const USER_HZ: u64 = 100;
const NANOS_PER_TICK: u64 = 1_000_000_000 / USER_HZ;

#[derive(Clone, Copy)]
pub(crate) enum File {
    ProcStatus(usize),
    ProcSelfMaps,
    ProcSelfSmaps,
    ProcCpuinfo,
    ProcDiskstats,
    ProcSysvMessages,
    ProcSysvSharedMemory,
    ProcSysvSemaphores,
    ProcMeminfo,
    ProcUptime,
    ProcVersion,
    MountTable(usize, Format),
    ProcPidMax,
    ProcPipeMaxSize,
    ProcNrOpen,
    ProcShmMax,
    ProcShmMni,
    ProcShmAll,
    ProcCmdline(usize),
    ProcStat(usize),
    TaskStat(usize, usize),
    ProcComm(usize, usize),
    TaskComm(usize, usize),
    CpuOnline,
    OsRelease,
    LoopStat {
        minor: u32,
        inode: u64,
    },
    LoopAttribute {
        minor: u32,
        inode: u64,
        attr: crate::file::loop_device::Attribute,
    },
    Net(net::File),
}

impl File {
    pub fn inode(self, pid: usize) -> u64 {
        match self {
            Self::ProcStatus(tid) => process_inode(tid, 3),
            Self::ProcCmdline(pid) => process_inode(pid, 1),
            Self::ProcVersion => 0x7072_0003,
            Self::MountTable(pid, Format::Mounts) => process_inode(pid, 9),
            Self::MountTable(pid, Format::MountInfo) => process_inode(pid, 10),
            Self::ProcMeminfo => 0x7072_0005,
            Self::ProcUptime => 0x7072_0006,
            Self::ProcPidMax => 0x7072_0007,
            Self::ProcPipeMaxSize => 0x7072_000b,
            Self::ProcNrOpen => 0x7072_000c,
            Self::ProcShmMax => 0x7072_000d,
            Self::ProcShmMni => 0x7072_000e,
            Self::ProcShmAll => 0x7072_000f,
            Self::ProcCpuinfo => 0x7072_0008,
            Self::ProcDiskstats => 0x7072_0011,
            Self::ProcSysvMessages => 0x7072_0009,
            Self::ProcSysvSharedMemory => 0x7072_0010,
            Self::ProcSysvSemaphores => 0x7072_000a,
            Self::ProcSelfMaps => process_inode(pid, 4),
            Self::ProcSelfSmaps => process_inode(pid, 5),
            Self::ProcStat(pid) => process_inode(pid, 2),
            Self::TaskStat(_, tid) => process_inode(tid, 8),
            Self::ProcComm(_, tid) => process_inode(tid, 11),
            Self::TaskComm(_, tid) => process_inode(tid, 12),
            Self::CpuOnline => 0x7379_0001,
            Self::OsRelease => 0x7379_0002,
            Self::LoopStat { inode, .. } | Self::LoopAttribute { inode, .. } => inode,
            Self::Net(file) => file.inode(),
        }
    }

    pub fn content(self, process: &Process<'_>, services: &Services<'_>) -> Result<Vec<u8>, Errno> {
        Ok(match self {
            Self::ProcStatus(tid) => status(process, tid)?,
            Self::ProcSelfMaps => maps(process, false)?,
            Self::ProcSelfSmaps => maps(process, true)?,
            Self::ProcCpuinfo => cpuinfo(process.machine, services)?,
            Self::ProcDiskstats => process.loops.diskstats(),
            Self::ProcSysvMessages => process.namespace.sysv_messages.borrow().proc_snapshot(),
            Self::ProcSysvSharedMemory => process.shm.borrow().proc_snapshot(),
            Self::ProcSysvSemaphores => process.namespace.sysv_semaphores.borrow().proc_snapshot(),
            Self::ProcMeminfo => meminfo(services)?,
            Self::ProcUptime => uptime()?,
            Self::ProcVersion => {
                alloc::format!("Linux version {} (arona) #1 SMP\n", crate::KERNEL_RELEASE)
                    .into_bytes()
            }
            Self::MountTable(..) => unreachable!(),
            Self::ProcPidMax => alloc::format!("{PID_MAX}\n").into_bytes(),
            Self::ProcNrOpen => alloc::format!("{}\n", crate::limits::NR_OPEN).into_bytes(),
            Self::ProcShmMax => alloc::format!("{}\n", crate::shm::MAX_SIZE).into_bytes(),
            Self::ProcShmMni => alloc::format!("{}\n", crate::shm::MAX_SEGMENTS).into_bytes(),
            Self::ProcShmAll => alloc::format!("{}\n", crate::shm::MAX_PAGES).into_bytes(),
            Self::ProcPipeMaxSize => {
                alloc::format!("{}\n", crate::file::pipe::PIPE_MAX_SIZE).into_bytes()
            }
            Self::ProcCmdline(pid) => cmdline(process, pid)?,
            Self::ProcStat(pid) => stat(process, pid, None)?,
            Self::TaskStat(pid, tid) => stat(process, pid, Some(tid))?,
            Self::ProcComm(pid, tid) | Self::TaskComm(pid, tid) => {
                let name = process.namespace.thread_name(pid, tid).ok_or(ENOENT)?;
                let mut bytes = command_name(&name).to_vec();
                bytes.push(b'\n');
                bytes
            }
            Self::CpuOnline => b"0\n".to_vec(),
            Self::OsRelease => alloc::format!("{}\n", crate::KERNEL_RELEASE).into_bytes(),
            Self::LoopStat { minor, .. } => {
                let stats = process.loops.statistics(minor)?;
                crate::file::loop_device::statistics_content(&stats)
            }
            Self::LoopAttribute { minor, attr, .. } => process.loops.attribute(minor, attr)?,
            Self::Net(file) => return net::content(file, services),
        })
    }
}

pub(crate) fn process_inode(pid: usize, entry: u64) -> u64 {
    0x1000_0000_0000 | (pid as u64) << 8 | entry
}

pub(crate) fn resolve(process: &Process<'_>, path: &[u8]) -> Option<File> {
    Some(match path {
        b"/proc/self/status" => File::ProcStatus(process.pid),
        b"/proc/self/cmdline" => File::ProcCmdline(process.pid),
        b"/proc/self/maps" => File::ProcSelfMaps,
        b"/proc/self/smaps" => File::ProcSelfSmaps,
        b"/proc/cpuinfo" => File::ProcCpuinfo,
        b"/proc/diskstats" => File::ProcDiskstats,
        b"/proc/meminfo" => File::ProcMeminfo,
        b"/proc/uptime" => File::ProcUptime,
        b"/proc/version" => File::ProcVersion,
        b"/proc/sys/kernel/pid_max" => File::ProcPidMax,
        b"/proc/sys/kernel/shmmax" => File::ProcShmMax,
        b"/proc/sys/kernel/shmmni" => File::ProcShmMni,
        b"/proc/sys/kernel/shmall" => File::ProcShmAll,
        b"/proc/sys/fs/pipe-max-size" => File::ProcPipeMaxSize,
        b"/proc/sys/fs/nr_open" => File::ProcNrOpen,
        b"/proc/sysvipc/msg" => File::ProcSysvMessages,
        b"/proc/sysvipc/shm" => File::ProcSysvSharedMemory,
        b"/proc/sysvipc/sem" => File::ProcSysvSemaphores,
        b"/sys/devices/system/cpu/online" => File::CpuOnline,
        b"/sys/kernel/osrelease" => File::OsRelease,
        b"/proc/net/dev" => File::Net(net::File::Dev),
        b"/proc/net/route" => File::Net(net::File::Route),
        b"/proc/net/tcp" => File::Net(net::File::Tcp),
        b"/proc/net/tcp6" => File::Net(net::File::Tcp6),
        b"/proc/net/udp" => File::Net(net::File::Udp),
        b"/proc/net/udp6" => File::Net(net::File::Udp6),
        b"/proc/net/unix" => File::Net(net::File::Unix),
        _ => {
            if let Some(minor) = path
                .strip_suffix(b"/stat")
                .and_then(crate::file::loop_device::sysfs_device)
            {
                let inode = process.loops.sysfs_inode(minor)? + 1;
                File::LoopStat { minor, inode }
            } else if let Some((minor, attr, configured_only)) =
                crate::file::loop_device::sysfs_attribute(path)
            {
                if configured_only {
                    process.loops.attributes_inode(minor)?;
                }
                let inode = process.loops.sysfs_inode(minor)? + attr as u64;
                File::LoopAttribute { minor, inode, attr }
            } else {
                return resolve_pid(process, path);
            }
        }
    })
}

fn resolve_pid(process: &Process<'_>, path: &[u8]) -> Option<File> {
    if let Some(directory) = path.strip_suffix(b"/stat")
        && let Some(TaskDirectory::Thread(pid, tid)) = task_directory(process, directory)
    {
        return Some(File::TaskStat(pid, tid));
    }
    if let Some(directory) = path.strip_suffix(b"/comm")
        && let Some(TaskDirectory::Thread(pid, tid)) = task_directory(process, directory)
    {
        return Some(File::TaskComm(pid, tid));
    }
    if let Some(directory) = path.strip_suffix(b"/status")
        && let Some(TaskDirectory::Thread(pid, tid)) = task_directory(process, directory)
        && pid == process.pid
    {
        return Some(File::ProcStatus(tid));
    }
    let (owner, name) = split_path(path.strip_prefix(b"/proc/")?)?;
    let tid = owner_id(process, owner)?;
    let id = process.namespace.process_id(tid)?;
    match name {
        b"mounts" => Some(File::MountTable(id, Format::Mounts)),
        b"mountinfo" => Some(File::MountTable(id, Format::MountInfo)),
        b"cmdline" => Some(File::ProcCmdline(id)),
        b"stat" if tid != id => Some(File::TaskStat(id, tid)),
        b"stat" => Some(File::ProcStat(id)),
        b"comm" => Some(File::ProcComm(id, tid)),
        b"status" if id == process.pid => Some(File::ProcStatus(tid)),
        b"maps" if id == process.pid => Some(File::ProcSelfMaps),
        b"smaps" if id == process.pid => Some(File::ProcSelfSmaps),
        _ => None,
    }
}

pub(crate) enum TaskDirectory {
    Tasks(usize),
    Thread(usize, usize),
}

impl TaskDirectory {
    pub fn inode(&self) -> u64 {
        match *self {
            Self::Tasks(pid) => process_inode(pid, 6),
            Self::Thread(_, tid) => process_inode(tid, 7),
        }
    }

    pub fn entries(&self, process: &Process<'_>) -> Result<Vec<Vec<u8>>, Errno> {
        match *self {
            Self::Tasks(pid) => Ok(process
                .namespace
                .processes
                .borrow()
                .get(&pid)
                .ok_or(ENOENT)?
                .tasks
                .keys()
                .map(|tid| alloc::format!("{tid}").into_bytes())
                .collect()),
            Self::Thread(pid, _) => {
                let mut entries = alloc::vec![b"stat".to_vec(), b"comm".to_vec()];
                if pid == process.pid {
                    entries.push(b"status".to_vec());
                }
                Ok(entries)
            }
        }
    }
}

fn owner_id(process: &Process<'_>, name: &[u8]) -> Option<usize> {
    if name == b"self" {
        Some(process.pid)
    } else {
        super::local::pid(name)
    }
}

pub(crate) fn task_directory(process: &Process<'_>, path: &[u8]) -> Option<TaskDirectory> {
    let (owner, suffix) = split_path(path.strip_prefix(b"/proc/")?)?;
    if suffix != b"task" && !suffix.starts_with(b"task/") {
        return None;
    }
    let pid = process.namespace.process_id(owner_id(process, owner)?)?;
    if suffix == b"task" {
        return Some(TaskDirectory::Tasks(pid));
    }
    let tid = super::local::pid(suffix.strip_prefix(b"task/")?)?;
    let records = process.namespace.processes.borrow();
    records
        .get(&pid)?
        .tasks
        .contains_key(&tid)
        .then_some(TaskDirectory::Thread(pid, tid))
}

fn split_path(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let index = bytes.iter().position(|byte| *byte == b'/')?;
    Some((&bytes[..index], &bytes[index + 1..]))
}

/// Resolve the read-only link target for `readlinkat` paths under `/proc`.
pub(crate) fn fd_path(path: &[u8]) -> Option<(&[u8], Option<usize>)> {
    let (owner, suffix) = split_path(path.strip_prefix(b"/proc/")?)?;
    if suffix == b"fd" {
        Some((owner, None))
    } else {
        Some((
            owner,
            Some(super::local::pid(suffix.strip_prefix(b"fd/")?)?),
        ))
    }
}

pub(crate) fn fdinfo_path(path: &[u8]) -> Option<(&[u8], Option<usize>)> {
    let (owner, suffix) = split_path(path.strip_prefix(b"/proc/")?)?;
    if suffix == b"fdinfo" {
        Some((owner, None))
    } else {
        Some((
            owner,
            Some(super::local::pid(suffix.strip_prefix(b"fdinfo/")?)?),
        ))
    }
}

pub(crate) fn fdinfo(
    process: &Process<'_>,
    owner: &[u8],
    fd: usize,
) -> Result<crate::file::ProcFd, Errno> {
    fd_table(process, owner)?
        .borrow()
        .get(&fd)
        .filter(|entry| entry.info.is_some())
        .cloned()
        .ok_or(ENOENT)
}

pub(crate) fn fd_table(
    process: &Process<'_>,
    owner: &[u8],
) -> Result<alloc::rc::Rc<crate::file::ProcFds>, Errno> {
    let id = if matches!(owner, b"self" | b"thread-self") {
        process.pid
    } else {
        process
            .namespace
            .process_id(super::local::pid(owner).ok_or(ENOENT)?)
            .ok_or(ENOENT)?
    };
    if id == process.pid {
        return Ok(alloc::rc::Rc::clone(&process.files.proc_fds));
    }
    let processes = process.namespace.processes.borrow();
    let record = processes.get(&id).ok_or(ENOENT)?;
    // A foreign file table requires privileged inspection.
    if process.credentials.euid != 0 {
        return Err(crate::syscall::abi::EACCES);
    }
    record.proc_fds.upgrade().ok_or(ENOENT)
}

pub(crate) fn descriptor(process: &Process<'_>, path: &[u8]) -> Result<crate::file::ProcFd, Errno> {
    let (owner, fd) = fd_path(path).ok_or(ENOENT)?;
    let table = fd_table(process, owner)?;
    table
        .borrow()
        .get(&fd.ok_or(ENOENT)?)
        .cloned()
        .ok_or(ENOENT)
}

pub(crate) fn link(process: &Process<'_>, path: &[u8]) -> Option<Vec<u8>> {
    if fd_path(path).is_some() {
        let entry = descriptor(process, path).ok()?;
        return Some(if entry.name.is_empty() {
            b"(deleted)".to_vec()
        } else {
            entry.name.as_ref().clone()
        });
    }
    let id = match path {
        b"/proc/self/exe" | b"/proc/thread-self/exe" => process.pid,
        _ => {
            let (id, name) = split_path(path.strip_prefix(b"/proc/")?)?;
            if name != b"exe" {
                return None;
            }
            if id == b"self" {
                process.pid
            } else {
                process.namespace.process_id(super::local::pid(id)?)?
            }
        }
    };
    let records = process.namespace.processes.borrow();
    let record = records.get(&id)?;
    (!record.program.is_empty()).then(|| record.program.clone())
}

fn status(process: &Process<'_>, tid: usize) -> Result<Vec<u8>, Errno> {
    let thread = process
        .threads
        .iter()
        .find(|thread| thread.tid == tid)
        .ok_or(ENOENT)?;
    let name = process
        .namespace
        .thread_name(process.pid, tid)
        .ok_or(ENOENT)?;
    let mut bytes = b"Name:\t".to_vec();
    for &byte in command_name(&name) {
        match byte {
            b'\n' => bytes.extend_from_slice(b"\\n"),
            b'\\' => bytes.extend_from_slice(b"\\\\"),
            _ => bytes.push(byte),
        }
    }
    let ids = &process.credentials;
    let status = alloc::format!(
        "\nState:\tR (running)\nTgid:\t{pid}\nPid:\t{tid}\nPPid:\t{}\nUid:\t{}\t{}\t{}\t{}\nGid:\t{}\t{}\t{}\t{}\nSigQ:\t{}/{}\nVmLck:\t{} kB\nThreads:\t{}\nNoNewPrivs:\t{}\n",
        process.namespace.parent(process.pid),
        ids.uid,
        ids.euid,
        ids.suid,
        ids.euid,
        ids.gid,
        ids.egid,
        ids.sgid,
        ids.egid,
        process
            .namespace
            .signal_charges
            .count(process.credentials.uid),
        process.limits.pending_signals(),
        process.address_space.locked_bytes() / 1024,
        process.threads.len(),
        u8::from(thread.no_new_privs),
        pid = process.pid,
    );
    bytes.extend_from_slice(status.as_bytes());
    Ok(bytes)
}

fn command_name(name: &[u8]) -> &[u8] {
    let end = name
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(name.len());
    &name[..end]
}

fn cmdline(process: &Process<'_>, pid: usize) -> Result<Vec<u8>, Errno> {
    let records = process.namespace.processes.borrow();
    let record = records.get(&pid).ok_or(ENOENT)?;
    let mut data = Vec::new();
    if record.argv.is_empty() {
        data.extend_from_slice(&record.program);
        data.push(0);
        return Ok(data);
    }
    for argument in &record.argv {
        data.extend_from_slice(argument);
        data.push(0);
    }
    Ok(data)
}

fn stat(process: &Process<'_>, pid: usize, tid: Option<usize>) -> Result<Vec<u8>, Errno> {
    let records = process.namespace.processes.borrow();
    let record = records.get(&pid).ok_or(ENOENT)?;
    let id = tid.unwrap_or(pid);
    let task = record.tasks.get(&id).ok_or(ENOENT)?;
    let cpu_ns = if tid.is_some() {
        task.cpu_ns()
    } else {
        record.cpu_ns()
    };
    let ticks = |nanoseconds: u64| nanoseconds / NANOS_PER_TICK;
    let mut tail = Vec::with_capacity(49);
    tail.extend_from_slice(&[
        record.parent as u64,
        record.group as u64,
        record.session as u64,
    ]);
    // tty_nr, tpgid, flags, minflt, cminflt, majflt, cmajflt
    tail.extend_from_slice(&[0; 7]);
    tail.push(ticks(cpu_ns));
    tail.push(0);
    tail.push(ticks(record.children.cpu_ns));
    tail.push(0);
    tail.extend_from_slice(&[20, 0, record.tasks.len() as u64, 0]);
    tail.extend_from_slice(&[
        ticks(task.start_ns),
        record.vsize,
        record.rss / crate::elf::PAGE_SIZE as u64,
        u64::MAX,
    ]);
    tail.extend_from_slice(&[0; 12]);
    tail.push(17);
    tail.extend_from_slice(&[0; 13]);
    tail.push(record.status.map_or(0, |status| status.encode() as u64));
    let mut numbers = String::new();
    for value in tail {
        numbers.push(' ');
        let _ = write!(numbers, "{value}");
    }
    let mut text = alloc::format!("{id} (").into_bytes();
    text.extend_from_slice(command_name(&task.name));
    text.extend_from_slice(b") ");
    text.push(task.state);
    text.extend_from_slice(numbers.as_bytes());
    text.push(b'\n');
    Ok(text)
}

fn cpuinfo(machine: Machine, services: &Services<'_>) -> Result<Vec<u8>, Errno> {
    let id = services
        .system
        .as_ref()
        .ok_or(EIO)?
        .boot_cpu_id()
        .map_err(|_| EIO)?;
    Ok(match machine {
        // REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/arch/riscv/kernel/cpu.c?h=v6.12
        Machine::Riscv64 => alloc::format!("processor\t: 0\nhart\t\t: {id}\n\n"),
        // REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/arch/loongarch/kernel/proc.c?h=v6.12
        Machine::LoongArch64 => alloc::format!("processor\t\t: 0\nglobal_id\t\t: {id}\n\n"),
    }
    .into_bytes())
}

fn meminfo(services: &Services<'_>) -> Result<Vec<u8>, Errno> {
    let (total, free) = services
        .system
        .as_ref()
        .ok_or(EIO)?
        .memory_stats()
        .map_err(|_| EIO)?;
    let kilobytes = |bytes: u64| bytes / 1024;
    let mut data = String::new();
    for (name, value) in [
        ("MemTotal", kilobytes(total)),
        ("MemFree", kilobytes(free)),
        // There is no page cache or reclaimable slab backing user data yet.
        ("MemAvailable", kilobytes(free)),
        ("Buffers", 0),
        ("Cached", 0),
        ("SwapCached", 0),
        ("Active", kilobytes(total.saturating_sub(free))),
        ("Inactive", 0),
        ("SwapTotal", 0),
        ("SwapFree", 0),
        ("Shmem", 0),
    ] {
        let _ = writeln!(data, "{name}: {value:>8} kB");
    }
    Ok(data.into_bytes())
}

fn uptime() -> Result<Vec<u8>, Errno> {
    let now = runtime::thread::now_ns().map_err(|_| EIO)?;
    let seconds = now / 1_000_000_000;
    let hundredths = (now % 1_000_000_000) / 10_000_000;
    // The kernel does not account idle CPU time, so the second field stays 0.
    Ok(alloc::format!("{seconds}.{hundredths:02} 0.00\n").into_bytes())
}

fn maps(process: &Process<'_>, smaps: bool) -> Result<Vec<u8>, Errno> {
    let regions = process.address_space.regions().map_err(|_| EIO)?;
    let mut data = Vec::new();
    for region in regions {
        let label: Option<&[u8]> = match region.origin.as_deref() {
            Some(Origin::File(path)) => Some(path),
            Some(Origin::Stack) => Some(b"[stack]"),
            Some(Origin::Heap) => Some(b"[heap]"),
            Some(Origin::Vdso) => Some(b"[vdso]"),
            Some(Origin::Vvar) => Some(b"[vvar]"),
            None => None,
        };
        let r = if region.readable { 'r' } else { '-' };
        let w = if region.permissions.writable() {
            'w'
        } else {
            '-'
        };
        let x = if region.permissions.executable() {
            'x'
        } else {
            '-'
        };
        let sharing = if region.shared { 's' } else { 'p' };
        data.extend_from_slice(
            alloc::format!(
                "{:08x}-{:08x} {r}{w}{x}{sharing} {:08x} 00:00 0",
                region.start,
                region.end,
                region.file_offset,
            )
            .as_bytes(),
        );
        if let Some(label) = label {
            data.push(b' ');
            data.extend_from_slice(label);
        }
        data.push(b'\n');
        if smaps {
            let size = (region.end - region.start) / 1024;
            let resident = region.resident / 1024;
            let page_size = if region.huge {
                runtime::memory::HUGE_PAGE_SIZE / 1024
            } else {
                4
            };
            for (name, value) in [
                ("Size", size),
                ("KernelPageSize", page_size),
                ("MMUPageSize", page_size),
                ("Rss", resident),
                ("Pss", resident),
                ("Shared_Clean", 0),
                ("Shared_Dirty", 0),
                ("Private_Clean", 0),
                ("Private_Dirty", resident),
                ("Referenced", resident),
                ("Anonymous", 0),
                ("Swap", 0),
                ("Locked", if region.locked { resident } else { 0 }),
            ] {
                data.extend_from_slice(alloc::format!("{name}: {value:>16} kB\n").as_bytes());
            }
        }
    }
    Ok(data)
}
