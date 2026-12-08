// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Signal dispositions, pending delivery queue, and thread signal state.

pub(crate) mod delivery;
pub(crate) mod frame;

use crate::syscall::abi::{EAGAIN, ENOMEM, Errno};
use alloc::{
    collections::{BTreeMap, VecDeque},
    rc::Rc,
    vec::Vec,
};
use core::cell::{Cell, RefCell};

pub const TIMER: i32 = -2;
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

#[derive(Clone, Default)]
pub(crate) struct Charges(Rc<RefCell<BTreeMap<u32, u64>>>);

pub(crate) struct Charge {
    charges: Charges,
    uid: u32,
}

impl Charges {
    pub fn count(&self, uid: u32) -> u64 {
        self.0.borrow().get(&uid).copied().unwrap_or(0)
    }

    pub fn acquire(&self, uid: u32, limit: u64) -> Result<Charge, Errno> {
        let mut counts = self.0.borrow_mut();
        let count = counts.entry(uid).or_default();
        if *count >= limit {
            if *count == 0 {
                counts.remove(&uid);
            }
            return Err(EAGAIN);
        }
        *count += 1;
        Ok(Charge {
            charges: self.clone(),
            uid,
        })
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        let mut counts = self.charges.0.borrow_mut();
        let count = counts.get_mut(&self.uid).unwrap();
        *count -= 1;
        if *count == 0 {
            counts.remove(&self.uid);
        }
    }
}

struct Queued {
    info: Info,
    timer: Option<Rc<Cell<i32>>>,
    _charge: Option<Charge>,
}

#[derive(Default)]
pub struct Queue {
    standard: [Option<Queued>; 31],
    queued: VecDeque<Queued>,
    fallback: [Option<Info>; 32],
    // Bits track occupied standard and fallback slots. Queued entries can share a signal number.
    slots: u64,
    epoch: u64,
    bits: u64,
}

impl Queue {
    pub fn push(&mut self, info: Info) -> Result<(), Errno> {
        self.push_entry(info, None)
    }

    pub fn push_limited(
        &mut self,
        info: Info,
        charge: impl FnOnce() -> Result<Charge, Errno>,
        require_payload: bool,
    ) -> Result<(), Errno> {
        if info.number < 32 && self.standard[usize::from(info.number) - 1].is_some() {
            return Ok(());
        }
        match charge() {
            Ok(charge) => self.push_entry(info, Some(charge)),
            Err(error) if require_payload => Err(error),
            Err(_) => {
                // Linux still records that the signal is pending when it cannot retain siginfo.
                let info = Info {
                    code: 0,
                    sender: 0,
                    uid: 0,
                    address: 0,
                    value: 0,
                    ..info
                };
                if info.number < 32 {
                    self.push_entry(info, None)?;
                } else {
                    self.fallback[usize::from(info.number) - 32].get_or_insert(info);
                    self.slots |= bit(info.number);
                    self.epoch = self.epoch.wrapping_add(1);
                }
                Ok(())
            }
        }
    }

    fn push_entry(&mut self, info: Info, charge: Option<Charge>) -> Result<(), Errno> {
        let entry = Queued {
            info,
            timer: None,
            _charge: charge,
        };
        if info.number < 32 {
            self.standard[usize::from(info.number) - 1].get_or_insert(entry);
            self.slots |= bit(info.number);
        } else {
            self.queued.try_reserve(1).map_err(|_| ENOMEM)?;
            self.queued.push_back(entry);
        }
        self.bits |= bit(info.number);
        self.epoch = self.epoch.wrapping_add(1);
        Ok(())
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn first(&self, mask: u64) -> Option<Info> {
        if self.slots & mask == 0 && self.queued.is_empty() {
            return None;
        }
        self.standard
            .iter()
            .flatten()
            .chain(self.queued.iter())
            .map(|entry| &entry.info)
            .chain(self.fallback.iter().flatten())
            .filter(|info| mask & bit(info.number) != 0)
            .min_by_key(|info| info.number)
            .copied()
    }
    pub fn mask(&self) -> u64 {
        self.queued
            .iter()
            .fold(self.slots, |mask, entry| mask | bit(entry.info.number))
    }
    pub fn take(&mut self, mask: u64) -> Option<Info> {
        let info = self.first(mask)?;
        if info.number < 32
            && let Some(info) = self.standard[usize::from(info.number) - 1].take()
        {
            self.slots &= !bit(info.info.number);
            return Some(info.info);
        }
        let Some(index) = self
            .queued
            .iter()
            .position(|entry| entry.info.number == info.number)
        else {
            let fallback = self
                .fallback
                .get_mut(usize::from(info.number).wrapping_sub(32))?
                .take();
            self.slots &= !bit(info.number);
            return fallback;
        };
        let entry = self.queued.remove(index)?;
        if let Some(timer) = entry.timer {
            timer.set(entry.info.uid as i32);
        }
        Some(entry.info)
    }

    pub fn discard(&mut self, number: u8) {
        if number < 32 {
            self.standard[usize::from(number) - 1] = None;
        } else {
            self.fallback[usize::from(number) - 32] = None;
        }
        self.slots &= !bit(number);
        self.bits &= !bit(number);
        self.queued.retain(|entry| entry.info.number != number);
    }

    pub fn push_timer(&mut self, info: Info, timer: &Rc<Cell<i32>>) -> Result<bool, Errno> {
        if let Some(entry) = self
            .queued
            .iter_mut()
            .find(|entry| same_timer(entry, timer))
        {
            entry.info.uid = entry
                .info
                .uid
                .saturating_add(info.uid + 1)
                .min(i32::MAX as u32);
            return Ok(false);
        }
        self.queued.try_reserve(1).map_err(|_| ENOMEM)?;
        self.queued.push_back(Queued {
            info,
            timer: Some(Rc::clone(timer)),
            _charge: None,
        });
        self.epoch = self.epoch.wrapping_add(1);
        Ok(true)
    }

    pub fn discard_timer(&mut self, timer: &Rc<Cell<i32>>) {
        self.queued.retain(|entry| !same_timer(entry, timer));
    }
}

fn same_timer(entry: &Queued, timer: &Rc<Cell<i32>>) -> bool {
    entry
        .timer
        .as_ref()
        .is_some_and(|owner| Rc::ptr_eq(owner, timer))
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
