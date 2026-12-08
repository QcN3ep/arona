// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Child process exit waiting and reclamation.

use crate::{
    file::{O_NONBLOCK, OpenFileDescription},
    process::{Process, namespace::ChildChange, pidfd::Pidfd},
    syscall::{
        Operation, Outcome,
        abi::{self, EAGAIN, EBADF, ECHILD, EFAULT, EINVAL, SyscallResult},
    },
};
use alloc::rc::Rc;

pub(in crate::syscall) struct Pending {
    selector: Selector,
    output: usize,
    usage: usize,
    options: u32,
    info: bool,
}

const WALL: u32 = 0x4000_0000;
const WCLONE: u32 = 0x8000_0000;

#[derive(Clone, Copy)]
enum Event {
    Exit(crate::ExitStatus),
    Change(ChildChange),
    None,
}

enum Selector {
    All,
    Pid(usize),
    Group(usize),
    Pidfd {
        target: Rc<Pidfd>,
        nonblocking: bool,
    },
}

// REFERENCE: https://man7.org/linux/man-pages/man2/wait.2.html
pub(super) fn start<'a>(process: &Process<'a>, number: usize, args: [usize; 6]) -> Outcome<'a> {
    let result = (|| {
        let info = number == abi::WAITID;
        let options = if info { args[3] } else { args[2] } as u32;
        let supported = if info {
            1 | 2 | 4 | 8 | 0x1000000
        } else {
            1 | 2 | 8
        };
        if options & !(supported | WALL | WCLONE) != 0 || info && options & (2 | 4 | 8) == 0 {
            return Err(EINVAL);
        }
        let (selector, output, usage) = if info {
            let id = args[1] as i32;
            let selector = match args[0] as u32 {
                0 => Selector::All,
                1 if id > 0 => Selector::Pid(id as usize),
                2 if id >= 0 => Selector::Group(if id == 0 {
                    process.namespace.group(process.pid)
                } else {
                    id as usize
                }),
                3 if id >= 0 => {
                    let description = &process.files.get(id as usize).ok_or(EBADF)?.description;
                    let OpenFileDescription::Pidfd { target, flags } = description.as_ref() else {
                        return Err(EBADF);
                    };
                    Selector::Pidfd {
                        target: Rc::clone(target),
                        nonblocking: flags.get() & O_NONBLOCK != 0,
                    }
                }
                _ => return Err(EINVAL),
            };
            (selector, args[2], args[4])
        } else {
            let selector = match args[0] as i32 {
                i32::MIN => return Err(abi::ESRCH),
                -1 => Selector::All,
                0 => Selector::Group(process.namespace.group(process.pid)),
                pid if pid > 0 => Selector::Pid(pid as usize),
                group => Selector::Group(group.unsigned_abs() as usize),
            };
            (selector, args[1], args[3])
        };
        Ok(Pending {
            selector,
            output,
            usage,
            options,
            info,
        })
    })();
    match result {
        Ok(pending) => Outcome::Pending(Operation::WaitChild(pending)),
        Err(error) => Outcome::Complete(Err(error)),
    }
}

impl Pending {
    pub fn poll(&self, process: &Process<'_>) -> Option<SyscallResult> {
        let records = process.namespace.processes.borrow();
        let mut child = false;
        let mut dead = None;
        for (&pid, record) in records.iter() {
            let matches = match &self.selector {
                Selector::All => true,
                Selector::Pid(target) => *target == pid,
                Selector::Group(group) => *group == record.group,
                Selector::Pidfd { target, .. } => {
                    target.pid == pid
                        && record
                            .pidfd
                            .as_ref()
                            .is_some_and(|current| Rc::ptr_eq(current, target))
                }
            };
            let clone = record.exit_signal != 17;
            if record.parent != process.pid
                || !matches
                || self.options & WALL == 0 && clone != (self.options & WCLONE != 0)
            {
                continue;
            }
            child = true;
            let event = if let Some(status) = record.status {
                (!self.info || self.options & 4 != 0).then_some(Event::Exit(status))
            } else {
                record.change.and_then(|change| {
                    let selected = match change {
                        ChildChange::Stopped(_) => self.options & 2 != 0,
                        ChildChange::Continued => self.options & 8 != 0,
                    };
                    selected.then_some(Event::Change(change))
                })
            };
            if let Some(event) = event {
                dead = Some((pid, event));
                break;
            }
        }
        drop(records);
        if let Some((pid, event)) = dead {
            let result = self.finish(process, pid, event);
            if result.is_ok() && self.options & 0x1000000 == 0 {
                if matches!(event, Event::Exit(_)) {
                    let mut records = process.namespace.processes.borrow_mut();
                    if let Some(record) = records.remove(&pid)
                        && let Some(parent) = records.get_mut(&process.pid)
                    {
                        parent.children.add(record.usage);
                        parent.children.add(record.children);
                    }
                } else if let Some(record) = process.namespace.processes.borrow_mut().get_mut(&pid)
                {
                    record.change = None;
                }
            }
            Some(result)
        } else if !child {
            Some(Err(ECHILD))
        } else if self.options & 1 != 0 {
            Some(self.finish(process, 0, Event::None))
        } else if matches!(
            &self.selector,
            Selector::Pidfd {
                nonblocking: true,
                ..
            }
        ) {
            Some(Err(EAGAIN))
        } else {
            None
        }
    }

    fn finish(&self, process: &Process<'_>, pid: usize, event: Event) -> SyscallResult {
        if self.usage != 0 && pid != 0 {
            process
                .address_space
                .write(self.usage, &rusage(process, pid))
                .map_err(|_| EFAULT)?;
        }
        if self.info {
            let mut bytes = [0; 128];
            if pid != 0 {
                bytes[..4].copy_from_slice(&17u32.to_le_bytes());
                let (code, status) = match event {
                    Event::Exit(status) => (
                        if status.signal == 0 { 1u32 } else { 2 },
                        if status.signal == 0 {
                            status.code
                        } else {
                            status.signal
                        },
                    ),
                    Event::Change(ChildChange::Stopped(signal)) => (5, signal),
                    Event::Change(ChildChange::Continued) => (6, 18),
                    Event::None => unreachable!(),
                };
                bytes[8..12].copy_from_slice(&code.to_le_bytes());
                bytes[16..20].copy_from_slice(&(pid as u32).to_le_bytes());
                bytes[24..28].copy_from_slice(&u32::from(status).to_le_bytes());
            }
            process
                .address_space
                .write(self.output, &bytes)
                .map_err(|_| EFAULT)?;
            Ok(0)
        } else {
            if self.output != 0 && pid != 0 {
                let status = match event {
                    Event::Exit(status) => status.encode() as u32,
                    Event::Change(ChildChange::Stopped(signal)) => (u32::from(signal) << 8) | 0x7f,
                    Event::Change(ChildChange::Continued) => 0xffff,
                    Event::None => 0,
                };
                process
                    .address_space
                    .write(self.output, &status.to_le_bytes())
                    .map_err(|_| EFAULT)?;
            }
            Ok(pid)
        }
    }
}

fn rusage(process: &Process<'_>, pid: usize) -> [u8; crate::syscall::rusage::RUSAGE_SIZE] {
    let usage = process
        .namespace
        .processes
        .borrow()
        .get(&pid)
        .map_or(Default::default(), |record| {
            crate::syscall::rusage::with_children(record.usage, record.children)
        });
    crate::syscall::rusage::encode(usage)
}
