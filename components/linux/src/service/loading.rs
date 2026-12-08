// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use crate::process::image::{Chain, Executable, MAX_INTERPRETERS, parse_script, script_arguments};
use crate::{
    Error, Services,
    elf::{Image, ImageSet, Machine},
    file::terminal::Terminal,
    process::{Process, Shared},
    protocol::{self, Arguments},
};
use alloc::{rc::Rc, vec::Vec};
use runtime::{
    Handle, Reply, Task,
    ipc::{ReceivedMessage, WaitItem},
};

pub(super) struct Loading<'a> {
    pub id: u64,
    pub reply: Handle<Reply>,
    arguments: Arguments,
    name: [u8; crate::process::namespace::TASK_COMM_LEN],
    terminal: Rc<Terminal>,
    executable: Chain<'a>,
    interpreters: usize,
    mount: bool,
}

impl<'a> Loading<'a> {
    pub fn new(
        task: &Handle<Task>,
        files: &fs::Client<'a>,
        mut request: ReceivedMessage,
        reply: Handle<Reply>,
    ) -> Result<Self, (Error, Handle<Reply>)> {
        let decoded = (|| {
            if request.tag != protocol::RUN || !matches!(request.handles().len(), 2 | 3) {
                return Err(Error::InvalidRequest);
            }
            let (length, argc, envc, mount) = match *request.words() {
                [length, argc, envc, flags] if flags & !protocol::RUN_MOUNT == 0 => {
                    (length, argc, envc, flags & protocol::RUN_MOUNT != 0)
                }
                _ => return Err(Error::InvalidRequest),
            };
            let convert = |value| usize::try_from(value).map_err(|_| Error::InvalidRequest);
            let frames = request
                .take_handle(0)
                .unwrap()
                .downcast()
                .map_err(|_| Error::InvalidRequest)?;
            let arguments =
                Arguments::decode(&frames, convert(length)?, convert(argc)?, convert(envc)?)?;
            let mut session = || {
                devmgr::uart::Session::from_channel(
                    request
                        .take_handle(0)
                        .unwrap()
                        .downcast()
                        .map_err(|_| Error::InvalidRequest)?,
                )
                .map_err(Error::from)
            };
            let output = session()?;
            let input = if request.handles().is_empty() {
                None
            } else {
                Some(devmgr::uart::Session::from_channel(
                    request
                        .take_handle(0)
                        .unwrap()
                        .downcast()
                        .map_err(|_| Error::InvalidRequest)?,
                )?)
            };
            let stage = Chain::new(Executable::new(files, None, &arguments.path)?);
            Ok((
                arguments,
                Rc::new(Terminal::new(task, output, input)?),
                stage,
                mount,
            ))
        })();
        match decoded {
            Ok((arguments, terminal, stage, mount)) => Ok(Self {
                id: 0,
                reply,
                name: crate::process::namespace::executable_name(&arguments.path),
                arguments,
                terminal,
                executable: stage,
                interpreters: 0,
                mount,
            }),
            Err(error) => Err((error, reply)),
        }
    }

    pub fn poll(
        &mut self,
        task: &'a Handle<Task>,
        files: &fs::Client<'a>,
        machine: Machine,
        services: &Services<'_>,
        shared: &Shared<'a>,
    ) -> Result<Option<Process<'a>>, Error> {
        if let Some(loaded) =
            self.executable
                .poll(task, files, machine, services, &shared.executables, None)?
        {
            if loaded.main.bytes.starts_with(b"#!") {
                if self.interpreters >= MAX_INTERPRETERS {
                    return Err(Error::InvalidExecutable);
                }
                let (interpreter, argument) = parse_script(&loaded.main.bytes)?;
                let executable = Executable::new(files, None, interpreter)?;
                script_arguments(&mut self.arguments, interpreter, argument);
                self.interpreters += 1;
                self.executable = Chain::new(executable);
                return Ok(None);
            }
            let image = Image::parse(&loaded.main.bytes, machine)?;
            let interpreter = loaded
                .interpreter
                .as_ref()
                .map(|loaded| Image::parse_at(&loaded.bytes, machine, image.end()))
                .transpose()?;
            if interpreter
                .as_ref()
                .is_some_and(|interpreter| interpreter.interpreter.is_some())
            {
                return Err(Error::InvalidExecutable);
            }
            let keys = (
                loaded.main.key,
                loaded.interpreter.as_ref().and_then(|item| item.key),
            );
            return Process::start(
                task,
                &ImageSet { image, interpreter },
                &self.arguments,
                Rc::clone(&self.terminal),
                crate::process::StartOptions {
                    name: self.name,
                    keys,
                    random: loaded.main.random.as_ref(),
                    mount: self.mount,
                },
                shared,
            )
            .map(|mut process| {
                process
                    .address_space
                    .retain_executable(loaded.main.executable);
                Some(process)
            });
        }
        Ok(None)
    }

    pub fn waits<'b>(&'b self, items: &mut Vec<WaitItem<'b>>) {
        items.extend(self.executable.wait());
    }
}
