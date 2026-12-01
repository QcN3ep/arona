// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Fast aligned memory intrinsics for bare-metal `riscv64` and `loongarch64` user-space programs.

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
        unsafe { dest.write(src.read()) };
        // SAFETY: Advancing within the caller-validated `n`-byte regions.
        dest = unsafe { dest.add(1) };
        // SAFETY: Advancing within the caller-validated `n`-byte regions.
        src = unsafe { src.add(1) };
        n -= 1;
    }
}

/// Copies `n` bytes forward from 8-byte aligned `src` and `dest`.
///
/// # Safety
///
/// Both `dest` and `src` must be 8-byte aligned, valid for `n` bytes, and not overlap in reverse.
#[inline(always)]
unsafe fn copy_aligned_words_forward(mut dest: *mut u8, mut src: *const u8, mut n: usize) {
    let mut d = dest.cast::<u64>();
    let mut s = src.cast::<u64>();
    while n >= 64 {
        // SAFETY: Caller guarantees 8-byte alignment and at least 64 remaining valid bytes.
        unsafe {
            let w0 = s.read();
            let w1 = s.add(1).read();
            let w2 = s.add(2).read();
            let w3 = s.add(3).read();
            let w4 = s.add(4).read();
            let w5 = s.add(5).read();
            let w6 = s.add(6).read();
            let w7 = s.add(7).read();
            d.write(w0);
            d.add(1).write(w1);
            d.add(2).write(w2);
            d.add(3).write(w3);
            d.add(4).write(w4);
            d.add(5).write(w5);
            d.add(6).write(w6);
            d.add(7).write(w7);
            s = s.add(8);
            d = d.add(8);
        }
        n -= 64;
    }
    while n >= 8 {
        // SAFETY: Caller guarantees 8-byte alignment and at least 8 remaining valid bytes.
        unsafe {
            d.write(s.read());
            s = s.add(1);
            d = d.add(1);
        }
        n -= 8;
    }
    dest = d.cast::<u8>();
    src = s.cast::<u8>();
    // SAFETY: Remaining `n < 8` bytes lie within the validated regions.
    unsafe { copy_bytes_forward(dest, src, n) };
}

/// Copies `n` bytes forward into 8-byte aligned `dest` from unaligned `src` using aligned word loads.
///
/// # Safety
///
/// `dest` must be 8-byte aligned, `n >= 25`, and `src`/`dest` must be valid for `n` bytes without reverse overlap.
#[inline(always)]
unsafe fn copy_unaligned_src_forward(mut dest: *mut u8, mut src: *const u8, mut n: usize) {
    let offset = (src as usize) & 7;
    let shift = (offset * 8) as u32;
    let inv_shift = 64 - shift;
    let mut s = (src as usize & !7) as *const u64;
    let mut d = dest.cast::<u64>();
    // SAFETY: `s` is the 8-byte aligned machine word containing `src[0]`.
    let mut w0 = unsafe { s.read() };
    while n >= 40 {
        // SAFETY: `s.add(4)` is at `(src & !7) + 32 <= (src + n - 1) & !7`, within the source's aligned words; `d` is 8-byte aligned.
        unsafe {
            let w1 = s.add(1).read();
            let w2 = s.add(2).read();
            let w3 = s.add(3).read();
            let w4 = s.add(4).read();
            d.write((w0 >> shift) | (w1 << inv_shift));
            d.add(1).write((w1 >> shift) | (w2 << inv_shift));
            d.add(2).write((w2 >> shift) | (w3 << inv_shift));
            d.add(3).write((w3 >> shift) | (w4 << inv_shift));
            w0 = w4;
            s = s.add(4);
            d = d.add(4);
        }
        n -= 32;
    }
    while n >= 16 {
        // SAFETY: `s.add(1)` is at `(src & !7) + 8 <= (src + n - 1) & !7`, within the source's aligned words; `d` is 8-byte aligned.
        unsafe {
            let w1 = s.add(1).read();
            d.write((w0 >> shift) | (w1 << inv_shift));
            w0 = w1;
            s = s.add(1);
            d = d.add(1);
        }
        n -= 8;
    }
    dest = d.cast::<u8>();
    // SAFETY: `s.cast::<u8>().add(offset)` equals the current logical `src` pointer.
    src = unsafe { s.cast::<u8>().add(offset) };
    // SAFETY: Remaining `n < 16` bytes lie within the validated regions.
    unsafe { copy_bytes_forward(dest, src, n) };
}

/// Copies `n` bytes forward from `src` to `dest`.
///
/// # Safety
///
/// `src` and `dest` must be valid for `n` bytes and not overlap with `dest > src`.
#[inline(always)]
unsafe fn copy_forward(dest: *mut u8, src: *const u8, n: usize) {
    if n >= 8 && (((dest as usize) | (src as usize)) & 7) == 0 {
        // SAFETY: Both pointers are 8-byte aligned and valid for `n` bytes.
        unsafe { copy_aligned_words_forward(dest, src, n) };
        return;
    }
    if n >= 32 {
        let head = (8 - (dest as usize & 7)) & 7;
        // SAFETY: `head < 8 <= n`, so both regions are valid for `head` bytes.
        unsafe { copy_bytes_forward(dest, src, head) };
        // SAFETY: Advancing by `head` stays within the `n`-byte regions.
        let d = unsafe { dest.add(head) };
        // SAFETY: Advancing by `head` stays within the `n`-byte regions.
        let s = unsafe { src.add(head) };
        let rem = n - head;
        if (s as usize) & 7 == 0 {
            // SAFETY: Both `d` and `s` are now 8-byte aligned and valid for `rem` bytes.
            unsafe { copy_aligned_words_forward(d, s, rem) };
        } else {
            // SAFETY: `d` is 8-byte aligned and `rem >= 25` bytes remain.
            unsafe { copy_unaligned_src_forward(d, s, rem) };
        }
        return;
    }
    // SAFETY: Fallback byte copy for small unaligned transfers.
    unsafe { copy_bytes_forward(dest, src, n) };
}

/// Copies `n` bytes backward from `src` to `dest`.
///
/// # Safety
///
/// `src` and `dest` must be valid for `n` bytes and not overlap with `dest < src`.
#[inline(always)]
unsafe fn copy_backward(dest: *mut u8, src: *const u8, mut n: usize) {
    if n >= 64 && ((((dest as usize) + n) | ((src as usize) + n)) & 7) == 0 {
        // SAFETY: `dest + n` and `src + n` are 8-byte aligned ends of valid `n`-byte regions.
        let mut d = unsafe { dest.add(n) }.cast::<u64>();
        // SAFETY: `src + n` is the 8-byte aligned end of the valid `n`-byte source region.
        let mut s = unsafe { src.add(n) }.cast::<u64>();
        while n >= 64 {
            // SAFETY: At least 64 bytes remain before `d` and `s`, both 8-byte aligned.
            unsafe {
                let w7 = s.sub(1).read();
                let w6 = s.sub(2).read();
                let w5 = s.sub(3).read();
                let w4 = s.sub(4).read();
                let w3 = s.sub(5).read();
                let w2 = s.sub(6).read();
                let w1 = s.sub(7).read();
                let w0 = s.sub(8).read();
                d.sub(1).write(w7);
                d.sub(2).write(w6);
                d.sub(3).write(w5);
                d.sub(4).write(w4);
                d.sub(5).write(w3);
                d.sub(6).write(w2);
                d.sub(7).write(w1);
                d.sub(8).write(w0);
                s = s.sub(8);
                d = d.sub(8);
            }
            n -= 64;
        }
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
    if n == 0 {
        return s;
    }
    let byte = c as u8;
    if n < 16 {
        let mut p = s;
        while n > 0 {
            // SAFETY: Caller guarantees `s` is valid for `n` byte writes.
            unsafe {
                p.write(byte);
                p = p.add(1);
            }
            n -= 1;
        }
        return s;
    }
    let head = (8 - (s as usize & 7)) & 7;
    let mut p = s;
    for _ in 0..head {
        // SAFETY: `head < 8 <= n`, within the caller-validated `s` region.
        unsafe {
            p.write(byte);
            p = p.add(1);
        }
    }
    let mut d = p.cast::<u64>();
    let mut rem = n - head;
    let pat = u64::from(byte).wrapping_mul(0x0101_0101_0101_0101);
    while rem >= 64 {
        // SAFETY: `d` is 8-byte aligned and at least 64 writable bytes remain.
        unsafe {
            d.write(pat);
            d.add(1).write(pat);
            d.add(2).write(pat);
            d.add(3).write(pat);
            d.add(4).write(pat);
            d.add(5).write(pat);
            d.add(6).write(pat);
            d.add(7).write(pat);
            d = d.add(8);
        }
        rem -= 64;
    }
    while rem >= 8 {
        // SAFETY: `d` is 8-byte aligned and at least 8 writable bytes remain.
        unsafe {
            d.write(pat);
            d = d.add(1);
        }
        rem -= 8;
    }
    let mut tail = d.cast::<u8>();
    while rem > 0 {
        // SAFETY: Remaining `rem < 8` bytes lie within the caller-validated region.
        unsafe {
            tail.write(byte);
            tail = tail.add(1);
        }
        rem -= 1;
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
            p1 = unsafe { p1.add(1) };
            // SAFETY: Advancing within the caller-validated `n`-byte regions.
            p2 = unsafe { p2.add(1) };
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
        s1 = unsafe { s1.add(1) };
        // SAFETY: Advancing within the caller-validated `n`-byte regions.
        s2 = unsafe { s2.add(1) };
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
