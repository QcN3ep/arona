// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux socket options and per-description I/O timeout values.

use super::{Action, Operation, Output, Pending, Socket};
use crate::{
    file::OpenFileDescription,
    process::Process,
    syscall::{abi::*, wait},
};
use alloc::{boxed::Box, rc::Rc};
use core::cell::Cell;

pub(super) fn dispatch<'a>(
    process: &Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    args: [usize; 6],
    write: bool,
) -> Result<Pending<'a>, Errno> {
    let state = Socket::state(&description);
    let level = args[1] as u32;
    let name = args[2] as u32;
    if level == 1 && matches!(name, 20 | 21) {
        return timeout(
            process,
            &state.receive_timeout,
            &state.send_timeout,
            args,
            write,
        );
    }
    if !write
        && state.kind == net::SocketKind::Tcp
        && state.is_lazy()
        && matches!((level, name), (1, 7 | 8) | (6, 1))
    {
        return lazy_tcp_option(process, state, level, name, args);
    }
    if !write && level == 1 && name == 3 {
        return Ok(Pending::Value(
            Output::new(process, args[3], args[4])?,
            if state.kind == net::SocketKind::Tcp {
                1
            } else {
                2
            },
        ));
    }
    let option = match (level, name) {
        (1, 2) => Some(net::OptionName::ReuseAddress),
        (1, 4) if !write => None,
        (1, 7) => Some(net::OptionName::SendBuffer),
        (1, 8) => Some(net::OptionName::ReceiveBuffer),
        (1, 9) => Some(net::OptionName::KeepAlive),
        (6, 1) => Some(net::OptionName::NoDelay),
        (6, 4) => Some(net::OptionName::KeepIdle),
        (6, 5) => Some(net::OptionName::KeepInterval),
        (6, 6) => Some(net::OptionName::KeepCount),
        (41, 26) if state.family == net::AddressFamily::Ipv6 => Some(net::OptionName::Ipv6Only),
        _ => return Err(ENOPROTOOPT),
    };
    if level == 6 && state.kind != net::SocketKind::Tcp {
        return Err(ENOPROTOOPT);
    }
    let action = if write {
        let value = parse_option_value(process, args, level, name)?;
        let option = option.unwrap();
        mirror_option(state, option, value);
        if state.kind == net::SocketKind::Tcp
            && state.is_lazy()
            && matches!((level, name), (1, 7 | 8) | (6, 1))
        {
            return Ok(Pending::Done);
        }
        Action::SetOption(option, value)
    } else {
        Action::GetOption {
            name: option,
            output: Output::new(process, args[3], args[4])?,
            checking: false,
        }
    };
    Ok(Pending::Operation(Box::new(Operation::new(
        description,
        action,
        false,
        process,
    )?)))
}

fn lazy_tcp_option<'a>(
    process: &Process<'a>,
    state: &Socket<'_>,
    level: u32,
    name: u32,
    args: [usize; 6],
) -> Result<Pending<'a>, Errno> {
    let val = match (level, name) {
        (1, 7) => state.sndbuf.get() as i32,
        (1, 8) => state.rcvbuf.get() as i32,
        (6, 1) => state.tcp_nodelay.get() as i32,
        _ => unreachable!(),
    };
    Ok(Pending::Bytes(
        Output::new(process, args[3], args[4])?,
        val.to_le_bytes().into(),
    ))
}

fn parse_option_value(
    process: &Process<'_>,
    args: [usize; 6],
    level: u32,
    name: u32,
) -> Result<u32, Errno> {
    if (args[4] as i32) < 4 {
        return Err(EINVAL);
    }
    let bytes = wait::read_bytes(process, args[3], 4)?;
    let value = i32::from_le_bytes(bytes.try_into().unwrap());
    match (level, name) {
        (1, 2 | 9) | (6, 1) | (41, 26) => Ok(u32::from(value != 0)),
        (1, 7) if value >= 0 => Ok((value as u32)
            .saturating_mul(2)
            .clamp(4608, i32::MAX as u32)),
        (1, 8) if value >= 0 => Ok((value as u32).saturating_mul(2).clamp(256, i32::MAX as u32)),
        _ if value > 0 => Ok(value as u32),
        _ => Err(EINVAL),
    }
}

fn mirror_option(state: &Socket<'_>, option: net::OptionName, value: u32) {
    match option {
        net::OptionName::SendBuffer => state.sndbuf.set(value),
        net::OptionName::ReceiveBuffer => {
            state.rcvbuf.set(value);
            if let Some(inbox) = state.fast_udp.borrow().as_ref() {
                inbox.set_capacity(value as usize);
            }
        }
        net::OptionName::Ipv6Only => {
            state.ipv6_only.set(value != 0);
            state.ipv6_v6only.set(value != 0);
        }
        net::OptionName::ReuseAddress => state.reuse_addr.set(value != 0),
        net::OptionName::KeepAlive => state.keep_alive.set(value != 0),
        net::OptionName::NoDelay => state.tcp_nodelay.set(value != 0),
        net::OptionName::KeepIdle => state.keep_idle.set(value),
        net::OptionName::KeepInterval => state.keep_interval.set(value),
        net::OptionName::KeepCount => state.keep_count.set(value),
    }
}

pub(super) fn timeout<'a>(
    process: &Process<'a>,
    receive: &Cell<Option<u64>>,
    send: &Cell<Option<u64>>,
    args: [usize; 6],
    write: bool,
) -> Result<Pending<'a>, Errno> {
    let setting = if args[2] as u32 == 20 { receive } else { send };
    if write {
        if (args[4] as i32) < 16 {
            return Err(EINVAL);
        }
        let bytes = wait::read_bytes(process, args[3], 16)?;
        let seconds = i64::from_le_bytes(bytes[..8].try_into().unwrap());
        let micros = i64::from_le_bytes(bytes[8..].try_into().unwrap());
        if !(0..1_000_000).contains(&micros) {
            return Err(EDOM);
        }
        if seconds < 0 {
            return Err(EINVAL);
        }
        let duration = (seconds as u64)
            .checked_mul(1_000_000_000)
            .and_then(|value| value.checked_add(micros as u64 * 1000))
            .ok_or(EINVAL)?;
        setting.set((duration != 0).then_some(duration));
        Ok(Pending::Done)
    } else {
        let duration = setting.get().unwrap_or(0);
        let mut bytes = alloc::vec![0; 16];
        bytes[..8].copy_from_slice(&((duration / 1_000_000_000) as i64).to_le_bytes());
        bytes[8..].copy_from_slice(&((duration % 1_000_000_000 / 1000) as i64).to_le_bytes());
        Ok(Pending::Bytes(
            Output::new(process, args[3], args[4])?,
            bytes,
        ))
    }
}
