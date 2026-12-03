// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! LoongArch64 (LA64) vDSO machine code emitter.

use alloc::vec::Vec;

use super::Symbol;
use crate::elf::PAGE_SIZE;

const ZERO: u32 = 0;
const RA: u32 = 1;
const A0: u32 = 4;
const A1: u32 = 5;
const A7: u32 = 11;
const T0: u32 = 12;
const T1: u32 = 13;
const T2: u32 = 14;
const T3: u32 = 15;
const T4: u32 = 16;
const T5: u32 = 17;
const T6: u32 = 18;

enum BranchKind {
    Beq { rj: u32, rd: u32 },
    Bne { rj: u32, rd: u32 },
    Bltu { rj: u32, rd: u32 },
}

struct Fixup {
    index: usize,
    target: usize,
    kind: BranchKind,
}

struct Assembler {
    base: usize,
    words: Vec<u32>,
    labels: Vec<Option<usize>>,
    fixups: Vec<Fixup>,
}

impl Assembler {
    fn new(base: usize) -> Self {
        Self {
            base,
            words: Vec::new(),
            labels: Vec::new(),
            fixups: Vec::new(),
        }
    }

    fn pc_off(&self) -> usize {
        self.base + self.words.len() * 4
    }

    fn label(&mut self) -> usize {
        let id = self.labels.len();
        self.labels.push(None);
        id
    }

    fn bind(&mut self, id: usize) {
        self.labels[id] = Some(self.words.len());
    }

    fn push(&mut self, insn: u32) {
        self.words.push(insn);
    }

    fn beq(&mut self, rj: u32, rd: u32, target: usize) {
        let index = self.words.len();
        self.words.push(0);
        self.fixups.push(Fixup {
            index,
            target,
            kind: BranchKind::Beq { rj, rd },
        });
    }

    fn bne(&mut self, rj: u32, rd: u32, target: usize) {
        let index = self.words.len();
        self.words.push(0);
        self.fixups.push(Fixup {
            index,
            target,
            kind: BranchKind::Bne { rj, rd },
        });
    }

    fn bltu(&mut self, rj: u32, rd: u32, target: usize) {
        let index = self.words.len();
        self.words.push(0);
        self.fixups.push(Fixup {
            index,
            target,
            kind: BranchKind::Bltu { rj, rd },
        });
    }

    fn finish(mut self, img: &mut [u8]) -> usize {
        for fixup in self.fixups {
            let target_idx = self.labels[fixup.target].expect("unbound vDSO label");
            let off_words = (target_idx as isize - fixup.index as isize) as i32;
            let si16 = (off_words as u32) & 0xffff;
            self.words[fixup.index] = match fixup.kind {
                BranchKind::Beq { rj, rd } => 0x5800_0000 | (si16 << 10) | (rj << 5) | rd,
                BranchKind::Bne { rj, rd } => 0x5c00_0000 | (si16 << 10) | (rj << 5) | rd,
                BranchKind::Bltu { rj, rd } => 0x6800_0000 | (si16 << 10) | (rj << 5) | rd,
            };
        }
        for (idx, word) in self.words.iter().enumerate() {
            let off = self.base + idx * 4;
            img[off..off + 4].copy_from_slice(&word.to_le_bytes());
        }
        self.words.len() * 4
    }

    fn load_vdso_data(&mut self, rd: u32) {
        let si20 = ((PAGE_SIZE - self.pc_off()) >> 2) as i32;
        self.push(pcaddi(rd, si20));
    }
}

pub(super) fn emit(img: &mut [u8], base: usize) -> [Symbol; 5] {
    let mut cursor = base;
    let s0 = emit_fn(img, &mut cursor, emit_clock_gettime);
    let s1 = emit_fn(img, &mut cursor, emit_gettimeofday);
    let s2 = emit_fn(img, &mut cursor, emit_clock_getres);
    let s3 = emit_fn(img, &mut cursor, emit_getcpu);
    let s4 = emit_fn(img, &mut cursor, emit_rt_sigreturn);
    [s0, s1, s2, s3, s4]
}

fn emit_fn(img: &mut [u8], cursor: &mut usize, build: fn(&mut Assembler)) -> Symbol {
    let offset = *cursor;
    let mut asm = Assembler::new(offset);
    build(&mut asm);
    let size = asm.finish(img);
    *cursor += size;
    Symbol { offset, size }
}

fn emit_clock_gettime(a: &mut Assembler) {
    let fallback = a.label();
    let realtime = a.label();
    let store = a.label();

    a.push(addi_w(T1, A0, 0));
    a.beq(A1, ZERO, fallback);
    a.push(sltui(T2, T1, 8));
    a.beq(T2, ZERO, fallback);
    a.push(ori(T2, ZERO, 2));
    a.beq(T1, T2, fallback);
    a.push(ori(T2, ZERO, 3));
    a.beq(T1, T2, fallback);

    a.load_vdso_data(T0);
    a.push(ld_d(T2, T0, 0x00)); // freq
    a.beq(T2, ZERO, fallback);

    a.push(rdtime_d(T3, ZERO));
    a.push(ld_d(T4, T0, 0x08)); // base_ticks
    a.push(sub_d(T3, T3, T4)); // elapsed
    a.push(div_du(T4, T3, T2)); // mono_sec
    a.push(mod_du(T3, T3, T2)); // rem
    a.push(ld_d(T5, T0, 0x28)); // nanos_per_sec
    a.push(mul_d(T3, T3, T5));
    a.push(div_du(T3, T3, T2)); // mono_nsec

    a.beq(T1, ZERO, realtime);
    a.push(ori(T2, ZERO, 5));
    a.bne(T1, T2, store);

    a.bind(realtime);
    a.push(ld_d(T6, T0, 0x10)); // realtime_valid
    a.beq(T6, ZERO, fallback);
    a.push(ld_d(T6, T0, 0x18)); // realtime_offset_sec
    a.push(add_d(T4, T4, T6));
    a.push(ld_d(T6, T0, 0x20)); // realtime_offset_nsec
    a.push(add_d(T3, T3, T6));
    a.bltu(T3, T5, store);
    a.push(sub_d(T3, T3, T5));
    a.push(addi_d(T4, T4, 1));

    a.bind(store);
    a.push(st_d(T4, A1, 0));
    a.push(st_d(T3, A1, 8));
    a.push(ori(A0, ZERO, 0));
    a.push(ret());

    a.bind(fallback);
    a.push(ori(A7, ZERO, 113));
    a.push(syscall0());
    a.push(ret());
}

fn emit_gettimeofday(a: &mut Assembler) {
    let fallback = a.label();
    let no_carry = a.label();

    a.beq(A0, ZERO, fallback);
    a.bne(A1, ZERO, fallback);

    a.load_vdso_data(T0);
    a.push(ld_d(T2, T0, 0x00)); // freq
    a.beq(T2, ZERO, fallback);
    a.push(ld_d(T6, T0, 0x10)); // realtime_valid
    a.beq(T6, ZERO, fallback);

    a.push(rdtime_d(T3, ZERO));
    a.push(ld_d(T4, T0, 0x08)); // base_ticks
    a.push(sub_d(T3, T3, T4));
    a.push(div_du(T4, T3, T2)); // mono_sec
    a.push(mod_du(T3, T3, T2)); // rem
    a.push(ld_d(T5, T0, 0x28)); // nanos_per_sec
    a.push(mul_d(T3, T3, T5));
    a.push(div_du(T3, T3, T2)); // mono_nsec

    a.push(ld_d(T6, T0, 0x18)); // realtime_offset_sec
    a.push(add_d(T4, T4, T6));
    a.push(ld_d(T6, T0, 0x20)); // realtime_offset_nsec
    a.push(add_d(T3, T3, T6));
    a.bltu(T3, T5, no_carry);
    a.push(sub_d(T3, T3, T5));
    a.push(addi_d(T4, T4, 1));

    a.bind(no_carry);
    a.push(ld_d(T6, T0, 0x30)); // thousand
    a.push(div_du(T3, T3, T6)); // tv_usec
    a.push(st_d(T4, A0, 0));
    a.push(st_d(T3, A0, 8));
    a.push(ori(A0, ZERO, 0));
    a.push(ret());

    a.bind(fallback);
    a.push(ori(A7, ZERO, 169));
    a.push(syscall0());
    a.push(ret());
}

fn emit_clock_getres(a: &mut Assembler) {
    let fallback = a.label();
    let done = a.label();

    a.push(addi_w(T1, A0, 0));
    a.push(sltui(T2, T1, 8));
    a.beq(T2, ZERO, fallback);
    a.push(ori(T2, ZERO, 2));
    a.beq(T1, T2, fallback);
    a.push(ori(T2, ZERO, 3));
    a.beq(T1, T2, fallback);

    a.beq(A1, ZERO, done);
    a.push(st_d(ZERO, A1, 0));
    a.push(ori(T2, ZERO, 1));
    a.push(st_d(T2, A1, 8));

    a.bind(done);
    a.push(ori(A0, ZERO, 0));
    a.push(ret());

    a.bind(fallback);
    a.push(ori(A7, ZERO, 114));
    a.push(syscall0());
    a.push(ret());
}

fn emit_getcpu(a: &mut Assembler) {
    let skip_cpu = a.label();
    let skip_node = a.label();

    a.beq(A0, ZERO, skip_cpu);
    a.push(st_w(ZERO, A0, 0));
    a.bind(skip_cpu);
    a.beq(A1, ZERO, skip_node);
    a.push(st_w(ZERO, A1, 0));
    a.bind(skip_node);
    a.push(ori(A0, ZERO, 0));
    a.push(ret());
}

fn emit_rt_sigreturn(a: &mut Assembler) {
    a.push(ori(A7, ZERO, 139));
    a.push(syscall0());
}

fn pcaddi(rd: u32, si20: i32) -> u32 {
    0x1800_0000 | (((si20 as u32) & 0xf_ffff) << 5) | rd
}

fn addi_w(rd: u32, rj: u32, si12: i32) -> u32 {
    0x0280_0000 | (((si12 as u32) & 0xfff) << 10) | (rj << 5) | rd
}

fn addi_d(rd: u32, rj: u32, si12: i32) -> u32 {
    0x02c0_0000 | (((si12 as u32) & 0xfff) << 10) | (rj << 5) | rd
}

fn ori(rd: u32, rj: u32, ui12: u32) -> u32 {
    0x0380_0000 | ((ui12 & 0xfff) << 10) | (rj << 5) | rd
}

fn sltui(rd: u32, rj: u32, si12: i32) -> u32 {
    0x0240_0000 | (((si12 as u32) & 0xfff) << 10) | (rj << 5) | rd
}

fn ld_d(rd: u32, rj: u32, si12: i32) -> u32 {
    0x28c0_0000 | (((si12 as u32) & 0xfff) << 10) | (rj << 5) | rd
}

fn st_d(rd: u32, rj: u32, si12: i32) -> u32 {
    0x29c0_0000 | (((si12 as u32) & 0xfff) << 10) | (rj << 5) | rd
}

fn st_w(rd: u32, rj: u32, si12: i32) -> u32 {
    0x2980_0000 | (((si12 as u32) & 0xfff) << 10) | (rj << 5) | rd
}

fn add_d(rd: u32, rj: u32, rk: u32) -> u32 {
    0x0010_8000 | (rk << 10) | (rj << 5) | rd
}

fn sub_d(rd: u32, rj: u32, rk: u32) -> u32 {
    0x0011_8000 | (rk << 10) | (rj << 5) | rd
}

fn mul_d(rd: u32, rj: u32, rk: u32) -> u32 {
    0x001d_8000 | (rk << 10) | (rj << 5) | rd
}

fn div_du(rd: u32, rj: u32, rk: u32) -> u32 {
    0x0022_8000 | (rk << 10) | (rj << 5) | rd
}

fn mod_du(rd: u32, rj: u32, rk: u32) -> u32 {
    0x0023_0000 | (rk << 10) | (rj << 5) | rd
}

fn rdtime_d(rd: u32, rj: u32) -> u32 {
    0x0000_6800 | (rj << 5) | rd
}

fn syscall0() -> u32 {
    0x002b_0000
}

fn ret() -> u32 {
    (0x13 << 26) | (RA << 5) | ZERO
}
