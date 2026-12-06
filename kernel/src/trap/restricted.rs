// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Zircon-style Restricted Mode execution contexts and generic S-mode fast-filter evaluation.

use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

use crate::{
    hardware::{
        self,
        cpu::InterruptGuard,
        execution::{Context, ContextStart, RegisterWrite},
        mmu::PAGE_SIZE,
    },
    memory::{self, FrameAccessReference, HeapArc, MemoryError},
    task::Task,
    trap::ForwardError,
};
use abi::restricted::{
    ENTER_FULL, ENTER_REPLY, ENTER_RESUME, FAST_FLAG_EMPTY_CSTR_ARG1, FAST_FLAG_MATCH_ARG0,
    FAST_FLAG_MATCH_ARG3, FAST_HEADER_CURSOR, FAST_HEADER_FILE_SIZE, FAST_IO_EXPLICIT_OFFSET,
    FAST_IO_WRITE, FAST_MAX_RULES, FAST_PAYLOAD_OFFSET, FAST_RULE_COPY_OUT, FAST_RULE_CURSOR_SEEK,
    FAST_RULE_RETURN_CONST, FAST_RULE_WINDOW_IO, FAST_RULE_WORDS, FAST_RULE_WRITE_SINK,
    FAST_RULE_ZERO_SOURCE, FAST_RULES_WORD_OFFSET,
};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

const FAST_RULE_BYTES: usize = FAST_RULE_WORDS * 8;
const FAST_COPY_OUT_MAX: usize = 512;

#[derive(Clone)]
pub struct Restricted(HeapArc<RestrictedInner>);

struct RestrictedInner {
    id: u64,
    task: Task,
    state: Mutex<RestrictedStateData>,
}

struct RestrictedStateData {
    context: Context,
    active: bool,
    last_successor: usize,
}

impl Restricted {
    pub fn new(task: Task) -> Result<Self, ForwardError> {
        let _interrupts = InterruptGuard::new();
        let context = Context::new(ContextStart::Restricted)?;
        let id = NEXT_ID
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| ForwardError::Memory(MemoryError::NoMemory))?;
        let inner = memory::manager().allocate_arc(RestrictedInner {
            id,
            task,
            state: Mutex::new(RestrictedStateData {
                context,
                active: false,
                last_successor: 0,
            }),
        })?;
        Ok(Self(inner))
    }

    pub fn id(&self) -> u64 {
        self.0.id
    }

    pub fn task(&self) -> &Task {
        &self.0.task
    }

    pub fn register_size(&self, group: u64) -> Result<usize, ForwardError> {
        let _interrupts = InterruptGuard::new();
        if self.0.state.lock().active {
            return Err(ForwardError::InvalidState);
        }
        Ok(hardware::execution().register_size(group)?)
    }

    pub fn read_registers(&self, group: u64, output: &mut [u8]) -> Result<(), ForwardError> {
        let _interrupts = InterruptGuard::new();
        let state = self.0.state.lock();
        if state.active {
            return Err(ForwardError::InvalidState);
        }
        Ok(state.context.read_registers(group, output)?)
    }

    pub fn set_registers(&self, groups: &[RegisterWrite<'_>]) -> Result<(), ForwardError> {
        let _interrupts = InterruptGuard::new();
        let state = self.0.state.lock();
        if state.active {
            return Err(ForwardError::InvalidState);
        }
        Ok(state.context.set_registers(groups, &mut |_| Ok(()))?)
    }

    pub(crate) fn begin_enter(
        &self,
        flags: u64,
        general_bytes: Option<&[u8; abi::register::General::SIZE]>,
        reply_value: u64,
    ) -> Result<(), ForwardError> {
        let mut state = self.0.state.lock();
        if state.active {
            return Err(ForwardError::InvalidState);
        }
        match flags {
            ENTER_FULL => {
                if let Some(bytes) = general_bytes {
                    state.context.write_general_bytes(bytes)?;
                }
            }
            ENTER_REPLY => {
                if state.last_successor == 0 {
                    return Err(ForwardError::InvalidState);
                }
                state
                    .context
                    .set_syscall_return(state.last_successor, reply_value)?;
            }
            ENTER_RESUME => {}
            _ => return Err(ForwardError::InvalidState),
        }
        state.last_successor = 0;
        state.active = true;
        Ok(())
    }

    pub(crate) fn with_context<R>(&self, action: impl FnOnce(&Context) -> R) -> R {
        let state = self.0.state.lock();
        action(&state.context)
    }

    pub(crate) fn finish_exit(&self, last_successor: usize) {
        let mut state = self.0.state.lock();
        state.active = false;
        state.last_successor = last_successor;
    }

    pub(crate) fn abort_enter(&self) {
        self.0.state.lock().active = false;
    }
}

pub(crate) fn try_fast_filter(
    page: &FrameAccessReference,
    guest: &Task,
    syscall_nr: u64,
    arguments: [usize; 6],
) -> Option<u64> {
    let mut header = [0u8; 16];
    page.read_bytes(0, &mut header).ok()?;
    let enabled = u64::from_le_bytes(header[0..8].try_into().unwrap());
    let count =
        (u64::from_le_bytes(header[8..16].try_into().unwrap()) as usize).min(FAST_MAX_RULES);
    if enabled == 0 || count == 0 {
        return None;
    }
    for i in 0..count {
        let rule_offset = FAST_RULES_WORD_OFFSET * 8 + i * FAST_RULE_BYTES;
        let mut chunk = [0u8; FAST_RULE_BYTES];
        page.read_bytes(rule_offset, &mut chunk[..16]).ok()?;
        let rule_nr = read_u64(&chunk, 1);
        if rule_nr != syscall_nr {
            continue;
        }
        page.read_bytes(rule_offset + 16, &mut chunk[16..]).ok()?;
        let action = read_u64(&chunk, 0);
        let arg0_match = read_u64(&chunk, 2);
        let flags = read_u64(&chunk, 3);
        if flags & FAST_FLAG_MATCH_ARG0 != 0 && arguments[0] as u64 != arg0_match {
            continue;
        }
        if flags & FAST_FLAG_MATCH_ARG3 != 0 && arguments[3] as u64 != (flags >> 32) {
            continue;
        }
        if flags & FAST_FLAG_EMPTY_CSTR_ARG1 != 0 {
            let mut byte = [0u8; 1];
            guest.read_user(arguments[1], &mut byte).ok()?;
            if byte[0] != 0 {
                continue;
            }
        }
        let param1 = read_u64(&chunk, 4);
        let param2 = read_u64(&chunk, 5);
        return eval_rule(page, guest, action, param1, param2, arguments);
    }
    None
}

fn read_u64(chunk: &[u8], word: usize) -> u64 {
    let offset = word * 8;
    u64::from_le_bytes(chunk[offset..offset + 8].try_into().unwrap())
}

fn eval_rule(
    page: &FrameAccessReference,
    guest: &Task,
    action: u64,
    param1: u64,
    param2: u64,
    arguments: [usize; 6],
) -> Option<u64> {
    match action {
        FAST_RULE_RETURN_CONST => Some(param1),
        FAST_RULE_WRITE_SINK => {
            let len = arguments[2];
            if len != 0 {
                guest.check_user_memory(arguments[1], len, false).ok()?;
            }
            Some(len as u64)
        }
        FAST_RULE_ZERO_SOURCE => {
            let len = arguments[2];
            if len == 0 {
                return Some(0);
            }
            if len > PAGE_SIZE {
                return None;
            }
            let space = guest.user_address_space().ok()?;
            let zeros = [0u8; 256];
            space
                .with_user_memory(arguments[1], len, true, |mem| {
                    let mut done = 0;
                    while done < len {
                        let chunk = (len - done).min(zeros.len());
                        mem.write(done, &zeros[..chunk])?;
                        done += chunk;
                    }
                    Ok(())
                })
                .ok()?;
            Some(len as u64)
        }
        FAST_RULE_COPY_OUT => {
            let payload_offset = usize::try_from(param1).ok()?;
            let dst_arg = (param2 >> 32) as usize;
            let byte_len = (param2 & 0xffff_ffff) as usize;
            if dst_arg >= arguments.len()
                || byte_len > FAST_COPY_OUT_MAX
                || payload_offset < FAST_PAYLOAD_OFFSET
                || payload_offset.checked_add(byte_len)? > PAGE_SIZE
            {
                return None;
            }
            let mut payload = [0u8; FAST_COPY_OUT_MAX];
            page.read_bytes(payload_offset, &mut payload[..byte_len])
                .ok()?;
            guest
                .user_address_space()
                .ok()?
                .write_user(arguments[dst_arg], &payload[..byte_len])
                .ok()?;
            Some(0)
        }
        FAST_RULE_CURSOR_SEEK => eval_cursor_seek(page, arguments),
        FAST_RULE_WINDOW_IO => eval_window_io(page, guest, param1, arguments),
        _ => None,
    }
}

fn read_page_u64(page: &FrameAccessReference, byte_offset: usize) -> Option<u64> {
    let mut bytes = [0u8; 8];
    page.read_bytes(byte_offset, &mut bytes).ok()?;
    Some(u64::from_le_bytes(bytes))
}

fn eval_cursor_seek(page: &FrameAccessReference, arguments: [usize; 6]) -> Option<u64> {
    let cursor = read_page_u64(page, FAST_HEADER_CURSOR * 8)?;
    let whence = arguments[2];
    let new_pos = match whence {
        0 => arguments[1] as i64,
        1 => i64::try_from(cursor)
            .ok()?
            .checked_add(arguments[1] as i64)?,
        _ => return None,
    };
    if new_pos < 0 {
        return None;
    }
    let new_pos = new_pos as u64;
    page.write_bytes(FAST_HEADER_CURSOR * 8, &new_pos.to_le_bytes())
        .ok()?;
    Some(new_pos)
}

fn eval_window_io(
    page: &FrameAccessReference,
    guest: &Task,
    param1: u64,
    arguments: [usize; 6],
) -> Option<u64> {
    let is_write = param1 & FAST_IO_WRITE != 0;
    let explicit = param1 & FAST_IO_EXPLICIT_OFFSET != 0;
    let file_size = read_page_u64(page, FAST_HEADER_FILE_SIZE * 8)?;
    let offset = if explicit {
        let off = arguments[3] as i64;
        if off < 0 {
            return None;
        }
        off as u64
    } else {
        read_page_u64(page, FAST_HEADER_CURSOR * 8)?
    };
    let tag = arguments[0] as u64;
    let len = arguments[2];
    if len == 0 {
        return guest.has_fast_window(tag, is_write).then_some(0);
    }
    if len > PAGE_SIZE {
        return None;
    }
    let to_copy = if !is_write {
        if offset >= file_size {
            return guest.has_fast_window(tag, false).then_some(0);
        }
        len.min((file_size - offset) as usize)
    } else {
        if offset.checked_add(len as u64)? > file_size {
            return None;
        }
        len
    };
    let win = guest.fast_window(tag, offset, to_copy, is_write)?;
    let frame_offset = win
        .byte_offset
        .checked_add((offset - win.base_offset) as usize)?;
    let space = guest.user_address_space().ok()?;
    space
        .with_user_memory(arguments[1], to_copy, !is_write, |user| {
            let data = memory::MemoryBuffer::allocation(
                win.allocation.as_frames(),
                frame_offset,
                to_copy,
                is_write,
            )?;
            data.copy_user(user, is_write)
        })
        .ok()?;
    if !explicit {
        let next_cursor = offset.checked_add(to_copy as u64)?;
        page.write_bytes(FAST_HEADER_CURSOR * 8, &next_cursor.to_le_bytes())
            .ok()?;
    }
    Some(to_copy as u64)
}
