// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Argument snapshots and image replacement for execve.

use crate::{
    Error, Services,
    elf::{Image, ImageSet},
    memory::AddressSpace,
    process::{
        Process, Thread,
        image::{Chain, Executable, MAX_INTERPRETERS, parse_script, script_arguments},
    },
    protocol::Arguments,
    syscall::{
        Operation, Outcome,
        abi::{EFAULT, EIO, ELOOP, ENOEXEC, ENOMEM, Errno},
        file::{filesystem_error, path::Lookup},
    },
};
use alloc::{boxed::Box, rc::Rc, vec::Vec};
use runtime::{Call, Handle, Rights, thread::UserEntry};

pub(in crate::syscall) struct Pending<'a> {
    executable: Option<Chain<'a>>,
    walk: Option<crate::vfs::Walk<'a>>,
    arguments: Arguments,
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
            executable: None,
            walk: Some(crate::vfs::Walk::new(
                lookup,
                true,
                false,
                (process.credentials.euid != 0).then(|| process.credentials.effective()),
            )?),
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
            lookup,
            true,
            false,
            (process.credentials.euid != 0).then(|| process.credentials.effective()),
        )?;
        self.depth += 1;
        script_arguments(&mut self.arguments, interpreter, argument);
        self.executable = None;
        self.walk = Some(walk);
        self._anchor = None;
        Ok(())
    }

    pub fn call(&self) -> Option<&Handle<Call>> {
        self.walk
            .as_ref()
            .and_then(crate::vfs::Walk::call)
            .or_else(|| self.executable.as_ref().and_then(Chain::call))
    }

    pub fn poll(
        &mut self,
        process: &mut Process<'a>,
        index: usize,
        files: &fs::Client<'a>,
        services: &Services<'_>,
    ) -> Option<Result<(), Errno>> {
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
        let loaded = match self.executable.as_mut().unwrap().poll(
            files,
            process.machine,
            services,
            &process.executables,
            Some(process),
        ) {
            Ok(Some(loaded)) => loaded,
            Ok(None) => return None,
            Err(err) => return Some(Err(error(err))),
        };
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
            )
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
) -> Result<(), Errno> {
    let entry = images.entry();
    let (space, stack) = AddressSpace::load(
        process.supervisor,
        &process.port,
        images,
        arguments,
        crate::memory::LoadContext {
            keys,
            cache: &process.executables,
            random,
            stack: process.limits.stack(),
            address_space_limit: process.limits.address_space(),
            registry: process.address_space.registry(),
        },
    )
    .map_err(error)?;
    // execve keeps the scheduling policy and nice value of the replaced thread.
    let (policy, nice, priority) = (
        process.threads[index].policy,
        process.threads[index].nice,
        process.threads[index].priority,
    );
    let (native, native_id) = space
        .spawn_thread(
            UserEntry {
                pc: entry as u64,
                stack_pointer: stack as u64,
                thread_pointer: 0,
                argument: 0,
            },
            &process.machine.initial(entry, stack),
            process.threads[index].scheduling(),
            Rights::WAIT | Rights::SET_STATE | Rights::READ | Rights::TERMINATE | Rights::INTERRUPT,
            &[],
        )
        .map_err(super::error)?;
    let native = Rc::new(native);
    if let Err(error) = process.namespace.watch_thread(native_id, &native) {
        native.terminate_with_snapshot(0).map_err(super::error)?;
        return Err(super::error(error));
    }
    let thread_signals = Rc::clone(&process.threads[index].signals);
    // Stop old user threads before releasing their robust locks. The old
    // address space stays alive until all owner-death updates finish.
    if process.terminate_threads(0).is_err() {
        process.namespace.unwatch_thread(native_id);
        return Err(EIO);
    }
    for index in 0..process.threads.len() {
        process.robust_list_cleanup(index);
    }
    // Exec keeps the process CPU-time accounting, so include the retired threads.
    for thread in &process.threads {
        process.cpu_ns = process
            .cpu_ns
            .saturating_add(thread.final_snapshot.map_or(0, |snapshot| snapshot.cpu_ns));
        process.namespace.remove_thread(thread.tid);
    }
    if let Some(record) = process
        .namespace
        .processes
        .borrow_mut()
        .get_mut(&process.pid)
    {
        record.usage.cpu_ns = process.cpu_ns;
    }
    process.threads.clear();
    process.has_exited_threads = false;
    process.signals.borrow_mut().exec();
    process.signal_return = None;
    {
        let mut signals = thread_signals.borrow_mut();
        signals.altstack = Default::default();
        signals.suspended_mask = None;
        signals.restart = None;
        signals.restart_frames.clear();
    }
    process.namespace.register_thread(
        process.pid,
        process.pid,
        native_id,
        0,
        &native,
        &thread_signals,
    );
    process.detach_shared_memory();
    process.address_space = space;
    process.threads.push(Thread {
        native,
        native_id,
        tid: process.pid,
        policy,
        nice,
        priority,
        clear_tid: 0,
        robust_list: 0,
        pending: None,
        signals: thread_signals,
        held: None,
        vfork: None,
        interrupt_requested: false,
        exited: false,
        final_snapshot: None,
    });
    process.files.close_on_exec();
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
        _ => crate::syscall::abi::EIO,
    }
}
