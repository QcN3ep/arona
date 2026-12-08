// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux credentials, identity queries, sessions, and process groups.

// TODO: Enforce credentials in directory and attribute mutations.

use crate::{
    process::Process,
    syscall::abi::{self, EFAULT, EINVAL, EPERM, SyscallResult},
};
use alloc::{rc::Rc, vec::Vec};

const NGROUPS_MAX: isize = 65536;

pub(super) fn dispatch(
    process: &mut Process<'_>,
    number: usize,
    args: [usize; 6],
) -> Option<SyscallResult> {
    let [first, second, third, ..] = args.map(|arg| arg as u32);
    let credentials = &mut process.credentials;
    let result = match number {
        abi::GETUID => Ok(process.credentials.uid as usize),
        abi::GETEUID => Ok(process.credentials.euid as usize),
        abi::GETGID => Ok(process.credentials.gid as usize),
        abi::GETEGID => Ok(process.credentials.egid as usize),
        abi::GETRESUID => write_ids(
            process,
            &args[..3],
            [
                process.credentials.uid,
                process.credentials.euid,
                process.credentials.suid,
            ],
        ),
        abi::GETRESGID => write_ids(
            process,
            &args[..3],
            [
                process.credentials.gid,
                process.credentials.egid,
                process.credentials.sgid,
            ],
        ),
        abi::SETUID => credentials.set_user(first).map(|()| 0),
        abi::SETGID => credentials.set_group(first).map(|()| 0),
        abi::SETREUID => credentials.set_reuid(first, second).map(|()| 0),
        abi::SETREGID => credentials.set_regid(first, second).map(|()| 0),
        abi::SETRESUID => credentials.set_resuid(first, second, third).map(|()| 0),
        abi::SETRESGID => credentials.set_resgid(first, second, third).map(|()| 0),
        abi::GETGROUPS => getgroups(process, args[0], args[1]),
        abi::SETGROUPS => setgroups(process, args[0], args[1]),
        abi::GETPGID | abi::GETSID => {
            process
                .namespace
                .identity(pid(process, args[0]))
                .map(|(group, session)| {
                    if number == abi::GETPGID {
                        group
                    } else {
                        session
                    }
                })
        }
        abi::SETPGID => {
            let pid = pid(process, args[0]);
            let group = if args[1] as i32 == 0 {
                pid as i32
            } else {
                args[1] as i32
            };
            if group < 0 {
                Err(EINVAL)
            } else {
                process
                    .namespace
                    .set_group(process.pid, pid, group as usize)
                    .map(|()| 0)
            }
        }
        abi::SETSID => process.namespace.new_session(process.pid),
        _ => return None,
    };
    if result.is_ok()
        && let Some(record) = process
            .namespace
            .processes
            .borrow_mut()
            .get_mut(&process.pid)
    {
        record.uid = process.credentials.uid;
        record.euid = process.credentials.euid;
        record.suid = process.credentials.suid;
    }
    Some(result)
}

fn pid(process: &Process<'_>, raw: usize) -> usize {
    let pid = raw as i32;
    if pid == 0 { process.pid } else { pid as usize }
}

fn write_ids(process: &Process<'_>, addresses: &[usize], ids: [u32; 3]) -> SyscallResult {
    for (address, value) in addresses.iter().zip(ids) {
        process
            .address_space
            .write(*address, &value.to_le_bytes())
            .map_err(|_| EFAULT)?;
    }
    Ok(0)
}

// REFERENCE: https://man7.org/linux/man-pages/man2/getgroups.2.html
fn getgroups(process: &Process<'_>, size: usize, list: usize) -> SyscallResult {
    let size = size as isize;
    if size < 0 {
        return Err(EINVAL);
    }
    let groups = &process.credentials.groups;
    if size == 0 {
        return Ok(groups.len());
    }
    if (size as usize) < groups.len() {
        return Err(EINVAL);
    }
    let mut bytes = Vec::with_capacity(groups.len() * 4);
    for group in groups.iter() {
        bytes.extend_from_slice(&group.to_le_bytes());
    }
    process
        .address_space
        .write(list, &bytes)
        .map_err(|_| EFAULT)?;
    Ok(groups.len())
}

fn setgroups(process: &mut Process<'_>, size: usize, list: usize) -> SyscallResult {
    if !process.credentials.is_effective_root() {
        return Err(EPERM);
    }
    let size = size as isize;
    if !(0..=NGROUPS_MAX).contains(&size) {
        return Err(EINVAL);
    }
    let count = size as usize;
    if count == 0 {
        process.credentials.groups = Rc::from([]);
        return Ok(0);
    }
    let mut bytes = alloc::vec![0u8; count * 4];
    process
        .address_space
        .read(list, &mut bytes)
        .map_err(|_| EFAULT)?;
    let groups: Vec<u32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| u32::from_le_bytes(*chunk))
        .collect();
    process.credentials.groups = Rc::from(groups);
    Ok(0)
}
