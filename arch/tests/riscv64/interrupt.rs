// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use arch::boot::dtb::Dtb;
use kernel::memory::PhysRange;

pub fn boot(cpu_id: usize, dtb: usize) -> (u64, Dtb<'static>, Option<PhysRange>) {
    let pointer = arch::riscv64::boot::firmware_address(dtb) as *const u8;
    // SAFETY: The firmware DTB must be fully mapped into the boot firmware window and remain unchanged.
    let tree = unsafe { arch::boot::dtb::from_raw(pointer) }.unwrap();
    let program = tree.initramfs().unwrap();
    (cpu_id as u64, tree, program)
}
