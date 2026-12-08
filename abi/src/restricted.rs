// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Zircon restricted mode constants and execution state codec.

pub const RESTRICTED_END: u64 = 0x30_0000_0000;
pub const SUPERVISOR_BASE: u64 = 0x30_0000_0000;
pub const SUPERVISOR_END: u64 = 0x30_8000_0000;

pub const ENTER_FULL: u64 = 0;
pub const ENTER_REPLY: u64 = 1;
pub const ENTER_RESUME: u64 = 2;

pub const EXIT_TRAP: u64 = 0;
pub const EXIT_INTERRUPTED: u64 = 1;
pub const EXIT_REASON_MASK: u64 = 0xff;
pub const EXIT_ATTACHED: u64 = 1 << 8;

pub const FAST_HEADER_ENABLED: usize = 0;
pub const FAST_HEADER_COUNT: usize = 1;
pub const FAST_MAX_RULES: usize = 32;
pub const FAST_RULES_WORD_OFFSET: usize = 8;
pub const FAST_RULE_WORDS: usize = 6;
pub const FAST_PAYLOAD_OFFSET: usize = 2048;

pub const FAST_RULE_RETURN_CONST: u64 = 1;
pub const FAST_RULE_WRITE_SINK: u64 = 2;
pub const FAST_RULE_ZERO_SOURCE: u64 = 3;
pub const FAST_RULE_COPY_OUT: u64 = 4;

pub const FAST_HEADER_CURSOR: usize = 2;
pub const FAST_HEADER_FILE_SIZE: usize = 3;
pub const FAST_HEADER_GROW_LIMIT: usize = 4;
pub const FAST_MAX_WINDOWS: usize = 64;

pub const FAST_RULE_CURSOR_SEEK: u64 = 5;
pub const FAST_RULE_WINDOW_IO: u64 = 6;

pub const FAST_IO_WRITE: u64 = 1 << 0;
pub const FAST_IO_EXPLICIT_OFFSET: u64 = 1 << 1;

pub const FAST_FLAG_MATCH_ARG0: u64 = 1 << 0;
pub const FAST_FLAG_EMPTY_CSTR_ARG1: u64 = 1 << 1;
pub const FAST_FLAG_MATCH_ARG3: u64 = 1 << 2;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RestrictedState {
    pub info: crate::trap::TrapInfo,
    pub general: crate::register::General,
}

impl RestrictedState {
    pub const SIZE: usize = crate::trap::TrapInfo::SIZE + crate::register::General::SIZE;
    pub const WORDS: usize = crate::trap::TrapInfo::WORDS + crate::register::General::WORDS;

    pub const fn empty() -> Self {
        Self {
            info: crate::trap::TrapInfo {
                thread: 0,
                kind: 0,
                pc: 0,
                successor: 0,
                detail: 0,
                address: 0,
                active_groups: 0,
            },
            general: crate::register::General {
                pc: 0,
                registers: [0; 32],
            },
        }
    }

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        bytes[..crate::trap::TrapInfo::SIZE].copy_from_slice(&self.info.encode());
        bytes[crate::trap::TrapInfo::SIZE..].copy_from_slice(&self.general.encode());
        bytes
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Option<Self> {
        let info = crate::trap::TrapInfo::decode(
            bytes[..crate::trap::TrapInfo::SIZE].try_into().unwrap(),
        )?;
        let general = crate::register::General::decode(
            bytes[crate::trap::TrapInfo::SIZE..].try_into().unwrap(),
        );
        Some(Self { info, general })
    }

    pub fn decode_words(words: &[u64; Self::WORDS]) -> Option<Self> {
        let info = crate::trap::TrapInfo::decode_words(
            words[..crate::trap::TrapInfo::WORDS].try_into().unwrap(),
        )?;
        let general = crate::register::General::decode_words(
            words[crate::trap::TrapInfo::WORDS..].try_into().unwrap(),
        );
        Some(Self { info, general })
    }
}
