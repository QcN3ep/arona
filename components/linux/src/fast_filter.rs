// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Per-process S-mode fast-filter page programming for constant/sink/source/fstat Linux syscalls.

use core::cell::{Cell, RefCell};
use runtime::{
    FrameAllocation, Handle, Rights, Task,
    memory::{MappedPages, Permissions},
    restricted::{
        FAST_FLAG_EMPTY_CSTR_ARG1, FAST_FLAG_MATCH_ARG0, FAST_FLAG_MATCH_ARG3, FAST_MAX_RULES,
        FAST_PAYLOAD_OFFSET, FAST_RULE_COPY_OUT, FAST_RULE_RETURN_CONST, FAST_RULE_WORDS,
        FAST_RULE_WRITE_SINK, FAST_RULE_ZERO_SOURCE, FAST_RULES_WORD_OFFSET,
    },
};

use crate::{
    Error,
    file::{O_PATH, OpenFileDescription, Virtual},
    memory::AddressSpace,
    process::Process,
    syscall::abi,
};

const FAST_RULE_BYTES: usize = FAST_RULE_WORDS * 8;
const STAT_BYTES: usize = 128;

pub(crate) struct FastFilter {
    allocation: Handle<FrameAllocation>,
    mapping: MappedPages,
    dirty: Cell<bool>,
    enabled: Cell<bool>,
    cached_ppid: Cell<usize>,
    cached_threads: Cell<usize>,
    fstat: RefCell<Option<(usize, [u8; STAT_BYTES])>>,
}

struct RuleWriter<'a> {
    page: &'a mut [u8],
    count: usize,
}

impl RuleWriter<'_> {
    fn push(&mut self, action: u64, nr: usize, arg0: u64, flags: u64, p1: u64, p2: u64) {
        if self.count >= FAST_MAX_RULES {
            return;
        }
        let base = FAST_RULES_WORD_OFFSET * 8 + self.count * FAST_RULE_BYTES;
        for (word, value) in [action, nr as u64, arg0, flags, p1, p2]
            .into_iter()
            .enumerate()
        {
            let off = base + word * 8;
            self.page[off..off + 8].copy_from_slice(&value.to_le_bytes());
        }
        self.count += 1;
    }
}

impl FastFilter {
    pub fn new(supervisor: &Handle<Task>, space: &AddressSpace) -> Result<Self, Error> {
        let allocation = supervisor.allocate(1, Rights::READ_WRITE | Rights::MAP)?;
        let mapping = MappedPages::map(&allocation, 0, 1, Permissions::ReadWrite)?;
        space.bind_fast_page(Some(&allocation))?;
        Ok(Self {
            allocation,
            mapping,
            dirty: Cell::new(true),
            enabled: Cell::new(false),
            cached_ppid: Cell::new(usize::MAX),
            cached_threads: Cell::new(0),
            fstat: RefCell::new(None),
        })
    }

    pub fn rebind(&self, space: &AddressSpace) -> Result<(), Error> {
        space.bind_fast_page(Some(&self.allocation))?;
        self.invalidate();
        Ok(())
    }

    pub fn invalidate(&self) {
        self.dirty.set(true);
        *self.fstat.borrow_mut() = None;
    }

    pub fn record_fstat(&self, fd: usize, stat: &[u8; STAT_BYTES]) {
        *self.fstat.borrow_mut() = Some((fd, *stat));
        self.dirty.set(true);
    }

    pub fn sync(&self, process: &Process<'_>, thread_index: usize) {
        if !can_enable(process, thread_index) {
            if self.enabled.get() {
                let _ = self.mapping.write(0, &0u64.to_le_bytes());
                self.enabled.set(false);
            }
            return;
        }
        let ppid = process.namespace.parent(process.pid);
        let threads = process.threads.len();
        if !self.dirty.get()
            && self.enabled.get()
            && ppid == self.cached_ppid.get()
            && threads == self.cached_threads.get()
        {
            return;
        }
        self.program(process, ppid, threads);
    }

    fn program(&self, process: &Process<'_>, ppid: usize, threads: usize) {
        let mut page = [0u8; FAST_PAYLOAD_OFFSET + STAT_BYTES];
        let mut writer = RuleWriter {
            page: &mut page,
            count: 0,
        };
        push_identity_rules(&mut writer, process, ppid, threads);
        push_io_rules(&mut writer, process);
        let write_len = if let Some((fd, stat)) = *self.fstat.borrow() {
            writer.page[FAST_PAYLOAD_OFFSET..FAST_PAYLOAD_OFFSET + STAT_BYTES]
                .copy_from_slice(&stat);
            writer.push(
                FAST_RULE_COPY_OUT,
                abi::FSTAT,
                fd as u64,
                FAST_FLAG_MATCH_ARG0,
                FAST_PAYLOAD_OFFSET as u64,
                (1u64 << 32) | (STAT_BYTES as u64),
            );
            writer.push(
                FAST_RULE_COPY_OUT,
                abi::NEWFSTATAT,
                fd as u64,
                FAST_FLAG_MATCH_ARG0
                    | FAST_FLAG_EMPTY_CSTR_ARG1
                    | FAST_FLAG_MATCH_ARG3
                    | (0x1000u64 << 32),
                FAST_PAYLOAD_OFFSET as u64,
                (2u64 << 32) | (STAT_BYTES as u64),
            );
            FAST_PAYLOAD_OFFSET + STAT_BYTES
        } else {
            FAST_RULES_WORD_OFFSET * 8 + writer.count * FAST_RULE_BYTES
        };
        let count = writer.count as u64;
        page[0..8].copy_from_slice(&1u64.to_le_bytes());
        page[8..16].copy_from_slice(&count.to_le_bytes());
        if self.mapping.write(0, &page[..write_len]).is_ok() {
            self.dirty.set(false);
            self.enabled.set(true);
            self.cached_ppid.set(ppid);
            self.cached_threads.set(threads);
        }
    }
}

fn push_identity_rules(
    writer: &mut RuleWriter<'_>,
    process: &Process<'_>,
    ppid: usize,
    threads: usize,
) {
    writer.push(
        FAST_RULE_RETURN_CONST,
        abi::GETPID,
        0,
        0,
        process.pid as u64,
        0,
    );
    writer.push(FAST_RULE_RETURN_CONST, abi::GETPPID, 0, 0, ppid as u64, 0);
    if threads == 1 {
        writer.push(
            FAST_RULE_RETURN_CONST,
            abi::GETTID,
            0,
            0,
            process.threads[0].tid as u64,
            0,
        );
    }
    for (nr, value) in [
        (abi::GETUID, process.credentials.uid),
        (abi::GETEUID, process.credentials.euid),
        (abi::GETGID, process.credentials.gid),
        (abi::GETEGID, process.credentials.egid),
    ] {
        writer.push(FAST_RULE_RETURN_CONST, nr, 0, 0, u64::from(value), 0);
    }
}

fn push_io_rules(writer: &mut RuleWriter<'_>, process: &Process<'_>) {
    let mut io_rules = 0usize;
    for fd in 0..16usize {
        if io_rules >= 4 {
            break;
        }
        let Some(descriptor) = process.files.get(fd) else {
            continue;
        };
        let OpenFileDescription::Virtual { kind, flags } = descriptor.description.as_ref() else {
            continue;
        };
        let raw_flags = flags.get();
        if raw_flags & O_PATH != 0 {
            continue;
        }
        let access = raw_flags & 3;
        match kind {
            Virtual::Null if access == 1 || access == 2 => {
                writer.push(FAST_RULE_WRITE_SINK, abi::WRITE, fd as u64, 1, 0, 0);
                io_rules += 1;
            }
            Virtual::Zero if access == 0 || access == 2 => {
                writer.push(FAST_RULE_ZERO_SOURCE, abi::READ, fd as u64, 1, 0, 0);
                io_rules += 1;
            }
            _ => {}
        }
    }
}

fn can_enable(process: &Process<'_>, thread_index: usize) -> bool {
    let signals = process.signals.borrow();
    if signals.stopped || signals.pending.mask() != 0 {
        return false;
    }
    drop(signals);
    if process.threads[thread_index]
        .signals
        .borrow()
        .pending
        .mask()
        != 0
    {
        return false;
    }
    !process.has_finite_cpu_limit() && !process.timers.needs_cpu()
}
