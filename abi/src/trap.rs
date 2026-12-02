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

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Option<Self> {
        let word =
            |index: usize| u64::from_le_bytes(bytes[index * 8..index * 8 + 8].try_into().unwrap());
        let info = Self {
            thread: word(0),
            kind: word(1),
            pc: word(2),
            successor: word(3),
            detail: word(4),
            address: word(5),
            active_groups: word(6),
        };
        (info.kind <= Self::INTERRUPTED
            && info.active_groups & crate::register::GENERAL_ACTIVE != 0
            && info.active_groups
                & !(crate::register::GENERAL_ACTIVE | crate::register::FLOAT_ACTIVE)
                == 0)
            .then_some(info)
    }

    pub fn decode_words(words: &[u64; Self::WORDS]) -> Option<Self> {
        let word = |index: usize| u64::from_le(words[index]);
        let info = Self {
            thread: word(0),
            kind: word(1),
            pc: word(2),
            successor: word(3),
            detail: word(4),
            address: word(5),
            active_groups: word(6),
        };
        (info.kind <= Self::INTERRUPTED
            && info.active_groups & crate::register::GENERAL_ACTIVE != 0
            && info.active_groups
                & !(crate::register::GENERAL_ACTIVE | crate::register::FLOAT_ACTIVE)
                == 0)
            .then_some(info)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrapFrame {
    pub token: u64,
    pub info: TrapInfo,
    pub general: crate::register::General,
}

impl TrapFrame {
    pub const SIZE: usize = 8 + TrapInfo::SIZE + crate::register::General::SIZE;
    pub const WORDS: usize = 1 + TrapInfo::WORDS + crate::register::General::WORDS;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        bytes[..8].copy_from_slice(&self.token.to_le_bytes());
        bytes[8..8 + TrapInfo::SIZE].copy_from_slice(&self.info.encode());
        bytes[8 + TrapInfo::SIZE..].copy_from_slice(&self.general.encode());
        bytes
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Option<Self> {
        let token = u64::from_le_bytes(bytes[..8].try_into().unwrap());
        if token == 0 {
            return None;
        }
        let info = TrapInfo::decode(bytes[8..8 + TrapInfo::SIZE].try_into().unwrap())?;
        let general =
            crate::register::General::decode(bytes[8 + TrapInfo::SIZE..].try_into().unwrap());
        Some(Self {
            token,
            info,
            general,
        })
    }

    pub fn decode_words(words: &[u64; Self::WORDS]) -> Option<Self> {
        let token = u64::from_le(words[0]);
        if token == 0 {
            return None;
        }
        let info = TrapInfo::decode_words(words[1..1 + TrapInfo::WORDS].try_into().unwrap())?;
        let general = crate::register::General::decode_words(
            words[1 + TrapInfo::WORDS..].try_into().unwrap(),
        );
        Some(Self {
            token,
            info,
            general,
        })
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
