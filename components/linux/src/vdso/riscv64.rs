// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! RISC-V 64 (RV64IM) vDSO machine code emitter.

use alloc::vec::Vec;

use super::Symbol;
use crate::elf::PAGE_SIZE;

const ZERO: u32 = 0;
const RA: u32 = 1;
const T0: u32 = 5;
const T1: u32 = 6;
const T2: u32 = 7;
const A0: u32 = 10;
const A1: u32 = 11;
const A7: u32 = 17;
const T3: u32 = 28;
const T4: u32 = 29;
const T5: u32 = 30;
const T6: u32 = 31;

struct Fixup {
    index: usize,
    target: usize,
    funct3: u32,
    rs1: u32,
    rs2: u32,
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

    fn branch(&mut self, funct3: u32, rs1: u32, rs2: u32, target: usize) {
        let index = self.words.len();
        self.words.push(0);
        self.fixups.push(Fixup {
            index,
            target,
            funct3,
            rs1,
            rs2,
        });
    }

    fn finish(mut self, img: &mut [u8]) -> usize {
        for fixup in self.fixups {
            let target_idx = self.labels[fixup.target].expect("unbound vDSO label");
            let off = (target_idx as isize - fixup.index as isize) * 4;
            self.words[fixup.index] = encode_b(fixup.funct3, fixup.rs1, fixup.rs2, off as i32);
        }
        for (idx, word) in self.words.iter().enumerate() {
            let off = self.base + idx * 4;
            img[off..off + 4].copy_from_slice(&word.to_le_bytes());
        }
        self.words.len() * 4
    }

    fn load_vdso_data(&mut self, rd: u32) {
        let delta = PAGE_SIZE as i32 - self.pc_off() as i32;
        let hi = (delta + 0x800) >> 12;
        let lo = delta - (hi << 12);
        self.push(auipc(rd, hi));
        self.push(addi(rd, rd, lo));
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

    a.push(addiw(T1, A0, 0));
    a.branch(0, A1, ZERO, fallback); // beqz a1, fallback
    a.push(sltiu(T2, T1, 8));
    a.branch(0, T2, ZERO, fallback); // bgeu t1, 8, fallback
    a.push(addi(T2, ZERO, 2));
    a.branch(0, T1, T2, fallback); // beq t1, 2, fallback
    a.push(addi(T2, ZERO, 3));
    a.branch(0, T1, T2, fallback); // beq t1, 3, fallback

    a.load_vdso_data(T0);
    a.push(ld(T2, T0, 0x00)); // freq
    a.branch(0, T2, ZERO, fallback);

    a.push(rdtime(T3));
    a.push(ld(T4, T0, 0x08)); // base_ticks
    a.push(sub(T3, T3, T4)); // elapsed
    a.push(divu(T4, T3, T2)); // mono_sec
    a.push(remu(T3, T3, T2)); // rem
    a.push(ld(T5, T0, 0x28)); // nanos_per_sec
    a.push(mul(T3, T3, T5));
    a.push(divu(T3, T3, T2)); // mono_nsec

    a.branch(0, T1, ZERO, realtime);
    a.push(addi(T2, ZERO, 5));
    a.branch(1, T1, T2, store); // bne t1, 5, store

    a.bind(realtime);
    a.push(ld(T6, T0, 0x10)); // realtime_valid
    a.branch(0, T6, ZERO, fallback);
    a.push(ld(T6, T0, 0x18)); // realtime_offset_sec
    a.push(add(T4, T4, T6));
    a.push(ld(T6, T0, 0x20)); // realtime_offset_nsec
    a.push(add(T3, T3, T6));
    a.branch(6, T3, T5, store); // bltu t3, t5, store
    a.push(sub(T3, T3, T5));
    a.push(addi(T4, T4, 1));

    a.bind(store);
    a.push(sd(T4, A1, 0));
    a.push(sd(T3, A1, 8));
    a.push(addi(A0, ZERO, 0));
    a.push(ret());

    a.bind(fallback);
    a.push(addi(A7, ZERO, 113));
    a.push(ecall());
    a.push(ret());
}

fn emit_gettimeofday(a: &mut Assembler) {
    let fallback = a.label();
    let no_carry = a.label();

    a.branch(0, A0, ZERO, fallback);
    a.branch(1, A1, ZERO, fallback);

    a.load_vdso_data(T0);
    a.push(ld(T2, T0, 0x00)); // freq
    a.branch(0, T2, ZERO, fallback);
    a.push(ld(T6, T0, 0x10)); // realtime_valid
    a.branch(0, T6, ZERO, fallback);

    a.push(rdtime(T3));
    a.push(ld(T4, T0, 0x08)); // base_ticks
    a.push(sub(T3, T3, T4));
    a.push(divu(T4, T3, T2)); // mono_sec
    a.push(remu(T3, T3, T2)); // rem
    a.push(ld(T5, T0, 0x28)); // nanos_per_sec
    a.push(mul(T3, T3, T5));
    a.push(divu(T3, T3, T2)); // mono_nsec

    a.push(ld(T6, T0, 0x18)); // realtime_offset_sec
    a.push(add(T4, T4, T6));
    a.push(ld(T6, T0, 0x20)); // realtime_offset_nsec
    a.push(add(T3, T3, T6));
    a.branch(6, T3, T5, no_carry); // bltu t3, t5, no_carry
    a.push(sub(T3, T3, T5));
    a.push(addi(T4, T4, 1));

    a.bind(no_carry);
    a.push(ld(T6, T0, 0x30)); // thousand
    a.push(divu(T3, T3, T6)); // tv_usec
    a.push(sd(T4, A0, 0));
    a.push(sd(T3, A0, 8));
    a.push(addi(A0, ZERO, 0));
    a.push(ret());

    a.bind(fallback);
    a.push(addi(A7, ZERO, 169));
    a.push(ecall());
    a.push(ret());
}

fn emit_clock_getres(a: &mut Assembler) {
    let fallback = a.label();
    let done = a.label();

    a.push(addiw(T1, A0, 0));
    a.push(sltiu(T2, T1, 8));
    a.branch(0, T2, ZERO, fallback);
    a.push(addi(T2, ZERO, 2));
    a.branch(0, T1, T2, fallback);
    a.push(addi(T2, ZERO, 3));
    a.branch(0, T1, T2, fallback);

    a.branch(0, A1, ZERO, done);
    a.push(sd(ZERO, A1, 0));
    a.push(addi(T2, ZERO, 1));
    a.push(sd(T2, A1, 8));

    a.bind(done);
    a.push(addi(A0, ZERO, 0));
    a.push(ret());

    a.bind(fallback);
    a.push(addi(A7, ZERO, 114));
    a.push(ecall());
    a.push(ret());
}

fn emit_getcpu(a: &mut Assembler) {
    let skip_cpu = a.label();
    let skip_node = a.label();

    a.branch(0, A0, ZERO, skip_cpu);
    a.push(sw(ZERO, A0, 0));
    a.bind(skip_cpu);
    a.branch(0, A1, ZERO, skip_node);
    a.push(sw(ZERO, A1, 0));
    a.bind(skip_node);
    a.push(addi(A0, ZERO, 0));
    a.push(ret());
}

fn emit_rt_sigreturn(a: &mut Assembler) {
    a.push(addi(A7, ZERO, 139));
    a.push(ecall());
}

fn auipc(rd: u32, imm20: i32) -> u32 {
    ((imm20 as u32) << 12) | (rd << 7) | 0x17
}

fn addi(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xfff) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}

fn addiw(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xfff) << 20) | (rs1 << 15) | (rd << 7) | 0x1b
}

fn sltiu(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xfff) << 20) | (rs1 << 15) | (3 << 12) | (rd << 7) | 0x13
}

fn ld(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0xfff) << 20) | (rs1 << 15) | (3 << 12) | (rd << 7) | 0x03
}

fn sd(rs2: u32, rs1: u32, imm12: i32) -> u32 {
    let u = (imm12 as u32) & 0xfff;
    ((u & 0xfe0) << 20) | (rs2 << 20) | (rs1 << 15) | (3 << 12) | ((u & 0x1f) << 7) | 0x23
}

fn sw(rs2: u32, rs1: u32, imm12: i32) -> u32 {
    let u = (imm12 as u32) & 0xfff;
    ((u & 0xfe0) << 20) | (rs2 << 20) | (rs1 << 15) | (2 << 12) | ((u & 0x1f) << 7) | 0x23
}

fn add(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (rs2 << 20) | (rs1 << 15) | (rd << 7) | 0x33
}

fn sub(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (0x20 << 25) | (rs2 << 20) | (rs1 << 15) | (rd << 7) | 0x33
}

fn mul(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (0x01 << 25) | (rs2 << 20) | (rs1 << 15) | (rd << 7) | 0x33
}

fn divu(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (0x01 << 25) | (rs2 << 20) | (rs1 << 15) | (5 << 12) | (rd << 7) | 0x33
}

fn remu(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (0x01 << 25) | (rs2 << 20) | (rs1 << 15) | (7 << 12) | (rd << 7) | 0x33
}

fn rdtime(rd: u32) -> u32 {
    0xc010_2073 | (rd << 7)
}

fn ecall() -> u32 {
    0x0000_0073
}

fn ret() -> u32 {
    (RA << 15) | 0x67
}

fn encode_b(funct3: u32, rs1: u32, rs2: u32, off: i32) -> u32 {
    let u = off as u32;
    let b12 = (u >> 12) & 1;
    let b11 = (u >> 11) & 1;
    let b10_5 = (u >> 5) & 0x3f;
    let b4_1 = (u >> 1) & 0xf;
    (b12 << 31)
        | (b10_5 << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (funct3 << 12)
        | (b4_1 << 8)
        | (b11 << 7)
        | 0x63
}
