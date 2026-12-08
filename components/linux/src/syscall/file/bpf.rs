// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux fixed-size BPF array maps and keyed userspace access.

use alloc::rc::Rc;
use core::cell::Cell;
use runtime::Rights;

use crate::{
    elf::PAGE_SIZE,
    file::{ArrayMap, Descriptor, OpenFileDescription},
    process::Process,
    syscall::{abi::*, wait},
};

// REFERENCE: https://docs.kernel.org/bpf/map_array.html
const MAP_TYPE_ARRAY: u32 = 2;
const MAP_RDONLY: u32 = 1 << 3;
const MAP_WRONLY: u32 = 1 << 4;
const MAP_CREATE: u32 = 0;
const MAP_LOOKUP_ELEM: u32 = 1;
const MAP_UPDATE_ELEM: u32 = 2;
const MAP_DELETE_ELEM: u32 = 3;
const MAP_GET_NEXT_KEY: u32 = 4;

pub(super) fn dispatch(process: &mut Process<'_>, args: [usize; 6]) -> SyscallResult {
    let command = args[0] as u32;
    let size = args[2] as u32 as usize;
    if size > PAGE_SIZE {
        return Err(E2BIG);
    }
    if !matches!(command, MAP_CREATE..=MAP_GET_NEXT_KEY) {
        return Err(EOPNOTSUPP);
    }
    let bytes = wait::read_bytes(process, args[1], size)?;
    let mut attr = [0; 32];
    let used = bytes.len().min(attr.len());
    attr[..used].copy_from_slice(&bytes[..used]);
    if bytes[used..].iter().any(|&byte| byte != 0) {
        return Err(EOPNOTSUPP);
    }
    if command == MAP_CREATE {
        return create(process, &attr);
    }
    let fd = u32::from_le_bytes(attr[..4].try_into().unwrap());
    let descriptor = process.files.get(fd as usize).ok_or(EBADF)?;
    let OpenFileDescription::BpfMap { map, flags } = descriptor.description.as_ref() else {
        return Err(EINVAL);
    };
    let key = usize::from_le_bytes(attr[8..16].try_into().unwrap());
    let data = usize::from_le_bytes(attr[16..24].try_into().unwrap());
    let options = u64::from_le_bytes(attr[24..].try_into().unwrap());
    let write = matches!(command, MAP_UPDATE_ELEM | MAP_DELETE_ELEM);
    let access = flags.get() & 3;
    if write && access == 0 || !write && access == 1 {
        return Err(EPERM);
    }
    if (command != MAP_UPDATE_ELEM && options != 0) || (command == MAP_DELETE_ELEM && data != 0) {
        return Err(EINVAL);
    }
    element(process, command, map, key, data, options)
}

fn element(
    process: &Process<'_>,
    command: u32,
    map: &ArrayMap,
    key: usize,
    data: usize,
    options: u64,
) -> SyscallResult {
    let key = if command == MAP_GET_NEXT_KEY && key == 0 {
        u32::MAX
    } else {
        let mut bytes = [0; 4];
        process
            .address_space
            .read(key, &mut bytes)
            .map_err(|_| EFAULT)?;
        u32::from_le_bytes(bytes)
    };
    match command {
        MAP_GET_NEXT_KEY => {
            let next = if key >= map.entries { 0 } else { key + 1 };
            if next == map.entries {
                return Err(ENOENT);
            }
            wait::write_bytes(process, data, &next.to_le_bytes())?;
        }
        MAP_LOOKUP_ELEM => {
            if key >= map.entries {
                return Err(ENOENT);
            }
            let offset = key as usize * map.value_size;
            let mut scratch = [0; 1024];
            for start in (0..map.value_size).step_by(scratch.len()) {
                let count = scratch.len().min(map.value_size - start);
                map.storage
                    .read(offset + start, &mut scratch[..count])
                    .map_err(|_| EIO)?;
                wait::write_bytes(
                    process,
                    data.checked_add(start).ok_or(EFAULT)?,
                    &scratch[..count],
                )?;
            }
        }
        MAP_UPDATE_ELEM => {
            if options > 2 {
                return Err(EINVAL);
            }
            if key >= map.entries {
                return Err(E2BIG);
            }
            if options == 1 {
                return Err(EEXIST);
            }
            // Stage the entire element before updating the shared map.
            let value = wait::read_bytes(process, data, map.value_size)?;
            map.storage
                .borrow()
                .write(key as usize * map.value_size, &value)
                .map_err(|_| EIO)?;
        }
        MAP_DELETE_ELEM => return Err(EINVAL),
        _ => unreachable!(),
    }
    Ok(0)
}

fn create(process: &mut Process<'_>, attr: &[u8; 32]) -> SyscallResult {
    if process.credentials.euid != 0 {
        return Err(EPERM);
    }
    let words: &[[u8; 4]; 8] = attr.as_chunks::<4>().0.try_into().unwrap();
    let [
        kind,
        key_size,
        value_size,
        entries,
        map_flags,
        inner,
        numa,
        name,
    ] = words.map(u32::from_le_bytes);
    let access_flags = MAP_RDONLY | MAP_WRONLY;
    if kind != MAP_TYPE_ARRAY
        || inner != 0
        || numa != 0
        || name != 0
        || map_flags & !access_flags != 0
    {
        return Err(EOPNOTSUPP);
    }
    if key_size != 4 || value_size == 0 || entries == 0 || map_flags == access_flags {
        return Err(EINVAL);
    }
    if value_size > i32::MAX as u32 {
        return Err(E2BIG);
    }
    let length = u64::from(entries) * u64::from(value_size);
    let storage = process
        .address_space
        .allocate(length.div_ceil(PAGE_SIZE as u64), Rights::READ_WRITE)
        .map_err(|_| ENOMEM)?;
    let map = ArrayMap {
        storage,
        entries,
        value_size: value_size as usize,
    };
    let access = match map_flags {
        MAP_RDONLY => 0,
        MAP_WRONLY => 1,
        _ => 2,
    };
    process
        .files
        .insert(
            Descriptor {
                description: Rc::new(OpenFileDescription::BpfMap {
                    map,
                    flags: Cell::new(access),
                }),
                close_on_exec: true,
                node: None,
            },
            0,
        )
        .ok_or(EMFILE)
}
