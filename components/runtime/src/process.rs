// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Process runtime environment and construction and startup of child Tasks.

pub use crate::clock::clock;
use crate::{
    Channel, Error, FrameAllocation, Handle, Object, Rights, Task, memory::Permissions,
    thread::UserEntry,
};
pub use abi::process::ProcessStart;

pub const REQUIRED_RIGHTS: Rights = Rights::FRAME_ALLOCATE
    .union(Rights::MAP_MEMORY)
    .union(Rights::TERMINATE);
use core::ops::Range;

const PAGE_SIZE: usize = 4096;
const CONSTRUCTION_RIGHTS: Rights = Rights::DUPLICATE
    .union(Rights::TRANSFER)
    .union(Rights::WAIT)
    .union(Rights::TERMINATE)
    .union(Rights::CREATE_THREAD)
    .union(Rights::INSTALL_HANDLE)
    .union(Rights::FRAME_ALLOCATE)
    .union(Rights::MAP_MEMORY);

/// Terminate the child Task that has not yet started when dropped.
#[must_use]
pub struct ChildTask {
    task: Option<Handle<Task>>,
    rights: Rights,
}

#[must_use]
pub struct SupervisedTask {
    task: Handle<Task>,
}

impl SupervisedTask {
    pub fn new(parent: &Handle<Task>, port: &Handle<crate::TrapPort>) -> Result<Self, Error> {
        let rights = Rights::WAIT
            .union(Rights::TERMINATE)
            .union(Rights::CREATE_THREAD)
            .union(Rights::FRAME_ALLOCATE)
            .union(Rights::MAP_MEMORY)
            .union(Rights::SET_TRAP)
            .union(Rights::READ_MEMORY)
            .union(Rights::WRITE_MEMORY);
        let child = Self {
            task: parent.create_task(rights)?,
        };
        child.task.bind_trap(port)?;
        Ok(child)
    }

    pub fn new_restricted(parent: &Handle<Task>) -> Result<Self, Error> {
        let rights = Rights::WAIT
            .union(Rights::TERMINATE)
            .union(Rights::CREATE_THREAD)
            .union(Rights::FRAME_ALLOCATE)
            .union(Rights::MAP_MEMORY)
            .union(Rights::SET_TRAP)
            .union(Rights::READ_MEMORY)
            .union(Rights::WRITE_MEMORY);
        let child = Self {
            task: parent.create_task(rights)?,
        };
        child
            .task
            .restrict_bounds(0x1_0000..abi::restricted::RESTRICTED_END as usize)?;
        Ok(child)
    }

    pub fn create_restricted(&self, rights: Rights) -> Result<Handle<crate::Restricted>, Error> {
        self.task.create_restricted(rights)
    }

    pub fn bind_fast_page(
        &self,
        allocation: Option<&Handle<FrameAllocation>>,
    ) -> Result<(), Error> {
        self.task.bind_fast_page(allocation)
    }

    pub fn task(&self) -> &Handle<Task> {
        &self.task
    }

    pub fn allocate(&self, frames: u64, rights: Rights) -> Result<Handle<FrameAllocation>, Error> {
        self.task.allocate(frames, rights)
    }

    pub fn allocate_contiguous(
        &self,
        frames: u64,
        alignment: usize,
        rights: Rights,
    ) -> Result<Handle<FrameAllocation>, Error> {
        self.task.allocate_contiguous(frames, alignment, rights)
    }

    pub fn clone_frames(
        &self,
        source: &Handle<FrameAllocation>,
        source_offset: u64,
        frames: u64,
        rights: Rights,
        alignment: usize,
    ) -> Result<Handle<FrameAllocation>, Error> {
        self.task
            .clone_frames(source, source_offset, frames, rights, alignment)
    }

    pub fn map(
        &self,
        frames: &Handle<FrameAllocation>,
        offset: u64,
        count: u64,
        address: Option<usize>,
        permissions: Permissions,
    ) -> Result<Range<usize>, Error> {
        self.task
            .map(frames, offset, count, address, permissions)?
            .into_range()
    }

    pub fn map_huge(
        &self,
        frames: &Handle<FrameAllocation>,
        offset: u64,
        count: u64,
        address: Option<usize>,
        permissions: Permissions,
    ) -> Result<Range<usize>, Error> {
        self.task
            .map_huge(frames, offset, count, address, permissions)?
            .into_range()
    }

    pub fn reserve(
        &self,
        length: usize,
        alignment: usize,
        address: Option<usize>,
    ) -> Result<Range<usize>, Error> {
        self.task.reserve(length, alignment, address)?.into_range()
    }

    pub fn unmap(&self, range: Range<usize>) -> Result<(), Error> {
        self.task.borrow().unmap(&range)
    }

    /// Releases a reservation previously established by [`Self::reserve`].
    pub fn unreserve(&self, range: Range<usize>) -> Result<(), Error> {
        self.task.borrow().unreserve(&range)
    }

    pub fn protect(&self, range: Range<usize>, permissions: Permissions) -> Result<(), Error> {
        self.task.borrow().protect(&range, permissions)
    }

    pub fn create_thread(
        &self,
        entry: UserEntry,
        rights: Rights,
    ) -> Result<Handle<crate::Thread>, Error> {
        // SAFETY: The target must be a Task newly created by this builder and isolated from the caller.
        unsafe { self.task.create_thread(entry, rights) }
    }
    pub fn spawn_thread(
        &self,
        entry: UserEntry,
        state: &crate::register::UserState,
        weight: u32,
        rights: Rights,
    ) -> Result<(Handle<crate::Thread>, u64), Error> {
        // SAFETY: The supervised Task has an address space isolated from the caller.
        unsafe { self.task.spawn_thread(entry, state, weight, rights) }
    }
    pub fn spawn_thread_initialized(
        &self,
        entry: UserEntry,
        state: &crate::register::UserState,
        weight: u32,
        rights: Rights,
        words: &[crate::thread::SpawnWord],
    ) -> Result<(Handle<crate::Thread>, u64), Error> {
        // SAFETY: The target's code, stack, and initialization stores are isolated from the caller.
        unsafe {
            self.task
                .spawn_thread_initialized(entry, state, weight, rights, words)
        }
    }
    pub fn spawn_thread_scheduled(
        &self,
        entry: UserEntry,
        state: &crate::register::UserState,
        scheduling: crate::thread::Scheduling,
        rights: Rights,
        words: &[crate::thread::SpawnWord],
    ) -> Result<(Handle<crate::Thread>, u64), Error> {
        // SAFETY: The supervised Task owns code, stack, and initialization storage isolated from the caller.
        unsafe {
            self.task
                .spawn_thread_scheduled(entry, state, scheduling, rights, words)
        }
    }
}

impl Drop for SupervisedTask {
    fn drop(&mut self) {
        let _ = self.task.terminate(0);
    }
}

impl ChildTask {
    /// rights specifies the rights to its own Task held by the child process.
    pub fn new(parent: &Handle<Task>, rights: Rights) -> Result<Self, Error> {
        if !rights.contains(REQUIRED_RIGHTS) {
            return Err(Error::Kernel(abi::Error::InvalidArgument));
        }
        Ok(Self {
            task: Some(parent.create_task(rights.union(CONSTRUCTION_RIGHTS))?),
            rights,
        })
    }

    pub fn allocate(&self, frames: u64, rights: Rights) -> Result<Handle<FrameAllocation>, Error> {
        self.task().allocate(frames, rights)
    }

    pub fn map(
        &mut self,
        frames: &Handle<FrameAllocation>,
        offset: u64,
        count: u64,
        address: Option<usize>,
        permissions: Permissions,
    ) -> Result<Range<usize>, Error> {
        self.task()
            .map(frames, offset, count, address, permissions)?
            .into_range()
    }

    pub fn reserve(
        &mut self,
        length: usize,
        alignment: usize,
        address: Option<usize>,
    ) -> Result<Range<usize>, Error> {
        self.task()
            .reserve(length, alignment, address)?
            .into_range()
    }

    pub fn restrict_bounds(&mut self, range: Range<usize>) -> Result<(), Error> {
        self.task().restrict_bounds(range)
    }

    pub fn install<T: Object>(
        &mut self,
        handle: Handle<T>,
        rights: Rights,
    ) -> Result<abi::Handle, (Error, Handle<T>)> {
        self.task().install(handle, rights)
    }

    pub fn start(
        mut self,
        entry: usize,
        stack_size: usize,
        bootstrap: Option<(Handle<Channel>, Rights)>,
        clock: Option<Handle<crate::Clock>>,
    ) -> Result<Handle<Task>, Error> {
        let length = stack_size
            .checked_next_multiple_of(PAGE_SIZE)
            .filter(|length| *length != 0)
            .ok_or(Error::Kernel(abi::Error::InvalidArgument))?;
        let task = self.task();
        let mut reservation = task.reserve(
            length
                .checked_add(PAGE_SIZE)
                .ok_or(Error::Kernel(abi::Error::InvalidArgument))?,
            PAGE_SIZE,
            None,
        )?;
        let range = reservation.range().ok_or(Error::Protocol)?;
        reservation.release()?;
        task.reserve(PAGE_SIZE, PAGE_SIZE, Some(range.start))?
            .into_range()?;
        let mut stack = task.allocate(
            (length / PAGE_SIZE) as u64,
            Rights::READ_WRITE.union(Rights::MAP),
        )?;
        let own = task.try_clone(self.rights.union(Rights::TRANSFER))?;
        let own = task.install(own, self.rights).map_err(|(error, _)| error)?;
        let bootstrap = bootstrap
            .map(|(channel, rights)| task.install(channel, rights).map_err(|(error, _)| error))
            .transpose()?;
        let clock = clock
            .map(|clock| {
                let rights = clock.info()?.rights;
                task.install(clock, rights).map_err(|(error, _)| error)
            })
            .transpose()?;
        stack.write(
            length - ProcessStart::SIZE,
            &ProcessStart {
                task: own,
                bootstrap,
                clock,
            }
            .encode(),
        )?;
        task.map(
            &stack,
            0,
            (length / PAGE_SIZE) as u64,
            Some(range.start + PAGE_SIZE),
            Permissions::ReadWrite,
        )?
        .into_range()?;
        let argument = range.end - ProcessStart::SIZE;
        // SAFETY: The target must use an address space isolated from the caller.
        let thread = unsafe {
            task.create_thread(
                UserEntry {
                    pc: entry as u64,
                    stack_pointer: (argument & !15) as u64,
                    thread_pointer: 0,
                    argument: argument as u64,
                },
                Rights::START,
            )?
        };
        thread.start()?;
        drop(reservation);
        Ok(self.task.take().unwrap())
    }

    fn task(&self) -> &Handle<Task> {
        self.task.as_ref().unwrap()
    }
}

impl Drop for ChildTask {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            let _ = task.terminate(1);
        }
    }
}

#[cfg(all(feature = "program", target_os = "none"))]
pub use current::{bootstrap, exit, task};

#[cfg(all(feature = "program", target_os = "none"))]
pub(crate) mod current {
    use super::{ProcessStart, REQUIRED_RIGHTS};
    use crate::{Channel, Error, Handle, Task};
    use spin::{Mutex, Once};

    static TASK: Once<Handle<Task>> = Once::new();
    static BOOTSTRAP: Mutex<Option<Handle<Channel>>> = Mutex::new(None);

    pub fn task() -> &'static Handle<Task> {
        TASK.get().expect("runtime is not initialized")
    }

    pub fn bootstrap() -> Option<Handle<Channel>> {
        BOOTSTRAP.lock().take()
    }

    pub fn exit(status: usize) -> ! {
        if let Some(task) = TASK.get() {
            let _ = task.terminate(status);
        }
        crate::thread::exit(status)
    }

    /// # Safety
    ///
    /// The startup handle must be transferred exclusively to the current process, task must point to the current Task, and initialization must run only once.
    pub(crate) unsafe fn initialize(start: ProcessStart) -> Result<(), Error> {
        // SAFETY: The launcher must transfer exclusive ownership of the current Task handle.
        let task = unsafe { Handle::<Task>::from_raw(start.task) };
        let info = task.info()?;
        if info.kind != crate::ObjectType::Task as u64 || !info.rights.contains(REQUIRED_RIGHTS) {
            return Err(Error::Kernel(abi::Error::Denied));
        }
        let bootstrap = if let Some(raw) = start.bootstrap {
            // SAFETY: The launcher must transfer exclusive ownership of the Channel handle.
            let channel = unsafe { Handle::<Channel>::from_raw(raw) };
            if channel.info()?.kind != crate::ObjectType::Channel as u64 {
                return Err(Error::Kernel(abi::Error::WrongType));
            }
            Some(channel)
        } else {
            None
        };
        let clock = if let Some(raw) = start.clock {
            // SAFETY: The launcher transfers exclusive ownership of this Clock handle.
            let clock = unsafe { Handle::<crate::Clock>::from_raw(raw) };
            let info = clock.info()?;
            if info.kind != crate::ObjectType::Clock as u64
                || !info.rights.contains(crate::Rights::READ)
            {
                return Err(Error::Kernel(abi::Error::Denied));
            }
            Some(clock)
        } else {
            None
        };
        TASK.call_once(|| task);
        if let Some(clock) = clock {
            crate::clock::DEFAULT.call_once(|| clock);
        }
        *BOOTSTRAP.lock() = bootstrap;
        Ok(())
    }
}
