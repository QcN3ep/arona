// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TrapInfo {
    pub thread: u64,
    pub kind: u64,
    pub pc: u64,
    pub successor: u64,
    pub detail: u64,
    pub address: u64,
    /// Initialized register group bits; See register::{GENERAL_ACTIVE, FLOAT_ACTIVE}.
    pub active_groups: u64,
}

impl TrapInfo {
    pub const SYSCALL: u64 = 0;
    pub const PAGE_FAULT: u64 = 1;
    pub const ILLEGAL_INSTRUCTION: u64 = 2;
    pub const EXCEPTION: u64 = 3;
    pub const INTERRUPTED: u64 = 4;
    pub const SIZE: usize = 56;
    pub const WORDS: usize = 7;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        for (chunk, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip([
            self.thread,
            self.kind,
            self.pc,
            self.successor,
            self.detail,
            self.address,
            self.active_groups,
        ]) {
            chunk.copy_from_slice(&word.to_le_bytes());
        }
        bytes
    }

    fn from_words(words: [u64; Self::WORDS]) -> Option<Self> {
        let info = Self {
            thread: words[0],
            kind: words[1],
            pc: words[2],
            successor: words[3],
            detail: words[4],
            address: words[5],
            active_groups: words[6],
        };
        (info.kind <= Self::INTERRUPTED
            && info.active_groups & crate::register::GENERAL_ACTIVE != 0
            && info.active_groups
                & !(crate::register::GENERAL_ACTIVE | crate::register::FLOAT_ACTIVE)
                == 0)
            .then_some(info)
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Option<Self> {
        let mut words = [0u64; Self::WORDS];
        for (word, chunk) in words.iter_mut().zip(bytes.as_chunks::<8>().0) {
            *word = u64::from_le_bytes(*chunk);
        }
        Self::from_words(words)
    }

    pub fn decode_words(words: &[u64; Self::WORDS]) -> Option<Self> {
        Self::from_words(words.map(u64::from_le))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u64)]
pub enum FaultAccess {
    Read = 0,
    Write = 1,
    Execute = 2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u64)]
pub enum ExceptionClass {
    MisalignedAddress = 0,
    AccessFault = 1,
    BoundsCheck = 2,
    Breakpoint = 3,
    Arithmetic = 4,
    Privilege = 5,
    Unknown = 6,
}

impl ExceptionClass {
    /// Decodes one defined exception class.
    pub const fn from_raw(value: u64) -> Option<Self> {
        Some(match value {
            0 => Self::MisalignedAddress,
            1 => Self::AccessFault,
            2 => Self::BoundsCheck,
            3 => Self::Breakpoint,
            4 => Self::Arithmetic,
            5 => Self::Privilege,
            6 => Self::Unknown,
            _ => return None,
        })
    }
}
