// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux epoll creation, interest control, and readiness waiting.

use super::{Pending, fd, outcome, poll};
use crate::{
    file::{
        Descriptor, OpenFileDescription, Virtual,
        epoll::{DeliveryUpdate, EPOLLEXCLUSIVE, Epoll, MAX_NEST_DEPTH, Snapshot},
        socket,
    },
    process::Process,
    syscall::{
        Outcome,
        abi::{EBADF, EFAULT, EINTR, EINVAL, EMFILE, EPERM, Errno, SyscallResult},
        wait::{self, Deadline},
    },
};
use alloc::{
    collections::BTreeSet,
    rc::{Rc, Weak},
    vec::Vec,
};
use runtime::ipc::WaitItem;

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/linux/eventpoll.h?h=v6.12
const EPOLL_CLOEXEC: u32 = 0x80000;
const EPOLL_CTL_ADD: u32 = 1;
const EPOLL_CTL_DEL: u32 = 2;
const EPOLL_CTL_MOD: u32 = 3;
// On 64-bit RISC-V and LoongArch, `struct epoll_event` is 16 bytes (4-byte events + 4-byte pad + 8-byte data).
const EVENT_SIZE: usize = 16;
const POLL_PERIOD: u64 = 50_000_000;

const EPOLLIN: u32 = 0x1;
const EPOLLPRI: u32 = 0x2;
const EPOLLOUT: u32 = 0x4;
const EPOLLERR: u32 = 0x8;
const EPOLLHUP: u32 = 0x10;
const EPOLLRDNORM: u32 = 0x40;
const EPOLLRDBAND: u32 = 0x80;
const EPOLLWRNORM: u32 = 0x100;
const EPOLLWRBAND: u32 = 0x200;
const EPOLLRDHUP: u32 = 0x2000;

const EPOLLONESHOT: u32 = 1 << 30;
const EPOLLET: u32 = 1 << 31;

const ALWAYS_REPORTED: u32 = EPOLLERR | EPOLLHUP;
const EVENT_BITS: u32 = 0x0000_ffff;
const EPOLLEXCLUSIVE_ALLOWED: u32 =
    EPOLLIN | EPOLLOUT | EPOLLRDHUP | EPOLLPRI | EPOLLERR | EPOLLHUP | EPOLLET | EPOLLEXCLUSIVE;
const READ_BITS: u32 = EPOLLIN | EPOLLPRI | EPOLLRDNORM | EPOLLRDBAND | EPOLLRDHUP;
const WRITE_BITS: u32 = EPOLLOUT | EPOLLWRNORM | EPOLLWRBAND;

pub(super) struct Watched<'a> {
    owner: Weak<Epoll<'a>>,
    owner_ptr: usize,
    id: u64,
    description: Rc<OpenFileDescription<'a>>,
    watch: Option<socket::Watch>,
}

impl Drop for Watched<'_> {
    fn drop(&mut self) {
        if let Some(watch) = self.watch.take()
            && let Some(owner) = self.owner.upgrade()
        {
            owner.return_watch(self.id, watch);
        }
    }
}

impl Watched<'_> {
    pub fn waits<'b>(&'b self, items: &mut Vec<WaitItem<'b>>) {
        if let Some(watch) = &self.watch {
            watch.waits(items);
        }
        match self.description.as_ref() {
            OpenFileDescription::Timerfd { state, .. } => {
                items.push(WaitItem::new(&state.event, 1));
            }
            OpenFileDescription::Pidfd { target, .. } => items.extend(target.wait()),
            _ => {}
        }
    }
}

pub(in crate::syscall) struct Wait<'a> {
    description: Rc<OpenFileDescription<'a>>,
    address: usize,
    maxevents: usize,
    infinite: bool,
    deadline: Deadline,
    revisions: Vec<(Rc<Epoll<'a>>, u64)>,
    watched: Vec<Watched<'a>>,
}

struct ReadyCandidate {
    slot: usize,
    output_events: u32,
    data: u64,
    update: DeliveryUpdate,
}

// REFERENCE: https://man7.org/linux/man-pages/man2/epoll_create.2.html
pub(super) fn create(process: &mut Process<'_>, flags: usize) -> SyscallResult {
    let flags = flags as u32;
    if flags & !EPOLL_CLOEXEC != 0 {
        return Err(EINVAL);
    }
    process
        .files
        .insert(Descriptor::epoll(flags & EPOLL_CLOEXEC != 0), 0)
        .ok_or(EMFILE)
}

// REFERENCE: https://man7.org/linux/man-pages/man2/epoll_ctl.2.html
pub(super) fn control(
    process: &Process<'_>,
    epfd: usize,
    operation: usize,
    target: usize,
    event: usize,
) -> SyscallResult {
    let ep_desc = Rc::clone(&process.files.get(fd(epfd)?).ok_or(EBADF)?.description);
    let OpenFileDescription::Epoll { state, .. } = ep_desc.as_ref() else {
        return Err(EINVAL);
    };
    let target_fd = fd(target)?;
    let target_desc = Rc::clone(&process.files.get(target_fd).ok_or(EBADF)?.description);
    if Rc::ptr_eq(&ep_desc, &target_desc) {
        return Err(EINVAL);
    }
    if !supports_epoll(&target_desc) {
        return Err(EPERM);
    }
    match operation as u32 {
        EPOLL_CTL_DEL => state.remove(target_fd, &target_desc),
        EPOLL_CTL_ADD => {
            let (events, data) = read_event(process, event)?;
            if events & EPOLLEXCLUSIVE != 0
                && (matches!(target_desc.as_ref(), OpenFileDescription::Epoll { .. })
                    || events & !EPOLLEXCLUSIVE_ALLOWED != 0)
            {
                return Err(EINVAL);
            }
            state.add(target_fd, &target_desc, events, data)
        }
        EPOLL_CTL_MOD => {
            let (events, data) = read_event(process, event)?;
            state.modify(target_fd, &target_desc, events, data)
        }
        _ => Err(EINVAL),
    }
    .map(|()| 0)
}

pub(super) fn wait<'a>(process: &Process<'a>, args: [usize; 6], timespec: bool) -> Outcome<'a> {
    outcome((|| {
        let description = Rc::clone(&process.files.get(fd(args[0])?).ok_or(EBADF)?.description);
        if !matches!(description.as_ref(), OpenFileDescription::Epoll { .. }) {
            return Err(EINVAL);
        }
        let maxevents = args[2] as i32;
        if maxevents <= 0 || (maxevents as usize) > i32::MAX as usize / EVENT_SIZE {
            return Err(EINVAL);
        }
        let duration = if timespec {
            wait::duration(process, args[3])?
        } else {
            let timeout = args[3] as i32;
            if timeout < 0 {
                None
            } else {
                Some((timeout as u64).saturating_mul(1_000_000))
            }
        };
        // HACK: An infinite wait polls every 50 ms because pipes and eventfd do
        // not yet produce a wakeup source for this wait.
        let infinite = duration.is_none();
        let deadline = if infinite {
            Deadline::new(process.supervisor, Some(POLL_PERIOD))?
        } else {
            Deadline::shared(duration)?
        };
        Ok(Pending::Epoll(Wait {
            description,
            address: args[1],
            maxevents: maxevents as usize,
            infinite,
            deadline,
            revisions: Vec::new(),
            watched: Vec::new(),
        }))
    })())
}

fn read_event(process: &Process<'_>, address: usize) -> Result<(u32, u64), Errno> {
    let mut bytes = [0; EVENT_SIZE];
    process
        .address_space
        .read(address, &mut bytes)
        .map_err(|_| EFAULT)?;
    Ok((
        u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
        u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
    ))
}

fn supports_epoll(description: &OpenFileDescription<'_>) -> bool {
    if description.path_only() {
        return false;
    }
    matches!(
        description,
        OpenFileDescription::Socket { .. }
            | OpenFileDescription::SocketPair { .. }
            | OpenFileDescription::Pipe { .. }
            | OpenFileDescription::Terminal { .. }
            | OpenFileDescription::Signalfd { .. }
            | OpenFileDescription::Timerfd { .. }
            | OpenFileDescription::Pidfd { .. }
            | OpenFileDescription::Eventfd { .. }
            | OpenFileDescription::Inotify { .. }
            | OpenFileDescription::Epoll { .. }
            | OpenFileDescription::MessageQueue { .. }
            | OpenFileDescription::Rtc { .. }
            | OpenFileDescription::Virtual {
                kind: Virtual::Random,
                ..
            }
    )
}

pub(super) fn sync_watches<'a>(
    root: &Rc<Epoll<'a>>,
    revisions: &mut Vec<(Rc<Epoll<'a>>, u64)>,
    watched: &mut Vec<Watched<'a>>,
) {
    if !revisions.is_empty() && revisions.iter().all(|(ep, rev)| ep.revision() == *rev) {
        return;
    }
    revisions.clear();
    let mut old = core::mem::take(watched);
    let mut visited = BTreeSet::new();
    let mut stack = alloc::vec![(Rc::clone(root), 0usize)];
    while let Some((ep, depth)) = stack.pop() {
        let ep_ptr = Rc::as_ptr(&ep) as usize;
        if depth > MAX_NEST_DEPTH || !visited.insert(ep_ptr) {
            continue;
        }
        let (revision, _, entries) = ep.snapshot();
        revisions.push((Rc::clone(&ep), revision));
        for entry in entries {
            match entry.description.as_ref() {
                OpenFileDescription::Socket { .. } => {
                    let watch = take_existing(&mut old, ep_ptr, entry.id)
                        .or_else(|| ep.take_watch(entry.id))
                        .unwrap_or_default();
                    watched.push(Watched {
                        owner: Rc::downgrade(&ep),
                        owner_ptr: ep_ptr,
                        id: entry.id,
                        description: entry.description,
                        watch: Some(watch),
                    });
                }
                OpenFileDescription::Timerfd { .. } | OpenFileDescription::Pidfd { .. } => {
                    watched.push(Watched {
                        owner: Rc::downgrade(&ep),
                        owner_ptr: ep_ptr,
                        id: entry.id,
                        description: entry.description,
                        watch: None,
                    });
                }
                OpenFileDescription::Epoll { state, .. } => {
                    stack.push((Rc::clone(state), depth + 1));
                }
                _ => {}
            }
        }
    }
    drop(old);
}

fn take_existing<'a>(
    old: &mut Vec<Watched<'a>>,
    owner_ptr: usize,
    id: u64,
) -> Option<socket::Watch> {
    let pos = old
        .iter()
        .position(|item| item.owner_ptr == owner_ptr && item.id == id)?;
    old.swap_remove(pos).watch.take()
}

pub(super) fn is_ready<'a>(
    root: &Rc<Epoll<'a>>,
    process: &Process<'_>,
    index: usize,
    watched: &mut [Watched<'a>],
    unresolved: &mut bool,
) -> bool {
    is_ready_depth(root, process, index, watched, unresolved, 0)
}

fn is_ready_depth<'a>(
    ep: &Rc<Epoll<'a>>,
    process: &Process<'_>,
    index: usize,
    watched: &mut [Watched<'a>],
    unresolved: &mut bool,
    depth: usize,
) -> bool {
    if depth > MAX_NEST_DEPTH {
        return false;
    }
    let ep_ptr = Rc::as_ptr(ep) as usize;
    let (_, _, entries) = ep.snapshot();
    for entry in &entries {
        if !entry.enabled {
            continue;
        }
        let (current, read_epoch, write_epoch) =
            evaluate(ep_ptr, entry, process, index, watched, unresolved, depth);
        if is_triggered(entry, current, read_epoch, write_epoch).is_some() {
            return true;
        }
    }
    false
}

fn evaluate<'a>(
    owner_ptr: usize,
    entry: &Snapshot<'a>,
    process: &Process<'_>,
    index: usize,
    watched: &mut [Watched<'a>],
    unresolved: &mut bool,
    depth: usize,
) -> (u32, u64, u64) {
    match entry.description.as_ref() {
        OpenFileDescription::Socket { state, .. } => {
            let mut buffered = u32::from(poll::buffered_socket_events(state));
            if state.kind == net::SocketKind::Tcp && state.read_eof.get() {
                buffered |= EPOLLIN | EPOLLRDNORM | EPOLLRDHUP;
            }
            if let Some(stream) = state.fast_stream.borrow().as_ref() {
                let r = stream.pair.readiness();
                let (r_epoch, w_epoch) = stream.pair.epochs();
                let mut out = buffered;
                if r.readable {
                    out |= EPOLLIN | EPOLLRDNORM;
                }
                if r.writable {
                    out |= EPOLLOUT | EPOLLWRNORM;
                }
                if r.hangup {
                    out |= EPOLLHUP;
                }
                if stream.is_reset() {
                    out |= EPOLLERR;
                }
                if stream.pair.kind() == crate::file::socketpair::Kind::Stream
                    && stream.pair.peer_closed()
                {
                    out |= EPOLLRDHUP;
                }
                return (out, r_epoch, w_epoch);
            }
            if let Some(listener) = state.fast_listener.borrow().as_ref() {
                let out = buffered
                    | if listener.has_pending() {
                        EPOLLIN | EPOLLRDNORM
                    } else {
                        0
                    };
                return (out, listener.accept_epoch(), 0);
            }
            if let Some(inbox) = state.fast_udp.borrow().as_ref() {
                let out = buffered
                    | EPOLLOUT
                    | EPOLLWRNORM
                    | if inbox.has_pending() {
                        EPOLLIN | EPOLLRDNORM
                    } else {
                        0
                    };
                return (out, inbox.read_epoch(), 0);
            }
            let Some(watch) = watched
                .iter_mut()
                .find(|item| item.owner_ptr == owner_ptr && item.id == entry.id)
                .and_then(|item| item.watch.as_mut())
            else {
                *unresolved = true;
                return (buffered, 0, 0);
            };
            match watch.poll(state) {
                Ok(Some(ready)) => {
                    let (r, w) = watch.epochs();
                    (u32::from(poll::socket_readiness(ready)) | buffered, r, w)
                }
                Ok(None) => {
                    *unresolved = true;
                    let (r, w) = watch.epochs();
                    (buffered, r, w)
                }
                Err(_) => {
                    let (r, w) = watch.epochs();
                    (EPOLLERR | EPOLLHUP, r, w)
                }
            }
        }
        OpenFileDescription::SocketPair { state, .. } => {
            let (r, w) = state.epochs();
            (
                u32::from(poll::readiness(&entry.description, process, index)),
                r,
                w,
            )
        }
        OpenFileDescription::Pipe { end, .. } => {
            let (r, w) = end.epochs();
            (
                u32::from(poll::readiness(&entry.description, process, index)),
                r,
                w,
            )
        }
        OpenFileDescription::Terminal { terminal, .. } => {
            let (r, w) = terminal.epochs();
            (
                u32::from(poll::readiness(&entry.description, process, index)),
                r,
                w,
            )
        }
        OpenFileDescription::Eventfd {
            read_epoch,
            write_epoch,
            ..
        } => (
            u32::from(poll::readiness(&entry.description, process, index)),
            read_epoch.get(),
            write_epoch.get(),
        ),
        OpenFileDescription::Inotify { state, .. } => (
            u32::from(poll::readiness(&entry.description, process, index)),
            state.epoch.get(),
            0,
        ),
        OpenFileDescription::Pidfd { target, .. } => {
            (u32::from(target.readiness()), target.epoch(), 0)
        }
        OpenFileDescription::Timerfd { state, .. } => {
            let count = wait::now().map(|now| state.expirations(now)).unwrap_or(0);
            let current = if count > 0 || state.canceled.get() {
                EPOLLIN | EPOLLRDNORM
            } else {
                0
            };
            (current, state.epoch.get().wrapping_add(count), 0)
        }
        OpenFileDescription::Signalfd { .. } => {
            let r = process.threads[index]
                .signals
                .borrow()
                .pending
                .epoch()
                .wrapping_add(process.signals.borrow().pending.epoch());
            (
                u32::from(poll::readiness(&entry.description, process, index)),
                r,
                0,
            )
        }
        OpenFileDescription::MessageQueue { queue, .. } => {
            let (r, w) = queue.epochs();
            (
                u32::from(poll::readiness(&entry.description, process, index)),
                r,
                w,
            )
        }
        OpenFileDescription::Epoll { state, .. } => {
            let ready = if is_ready_depth(state, process, index, watched, unresolved, depth + 1) {
                EPOLLIN | EPOLLRDNORM
            } else {
                0
            };
            (ready, 0, 0)
        }
        _ => (
            u32::from(poll::readiness(&entry.description, process, index)),
            0,
            0,
        ),
    }
}

fn is_triggered(
    entry: &Snapshot<'_>,
    current: u32,
    read_epoch: u64,
    write_epoch: u64,
) -> Option<u32> {
    let matched = current & ((entry.events & EVENT_BITS) | ALWAYS_REPORTED);
    if matched == 0 {
        return None;
    }
    if entry.events & EPOLLET == 0 {
        return Some(matched);
    }
    let read_activity = matched & READ_BITS != 0 && read_epoch != entry.last_read_epoch;
    let write_activity = matched & WRITE_BITS != 0 && write_epoch != entry.last_write_epoch;
    if entry.armed || (matched & !entry.last_ready) != 0 || read_activity || write_activity {
        Some(matched)
    } else {
        None
    }
}

impl Wait<'_> {
    pub(super) fn deadline(&self) -> Option<u64> {
        self.deadline.deadline()
    }

    pub fn waits<'a>(&'a self, items: &mut Vec<WaitItem<'a>>) {
        self.deadline.waits(items);
        for item in &self.watched {
            item.waits(items);
        }
    }

    pub fn poll(&mut self, process: &Process<'_>, index: usize) -> Option<SyscallResult> {
        let OpenFileDescription::Epoll { state, .. } = self.description.as_ref() else {
            unreachable!()
        };
        sync_watches(state, &mut self.revisions, &mut self.watched);
        let ep_ptr = Rc::as_ptr(state) as usize;
        let (_, cursor, entries) = state.snapshot();
        let mut candidates = Vec::new();
        let mut unresolved = false;
        let len = entries.len();
        for step in 0..len {
            let slot = (cursor + step) % len;
            let entry = &entries[slot];
            if !entry.enabled {
                continue;
            }
            let mut entry_unresolved = false;
            let (current, read_epoch, write_epoch) = evaluate(
                ep_ptr,
                entry,
                process,
                index,
                &mut self.watched,
                &mut entry_unresolved,
                0,
            );
            unresolved |= entry_unresolved;
            if let Some(output_events) = is_triggered(entry, current, read_epoch, write_epoch) {
                if candidates.len() < self.maxevents {
                    candidates.push(ReadyCandidate {
                        slot,
                        output_events,
                        data: entry.data,
                        update: DeliveryUpdate {
                            id: entry.id,
                            disable: entry.events & EPOLLONESHOT != 0,
                            ready: current,
                            read_epoch,
                            write_epoch,
                        },
                    });
                }
            } else if entry.events & EPOLLET != 0 && !entry_unresolved {
                state.clear_edge(entry.id, current);
            }
        }
        if candidates.is_empty() {
            if self.deadline.deadline() != Some(0)
                && crate::process::signal::delivery::next(process, index).is_some()
            {
                return Some(Err(EINTR));
            }
            // A zero-time probe still resolves an outstanding readiness snapshot.
            if unresolved && (self.infinite || self.deadline.deadline() == Some(0)) {
                return None;
            }
            return match self.deadline.expired() {
                Ok(false) => None,
                Ok(true) if self.infinite => {
                    match Deadline::new(process.supervisor, Some(POLL_PERIOD)) {
                        Ok(deadline) => {
                            self.deadline = deadline;
                            None
                        }
                        Err(error) => Some(Err(error)),
                    }
                }
                Ok(true) => Some(Ok(0)),
                Err(error) => Some(Err(error)),
            };
        }
        let mut bytes = Vec::with_capacity(candidates.len() * EVENT_SIZE);
        for item in &candidates {
            bytes.extend_from_slice(&item.output_events.to_le_bytes());
            bytes.extend_from_slice(&0u32.to_le_bytes());
            bytes.extend_from_slice(&item.data.to_le_bytes());
        }
        if let Err(error) = wait::write_bytes(process, self.address, &bytes) {
            return Some(Err(error));
        }
        let updates: Vec<_> = candidates.iter().map(|item| item.update).collect();
        let next_cursor = candidates.last().unwrap().slot + 1;
        state.commit(&updates, next_cursor);
        Some(Ok(candidates.len()))
    }
}
