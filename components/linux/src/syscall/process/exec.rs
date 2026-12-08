// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Argument snapshots and image replacement for execve.

use crate::{
    Error, Services,
    elf::{Image, ImageSet},
    memory::AddressSpace,
    process::{
        Process, Thread,
        image::{Chain, Executable, MAX_INTERPRETERS, parse_script, script_arguments},
        namespace::{TASK_COMM_LEN, executable_name},
    },
    protocol::Arguments,
    syscall::{
        Operation, Outcome,
        abi::{EAGAIN, EFAULT, EIO, ELOOP, ENOEXEC, ENOMEM, Errno},
        file::{filesystem_error, path::Lookup},
    },
};
use alloc::{boxed::Box, rc::Rc, vec::Vec};
use runtime::{
    Channel, Handle,
    ipc::{PEER_CLOSED, WRITABLE, WaitItem},
    thread::UserEntry,
};

pub(in crate::syscall) struct Pending<'a> {
    lookup: Lookup<'a>,
    blocked: Option<Rc<Handle<Channel>>>,
    executable: Option<Chain<'a>>,
    walk: Option<crate::vfs::Walk<'a>>,
    arguments: Arguments,
    name: [u8; TASK_COMM_LEN],
    depth: usize,
    _anchor: Option<Rc<crate::file::OpenFileDescription<'a>>>,
}

pub(in crate::syscall) fn start<'a>(
    process: &Process<'a>,
    _files: &fs::Client<'a>,
    args: [usize; 6],
) -> Outcome<'a> {
    let result = (|| {
        let lookup = Lookup::new(process, crate::syscall::AT_FDCWD, args[0])?;
        let mut pointers = PageReader::new(&process.address_space);
        let mut strings = PageReader::new(&process.address_space);
        let argv = strings.vector(args[1], &mut pointers)?;
        let envp = strings.vector(args[2], &mut pointers)?;
        let arguments = Arguments {
            path: lookup.name.clone(),
            argv: if argv.is_empty() {
                alloc::vec![Vec::new()]
            } else {
                argv
            },
            envp,
        };
        Ok(Pending {
            lookup: lookup.clone(),
            blocked: None,
            executable: None,
            walk: Some(crate::vfs::Walk::new(
                lookup,
                true,
                false,
                (process.credentials.euid != 0).then(|| process.credentials.effective()),
            )?),
            name: executable_name(&arguments.path),
            arguments,
            depth: 0,
            _anchor: None,
        })
    })();
    match result {
        Ok(pending) => Outcome::Pending(Operation::Exec(Box::new(pending))),
        Err(error) => Outcome::Complete(Err(error)),
    }
}

struct PageReader<'a> {
    space: &'a AddressSpace,
    page: Option<usize>,
    bytes: Vec<u8>,
}

impl<'a> PageReader<'a> {
    fn new(space: &'a AddressSpace) -> Self {
        Self {
            space,
            page: None,
            bytes: Vec::new(),
        }
    }

    fn remaining(&mut self, address: usize) -> Result<&[u8], Errno> {
        let base = address - address % crate::elf::PAGE_SIZE;
        if !self.space.bounds().contains(&address) {
            return Err(EFAULT);
        }
        if self.page != Some(base) {
            if self.bytes.is_empty() {
                self.bytes
                    .try_reserve_exact(crate::elf::PAGE_SIZE)
                    .map_err(|_| ENOMEM)?;
                self.bytes.resize(crate::elf::PAGE_SIZE, 0);
            }
            self.space.read(base, &mut self.bytes).map_err(|_| EFAULT)?;
            self.page = Some(base);
        }
        Ok(&self.bytes[address - base..])
    }

    fn pointer(&mut self, address: usize) -> Result<usize, Errno> {
        address.checked_add(8).ok_or(EFAULT)?;
        let mut bytes = [0; 8];
        let first = self.remaining(address)?;
        let count = first.len().min(bytes.len());
        bytes[..count].copy_from_slice(&first[..count]);
        if count != bytes.len() {
            let next = self.remaining(address + count)?;
            bytes[count..].copy_from_slice(&next[..8 - count]);
        }
        Ok(u64::from_le_bytes(bytes) as usize)
    }

    fn vector(&mut self, mut address: usize, pointers: &mut Self) -> Result<Vec<Vec<u8>>, Errno> {
        let mut values = Vec::new();
        if address == 0 {
            return Ok(values);
        }
        loop {
            let pointer = pointers.pointer(address)?;
            if pointer == 0 {
                return Ok(values);
            }
            let mut value = Vec::new();
            let mut cursor = pointer;
            loop {
                let bytes = self.remaining(cursor)?;
                let end = bytes.iter().position(|byte| *byte == 0);
                let count = end.unwrap_or(bytes.len());
                value.try_reserve(count).map_err(|_| ENOMEM)?;
                value.extend_from_slice(&bytes[..count]);
                if end.is_some() {
                    break;
                }
                cursor = cursor.checked_add(count).ok_or(EFAULT)?;
            }
            values.try_reserve(1).map_err(|_| ENOMEM)?;
            values.push(value);
            address = address.checked_add(8).ok_or(EFAULT)?;
        }
    }
}

impl<'a> Pending<'a> {
    fn start_interpreter(
        &mut self,
        process: &Process<'a>,
        _files: &fs::Client<'a>,
        interpreter: &[u8],
        argument: &[u8],
    ) -> Result<(), Errno> {
        if self.depth >= MAX_INTERPRETERS {
            return Err(ELOOP);
        }
        let lookup = Lookup::from_name(process, crate::syscall::AT_FDCWD, interpreter.to_vec())?;
        let walk = crate::vfs::Walk::new(
            lookup.clone(),
            true,
            false,
            (process.credentials.euid != 0).then(|| process.credentials.effective()),
        )?;
        self.depth += 1;
        script_arguments(&mut self.arguments, interpreter, argument);
        self.executable = None;
        self.walk = Some(walk);
        self.lookup = lookup;
        self._anchor = None;
        Ok(())
    }

    pub fn waits<'b>(&'b self, items: &mut Vec<WaitItem<'b>>) {
        if let Some(channel) = self.blocked.as_deref() {
            items.push(WaitItem::new(channel, WRITABLE | PEER_CLOSED));
        } else if let Some(wait) = self.walk.as_ref().and_then(crate::vfs::Walk::wait) {
            items.push(wait);
        } else if let Some(wait) = self.executable.as_ref().and_then(Chain::wait) {
            items.push(wait);
        }
    }

    pub fn poll(
        &mut self,
        process: &mut Process<'a>,
        index: usize,
        files: &fs::Client<'a>,
        services: &Services<'_>,
    ) -> Option<Result<(), Errno>> {
        self.blocked = None;
        let result = self.prepare(process, files, services)?;
        let loaded = match result {
            Ok(loaded) => loaded,
            Err(EAGAIN) => {
                // Only image lookup and reads have run. Retry from the captured directory
                // after the file service has room for another request.
                self.executable = None;
                self._anchor = None;
                self.walk = match crate::vfs::Walk::new(
                    self.lookup.clone(),
                    true,
                    false,
                    (process.credentials.euid != 0).then(|| process.credentials.effective()),
                ) {
                    Ok(walk) => Some(walk),
                    Err(error) => return Some(Err(error)),
                };
                self.blocked = Some(files.shared_channel());
                return None;
            }
            Err(error) => return Some(Err(error)),
        };
        self.install(process, index, files, services, loaded)
    }

    fn prepare(
        &mut self,
        process: &Process<'a>,
        files: &fs::Client<'a>,
        services: &Services<'_>,
    ) -> Option<Result<crate::process::image::Images, Errno>> {
        if let Some(walk) = self.walk.as_mut() {
            let resolved = match walk.poll(process, files, services)? {
                Ok(resolved) => resolved,
                Err(error) => return Some(Err(error)),
            };
            if resolved.local {
                return Some(Err(crate::syscall::abi::EACCES));
            }
            self.arguments.path = resolved.path;
            let executable =
                match Executable::new(files, resolved.lookup.directory(), &resolved.lookup.name) {
                    Ok(executable) => executable,
                    Err(err) => return Some(Err(error(err))),
                };
            self._anchor = resolved.lookup.anchor;
            self.walk = None;
            self.executable = Some(Chain::new(executable));
        }
        match self.executable.as_mut().unwrap().poll(
            process.supervisor,
            files,
            process.machine,
            services,
            &process.executables,
            Some(process),
        ) {
            Ok(loaded) => loaded.map(Ok),
            Err(err) => Some(Err(error(err))),
        }
    }

    fn install(
        &mut self,
        process: &mut Process<'a>,
        index: usize,
        files: &fs::Client<'a>,
        services: &Services<'_>,
        loaded: crate::process::image::Images,
    ) -> Option<Result<(), Errno>> {
        if loaded.main.bytes.starts_with(b"#!") {
            return match parse_script(&loaded.main.bytes).map_err(error).and_then(
                |(interpreter, argument)| {
                    self.start_interpreter(process, files, interpreter, argument)
                },
            ) {
                Ok(()) => self.poll(process, index, files, services),
                Err(error) => Some(Err(error)),
            };
        }
        Some((|| {
            let image = Image::parse(&loaded.main.bytes, process.machine).map_err(error)?;
            let interpreter = loaded
                .interpreter
                .as_ref()
                .map(|loaded| Image::parse_at(&loaded.bytes, process.machine, image.end()))
                .transpose()
                .map_err(error)?;
            if interpreter
                .as_ref()
                .is_some_and(|interpreter| interpreter.interpreter.is_some())
            {
                return Err(ENOEXEC);
            }
            let keys = (
                loaded.main.key,
                loaded.interpreter.as_ref().and_then(|item| item.key),
            );
            replace(
                process,
                index,
                &ImageSet { image, interpreter },
                keys,
                &self.arguments,
                loaded.main.random.as_ref(),
                self.name,
            )?;
            process
                .address_space
                .retain_executable(loaded.main.executable);
            Ok(())
        })())
    }
}

fn replace(
    process: &mut Process<'_>,
    index: usize,
    images: &ImageSet<'_>,
    keys: (
        Option<crate::memory::cache::ImageKey>,
        Option<crate::memory::cache::ImageKey>,
    ),
    arguments: &Arguments,
    random: Option<&[u8; 16]>,
    name: [u8; TASK_COMM_LEN],
) -> Result<(), Errno> {
    let entry = images.entry();
    let (space, stack) = AddressSpace::load(
        process.supervisor,
        images,
        arguments,
        crate::memory::LoadContext {
            keys,
            cache: &process.executables,
            random,
            stack: process.limits.stack(),
            address_space_limit: process.limits.address_space(),
            registry: process.address_space.registry(),
            vdso: Some(&process.vdso),
        },
    )
    .map_err(error)?;
    // execve keeps the scheduling policy and nice value of the replaced thread.
    let scheduling = Rc::new(core::cell::Cell::new(
        process.threads[index].scheduling.get(),
    ));
    let initial_state = process.machine.initial(entry, stack);
    let restricted = space
        .create_restricted(UserEntry {
            pc: entry as u64,
            stack_pointer: stack as u64,
            thread_pointer: 0,
            argument: 0,
        })
        .map_err(super::error)?;
    process.fast_filter.rebind(&space).map_err(|_| EIO)?;
    let personality = process.threads[index].personality;
    let no_new_privs = process.threads[index].no_new_privs;
    let thread_signals = Rc::clone(&process.threads[index].signals);
    // Stop old user threads before releasing their robust locks. The old
    // address space stays alive until all owner-death updates finish.
    if process.terminate_threads(0).is_err() {
        return Err(EIO);
    }
    for index in 0..process.threads.len() {
        process.robust_list_cleanup(index);
    }
    // Exec keeps the process CPU-time accounting, so include the retired threads.
    let current_cpu_ns = process.threads[index].cpu_ns.get();
    for thread in &process.threads {
        let cpu_ns = thread.cpu_ns.get();
        process.cpu_ns = process.cpu_ns.saturating_add(cpu_ns);
        process.namespace.remove_thread(thread.tid, cpu_ns);
    }
    if let Some(record) = process
        .namespace
        .processes
        .borrow_mut()
        .get_mut(&process.pid)
    {
        record.usage.cpu_ns = process.cpu_ns;
    }
    let perf_clock = process.threads[index].perf_clock.take();
    process.threads.clear();
    process.has_exited_threads = false;
    process.signals.borrow_mut().exec();
    process
        .timers
        .posix
        .clear(&mut process.signals.borrow_mut().pending);
    process.signal_return = None;
    {
        let mut signals = thread_signals.borrow_mut();
        signals.altstack = Default::default();
        signals.suspended_mask = None;
        signals.restart = None;
        signals.restart_frames.clear();
    }
    let cpu_ns = Rc::new(core::cell::Cell::new(0));
    if let Some(clock) = &perf_clock {
        clock.retire(current_cpu_ns, Some(Rc::clone(&cpu_ns)));
    }
    process.namespace.register_thread(
        process.pid,
        process.pid,
        &cpu_ns,
        &thread_signals,
        &scheduling,
        name,
    );
    process.detach_shared_memory();
    if process.address_space.is_attached() {
        let _ = process.supervisor.detach_restricted();
        crate::memory::set_attached_task(0);
    }
    process.address_space = space;
    process.restricted_pool.clear();
    process.threads.push(Thread {
        restricted,
        tid: process.pid,
        personality,
        no_new_privs,
        cpu_ns,
        perf_clock: core::cell::RefCell::new(perf_clock),
        scheduling,
        clear_tid: 0,
        robust_list: 0,
        pending: None,
        signals: thread_signals,
        held: None,
        next_enter: Some(crate::process::EnterMode::Full(Box::new(initial_state))),
        last_info: None,
        vfork: None,
        yielded: false,
        exited: false,
        exit_status: 0,
    });
    process.files.close_on_exec(|inode| {
        process.namespace.record_locks.close(process.pid, inode);
    });
    // Interval timers survive exec, but previous threads' CPU time is not carried over.
    process.timers.rebase_cpu(process.cpu_time_ns());
    // Exec resets process-wide membarrier registrations.
    process.membarrier = Default::default();
    process.program.clone_from(&arguments.path);
    process.argv.clone_from(&arguments.argv);
    process
        .namespace
        .exec(process.pid, &arguments.path, &arguments.argv);
    if let Some(vfork) = process.vfork.take() {
        vfork.release();
    }
    process.refresh_record();
    Ok(())
}

fn error(error: Error) -> Errno {
    match error {
        Error::InvalidExecutable => ENOEXEC,
        Error::PermissionDenied => crate::syscall::abi::EACCES,
        Error::NoMemory
        | Error::Runtime(runtime::Error::Kernel(runtime::KernelError::NoMemory)) => ENOMEM,
        Error::Filesystem(error) => filesystem_error(error),
        _ => EIO,
    }
}
