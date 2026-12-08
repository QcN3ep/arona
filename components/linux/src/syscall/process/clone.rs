// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Process and thread creation arguments for clone and clone3.

use crate::{
    elf::{Machine, PAGE_SIZE},
    process::Process,
    syscall::{Context, Outcome, abi::*, wait},
};

use super::{child, thread};

pub(super) const VM: usize = 0x100;
pub(super) const SIGHAND: usize = 0x800;
pub(super) const PIDFD: usize = 0x1000;
pub(super) const THREAD: usize = 0x10000;
pub(super) const SETTLS: usize = 0x80000;
pub(super) const PARENT_SETTID: usize = 0x100000;
pub(super) const CLEAR_SIGHAND: usize = 1 << 32;
const NEWTIME: usize = 0x80;
const NEWNS: usize = 0x20000;
const INTO_CGROUP: usize = 1 << 33;

pub(super) struct Arguments {
    pub flags: usize,
    pub stack: usize,
    pub exit_signal: u8,
    pub parent_tid: usize,
    pub child_tid: usize,
    pub tls: usize,
    pub pidfd: usize,
}

pub(super) fn start<'a>(
    process: &mut Process<'a>,
    index: usize,
    context: &Context,
    number: usize,
    raw: [usize; 6],
) -> Outcome<'a> {
    let args = if number == CLONE3 {
        match extended(process, raw[0], raw[1]) {
            Ok(args) => args,
            Err(error) => return Outcome::Complete(Err(error)),
        }
    } else {
        let [flags, stack, parent_tid, fourth, fifth, _] = raw;
        let (tls, child_tid) = match process.machine {
            Machine::Riscv64 => (fourth, fifth),
            Machine::LoongArch64 => (fifth, fourth),
        };
        Arguments {
            flags: flags as u32 as usize & !255,
            stack,
            exit_signal: flags as u8,
            parent_tid,
            child_tid,
            tls,
            pidfd: parent_tid,
        }
    };
    if args.flags & (PIDFD | PARENT_SETTID) == PIDFD | PARENT_SETTID
        && args.pidfd == args.parent_tid
    {
        return Outcome::Complete(Err(EINVAL));
    }
    if args.flags & THREAD != 0 {
        Outcome::Complete(thread::clone(process, index, context, &args))
    } else {
        child::fork(process, index, context, &args)
    }
}

// REFERENCE: https://man7.org/linux/man-pages/man2/clone.2.html
fn extended(process: &Process<'_>, address: usize, size: usize) -> Result<Arguments, Errno> {
    if size > PAGE_SIZE {
        return Err(E2BIG);
    }
    if size < 64 {
        return Err(EINVAL);
    }
    let bytes = wait::read_bytes(process, address, size)?;
    let mut attr = [0; 88];
    let used = size.min(attr.len());
    attr[..used].copy_from_slice(&bytes[..used]);
    if bytes[used..].iter().any(|&byte| byte != 0) {
        return Err(E2BIG);
    }
    let words: &[[u8; 8]; 11] = attr.as_chunks::<8>().0.try_into().unwrap();
    let [
        flags,
        pidfd,
        child_tid,
        parent_tid,
        signal,
        stack,
        length,
        tls,
        tids,
        count,
        cgroup,
    ] = words.map(usize::from_le_bytes);
    if flags & !(u32::MAX as usize | CLEAR_SIGHAND | INTO_CGROUP) != 0
        || flags & (thread::DETACHED | (255 & !NEWTIME)) != 0
        || flags & (SIGHAND | CLEAR_SIGHAND) == SIGHAND | CLEAR_SIGHAND
        || (flags & (THREAD | child::CLONE_PARENT) != 0 && signal != 0)
        || flags & SIGHAND != 0 && flags & VM == 0
        || flags & THREAD != 0 && flags & SIGHAND == 0
        || flags & (thread::FS | NEWNS) == thread::FS | NEWNS
        || signal > 64
        || count > 32
        || (tids == 0) != (count == 0)
        || flags & INTO_CGROUP != 0 && (size < 88 || cgroup > i32::MAX as usize)
        || (stack == 0) != (length == 0)
    {
        return Err(EINVAL);
    }
    let stack_top = stack.checked_add(length).ok_or(EINVAL)?;
    if stack != 0
        && (stack < process.address_space.bounds().start
            || stack_top > process.address_space.bounds().end)
    {
        return Err(EINVAL);
    }
    if count != 0 || flags & (INTO_CGROUP | NEWTIME) != 0 {
        return Err(EOPNOTSUPP);
    }
    Ok(Arguments {
        flags,
        stack: stack_top,
        exit_signal: signal as u8,
        parent_tid,
        child_tid,
        tls,
        pidfd,
    })
}
