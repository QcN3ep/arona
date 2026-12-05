// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! File descriptor readiness waiting.

use super::Pending;
use crate::{
    file::{OpenFileDescription, socketpair::PollWake},
    process::Process,
    syscall::{
        Outcome,
        abi::{EBADF, EFAULT, EINTR, EINVAL, Errno, SyscallResult},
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
    if select && args[0] <= 1024 {
        match small_select(process, index, args) {
            Ok(Some(result)) => return Outcome::Complete(result),
            Err(error) => return Outcome::Complete(Err(error)),
            Ok(None) => {}
        }
    }
    let setup = (|| {
        let (entries, output, timeout) = if select {
            let (entries, output) = select_entries(process, args)?;
            (entries, output, args[4])
        } else {
            let (entries, output) = poll_entries(process, args[0], args[1])?;
            (entries, output, args[2])
        };
        let duration = wait::duration(process, timeout)?;
        Ok((entries, output, timeout, duration))
    })();
    let (mut entries, mut output, timeout, duration) = match setup {
        Ok(setup) => setup,
        Err(error) => return Outcome::Complete(Err(error)),
    };
    if crate::process::signal::delivery::next(process, index).is_some() {
        return Outcome::Complete((|| {
            if timeout != 0
                && let Some(remaining) = duration
            {
                wait::write_duration(process, timeout, remaining)?;
            }
            Err(EINTR)
        })());
    }
    let (ready, unresolved) = evaluate(&mut entries, &output, process, index);
    if !unresolved && (ready > 0 || duration == Some(0)) {
        return Outcome::Complete(finish(
            &entries,
            &mut output,
            process,
            ready,
            timeout,
            duration,
        ));
    }
    match Deadline::new(process.supervisor, duration) {
        Ok(deadline) => Outcome::Pending(super::super::Operation::File(Pending::Poll(Poll {
            stream_wake: stream_poll_wake(process, &entries),
            entries,
            output,
            deadline,
            timeout,
        }))),
        Err(error) => Outcome::Complete(Err(error)),
    }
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
) -> Result<Option<SyscallResult>, Errno> {
    let length = args[0].div_ceil(64) * 8;
    let addresses: [usize; 3] = args[1..4].try_into().unwrap();
    let mut requested = [[0u8; 128]; 3];
    select_sets(process, addresses, &mut requested, length, false)?;
    let mut ready = [[0u8; 128]; 3];
    let mut count = 0;
    let mut unresolved = false;
    for fd in 0..args[0] {
        let masks = [INPUT | ERROR | HANGUP, OUTPUT | ERROR, 2];
        let mut events = 0;
        for (set, mask) in requested.iter().zip(masks) {
            if set[fd / 8] & (1 << (fd % 8)) != 0 {
                events |= mask;
            }
        }
        if events == 0 {
            continue;
        }
        let descriptor = process
            .files
            .get(fd)
            .filter(|fd| !fd.description.path_only())
            .ok_or(EBADF)?;
        if matches!(
            descriptor.description.as_ref(),
            OpenFileDescription::Socket { .. }
        ) {
            unresolved = true;
            continue;
        }
        let state = readiness(&descriptor.description, process, index) & events;
        for ((requested, ready), mask) in requested.iter().zip(&mut ready).zip(masks) {
            if requested[fd / 8] & (1 << (fd % 8)) != 0 && state & mask != 0 {
                ready[fd / 8] |= 1 << (fd % 8);
                count += 1;
            }
        }
    }
    let duration = wait::duration(process, args[4])?;
    if crate::process::signal::delivery::next(process, index).is_some() {
        if args[4] != 0
            && let Some(duration) = duration
        {
            wait::write_duration(process, args[4], duration)?;
        }
        return Ok(Some(Err(EINTR)));
    }
    if unresolved || count == 0 && duration != Some(0) {
        return Ok(None);
    }
    select_sets(process, addresses, &mut ready, length, true)?;
    if args[4] != 0
        && let Some(duration) = duration
    {
        wait::write_duration(process, args[4], duration)?;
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
                | if state.kind() == crate::file::socketpair::Kind::Stream && state.peer_closed() {
                    0x2000
                } else {
                    0
                }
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
        OpenFileDescription::Timerfd { state, .. } => {
            if state
                .next
                .get()
                .is_some_and(|next| wait::now().is_ok_and(|now| now >= next))
            {
                INPUT
            } else {
                0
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
        OpenFileDescription::Virtual { .. } => INPUT | OUTPUT,
        OpenFileDescription::Rtc { .. } => INPUT,
        OpenFileDescription::Epoll { .. } => 0,
    }
}

impl Poll<'_> {
    pub fn deadline(&self) -> Option<u64> {
        self.deadline.deadline()
    }

    pub(super) fn needs_broad_poll(&self) -> bool {
        self.stream_wake.is_none()
    }

    pub fn interrupt(&self, process: &Process<'_>) -> SyscallResult {
        if self.timeout != 0 {
            wait::write_duration(process, self.timeout, self.deadline.remaining()?.unwrap())?;
        }
        Err(EINTR)
    }

    pub fn waits<'a>(&'a self, items: &mut Vec<WaitItem<'a>>) {
        self.deadline.waits(items);
        for entry in &self.entries {
            entry.watch.waits(items);
            for watch in &entry.epoll_watches {
                watch.waits(items);
            }
            if let Some(OpenFileDescription::Timerfd { state, .. }) = entry.description.as_deref() {
                items.push(WaitItem::new(&state.event, 1));
            }
        }
    }

    pub fn poll(&mut self, process: &Process<'_>, index: usize) -> Option<SyscallResult> {
        let (ready, unresolved) = evaluate(&mut self.entries, &self.output, process, index);
        if ready == 0 {
            if unresolved {
                return None;
            }
            match self.deadline.expired() {
                Ok(false) => return None,
                Err(error) => return Some(Err(error)),
                Ok(true) => {}
            }
        }
        let remaining = match self.deadline.remaining() {
            Ok(remaining) => remaining,
            Err(error) => return Some(Err(error)),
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
                        let buffered = if state.readable() { INPUT } else { 0 };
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
                            if listener.has_pending() { INPUT } else { 0 }
                        } else if let Some(inbox) = state.fast_udp.borrow().as_ref() {
                            OUTPUT | if inbox.has_pending() { INPUT } else { 0 }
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
