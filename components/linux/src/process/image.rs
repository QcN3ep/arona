// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Asynchronous reads of executable files, script interpreters, and startup entropy.

use alloc::{rc::Rc, vec::Vec};
use core::cell::RefCell;
use fs::ReadAt;
use runtime::{
    Handle, Task,
    ipc::{READABLE, WaitItem},
};

use crate::{
    Error, Services,
    elf::{Image, Machine, PAGE_SIZE},
    memory::cache::{ExecutableCache, ImageKey, ReadFlight, ReadFollower, ReadReservation},
    protocol::Arguments,
};

/// The maximum number of nested script interpreters accepted during startup and `execve`.
pub(crate) const MAX_INTERPRETERS: usize = 4;
const READ_CHUNK: usize = 64 * PAGE_SIZE;

pub(crate) struct Executable<'a> {
    stage: Stage<'a>,
    random: bool,
}

enum Stage<'a> {
    Open(fs::client::PendingNode<'a>),
    Check {
        file: Option<fs::File<'a>>,
        pending: fs::client::PendingExecutableMetadata,
    },
    AwaitRead {
        file: Option<fs::File<'a>>,
        key: ImageKey,
        read: ReadFollower,
    },
    Read(Reading<'a>),
    Entropy {
        executable: Rc<fs::client::FileConnection>,
        bytes: Rc<[u8]>,
        key: Option<ImageKey>,
        request: devmgr::rng::PendingRead,
        random: Vec<u8>,
    },
    Ready(Option<Loaded>),
}

pub(crate) struct Loaded {
    pub executable: Rc<fs::client::FileConnection>,
    pub bytes: Rc<[u8]>,
    pub key: Option<ImageKey>,
    pub random: Option<[u8; 16]>,
}

pub(crate) struct Images {
    pub main: Loaded,
    pub interpreter: Option<Loaded>,
}

/// Reads an executable and its `PT_INTERP` interpreter in sequence.
pub(crate) struct Chain<'a> {
    executable: Executable<'a>,
    main: Option<Loaded>,
    interpreter: Option<Executable<'a>>,
    interpreter_path: Option<crate::vfs::Walk<'a>>,
    interpreter_anchor: Option<Rc<crate::file::OpenFileDescription<'a>>>,
}

struct Reading<'a> {
    file: fs::File<'a>,
    key: Option<ImageKey>,
    pending: fs::client::PendingRead,
    bytes: Vec<u8>,
    // Dropping the read wakes followers after publication, failure, or cancellation.
    _flight: Option<Rc<ReadFlight>>,
}

impl<'a> Chain<'a> {
    pub fn new(executable: Executable<'a>) -> Self {
        Self {
            executable,
            main: None,
            interpreter: None,
            interpreter_path: None,
            interpreter_anchor: None,
        }
    }

    pub fn poll(
        &mut self,
        task: &Handle<Task>,
        files: &fs::Client<'a>,
        machine: Machine,
        services: &Services<'_>,
        cache: &RefCell<ExecutableCache>,
        process: Option<&super::Process<'a>>,
    ) -> Result<Option<Images>, Error> {
        let credentials = process.map_or_else(super::AccessIdentity::root, |process| {
            process.credentials.effective()
        });
        if self.main.is_none() {
            let Some(loaded) = self.executable.poll(task, services, cache, &credentials)? else {
                return Ok(None);
            };
            if loaded.bytes.starts_with(b"#!") {
                return Ok(Some(Images {
                    main: loaded,
                    interpreter: None,
                }));
            }
            let image = Image::parse(&loaded.bytes, machine)?;
            if let Some(path) = image.interpreter {
                if let Some(process) = process {
                    let lookup = crate::vfs::Lookup::from_name(
                        process,
                        crate::syscall::AT_FDCWD,
                        path.to_vec(),
                    )
                    .map_err(|_| Error::InvalidExecutable)?;
                    self.interpreter_path = Some(
                        crate::vfs::Walk::new(
                            lookup,
                            true,
                            false,
                            (process.credentials.euid != 0)
                                .then(|| process.credentials.effective()),
                        )
                        .map_err(|_| Error::InvalidExecutable)?,
                    );
                } else {
                    self.interpreter = Some(Executable::interpreter(files, path)?);
                }
            }
            self.main = Some(loaded);
        }
        if let Some(walk) = self.interpreter_path.as_mut() {
            let Some(resolved) = walk.poll(process.ok_or(Error::InvalidRequest)?, files, services)
            else {
                return Ok(None);
            };
            let resolved = resolved.map_err(|error| match error {
                crate::syscall::abi::ENOENT => Error::Filesystem(fs::Error::NotFound),
                crate::syscall::abi::EACCES => Error::PermissionDenied,
                crate::syscall::abi::EAGAIN => Error::Filesystem(fs::Error::Runtime(
                    runtime::Error::Kernel(runtime::KernelError::WouldBlock),
                )),
                _ => Error::InvalidExecutable,
            })?;
            if resolved.local {
                return Err(Error::PermissionDenied);
            }
            self.interpreter = Some(Executable::open(
                files,
                resolved.lookup.directory(),
                &resolved.lookup.name,
                false,
            )?);
            self.interpreter_anchor = resolved.lookup.anchor;
            self.interpreter_path = None;
        }
        let interpreter = match &mut self.interpreter {
            Some(executable) => match executable.poll(task, services, cache, &credentials)? {
                Some(loaded) => Some(loaded),
                None => return Ok(None),
            },
            None => None,
        };
        Ok(Some(Images {
            main: self.main.take().ok_or(Error::InvalidExecutable)?,
            interpreter,
        }))
    }

    pub fn wait(&self) -> Option<WaitItem<'_>> {
        if let Some(walk) = &self.interpreter_path {
            return walk.wait();
        }
        self.interpreter.as_ref().unwrap_or(&self.executable).wait()
    }
}

impl<'a> Executable<'a> {
    pub fn new(
        files: &fs::Client<'a>,
        directory: Option<&fs::Directory<'a>>,
        path: &[u8],
    ) -> Result<Self, Error> {
        Self::open(files, directory, path, true)
    }

    pub fn interpreter(files: &fs::Client<'a>, path: &[u8]) -> Result<Self, Error> {
        Self::open(files, None, path, false)
    }

    fn open(
        files: &fs::Client<'a>,
        directory: Option<&fs::Directory<'a>>,
        path: &[u8],
        random: bool,
    ) -> Result<Self, Error> {
        let request = files.start_open_at(
            directory,
            path,
            fs::OpenOptions {
                path_only: false,
                write: false,
                create: false,
                exclusive: false,
                truncate: false,
                permissions: 0,
            },
            true,
            false,
        )?;
        Ok(Self {
            stage: Stage::Open(request),
            random,
        })
    }

    pub fn wait(&self) -> Option<WaitItem<'_>> {
        let call = match &self.stage {
            Stage::Open(request) => return request.wait_item(),
            Stage::Check { pending, .. } => Some(pending.call()),
            Stage::AwaitRead { read, .. } => return Some(read.wait()),
            Stage::Read(read) => read.pending.call(),
            Stage::Entropy { request, .. } => Some(request.call()),
            Stage::Ready(_) => None,
        };
        call.map(|call| WaitItem::new(call, READABLE))
    }

    pub fn poll(
        &mut self,
        task: &Handle<Task>,
        services: &Services<'_>,
        cache: &RefCell<ExecutableCache>,
        credentials: &super::AccessIdentity,
    ) -> Result<Option<Loaded>, Error> {
        loop {
            match &mut self.stage {
                Stage::Open(request) => {
                    if let Some(node) = completed(request.try_complete())? {
                        let fs::client::OpenedNode::File(file) = node else {
                            return Err(Error::PermissionDenied);
                        };
                        let pending = file.start_exec_metadata()?;
                        self.stage = Stage::Check {
                            file: Some(file),
                            pending,
                        };
                    }
                }
                Stage::Check { file, pending } => {
                    if let Some(metadata) = completed(pending.try_complete())? {
                        crate::syscall::file::access::permit_mode(
                            metadata.mode,
                            metadata.uid,
                            metadata.gid,
                            crate::syscall::file::access::X_OK,
                            credentials,
                        )
                        .map_err(|_| Error::PermissionDenied)?;
                        let file = file.take().unwrap();
                        let key = (metadata.revision != 0).then_some(ImageKey {
                            device: metadata.device,
                            inode: metadata.inode,
                            size: metadata.size,
                            revision: metadata.revision,
                        });
                        self.stage = start_read(task, file, key, cache, self.random, services)?;
                    }
                }
                Stage::AwaitRead { file, key, read } => {
                    if read.ready() {
                        self.stage = start_read(
                            task,
                            file.take().unwrap(),
                            Some(*key),
                            cache,
                            self.random,
                            services,
                        )?;
                    }
                }
                Stage::Read(read) => {
                    if read.poll()? {
                        let bytes: Rc<[u8]> = core::mem::take(&mut read.bytes).into();
                        let key = read.key.filter(|key| bytes.len() as u64 == key.size);
                        if let Some(key) = key {
                            cache.borrow_mut().insert_bytes(key, Rc::clone(&bytes));
                        }
                        self.stage =
                            finish_bytes(read.file.identity(), bytes, key, self.random, services)?;
                    }
                }
                Stage::Entropy {
                    executable,
                    bytes,
                    key,
                    request,
                    random,
                } => match request.try_complete() {
                    Ok(data) => {
                        random.extend_from_slice(&data);
                        if random.len() == 16 {
                            self.stage = Stage::Ready(Some(Loaded {
                                executable: Rc::clone(executable),
                                bytes: Rc::clone(bytes),
                                key: *key,
                                random: Some(random.as_slice().try_into().unwrap()),
                            }));
                        } else {
                            *request = services
                                .entropy
                                .as_ref()
                                .unwrap()
                                .start_read(16 - random.len())?;
                        }
                    }
                    Err(devmgr::Error::Runtime(runtime::Error::Kernel(
                        runtime::KernelError::WouldBlock,
                    ))) => {}
                    Err(error) => return Err(error.into()),
                },
                Stage::Ready(_) => {}
            }
            if let Stage::Ready(loaded) = &mut self.stage {
                return Ok(loaded.take());
            }
            if matches!(&self.stage, Stage::Read(read) if read.pending.call().is_none()) {
                continue;
            }
            return Ok(None);
        }
    }
}

fn start_read<'a>(
    task: &Handle<Task>,
    file: fs::File<'a>,
    key: Option<ImageKey>,
    cache: &RefCell<ExecutableCache>,
    random: bool,
    services: &Services<'_>,
) -> Result<Stage<'a>, Error> {
    let mut flight = None;
    if let Some(key) = key {
        let mut cache = cache.borrow_mut();
        if let Some(bytes) = cache.get_bytes(key) {
            return finish_bytes(file.identity(), bytes, Some(key), random, services);
        }
        match cache.reserve_read(task, key) {
            Some(ReadReservation::Leader(leader)) => flight = Some(leader),
            Some(ReadReservation::Follower(read)) => {
                return Ok(Stage::AwaitRead {
                    file: Some(file),
                    key,
                    read,
                });
            }
            None => {}
        }
    }
    Ok(Stage::Read(Reading::new(file, key, flight)?))
}

fn finish_bytes<'a>(
    executable: Rc<fs::client::FileConnection>,
    bytes: Rc<[u8]>,
    key: Option<ImageKey>,
    random: bool,
    services: &Services<'_>,
) -> Result<Stage<'a>, Error> {
    if random && let Some(source) = &services.entropy {
        return Ok(Stage::Entropy {
            executable,
            bytes,
            key,
            request: source.start_read(16)?,
            random: Vec::new(),
        });
    }
    let seed = if random {
        let mut seed = [0; 16];
        match services
            .generator
            .as_ref()
            .map(|generator| generator.random(&mut seed))
            .transpose()
        {
            Ok(Some(())) => Some(seed),
            Ok(None) | Err(runtime::Error::Kernel(runtime::KernelError::InvalidState)) => None,
            Err(error) => return Err(error.into()),
        }
    } else {
        None
    };
    Ok(Stage::Ready(Some(Loaded {
        executable,
        bytes,
        key,
        random: seed,
    })))
}

fn completed<T>(result: Result<T, fs::Error>) -> Result<Option<T>, Error> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(fs::Error::Runtime(runtime::Error::Kernel(runtime::KernelError::WouldBlock))) => {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/fs/binfmt_script.c?h=v6.12
pub(crate) fn parse_script(bytes: &[u8]) -> Result<(&[u8], &[u8]), Error> {
    let line = &bytes[2..bytes.len().min(256)];
    let end = line.iter().position(|byte| matches!(byte, b'\n' | 0));
    let mut line = &line[..end.unwrap_or(line.len())];
    while line
        .first()
        .is_some_and(|byte| matches!(byte, b' ' | b'\t'))
    {
        line = &line[1..];
    }
    let split = line.iter().position(|byte| matches!(byte, b' ' | b'\t'));
    if line.is_empty() || (end.is_none() && bytes.len() >= 256 && split.is_none()) {
        return Err(Error::InvalidExecutable);
    }
    let (interpreter, mut argument) = line.split_at(split.unwrap_or(line.len()));
    while argument
        .first()
        .is_some_and(|byte| matches!(byte, b' ' | b'\t'))
    {
        argument = &argument[1..];
    }
    while argument
        .last()
        .is_some_and(|byte| matches!(byte, b' ' | b'\t'))
    {
        argument = &argument[..argument.len() - 1];
    }
    Ok((interpreter, argument))
}

/// Rewrites startup arguments for a script interpreter: the interpreter replaces `argv[0]`,
/// the optional shebang argument and the script path follow it, and the original arguments
/// continue from index 1.
///
/// `argv` should contain at least one entry; an empty vector omits trailing caller arguments.
pub(crate) fn script_arguments(arguments: &mut Arguments, interpreter: &[u8], argument: &[u8]) {
    let script = core::mem::replace(&mut arguments.path, interpreter.to_vec());
    let mut argv = alloc::vec![interpreter.to_vec()];
    if !argument.is_empty() {
        argv.push(argument.to_vec());
    }
    argv.push(script);
    if !arguments.argv.is_empty() {
        argv.extend(arguments.argv.drain(1..));
    }
    arguments.argv = argv;
}

impl<'a> Reading<'a> {
    fn new(
        file: fs::File<'a>,
        key: Option<ImageKey>,
        flight: Option<Rc<ReadFlight>>,
    ) -> Result<Self, Error> {
        if file.is_empty() {
            return Err(Error::InvalidExecutable);
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(file.len())
            .map_err(|_| Error::NoMemory)?;
        let pending = file.start_read_at(0, file.len().min(READ_CHUNK))?;
        Ok(Self {
            file,
            key,
            pending,
            bytes,
            _flight: flight,
        })
    }

    fn poll(&mut self) -> Result<bool, Error> {
        let Some(chunk) = completed(self.pending.try_complete())? else {
            return Ok(false);
        };
        if chunk.is_empty() {
            return Err(Error::InvalidExecutable);
        }
        self.bytes.extend_from_slice(&chunk);
        if self.bytes.len() > self.file.len() {
            return Err(Error::InvalidExecutable);
        }
        if self.bytes.len() == self.file.len() {
            return Ok(true);
        }
        self.pending = self.file.start_read_at(
            self.bytes.len(),
            (self.file.len() - self.bytes.len()).min(READ_CHUNK),
        )?;
        Ok(false)
    }
}
