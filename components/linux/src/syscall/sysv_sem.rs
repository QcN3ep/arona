// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! System V semaphore control and atomic operation vectors.

use super::{
    Operation, Outcome,
    abi::{
        self, E2BIG, EACCES, EAGAIN, EFAULT, EFBIG, EIDRM, EINVAL, ENOENT, ENOMEM, ENOSPC, EPERM,
        ERANGE, Errno, SyscallResult,
    },
    wait::{self, Deadline},
};
use crate::process::{
    Process,
    sysv_ipc::{MAX_IDS, Object},
    sysv_sem::{
        Blocked, MAX_ADJUSTMENT, MAX_OPERATIONS, MAX_PER_SET, MAX_VALUE, Semaphore, Set, Table,
    },
};
use alloc::{rc::Rc, vec::Vec};
use core::cell::Cell;
use runtime::ipc::WaitItem;

// REFERENCE: https://man7.org/linux/man-pages/man2/semctl.2.html
const IPC_CREAT: u32 = 0o1000;
const IPC_EXCL: u32 = 0o2000;
const IPC_NOWAIT: u16 = 0o4000;
const SEM_UNDO: u16 = 0x1000;
const IPC_RMID: i32 = 0;
const IPC_SET: i32 = 1;
const IPC_STAT: i32 = 2;
const IPC_INFO: i32 = 3;
const IPC_64: i32 = 0x100;
const GETPID: i32 = 11;
const GETVAL: i32 = 12;
const GETALL: i32 = 13;
const GETNCNT: i32 = 14;
const GETZCNT: i32 = 15;
const SETVAL: i32 = 16;
const SETALL: i32 = 17;
const SEM_STAT: i32 = 18;
const SEM_INFO: i32 = 19;
const SEM_STAT_ANY: i32 = 20;
const STAT_SIZE: usize = 88;
const MAX_TOTAL: usize = MAX_IDS * MAX_PER_SET;

pub(super) fn dispatch<'a>(
    process: &Process<'a>,
    index: usize,
    number: usize,
    arguments: [usize; 6],
) -> Option<Outcome<'a>> {
    Some(match number {
        abi::SEMGET => Outcome::Complete(get(process, arguments)),
        abi::SEMCTL => Outcome::Complete(control(process, arguments)),
        abi::SEMOP | abi::SEMTIMEDOP => {
            let mut pending = match build(process, arguments, number == abi::SEMTIMEDOP) {
                Ok(operation) => operation,
                Err(error) => return Some(Outcome::Complete(Err(error))),
            };
            match pending.poll(process) {
                Some(result) => Outcome::Complete(result),
                None if crate::process::signal::delivery::next(process, index).is_some() => {
                    Outcome::Complete(Err(abi::EINTR))
                }
                None => Outcome::Pending(Operation::SysvSemaphore(pending)),
            }
        }
        _ => return None,
    })
}

fn get(process: &Process<'_>, [key, count, flags, ..]: [usize; 6]) -> SyscallResult {
    let key = key as i32;
    let count = count as u32 as usize;
    let flags = flags as u32;
    let mode = (flags & 0o777) as u16;
    if count > MAX_PER_SET {
        return Err(EINVAL);
    }
    let mut table = process.namespace.sysv_semaphores.borrow_mut();
    if key != 0
        && let Some(set) = table.ids.by_key(key)
    {
        if flags & (IPC_CREAT | IPC_EXCL) == (IPC_CREAT | IPC_EXCL) {
            return Err(abi::EEXIST);
        }
        let set = set.borrow();
        if !set
            .permissions
            .permits(&process.credentials.effective(), mode)
        {
            return Err(EACCES);
        }
        if count > set.semaphores.len() {
            return Err(EINVAL);
        }
        return Ok(set.permissions.id);
    }
    if key != 0 && flags & IPC_CREAT == 0 {
        return Err(ENOENT);
    }
    if count == 0 {
        return Err(EINVAL);
    }
    if count > MAX_TOTAL - table.count || table.ids.objects().len() == MAX_IDS {
        return Err(ENOSPC);
    }
    let mut semaphores = Vec::new();
    semaphores.try_reserve_exact(count).map_err(|_| ENOMEM)?;
    semaphores.resize(count, Semaphore { value: 0, pid: 0 });
    table
        .create(
            key,
            mode,
            process.credentials.euid,
            process.credentials.egid,
            semaphores,
        )
        .ok_or(ENOSPC)
}

fn control(process: &Process<'_>, [id, index, command, argument, ..]: [usize; 6]) -> SyscallResult {
    let id = usize::try_from(id as i32).map_err(|_| EINVAL)?;
    let index = index as u32 as usize;
    let command = command as i32 & !IPC_64;
    let mut table = process.namespace.sysv_semaphores.borrow_mut();
    if matches!(command, IPC_INFO | SEM_INFO) {
        return info(process, &table, argument, command == SEM_INFO);
    }
    let set = if matches!(command, SEM_STAT | SEM_STAT_ANY) {
        table.ids.slot(id)
    } else {
        table.ids.get(id)
    }
    .ok_or(EINVAL)?;
    let mut set = set.borrow_mut();
    let identity = process.credentials.effective();
    match command {
        IPC_SET | IPC_RMID if !set.permissions.administers(identity.uid) => return Err(EPERM),
        IPC_SET | IPC_RMID | SEM_STAT_ANY => {}
        SETVAL | SETALL if !set.permissions.permits(&identity, 0o222) => return Err(EACCES),
        SETVAL | SETALL => {}
        _ if !set.permissions.permits(&identity, 0o444) => return Err(EACCES),
        _ => {}
    }
    match command {
        IPC_STAT | SEM_STAT | SEM_STAT_ANY => {
            put(process, argument, &encode(&set))?;
            Ok(if command == IPC_STAT {
                0
            } else {
                set.permissions.id
            })
        }
        IPC_SET => update_permissions(process, &mut table, &mut set, argument),
        IPC_RMID => {
            table.remove(&mut set, &process.namespace.woken);
            Ok(0)
        }
        GETALL => get_all(process, &set, argument),
        SETALL => set_all(process, &mut table, &mut set, argument),
        GETVAL | GETPID | GETNCNT | GETZCNT | SETVAL => {
            single(process, &mut table, &mut set, index, command, argument)
        }
        _ => Err(EINVAL),
    }
}

fn single(
    process: &Process<'_>,
    table: &mut Table,
    set: &mut Set,
    index: usize,
    command: i32,
    argument: usize,
) -> SyscallResult {
    let semaphore = set.semaphores.get_mut(index).ok_or(EINVAL)?;
    match command {
        GETVAL => Ok(semaphore.value as usize),
        GETPID => Ok(semaphore.pid),
        GETNCNT => Ok(set.wait_count(index, false)),
        GETZCNT => Ok(set.wait_count(index, true)),
        SETVAL => {
            let value = argument as i32;
            if !(0..=MAX_VALUE).contains(&value) {
                return Err(ERANGE);
            }
            semaphore.value = value;
            semaphore.pid = process.pid;
            table.clear_undo(set.permissions.id, Some(index));
            set.changed = table.now();
            set.wake(&process.namespace.woken);
            Ok(0)
        }
        _ => unreachable!(),
    }
}

fn info(process: &Process<'_>, table: &Table, address: usize, usage: bool) -> SyscallResult {
    let (sets, semaphores) = if usage {
        (table.ids.objects().len(), table.count)
    } else {
        (20, MAX_ADJUSTMENT as usize)
    };
    let mut data = [0; 40];
    for (part, value) in data.chunks_exact_mut(4).zip([
        MAX_TOTAL,
        MAX_IDS,
        MAX_TOTAL,
        MAX_TOTAL,
        MAX_PER_SET,
        MAX_OPERATIONS,
        MAX_OPERATIONS,
        sets,
        MAX_VALUE as usize,
        semaphores,
    ]) {
        part.copy_from_slice(&(value as u32).to_le_bytes());
    }
    put(process, address, &data)?;
    Ok(table.ids.max_slot())
}

fn update_permissions(
    process: &Process<'_>,
    table: &mut Table,
    set: &mut Set,
    address: usize,
) -> SyscallResult {
    let mut data = [0; STAT_SIZE];
    process
        .address_space
        .read(address, &mut data)
        .map_err(|_| EFAULT)?;
    let uid = u32::from_le_bytes(data[4..8].try_into().unwrap());
    let gid = u32::from_le_bytes(data[8..12].try_into().unwrap());
    if uid == u32::MAX || gid == u32::MAX {
        return Err(EINVAL);
    }
    set.permissions.uid = uid;
    set.permissions.gid = gid;
    set.permissions.mode = u16::from_le_bytes(data[20..22].try_into().unwrap()) & 0o777;
    set.changed = table.now();
    set.wake(&process.namespace.woken);
    Ok(0)
}

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/asm-generic/sembuf.h?h=v6.12
fn encode(set: &Set) -> [u8; STAT_SIZE] {
    let mut data = [0; STAT_SIZE];
    let permissions = &set.permissions;
    for (part, value) in data[..24].chunks_exact_mut(4).zip([
        permissions.key as u32,
        permissions.uid,
        permissions.gid,
        permissions.cuid,
        permissions.cgid,
        u32::from(permissions.mode),
    ]) {
        part.copy_from_slice(&value.to_le_bytes());
    }
    data[24..26].copy_from_slice(&permissions.sequence().to_le_bytes());
    data[48..56].copy_from_slice(&set.operated.to_le_bytes());
    data[56..64].copy_from_slice(&set.changed.to_le_bytes());
    data[64..72].copy_from_slice(&(set.semaphores.len() as u64).to_le_bytes());
    data
}

fn put(process: &Process<'_>, address: usize, data: &[u8]) -> Result<(), Errno> {
    process
        .address_space
        .write(address, data)
        .map_err(|_| EFAULT)
}

fn bytes(length: usize) -> Result<Vec<u8>, Errno> {
    let mut data = Vec::new();
    data.try_reserve_exact(length).map_err(|_| ENOMEM)?;
    data.resize(length, 0);
    Ok(data)
}

fn get_all(process: &Process<'_>, set: &Set, address: usize) -> SyscallResult {
    let mut data = bytes(set.semaphores.len() * 2)?;
    for (part, semaphore) in data.chunks_exact_mut(2).zip(&set.semaphores) {
        part.copy_from_slice(&(semaphore.value as u16).to_le_bytes());
    }
    put(process, address, &data)?;
    Ok(0)
}

fn set_all(
    process: &Process<'_>,
    table: &mut Table,
    set: &mut Set,
    address: usize,
) -> SyscallResult {
    let mut data = bytes(set.semaphores.len() * 2)?;
    process
        .address_space
        .read(address, &mut data)
        .map_err(|_| EFAULT)?;
    let values = data
        .chunks_exact(2)
        .map(|part| u16::from_le_bytes(part.try_into().unwrap()));
    if values.clone().any(|value| i32::from(value) > MAX_VALUE) {
        return Err(ERANGE);
    }
    for (semaphore, value) in set.semaphores.iter_mut().zip(values) {
        semaphore.value = i32::from(value);
        semaphore.pid = process.pid;
    }
    table.clear_undo(set.permissions.id, None);
    set.changed = table.now();
    set.wake(&process.namespace.woken);
    Ok(0)
}

pub(super) struct Pending {
    set: Object<Set>,
    actions: Vec<Action>,
    updates: Vec<Update>,
    change_values: bool,
    blocked: Rc<Cell<Blocked>>,
    deadline: Deadline,
}

struct Action {
    index: usize,
    delta: i32,
    flags: u16,
}

struct Update {
    index: usize,
    value: i32,
    undo: Option<i32>,
}

fn build(
    process: &Process<'_>,
    [id, pointer, count, timeout, ..]: [usize; 6],
    timed: bool,
) -> Result<Pending, Errno> {
    let id = usize::try_from(id as i32).map_err(|_| EINVAL)?;
    let count = count as u32 as usize;
    if count == 0 {
        return Err(EINVAL);
    }
    if count > MAX_OPERATIONS {
        return Err(E2BIG);
    }
    let mut data = [0; MAX_OPERATIONS * 6];
    let data = &mut data[..count * 6];
    process
        .address_space
        .read(pointer, data)
        .map_err(|_| EFAULT)?;
    let duration = if timed {
        wait::duration(process, timeout)?
    } else {
        None
    };
    let set = process
        .namespace
        .sysv_semaphores
        .borrow()
        .ids
        .get(id)
        .ok_or(EINVAL)?;
    let mut actions = Vec::new();
    let mut updates = Vec::new();
    actions.try_reserve_exact(count).map_err(|_| ENOMEM)?;
    updates.try_reserve_exact(count).map_err(|_| ENOMEM)?;
    let semaphores = set.borrow().semaphores.len();
    for record in data.chunks_exact(6) {
        let index = usize::from(u16::from_le_bytes(record[..2].try_into().unwrap()));
        if index >= semaphores {
            return Err(EFBIG);
        }
        actions.push(Action {
            index,
            delta: i32::from(i16::from_le_bytes(record[2..4].try_into().unwrap())),
            flags: u16::from_le_bytes(record[4..6].try_into().unwrap()),
        });
    }
    let change_values = actions.iter().any(|action| action.delta != 0);
    Ok(Pending {
        set,
        actions,
        updates,
        change_values,
        blocked: Rc::new(Cell::new(Blocked {
            index: 0,
            zero: false,
        })),
        deadline: Deadline::new(process.supervisor, duration)?,
    })
}

impl Pending {
    pub fn waits<'b>(&'b self, items: &mut Vec<WaitItem<'b>>) {
        self.deadline.waits(items);
    }

    pub fn deadline(&self) -> Option<u64> {
        self.deadline.deadline()
    }

    pub fn poll(&mut self, process: &Process<'_>) -> Option<SyscallResult> {
        let mut table = process.namespace.sysv_semaphores.borrow_mut();
        let mut set = self.set.borrow_mut();
        if set.removed {
            return Some(Err(EIDRM));
        }
        let access = if self.change_values { 0o222 } else { 0o444 };
        if !set
            .permissions
            .permits(&process.credentials.effective(), access)
        {
            return Some(Err(EACCES));
        }

        match prepare(&table, &set, process.pid, &self.actions, &mut self.updates) {
            Err(error) => return Some(Err(error)),
            Ok(Some(blocked)) => {
                match self.deadline.expired() {
                    Ok(false) => {}
                    Ok(true) => return Some(Err(EAGAIN)),
                    Err(error) => return Some(Err(error)),
                }
                self.blocked.set(blocked);
                return set
                    .wait(process.pid, &self.blocked)
                    .err()
                    .map(|_| Err(ENOMEM));
            }
            Ok(None) => {}
        }

        for update in self.updates.drain(..) {
            let semaphore = &mut set.semaphores[update.index];
            semaphore.value = update.value;
            semaphore.pid = process.pid;
            if let Some(adjustment) = update.undo {
                table.set_adjustment(process.pid, set.permissions.id, update.index, adjustment);
            }
        }
        set.operated = table.now();
        if self.change_values {
            set.wake(&process.namespace.woken);
        }
        Some(Ok(0))
    }
}

/// Stage operations without changing values or undo state. Repeated indices observe prior
/// actions from the same vector, including zero tests and range checks.
fn prepare(
    table: &Table,
    set: &Set,
    pid: usize,
    actions: &[Action],
    updates: &mut Vec<Update>,
) -> Result<Option<Blocked>, Errno> {
    updates.clear();
    for action in actions {
        let index = action.index;
        let position = updates.iter().position(|update| update.index == index);
        let update = if let Some(position) = position {
            &mut updates[position]
        } else {
            updates.push(Update {
                index,
                value: set.semaphores[index].value,
                undo: None,
            });
            updates.last_mut().unwrap()
        };
        let value = update.value + action.delta;
        if value < 0 || action.delta == 0 && value != 0 {
            return if action.flags & IPC_NOWAIT != 0 {
                Err(EAGAIN)
            } else {
                Ok(Some(Blocked {
                    index,
                    zero: action.delta == 0,
                }))
            };
        }
        if value > MAX_VALUE {
            return Err(ERANGE);
        }
        update.value = value;
        if action.flags & SEM_UNDO != 0 {
            let adjustment = update
                .undo
                .unwrap_or_else(|| table.adjustment(pid, set.permissions.id, index))
                - action.delta;
            if !(-MAX_ADJUSTMENT - 1..=MAX_ADJUSTMENT).contains(&adjustment) {
                return Err(ERANGE);
            }
            update.undo = Some(adjustment);
        }
    }
    Ok(None)
}
