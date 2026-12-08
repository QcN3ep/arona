// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use alloc::{rc::Rc, vec::Vec};
use runtime::{
    Channel, Handle, Rights, Task,
    ipc::{Message, PendingCall, WaitMode},
};

use crate::{
    Error, ExitStatus,
    protocol::{self, CHANNEL_RIGHTS, transfer},
};

pub struct Program<'a> {
    pub path: &'a [u8],
    pub arguments: &'a [&'a [u8]],
    pub environment: &'a [&'a [u8]],
    /// Allows the program to issue `mount` and `umount2`; false by default.
    pub mount: bool,
}

#[derive(Clone, Default)]
pub struct RealtimeClock {
    offset_ns: Rc<core::cell::Cell<Option<i128>>>,
    tai_seconds: Rc<core::cell::Cell<i32>>,
    timers: Rc<core::cell::RefCell<Vec<alloc::rc::Weak<crate::file::TimerState>>>>,
    vdso: Rc<core::cell::RefCell<Option<Rc<crate::vdso::Vdso>>>>,
}

impl RealtimeClock {
    pub(crate) fn attach_vdso(&self, vdso: Rc<crate::vdso::Vdso>) {
        vdso.update_realtime(self.offset_ns.get());
        *self.vdso.borrow_mut() = Some(vdso);
    }
}

#[derive(Default)]
pub struct Services<'a> {
    pub loads: core::cell::Cell<[u32; 3]>,
    pub realtime: RealtimeClock,
    pub system: Option<Handle<runtime::SystemInfo>>,
    pub generator: Option<Handle<runtime::Entropy>>,
    pub clock: Option<devmgr::rtc::Session>,
    pub entropy: Option<devmgr::rng::Session<'a>>,
    pub net: Option<Rc<net::Client<'a>>>,
    pub log: crate::Log,
    pub mounts: Option<fs::MountControl<'a>>,
    /// Device service control channel used to open block device sessions.
    pub devices: Option<Handle<Channel>>,
    /// Block device already owned by another service, such as the disk mounted at `/var`.
    pub reserved: Option<u32>,
    pub blocks: Option<BlockDevices>,
}

pub struct BlockDevices {
    control: Handle<Channel>,
    disks: Vec<u32>,
    nodes: Vec<BlockNode>,
}

pub(crate) struct BlockNode {
    pub name: Vec<u8>,
    pub disk: usize,
    pub partition: u32,
}

impl BlockDevices {
    /// Probes block devices that are not already held by another service.
    ///
    /// init mounts the first block device at `/var`, so the disks remaining here
    /// are the Linux-visible `vda`, `vdb`, ... sequence.
    fn discover(
        task: &Handle<Task>,
        control: Handle<Channel>,
        reserved: Option<u32>,
    ) -> Result<Self, Error> {
        let deadline = runtime::thread::now_ns()?
            .checked_add(10_000_000_000)
            .ok_or(runtime::Error::Protocol)?;
        let mut disks = Vec::new();
        let mut after = 0;
        loop {
            let id =
                devmgr::device::next(&control, devmgr::device::DriverKind::Block, after, deadline)?;
            let Some(id) = id else {
                break;
            };
            after = id;
            if reserved == Some(id) {
                continue;
            }
            match devmgr::block::Session::open(task, &control, id) {
                Ok(session) => {
                    session.info()?;
                    disks.push(id);
                }
                Err(
                    devmgr::Error::Busy
                    | devmgr::Error::Unsupported
                    | devmgr::Error::Unavailable
                    | devmgr::Error::DeviceFault,
                ) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let mut nodes = Vec::new();
        for (disk, id) in disks.iter().enumerate() {
            let name = crate::file::block::disk_name(disk);
            nodes.push(BlockNode {
                name: name.clone(),
                disk,
                partition: 0,
            });
            for partition in 1..=4 {
                match devmgr::block::Session::open_partition(task, &control, *id, partition) {
                    Ok(session) => {
                        session.info()?;
                        let mut name = name.clone();
                        name.push(b'0' + partition as u8);
                        nodes.push(BlockNode {
                            name,
                            disk,
                            partition,
                        });
                    }
                    Err(devmgr::Error::NotFound) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(Self {
            control,
            disks,
            nodes,
        })
    }

    pub(crate) fn control(&self) -> &Handle<Channel> {
        &self.control
    }

    pub(crate) fn nodes(&self) -> &[BlockNode] {
        &self.nodes
    }

    pub(crate) fn disks(&self) -> &[u32] {
        &self.disks
    }
}

impl Services<'_> {
    pub(crate) fn initialize(&mut self, task: &Handle<Task>) -> Result<(), Error> {
        if let Some(clock) = &self.clock {
            let deadline = runtime::thread::now_ns()?
                .checked_add(10_000_000_000)
                .ok_or(runtime::Error::Protocol)?;
            let timestamp = clock.now(deadline)?;
            let monotonic = runtime::thread::now_ns()?;
            self.set_realtime(timestamp, monotonic)?;
        }
        if let Some(control) = self.devices.take() {
            self.blocks = Some(BlockDevices::discover(task, control, self.reserved)?);
        }
        Ok(())
    }

    pub(crate) fn set_realtime(
        &self,
        timestamp: devmgr::rtc::Timestamp,
        monotonic_ns: u64,
    ) -> Result<(), runtime::Error> {
        let wall_ns =
            i128::from(timestamp.seconds) * 1_000_000_000 + i128::from(timestamp.nanoseconds);
        let offset = wall_ns - i128::from(monotonic_ns);
        let old = self.realtime.offset_ns.replace(Some(offset)).unwrap_or(0);
        if let Some(vdso) = self.realtime.vdso.borrow().as_ref() {
            vdso.update_realtime(Some(offset));
        }
        let mut result = Ok(());
        self.realtime.timers.borrow_mut().retain(|weak| {
            let Some(timer) = weak.upgrade() else {
                return false;
            };
            result = result.and(timer.adjust(monotonic_ns, offset - old));
            true
        });
        result
    }

    pub(crate) fn realtime(
        &self,
    ) -> Result<(devmgr::rtc::Timestamp, u64), crate::syscall::abi::Errno> {
        self.realtime.now()
    }
}

impl RealtimeClock {
    pub(crate) fn watch_timer(&self, timer: &Rc<crate::file::TimerState>) {
        let mut timers = self.timers.borrow_mut();
        timers.retain(|weak| weak.strong_count() != 0);
        timers.push(Rc::downgrade(timer));
    }

    pub(crate) fn offset(&self) -> Result<i128, crate::syscall::abi::Errno> {
        self.offset_ns.get().ok_or(crate::syscall::abi::EOPNOTSUPP)
    }

    /// IPC timestamps use epoch seconds and remain zero when no wall clock is available.
    pub(crate) fn seconds(&self) -> i64 {
        self.now().map_or(0, |(timestamp, _)| timestamp.seconds)
    }

    pub(crate) fn tai_seconds(&self) -> i32 {
        self.tai_seconds.get()
    }

    pub(crate) fn set_tai_seconds(&self, seconds: i32) {
        self.tai_seconds.set(seconds);
    }

    pub(crate) fn tai_offset(&self) -> Result<i128, crate::syscall::abi::Errno> {
        Ok(self.offset()? + i128::from(self.tai_seconds()) * 1_000_000_000)
    }

    pub(crate) fn tai_now(&self) -> Result<devmgr::rtc::Timestamp, crate::syscall::abi::Errno> {
        Self::sample(self.tai_offset()?).map(|(timestamp, _)| timestamp)
    }

    fn now(&self) -> Result<(devmgr::rtc::Timestamp, u64), crate::syscall::abi::Errno> {
        Self::sample(self.offset()?)
    }

    fn sample(offset: i128) -> Result<(devmgr::rtc::Timestamp, u64), crate::syscall::abi::Errno> {
        let monotonic = runtime::thread::now_ns().map_err(|_| crate::syscall::abi::EIO)?;
        let total = i128::from(monotonic) + offset;
        let seconds =
            i64::try_from(total.div_euclid(1_000_000_000)).map_err(|_| crate::syscall::abi::EIO)?;
        let nanoseconds = total.rem_euclid(1_000_000_000) as u32;
        Ok((
            devmgr::rtc::Timestamp {
                seconds,
                nanoseconds,
            },
            monotonic,
        ))
    }
}

pub struct Control<'a> {
    task: &'a Handle<Task>,
    channel: Handle<Channel>,
}

impl<'a> Control<'a> {
    pub fn start(
        task: &'a Handle<Task>,
        channel: Handle<Channel>,
        files: fs::Client<'_>,
        deadline: u64,
    ) -> Result<Self, Error> {
        Self::start_with_services(task, channel, files, Services::default(), deadline)
    }

    pub fn start_with_services(
        task: &'a Handle<Task>,
        channel: Handle<Channel>,
        files: fs::Client<'_>,
        mut services: Services<'_>,
        deadline: u64,
    ) -> Result<Self, Error> {
        let native_flags =
            u64::from(services.system.is_some()) | (u64::from(services.generator.is_some()) << 1);
        let mut resources = Message::new(protocol::RESOURCES, &[native_flags])?;
        for resource in [
            services.system.take().map(Into::into),
            services.generator.take().map(Into::into),
        ]
        .into_iter()
        .flatten()
        {
            resources
                .push(runtime::ipc::Transfer {
                    handle: resource,
                    rights: Rights::READ,
                })
                .map_err(|_| runtime::Error::Protocol)?;
        }
        channel.send(&mut resources, WaitMode::Until(deadline))?;
        let flags = u64::from(services.clock.is_some())
            | (u64::from(services.entropy.is_some()) << 1)
            | (u64::from(services.net.is_some()) << 2)
            | (u64::from(services.log.kernel().is_some()) << 3)
            | (u64::from(services.mounts.is_some()) << 4)
            | (u64::from(services.devices.is_some()) << 5);
        let reserved = services.reserved.map_or(0, |id| u64::from(id) + 1);
        let mut request = Message::new(protocol::START, &[flags, reserved])?;
        transfer(
            &mut request,
            files.into_channel().map_err(|_| Error::InvalidRequest)?,
            CHANNEL_RIGHTS,
        )?;
        if let Some(clock) = services.clock {
            transfer(&mut request, clock.into_channel(), CHANNEL_RIGHTS)?;
        }
        if let Some(entropy) = services.entropy {
            transfer(&mut request, entropy.into_channel(), CHANNEL_RIGHTS)?;
        }
        if let Some(net) = services.net {
            let channel = Rc::into_inner(net)
                .ok_or(Error::InvalidRequest)?
                .into_channel();
            transfer(&mut request, channel, CHANNEL_RIGHTS)?;
        }
        if let Some(kernel_log) = services.log.take_kernel() {
            transfer(&mut request, kernel_log, Rights::READ | Rights::TRANSFER)?;
        }
        if let Some(mounts) = services.mounts {
            transfer(
                &mut request,
                mounts.into_channel(),
                CHANNEL_RIGHTS | Rights::DUPLICATE,
            )?;
        }
        if let Some(devices) = services.devices {
            transfer(&mut request, devices, CHANNEL_RIGHTS)?;
        }
        let response = channel
            .call(&mut request, Some(deadline))
            .map_err(|error| match error {
                runtime::ipc::CallError::NotSubmitted(error)
                | runtime::ipc::CallError::Submitted(error) => error,
            })?;
        if !protocol::response(response)?.words().is_empty() {
            return Err(runtime::Error::Protocol.into());
        }
        Ok(Self { task, channel })
    }

    pub fn start_run(
        &self,
        program: Program<'_>,
        output: devmgr::uart::Session,
    ) -> Result<PendingCall<ExitStatus, (), Error>, Error> {
        self.request_run(program, output, None)
    }

    pub fn start_run_with_input(
        &self,
        program: Program<'_>,
        output: devmgr::uart::Session,
        input: devmgr::uart::Session,
    ) -> Result<PendingCall<ExitStatus, (), Error>, Error> {
        self.request_run(program, output, Some(input))
    }

    fn request_run(
        &self,
        program: Program<'_>,
        output: devmgr::uart::Session,
        input: Option<devmgr::uart::Session>,
    ) -> Result<PendingCall<ExitStatus, (), Error>, Error> {
        if program.path.first() != Some(&b'/') || program.arguments.is_empty() {
            return Err(Error::InvalidRequest);
        }
        let strings = core::iter::once(program.path)
            .chain(program.arguments.iter().copied())
            .chain(program.environment.iter().copied());
        let mut bytes = Vec::new();
        for string in strings {
            if string.contains(&0) {
                return Err(Error::InvalidRequest);
            }
            bytes
                .try_reserve(string.len().checked_add(1).ok_or(Error::InvalidRequest)?)
                .map_err(|_| Error::NoMemory)?;
            bytes.extend_from_slice(string);
            bytes.push(0);
        }
        let mut frames = self.task.allocate(
            bytes.len().div_ceil(4096) as u64,
            Rights::READ_WRITE | Rights::TRANSFER,
        )?;
        frames.write(0, &bytes)?;
        let mut request = Message::new(
            protocol::RUN,
            &[
                bytes.len() as u64,
                program.arguments.len() as u64,
                program.environment.len() as u64,
                u64::from(program.mount),
            ],
        )?;
        transfer(&mut request, frames, Rights::READ)?;
        transfer(&mut request, output.into_channel(), CHANNEL_RIGHTS)?;
        if let Some(input) = input {
            transfer(&mut request, input.into_channel(), CHANNEL_RIGHTS)?;
        }
        Ok(PendingCall::new(
            self.channel.start_call(&mut request)?,
            (),
            |(), response| {
                let response = protocol::response(response)?;
                let [status] = *response.words() else {
                    return Err(runtime::Error::Protocol.into());
                };
                if status & !0xff7f != 0 || status & 0xff00 != 0 && status & 127 != 0 {
                    return Err(runtime::Error::Protocol.into());
                }
                Ok(ExitStatus::decode(status as usize))
            },
        ))
    }

    pub fn run(
        &self,
        program: Program<'_>,
        output: devmgr::uart::Session,
        mode: WaitMode,
    ) -> Result<ExitStatus, Error> {
        self.start_run(program, output)?.wait(mode)
    }
}
