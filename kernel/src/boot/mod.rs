// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Boot data definitions and kernel entry.

mod console;
pub mod dtb;
mod image;
pub mod initramfs;
mod memory;
mod program;

pub use console::{BootConsoleMapping, register_early_console};
pub use image::*;
pub use program::{BootData, BootProgram, ProgramSegment};

use crate::{hardware::info::HardwareInfo, thread::scheduler};

#[derive(Clone, Copy, Debug)]
pub struct BootInfo<'boot> {
    pub boot_cpu_id: u64,
    pub kernel_image: KernelImage,
    pub early_console: Option<BootConsoleMapping>,
    pub hardware: &'boot HardwareInfo,
    pub init: Option<&'boot dyn BootProgram>,
    pub initramfs: Option<BootData>,
}

pub fn prepare_boot_info(
    boot_cpu_id: u64,
    kernel_image: KernelImage,
    hardware: &mut HardwareInfo,
) -> Result<BootInfo<'_>, &'static str> {
    if !hardware
        .cpus
        .iter()
        .any(|cpu| cpu.hardware_id == boot_cpu_id)
    {
        return Err("boot CPU is missing from the hardware description");
    }
    hardware.memory.reserve(
        kernel_image.physical,
        crate::memory::MemoryRegionState::Reserved,
    )?;
    Ok(BootInfo {
        boot_cpu_id,
        kernel_image,
        early_console: None,
        hardware,
        init: None,
        initramfs: None,
    })
}

pub fn boot_kernel(info: BootInfo<'_>) -> ! {
    log::info!("Entering kernel");
    memory::initialize(&info)
        .unwrap_or_else(|error| panic!("failed to initialize memory: {error:?}"));
    log::info!("Memory initialized");
    crate::random::initialize(info.hardware.random_seed.as_ref().map(|seed| &seed.0));
    let image = info.kernel_image;
    let stack = crate::memory::VirtRange {
        start: image.data.virtual_start
            + (image.boot_stack.start - image.data.physical.start) as usize,
        end: image.data.virtual_start + (image.boot_stack.end - image.data.physical.start) as usize,
    };
    crate::hardware::trap()
        .install(stack, crate::trap::dispatch)
        .unwrap_or_else(|error| panic!("failed to install trap entry: {error:?}"));
    log::info!("Trap initialized");
    crate::hardware::interrupt_controller()
        .initialize(
            info.hardware,
            info.boot_cpu_id,
            &crate::hardware::mmio::DeviceMapper::new(info.hardware),
        )
        .unwrap_or_else(|error| panic!("failed to initialize interrupt controller: {error:?}"));
    log::info!("Interrupt controller initialized");
    crate::hardware::timer()
        .initialize(info.hardware.timebase_frequency_hz)
        .unwrap_or_else(|error| panic!("failed to initialize timer: {error:?}"));
    crate::logger::LOGGER.enable_timestamps(|| {
        let _interrupts = crate::hardware::cpu::InterruptGuard::new();
        crate::hardware::timer().now_ns().ok()
    });
    log::info!("Timer initialized");
    scheduler::initialize()
        .unwrap_or_else(|error| panic!("failed to initialize scheduler: {error:?}"));
    log::info!("Scheduler initialized");
    let init = info.init.expect("boot information is missing init");
    let initramfs = info
        .initramfs
        .expect("boot information is missing initramfs");
    let devices = crate::device::DeviceSet::initialize(info.hardware)
        .unwrap_or_else(|error| panic!("failed to initialize device resources: {error:?}"));
    program::start(init, initramfs, devices, info.kernel_image.physical)
        .unwrap_or_else(|error| panic!("failed to start init: {error}"));
    console::detach().unwrap_or_else(|error| panic!("failed to detach early console: {error}"));
    log::debug!("Early console detached");
    scheduler::run()
}
