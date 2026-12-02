// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Signal dispositions, pending delivery queue, and thread signal state.

pub(crate) mod delivery;
pub(crate) mod frame;

use crate::syscall::abi::{ENOMEM, Errno};
use alloc::{collections::VecDeque, vec::Vec};

pub const KILL: u8 = 9;
pub const ALRM: u8 = 14;
pub const CONT: u8 = 18;
pub const STOP: u8 = 19;
pub const VTALRM: u8 = 26;
pub const PROF: u8 = 27;
pub const NOCLDSTOP: usize = 1;
pub const NOCLDWAIT: usize = 2;
pub const SIGINFO: usize = 4;
pub const RESTART: usize = 0x10000000;
pub const NODEFER: usize = 0x40000000;
pub const RESETHAND: usize = 0x80000000;
pub const ONSTACK: usize = 0x08000000;
// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/asm-generic/signal-defs.h?h=v6.12
pub const EXPOSE_TAGBITS: usize = 0x800;
pub const UNBLOCKABLE: u64 = bit(KILL) | bit(STOP);

/// Bits `rt_sigaction` keeps from `sa_flags`.
///
/// Linux clears every other bit instead of failing, which lets userspace probe
/// for flags it does not know. `SA_RESTORER` is absent because these
/// architectures do not define it and use the kernel-provided trampoline.
// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/linux/signal_types.h?h=v6.12
pub const FLAGS: usize =
    NOCLDSTOP | NOCLDWAIT | SIGINFO | ONSTACK | RESTART | NODEFER | RESETHAND | EXPOSE_TAGBITS;

#[derive(Clone, Copy, Default)]
pub struct Action {
    pub handler: usize,
    pub flags: usize,
    pub mask: u64,
}

#[derive(Clone, Copy)]
pub struct Info {
    pub number: u8,
    pub code: i32,
    pub sender: usize,
    pub uid: u32,
    pub address: usize,
    pub value: u64,
}

impl Info {
    pub fn encode(self) -> [u8; 128] {
        let mut bytes = [0; 128];
        bytes[..4].copy_from_slice(&u32::from(self.number).to_le_bytes());
        bytes[8..12].copy_from_slice(&self.code.to_le_bytes());
        if self.code > 0 && matches!(self.number, 4 | 5 | 7 | 8 | 11) {
            bytes[16..24].copy_from_slice(&(self.address as u64).to_le_bytes());
        } else {
            bytes[16..20].copy_from_slice(&(self.sender as u32).to_le_bytes());
            bytes[20..24].copy_from_slice(&self.uid.to_le_bytes());
            bytes[24..32].copy_from_slice(&self.value.to_le_bytes());
        }
        bytes
    }
}

#[derive(Clone, Copy)]
pub struct AltStack {
    pub address: usize,
    pub size: usize,
    pub disabled: bool,
}

impl Default for AltStack {
    fn default() -> Self {
        Self {
            address: 0,
            size: 0,
            disabled: true,
        }
    }
}

impl AltStack {
    pub fn contains(&self, address: usize) -> bool {
        !self.disabled && address >= self.address && address - self.address < self.size
    }
}

#[derive(Default)]
pub struct Queue {
    standard: [Option<Info>; 31],
    realtime: VecDeque<Info>,
    epoch: u64,
    bits: u64,
}

impl Queue {
    pub fn push(&mut self, info: Info) -> Result<(), Errno> {
        if info.number < 32 {
            self.standard[usize::from(info.number) - 1].get_or_insert(info);
        } else {
            self.realtime.try_reserve(1).map_err(|_| ENOMEM)?;
            self.realtime.push_back(info);
        }
        self.bits |= bit(info.number);
        self.epoch = self.epoch.wrapping_add(1);
        Ok(())
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn first(&self, mask: u64) -> Option<Info> {
        let active = self.bits & mask;
        if active == 0 {
            return None;
        }
        let standard_active = active & ((1u64 << 31) - 1);
        if standard_active != 0 {
            let idx = standard_active.trailing_zeros() as usize;
            return self.standard[idx];
        }
        self.realtime
            .iter()
            .filter(|info| mask & bit(info.number) != 0)
            .min_by_key(|info| info.number)
            .copied()
    }
    pub fn mask(&self) -> u64 {
        self.bits
    }
    pub fn take(&mut self, mask: u64) -> Option<Info> {
        let info = self.first(mask)?;
        if info.number < 32 {
            let res = self.standard[usize::from(info.number) - 1].take();
            self.bits &= !bit(info.number);
            res
        } else {
            let index = self
                .realtime
                .iter()
                .position(|pending| pending.number == info.number)?;
            let res = self.realtime.remove(index);
            if !self.realtime.iter().any(|p| p.number == info.number) {
                self.bits &= !bit(info.number);
            }
            res
        }
    }
    pub fn discard(&mut self, number: u8) {
        if number < 32 {
            self.standard[usize::from(number) - 1] = None;
        } else {
            self.realtime.retain(|info| info.number != number);
        }
        self.bits &= !bit(number);
    }
}

pub struct Signals {
    pub actions: [Action; 64],
    pub pending: Queue,
    pub stopped: bool,
}

impl Default for Signals {
    fn default() -> Self {
        Self {
            actions: [Action::default(); 64],
            pending: Queue::default(),
            stopped: false,
        }
    }
}

impl Signals {
    pub fn fork(&self) -> Self {
        Self {
            actions: self.actions,
            ..Self::default()
        }
    }
    pub fn exec(&mut self) {
        for action in &mut self.actions {
            if action.handler != 1 {
                *action = Action::default();
            }
        }
        self.stopped = false;
    }
}

#[derive(Default)]
pub struct ThreadSignals {
    pub mask: u64,
    pub pending: Queue,
    pub altstack: AltStack,
    pub suspended_mask: Option<u64>,
    pub(crate) restart: Option<crate::syscall::Restart>,
    pub(crate) restart_frames: Vec<(usize, crate::syscall::Restart)>,
}

pub const fn bit(number: u8) -> u64 {
    1 << (number - 1)
}
pub fn ignored(number: u8, action: Action) -> bool {
    action.handler == 1 || action.handler == 0 && matches!(number, 17 | CONT | 23 | 28)
}
