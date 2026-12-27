//! x86-64, with the System V calling convention on every system.

mod encode;

use crate::compiler::{Runtime, TARGETS, Target};
use crate::emit::{Assembler, Function, Label, Operand, R};
use crate::ir::{Bin, Cond};
use crate::{CodeMap, Region, Width};
use encode::{AX, Alu, BP, BX, CX, Cc, DI, DX, E, Encoder, SI, SP, Shift, Unary};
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

const BUDGET: u32 = offset_of!(Runtime, budget) as u32;

pub(crate) struct Asm {
    e: Encoder,
    origin: u32,
}

fn r(r: R) -> E {
    E(r.0)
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
    const STACK: u32 = FRAME / 4;
    const DIVIDES: bool = true;
    const SITE: u32 = 5;

    fn new(origin: u32) -> Self {
        Self {
            e: Encoder::default(),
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
        self.e.mov(r(d), r(from));
    }

    fn read_stack(&mut self, d: R, word: u32) {
        self.e.load(r(d), SP, word * 4);
    }

    fn write_stack(&mut self, word: u32, from: R) {
        self.e.store(SP, word * 4, r(from));
    }

    fn read_slot(&mut self, d: R, slot: u8) {
        self.e.load(r(d), REGISTERS, u32::from(slot) * 4);
    }

    fn write_slot(&mut self, slot: u8, value: Operand) {
        let offset = u32::from(slot) * 4;
        match value {
            Operand::Reg(from) => self.e.store(REGISTERS, offset, r(from)),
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
            Width::Word => self.e.mov(r(d), r(from)),
            _ => self.e.extend(r(d), r(from), width.bytes(), signed),
        }
    }

    fn enter_region(&mut self, region: &Region, address: R, width: Width) -> Label {
        let mask = (region.size - 1) & !(width.bytes() - 1);
        if region.value == 0 {
            self.e.test_imm(r(address), region.mask);
        } else {
            self.e.mov(SI, r(address));
            self.e.alu_imm(Alu::And, SI, region.mask);
            self.e.alu_imm(Alu::Cmp, SI, region.value);
        }
        let miss = self.e.branch(Cc::Ne);
        self.e.mov(SI, r(address));
        self.e.alu_imm(Alu::And, SI, mask);
        miss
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
        self.e.load_at(r(d), base, SI, width.bytes(), signed);
    }

    fn store(&mut self, value: Operand, region: usize, width: Width) {
        let base = self.base(region);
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

/// The processor notices by itself.
#[allow(unsafe_code, reason = "the other hosts need it")]
pub(crate) unsafe fn synchronize(_: *mut u8, _: usize) {}
