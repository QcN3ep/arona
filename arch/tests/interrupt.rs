// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(support::run)]
#![reexport_test_harness_main = "test_main"]

mod support;

#[cfg(feature = "runtime-tests")]
extern crate alloc;

#[cfg(feature = "runtime-tests")]
#[path = "device/pci.rs"]
mod pci;

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use arch::mmio::Uart;
use kernel::{
    HardwareInfo, HardwareInterruptInfo,
    hardware::{
        self,
        cpu::InterruptState,
        interrupt::InterruptError,
        mmio::{DeviceMapper, MmioMapper},
        mmu::{PAGE_SIZE, PageTableEntry},
    },
    memory::{self, AddressSpace, Frame, MemoryError, MemoryRegionState, VirtRange},
    trap::{Trap, TrapEvent, TrapOrigin, TrapOutcome},
};
use spin::Once;

#[cfg(target_arch = "riscv64")]
#[path = "riscv64/interrupt.rs"]
mod isa;
#[cfg(target_arch = "loongarch64")]
#[path = "loongarch64/interrupt.rs"]
mod isa;

#[cfg(target_arch = "riscv64")]
const UART: usize = arch::riscv64::boot::UART_ADDRESS;
#[cfg(target_arch = "loongarch64")]
const UART: usize = arch::loongarch64::boot::UART_ADDRESS;

const MILLISECOND: u64 = 1_000_000;
static BOOT_FIRST: AtomicUsize = AtomicUsize::new(0);
static BOOT_SECOND: AtomicUsize = AtomicUsize::new(0);
static INTERRUPTS: AtomicUsize = AtomicUsize::new(0);
static DEVICE_TESTS: AtomicBool = AtomicBool::new(false);
static MODE: AtomicUsize = AtomicUsize::new(0);
static IRQ: Once<HardwareInterruptInfo> = Once::new();
#[cfg(feature = "runtime-tests")]
static PROGRAM: Once<alloc::vec::Vec<u8>> = Once::new();
static mut HARDWARE: HardwareInfo = HardwareInfo::new();

unsafe extern "C" {
    static _sbss: u8;
    static _ebss: u8;
    static _boot_stack_bottom: u8;
    static _boot_stack_top: u8;
}

/// # Safety
///
/// May only be called by the test entry point when the boot mapping and stack are valid and local interrupts are disabled; the arguments must be the values delivered by the firmware.
#[unsafe(no_mangle)]
unsafe extern "C" fn __wrap__start_native(first: usize, second: usize) -> ! {
    let start = core::ptr::addr_of!(_sbss).cast_mut();
    let length = core::ptr::addr_of!(_ebss) as usize - start as usize;
    // SAFETY: The range must be exclusive writable BSS not yet used by the boot entry point.
    unsafe { start.write_bytes(0, length) };
    uart().init().unwrap();
    BOOT_FIRST.store(first, Ordering::Relaxed);
    BOOT_SECOND.store(second, Ordering::Relaxed);
    test_main();
    loop {
        core::hint::spin_loop();
    }
}

fn run_environment(_suite: &str) {
    uart()
        .write(format_args!("Interrupt controller tests started\n"))
        .unwrap();
    #[cfg(feature = "runtime-tests")]
    let suite = _suite;
    arch::hardware::bind();
    hardware::trap()
        .install(
            VirtRange {
                start: core::ptr::addr_of!(_boot_stack_bottom) as usize,
                end: core::ptr::addr_of!(_boot_stack_top) as usize,
            },
            handle,
        )
        .unwrap();
    let (cpu_id, tree, program) = isa::boot(
        BOOT_FIRST.load(Ordering::Relaxed),
        BOOT_SECOND.load(Ordering::Relaxed),
    );
    // SAFETY: The test must exclusively own this hardware description; it is read-only after initialization.
    let hardware = unsafe { &mut *core::ptr::addr_of_mut!(HARDWARE) };
    tree.dump(hardware).unwrap();
    let image = arch::boot::kernel_image();
    arch::boot::prepare_boot_info(cpu_id, image, hardware).unwrap();
    if let Some(range) = program {
        hardware
            .memory
            .reserve(range, MemoryRegionState::BootReserved)
            .unwrap();
    }
    initialize_memory(hardware);
    kernel::random::initialize(hardware.random_seed.as_ref().map(|seed| &seed.0));
    let device = hardware
        .devices
        .iter()
        .find(|device| device.instance_id == hardware.console.as_ref().unwrap().device)
        .unwrap();
    IRQ.call_once(|| device.interrupts[0]);
    hardware::timer()
        .initialize(hardware.timebase_frequency_hz)
        .unwrap();
    let controller = hardware::interrupt_controller();
    let mmio = DeviceMapper::new(hardware);
    mapping_lifecycle(&mmio);
    let user = AddressSpace::new().unwrap();
    assert_eq!(
        controller.claim().unwrap_err(),
        InterruptError::NotInitialized
    );
    controller.initialize(hardware, cpu_id, &mmio).unwrap();
    assert_eq!(
        controller.initialize(hardware, cpu_id, &mmio),
        Err(InterruptError::AlreadyInitialized)
    );
    user.activate().unwrap();
    lifecycle();
    memory::manager().kernel_address_space().activate().unwrap();
    drop(user);
    DEVICE_TESTS.store(true, Ordering::Relaxed);
    kernel::thread::scheduler::initialize().unwrap();
    #[cfg(feature = "runtime-tests")]
    let firmware = pci::prepare(suite, hardware);
    let devices = kernel::device::DeviceSet::initialize(hardware).unwrap();
    #[cfg(feature = "runtime-tests")]
    pci::verify(&devices, &firmware);
    let (pci_devices, behind_bridges) = testkit::run_devices(devices.clone(), hardware);
    if pci_devices != 0 {
        uart()
            .write(format_args!(
                "PCI catalog tests passed: {pci_devices} devices, {behind_bridges} behind bridges\n"
            ))
            .unwrap();
    }
    #[cfg(feature = "runtime-tests")]
    if suite != "interrupt" {
        run_program(suite, program, devices);
    }
    uart()
        .write(format_args!("Interrupt controller tests passed\n"))
        .unwrap();
}

#[testkit::ktest]
fn controller() {
    run_environment("interrupt");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest]
fn device() {
    run_environment("device");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest]
fn service() {
    run_environment("service");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest]
fn init() {
    run_environment("init");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest("Program once exited: 0 signal 0", "Shutting down")]
fn init_shutdown() {
    run_environment("init-shutdown");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest]
fn linux() {
    run_environment("linux");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest]
fn net_service() {
    run_environment("net-service");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest]
fn dma() {
    run_environment("dma");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest("DMA domain poisoned; DMA frames retained: Busy")]
fn dma_drop() {
    run_environment("dma-drop");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest("DMA domain poisoned; DMA frames retained: Busy")]
fn dma_revoke() {
    run_environment("dma-revoke");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest]
fn block() {
    run_environment("block");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest]
fn rng() {
    run_environment("rng");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest]
fn power() {
    run_environment("power");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest]
fn net() {
    run_environment("net");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest]
fn lwip() {
    run_environment("lwip");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest]
fn rtc() {
    run_environment("rtc");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest]
fn fs() {
    run_environment("fs");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest]
fn fat32() {
    run_environment("fs");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest]
fn pci_firmware() {
    run_environment("pci-firmware");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest]
fn pci_exhausted() {
    run_environment("pci-exhausted");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest]
fn pci_rollback() {
    run_environment("pci-rollback");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest]
fn uart_driver() {
    run_environment("device");
}

#[cfg(feature = "runtime-tests")]
#[testkit::ktest]
fn logger() {
    run_environment("device");
}

#[cfg(feature = "runtime-tests")]
fn run_program(
    suite: &str,
    program: Option<memory::PhysRange>,
    devices: kernel::device::DeviceSet,
) {
    if matches!(
        suite,
        "dma"
            | "dma-drop"
            | "dma-revoke"
            | "block"
            | "fs"
            | "rng"
            | "net"
            | "power"
            | "rtc"
            | "service"
            | "lwip"
    ) {
        kernel::logger::init(kernel::log::LevelFilter::Info).unwrap();
        kernel::logger::LOGGER.set_sink(&TestLog).unwrap();
    }
    if suite == "linux" {
        // Keep kernel logs available to the compatibility suite's syslog tests.
        kernel::logger::init(kernel::log::LevelFilter::Debug).unwrap();
        kernel::logger::LOGGER.set_sink(&TestLog).unwrap();
        kernel::logger::LOGGER.enable_timestamps(|| hardware::timer().now_ns().ok());
        kernel::log::info!(target: "kernel::test", "Kernel compatibility test log");
    }
    if matches!(suite, "dma-drop" | "dma-revoke") {
        testkit::run_dma_failure(&devices, suite == "dma-revoke");
    }
    let data = kernel::BootData {
        physical: program.expect("device test image is missing"),
    };
    let bytes = PROGRAM.call_once(|| {
        let mut bytes = alloc::vec![0; data.len().unwrap()];
        data.read(0, &mut bytes).unwrap();
        bytes
    });
    if matches!(suite, "init" | "init-shutdown" | "linux" | "net-service") {
        let init = kernel::boot::initramfs::find_init(
            kernel::boot::initramfs::Image::from_bytes(bytes, 0).unwrap(),
        )
        .unwrap()
        .data()
        .physical;
        let run = match suite {
            "init" => testkit::run_init_program,
            "init-shutdown" => testkit::run_init_shutdown_program,
            _ => testkit::run_service_program,
        };
        run(
            &bytes[init.start as usize..init.end as usize],
            bytes,
            devices,
        );
        uart()
            .write(format_args!(
                "{} service tests passed\n",
                match suite {
                    "init" => "Init",
                    "linux" => "Linux",
                    _ => "Network",
                }
            ))
            .unwrap();
    } else {
        let counts = testkit::run_device_program(bytes, devices, suite == "service");
        if counts != 0 {
            uart()
                .write(format_args!(
                    "PCI resource tests passed: {} mapped, {} 64-bit, {} INTx\n",
                    counts >> 32,
                    (counts >> 16) & 0xffff,
                    counts & 0xffff
                ))
                .unwrap();
        }
    }
    if suite == "dma" {
        uart().write(format_args!("DMA tests passed\n")).unwrap();
    }
    if suite == "block" {
        uart()
            .write(format_args!("Block driver tests passed\n"))
            .unwrap();
    }
    if suite == "fs" {
        uart()
            .write(format_args!("Filesystem tests passed\n"))
            .unwrap();
    }
    if suite == "net" {
        uart()
            .write(format_args!("Net driver tests passed\n"))
            .unwrap();
    }
    if suite == "rng" {
        uart()
            .write(format_args!("RNG driver tests passed\n"))
            .unwrap();
    }
    if suite == "lwip" {
        uart()
            .write(format_args!("lwIP loopback tests passed\n"))
            .unwrap();
    }
    if suite == "rtc" {
        uart()
            .write(format_args!("RTC driver tests passed\n"))
            .unwrap();
    }
    if suite == "service" {
        uart()
            .write(format_args!("Device service tests passed\n"))
            .unwrap();
    }
}

#[cfg(feature = "runtime-tests")]
struct TestLog;

#[cfg(feature = "runtime-tests")]
impl kernel::logger::Sink for TestLog {
    fn write(&self, record: &kernel::log::Record<'_>) -> core::fmt::Result {
        uart().write(format_args!("{}\n", record.args()))
    }
}

fn initialize_memory(hardware: &HardwareInfo) {
    memory::initialize(&hardware.memory.regions).unwrap();
    let manager = memory::manager();
    manager.initialize_kernel_address_space().unwrap();
    let space = manager.kernel_address_space();
    let mmu = hardware::mmu();
    let layout = mmu.layout();
    let shift = PAGE_SIZE.trailing_zeros() + layout.index_bits * (layout.levels - 1) as u32;
    let image = arch::boot::kernel_image();
    let address = image.text.virtual_start;
    let start = address & !((1usize << shift) - 1);
    space
        .reserve_at(VirtRange {
            start,
            end: start + (1usize << shift),
        })
        .unwrap();
    let slot = (address >> shift) & ((1 << layout.index_bits) - 1);
    let entry = mmu
        .read_entry(
            Frame::new(image.boot_tables.start).unwrap(),
            slot,
            layout.levels - 1,
        )
        .unwrap();
    mmu.write_entry(space.root(), slot, layout.levels - 1, entry)
        .unwrap();
    manager.initialize_direct_map().unwrap();
    space.activate().unwrap();
}

fn mapping_lifecycle(mmio: &impl MmioMapper) {
    let device = IRQ.get().unwrap().controller;
    let mapping = mmio.map(device, 0).unwrap();
    let range = mapping.virtual_range();
    let space = memory::manager().kernel_address_space();
    assert_eq!(
        testkit::memory::physical_address(space, range.start).unwrap(),
        Some(mapping.physical_range().start)
    );
    assert_eq!(
        testkit::memory::physical_address(space, range.end - 1).unwrap(),
        Some(mapping.physical_range().end - 1)
    );
    let attributes = space
        .query(range.start)
        .unwrap()
        .unwrap()
        .mapping
        .unwrap()
        .attributes;
    assert_eq!(attributes.memory_type, hardware::mmu().device_memory_type());
    assert!(!attributes.user_accessible);
    assert!(matches!(mmio.map(device, 0), Err(MemoryError::InUse)));
    assert_eq!(
        space.unmap(space.query(range.start).unwrap().unwrap().range),
        Err(MemoryError::InUse)
    );
    drop(mapping);
    assert!(space.query(range.start).unwrap().is_none());
    let layout = hardware::mmu().layout();
    let slot = (range.start
        >> (PAGE_SIZE.trailing_zeros() + layout.index_bits * (layout.levels - 1) as u32))
        & ((1 << layout.index_bits) - 1);
    assert!(matches!(
        hardware::mmu()
            .read_entry(space.root(), slot, layout.levels - 1)
            .unwrap(),
        PageTableEntry::Table(_)
    ));
}

fn lifecycle() {
    let controller = hardware::interrupt_controller();
    let interrupt = *IRQ.get().unwrap();
    assert!(controller.claim().unwrap().is_none());
    uart().flush().unwrap();
    uart_interrupt(true);
    wait_quiet(0);
    controller.unmask(interrupt).unwrap();
    wait_interrupts(1);

    uart_interrupt(true);
    wait_interrupts(2);
    controller.mask(interrupt.into()).unwrap();
    uart_interrupt(true);
    wait_quiet(2);
    controller.unmask(interrupt).unwrap();
    wait_interrupts(3);

    MODE.store(1, Ordering::Relaxed);
    uart_interrupt(true);
    wait_interrupts(4);
    wait_quiet(4);
    assert!(controller.claim().unwrap().is_none());
    uart_interrupt(false);
    controller.unmask(interrupt).unwrap();
    uart_interrupt(true);
    wait_interrupts(5);

    #[cfg(target_arch = "loongarch64")]
    {
        MODE.store(2, Ordering::Relaxed);
        uart_interrupt(true);
        wait_interrupts(7);
    }

    let count = INTERRUPTS.load(Ordering::Relaxed);
    MODE.store(3, Ordering::Relaxed);
    uart_interrupt(true);
    wait_interrupts(count + 1);
    wait_quiet(count + 1);
    controller.unmask(interrupt).unwrap();
    uart_interrupt(false);
    uart_interrupt(true);
    wait_interrupts(count + 2);
    controller.mask(interrupt.into()).unwrap();
    #[cfg(target_arch = "loongarch64")]
    {
        let edge = HardwareInterruptInfo {
            trigger: Some(kernel::InterruptTrigger::Edge),
            ..interrupt
        };
        controller.unmask(edge).unwrap();
        uart_interrupt(true);
        wait_interrupts(count + 3);
        uart_interrupt(true);
        wait_interrupts(count + 4);
        controller.mask(interrupt.into()).unwrap();
    }
    assert!(controller.claim().unwrap().is_none());
    assert_eq!(hardware::cpu().interrupt_state(), InterruptState::Disabled);
}

fn wait_interrupts(count: usize) {
    hardware::timer()
        .set_deadline(hardware::timer().now_ns().unwrap() + 100 * MILLISECOND)
        .unwrap();
    while INTERRUPTS.load(Ordering::Relaxed) < count {
        hardware::cpu().idle_until_interrupt();
    }
    hardware::timer().cancel().unwrap();
    assert_eq!(INTERRUPTS.load(Ordering::Relaxed), count);
}

fn wait_quiet(count: usize) {
    let deadline = hardware::timer().now_ns().unwrap() + MILLISECOND;
    while hardware::timer().now_ns().unwrap() < deadline {
        hardware::cpu().restore_interrupts(InterruptState::Enabled);
        core::hint::spin_loop();
        hardware::cpu().disable_interrupts();
    }
    assert_eq!(INTERRUPTS.load(Ordering::Relaxed), count);
}

fn handle(trap: &Trap) -> TrapOutcome {
    if DEVICE_TESTS.load(Ordering::Relaxed) {
        return testkit::handle_program(trap);
    }
    assert_eq!(trap.origin, TrapOrigin::Kernel);
    assert_eq!(
        trap.event,
        TrapEvent::ExternalInterrupt,
        "external interrupt timed out after {} interrupts",
        INTERRUPTS.load(Ordering::Relaxed)
    );
    assert_eq!(hardware::cpu().interrupt_state(), InterruptState::Disabled);
    let controller = hardware::interrupt_controller();
    let claim = controller
        .claim()
        .unwrap()
        .expect("missing interrupt source");
    let interrupt = *IRQ.get().unwrap();
    assert_eq!(claim.source(), interrupt.into());
    assert_eq!(controller.claim().unwrap_err(), InterruptError::Busy);
    assert_eq!(controller.unmask(interrupt), Err(InterruptError::Busy));
    match MODE.swap(0, Ordering::Relaxed) {
        1 => drop(claim),
        2 => claim.complete().unwrap(),
        3 => {
            controller.mask(interrupt.into()).unwrap();
            claim.complete().unwrap();
        }
        _ => {
            uart_interrupt(false);
            claim.complete().unwrap();
        }
    }
    INTERRUPTS.fetch_add(1, Ordering::Relaxed);
    TrapOutcome::Resume
}

fn uart_interrupt(enabled: bool) {
    // SAFETY: The test must exclusively own the boot UART, and accesses must follow the 16550 register layout.
    unsafe {
        ((UART + 1) as *mut u8).write_volatile(if enabled { 2 } else { 0 });
    }
    #[cfg(target_arch = "riscv64")]
    // SAFETY: The execution environment must permit executing an I/O barrier.
    unsafe {
        core::arch::asm!("fence iorw, iorw", options(nostack));
    };
    #[cfg(target_arch = "loongarch64")]
    // SAFETY: The execution environment must permit executing an I/O barrier.
    unsafe {
        core::arch::asm!("dbar 0", options(nostack));
    };
}

fn uart() -> Uart {
    // SAFETY: UART must be the boot mapping of the current ISA, and the test must have exclusive access.
    unsafe { Uart::new(UART) }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    let _ = uart().emergency_write(format_args!("Interrupt controller tests failed: {info}\n"));
    loop {
        core::hint::spin_loop();
    }
}
