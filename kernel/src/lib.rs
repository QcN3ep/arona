// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Privileged kernel library.

#![no_std]

extern crate alloc;

pub mod boot;
pub mod hardware;
pub mod io;
pub mod ipc;
pub mod logger;
pub mod memory;
pub mod random;
pub mod restricted;
mod syscall;
pub mod task;
pub mod thread;
pub mod trap;

pub use boot::{
    BootConsoleMapping, BootData, BootInfo, BootProgram, ImageSegment, KernelImage, ProgramSegment,
    boot_kernel, register_early_console,
};
pub use hardware::info::*;
pub use log;
