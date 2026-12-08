// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! File descriptor readiness waiting.

use super::Pending;
use crate::{
    file::{OpenFileDescription, socketpair::PollWake},
    process::Process,
    syscall::{
        Outcome,
        abi::{EBADF, EFAULT, EINTR, EINVAL, Errno, SyscallResult},
        process::STICKY_TIMEOUTS,
        wait::{self, Deadline},
    },
};
use alloc::{boxed::Box, rc::Rc, vec::Vec};
use runtime::ipc::WaitItem;

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/fs/select.c?h=v6.12
const INPUT: u16 = 1 | 0x40;
const OUTPUT: u16 = 4 | 0x100;
const ERROR: u16 = 8;
const HANGUP: u16 = 0x10;
const INVALID: u16 = 0x20;

pub(in crate::syscall) struct Poll<'a> {
    entries: Vec<Entry<'a>>,
    output: Output,
    deadline: Deadline,
    timeout: usize,
    stream_wake: Option<Rc<PollWake>>,
}

struct Entry<'a> {
    watch: crate::file::socket::Watch,
    epoll_revisions: Vec<(Rc<crate::file::epoll::Epoll<'a>>, u64)>,
    epoll_watches: Vec<super::epoll::Watched<'a>>,
    description: Option<Rc<OpenFileDescription<'a>>>,
    events: u16,
    revents: u16,
    negative: bool,
    index: usize,
}

enum Output {
    Poll {
        address: usize,
        bytes: Vec<u8>,
    },
    Select {
        addresses: [usize; 3],
        bytes: usize,
        requested: [Vec<u8>; 3],
    },
    SmallSelect {
        addresses: [usize; 3],
        bytes: usize,
        requested: Box<[[u8; 128]; 3]>,
    },
}

pub(super) fn start<'a>(
    process: &Process<'a>,
    index: usize,
    args: [usize; 6],
    select: bool,
) -> Outcome<'a> {
    let timeout = if select { args[4] } else { args[2] };
    let deadline = match wait::duration(process, timeout).and_then(Deadline::shared) {
        Ok(deadline) => deadline,
        Err(error) => return Outcome::Complete(Err(error)),
    };
    let sticky = process.threads[index].personality & STICKY_TIMEOUTS != 0;
    let timeout = if sticky { 0 } else { timeout };
    if select && args[0] <= 1024 {
        match small_select(process, index, args, timeout, &deadline) {
            Ok(Some(result)) => return Outcome::Complete(result),
            Err(error) => return Outcome::Complete(Err(error)),
            Ok(None) => {}
        }
    }
    let setup = if select {
        select_entries(process, args)
    } else {
        poll_entries(process, args[0], args[1])
    };
    let (mut entries, mut output) = match setup {
        Ok(setup) => setup,
        Err(error) => return Outcome::Complete(Err(error)),
    };
    let (ready, unresolved) = evaluate(&mut entries, &output, process, index);
    if ready == 0 && crate::process::signal::delivery::next(process, index).is_some() {
        return Outcome::Complete(interrupted(process, &deadline, timeout));
    }
    if !unresolved && (ready > 0 || deadline.deadline() == Some(0)) {
        return Outcome::Complete((|| {
            finish(
                &entries,
                &mut output,
                process,
                ready,
                timeout,
                remaining(&deadline, timeout)?,
            )
        })());
    }
    Outcome::Pending(super::super::Operation::File(Pending::Poll(Poll {
        stream_wake: stream_poll_wake(process, &entries),
        entries,
        output,
        deadline,
        timeout,
    })))
}

fn stream_poll_wake(process: &Process<'_>, entries: &[Entry<'_>]) -> Option<Rc<PollWake>> {
    let mut wake = None;
    for entry in entries.iter().filter(|entry| !entry.negative) {
        let Some(OpenFileDescription::SocketPair { state, .. }) = entry.description.as_deref()
        else {
            return None;
        };
        let interest = wake.get_or_insert_with(|| {
            Rc::new(PollWake {
                pid: process.pid,
                queue: Rc::clone(&process.namespace.woken),
            })
        });
        if !state.watch_stream_poll(interest) {
            return None;
        }
    }
    wake
}

fn small_select(
    process: &Process<'_>,
    index: usize,
    args: [usize; 6],
    timeout: usize,
    deadline: &Deadline,
) -> Result<Option<SyscallResult>, Errno> {
    let nfds = args[0];
    let length = nfds.div_ceil(64) * 8;
    let addresses: [usize; 3] = args[1..4].try_into().unwrap();
    let mut requested = [[0u8; 128]; 3];
    select_sets(process, addresses, &mut requested, length, false)?;
    let mut ready = [[0u8; 128]; 3];
    let mut count = 0;
    let mut unresolved = false;
    let words = length / 8;
    for word_idx in 0..words {
        let off = word_idx * 8;
        let r = u64::from_le_bytes(requested[0][off..off + 8].try_into().unwrap());
        let w = u64::from_le_bytes(requested[1][off..off + 8].try_into().unwrap());
        let e = u64::from_le_bytes(requested[2][off..off + 8].try_into().unwrap());
        let base = word_idx * 64;
        let limit = (nfds - base).min(64);
        let mask = if limit == 64 {
            u64::MAX
        } else {
            (1u64 << limit) - 1
        };
        let mut active = (r | w | e) & mask;
        let mut r_out = 0u64;
        let mut w_out = 0u64;
        let mut e_out = 0u64;
        while active != 0 {
            let bit = active.trailing_zeros() as usize;
            let bit_mask = 1u64 << bit;
            active &= active - 1;
            let fd = base + bit;
            let descriptor = process
                .files
                .get(fd)
                .filter(|fd| !fd.description.path_only())
                .ok_or(EBADF)?;
            let desc = descriptor.description.as_ref();
            if matches!(
                desc,
                OpenFileDescription::Socket { .. } | OpenFileDescription::Epoll { .. }
            ) {
                unresolved = true;
                continue;
            }
            let mut events = 0u16;
            if r & bit_mask != 0 {
                events |= INPUT | ERROR | HANGUP;
            }
            if w & bit_mask != 0 {
                events |= OUTPUT | ERROR;
            }
            if e & bit_mask != 0 {
                events |= 2;
            }
            let state = readiness(desc, process, index) & events;
            if r & bit_mask != 0 && state & (INPUT | ERROR | HANGUP) != 0 {
                r_out |= bit_mask;
                count += 1;
            }
            if w & bit_mask != 0 && state & (OUTPUT | ERROR) != 0 {
                w_out |= bit_mask;
                count += 1;
            }
            if e & bit_mask != 0 && state & 2 != 0 {
                e_out |= bit_mask;
                count += 1;
            }
        }
        ready[0][off..off + 8].copy_from_slice(&r_out.to_le_bytes());
        ready[1][off..off + 8].copy_from_slice(&w_out.to_le_bytes());
        ready[2][off..off + 8].copy_from_slice(&e_out.to_le_bytes());
    }
    if unresolved {
        return Ok(None);
    }
    if count == 0 && crate::process::signal::delivery::next(process, index).is_some() {
        return Ok(Some(interrupted(process, deadline, timeout)));
    }
    if count == 0 && deadline.deadline() != Some(0) {
        return Ok(None);
    }
    select_sets(process, addresses, &mut ready, length, true)?;
    if let Some(duration) = remaining(deadline, timeout)? {
        wait::write_duration(process, timeout, duration)?;
    }
    Ok(Some(Ok(count)))
}

fn select_sets(
    process: &Process<'_>,
    addresses: [usize; 3],
    sets: &mut [[u8; 128]; 3],
    length: usize,
    write: bool,
) -> Result<(), Errno> {
    if length == 0 {
        return Ok(());
    }
    let mut index = 0;
    while index < sets.len() {
        if addresses[index] == 0 {
            index += 1;
            continue;
        }
        let start = addresses[index];
        let mut end = index + 1;
        while end < sets.len()
            && start.checked_add((end - index) * length) == Some(addresses[end])
            && start / crate::elf::PAGE_SIZE
                == start
                    .checked_add((end - index + 1) * length - 1)
                    .ok_or(EFAULT)?
                    / crate::elf::PAGE_SIZE
        {
            end += 1;
        }
        let mut bytes = [0; 384];
        let bytes = &mut bytes[..(end - index) * length];
        if write {
            for (set, chunk) in sets[index..end].iter().zip(bytes.chunks_mut(length)) {
                chunk.copy_from_slice(&set[..length]);
            }
            process
                .address_space
                .write(start, bytes)
                .map_err(|_| EFAULT)?;
        } else {
            process
                .address_space
                .read(start, bytes)
                .map_err(|_| EFAULT)?;
            for (set, chunk) in sets[index..end].iter_mut().zip(bytes.chunks(length)) {
                set[..length].copy_from_slice(chunk);
            }
        }
        index = end;
    }
    Ok(())
}

fn poll_entries<'a>(
    process: &Process<'a>,
    address: usize,
    count: usize,
) -> Result<(Vec<Entry<'a>>, Output), Errno> {
    let count = count as u32 as usize;
    if count > process.limits.file_descriptors() {
        return Err(EINVAL);
    }
    let length = count.checked_mul(8).ok_or(EINVAL)?;
    let bytes = wait::read_bytes(process, address, length)?;
    let entries = bytes
        .as_chunks::<8>()
        .0
        .iter()
        .enumerate()
        .map(|(index, bytes)| {
            let fd = i32::from_le_bytes(bytes[..4].try_into().unwrap());
            Entry {
                watch: crate::file::socket::Watch::default(),
                epoll_revisions: Vec::new(),
                epoll_watches: Vec::new(),
                description: process
                    .files
                    .get(fd as usize)
                    .map(|fd| Rc::clone(&fd.description)),
                negative: fd < 0,
                events: u16::from_le_bytes(bytes[4..6].try_into().unwrap()),
                revents: 0,
                index,
            }
        })
        .collect();
    Ok((entries, Output::Poll { address, bytes }))
}

fn select_entries<'a>(
    process: &Process<'a>,
    args: [usize; 6],
) -> Result<(Vec<Entry<'a>>, Output), Errno> {
    let count = args[0] as i32;
    if count < 0 {
        return Err(EINVAL);
    }
    let length = (count as usize).div_ceil(64) * 8;
    let addresses: [usize; 3] = args[1..4].try_into().unwrap();
    if count <= 1024 {
        let mut requested = Box::new([[0; 128]; 3]);
        select_sets(process, addresses, &mut requested, length, false)?;
        let entries = select_watches(
            process,
            count as usize,
            core::array::from_fn(|index| &requested[index][..]),
        )?;
        return Ok((
            entries,
            Output::SmallSelect {
                addresses,
                bytes: length,
                requested,
            },
        ));
    }
    let mut requested = [Vec::new(), Vec::new(), Vec::new()];
    for (set, address) in requested.iter_mut().zip(addresses) {
        if address != 0 {
            *set = wait::read_bytes(process, address, length)?;
        }
    }
    let entries = select_watches(
        process,
        count as usize,
        core::array::from_fn(|index| &requested[index][..]),
    )?;
    Ok((
        entries,
        Output::Select {
            addresses,
            bytes: length,
            requested,
        },
    ))
}

fn select_watches<'a>(
    process: &Process<'a>,
    count: usize,
    requested: [&[u8]; 3],
) -> Result<Vec<Entry<'a>>, Errno> {
    let mut entries = Vec::new();
    for fd in 0..count {
        let mut events = 0;
        for (set, mask) in requested
            .iter()
            .zip([INPUT | ERROR | HANGUP, OUTPUT | ERROR, 2])
        {
            if set
                .get(fd / 8)
                .is_some_and(|byte| byte & (1 << (fd % 8)) != 0)
            {
                events |= mask;
            }
        }
        if events != 0 {
            if process
                .files
                .get(fd)
                .is_some_and(|descriptor| descriptor.description.path_only())
            {
                return Err(EBADF);
            }
            entries.push(Entry {
                watch: crate::file::socket::Watch::default(),
                epoll_revisions: Vec::new(),
                epoll_watches: Vec::new(),
                description: Some(Rc::clone(&process.files.get(fd).ok_or(EBADF)?.description)),
                events,
                revents: 0,
                negative: false,
                index: fd,
            });
        }
    }
    Ok(entries)
}

pub(super) fn readiness(
    description: &OpenFileDescription<'_>,
    process: &Process<'_>,
    index: usize,
) -> u16 {
    if description.path_only() {
        return INVALID;
    }
    match description {
        OpenFileDescription::Socket { .. } => unreachable!(),
        OpenFileDescription::SocketPair { state, .. } => {
            let ready = state.readiness();
            (if ready.readable { INPUT } else { 0 })
                | (if ready.writable { OUTPUT } else { 0 })
                | (if ready.hangup { HANGUP } else { 0 })
                | (if state.pending_error.get().is_some() {
                    ERROR
                } else {
                    0
                })
                | if state.read_hangup() { 0x2000 } else { 0 }
        }
        OpenFileDescription::Pipe { end, .. } => {
            let ready = end.readiness();
            ready | if ready & 1 != 0 { 0x40 } else { 0 } | if ready & 4 != 0 { 0x100 } else { 0 }
        }
        OpenFileDescription::Block { .. }
        | OpenFileDescription::Regular { .. }
        | OpenFileDescription::Directory { .. } => INPUT | OUTPUT,
        OpenFileDescription::VirtualFile { .. }
        | OpenFileDescription::VirtualDirectory { .. }
        | OpenFileDescription::MqueueFile { .. } => INPUT,
        OpenFileDescription::MessageQueue { .. } => INPUT | OUTPUT,
        OpenFileDescription::Signalfd { mask, .. } => {
            if super::signalfd::ready(process, index, mask.get()) {
                INPUT
            } else {
                0
            }
        }
        OpenFileDescription::Pidfd { target, .. } => target.readiness(),
        OpenFileDescription::Timerfd { state, .. } => {
            if state.canceled.get() || wait::now().is_ok_and(|now| state.expirations(now) != 0) {
                INPUT
            } else {
                0
            }
        }
        OpenFileDescription::Inotify { state, .. } => {
            if state.events.borrow().is_empty() {
                0
            } else {
                INPUT
            }
        }
        OpenFileDescription::Eventfd { counter, .. } => {
            (if counter.get() < u64::MAX - 1 {
                OUTPUT
            } else {
                0
            }) | if counter.get() > 0 { INPUT } else { 0 }
        }
        OpenFileDescription::Terminal { terminal, .. } => {
            (if terminal.writable() { OUTPUT } else { 0 })
                | if terminal.readable() { INPUT } else { 0 }
                | if terminal.failed() { ERROR | HANGUP } else { 0 }
        }
        OpenFileDescription::Virtual { .. } | OpenFileDescription::MountObject(_) => INPUT | OUTPUT,
        OpenFileDescription::BpfMap { .. } => ERROR,
        OpenFileDescription::Rtc { .. } => INPUT,
        OpenFileDescription::Epoll { .. } | OpenFileDescription::PerfClock { .. } => 0,
    }
}

fn interrupted(process: &Process<'_>, deadline: &Deadline, timeout: usize) -> SyscallResult {
    if let Some(duration) = remaining(deadline, timeout)? {
        wait::write_duration(process, timeout, duration)?;
    }
    Err(EINTR)
}

fn remaining(deadline: &Deadline, timeout: usize) -> Result<Option<u64>, Errno> {
    if timeout == 0 {
        Ok(None)
    } else {
        deadline.remaining()
    }
}

impl Poll<'_> {
    pub(super) fn deadline(&self) -> Option<u64> {
        self.deadline.deadline().filter(|end| *end != 0)
    }

    pub(super) fn needs_broad_poll(&self) -> bool {
        self.stream_wake.is_none()
    }

    pub fn waits<'a>(&'a self, items: &mut Vec<WaitItem<'a>>) {
        for entry in &self.entries {
            entry.watch.waits(items);
            for watch in &entry.epoll_watches {
                watch.waits(items);
            }
            match entry.description.as_deref() {
                Some(OpenFileDescription::Timerfd { state, .. }) => {
                    items.push(WaitItem::new(&state.event, 1));
                }
                Some(OpenFileDescription::Pidfd { target, .. }) => items.extend(target.wait()),
                _ => {}
            }
        }
    }

    pub fn poll(&mut self, process: &Process<'_>, index: usize) -> Option<SyscallResult> {
        let (ready, unresolved) = evaluate(&mut self.entries, &self.output, process, index);
        let remaining = if ready == 0 {
            if crate::process::signal::delivery::next(process, index).is_some() {
                return Some(interrupted(process, &self.deadline, self.timeout));
            }
            // A zero-time probe still resolves an outstanding readiness snapshot.
            if unresolved && self.deadline.deadline() == Some(0) {
                return None;
            }
            match self.deadline.expired() {
                Ok(false) => return None,
                Err(error) => return Some(Err(error)),
                Ok(true) => (self.timeout != 0).then_some(0),
            }
        } else {
            match remaining(&self.deadline, self.timeout) {
                Ok(remaining) => remaining,
                Err(error) => return Some(Err(error)),
            }
        };
        Some(finish(
            &self.entries,
            &mut self.output,
            process,
            ready,
            self.timeout,
            remaining,
        ))
    }
}

fn evaluate(
    entries: &mut [Entry<'_>],
    output: &Output,
    process: &Process<'_>,
    index: usize,
) -> (usize, bool) {
    let mut ready = 0;
    let mut unresolved = false;
    for entry in entries {
        entry.revents = if entry.negative {
            0
        } else {
            entry.description.as_ref().map_or(INVALID, |description| {
                let state = match description.as_ref() {
                    OpenFileDescription::Socket { state, .. } => {
                        let buffered = buffered_socket_events(state);
                        if let Some(stream) = state.fast_stream.borrow().as_ref() {
                            let r = stream.pair.readiness();
                            (if r.readable { INPUT } else { 0 })
                                | (if r.writable { OUTPUT } else { 0 })
                                | (if r.hangup { HANGUP } else { 0 })
                                | (if stream.is_reset() { ERROR } else { 0 })
                                | buffered
                                | if stream.pair.kind() == crate::file::socketpair::Kind::Stream
                                    && stream.pair.peer_closed()
                                {
                                    0x2000
                                } else {
                                    0
                                }
                        } else if let Some(listener) = state.fast_listener.borrow().as_ref() {
                            buffered | if listener.has_pending() { INPUT } else { 0 }
                        } else if let Some(inbox) = state.fast_udp.borrow().as_ref() {
                            buffered | OUTPUT | if inbox.has_pending() { INPUT } else { 0 }
                        } else {
                            match entry.watch.poll(state) {
                                Ok(Some(ready)) => socket_readiness(ready) | buffered,
                                Ok(None) => {
                                    unresolved = true;
                                    buffered
                                }
                                Err(_) => ERROR | HANGUP,
                            }
                        }
                    }
                    OpenFileDescription::Epoll { state, .. } => {
                        super::epoll::sync_watches(
                            state,
                            &mut entry.epoll_revisions,
                            &mut entry.epoll_watches,
                        );
                        if super::epoll::is_ready(
                            state,
                            process,
                            index,
                            &mut entry.epoll_watches,
                            &mut unresolved,
                        ) {
                            INPUT
                        } else {
                            0
                        }
                    }
                    _ => readiness(description, process, index),
                };
                state
                    & (entry.events
                        | if matches!(output, Output::Poll { .. }) {
                            ERROR | HANGUP | INVALID
                        } else {
                            0
                        })
            })
        };
        ready += usize::from(entry.revents != 0);
    }
    (ready, unresolved)
}

fn finish(
    entries: &[Entry<'_>],
    output: &mut Output,
    process: &Process<'_>,
    ready: usize,
    timeout: usize,
    remaining: Option<u64>,
) -> SyscallResult {
    let count = match output {
        Output::Poll { address, bytes } => {
            for entry in entries {
                bytes[entry.index * 8 + 6..entry.index * 8 + 8]
                    .copy_from_slice(&entry.revents.to_le_bytes());
            }
            wait::write_bytes(process, *address, bytes)?;
            ready
        }
        Output::Select {
            addresses,
            bytes,
            requested,
        } => {
            let mut count = 0;
            for ((address, mask), requested) in addresses
                .iter()
                .zip([INPUT | ERROR | HANGUP, OUTPUT | ERROR, 2])
                .zip(requested)
            {
                if *address == 0 {
                    continue;
                }
                let mut mask_bytes = alloc::vec![0; *bytes];
                for entry in entries {
                    if requested[entry.index / 8] & (1 << (entry.index % 8)) != 0
                        && entry.revents & mask != 0
                    {
                        mask_bytes[entry.index / 8] |= 1 << (entry.index % 8);
                        count += 1;
                    }
                }
                wait::write_bytes(process, *address, &mask_bytes)?;
            }
            count
        }
        Output::SmallSelect {
            addresses,
            bytes,
            requested,
        } => {
            let mut sets = [[0; 128]; 3];
            let mut count = 0;
            for ((set, requested), mask) in sets.iter_mut().zip(requested.iter()).zip([
                INPUT | ERROR | HANGUP,
                OUTPUT | ERROR,
                2,
            ]) {
                for entry in entries {
                    if requested[entry.index / 8] & (1 << (entry.index % 8)) != 0
                        && entry.revents & mask != 0
                    {
                        set[entry.index / 8] |= 1 << (entry.index % 8);
                        count += 1;
                    }
                }
            }
            select_sets(process, *addresses, &mut sets, *bytes, true)?;
            count
        }
    };
    if timeout != 0
        && let Some(remaining) = remaining
    {
        wait::write_duration(process, timeout, remaining)?;
    }
    Ok(count)
}

pub(super) fn buffered_socket_events(socket: &crate::file::socket::Socket<'_>) -> u16 {
    let input = if socket.readable() { INPUT } else { 0 };
    let error = if socket.pending_error.get().is_some() {
        ERROR
    } else {
        0
    };
    input | error
}

pub(super) fn socket_readiness(state: net::Readiness) -> u16 {
    (if state.readable || state.read_closed {
        INPUT
    } else {
        0
    }) | (if state.writable || state.write_closed {
        OUTPUT
    } else {
        0
    }) | (if state.error { ERROR } else { 0 })
        | (if state.closed || (state.read_closed && state.write_closed) {
            HANGUP
        } else {
            0
        })
        | (if state.read_closed { 0x2000 } else { 0 })
}
