// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#![no_std]

pub mod boot;
pub mod mmio;

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
mod allocator;

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
mod builtins;

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
mod execution;

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
mod memory;

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
mod paging;

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
mod trap;

#[cfg(target_arch = "loongarch64")]
pub mod loongarch64;

#[cfg(target_arch = "riscv64")]
pub mod riscv64;

#[cfg(target_arch = "loongarch64")]
pub(crate) use loongarch64::cpu::io_fence;

#[cfg(target_arch = "riscv64")]
pub(crate) use riscv64::cpu::io_fence;

#[cfg(not(any(target_arch = "riscv64", target_arch = "loongarch64")))]
pub(crate) fn io_fence() {}

pub mod hardware {
    use core::mem::{align_of, size_of};

    // The empty array ensures the link section and its boundaries still exist when no capabilities are declared.
    #[used]
    #[unsafe(link_section = "arona_hardware")]
    static ANCHOR: [fn(); 0] = [];

    unsafe extern "C" {
        static __start_arona_hardware: u8;
        static __stop_arona_hardware: u8;
    }

    /// Iterate over the static binding records.
    pub fn bind() {
        let start = core::ptr::addr_of!(__start_arona_hardware);
        let end = core::ptr::addr_of!(__stop_arona_hardware);
        let length = (end as usize)
            .checked_sub(start as usize)
            .expect("invalid hardware binding boundaries");
        assert!(
            (start as usize).is_multiple_of(align_of::<fn()>())
                && length.is_multiple_of(size_of::<fn()>()),
            "invalid hardware binding layout"
        );
        // SAFETY: The boundaries must cover contiguous, function-pointer-aligned, permanently read-only fn() records.
        let bindings = unsafe {
            core::slice::from_raw_parts(start.cast::<fn()>(), length / size_of::<fn()>())
        };
        for bind in bindings {
            bind();
        }
    }
}

/// Binding records collected by the linker.
#[macro_export]
macro_rules! declare_hardware {
    ($visibility:vis static $name:ident: $ty:ty = $value:expr => $bind:path $(;)?) => {
        $visibility static $name: $ty = $value;
        const _: () = {
            #[used]
            #[unsafe(link_section = "arona_hardware")]
            static BIND: fn() = || {
                $bind(&$name).expect(concat!("hardware capability already bound: ", stringify!($name)));
            };
        };
    };
}
