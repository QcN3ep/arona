// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#![no_std]
#![no_main]

use arch::device::uart::Uart;

#[path = "perf/mappings.rs"]
mod mappings;

#[cfg(target_arch = "riscv64")]
macro_rules! perf_wrapper {
    ($name:ident, $start:literal, $end:literal, $body:path) => {
        #[unsafe(naked)]
        pub extern "C" fn $name() -> usize {
            core::arch::naked_asm!(
                ".option push",
                ".option norvc",
                ".option norelax",
                "addi sp, sp, -16",
                "sd ra, 0(sp)",
                concat!(".global ", $start),
                concat!(".set ", $start, ", ."),
                "nop",
                "call {body}",
                concat!(".global ", $end),
                concat!(".set ", $end, ", ."),
                "nop",
                "ld ra, 0(sp)",
                "addi sp, sp, 16",
                "ret",
                ".option pop",
                body = sym $body,
            );
        }
    };
}

#[cfg(target_arch = "loongarch64")]
macro_rules! perf_wrapper {
    ($name:ident, $start:literal, $end:literal, $body:path) => {
        #[unsafe(naked)]
        pub extern "C" fn $name() -> usize {
            core::arch::naked_asm!(
                "addi.d $sp, $sp, -16",
                "st.d $ra, $sp, 0",
                concat!(".global ", $start),
                concat!(".set ", $start, ", ."),
                "nop",
                "bl {body}",
                concat!(".global ", $end),
                concat!(".set ", $end, ", ."),
                "nop",
                "ld.d $ra, $sp, 0",
                "addi.d $sp, $sp, 16",
                "jr $ra",
                body = sym $body,
            );
        }
    };
}

core::arch::global_asm!(
    ".global __arona_perf_context_address",
    ".equ __arona_perf_context_address, 0x11000",
);

#[cfg(target_arch = "riscv64")]
#[path = "riscv64/perf.rs"]
mod isa;
#[cfg(target_arch = "loongarch64")]
#[path = "loongarch64/perf.rs"]
mod isa;

#[cfg(target_arch = "riscv64")]
const UART: usize = arch::riscv64::boot::UART_ADDRESS;
#[cfg(target_arch = "loongarch64")]
const UART: usize = arch::loongarch64::boot::UART_ADDRESS;

unsafe extern "C" {
    static _sbss: u8;
    static _ebss: u8;
}

/// # Safety
///
/// The boot mapping and stack must be valid, with interrupts disabled and BSS exclusively writable.
#[unsafe(no_mangle)]
unsafe extern "C" fn __wrap__start_native() -> ! {
    let start = core::ptr::addr_of!(_sbss).cast_mut();
    let length = core::ptr::addr_of!(_ebss) as usize - start as usize;
    // SAFETY: BSS is exclusively writable and has not been used since boot.
    unsafe { start.write_bytes(0, length) };
    uart().init().unwrap();
    arch::hardware::bind();
    assert_eq!(isa::empty(), 0);
    assert_eq!(isa::straight(), 4);
    assert_eq!(isa::loops(), 16);
    assert_eq!(isa::call(), 1);
    assert_eq!(isa::retry(), 75);
    assert_eq!(isa::interrupt(), 1);
    assert_eq!(isa::retranslation(), 3);
    assert_eq!(isa::source(), 12);
    mappings::prepare();
    assert_eq!(isa::mappings(), 110);
    uart()
        .write(format_args!("Perf calibration passed\n"))
        .unwrap();
    kernel::hardware::cpu().halt()
}

#[inline(never)]
extern "C" fn source_body() -> usize {
    let mut value = 0;
    for _ in 0..core::hint::black_box(4) {
        value = inline_step(value);
    }
    value
}

#[inline(always)]
fn inline_step(value: usize) -> usize {
    core::hint::black_box(value.wrapping_add(3))
}

fn uart() -> Uart {
    // SAFETY: The boot UART mapping is valid and this single-CPU program owns it exclusively.
    unsafe { Uart::new(UART) }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    let _ = uart().emergency_write(format_args!("Perf calibration failed: {info}\n"));
    kernel::hardware::cpu().halt()
}
