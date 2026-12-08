// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Per-process S-mode fast-filter page programming for constant/sink/source/fstat Linux syscalls.

use alloc::rc::Rc;
use core::cell::{Cell, RefCell};
use runtime::{
    Handle, Memory, Rights, Task,
    memory::{MappedPages, Permissions},
    restricted::{
        FAST_FLAG_EMPTY_CSTR_ARG1, FAST_FLAG_MATCH_ARG0, FAST_FLAG_MATCH_ARG3, FAST_HEADER_CURSOR,
        FAST_HEADER_FILE_SIZE, FAST_HEADER_GROW_LIMIT, FAST_IO_EXPLICIT_OFFSET, FAST_IO_WRITE,
        FAST_MAX_RULES, FAST_MAX_WINDOWS, FAST_PAYLOAD_OFFSET, FAST_RULE_COPY_OUT,
        FAST_RULE_CURSOR_SEEK, FAST_RULE_RETURN_CONST, FAST_RULE_WINDOW_IO, FAST_RULE_WORDS,
        FAST_RULE_WRITE_SINK, FAST_RULE_ZERO_SOURCE, FAST_RULES_WORD_OFFSET,
    },
};

use crate::{
    Error,
    file::{O_APPEND, O_DSYNC, O_PATH, OpenFileDescription, Virtual},
    memory::AddressSpace,
    process::Process,
    syscall::abi,
};

const FAST_RULE_BYTES: usize = FAST_RULE_WORDS * 8;
const STAT_BYTES: usize = 128;
const FAST_FILES_MAX: usize = 4;
const SLOTS_PER_FILE: usize = FAST_MAX_WINDOWS / FAST_FILES_MAX;

#[derive(Clone, Copy)]
struct FastFile {
    fd: usize,
    access: u32,
    file_size: u64,
    epoch: u64,
    can_grow: bool,
    bound_slots: [Option<(u64, bool)>; SLOTS_PER_FILE],
}

struct CachedWindow<'a> {
    frames: &'a Handle<Memory>,
    first_page: u64,
    base: usize,
    byte_len: usize,
    writable: bool,
    file_size: usize,
    epoch: u64,
    can_grow: bool,
}

pub(crate) struct FastFilter {
    allocation: Handle<Memory>,
    mapping: MappedPages,
    dirty: Cell<bool>,
    windows_dirty: Cell<bool>,
    enabled: Cell<bool>,
    cached_ppid: Cell<usize>,
    cached_threads: Cell<usize>,
    cached_creds: Cell<(u32, u32, u32, u32)>,
    fstat: RefCell<Option<(usize, [u8; STAT_BYTES])>>,
    fast_files: RefCell<[Option<FastFile>; FAST_FILES_MAX]>,
    active_file: Cell<Option<usize>>,
    next_alloc: Cell<usize>,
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
            windows_dirty: Cell::new(false),
            enabled: Cell::new(false),
            cached_ppid: Cell::new(usize::MAX),
            cached_threads: Cell::new(0),
            cached_creds: Cell::new((u32::MAX, u32::MAX, u32::MAX, u32::MAX)),
            fstat: RefCell::new(None),
            fast_files: RefCell::new([None; FAST_FILES_MAX]),
            active_file: Cell::new(None),
            next_alloc: Cell::new(0),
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
        *self.fast_files.borrow_mut() = [None; FAST_FILES_MAX];
        self.active_file.set(None);
        self.windows_dirty.set(true);
    }

    pub fn invalidate_fstat(&self) {
        if self.fstat.borrow_mut().take().is_some() {
            self.dirty.set(true);
        }
    }

    pub fn record_fstat(&self, fd: usize, stat: &[u8; STAT_BYTES]) {
        *self.fstat.borrow_mut() = Some((fd, *stat));
        self.dirty.set(true);
    }

    pub fn sync_cursor_back(&self, process: &Process<'_>) {
        let Some(active_idx) = self.active_file.get() else {
            return;
        };
        let (fd, prev_size, epoch) = match self.fast_files.borrow()[active_idx].as_ref() {
            Some(ff) => (ff.fd, ff.file_size, ff.epoch),
            None => return,
        };
        let mut header_bytes = [0u8; 16];
        if self
            .mapping
            .read(FAST_HEADER_CURSOR * 8, &mut header_bytes)
            .is_err()
        {
            return;
        }
        let cursor = u64::from_le_bytes(header_bytes[0..8].try_into().unwrap());
        let file_size = u64::from_le_bytes(header_bytes[8..16].try_into().unwrap());
        if let Some(descriptor) = process.files.get(fd)
            && let OpenFileDescription::Regular { file, offset, .. } =
                descriptor.description.as_ref()
        {
            offset.set(cursor as usize);
            if file_size > prev_size {
                file.commit_window_length(epoch, file_size as usize);
                if let Some(ff) = self.fast_files.borrow_mut()[active_idx].as_mut()
                    && ff.fd == fd
                    && ff.epoch == epoch
                {
                    ff.file_size = file_size;
                }
                self.invalidate_fstat();
            }
        }
    }

    pub fn record_regular_io(
        &self,
        process: &Process<'_>,
        fd: usize,
        io_offset: usize,
        writable: bool,
        extra_refs: usize,
    ) {
        let Some(descriptor) = process.files.get(fd) else {
            return;
        };
        if Rc::strong_count(&descriptor.description) != 1 + extra_refs {
            return;
        }
        let OpenFileDescription::Regular { file, flags, .. } = descriptor.description.as_ref()
        else {
            return;
        };
        let raw_flags = flags.get();
        if raw_flags & (O_PATH | O_APPEND | O_DSYNC) != 0 {
            return;
        }
        if writable {
            self.invalidate_fstat();
        }
        file.with_cached_window(
            io_offset,
            writable,
            |frames, first_page, base, byte_len, win_writable, file_size, epoch, can_grow| {
                let window = CachedWindow {
                    frames,
                    first_page,
                    base,
                    byte_len,
                    writable: win_writable,
                    file_size,
                    epoch,
                    can_grow,
                };
                self.bind_cached_window(process, fd, raw_flags & 3, &window);
            },
        );
    }

    fn allocate_slot(&self, fd: usize, epoch: u64) -> (usize, bool) {
        let files = self.fast_files.borrow();
        for (i, slot) in files.iter().enumerate() {
            if let Some(ff) = slot
                && ff.fd == fd
                && ff.epoch == epoch
            {
                return (i, false);
            }
        }
        for (i, slot) in files.iter().enumerate() {
            if let Some(ff) = slot
                && ff.fd == fd
            {
                return (i, true);
            }
        }
        for (i, slot) in files.iter().enumerate() {
            if slot.is_none() {
                return (i, true);
            }
        }
        let idx = self.next_alloc.get() % FAST_FILES_MAX;
        self.next_alloc.set((idx + 1) % FAST_FILES_MAX);
        (idx, true)
    }

    fn bind_cached_window(
        &self,
        process: &Process<'_>,
        fd: usize,
        access: u32,
        window: &CachedWindow<'_>,
    ) {
        let (file_idx, is_new) = self.allocate_slot(fd, window.epoch);
        let mut files = self.fast_files.borrow_mut();
        if is_new {
            if let Some(old_ff) = files[file_idx].take()
                && (old_ff.fd != fd || old_ff.epoch != window.epoch)
            {
                unbind_fast_file_slots(process, file_idx, &old_ff);
            }
            files[file_idx] = Some(FastFile {
                fd,
                access,
                file_size: window.file_size as u64,
                epoch: window.epoch,
                can_grow: window.can_grow,
                bound_slots: [None; SLOTS_PER_FILE],
            });
        } else if let Some(ff) = files[file_idx].as_mut() {
            ff.can_grow = window.can_grow;
            if ff.file_size != window.file_size as u64 {
                ff.file_size = window.file_size as u64;
                if self.active_file.get() == Some(file_idx) {
                    let _ = self
                        .mapping
                        .write(FAST_HEADER_FILE_SIZE * 8, &ff.file_size.to_le_bytes());
                }
            }
        }
        let prev_active = self.active_file.replace(Some(file_idx));
        if prev_active != Some(file_idx) || is_new {
            self.dirty.set(true);
        }
        let Some(ff) = files[file_idx].as_mut() else {
            return;
        };
        let slot_base = (file_idx * SLOTS_PER_FILE) as u8;
        let slot_offset = ((window.base / 65536) % SLOTS_PER_FILE) as u8;
        let slot = slot_base + slot_offset;
        let slot_idx = slot_offset as usize;
        let already_bound = matches!(
            ff.bound_slots[slot_idx],
            Some((b, w)) if b == window.base as u64 && (w || !window.writable)
        );
        if !already_bound
            && process
                .address_space
                .bind_fast_window(
                    slot,
                    window.writable,
                    fd as u64,
                    Some(window.frames),
                    window.first_page,
                    window.byte_len as u64,
                    window.base as u64,
                )
                .is_ok()
        {
            ff.bound_slots[slot_idx] = Some((window.base as u64, window.writable));
        }
    }

    pub fn sync(&self, process: &Process<'_>, thread_index: usize) {
        if self.windows_dirty.replace(false) {
            let _ = process
                .address_space
                .bind_fast_window(255, false, 0, None, 0, 0, 0);
        }
        self.sync_active_file(process);
        if !can_enable(process, thread_index) {
            if self.enabled.get() {
                let _ = self.mapping.write(0, &0u64.to_le_bytes());
                self.enabled.set(false);
            }
            return;
        }
        let ppid = process.namespace.parent(process.pid);
        let threads = process.threads.len();
        let creds = (
            process.credentials.uid,
            process.credentials.euid,
            process.credentials.gid,
            process.credentials.egid,
        );
        if !self.dirty.get()
            && self.enabled.get()
            && ppid == self.cached_ppid.get()
            && threads == self.cached_threads.get()
            && creds == self.cached_creds.get()
        {
            return;
        }
        self.program(process, ppid, threads);
    }

    fn sync_active_file(&self, process: &Process<'_>) {
        let Some(idx) = self.active_file.get() else {
            return;
        };
        let mut drop_active = false;
        let mut cursor = 0u64;
        let mut file_size = 0u64;
        let mut grow_limit = 0u64;
        if let Some(ff) = self.fast_files.borrow()[idx].as_ref() {
            file_size = ff.file_size;
            if ff.can_grow {
                grow_limit = process
                    .limits
                    .file_size()
                    .unwrap_or(usize::MAX)
                    .min(i64::MAX as usize) as u64;
            }
            if let Some(desc) = process.files.get(ff.fd)
                && Rc::strong_count(&desc.description) == 1
                && let OpenFileDescription::Regular { offset, .. } = desc.description.as_ref()
            {
                cursor = offset.get() as u64;
            } else {
                drop_active = true;
            }
        } else {
            drop_active = true;
        }
        if drop_active {
            if let Some(old_ff) = self.fast_files.borrow_mut()[idx].take() {
                unbind_fast_file_slots(process, idx, &old_ff);
            }
            self.active_file.set(None);
            self.dirty.set(true);
        } else {
            let mut header = [0u8; 24];
            header[0..8].copy_from_slice(&cursor.to_le_bytes());
            header[8..16].copy_from_slice(&file_size.to_le_bytes());
            header[16..24].copy_from_slice(&grow_limit.to_le_bytes());
            let _ = self.mapping.write(FAST_HEADER_CURSOR * 8, &header);
        }
    }

    fn program(&self, process: &Process<'_>, ppid: usize, threads: usize) {
        let mut page = [0u8; FAST_PAYLOAD_OFFSET + STAT_BYTES];
        let mut writer = RuleWriter {
            page: &mut page,
            count: 0,
        };
        push_identity_rules(&mut writer, process, ppid, threads);
        push_io_rules(&mut writer, process);
        let active_ff = self
            .active_file
            .get()
            .and_then(|idx| self.fast_files.borrow()[idx]);
        push_fast_file_rules(&mut writer, process, active_ff.as_ref());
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
            self.cached_creds.set((
                process.credentials.uid,
                process.credentials.euid,
                process.credentials.gid,
                process.credentials.egid,
            ));
        }
    }
}

fn unbind_fast_file_slots(process: &Process<'_>, file_idx: usize, fast_file: &FastFile) {
    let slot_base = (file_idx * SLOTS_PER_FILE) as u8;
    for (s, bound) in fast_file.bound_slots.iter().enumerate() {
        if bound.is_some() {
            let _ = process.address_space.bind_fast_window(
                slot_base + s as u8,
                false,
                0,
                None,
                0,
                0,
                0,
            );
        }
    }
}

fn push_fast_file_rules(
    writer: &mut RuleWriter<'_>,
    process: &Process<'_>,
    fast_file: Option<&FastFile>,
) {
    let Some(ff) = fast_file else {
        return;
    };
    let Some(descriptor) = process.files.get(ff.fd) else {
        return;
    };
    let OpenFileDescription::Regular { offset, .. } = descriptor.description.as_ref() else {
        return;
    };
    let cursor = offset.get() as u64;
    let c_off = FAST_HEADER_CURSOR * 8;
    writer.page[c_off..c_off + 8].copy_from_slice(&cursor.to_le_bytes());
    let s_off = FAST_HEADER_FILE_SIZE * 8;
    writer.page[s_off..s_off + 8].copy_from_slice(&ff.file_size.to_le_bytes());
    let grow_limit = if ff.can_grow {
        process
            .limits
            .file_size()
            .unwrap_or(usize::MAX)
            .min(i64::MAX as usize) as u64
    } else {
        0
    };
    let g_off = FAST_HEADER_GROW_LIMIT * 8;
    writer.page[g_off..g_off + 8].copy_from_slice(&grow_limit.to_le_bytes());

    writer.push(
        FAST_RULE_CURSOR_SEEK,
        abi::LSEEK,
        ff.fd as u64,
        FAST_FLAG_MATCH_ARG0,
        0,
        0,
    );
    let fd = ff.fd as u64;
    if ff.access == 0 || ff.access == 2 {
        writer.push(
            FAST_RULE_WINDOW_IO,
            abi::READ,
            fd,
            FAST_FLAG_MATCH_ARG0,
            0,
            0,
        );
        writer.push(
            FAST_RULE_WINDOW_IO,
            abi::PREAD64,
            fd,
            FAST_FLAG_MATCH_ARG0,
            FAST_IO_EXPLICIT_OFFSET,
            0,
        );
    }
    if ff.access == 1 || ff.access == 2 {
        writer.push(
            FAST_RULE_WINDOW_IO,
            abi::WRITE,
            fd,
            FAST_FLAG_MATCH_ARG0,
            FAST_IO_WRITE,
            0,
        );
        writer.push(
            FAST_RULE_WINDOW_IO,
            abi::PWRITE64,
            fd,
            FAST_FLAG_MATCH_ARG0,
            FAST_IO_WRITE | FAST_IO_EXPLICIT_OFFSET,
            0,
        );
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
