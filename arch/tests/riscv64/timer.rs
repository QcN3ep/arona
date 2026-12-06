// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use core::arch::naked_asm;

/// # Safety
///
/// `cpu` must identify the executing hart and `dtb` must reference the firmware DTB mapped into the boot firmware window.
pub unsafe fn configure_timer(cpu: usize, dtb: usize) -> Option<u64> {
    let address = arch::riscv64::boot::firmware_address(dtb);
    // SAFETY: The caller guarantees the firmware DTB stays mapped and immutable in the boot firmware window.
    let parsed = unsafe { arch::boot::dtb::from_raw(address as *const u8) }.unwrap();
    if parsed.riscv_has_extension(cpu as u64, "sstc").unwrap() {
        // SAFETY: The firmware DTB advertises `sstc` for the executing hart.
        unsafe { arch::riscv64::enable_sstc() };
    }
    parsed.timebase_frequency().unwrap()
}

#[unsafe(naked)]
pub extern "C" fn round_trip() -> usize {
    naked_asm!(
        "addi sp, sp, -16",
        "sd s0, 0(sp)",
        "li t0, 11",
        "li t1, 12",
        "li a0, 21",
        "li a1, 22",
        "li s0, 31",
        "wfi",
        "csrsi sstatus, 2",
        "csrci sstatus, 2",
        "li t2, 11",
        "bne t0, t2, 2f",
        "li t2, 12",
        "bne t1, t2, 2f",
        "li t2, 21",
        "bne a0, t2, 2f",
        "li t2, 22",
        "bne a1, t2, 2f",
        "li t2, 31",
        "bne s0, t2, 2f",
        "li a0, 0",
        "j 3f",
        "2:",
        "li a0, 1",
        "3:",
        "ld s0, 0(sp)",
        "addi sp, sp, 16",
        "ret",
    );
}
