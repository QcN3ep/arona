// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! S-mode fast-filter rule evaluation and capability-backed fast-window I/O.

use crate::{
    hardware::mmu::PAGE_SIZE,
    memory::{self, FrameAccessReference, FrameAllocation, HeapArc, MemoryError},
    task::Task,
};
use abi::restricted::{
    FAST_FLAG_EMPTY_CSTR_ARG1, FAST_FLAG_MATCH_ARG0, FAST_FLAG_MATCH_ARG3, FAST_HEADER_CURSOR,
    FAST_HEADER_FILE_SIZE, FAST_HEADER_GROW_LIMIT, FAST_IO_EXPLICIT_OFFSET, FAST_IO_WRITE,
    FAST_MAX_RULES, FAST_PAYLOAD_OFFSET, FAST_RULE_COPY_OUT, FAST_RULE_CURSOR_SEEK,
    FAST_RULE_RETURN_CONST, FAST_RULE_WINDOW_IO, FAST_RULE_WORDS, FAST_RULE_WRITE_SINK,
    FAST_RULE_ZERO_SOURCE, FAST_RULES_WORD_OFFSET,
};

const FAST_RULE_BYTES: usize = FAST_RULE_WORDS * 8;
const FAST_COPY_OUT_MAX: usize = 512;

/// A capability-backed physical data window for fast-filter cursor I/O.
#[derive(Clone)]
pub(crate) struct FastWindow {
    pub allocation: HeapArc<FrameAllocation>,
    pub byte_offset: usize,
    pub byte_len: usize,
    pub base_offset: u64,
    pub writable: bool,
    pub tag: u64,
}

impl FastWindow {
    pub(crate) fn new(
        allocation: HeapArc<FrameAllocation>,
        first_page: u64,
        byte_len: u64,
        base_offset: u64,
        writable: bool,
        tag: u64,
    ) -> Result<Self, MemoryError> {
        let first_page = usize::try_from(first_page).map_err(|_| MemoryError::InvalidRequest)?;
        let byte_len = usize::try_from(byte_len).map_err(|_| MemoryError::InvalidRequest)?;
        let alloc_frames =
            usize::try_from(allocation.info().frames).map_err(|_| MemoryError::InvalidRequest)?;
        let alloc_byte_len = alloc_frames
            .checked_mul(PAGE_SIZE)
            .ok_or(MemoryError::InvalidRequest)?;
        let byte_offset = first_page
            .checked_mul(PAGE_SIZE)
            .ok_or(MemoryError::InvalidRequest)?;
        if byte_len == 0
            || byte_offset
                .checked_add(byte_len)
                .ok_or(MemoryError::InvalidRequest)?
                > alloc_byte_len
        {
            return Err(MemoryError::InvalidRequest);
        }
        Ok(Self {
            allocation,
            byte_offset,
            byte_len,
            base_offset,
            writable,
            tag,
        })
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
    if len > 16 * PAGE_SIZE {
        return None;
    }
    let mut new_file_size = None;
    let to_copy = if !is_write {
        if offset >= file_size {
            return guest.has_fast_window(tag, false).then_some(0);
        }
        len.min((file_size - offset) as usize)
    } else {
        let end = offset.checked_add(len as u64)?;
        if end > file_size {
            let grow_limit = read_page_u64(page, FAST_HEADER_GROW_LIMIT * 8)?;
            if offset > file_size || end > grow_limit {
                return None;
            }
            new_file_size = Some(end);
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
    if let Some(end) = new_file_size {
        page.write_bytes(FAST_HEADER_FILE_SIZE * 8, &end.to_le_bytes())
            .ok()?;
    }
    if !explicit {
        let next_cursor = offset.checked_add(to_copy as u64)?;
        page.write_bytes(FAST_HEADER_CURSOR * 8, &next_cursor.to_le_bytes())
            .ok()?;
    }
    Some(to_copy as u64)
}
