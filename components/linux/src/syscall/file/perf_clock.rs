// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux counting-only software perf clock events.

use super::Buffer;
use crate::{
    file::{Descriptor, OpenFileDescription, perf_clock::Event},
    process::Process,
    syscall::abi::*,
};
use alloc::rc::Rc;
use core::cell::Cell;

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/linux/perf_event.h?h=v6.12
const SOFTWARE: u32 = 1;
const CPU_CLOCK: u64 = 0;
const TASK_CLOCK: u64 = 1;
const DISABLED: u64 = 1;
const CLOEXEC: usize = 1 << 3;
const ATTR_MIN: usize = 64;
const ATTR_MAX: usize = 4096;
const ENABLE: u32 = 0x2400;
const DISABLE: u32 = 0x2401;
const RESET: u32 = 0x2403;

pub(super) fn open(process: &mut Process<'_>, index: usize, args: [usize; 6]) -> SyscallResult {
    let [address, pid, cpu, group, flags, _] = args;
    if flags & !CLOEXEC != 0 {
        return Err(EINVAL);
    }
    if (pid as i32) < -1 || (cpu as i32) < -1 || (pid as i32 == -1 && cpu as i32 == -1) {
        return Err(EINVAL);
    }
    if cpu as i32 != -1 || group as i32 != -1 || (pid as i32) < 0 {
        return Err(EOPNOTSUPP);
    }
    if process.credentials.euid != 0 {
        return Err(EACCES);
    }
    let thread = if pid as i32 == 0 {
        &process.threads[index]
    } else {
        let tid = pid as i32 as usize;
        process
            .threads
            .iter()
            .find(|thread| thread.tid == tid)
            .ok_or_else(|| {
                if process.namespace.process_id(tid).is_some() {
                    EACCES
                } else {
                    ESRCH
                }
            })?
    };
    let disabled = attributes(process, address)?;
    let event = Event::new(thread.perf_clock());
    if !disabled {
        event.enable()?;
    }
    process
        .files
        .insert(
            Descriptor {
                node: None,
                description: Rc::new(OpenFileDescription::PerfClock {
                    event,
                    flags: Cell::new(2),
                }),
                close_on_exec: flags & CLOEXEC != 0,
            },
            0,
        )
        .ok_or(EMFILE)
}

fn attributes(process: &Process<'_>, address: usize) -> Result<bool, Errno> {
    let mut header = [0; 8];
    process
        .address_space
        .read(address, &mut header)
        .map_err(|_| EFAULT)?;
    let kind = u32::from_le_bytes(header[..4].try_into().unwrap());
    let size = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
    let size = if size == 0 { ATTR_MIN } else { size };
    if !(ATTR_MIN..=ATTR_MAX).contains(&size) {
        process
            .address_space
            .write(
                address.checked_add(4).ok_or(EFAULT)?,
                &(ATTR_MIN as u32).to_le_bytes(),
            )
            .map_err(|_| EFAULT)?;
        return Err(E2BIG);
    }
    let mut fields = [0; ATTR_MIN - 8];
    process
        .address_space
        .read(address.checked_add(8).ok_or(EFAULT)?, &mut fields)
        .map_err(|_| EFAULT)?;
    let (words, _) = fields.as_chunks::<8>();
    let &[
        config,
        sample_period,
        sample_type,
        read_format,
        options,
        wakeup,
        extension,
    ] = words
    else {
        unreachable!()
    };
    let config = u64::from_le_bytes(config);
    let options = u64::from_le_bytes(options);
    if kind != SOFTWARE || !matches!(config, CPU_CLOCK | TASK_CLOCK) {
        return Err(ENOENT);
    }
    // The native scheduler measures dispatched time, without a user/kernel split.
    if options & !DISABLED != 0
        || [sample_period, sample_type, read_format, wakeup, extension]
            .into_iter()
            .any(|word| word != [0; 8])
    {
        return Err(EOPNOTSUPP);
    }
    let mut offset = ATTR_MIN;
    let mut extra = [0; 64];
    while offset < size {
        let count = (size - offset).min(extra.len());
        process
            .address_space
            .read(
                address.checked_add(offset).ok_or(EFAULT)?,
                &mut extra[..count],
            )
            .map_err(|_| EFAULT)?;
        if extra[..count].iter().any(|byte| *byte != 0) {
            return Err(EOPNOTSUPP);
        }
        offset += count;
    }
    Ok(options & DISABLED != 0)
}

pub(super) fn read(
    process: &Process<'_>,
    event: &Event,
    buffer: Buffer,
    offset: Option<usize>,
) -> SyscallResult {
    if offset.is_some() {
        return Err(ESPIPE);
    }
    let buffers = buffer.import(process)?;
    if buffers.total_length() < 8 {
        return Err(ENOSPC);
    }
    let value = event.value()?.to_le_bytes();
    match buffers.scatter(process, &value) {
        Ok(8) => Ok(8),
        Ok(_) | Err(_) => Err(EFAULT),
    }
}

pub(super) fn ioctl(event: &Event, command: u32, argument: usize) -> SyscallResult {
    if !matches!(command, ENABLE | DISABLE | RESET) {
        return Err(ENOTTY);
    }
    if argument & !1 != 0 {
        return Err(EINVAL);
    }
    match command {
        ENABLE => event.enable()?,
        DISABLE => event.disable()?,
        RESET => event.reset()?,
        _ => unreachable!(),
    }
    Ok(0)
}
