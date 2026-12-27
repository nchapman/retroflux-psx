//! x86-64, with the System V calling convention on every system.

mod encode;

use crate::compiler::{Runtime, TARGETS, Target};
use crate::emit::{Assembler, Function, Label, Operand, R};
use crate::ir::{Bin, Cond};
use crate::{CodeMap, FloatMode, FloatOp, Region, Width};
use encode::{AX, Alu, BP, BX, CX, Cc, DI, DX, E, Encoder, F, Fp, SI, SP, Shift, Unary};
use std::mem::{offset_of, size_of};

/// Takes a block's address too.
pub(crate) type Enter = unsafe extern "sysv64" fn(*mut Runtime, usize);

// Registers with one job throughout. Calls preserve them all.
const REGISTERS: E = BX;
const RUNTIME: E = BP;
const FIRST_REGION: E = E(15);
const SAVED: [E; 6] = [BX, BP, E(12), E(13), E(14), E(15)];

// Leaves the stack aligned to 16 bytes after the return address and `SAVED`.
const FRAME: u32 = 520;

const F0: F = F(0);
const F1: F = F(1);
const F2: F = F(2);

const BUDGET: u32 = offset_of!(Runtime, budget) as u32;

pub(crate) struct Asm {
    e: Encoder,
    origin: u32,
}

fn r(r: R) -> E {
    debug_assert!(!r.is_float());
    E(r.0)
}

fn f(r: R) -> F {
    debug_assert!(r.is_float());
    F(r.0 - 32)
}

fn condition(cond: Cond) -> Cc {
    match cond {
        Cond::Eq => Cc::E,
        Cond::Ne => Cc::Ne,
        Cond::LtSigned => Cc::L,
        Cond::GeSigned => Cc::Ge,
        Cond::LtUnsigned => Cc::B,
        Cond::GeUnsigned => Cc::Ae,
    }
}

impl Asm {
    fn get(&mut self, operand: Operand, scratch: E) -> E {
        match operand {
            Operand::Reg(from) => r(from),
            Operand::Imm(n) => {
                self.e.imm(scratch, n);
                scratch
            }
        }
    }

    fn number(&mut self, operand: Operand, scratch: F) -> F {
        match operand {
            Operand::Reg(from) => f(from),
            Operand::Imm(n) => {
                self.number_from(scratch, n);
                scratch
            }
        }
    }

    // Destroys AX.
    fn number_from(&mut self, d: F, n: u32) {
        self.e.imm(AX, n);
        self.e.number(d, AX);
    }

    // The processor has another idea of what a NaN looks like.
    fn tidy(&mut self, d: F) {
        self.e.fp(Fp::Compare, d, d);
        let number = self.e.branch(Cc::Np);
        self.number_from(d, 0x7fc0_0000);
        self.e.bind(number);
    }

    // It also has one answer for everything that is out of range.
    fn chop_to_int(&mut self, d: E, a: F) {
        self.e.chop_to_int(DX, a);
        self.number_from(F1, 0x4f00_0000);
        self.e.imm(CX, i32::MAX as u32);
        self.e.fp(Fp::Compare, a, F1);
        self.e.cmov(Cc::Ae, DX, CX);
        self.e.imm(CX, 0);
        self.e.fp(Fp::Compare, a, a);
        self.e.cmov(Cc::P, DX, CX);
        self.e.mov(d, DX);
    }

    fn take(&mut self, d: E, operand: Operand) {
        match operand {
            Operand::Reg(from) => self.e.mov(d, r(from)),
            Operand::Imm(n) => self.e.imm(d, n),
        }
    }

    // Can destroy AX.
    fn compare(&mut self, a: Operand, b: Operand) {
        let a = self.get(a, AX);
        match b {
            Operand::Imm(0) => self.e.test(a, a),
            Operand::Imm(n) => self.e.alu_imm(Alu::Cmp, a, n),
            Operand::Reg(b) => self.e.alu(Alu::Cmp, a, r(b)),
        }
    }

    fn alu(&mut self, op: Alu, d: E, a: Operand, b: Operand) {
        let commutes = op != Alu::Sub;
        let (a, b) = if commutes && b == Operand::Reg(R(d.0)) {
            (b, a)
        } else {
            (a, b)
        };
        match (a, b) {
            (Operand::Reg(a), Operand::Reg(b)) if op == Alu::Add && r(a) != d => {
                self.e.lea(d, r(a), r(b));
            }
            (Operand::Reg(a), Operand::Imm(n)) if op == Alu::Add && r(a) != d => {
                self.e.lea_imm(d, r(a), n);
            }
            (a, Operand::Reg(b)) if r(b) == d && a != Operand::Reg(b) => {
                self.take(AX, a);
                self.e.alu(op, AX, d);
                self.e.mov(d, AX);
            }
            (a, b) => {
                self.take(d, a);
                match b {
                    Operand::Imm(n) => self.e.alu_imm(op, d, n),
                    Operand::Reg(b) => self.e.alu(op, d, r(b)),
                }
            }
        }
    }

    fn shift(&mut self, op: Shift, d: E, a: Operand, b: Operand) {
        match b {
            Operand::Imm(by) => {
                self.take(d, a);
                self.e.shift_imm(op, d, by & 31);
            }
            Operand::Reg(by) => {
                self.take(AX, a);
                self.e.mov(CX, r(by));
                self.e.shift(op, AX);
                self.e.mov(d, AX);
            }
        }
    }

    // The processor faults where we want an answer.
    fn divide(&mut self, d: E, a: Operand, b: Operand, signed: bool) {
        self.take(CX, b);
        self.take(AX, a);
        self.e.test(CX, CX);
        let zero = self.e.branch(Cc::E);
        let negate = signed.then(|| {
            self.e.alu_imm(Alu::Cmp, CX, u32::MAX);
            self.e.branch(Cc::E)
        });
        if signed {
            self.e.cdq();
            self.e.unary(Unary::DivSigned, CX);
        } else {
            self.e.imm(DX, 0);
            self.e.unary(Unary::Div, CX);
        }
        let done = self.e.jump_ahead();
        let negated = negate.map(|negate| {
            self.e.bind(negate);
            self.e.unary(Unary::Neg, AX);
            self.e.jump_ahead()
        });
        self.e.bind(zero);
        self.e.imm(AX, 0);
        self.e.bind(done);
        if let Some(negated) = negated {
            self.e.bind(negated);
        }
        self.e.mov(d, AX);
    }

    fn base(&mut self, region: usize) -> E {
        if region == 0 {
            return FIRST_REGION;
        }
        let at = offset_of!(Runtime, regions) + region * size_of::<*mut u8>();
        self.e.load_wide(DI, RUNTIME, at as u32);
        DI
    }
}

impl Assembler for Asm {
    // AX, SI, DX and CX. DI is free as well, and takes the runtime for calls.
    const SCRATCH: [R; 4] = [R(0), R(6), R(2), R(1)];
    const VOLATILE: &'static [R] = &[R(8), R(9), R(10), R(11)];
    const PRESERVED: &'static [R] = &[R(12), R(13), R(14)];
    #[rustfmt::skip]
    const FLOATS: &'static [R] = &[
        R(35), R(36), R(37), R(38), R(39), R(40), R(41), R(42), R(43), R(44), R(45), R(46), R(47),
    ];
    // Not every processor can.
    const FUSES: bool = false;
    const STACK: u32 = FRAME / 4;
    const DIVIDES: bool = true;
    const SITE: u32 = 5;

    fn new(origin: u32, buffer: Vec<u8>) -> Self {
        Self {
            e: Encoder::new(buffer),
            origin,
        }
    }

    fn here(&self) -> u32 {
        self.origin + self.e.len()
    }

    fn finish(self) -> Vec<u8> {
        self.e.finish()
    }

    fn trampoline(&mut self) -> u32 {
        for r in SAVED {
            self.e.push(r);
        }
        self.e.alu_imm_wide(Alu::Sub, SP, FRAME);
        self.e.mov_wide(RUNTIME, DI);
        let registers = offset_of!(Runtime, registers) as u32;
        self.e.load_wide(REGISTERS, RUNTIME, registers);
        let regions = offset_of!(Runtime, regions) as u32;
        self.e.load_wide(FIRST_REGION, RUNTIME, regions);
        self.e.jump_to(SI);
        let leave = self.here();
        self.e.store(RUNTIME, offset_of!(Runtime, pc) as u32, AX);
        self.e.store(RUNTIME, offset_of!(Runtime, site) as u32, SI);
        self.e.alu_imm_wide(Alu::Add, SP, FRAME);
        for r in SAVED.into_iter().rev() {
            self.e.pop(r);
        }
        self.e.ret();
        leave
    }

    fn link(site: u32, to: u32) -> (u32, [u8; 4]) {
        (site + 1, to.wrapping_sub(site + 5).to_le_bytes())
    }

    fn set(&mut self, d: R, n: u32) {
        self.e.imm(r(d), n);
    }

    fn copy(&mut self, d: R, from: R) {
        match (d.is_float(), from.is_float()) {
            (false, false) => self.e.mov(r(d), r(from)),
            (false, true) => self.e.bits(r(d), f(from)),
            (true, false) => self.e.number(f(d), r(from)),
            (true, true) => self.e.fp_mov(f(d), f(from)),
        }
    }

    fn read_stack(&mut self, d: R, word: u32) {
        self.read(d, SP, word * 4);
    }

    fn write_stack(&mut self, word: u32, from: R) {
        self.write(SP, word * 4, from);
    }

    fn read_slot(&mut self, d: R, slot: u16) {
        self.read(d, REGISTERS, u32::from(slot) * 4);
    }

    fn write_slot(&mut self, slot: u16, value: Operand) {
        let offset = u32::from(slot) * 4;
        match value {
            Operand::Reg(from) => self.write(REGISTERS, offset, from),
            Operand::Imm(n) => self.e.store_imm(REGISTERS, offset, n),
        }
    }

    fn bin(&mut self, bin: Bin, d: R, a: Operand, b: Operand) {
        let d = r(d);
        match bin {
            Bin::Add => self.alu(Alu::Add, d, a, b),
            Bin::Sub => self.alu(Alu::Sub, d, a, b),
            Bin::And => self.alu(Alu::And, d, a, b),
            Bin::Or => self.alu(Alu::Or, d, a, b),
            Bin::Xor => self.alu(Alu::Xor, d, a, b),
            Bin::Shl => self.shift(Shift::Left, d, a, b),
            Bin::Shr => self.shift(Shift::Right, d, a, b),
            Bin::Sar => self.shift(Shift::Arithmetic, d, a, b),
            Bin::Mul => {
                self.take(AX, a);
                let b = self.get(b, CX);
                self.e.imul(AX, b);
                self.e.mov(d, AX);
            }
            Bin::MulHighSigned | Bin::MulHighUnsigned => {
                self.take(AX, a);
                let b = self.get(b, CX);
                let signed = bin == Bin::MulHighSigned;
                self.e
                    .unary(if signed { Unary::MulSigned } else { Unary::Mul }, b);
                self.e.mov(d, DX);
            }
            Bin::DivSigned => self.divide(d, a, b, true),
            Bin::DivUnsigned => self.divide(d, a, b, false),
        }
    }

    fn test(&mut self, cond: Cond, d: R, a: Operand, b: Operand) {
        self.compare(a, b);
        self.e.set(condition(cond), AX);
        self.e.mov(r(d), AX);
    }

    fn select(&mut self, cond: Cond, d: R, [a, b]: [Operand; 2], [yes, no]: [Operand; 2]) {
        let yes = self.get(yes, DX);
        self.compare(a, b);
        self.take(AX, no);
        self.e.cmov(condition(cond), AX, yes);
        self.e.mov(r(d), AX);
    }

    fn branch_if(&mut self, cond: Cond, a: Operand, b: Operand) -> Label {
        self.compare(a, b);
        self.e.branch(condition(cond))
    }

    fn extend(&mut self, d: R, from: R, width: Width, signed: bool) {
        match width {
            Width::Word => self.copy(d, from),
            _ => self.e.extend(r(d), r(from), width.bytes(), signed),
        }
    }

    fn float(&mut self, op: FloatOp, _: FloatMode, d: R, args: &[Operand]) {
        if op == FloatOp::FromInt {
            let from = self.get(args[0], AX);
            return self.e.convert_int(f(d), from);
        }
        let a = self.number(args[0], F0);
        let b = args.get(1).map_or(a, |&b| self.number(b, F1));
        let two = |e: &mut Encoder, op| {
            // Compute in place, unless that loses the other operand.
            let to = if f(d) == b && a != b { F0 } else { f(d) };
            e.fp_mov(to, a);
            e.fp(op, to, b);
            e.fp_mov(f(d), to);
        };
        match op {
            FloatOp::Add => two(&mut self.e, Fp::Add),
            FloatOp::Sub => two(&mut self.e, Fp::Sub),
            FloatOp::Mul => two(&mut self.e, Fp::Mul),
            FloatOp::Div => two(&mut self.e, Fp::Div),
            FloatOp::Sqrt => self.e.fp(Fp::Sqrt, f(d), a),
            // Exact until the sum, and cutting off digits twice is no
            // different from once.
            FloatOp::MulAdd => {
                self.e.fp(Fp::Widen, F0, a);
                self.e.fp(Fp::Widen, F1, b);
                self.e.fp(Fp::MulWide, F0, F1);
                let c = self.number(args[2], F2);
                self.e.fp(Fp::Widen, F1, c);
                self.e.fp(Fp::AddWide, F0, F1);
                self.e.fp(Fp::Narrow, f(d), F0);
            }
            FloatOp::Neg | FloatOp::Abs => {
                self.e.fp_mov(F1, a);
                self.number_from(
                    F2,
                    if op == FloatOp::Neg {
                        1 << 31
                    } else {
                        !(1 << 31)
                    },
                );
                let op = if op == FloatOp::Neg { Fp::Xor } else { Fp::And };
                self.e.fp(op, F1, F2);
                return self.e.fp_mov(f(d), F1);
            }
            FloatOp::ToInt => return self.chop_to_int(r(d), a),
            FloatOp::Equal | FloatOp::Less => {
                self.e.fp_mov(F0, a);
                self.e.fp_test(F0, b, op == FloatOp::Less);
                self.e.bits(AX, F0);
                self.e.alu_imm(Alu::And, AX, 1);
                return self.e.mov(r(d), AX);
            }
            FloatOp::FromInt => {}
        }
        self.tidy(f(d));
    }

    fn dot(&mut self, d: R, terms: &[[Operand; 2]]) {
        for (i, &[a, b]) in terms.iter().enumerate() {
            let first = if i == 0 { F0 } else { F1 };
            let a = self.number(a, first);
            self.e.fp(Fp::Widen, first, a);
            let b = self.number(b, F2);
            self.e.fp(Fp::Widen, F2, b);
            self.e.fp(Fp::MulWide, first, F2);
            if i > 0 {
                self.e.fp(Fp::AddWide, F0, F1);
            }
        }
        self.e.fp(Fp::Narrow, f(d), F0);
        self.tidy(f(d));
    }

    fn expect_mode(&mut self, number: u32) -> Label {
        let at = offset_of!(Runtime, mode) as u32;
        self.e.alu_memory(Alu::Cmp, RUNTIME, at, number);
        self.e.branch(Cc::Ne)
    }

    fn enter_mode(&mut self, number: u32) {
        let at = offset_of!(Runtime, mode) as u32;
        self.e.store_imm(RUNTIME, at, number);
        let control = offset_of!(Runtime, controls) as u32 + number * 4;
        self.e.set_control(RUNTIME, control);
    }

    fn enter_region(&mut self, region: &Region, address: R, width: Width, low: u32) -> Label {
        let mask = (region.size - 1) & !(width.bytes() - 1);
        let bits = region.mask | low;
        if region.value == 0 {
            self.e.test_imm(r(address), bits);
        } else {
            self.e.mov(SI, r(address));
            self.e.alu_imm(Alu::And, SI, bits);
            self.e.alu_imm(Alu::Cmp, SI, region.value);
        }
        let miss = self.e.branch(Cc::Ne);
        self.e.mov(SI, r(address));
        self.e.alu_imm(Alu::And, SI, mask);
        miss
    }

    fn branch_if_any(&mut self, register: R, bits: u32) -> Label {
        self.e.test_imm(r(register), bits);
        self.e.branch(Cc::Ne)
    }

    fn avoid_code(&mut self) -> Label {
        self.e.mov(DX, SI);
        self.e.shift_imm(Shift::Right, DX, CodeMap::PAGE_SHIFT);
        self.e
            .load_wide(DI, RUNTIME, offset_of!(Runtime, pages) as u32);
        self.e.is_zero_at(DI, DX);
        self.e.branch(Cc::Ne)
    }

    fn load(&mut self, d: R, region: usize, width: Width, signed: bool) {
        let base = self.base(region);
        if d.is_float() {
            self.e.load_float_at(f(d), base, SI);
        } else {
            self.e.load_at(r(d), base, SI, width.bytes(), signed);
        }
    }

    fn store(&mut self, value: Operand, region: usize, width: Width) {
        let base = self.base(region);
        if let Operand::Reg(from) = value
            && from.is_float()
        {
            if width == Width::Word {
                return self.e.store_float_at(f(from), base, SI);
            }
            self.e.bits(CX, f(from));
            return self.e.store_at(CX, base, SI, width.bytes());
        }
        let value = self.get(value, CX);
        self.e.store_at(value, base, SI, width.bytes());
    }

    fn call(&mut self, function: Function) {
        self.e.mov_wide(DI, RUNTIME);
        self.e.call_at(RUNTIME, Runtime::offset(function));
    }

    fn bind(&mut self, label: Label) {
        self.e.bind(label);
    }

    fn jump(&mut self, to: u32) {
        let end = self.here() + 5;
        self.e.jump_by(to.wrapping_sub(end));
    }

    fn spend(&mut self, cycles: u32) -> Label {
        self.e.alu_memory(Alu::Sub, RUNTIME, BUDGET, cycles);
        self.e.branch(Cc::Le)
    }

    fn charge(&mut self, cycles: i32) {
        self.e.alu_memory(Alu::Sub, RUNTIME, BUDGET, cycles as u32);
    }

    fn jump_to_target(&mut self) -> Label {
        const { assert!(size_of::<Target>() == 16) };
        self.e.mov(SI, AX);
        self.e.shift_imm(Shift::Right, SI, 2);
        self.e.alu_imm(Alu::And, SI, TARGETS as u32 - 1);
        self.e
            .load_wide(DI, RUNTIME, offset_of!(Runtime, targets) as u32);
        self.e.element(SI, DI);
        self.e.load(DX, SI, offset_of!(Target, pc) as u32);
        self.e.alu(Alu::Cmp, DX, AX);
        let missing = self.e.branch(Cc::Ne);
        self.e.jump_at(SI, offset_of!(Target, code) as u32);
        missing
    }
}

impl Asm {
    fn read(&mut self, d: R, base: E, offset: u32) {
        if d.is_float() {
            self.e.load_float(f(d), base, offset);
        } else {
            self.e.load(r(d), base, offset);
        }
    }

    fn write(&mut self, base: E, offset: u32, from: R) {
        if from.is_float() {
            self.e.store_float(base, offset, f(from));
        } else {
            self.e.store(base, offset, r(from));
        }
    }
}

/// MXCSR for a mode, with all exceptions off.
pub(crate) fn control_for(mode: FloatMode) -> u32 {
    let flush = if mode.flush { 1 << 15 | 1 << 6 } else { 0 };
    0x1f80 | flush | if mode.toward_zero { 3 << 13 } else { 0 }
}

/// MXCSR.
#[allow(unsafe_code, reason = "Rust has no name for this register")]
pub(crate) fn control() -> u32 {
    let mut control = 0u32;
    // SAFETY: writes only `control`.
    unsafe { std::arch::asm!("stmxcsr [{}]", in(reg) &raw mut control, options(nostack)) };
    control
}

/// Set MXCSR.
#[allow(unsafe_code, reason = "Rust has no name for this register")]
pub(crate) unsafe fn set_control(control: u32) {
    // SAFETY: the caller restores what Rust expects.
    unsafe { std::arch::asm!("ldmxcsr [{}]", in(reg) &raw const control, options(nostack)) };
}

/// The processor notices by itself.
#[allow(unsafe_code, reason = "the other hosts need it")]
pub(crate) unsafe fn synchronize(_: *mut u8, _: *mut u8, _: usize) {}
