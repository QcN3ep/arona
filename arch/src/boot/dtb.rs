// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Unsafe physical-pointer wrapper around the kernel DTB parser.

pub use kernel::boot::dtb::{Dtb, Error, MAX_DTB_SIZE};

/// # Safety
///
/// `dtb` must point to a complete DTB, and its memory must remain readable and unchanged within `'a`.
pub unsafe fn from_raw<'a>(dtb: *const u8) -> Result<Dtb<'a>, Error> {
    if dtb.is_null() || !(dtb as usize).is_multiple_of(8) {
        return Err("invalid DTB pointer".into());
    }
    // SAFETY: The DTB header must be readable and u32-aligned.
    let size = u32::from_be(unsafe { dtb.add(4).cast::<u32>().read() }) as usize;
    if size > MAX_DTB_SIZE {
        return Err("FDT exceeds 1 MiB".into());
    }
    // SAFETY: The `size` bytes starting at `dtb` must remain readable and unchanged within `'a`.
    Dtb::from_bytes(unsafe { core::slice::from_raw_parts(dtb, size) })
}
