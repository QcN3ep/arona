// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Dual-architecture Linux vDSO ELF64 image generator and live clock data page.

mod loongarch64;
mod riscv64;

use alloc::rc::Rc;
use runtime::{
    FrameAllocation, Handle, Rights, Task,
    memory::{MappedPages, Permissions},
};

use crate::{
    Error,
    elf::{Machine, PAGE_SIZE},
};

const NANOS_PER_SEC: u64 = 1_000_000_000;
const THOUSAND: u64 = 1_000;
const VDSO_DATA_BYTES: usize = 56;
const CODE_OFFSET: usize = 0x0500;

const PHDR_OFFSET: usize = 0x0040;
const DYNAMIC_OFFSET: usize = 0x00C0;
const DYNAMIC_SIZE: usize = 0x00A0;
const HASH_OFFSET: usize = 0x01A0;
const STRTAB_OFFSET: usize = 0x0200;
const SYMTAB_OFFSET: usize = 0x0300;
const VERSYM_OFFSET: usize = 0x0400;
const VERDEF_OFFSET: usize = 0x0420;

pub(crate) struct Vdso {
    code: Rc<Handle<FrameAllocation>>,
    data: Rc<Handle<FrameAllocation>>,
    data_view: MappedPages,
    freq: u64,
    base_ticks: u64,
}

pub(super) struct Symbol {
    pub offset: usize,
    pub size: usize,
}

impl Vdso {
    /// Builds the vDSO code page for `machine` and maps a live data page.
    pub(crate) fn new(task: &Handle<Task>, machine: Machine) -> Result<Self, Error> {
        let (freq, base_ticks) = runtime::process::clock()
            .and_then(|clock| clock.calibration().ok().flatten())
            .filter(|&(freq, _)| freq != 0 && freq <= u64::MAX / NANOS_PER_SEC)
            .unwrap_or((0, 0));

        let mut code = task.allocate(1, Rights::READ_WRITE | Rights::MAP | Rights::EXECUTE)?;
        let image = build_elf_image(machine);
        code.write(0, &image)?;

        let data = task.allocate(1, Rights::READ_WRITE | Rights::MAP)?;
        let data_view = MappedPages::map(&data, 0, 1, Permissions::ReadWrite)?;

        let vdso = Self {
            code: Rc::new(code),
            data: Rc::new(data),
            data_view,
            freq,
            base_ticks,
        };
        vdso.update_realtime(None);
        Ok(vdso)
    }

    pub(crate) fn code(&self) -> Rc<Handle<FrameAllocation>> {
        Rc::clone(&self.code)
    }

    pub(crate) fn data(&self) -> Rc<Handle<FrameAllocation>> {
        Rc::clone(&self.data)
    }

    /// Refreshes the realtime clock offset fields in the shared vDSO data page.
    pub(crate) fn update_realtime(&self, offset_ns: Option<i128>) {
        let (realtime_valid, offset_sec, offset_nsec) = match offset_ns {
            Some(offset) => match i64::try_from(offset.div_euclid(i128::from(NANOS_PER_SEC))) {
                Ok(sec) => (
                    1u64,
                    sec as u64,
                    offset.rem_euclid(i128::from(NANOS_PER_SEC)) as u64,
                ),
                Err(_) => (0u64, 0u64, 0u64),
            },
            None => (0u64, 0u64, 0u64),
        };
        let words = [
            self.freq,
            self.base_ticks,
            realtime_valid,
            offset_sec,
            offset_nsec,
            NANOS_PER_SEC,
            THOUSAND,
        ];
        let mut buf = [0u8; VDSO_DATA_BYTES];
        for (chunk, word) in buf.chunks_exact_mut(8).zip(words) {
            chunk.copy_from_slice(&word.to_le_bytes());
        }
        let _ = self.data_view.write(0, &buf);
    }
}

fn build_elf_image(machine: Machine) -> [u8; PAGE_SIZE] {
    let mut img = [0u8; PAGE_SIZE];
    let symbols = match machine {
        Machine::Riscv64 => riscv64::emit(&mut img, CODE_OFFSET),
        Machine::LoongArch64 => loongarch64::emit(&mut img, CODE_OFFSET),
    };
    write_ehdr(&mut img, machine);
    write_phdrs(&mut img);
    let (strtab_len, soname_off, ver_off, ver_str, sym_offs) = write_strtab(&mut img, machine);
    write_dynamic(&mut img, strtab_len, soname_off);
    write_hash(&mut img);
    write_symtab(&mut img, &sym_offs, &symbols);
    write_versym(&mut img);
    write_verdef(&mut img, soname_off, ver_off, ver_str);
    img
}

fn write_ehdr(img: &mut [u8], machine: Machine) {
    let (e_machine, e_flags) = match machine {
        Machine::Riscv64 => (243u16, 0x0005u32),
        Machine::LoongArch64 => (258u16, 0x0003u32),
    };
    img[0..16].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    put_u16(img, 16, 3);
    put_u16(img, 18, e_machine);
    put_u32(img, 20, 1);
    put_u64(img, 24, 0);
    put_u64(img, 32, PHDR_OFFSET as u64);
    put_u64(img, 40, 0);
    put_u32(img, 48, e_flags);
    put_u16(img, 52, 64);
    put_u16(img, 54, 56);
    put_u16(img, 56, 2);
}

fn write_phdrs(img: &mut [u8]) {
    // Phdr 0: PT_LOAD (R | X) covering the full 4 KiB code page.
    put_phdr(
        img,
        PHDR_OFFSET,
        1,
        5,
        0,
        PAGE_SIZE as u64,
        PAGE_SIZE as u64,
    );
    // Phdr 1: PT_DYNAMIC (R).
    put_phdr(
        img,
        PHDR_OFFSET + 56,
        2,
        4,
        DYNAMIC_OFFSET as u64,
        DYNAMIC_SIZE as u64,
        8,
    );
}

fn put_phdr(
    img: &mut [u8],
    off: usize,
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_filesz: u64,
    p_align: u64,
) {
    put_u32(img, off, p_type);
    put_u32(img, off + 4, p_flags);
    put_u64(img, off + 8, p_offset);
    put_u64(img, off + 16, p_offset);
    put_u64(img, off + 24, p_offset);
    put_u64(img, off + 32, p_filesz);
    put_u64(img, off + 40, p_filesz);
    put_u64(img, off + 48, p_align);
}

fn write_dynamic(img: &mut [u8], strtab_len: usize, soname_off: usize) {
    let entries = [
        (4u64, HASH_OFFSET as u64),
        (5, STRTAB_OFFSET as u64),
        (6, SYMTAB_OFFSET as u64),
        (10, strtab_len as u64),
        (11, 24),
        (14, soname_off as u64),
        (0x6ffffff0, VERSYM_OFFSET as u64),
        (0x6ffffffc, VERDEF_OFFSET as u64),
        (0x6ffffffd, 2),
        (0, 0),
    ];
    for (idx, (tag, val)) in entries.into_iter().enumerate() {
        let off = DYNAMIC_OFFSET + idx * 16;
        put_u64(img, off, tag);
        put_u64(img, off + 8, val);
    }
}

fn write_hash(img: &mut [u8]) {
    let words: [u32; 9] = [1, 6, 1, 0, 2, 3, 4, 5, 0];
    for (idx, word) in words.into_iter().enumerate() {
        put_u32(img, HASH_OFFSET + idx * 4, word);
    }
}

fn write_strtab(
    img: &mut [u8],
    machine: Machine,
) -> (usize, usize, usize, &'static [u8], [usize; 5]) {
    let ver_str: &'static [u8] = match machine {
        Machine::Riscv64 => b"LINUX_4.15",
        Machine::LoongArch64 => b"LINUX_5.10",
    };
    let mut cursor = STRTAB_OFFSET;
    img[cursor] = 0;
    cursor += 1;

    let soname_off = push_cstr(img, &mut cursor, b"linux-vdso.so.1");
    let ver_off = push_cstr(img, &mut cursor, ver_str);
    let sym_offs = [
        push_cstr(img, &mut cursor, b"__vdso_clock_gettime"),
        push_cstr(img, &mut cursor, b"__vdso_gettimeofday"),
        push_cstr(img, &mut cursor, b"__vdso_clock_getres"),
        push_cstr(img, &mut cursor, b"__vdso_getcpu"),
        push_cstr(img, &mut cursor, b"__vdso_rt_sigreturn"),
    ];
    (
        cursor - STRTAB_OFFSET,
        soname_off,
        ver_off,
        ver_str,
        sym_offs,
    )
}

fn push_cstr(img: &mut [u8], cursor: &mut usize, s: &[u8]) -> usize {
    let off = *cursor - STRTAB_OFFSET;
    img[*cursor..*cursor + s.len()].copy_from_slice(s);
    img[*cursor + s.len()] = 0;
    *cursor += s.len() + 1;
    off
}

fn write_symtab(img: &mut [u8], sym_offs: &[usize; 5], symbols: &[Symbol; 5]) {
    for (idx, (&name_off, sym)) in sym_offs.iter().zip(symbols.iter()).enumerate() {
        let off = SYMTAB_OFFSET + (idx + 1) * 24;
        put_u32(img, off, name_off as u32);
        img[off + 4] = 0x12; // STB_GLOBAL << 4 | STT_FUNC
        img[off + 5] = 0;
        put_u16(img, off + 6, 1);
        put_u64(img, off + 8, sym.offset as u64);
        put_u64(img, off + 16, sym.size as u64);
    }
}

fn write_versym(img: &mut [u8]) {
    for (idx, val) in [0u16, 2, 2, 2, 2, 2].into_iter().enumerate() {
        put_u16(img, VERSYM_OFFSET + idx * 2, val);
    }
}

fn write_verdef(img: &mut [u8], soname_off: usize, ver_off: usize, ver_str: &[u8]) {
    put_verdef_entry(
        img,
        VERDEF_OFFSET,
        1,
        1,
        elf_hash(b"linux-vdso.so.1"),
        32,
        soname_off,
    );
    put_verdef_entry(img, VERDEF_OFFSET + 32, 0, 2, elf_hash(ver_str), 0, ver_off);
}

fn put_verdef_entry(
    img: &mut [u8],
    off: usize,
    vd_flags: u16,
    vd_ndx: u16,
    vd_hash: u32,
    vd_next: u32,
    vda_name: usize,
) {
    put_u16(img, off, 1);
    put_u16(img, off + 2, vd_flags);
    put_u16(img, off + 4, vd_ndx);
    put_u16(img, off + 6, 1);
    put_u32(img, off + 8, vd_hash);
    put_u32(img, off + 12, 20);
    put_u32(img, off + 16, vd_next);
    put_u32(img, off + 20, vda_name as u32);
    put_u32(img, off + 24, 0);
}

const fn elf_hash(name: &[u8]) -> u32 {
    let mut h = 0u32;
    let mut i = 0;
    while i < name.len() {
        h = (h << 4).wrapping_add(name[i] as u32);
        let g = h & 0xf000_0000;
        if g != 0 {
            h ^= g >> 24;
        }
        h &= !g;
        i += 1;
    }
    h
}

fn put_u16(buf: &mut [u8], off: usize, val: u16) {
    buf[off..off + 2].copy_from_slice(&val.to_le_bytes());
}

fn put_u32(buf: &mut [u8], off: usize, val: u32) {
    buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
}

fn put_u64(buf: &mut [u8], off: usize, val: u64) {
    buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
}
