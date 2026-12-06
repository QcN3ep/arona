// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Fast aligned memory intrinsics for bare-metal `riscv64` and `loongarch64` targets.

use core::ffi::c_int;

/// Copies `n` bytes forward from `src` to `dest`.
///
/// # Safety
///
/// `src` must be valid for `n` byte reads, `dest` must be valid for `n` byte writes, and
/// `dest` must not overlap `src` with `dest > src`.
#[inline(always)]
unsafe fn copy_bytes_forward(mut dest: *mut u8, mut src: *const u8, mut n: usize) {
    while n > 0 {
        // SAFETY: Caller guarantees `src` and `dest` are valid for `n` bytes and do not overlap in reverse.
        unsafe {
            dest.write(src.read());
            dest = dest.add(1);
            src = src.add(1);
        }
        n -= 1;
    }
}

/// Copies `n` bytes forward from `src` to `dest`.
///
/// # Safety
///
/// `src` and `dest` must be valid for `n` bytes and not overlap with `dest > src`.
#[inline(always)]
unsafe fn copy_forward(mut dest: *mut u8, mut src: *const u8, mut n: usize) {
    if n >= 8 && (((dest as usize) ^ (src as usize)) & 7) == 0 {
        let head = (8 - (dest as usize & 7)) & 7;
        // SAFETY: `head < 8 <= n`, so both regions are valid for `head` bytes and aligned afterwards.
        unsafe {
            copy_bytes_forward(dest, src, head);
            dest = dest.add(head);
            src = src.add(head);
        }
        n -= head;
        let mut d = dest.cast::<u64>();
        let mut s = src.cast::<u64>();
        while n >= 8 {
            // SAFETY: Both `d` and `s` are 8-byte aligned and at least 8 valid bytes remain.
            unsafe {
                d.write(s.read());
                d = d.add(1);
                s = s.add(1);
            }
            n -= 8;
        }
        dest = d.cast::<u8>();
        src = s.cast::<u8>();
    }
    // SAFETY: Remaining bytes lie within the validated regions.
    unsafe { copy_bytes_forward(dest, src, n) };
}

/// Copies `n` bytes backward from `src` to `dest`.
///
/// # Safety
///
/// `src` and `dest` must be valid for `n` bytes and not overlap with `dest < src`.
#[inline(always)]
unsafe fn copy_backward(dest: *mut u8, src: *const u8, mut n: usize) {
    if n >= 8 && ((((dest as usize) + n) | ((src as usize) + n)) & 7) == 0 {
        // SAFETY: `dest + n` and `src + n` are 8-byte aligned ends of valid `n`-byte regions.
        let (mut d, mut s) = unsafe { (dest.add(n).cast::<u64>(), src.add(n).cast::<u64>()) };
        while n >= 8 {
            // SAFETY: At least 8 bytes remain before `d` and `s`, both 8-byte aligned.
            unsafe {
                s = s.sub(1);
                d = d.sub(1);
                d.write(s.read());
            }
            n -= 8;
        }
    }
    while n > 0 {
        n -= 1;
        // SAFETY: `n` is within `[0, original_n)`, copying from back to front.
        unsafe { dest.add(n).write(src.add(n).read()) };
    }
}

/// Copies `n` non-overlapping bytes from `src` to `dest` and returns `dest`.
///
/// # Safety
///
/// `src` must be valid for reads of `n` bytes, `dest` must be valid for writes of `n` bytes, and
/// the two regions must not overlap.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcpy(dest: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    if n != 0 {
        // SAFETY: Caller guarantees non-overlapping, valid `n`-byte regions.
        unsafe { copy_forward(dest, src, n) };
    }
    dest
}

/// Copies `n` bytes from `src` to `dest` (handling overlap) and returns `dest`.
///
/// # Safety
///
/// `src` must be valid for reads of `n` bytes and `dest` must be valid for writes of `n` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn memmove(dest: *mut u8, src: *const u8, n: usize) -> *mut u8 {
    if n == 0 || core::ptr::eq(dest, src) {
        return dest;
    }
    if (dest as usize).wrapping_sub(src as usize) < n {
        // SAFETY: `dest` overlaps `src` with `dest > src`, so backward copy preserves source bytes.
        unsafe { copy_backward(dest, src, n) };
    } else {
        // SAFETY: Either `dest < src` or the regions do not overlap, so forward copy is safe.
        unsafe { copy_forward(dest, src, n) };
    }
    dest
}

/// Fills `n` bytes starting at `s` with `c as u8` and returns `s`.
///
/// # Safety
///
/// `s` must be valid for writes of `n` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn memset(s: *mut u8, c: c_int, mut n: usize) -> *mut u8 {
    let byte = c as u8;
    let mut p = s;
    if n >= 8 {
        let head = (8 - (s as usize & 7)) & 7;
        for _ in 0..head {
            // SAFETY: `head < 8 <= n`, within the caller-validated `s` region.
            unsafe {
                p.write(byte);
                p = p.add(1);
            }
        }
        n -= head;
        let mut d = p.cast::<u64>();
        let pat = u64::from(byte).wrapping_mul(0x0101_0101_0101_0101);
        while n >= 8 {
            // SAFETY: `d` is 8-byte aligned and at least 8 writable bytes remain.
            unsafe {
                d.write(pat);
                d = d.add(1);
            }
            n -= 8;
        }
        p = d.cast::<u8>();
    }
    while n > 0 {
        // SAFETY: Remaining `n` bytes lie within the caller-validated region.
        unsafe {
            p.write(byte);
            p = p.add(1);
        }
        n -= 1;
    }
    s
}

/// Compares `n` bytes at `s1` and `s2`, returning `< 0`, `0`, or `> 0`.
///
/// # Safety
///
/// Both `s1` and `s2` must be valid for reads of `n` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcmp(mut s1: *const u8, mut s2: *const u8, mut n: usize) -> c_int {
    if n >= 8 && (((s1 as usize) | (s2 as usize)) & 7) == 0 {
        let mut p1 = s1.cast::<u64>();
        let mut p2 = s2.cast::<u64>();
        while n >= 8 {
            // SAFETY: Both `p1` and `p2` are 8-byte aligned and at least 8 readable bytes remain.
            let (a, b) = unsafe { (p1.read(), p2.read()) };
            if a != b {
                return if a.to_be() < b.to_be() { -1 } else { 1 };
            }
            // SAFETY: Advancing within the caller-validated `n`-byte regions.
            unsafe {
                p1 = p1.add(1);
                p2 = p2.add(1);
            }
            n -= 8;
        }
        s1 = p1.cast::<u8>();
        s2 = p2.cast::<u8>();
    }
    while n > 0 {
        // SAFETY: Caller guarantees `s1` and `s2` are valid for `n` byte reads.
        let (a, b) = unsafe { (s1.read(), s2.read()) };
        if a != b {
            return c_int::from(a) - c_int::from(b);
        }
        // SAFETY: Advancing within the caller-validated `n`-byte regions.
        unsafe {
            s1 = s1.add(1);
            s2 = s2.add(1);
        }
        n -= 1;
    }
    0
}

/// Compares `n` bytes at `s1` and `s2`, returning `0` if equal and non-zero otherwise.
///
/// # Safety
///
/// Both `s1` and `s2` must be valid for reads of `n` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bcmp(s1: *const u8, s2: *const u8, n: usize) -> c_int {
    // SAFETY: Caller guarantees `s1` and `s2` are valid for `n` byte reads.
    unsafe { memcmp(s1, s2, n) }
}
