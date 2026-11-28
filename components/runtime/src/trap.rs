// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

pub use crate::register::UserState;
use crate::{Error, Handle, Rights, Task, Thread, TrapPort, call, ipc::WaitMode};
pub use abi::trap::{ExceptionClass, TrapInfo};
use abi::{method, trap::TrapFrame};

#[derive(Debug)]
pub struct Trap {
    pub info: TrapInfo,
    general: abi::register::General,
    port: abi::Handle,
    token: u64,
}

impl Handle<Task> {
    pub fn trap_port(&self, rights: Rights) -> Result<Handle<TrapPort>, Error> {
        // SAFETY: TRAP_PORT takes only handles and scalar values, with no local buffers.
        let [raw, _] = unsafe {
            self.borrow()
                .invoke(method::task::TRAP_PORT, [rights.bits(), 0, 0, 0, 0])
        }?;
        // SAFETY: A successful TRAP_PORT must deliver an exclusive TrapPort handle.
        Ok(unsafe { Handle::from_raw(abi::Handle::from_raw(raw)) })
    }

    pub fn bind_trap(&self, port: &Handle<TrapPort>) -> Result<(), Error> {
        // SAFETY: SET_TRAP takes only handles and scalar values, with no local buffers.
        unsafe {
            self.borrow().invoke(
                method::task::SET_TRAP,
                [port.borrow().raw().raw(), 0, 0, 0, 0],
            )
        }?;
        Ok(())
    }
}

impl Handle<Thread> {
    pub fn id(&self) -> Result<u64, Error> {
        Ok(self.borrow().query(abi::info::thread::IDENTITY)?[0])
    }

    pub fn set_registers(&self, groups: &[crate::register::Write<'_>]) -> Result<(), Error> {
        let records = crate::register::requests(groups)?;
        // SAFETY: The request records and the register slices they reference remain borrowed until the call returns.
        unsafe {
            self.borrow().invoke(
                method::thread::SET_REGISTERS,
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

    pub fn interrupt(&self) -> Result<(), Error> {
        // SAFETY: INTERRUPT takes only handles and scalar values, with no local buffers.
        unsafe { self.borrow().invoke(method::thread::INTERRUPT, [0; 5]) }?;
        Ok(())
    }
}

impl Handle<TrapPort> {
    pub fn receive(&self, mode: WaitMode) -> Result<Trap, Error> {
        receive_raw(self.borrow().raw(), mode)
    }
}

fn receive_raw(port: abi::Handle, mode: WaitMode) -> Result<Trap, Error> {
    let deadline = mode.raw()?;
    let mut bytes = [0; TrapFrame::SIZE];
    // SAFETY: The output buffer remains exclusively borrowed until the call returns.
    let [length, _] = unsafe {
        call::invoke(
            port,
            method::trap_port::RECEIVE,
            [bytes.as_mut_ptr() as u64, deadline, 0, 0, 0],
        )
    }?;
    decode_trap(port, length, &bytes)
}

fn decode_trap(
    port: abi::Handle,
    length: u64,
    bytes: &[u8; TrapFrame::SIZE],
) -> Result<Trap, Error> {
    if length != TrapFrame::SIZE as u64 {
        return Err(Error::Protocol);
    }
    let frame = TrapFrame::decode(bytes).ok_or(Error::Protocol)?;
    Ok(Trap {
        info: frame.info,
        general: frame.general,
        port,
        token: frame.token,
    })
}

impl Trap {
    pub fn is_pending(&self) -> bool {
        self.token != 0
    }
    pub fn general_state(&self) -> Result<UserState, Error> {
        if self.token == 0 {
            return Err(Error::Kernel(abi::Error::InvalidState));
        }
        Ok(UserState::from_general(self.general.clone()))
    }
    pub fn state(&self) -> Result<UserState, Error> {
        let mut state = self.general_state()?;
        self.load_floating(&mut state)?;
        Ok(state)
    }
    pub fn load_floating(&self, state: &mut UserState) -> Result<(), Error> {
        if self.token == 0 {
            return Err(Error::Kernel(abi::Error::InvalidState));
        }
        if state.floating.is_none() && self.info.active_groups & abi::register::FLOAT_ACTIVE != 0 {
            state.floating = Some(crate::register::read_trap_floating(self.port, self.token)?);
        }
        Ok(())
    }
    pub fn resume_registers(&mut self, groups: &[crate::register::Write<'_>]) -> Result<(), Error> {
        if self.token == 0 {
            return Err(Error::Kernel(abi::Error::InvalidState));
        }
        self.apply_registers(groups)?;
        self.token = 0;
        Ok(())
    }
    pub fn resume(&mut self, state: &UserState) -> Result<(), Error> {
        if self.token == 0 {
            return Err(Error::Kernel(abi::Error::InvalidState));
        }
        if state.floating.is_none() {
            self.apply_general(&state.general())?;
        } else {
            let size = crate::register::float_size()?;
            state.with_groups(size, |groups| self.apply_registers(groups))??;
        }
        self.token = 0;
        Ok(())
    }

    /// Completes a syscall by updating only its return register and saved successor PC.
    pub fn reply(&mut self, value: u64) -> Result<(), Error> {
        if self.token == 0 {
            return Err(Error::Kernel(abi::Error::InvalidState));
        }
        // SAFETY: REPLY takes only a scalar token and return value.
        unsafe {
            call::invoke(
                self.port,
                method::trap_port::REPLY,
                [self.token, value, 0, 0, 0],
            )
        }?;
        self.token = 0;
        Ok(())
    }

    /// Replies to a syscall and receives the next trap in one call.
    /// A receive failure after a successful reply still consumes this trap.
    pub fn reply_and_wait(&mut self, value: u64, mode: WaitMode) -> Result<Self, Error> {
        if self.token == 0 {
            return Err(Error::Kernel(abi::Error::InvalidState));
        }
        let deadline = mode.raw()?;
        let mut output = [0; TrapFrame::SIZE];
        // SAFETY: The output remains exclusively borrowed until REPLY_WAIT returns.
        let result = unsafe {
            call::invoke_return(
                self.port,
                method::trap_port::REPLY_WAIT,
                [self.token, value, output.as_mut_ptr() as u64, deadline, 0],
            )
        };
        self.finish_wait(result, &output)
    }

    pub fn resume_and_wait(&mut self, state: &UserState, mode: WaitMode) -> Result<Self, Error> {
        let mut output = [0; TrapFrame::SIZE];
        let result = self.resume_wait_raw(state, mode.raw()?, output.as_mut_ptr() as u64)?;
        self.finish_wait(result, &output)
    }

    fn resume_wait_raw(
        &self,
        state: &UserState,
        deadline: u64,
        output: u64,
    ) -> Result<abi::Return, Error> {
        if self.token == 0 {
            return Err(Error::Kernel(abi::Error::InvalidState));
        }
        if state.floating.is_some() {
            return state.with_groups(crate::register::float_size()?, |groups| {
                let records = crate::register::requests(groups)?;
                // SAFETY: Input records and their contents remain borrowed. The caller retains exclusive output storage.
                Ok(unsafe {
                    call::invoke_return(
                        self.port,
                        method::trap_port::RESUME_WAIT,
                        [
                            self.token,
                            records.as_ptr() as u64,
                            output,
                            deadline,
                            records.len() as u64,
                        ],
                    )
                })
            })?;
        }
        let general = state.general().encode();
        // SAFETY: General remains borrowed, and the caller retains exclusive output storage.
        Ok(unsafe {
            call::invoke_return(
                self.port,
                method::trap_port::RESUME_WAIT,
                [self.token, general.as_ptr() as u64, output, deadline, 0],
            )
        })
    }

    fn finish_wait(
        &mut self,
        result: abi::Return,
        output: &[u8; TrapFrame::SIZE],
    ) -> Result<Self, Error> {
        match call::check(result) {
            Ok([length, _]) => {
                self.token = 0;
                decode_trap(self.port, length, output)
            }
            Err(error) => {
                if result.values[1] != 0 {
                    self.token = 0;
                }
                Err(error)
            }
        }
    }

    fn apply_general(&self, general: &abi::register::General) -> Result<(), Error> {
        let bytes = general.encode();
        // SAFETY: The general register buffer remains borrowed until the call returns.
        unsafe {
            call::invoke(
                self.port,
                method::trap_port::RESUME,
                [self.token, bytes.as_ptr() as u64, 0, 0, 0],
            )
        }?;
        Ok(())
    }

    fn apply_registers(&self, groups: &[crate::register::Write<'_>]) -> Result<(), Error> {
        let records = crate::register::requests(groups)?;
        // SAFETY: The request records and the register slices they reference remain borrowed until the call returns.
        unsafe {
            call::invoke(
                self.port,
                method::trap_port::RESUME,
                [
                    self.token,
                    0,
                    if records.is_empty() {
                        0
                    } else {
                        records.as_ptr() as u64
                    },
                    records.len() as u64,
                    0,
                ],
            )
        }?;
        Ok(())
    }
}

impl Drop for Trap {
    fn drop(&mut self) {
        if self.token != 0 {
            // SAFETY: DROP takes only a scalar token, with no buffer arguments.
            let _ = unsafe {
                call::invoke(self.port, method::trap_port::DROP, [self.token, 0, 0, 0, 0])
            };
        }
    }
}

/// Retained TrapFrame backing, exclusively written by the registering native thread.
/// The receiver owns its stable storage until unbinding and cannot move between threads.
pub struct Receiver {
    port: Handle<TrapPort>,
    output: Option<alloc::boxed::Box<[u8; TrapFrame::SIZE]>>,
    _local: core::marker::PhantomData<*mut ()>,
}

impl Receiver {
    pub fn new(port: &Handle<TrapPort>) -> Result<Self, Error> {
        let port = port.try_clone(Rights::READ_SET_STATE)?;
        let mut output = alloc::boxed::Box::new([0; TrapFrame::SIZE]);
        // SAFETY: The heap allocation has a stable address and remains owned until BUFFER unbinds it.
        unsafe {
            port.borrow().invoke(
                method::trap_port::BUFFER,
                [output.as_mut_ptr() as u64, TrapFrame::SIZE as u64, 0, 0, 0],
            )
        }?;
        Ok(Self {
            port,
            output: Some(output),
            _local: core::marker::PhantomData,
        })
    }

    pub fn receive(&mut self, mode: WaitMode) -> Result<Trap, Error> {
        // SAFETY: Zero output selects this thread's registered exclusive heap storage.
        let [length, _] = unsafe {
            self.port
                .borrow()
                .invoke(method::trap_port::RECEIVE, [0, mode.raw()?, 0, 0, 0])
        }?;
        decode_trap(
            self.port.borrow().raw(),
            length,
            self.output.as_ref().unwrap(),
        )
    }

    pub fn reply_and_wait(
        &mut self,
        trap: &mut Trap,
        value: u64,
        mode: WaitMode,
    ) -> Result<Trap, Error> {
        self.validate(trap)?;
        // SAFETY: This thread owns the registered output, and all other arguments are scalars.
        let result = unsafe {
            call::invoke_return(
                self.port.borrow().raw(),
                method::trap_port::REPLY_WAIT,
                [trap.token, value, 0, mode.raw()?, 0],
            )
        };
        trap.finish_wait(result, self.output.as_ref().unwrap())
    }

    pub fn resume_and_wait(
        &mut self,
        trap: &mut Trap,
        state: &UserState,
        mode: WaitMode,
    ) -> Result<Trap, Error> {
        self.validate(trap)?;
        let result = trap.resume_wait_raw(state, mode.raw()?, 0)?;
        trap.finish_wait(result, self.output.as_ref().unwrap())
    }

    fn validate(&self, trap: &Trap) -> Result<(), Error> {
        if !trap.is_pending() || trap.port != self.port.borrow().raw() {
            return Err(Error::Kernel(abi::Error::InvalidState));
        }
        Ok(())
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        // SAFETY: Unbind completes synchronously before the backing allocation is released.
        let result = unsafe { self.port.borrow().invoke(method::trap_port::BUFFER, [0; 5]) };
        if result.is_err() {
            // Retain storage if an unexpected capability failure prevented revoking kernel access.
            core::mem::forget(self.output.take());
        }
    }
}
