// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Completed data operations and asynchronous acquisition of file cache windows.

use super::{
    File, Pending,
    scratch::{ScratchBuffer, ScratchPool},
    window::DataCache,
};
use crate::{
    Error,
    protocol::{self, CHANNEL_RIGHTS},
};
use alloc::{boxed::Box, rc::Rc, sync::Arc, vec::Vec};
use core::sync::atomic::AtomicUsize;
use runtime::{
    Call, Handle, Task,
    ipc::{self, Message, READABLE, WaitItem, WaitMode},
};

pub(super) type RawWrite = Pending<usize, (Arc<AtomicUsize>, usize, ScratchBuffer)>;

#[must_use = "The data operation must be completed or canceled"]
pub struct PendingRead {
    state: ReadState,
}

enum ReadState {
    Done,
    Ready(Option<Vec<u8>>),
    Window(Box<ReadWindow>),
}

#[must_use = "The data operation must be completed or canceled"]
pub struct PendingWrite<'a> {
    state: WriteState<'a>,
}

enum WriteState<'a> {
    Done,
    Ready(Option<usize>),
    Rpc(RawWrite),
    Window(Box<WriteWindow<'a>>),
}

struct ReadWindow {
    cache: Rc<DataCache>,
    channel: Rc<super::FileConnection>,
    offset: usize,
    requested: usize,
    extra_window: bool,
    output: Vec<u8>,
    copied: usize,
    call: Option<Handle<Call>>,
}

struct WriteWindow<'a> {
    task: &'a Handle<Task>,
    cache: Rc<DataCache>,
    channel: Rc<super::FileConnection>,
    scratch: Rc<ScratchPool>,
    length: Arc<AtomicUsize>,
    offset: usize,
    requested: usize,
    input: Vec<u8>,
    call: Option<Handle<Call>>,
    fallback: Option<RawWrite>,
}

fn would_block() -> Error {
    runtime::Error::Kernel(runtime::KernelError::WouldBlock).into()
}
fn invalid_state() -> Error {
    runtime::Error::Kernel(runtime::KernelError::InvalidState).into()
}
fn is_pending(error: &Error) -> bool {
    *error == would_block()
}

fn acquire(
    channel: &super::FileConnection,
    cache: &DataCache,
    offset: usize,
    length: usize,
    writable: bool,
) -> Result<Handle<Call>, Error> {
    Ok(channel.start_call(&mut cache.request(offset, length, writable)?)?)
}

impl PendingRead {
    pub(super) fn file(
        file: &File<'_>,
        offset: usize,
        length: usize,
        sequential: bool,
    ) -> Result<Self, Error> {
        offset.checked_add(length).ok_or(Error::FileTooLarge)?;
        if length == 0 {
            return Ok(Self {
                state: ReadState::Ready(Some(Vec::new())),
            });
        }
        let cache = file.data();
        let mut output = Vec::new();
        output
            .try_reserve_exact(length)
            .map_err(|_| Error::NoSpace)?;
        output.resize(length, 0);
        if length <= super::window::MAX_TRANSFER
            && let Some(count) = cache.read(offset, &mut output)?
        {
            output.truncate(count);
            return Ok(Self {
                state: ReadState::Ready(Some(output)),
            });
        }
        let transfer = length.min(super::window::MAX_TRANSFER);
        let requested = cache.next_missing(offset, transfer, false)?;
        let channel = file.channel.try_clone(CHANNEL_RIGHTS)?;
        let demand = transfer - (requested - offset);
        let window_end = super::window::MAX_TRANSFER - requested % super::window::MAX_TRANSFER;
        let window_end = window_end.min((i64::MAX as usize).saturating_sub(requested));
        let speculative = sequential && window_end > demand;
        let ahead = speculative
            .then(|| acquire(&channel, &cache, requested, window_end, false).ok())
            .flatten();
        let extra_window = ahead.is_some();
        let call = match ahead {
            Some(call) => call,
            None => acquire(&channel, &cache, requested, demand, false)?,
        };
        Ok(Self {
            state: ReadState::Window(Box::new(ReadWindow {
                cache,
                channel,
                offset,
                requested,
                extra_window,
                output,
                copied: 0,
                call: Some(call),
            })),
        })
    }

    pub fn call(&self) -> Option<&Handle<Call>> {
        match &self.state {
            ReadState::Done => None,
            ReadState::Ready(_) => None,
            ReadState::Window(request) => request.call.as_ref(),
        }
    }

    pub fn try_complete(&mut self) -> Result<Vec<u8>, Error> {
        let result = match &mut self.state {
            ReadState::Done => Err(invalid_state()),
            ReadState::Ready(value) => value.take().ok_or_else(invalid_state),
            ReadState::Window(request) => request.poll(),
        };
        if !matches!(&result, Err(error) if is_pending(error)) {
            self.state = ReadState::Done;
        }
        result
    }

    pub fn cancel(&self) -> Result<(), Error> {
        self.call()
            .ok_or_else(invalid_state)?
            .cancel()
            .map_err(Error::from)
    }

    pub fn wait(&mut self, mode: WaitMode) -> Result<Vec<u8>, Error> {
        loop {
            match self.try_complete() {
                Err(error) if is_pending(&error) => {}
                result => return result,
            }
            ipc::wait_many(
                &[WaitItem::new(
                    self.call().ok_or_else(invalid_state)?,
                    READABLE,
                )],
                mode,
            )?;
        }
    }
}

impl ReadWindow {
    fn poll(&mut self) -> Result<Vec<u8>, Error> {
        if let Some(call) = self.call.as_ref() {
            let response = call.try_receive()?;
            self.call = None;
            let result = self.cache.receive(response, self.requested, false);
            if core::mem::take(&mut self.extra_window) && result.is_err() {
                let demand = self.output.len().min(super::window::MAX_TRANSFER)
                    - (self.requested - self.offset);
                self.call = Some(acquire(
                    &self.channel,
                    &self.cache,
                    self.requested,
                    demand,
                    false,
                )?);
                return Err(would_block());
            }
            result?;
        }
        loop {
            let length = (self.output.len() - self.copied).min(super::window::MAX_TRANSFER);
            if length == 0 {
                return Ok(core::mem::take(&mut self.output));
            }
            let offset = self.offset + self.copied;
            if let Some(count) = self
                .cache
                .read(offset, &mut self.output[self.copied..self.copied + length])?
            {
                self.copied += count;
                if count < length {
                    self.output.truncate(self.copied);
                    return Ok(core::mem::take(&mut self.output));
                }
                continue;
            }
            self.requested = self.cache.next_missing(offset, length, false)?;
            self.call = Some(acquire(
                &self.channel,
                &self.cache,
                self.requested,
                length - (self.requested - offset),
                false,
            )?);
            return Err(would_block());
        }
    }
}

impl<'a> PendingWrite<'a> {
    pub(super) fn file(file: &File<'a>, offset: usize, input: &[u8]) -> Result<Self, Error> {
        if file.serial_writes || input.len() > super::window::MAX_TRANSFER {
            return write_call(
                file.task,
                &file.channel,
                &file.scratch,
                Arc::clone(&file.length),
                offset,
                input,
            )
            .map(|request| Self {
                state: WriteState::Rpc(request),
            });
        }
        offset.checked_add(input.len()).ok_or(Error::FileTooLarge)?;
        if input.is_empty() {
            return Ok(Self {
                state: WriteState::Ready(Some(0)),
            });
        }
        if let Some(cache) = file.data.borrow().as_ref()
            && let Some(count) = cache.write(offset, input)?
        {
            return Ok(Self {
                state: WriteState::Ready(Some(count)),
            });
        }
        let cache = file.data();
        if !cache.can_grow()?
            && cache
                .size()?
                .is_some_and(|size| offset + input.len() > size)
        {
            return Ok(Self {
                state: WriteState::Rpc(write_call(
                    file.task,
                    &file.channel,
                    &file.scratch,
                    Arc::clone(&file.length),
                    offset,
                    input,
                )?),
            });
        }
        let requested = cache.next_missing(offset, input.len(), true)?;
        let channel = file.channel.try_clone(CHANNEL_RIGHTS)?;
        let call = Some(acquire(
            &channel,
            &cache,
            requested,
            input.len() - (requested - offset),
            true,
        )?);
        Ok(Self {
            state: WriteState::Window(Box::new(WriteWindow {
                task: file.task,
                cache,
                channel,
                scratch: Rc::clone(&file.scratch),
                length: Arc::clone(&file.length),
                offset,
                requested,
                input: input.to_vec(),
                call,
                fallback: None,
            })),
        })
    }

    pub fn call(&self) -> Option<&Handle<Call>> {
        match &self.state {
            WriteState::Done => None,
            WriteState::Ready(_) => None,
            WriteState::Rpc(request) => Some(request.call()),
            WriteState::Window(request) => request
                .fallback
                .as_ref()
                .map(Pending::call)
                .or(request.call.as_ref()),
        }
    }

    pub fn try_complete(&mut self) -> Result<usize, Error> {
        let result = match &mut self.state {
            WriteState::Done => Err(invalid_state()),
            WriteState::Ready(value) => value.take().ok_or_else(invalid_state),
            WriteState::Rpc(request) => request.try_complete(),
            WriteState::Window(request) => request.poll(),
        };
        if !matches!(&result, Err(error) if is_pending(error)) {
            self.state = WriteState::Done;
        }
        result
    }

    pub fn cancel(&self) -> Result<(), Error> {
        self.call()
            .ok_or_else(invalid_state)?
            .cancel()
            .map_err(Error::from)
    }

    pub fn wait(&mut self, mode: WaitMode) -> Result<usize, Error> {
        loop {
            match self.try_complete() {
                Err(error) if is_pending(&error) => {}
                result => return result,
            }
            ipc::wait_many(
                &[WaitItem::new(
                    self.call().ok_or_else(invalid_state)?,
                    READABLE,
                )],
                mode,
            )?;
        }
    }
}

impl WriteWindow<'_> {
    fn poll(&mut self) -> Result<usize, Error> {
        if let Some(fallback) = &mut self.fallback {
            return fallback.try_complete();
        }
        if let Some(call) = &self.call {
            let response = call.try_receive()?;
            self.call = None;
            match self.cache.receive(response, self.requested, true) {
                Err(Error::Unsupported) => {
                    self.fallback = Some(write_call(
                        self.task,
                        &self.channel,
                        &self.scratch,
                        Arc::clone(&self.length),
                        self.offset,
                        &self.input,
                    )?);
                    return Err(would_block());
                }
                result => result?,
            }
        }
        if !self.cache.can_grow()?
            && self
                .cache
                .size()?
                .is_some_and(|size| self.offset + self.input.len() > size)
        {
            self.fallback = Some(write_call(
                self.task,
                &self.channel,
                &self.scratch,
                Arc::clone(&self.length),
                self.offset,
                &self.input,
            )?);
            return Err(would_block());
        }
        if let Some(count) = self.cache.write(self.offset, &self.input)? {
            return Ok(count);
        }
        self.requested = self
            .cache
            .next_missing(self.offset, self.input.len(), true)?;
        self.call = Some(acquire(
            &self.channel,
            &self.cache,
            self.requested,
            self.input.len() - (self.requested - self.offset),
            true,
        )?);
        Err(would_block())
    }
}

pub(super) fn write_call(
    task: &Handle<Task>,
    channel: &super::FileConnection,
    scratch: &Rc<ScratchPool>,
    length: Arc<AtomicUsize>,
    offset: usize,
    input: &[u8],
) -> Result<RawWrite, Error> {
    let (buffer, handle) = scratch.input(task, input)?;
    let mut request = Message::new(protocol::WRITE, &[offset as u64, input.len() as u64])?;
    protocol::transfer(&mut request, handle, runtime::Rights::READ)?;
    Ok(Pending::new(
        channel.start_call(&mut request)?,
        (length, input.len(), buffer),
        |(length, limit, buffer), response| {
            buffer.recycle();
            super::response::complete_write((&length, limit), response)
        },
    ))
}
