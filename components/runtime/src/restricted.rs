// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Zircon-style Restricted Mode execution handles and direct attached guest memory access.

use core::ops::Range;

use crate::{
    Error, FrameAllocation, Handle, Port, Restricted, Rights, Task,
    register::{ScalarFloat, UserState},
};
use abi::{
    info, method,
    restricted::{
        ENTER_FULL, ENTER_REPLY, ENTER_RESUME, EXIT_ATTACHED, EXIT_INTERRUPTED, EXIT_REASON_MASK,
        EXIT_TRAP, RestrictedState,
    },
};

pub use abi::restricted::{
    FAST_FLAG_EMPTY_CSTR_ARG1, FAST_FLAG_MATCH_ARG0, FAST_FLAG_MATCH_ARG3, FAST_HEADER_COUNT,
    FAST_HEADER_CURSOR, FAST_HEADER_ENABLED, FAST_HEADER_FILE_SIZE, FAST_IO_EXPLICIT_OFFSET,
    FAST_IO_WRITE, FAST_MAX_RULES, FAST_MAX_WINDOWS, FAST_PAYLOAD_OFFSET, FAST_RULE_COPY_OUT,
    FAST_RULE_CURSOR_SEEK, FAST_RULE_RETURN_CONST, FAST_RULE_WINDOW_IO, FAST_RULE_WORDS,
    FAST_RULE_WRITE_SINK, FAST_RULE_ZERO_SOURCE, FAST_RULES_WORD_OFFSET, RESTRICTED_END,
    SUPERVISOR_BASE, SUPERVISOR_END,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RestrictedExitKind {
    Trap,
    Interrupted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RestrictedOutcome {
    pub kind: RestrictedExitKind,
    pub attached: bool,
}

pub use abi::restricted::RestrictedState as RestrictedTrapState;

impl Handle<Task> {
    pub fn restrict_bounds(&self, range: Range<usize>) -> Result<(), Error> {
        // SAFETY: RESTRICT_BOUNDS takes only scalar bounds, with no local buffer pointers.
        unsafe {
            self.borrow().invoke(
                method::task::RESTRICT_BOUNDS,
                [range.start as u64, range.end as u64, 0, 0, 0],
            )
        }?;
        Ok(())
    }

    pub fn create_restricted(&self, rights: Rights) -> Result<Handle<Restricted>, Error> {
        // SAFETY: CREATE_RESTRICTED takes only scalar rights, with no local buffer pointers.
        let [raw, _] = unsafe {
            self.borrow()
                .invoke(method::task::CREATE_RESTRICTED, [rights.bits(), 0, 0, 0, 0])
        }?;
        // SAFETY: A successful CREATE_RESTRICTED delivers an exclusive Restricted handle.
        Ok(unsafe { Handle::from_raw(abi::Handle::from_raw(raw)) })
    }

    pub fn bind_fast_page(
        &self,
        allocation: Option<&Handle<FrameAllocation>>,
    ) -> Result<(), Error> {
        let handle = allocation.map_or(0, |alloc| alloc.borrow().raw().raw());
        // SAFETY: BIND_FAST_PAGE takes only an optional allocation handle, with no local buffers.
        unsafe {
            self.borrow()
                .invoke(method::task::BIND_FAST_PAGE, [handle, 0, 0, 0, 0])
        }?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn bind_fast_window(
        &self,
        slot: u8,
        writable: bool,
        tag: u64,
        allocation: Option<&Handle<FrameAllocation>>,
        first_page: u64,
        byte_len: u64,
        base_offset: u64,
    ) -> Result<(), Error> {
        let slot_and_flags = u64::from(slot) | if writable { 1 << 8 } else { 0 } | (tag << 16);
        let handle = allocation.map_or(0, |alloc| alloc.borrow().raw().raw());
        // SAFETY: BIND_FAST_WINDOW takes only scalar arguments and an optional allocation handle, with no local buffers.
        unsafe {
            self.borrow().invoke(
                method::task::BIND_FAST_WINDOW,
                [slot_and_flags, handle, first_page, byte_len, base_offset],
            )
        }?;
        Ok(())
    }

    pub fn detach_restricted(&self) -> Result<(), Error> {
        // SAFETY: DETACH_RESTRICTED takes no buffer arguments.
        unsafe {
            self.borrow()
                .invoke(method::task::DETACH_RESTRICTED, [0; 5])
        }?;
        Ok(())
    }
}

impl Handle<Restricted> {
    pub fn enter_full(
        &self,
        state: &UserState,
        output: &mut RestrictedState,
        deadline: Option<u64>,
        wake_port: Option<&Handle<Port>>,
    ) -> Result<RestrictedOutcome, Error> {
        if state.floating.is_some() {
            self.set_user_state(state)?;
            return self.enter_raw(ENTER_RESUME, 0, output, deadline, wake_port);
        }
        let general = state.general().encode();
        self.enter_raw(
            ENTER_FULL,
            general.as_ptr() as u64,
            output,
            deadline,
            wake_port,
        )
    }

    pub fn enter_reply(
        &self,
        value: u64,
        output: &mut RestrictedState,
        deadline: Option<u64>,
        wake_port: Option<&Handle<Port>>,
    ) -> Result<RestrictedOutcome, Error> {
        self.enter_raw(ENTER_REPLY, value, output, deadline, wake_port)
    }

    pub fn enter_resume(
        &self,
        output: &mut RestrictedState,
        deadline: Option<u64>,
        wake_port: Option<&Handle<Port>>,
    ) -> Result<RestrictedOutcome, Error> {
        self.enter_raw(ENTER_RESUME, 0, output, deadline, wake_port)
    }

    pub fn set_registers(&self, groups: &[crate::register::Write<'_>]) -> Result<(), Error> {
        let records = crate::register::requests(groups)?;
        // SAFETY: Request records and referenced register slices remain borrowed until the call returns.
        unsafe {
            self.borrow().invoke(
                method::restricted::SET_REGISTERS,
                [
                    if records.is_empty() {
                        0
                    } else {
                        records.as_ptr() as u64
                    },
                    records.len() as u64,
                    0,
                    0,
                    0,
                ],
            )
        }?;
        Ok(())
    }

    pub fn set_user_state(&self, state: &UserState) -> Result<(), Error> {
        state.with_groups(crate::register::float_size()?, |groups| {
            self.set_registers(groups)
        })?
    }

    pub fn read_floating(&self) -> Result<ScalarFloat, Error> {
        let query = abi::register::FLOAT.to_le_bytes();
        let mut bytes = [0u8; ScalarFloat::LOONGARCH_SIZE];
        // SAFETY: The query remains borrowed and output remains exclusively borrowed during INFO.
        let [written, _] = unsafe {
            self.borrow().invoke(
                method::INFO,
                [
                    info::restricted::REGISTERS,
                    query.as_ptr() as u64,
                    query.len() as u64,
                    bytes.as_mut_ptr() as u64,
                    bytes.len() as u64,
                ],
            )
        }?;
        let length = usize::try_from(written).map_err(|_| Error::Protocol)?;
        ScalarFloat::decode(bytes.get(..length).ok_or(Error::Protocol)?).map_err(Error::Kernel)
    }

    pub fn read_general(&self) -> Result<UserState, Error> {
        let query = abi::register::GENERAL.to_le_bytes();
        let mut bytes = [0u8; abi::register::General::SIZE];
        // SAFETY: The query remains borrowed and output remains exclusively borrowed during INFO.
        let [written, _] = unsafe {
            self.borrow().invoke(
                method::INFO,
                [
                    info::restricted::REGISTERS,
                    query.as_ptr() as u64,
                    query.len() as u64,
                    bytes.as_mut_ptr() as u64,
                    bytes.len() as u64,
                ],
            )
        }?;
        if written != abi::register::General::SIZE as u64 {
            return Err(Error::Protocol);
        }
        Ok(UserState::from_general(abi::register::General::decode(
            &bytes,
        )))
    }

    fn enter_raw(
        &self,
        flags: u64,
        arg1: u64,
        output: &mut RestrictedState,
        deadline: Option<u64>,
        wake_port: Option<&Handle<Port>>,
    ) -> Result<RestrictedOutcome, Error> {
        let mut words = [0u64; RestrictedState::WORDS];
        let raw_deadline = deadline.unwrap_or(u64::MAX);
        let raw_port = wake_port.map_or(0, |port| port.borrow().raw().raw());
        // SAFETY: The output words buffer remains exclusively borrowed until ENTER returns;
        // any general register pointer in `arg1` remains borrowed by the caller for the call duration.
        let [exit_flags, written] = unsafe {
            self.borrow().invoke(
                method::restricted::ENTER,
                [
                    flags,
                    arg1,
                    words.as_mut_ptr() as u64,
                    raw_deadline,
                    raw_port,
                ],
            )
        }?;
        let attached = exit_flags & EXIT_ATTACHED != 0;
        match exit_flags & EXIT_REASON_MASK {
            EXIT_TRAP => {
                if written != RestrictedState::SIZE as u64 {
                    return Err(Error::Protocol);
                }
                *output = RestrictedState::decode_words(&words).ok_or(Error::Protocol)?;
                Ok(RestrictedOutcome {
                    kind: RestrictedExitKind::Trap,
                    attached,
                })
            }
            EXIT_INTERRUPTED => Ok(RestrictedOutcome {
                kind: RestrictedExitKind::Interrupted,
                attached,
            }),
            _ => Err(Error::Protocol),
        }
    }
}

/// Copies bytes directly from the low half of the current thread's single-root page table.
///
/// The caller must ensure the target guest is currently attached and `[address, address + output.len())`
/// is mapped readable in that guest's address space.
pub fn read_attached_guest(address: usize, output: &mut [u8]) -> Result<(), Error> {
    if output.is_empty() {
        return Ok(());
    }
    #[cfg(all(feature = "program", target_os = "none"))]
    {
        let end = address
            .checked_add(output.len())
            .ok_or(Error::Kernel(abi::Error::BadAddress))?;
        if address < 0x1000 || end > RESTRICTED_END as usize {
            return Err(Error::Kernel(abi::Error::BadAddress));
        }
        // SAFETY: Guest virtual addresses are strictly below `RESTRICTED_END`, disjoint from the
        // supervisor's `[SUPERVISOR_BASE, SUPERVISOR_END)` address space, and verified mapped by
        // the supervisor's VMA table before calling.
        unsafe {
            core::ptr::copy_nonoverlapping(address as *const u8, output.as_mut_ptr(), output.len());
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
        Ok(())
    }
    #[cfg(not(all(feature = "program", target_os = "none")))]
    {
        let _ = (address, output);
        Err(Error::Kernel(abi::Error::Unsupported))
    }
}

/// Copies bytes directly into the low half of the current thread's single-root page table.
///
/// The caller must ensure the target guest is currently attached and `[address, address + input.len())`
/// is mapped writable (and non-COW) in that guest's address space.
pub fn write_attached_guest(address: usize, input: &[u8]) -> Result<(), Error> {
    if input.is_empty() {
        return Ok(());
    }
    #[cfg(all(feature = "program", target_os = "none"))]
    {
        let end = address
            .checked_add(input.len())
            .ok_or(Error::Kernel(abi::Error::BadAddress))?;
        if address < 0x1000 || end > RESTRICTED_END as usize {
            return Err(Error::Kernel(abi::Error::BadAddress));
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
        // SAFETY: Guest virtual addresses are strictly below `RESTRICTED_END`, disjoint from the
        // supervisor's `[SUPERVISOR_BASE, SUPERVISOR_END)` address space, and verified writable by
        // the supervisor's VMA table before calling.
        unsafe {
            core::ptr::copy_nonoverlapping(input.as_ptr(), address as *mut u8, input.len());
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
        Ok(())
    }
    #[cfg(not(all(feature = "program", target_os = "none")))]
    {
        let _ = (address, input);
        Err(Error::Kernel(abi::Error::Unsupported))
    }
}

/// Atomically compares and exchanges one aligned `u32` directly in the attached guest's memory.
pub fn compare_exchange_attached_guest_u32(
    address: usize,
    expected: u32,
    desired: u32,
) -> Result<Option<u32>, Error> {
    #[cfg(all(feature = "program", target_os = "none"))]
    {
        let end = address
            .checked_add(4)
            .ok_or(Error::Kernel(abi::Error::BadAddress))?;
        if !address.is_multiple_of(4) || address < 0x1000 || end > RESTRICTED_END as usize {
            return Err(Error::Kernel(abi::Error::BadAddress));
        }
        let word = address as *const core::sync::atomic::AtomicU32;
        // SAFETY: The address is 4-byte aligned, strictly in the disjoint guest range below
        // `RESTRICTED_END`, and verified mapped writable by the supervisor before calling.
        let exchanged = unsafe {
            (*word).compare_exchange(
                expected,
                desired,
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
            )
        };
        Ok(exchanged.ok())
    }
    #[cfg(not(all(feature = "program", target_os = "none")))]
    {
        let _ = (address, expected, desired);
        Err(Error::Kernel(abi::Error::Unsupported))
    }
}
