// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! System V message queue system calls and Linux ABI encoding.

use super::{
    Operation, Outcome,
    abi::{
        self, E2BIG, EACCES, EAGAIN, EFAULT, EIDRM, EINVAL, ENOENT, ENOMEM, ENOMSG, ENOSPC, EPERM,
        Errno, SyscallResult,
    },
};
use crate::{
    Services,
    process::{
        Process,
        sysv_msg::{DEFAULT_QUEUE_BYTES, MAX_MESSAGE, MAX_QUEUES, Message, Queue, QueueHandle},
    },
};
use alloc::{rc::Rc, vec::Vec};

// REFERENCE: https://man7.org/linux/man-pages/man2/msgctl.2.html
const IPC_CREAT: u32 = 0o1000;
const IPC_EXCL: u32 = 0o2000;
const IPC_NOWAIT: u32 = 0o4000;
const IPC_RMID: i32 = 0;
const IPC_SET: i32 = 1;
const IPC_STAT: i32 = 2;
const IPC_INFO: i32 = 3;
const IPC_64: i32 = 0x100;
const MSG_STAT: i32 = 11;
const MSG_INFO: i32 = 12;
const MSG_STAT_ANY: i32 = 13;

// REFERENCE: https://man7.org/linux/man-pages/man2/msgrcv.2.html
const MSG_NOERROR: u32 = 0o10000;
const MSG_EXCEPT: u32 = 0o20000;
const MSG_COPY: u32 = 0o40000;
const STAT_SIZE: usize = 120;

pub(super) fn dispatch<'a>(
    process: &Process<'a>,
    index: usize,
    services: &Services<'_>,
    number: usize,
    arguments: [usize; 6],
) -> Option<Outcome<'a>> {
    Some(match number {
        abi::MSGGET => Outcome::Complete(get(
            process,
            services,
            arguments[0] as i32,
            arguments[1] as u32,
        )),
        abi::MSGCTL => Outcome::Complete(control(process, services, arguments)),
        abi::MSGSND | abi::MSGRCV => {
            let pending = if number == abi::MSGSND {
                send(process, arguments)
            } else {
                receive(process, arguments)
            };
            let mut pending = match pending {
                Ok(operation) => operation,
                Err(error) => return Some(Outcome::Complete(Err(error))),
            };
            match pending.poll(process, services) {
                Some(result) => Outcome::Complete(result),
                None if crate::process::signal::delivery::next(process, index).is_some() => {
                    Outcome::Complete(Err(abi::EINTR))
                }
                None => Outcome::Pending(Operation::SysvMessage(pending)),
            }
        }
        _ => return None,
    })
}

fn timestamp(services: &Services<'_>) -> u64 {
    services.realtime.seconds() as u64
}

fn get(process: &Process<'_>, services: &Services<'_>, key: i32, flags: u32) -> SyscallResult {
    let mut table = process.namespace.sysv_messages.borrow_mut();
    let mode = (flags & 0o777) as u16;
    if key != 0
        && let Some(queue) = table.by_key(key)
    {
        if flags & (IPC_CREAT | IPC_EXCL) == (IPC_CREAT | IPC_EXCL) {
            return Err(abi::EEXIST);
        }
        let queue = queue.borrow();
        if !queue
            .permissions
            .permits(&process.credentials.effective(), mode)
        {
            return Err(EACCES);
        }
        return Ok(queue.permissions.id);
    }
    if key != 0 && flags & IPC_CREAT == 0 {
        return Err(ENOENT);
    }
    table
        .create(
            key,
            mode,
            process.credentials.euid,
            process.credentials.egid,
            timestamp(services),
        )
        .ok_or(ENOSPC)
}

fn control(process: &Process<'_>, services: &Services<'_>, arguments: [usize; 6]) -> SyscallResult {
    let [id, command, address, ..] = arguments;
    let id = usize::try_from(id as i32).map_err(|_| EINVAL)?;
    let command = command as i32 & !IPC_64;
    let mut table = process.namespace.sysv_messages.borrow_mut();
    if matches!(command, IPC_INFO | MSG_INFO) {
        let (queues, messages, bytes) = if command == MSG_INFO {
            table.usage()
        } else {
            (
                MAX_QUEUES * DEFAULT_QUEUE_BYTES / 1024,
                DEFAULT_QUEUE_BYTES,
                DEFAULT_QUEUE_BYTES,
            )
        };
        let mut data = [0; 32];
        for (index, value) in [
            queues,
            messages,
            MAX_MESSAGE,
            DEFAULT_QUEUE_BYTES,
            MAX_QUEUES,
            16,
            bytes,
        ]
        .into_iter()
        .enumerate()
        {
            put32(&mut data, index * 4, value.min(i32::MAX as usize) as u32);
        }
        data[28..30].copy_from_slice(&u16::MAX.to_le_bytes());
        write_guest(process, address, &data)?;
        return Ok(table.max_slot());
    }

    let queue = if matches!(command, MSG_STAT | MSG_STAT_ANY) {
        table.slot(id)
    } else {
        table.get(id)
    }
    .ok_or(EINVAL)?;
    let mut queue = queue.borrow_mut();
    match command {
        IPC_STAT | MSG_STAT | MSG_STAT_ANY => {
            if command != MSG_STAT_ANY
                && !queue
                    .permissions
                    .permits(&process.credentials.effective(), 0o444)
            {
                return Err(EACCES);
            }
            write_guest(process, address, &encode(&queue))?;
            Ok(if command == IPC_STAT {
                0
            } else {
                queue.permissions.id
            })
        }
        IPC_SET | IPC_RMID if !queue.permissions.administers(process.credentials.euid) => {
            Err(EPERM)
        }
        IPC_SET => set(process, services, &mut queue, address),
        IPC_RMID => {
            table.remove(&mut queue, &process.namespace.woken);
            Ok(0)
        }
        _ => Err(EINVAL),
    }
}

fn set(
    process: &Process<'_>,
    services: &Services<'_>,
    queue: &mut Queue,
    address: usize,
) -> SyscallResult {
    let mut data = [0; STAT_SIZE];
    process
        .address_space
        .read(address, &mut data)
        .map_err(|_| EFAULT)?;
    let uid = get32(&data, 4);
    let gid = get32(&data, 8);
    let limit = u64::from_le_bytes(data[88..96].try_into().unwrap()) as usize;
    if limit > DEFAULT_QUEUE_BYTES && process.credentials.euid != 0 {
        return Err(EPERM);
    }
    if uid == u32::MAX || gid == u32::MAX {
        return Err(EINVAL);
    }
    queue.permissions.uid = uid;
    queue.permissions.gid = gid;
    queue.permissions.mode = get32(&data, 20) as u16 & 0o777;
    queue.limit = limit;
    queue.changed = timestamp(services);
    queue.wake(&process.namespace.woken);
    Ok(0)
}

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/asm-generic/msgbuf.h?h=v6.12
fn encode(queue: &Queue) -> [u8; STAT_SIZE] {
    let mut data = [0; STAT_SIZE];
    for (index, value) in [
        queue.permissions.key as u32,
        queue.permissions.uid,
        queue.permissions.gid,
        queue.permissions.cuid,
        queue.permissions.cgid,
        u32::from(queue.permissions.mode),
    ]
    .into_iter()
    .enumerate()
    {
        put32(&mut data, index * 4, value);
    }
    data[24..26].copy_from_slice(&queue.permissions.sequence().to_le_bytes());
    for (index, value) in [
        queue.sent,
        queue.received,
        queue.changed,
        queue.bytes as u64,
        queue.messages.len() as u64,
        queue.limit as u64,
    ]
    .into_iter()
    .enumerate()
    {
        let offset = 48 + index * 8;
        data[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    put32(&mut data, 96, queue.sender as u32);
    put32(&mut data, 100, queue.receiver as u32);
    data
}

fn put32(data: &mut [u8], offset: usize, value: u32) {
    data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn get32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn write_guest(process: &Process<'_>, address: usize, data: &[u8]) -> Result<(), Errno> {
    process
        .address_space
        .write(address, data)
        .map_err(|_| EFAULT)
}

pub(super) struct Pending {
    queue: QueueHandle,
    waiter: Rc<()>,
    nowait: bool,
    action: Action,
}

enum Action {
    Send(Message),
    Receive {
        address: usize,
        length: usize,
        selector: Selector,
        truncate: bool,
    },
}

enum Selector {
    First,
    Exact(i64),
    Except(i64),
    Lowest(i64),
    Copy(usize),
}

impl Selector {
    fn find(&self, queue: &Queue) -> Option<usize> {
        let messages = &queue.messages;
        match *self {
            Self::First => (!messages.is_empty()).then_some(0),
            Self::Exact(kind) => messages.iter().position(|message| message.kind == kind),
            Self::Except(kind) => messages.iter().position(|message| message.kind != kind),
            Self::Lowest(limit) => messages
                .iter()
                .enumerate()
                .filter(|(_, message)| message.kind <= limit)
                .min_by_key(|(_, message)| message.kind)
                .map(|(index, _)| index),
            Self::Copy(index) => (index < messages.len()).then_some(index),
        }
    }
}

fn send(process: &Process<'_>, arguments: [usize; 6]) -> Result<Pending, Errno> {
    let [id, address, length, flags, ..] = arguments;
    if (id as i32) < 0 || length > MAX_MESSAGE {
        return Err(EINVAL);
    }
    let mut kind = [0; 8];
    process
        .address_space
        .read(address, &mut kind)
        .map_err(|_| EFAULT)?;
    let kind = i64::from_le_bytes(kind);
    if kind <= 0 {
        return Err(EINVAL);
    }
    let mut data = Vec::new();
    data.try_reserve_exact(length).map_err(|_| ENOMEM)?;
    data.resize(length, 0);
    if length != 0 {
        process
            .address_space
            .read(address.checked_add(8).ok_or(EFAULT)?, &mut data)
            .map_err(|_| EFAULT)?;
    }
    pending(
        process,
        id,
        flags as u32,
        Action::Send(Message { kind, data }),
    )
}

fn receive(process: &Process<'_>, arguments: [usize; 6]) -> Result<Pending, Errno> {
    let [id, address, length, kind, flags, ..] = arguments;
    if (id as i32) < 0 || length > isize::MAX as usize {
        return Err(EINVAL);
    }
    let flags = flags as u32;
    let kind = kind as i64;
    let selector = if flags & MSG_COPY != 0 {
        if flags & (IPC_NOWAIT | MSG_EXCEPT) != IPC_NOWAIT {
            return Err(EINVAL);
        }
        Selector::Copy(kind as usize)
    } else if kind == 0 {
        Selector::First
    } else if kind < 0 {
        Selector::Lowest(kind.saturating_abs())
    } else if flags & MSG_EXCEPT != 0 {
        Selector::Except(kind)
    } else {
        Selector::Exact(kind)
    };
    pending(
        process,
        id,
        flags,
        Action::Receive {
            address,
            length,
            selector,
            truncate: flags & MSG_NOERROR != 0,
        },
    )
}

fn pending(process: &Process<'_>, id: usize, flags: u32, action: Action) -> Result<Pending, Errno> {
    let queue = process
        .namespace
        .sysv_messages
        .borrow()
        .get(id as u32 as usize)
        .ok_or(EINVAL)?;
    Ok(Pending {
        queue,
        waiter: Rc::new(()),
        nowait: flags & IPC_NOWAIT != 0,
        action,
    })
}

impl Pending {
    pub fn poll(
        &mut self,
        process: &Process<'_>,
        services: &Services<'_>,
    ) -> Option<SyscallResult> {
        let mut queue = self.queue.borrow_mut();
        if queue.removed {
            return Some(Err(EIDRM));
        }
        let requested = match self.action {
            Action::Send(_) => 0o222,
            Action::Receive { .. } => 0o444,
        };
        if !queue
            .permissions
            .permits(&process.credentials.effective(), requested)
        {
            return Some(Err(EACCES));
        }
        match &mut self.action {
            Action::Send(message) => {
                let length = message.data.len();
                if queue.messages.len() < queue.limit
                    && length <= queue.limit.saturating_sub(queue.bytes)
                {
                    if queue.messages.try_reserve(1).is_err() {
                        return Some(Err(ENOMEM));
                    }
                    queue.messages.push_back(Message {
                        kind: message.kind,
                        data: core::mem::take(&mut message.data),
                    });
                    queue.bytes += length;
                    queue.sent = timestamp(services);
                    queue.sender = process.pid;
                    queue.wake(&process.namespace.woken);
                    return Some(Ok(0));
                }
                if self.nowait {
                    return Some(Err(EAGAIN));
                }
            }
            Action::Receive {
                address,
                length,
                selector,
                truncate,
            } => {
                if let Some(index) = selector.find(&queue) {
                    return Some(complete_receive(
                        process,
                        services,
                        &mut queue,
                        *address,
                        *length,
                        index,
                        *truncate,
                        matches!(selector, Selector::Copy(_)),
                    ));
                }
                if self.nowait {
                    return Some(Err(ENOMSG));
                }
            }
        }
        queue
            .wait(process.pid, &self.waiter)
            .err()
            .map(|_| Err(ENOMEM))
    }
}

#[allow(clippy::too_many_arguments)]
fn complete_receive(
    process: &Process<'_>,
    services: &Services<'_>,
    queue: &mut Queue,
    address: usize,
    length: usize,
    index: usize,
    truncate: bool,
    copy: bool,
) -> SyscallResult {
    let message = &queue.messages[index];
    if message.data.len() > length && !truncate {
        return Err(E2BIG);
    }
    if copy {
        return if message.data.len() > length {
            Err(EINVAL)
        } else {
            copy_message(process, address, length, message)
        };
    }
    let message = queue.messages.remove(index).unwrap();
    queue.bytes -= message.data.len();
    queue.received = timestamp(services);
    queue.receiver = process.pid;
    queue.wake(&process.namespace.woken);
    copy_message(process, address, length, &message)
}

fn copy_message(
    process: &Process<'_>,
    address: usize,
    length: usize,
    message: &Message,
) -> SyscallResult {
    write_guest(process, address, &message.kind.to_le_bytes())?;
    let count = length.min(message.data.len());
    if count != 0 {
        write_guest(
            process,
            address.checked_add(8).ok_or(EFAULT)?,
            &message.data[..count],
        )?;
    }
    Ok(count)
}
