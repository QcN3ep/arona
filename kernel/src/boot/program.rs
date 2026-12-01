// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Segment description of the boot program and creation of the first Task.

use abi::process::ProcessStart;
use arrayvec::ArrayVec;

use crate::{
    device::DeviceSet,
    hardware::{
        self,
        cpu::InterruptGuard,
        execution::UserEntry,
        mmu::{PAGE_SIZE, PagePermissions},
    },
    ipc::{Channel, Message, wait::WaitMode},
    memory::{self, FrameAllocation, MappingOptions, MemoryBuffer, PhysRange, VirtRange},
    task::{HandleEntry, Object, ObjectType, Rights, Task},
};

const STACK_FRAMES: u64 = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BootData {
    pub physical: PhysRange,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProgramSegment {
    pub memory: VirtRange,
    pub data: Option<BootData>,
    pub permissions: PagePermissions,
}

pub trait BootProgram: core::fmt::Debug {
    fn entry(&self) -> usize;
    fn segment(&self, index: usize) -> Result<Option<ProgramSegment>, &'static str>;
}

impl BootData {
    pub fn len(self) -> Result<usize, &'static str> {
        self.physical
            .end
            .checked_sub(self.physical.start)
            .and_then(|size| usize::try_from(size).ok())
            .ok_or("invalid boot data range")
    }

    pub fn is_empty(self) -> bool {
        self.physical.start == self.physical.end
    }

    pub fn read(self, offset: usize, bytes: &mut [u8]) -> Result<(), &'static str> {
        let length = self.len()?;
        if offset
            .checked_add(bytes.len())
            .is_none_or(|end| end > length)
        {
            return Err("boot data read is out of bounds");
        }
        let _interrupts = InterruptGuard::new();
        let mut done = 0;
        let mut words = [0; PAGE_SIZE / 8];
        while done < bytes.len() {
            let address = self.physical.start + (offset + done) as u64;
            let inside = address as usize % PAGE_SIZE;
            let count = (PAGE_SIZE - inside).min(bytes.len() - done);
            let word_count = (inside % 8 + count).div_ceil(8);
            hardware::mmu()
                .read_frame(
                    address & !(PAGE_SIZE as u64 - 1),
                    inside / 8,
                    &mut words[..word_count],
                )
                .map_err(|_| "failed to read boot data")?;
            for (index, byte) in bytes[done..done + count].iter_mut().enumerate() {
                let position = inside % 8 + index;
                *byte = words[position / 8].to_le_bytes()[position % 8];
            }
            done += count;
        }
        Ok(())
    }
}

pub(super) fn start(
    program: &dyn BootProgram,
    archive: BootData,
    devices: DeviceSet,
    kernel_image: PhysRange,
) -> Result<(), &'static str> {
    let _interrupts = InterruptGuard::new();
    let task = Task::new_root().map_err(|_| "failed to create initial task")?;
    if let Err(error) = prepare(&task, program, archive, devices, kernel_image) {
        task.terminate(1);
        return Err(error);
    }
    Ok(())
}

fn prepare(
    task: &Task,
    program: &dyn BootProgram,
    archive: BootData,
    devices: DeviceSet,
    kernel_image: PhysRange,
) -> Result<(), &'static str> {
    let mut index = 0;
    while let Some(segment) = program.segment(index)? {
        let start = segment.memory.start & !(PAGE_SIZE - 1);
        let length = segment
            .memory
            .end
            .checked_sub(start)
            .ok_or("invalid program segment")?;
        let frames = length.div_ceil(PAGE_SIZE) as u64;
        let allocation = task
            .allocate_frames(frames)
            .map_err(|_| "failed to allocate program memory")?;
        if let Some(data) = segment.data {
            copy(data, &allocation, segment.memory.start - start)?;
        }
        task.map_at(
            start,
            &allocation,
            0..frames,
            MappingOptions::new(segment.permissions),
        )
        .map_err(|_| "failed to map program segment")?;
        index += 1;
    }
    let bootstrap = bootstrap(task, archive, devices, kernel_image)?;
    let task_handle = task
        .insert(
            Object::Task(task.clone()),
            ObjectType::Task.supported_rights(),
        )
        .map_err(|_| "failed to install initial task handle")?;
    let stack = task
        .allocate_frames(STACK_FRAMES)
        .map_err(|_| "failed to allocate initial stack")?;
    let reservation = task
        .reserve((STACK_FRAMES as usize + 1) * PAGE_SIZE, PAGE_SIZE, None)
        .map_err(|_| "failed to reserve initial stack")?;
    task.unreserve(reservation)
        .map_err(|_| "failed to prepare initial stack")?;
    task.reserve(PAGE_SIZE, PAGE_SIZE, Some(reservation.start))
        .map_err(|_| "failed to reserve stack guard")?;
    let range = task
        .map_at(
            reservation.start + PAGE_SIZE,
            &stack,
            0..STACK_FRAMES,
            MappingOptions::new(PagePermissions::ReadWrite),
        )
        .map_err(|_| "failed to map initial stack")?;
    let clock = task
        .insert(
            Object::Clock(crate::task::Clock),
            ObjectType::Clock.supported_rights(),
        )
        .map_err(|_| "failed to install initial clock")?;
    let argument = range.end - ProcessStart::SIZE;
    MemoryBuffer::allocation(&stack, argument - range.start, ProcessStart::SIZE, true)
        .and_then(|buffer| {
            buffer.write(
                0,
                &ProcessStart {
                    task: task_handle,
                    bootstrap: Some(bootstrap),
                    clock: Some(clock),
                }
                .encode(),
            )
        })
        .map_err(|_| "failed to write process start record")?;
    let thread = task
        .create_thread(UserEntry {
            pc: program.entry(),
            stack_pointer: argument & !15,
            thread_pointer: 0,
            argument,
        })
        .map_err(|_| "failed to create initial thread")?;
    thread
        .start()
        .map_err(|_| "failed to start initial thread")?;
    log::info!("Started init");
    Ok(())
}

fn bootstrap(
    task: &Task,
    archive: BootData,
    devices: DeviceSet,
    kernel_image: PhysRange,
) -> Result<abi::Handle, &'static str> {
    let length = archive.len()?;
    let frames = task
        .allocate_frames(length.div_ceil(PAGE_SIZE) as u64)
        .map_err(|_| "failed to allocate initial archive")?;
    copy(archive, &frames, 0)?;
    let range = archive
        .physical
        .page_envelope()
        .map_err(|_| "invalid boot archive range")?;
    if range.overlaps(kernel_image) {
        log::debug!("Embedded boot archive remains in the kernel image");
    } else {
        match memory::manager().reclaim_reserved(range, memory::FramePool::Kernel) {
            Ok(()) => log::debug!(
                "Reclaimed {} boot archive frames",
                (range.end - range.start) / PAGE_SIZE as u64
            ),
            Err(error) => log::debug!("Boot archive frames remain reserved: {error:?}"),
        }
    }
    let frames = memory::manager()
        .allocate_arc(frames)
        .map_err(|_| "failed to retain initial archive")?;
    let (sender, receiver) = Channel::pair().map_err(|_| "failed to create bootstrap channel")?;
    sender
        .send_with::<crate::ipc::ChannelError>(
            Message::new(0, &[length as u64]).map_err(|_| "invalid bootstrap message")?,
            WaitMode::NonBlocking,
            false,
            || {
                let mut entries = ArrayVec::new();
                entries
                    .try_push(HandleEntry {
                        object: Object::frame_allocation(frames.clone())?,
                        rights: Rights::READ | Rights::MAP | Rights::TRANSFER,
                    })
                    .map_err(|_| {
                        crate::ipc::ChannelError::Memory(crate::memory::MemoryError::NoMemory)
                    })?;
                entries
                    .try_push(HandleEntry {
                        object: Object::DeviceSet(devices.clone()),
                        rights: ObjectType::DeviceSet.supported_rights(),
                    })
                    .map_err(|_| {
                        crate::ipc::ChannelError::Memory(crate::memory::MemoryError::NoMemory)
                    })?;
                entries
                    .try_push(HandleEntry {
                        object: Object::KernelLog(crate::logger::LOGGER.kernel_log()),
                        rights: ObjectType::KernelLog.supported_rights(),
                    })
                    .map_err(|_| {
                        crate::ipc::ChannelError::Memory(crate::memory::MemoryError::NoMemory)
                    })?;
                entries
                    .try_push(HandleEntry {
                        object: Object::SystemInfo(crate::task::SystemInfo),
                        rights: ObjectType::SystemInfo.supported_rights(),
                    })
                    .map_err(|_| {
                        crate::ipc::ChannelError::Memory(crate::memory::MemoryError::NoMemory)
                    })?;
                entries
                    .try_push(HandleEntry {
                        object: Object::Entropy(crate::task::Entropy),
                        rights: ObjectType::Entropy.supported_rights(),
                    })
                    .map_err(|_| {
                        crate::ipc::ChannelError::Memory(crate::memory::MemoryError::NoMemory)
                    })?;
                Ok(entries)
            },
        )
        .map_err(|_| "failed to send bootstrap archive")?;
    task.insert(Object::Channel(receiver), Rights::READ)
        .map_err(|_| "failed to install bootstrap channel")
}

fn copy(data: BootData, allocation: &FrameAllocation, offset: usize) -> Result<(), &'static str> {
    let length = data.len()?;
    let output = MemoryBuffer::allocation(allocation, offset, length, true)
        .map_err(|_| "failed to access program frames")?;
    let mut buffer = [0; PAGE_SIZE];
    for offset in (0..length).step_by(buffer.len()) {
        let count = buffer.len().min(length - offset);
        data.read(offset, &mut buffer[..count])?;
        output
            .write(offset, &buffer[..count])
            .map_err(|_| "failed to write program frames")?;
    }
    Ok(())
}
