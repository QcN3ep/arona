// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! LoongArch 64 ISA implementation.

pub mod boot;
pub(crate) mod cpu;
mod execution;
mod interrupt;
mod paging;
mod timer;
mod trap;
