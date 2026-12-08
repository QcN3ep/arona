// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux message-vector I/O and its syscall-wide receive deadline.

use super::{DONTWAIT, NOSIGNAL, Pending, pending_error, single};
use crate::{
    file::{O_NONBLOCK, OpenFileDescription},
    process::Process,
    syscall::{
        abi::*,
        file::buffer::IOV_MAX,
        wait::{self, Deadline},
    },
};
use alloc::{boxed::Box, rc::Rc, vec::Vec};
use runtime::ipc::WaitItem;

const WAITFORONE: usize = 0x10000;
const CMSG_COMPAT: usize = 0x8000_0000;
const MESSAGES_PER_POLL: usize = 16;
// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/linux/socket.h?h=v6.12
const MESSAGE_LENGTH_OFFSET: usize = 56;
const MESSAGE_STRIDE: usize = 64;

pub(in crate::syscall) struct Messages<'a> {
    description: Rc<OpenFileDescription<'a>>,
    single_message: usize,
    vector: usize,
    length: usize,
    flags: usize,
    timeout: usize,
    deadline: Deadline,
    completed: usize,
    current: Option<Pending<'a>>,
    progress: bool,
    probe_after_expiration: bool,
    sigpipe: bool,
}

pub(super) fn start<'a>(
    process: &Process<'a>,
    description: Rc<OpenFileDescription<'a>>,
    number: usize,
    args: [usize; 6],
) -> Result<Pending<'a>, Errno> {
    let send = number == SENDMMSG;
    let timeout = if send { 0 } else { args[4] };
    let duration = wait::duration(process, timeout)?;
    let mut length = args[2] as u32 as usize;
    let flags = args[3] as u32 as usize;
    if send {
        if flags & CMSG_COMPAT != 0 {
            return Err(EINVAL);
        }
        length = length.min(IOV_MAX);
    } else if let Some(error) = pending_error(&description).take() {
        return Err(error);
    }
    if length == 0 {
        return Ok(Pending::Done);
    }
    Ok(Pending::Batch(Box::new(Messages {
        description,
        single_message: if send { SENDMSG } else { RECVMSG },
        vector: args[1],
        length,
        flags,
        timeout,
        deadline: Deadline::new(process.supervisor, duration)?,
        completed: 0,
        current: None,
        progress: false,
        probe_after_expiration: false,
        sigpipe: false,
    })))
}

impl<'a> Messages<'a> {
    pub(super) fn take_progress(&mut self) -> bool {
        core::mem::take(&mut self.progress)
    }

    pub(super) fn sigpipe(&self) -> bool {
        self.sigpipe
    }

    pub(super) fn waits<'b>(&'b self, items: &mut Vec<WaitItem<'b>>) {
        if let Some(current) = &self.current {
            // While a native call is in flight, wait for its result even after the deadline fires.
            if current.single_interrupt().is_some()
                && !self.nonblocking()
                && !self.probe_after_expiration
            {
                self.deadline.waits(items);
            }
            current.waits(items);
        }
    }

    pub(super) fn interrupt(&self, process: &Process<'_>) -> Option<(bool, SyscallResult)> {
        let (restart, result) = match &self.current {
            Some(current) => current.single_interrupt()?,
            None if self.completed != 0 => (false, Ok(self.completed)),
            None => return None,
        };
        Some((
            restart && self.completed == 0 && self.timeout == 0,
            self.finish(process, result),
        ))
    }

    fn message_flags(&self, expired: bool) -> usize {
        if self.single_message == SENDMSG {
            return self.flags;
        }
        let flags = self.flags & !WAITFORONE;
        if self.completed != 0 && self.flags & WAITFORONE != 0 || expired {
            flags | DONTWAIT
        } else {
            flags
        }
    }

    fn nonblocking(&self) -> bool {
        self.flags & DONTWAIT != 0
            || self.flags & WAITFORONE != 0 && self.completed != 0
            || self.description.flags() & O_NONBLOCK != 0
    }

    fn finish(&self, process: &Process<'_>, result: SyscallResult) -> SyscallResult {
        let count = if self.completed == 0 {
            result?
        } else {
            // REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/net/socket.c?h=v6.12
            if self.single_message == RECVMSG
                && let Err(error) = result
                && error != EAGAIN
            {
                pending_error(&self.description).set(Some(error));
            }
            self.completed
        };
        if count != 0
            && let Some(remaining) = self.deadline.remaining()?
        {
            wait::write_duration(process, self.timeout, remaining)?;
        }
        Ok(count)
    }

    pub(super) fn poll(
        &mut self,
        process: &mut Process<'a>,
        files: &fs::Client<'a>,
        services: &crate::Services<'a>,
    ) -> Option<SyscallResult> {
        match self.transfer(process, files, services) {
            Ok(false) => None,
            Ok(true) => Some(self.finish(process, Ok(self.completed))),
            Err(error) => Some(self.finish(process, Err(error))),
        }
    }

    fn transfer(
        &mut self,
        process: &mut Process<'a>,
        files: &fs::Client<'a>,
        services: &crate::Services<'a>,
    ) -> Result<bool, Errno> {
        let limit = self.length.min(self.completed + MESSAGES_PER_POLL);
        while self.completed < limit {
            let expired = self.deadline.expired()?;
            if expired {
                match &self.current {
                    None if self.completed != 0 => return Ok(true),
                    Some(current)
                        if !self.nonblocking()
                            && !self.probe_after_expiration
                            && current.single_interrupt().is_some() =>
                    {
                        // A native receive in flight may already have committed a datagram.
                        return Ok(true);
                    }
                    _ => {}
                }
            }
            let header = self
                .completed
                .checked_mul(MESSAGE_STRIDE)
                .and_then(|offset| self.vector.checked_add(offset))
                .ok_or(EFAULT)?;
            let length_address = header.checked_add(MESSAGE_LENGTH_OFFSET).ok_or(EFAULT)?;
            let flags = self.message_flags(expired);
            let current = match &mut self.current {
                Some(current) => current,
                slot @ None => {
                    self.probe_after_expiration = expired;
                    let args = [0, header, flags, 0, 0, 0];
                    slot.insert(single(
                        process,
                        Rc::clone(&self.description),
                        self.single_message,
                        args,
                    )?)
                }
            };
            let result = current.poll(process, files, services);
            self.progress |= current.take_progress();
            let Some(result) = result else {
                return Ok(false);
            };
            let send_length = current.send_length();
            self.current = None;
            match result {
                Ok(size) => {
                    wait::write_bytes(process, length_address, &(size as u32).to_le_bytes())?;
                    self.completed += 1;
                    if send_length.is_some_and(|length| size < length) {
                        // A short stream write completes this entry and stops the batch.
                        return Ok(true);
                    }
                }
                Err(EAGAIN) if !self.nonblocking() && self.deadline.expired()? => return Ok(true),
                Err(error) => {
                    self.sigpipe = error == EPIPE
                        && self.single_message == SENDMSG
                        && self.completed != 0
                        && self.flags & NOSIGNAL == 0
                        && !super::unix_datagram(&self.description);
                    return Err(error);
                }
            }
        }
        // Yield the syscall service between batches of completed messages.
        self.progress = true;
        Ok(self.completed == self.length)
    }
}
