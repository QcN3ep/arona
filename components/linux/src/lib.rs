// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux program loading, syscall forwarding, and lifecycle management.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

// TODO: Provide Unix domain sockets.

mod client;
pub mod elf;
mod fast_filter;
mod file;
mod limits;
mod log;
mod memory;
mod process;
mod protocol;
pub mod service;
mod shm;
mod stack;
mod syscall;
mod uts;
mod vdso;
mod vfs;

pub use client::{Control, Program, Services};
pub use log::Log;

pub(crate) const KERNEL_RELEASE: &str = "6.12.0";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidRequest,
    InvalidExecutable,
    PermissionDenied,
    NoMemory,
    Filesystem(fs::Error),
    Device(devmgr::Error),
    Runtime(runtime::Error),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExitStatus {
    pub code: u8,
    pub signal: u8,
}

impl ExitStatus {
    pub(crate) fn encode(self) -> usize {
        (usize::from(self.code) << 8) | usize::from(self.signal)
    }

    pub(crate) fn decode(raw: usize) -> Self {
        Self {
            code: (raw >> 8) as u8,
            signal: (raw & 127) as u8,
        }
    }
}

impl From<runtime::Error> for Error {
    fn from(error: runtime::Error) -> Self {
        Self::Runtime(error)
    }
}
impl From<fs::Error> for Error {
    fn from(error: fs::Error) -> Self {
        Self::Filesystem(error)
    }
}
impl From<devmgr::Error> for Error {
    fn from(error: devmgr::Error) -> Self {
        Self::Device(error)
    }
}
