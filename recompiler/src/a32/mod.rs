//! 32-bit ARM, version 7 and later. The code is not Thumb.

mod encode;

use crate::compiler::{Runtime, TARGETS, Target};
use crate::emit::{Assembler, Function, Label, Operand, R};
use crate::ir::{Bin, Cond};
use crate::{CodeMap, Region, Width};
use encode::{Cc, Dp, Encoder, FAR, G, SP, Shift};
use std::mem::{offset_of, size_of};

/// Takes a block's address too.
pub(crate) type Enter = unsafe extern "C" fn(*mut Runtime, usize);

// Registers with one job throughout. Calls preserve them all.
const REGISTERS: G = G(4);
const FIRST_REGION: G = G(5);
const BUDGET: G = G(7);

const T0: G = G(0);
const T1: G = G(1);
const T2: G = G(2);
const T3: G = G(3);

// r4 to r11 and the link register, with r3 to keep the stack aligned.
const SAVED: u32 = 0x0ff8;
const LINK: u32 = 1 << 14;
const COUNTER: u32 = 1 << 15;

const FRAME: u32 = 512;
// Pointers with no register of their own, at the end of the frame.
const RUNTIME: u32 = FRAME - 4;
const PAGES: u32 = FRAME - 8;
const TABLE: u32 = FRAME - 12;
const SECOND_REGION: u32 = FRAME - 16;

pub(crate) struct Asm {
    e: Encoder,
    // Where the block goes, in instructions.
    origin: u32,
}

fn g(r: R) -> G {
    G(u32::from(r.0))
}

fn condition(cond: Cond) -> Cc {
    match cond {
        Cond::Eq => Cc::Eq,
        Cond::Ne => Cc::Ne,
        Cond::LtSigned => Cc::Lt,
        Cond::GeSigned => Cc::Ge,
        Cond::LtUnsigned => Cc::Lo,
        Cond::GeUnsigned => Cc::Hs,
    }
}

impl Asm {
    fn get(&mut self, operand: Operand, scratch: G) -> G {
        match operand {
            Operand::Reg(r) => g(r),
            Operand::Imm(n) => {
                self.e.imm(scratch, n);
                scratch
            }
        }
    }

    // `scratch` can hold the second operand.
    fn compare(&mut self, a: Operand, b: Operand, scratch: G) {
        let a = self.get(a, T0);
        if let Operand::Imm(n) = b
            && (self.e.dp_imm(Dp::Cmp, T0_UNUSED, a, n)
                || n != 0 && self.e.dp_imm(Dp::Cmn, T0_UNUSED, a, n.wrapping_neg()))
        {
            return;
        }
        let b = self.get(b, scratch);
        self.e.dp(Dp::Cmp, T0_UNUSED, a, b);
    }

    fn shift(&mut self, op: Shift, d: G, n: G, by: Operand) {
        match by {
            Operand::Imm(by) => self.e.shift_imm(op, d, n, by & 31),
            Operand::Reg(by) => {
                // The processor uses eight bits of the count.
                self.e.dp_imm(Dp::And, FAR, g(by), 31);
                self.e.shift(op, d, n, FAR);
            }
        }
    }

    // `opposite` undoes the operation with an inverted or negated constant.
    fn arithmetic(&mut self, op: Dp, d: G, n: G, b: Operand) {
        if let Operand::Imm(imm) = b {
            let opposite = match op {
                Dp::Add => Some((Dp::Sub, imm.wrapping_neg())),
                Dp::Sub => Some((Dp::Add, imm.wrapping_neg())),
                Dp::And => Some((Dp::Bic, !imm)),
                _ => None,
            };
            if self.e.dp_imm(op, d, n, imm)
                || opposite.is_some_and(|(op, imm)| self.e.dp_imm(op, d, n, imm))
            {
                return;
            }
        }
        let m = self.get(b, T1);
        self.e.dp(op, d, n, m);
    }
}

// Comparisons ignore their destination, which must be written as zero.
const T0_UNUSED: G = G(0);

impl Assembler for Asm {
    const SCRATCH: [R; 4] = [R(0), R(1), R(2), R(3)];
    const VOLATILE: &'static [R] = &[R(14)];
    const PRESERVED: &'static [R] = &[R(6), R(8), R(9), R(10), R(11)];
    const STACK: u32 = SECOND_REGION / 4;
    // Some of these processors cannot.
    const DIVIDES: bool = false;
    const SITE: u32 = 4;

    fn new(origin: u32) -> Self {
        Self {
            e: Encoder::default(),
            origin: origin / 4,
        }
    }

    fn here(&self) -> u32 {
        (self.origin + self.e.len()) * 4
    }

    fn finish(self) -> Vec<u8> {
        let words = self.e.finish();
        words.into_iter().flat_map(u32::to_le_bytes).collect()
    }

    fn trampoline(&mut self) -> u32 {
        let budget = offset_of!(Runtime, budget) as u32;
        let regions = offset_of!(Runtime, regions) as u32;
        let e = &mut self.e;
        e.push(SAVED | LINK);
        e.dp_imm(Dp::Sub, SP, SP, FRAME);
        e.str(T0, SP, RUNTIME);
        for (from, to) in [
            (offset_of!(Runtime, pages) as u32, PAGES),
            (offset_of!(Runtime, targets) as u32, TABLE),
            (regions + 4, SECOND_REGION),
        ] {
            e.ldr(T2, T0, from);
            e.str(T2, SP, to);
        }
        e.ldr(REGISTERS, T0, offset_of!(Runtime, registers) as u32);
        e.ldr(FIRST_REGION, T0, regions);
        e.ldr(BUDGET, T0, budget);
        e.bx(T1);
        let leave = self.here();
        let e = &mut self.e;
        e.ldr(T2, SP, RUNTIME);
        e.str(BUDGET, T2, budget);
        e.str(T0, T2, offset_of!(Runtime, pc) as u32);
        e.str(T1, T2, offset_of!(Runtime, site) as u32);
        e.dp_imm(Dp::Add, SP, SP, FRAME);
        e.pop(SAVED | COUNTER);
        leave
    }

    fn link(site: u32, to: u32) -> (u32, [u8; 4]) {
        (site, Encoder::branch(site / 4, to / 4).to_le_bytes())
    }

    fn set(&mut self, d: R, n: u32) {
        self.e.imm(g(d), n);
    }

    fn copy(&mut self, d: R, from: R) {
        self.e.mov(g(d), g(from));
    }

    fn read_stack(&mut self, d: R, word: u32) {
        self.e.ldr(g(d), SP, word * 4);
    }

    fn write_stack(&mut self, word: u32, from: R) {
        self.e.str(g(from), SP, word * 4);
    }

    fn read_slot(&mut self, d: R, slot: u8) {
        self.e.ldr(g(d), REGISTERS, u32::from(slot) * 4);
    }

    fn write_slot(&mut self, slot: u8, value: Operand) {
        let value = self.get(value, T1);
        self.e.str(value, REGISTERS, u32::from(slot) * 4);
    }

    fn bin(&mut self, bin: Bin, d: R, a: Operand, b: Operand) {
        let d = g(d);
        if let (Bin::Sub, Operand::Imm(n), Operand::Reg(b)) = (bin, a, b)
            && self.e.dp_imm(Dp::Rsb, d, g(b), n)
        {
            return;
        }
        let n = self.get(a, T0);
        match bin {
            Bin::Add => self.arithmetic(Dp::Add, d, n, b),
            Bin::Sub => self.arithmetic(Dp::Sub, d, n, b),
            Bin::And => self.arithmetic(Dp::And, d, n, b),
            Bin::Or => self.arithmetic(Dp::Orr, d, n, b),
            Bin::Xor if b == Operand::Imm(u32::MAX) => self.e.dp(Dp::Mvn, d, G(0), n),
            Bin::Xor => self.arithmetic(Dp::Eor, d, n, b),
            Bin::Shl => self.shift(Shift::Left, d, n, b),
            Bin::Shr => self.shift(Shift::Right, d, n, b),
            Bin::Sar => self.shift(Shift::Arithmetic, d, n, b),
            Bin::Mul => {
                let m = self.get(b, T1);
                self.e.mul(d, n, m);
            }
            Bin::MulHighSigned | Bin::MulHighUnsigned => {
                let m = self.get(b, T1);
                self.e.mul_high(d, FAR, n, m, bin == Bin::MulHighSigned);
            }
            Bin::DivSigned | Bin::DivUnsigned => unreachable!("calls `Function::Divide`"),
        }
    }

    fn test(&mut self, cond: Cond, d: R, a: Operand, b: Operand) {
        self.compare(a, b, T1);
        self.e.flag(condition(cond), g(d));
    }

    fn select(&mut self, cond: Cond, d: R, [a, b]: [Operand; 2], [yes, no]: [Operand; 2]) {
        let (d, cc) = (g(d), condition(cond));
        let yes = self.get(yes, T2);
        let no = self.get(no, T3);
        self.compare(a, b, T1);
        if d == yes {
            self.e.mov_if(cc.inverted(), d, no);
        } else {
            self.e.mov(d, no);
            self.e.mov_if(cc, d, yes);
        }
    }

    fn branch_if(&mut self, cond: Cond, a: Operand, b: Operand) -> Label {
        self.compare(a, b, T1);
        self.e.branch_if(condition(cond))
    }

    fn extend(&mut self, d: R, from: R, width: Width, signed: bool) {
        match width {
            Width::Word => self.e.mov(g(d), g(from)),
            _ => self.e.extend(g(d), g(from), width.bytes(), signed),
        }
    }

    fn enter_region(&mut self, region: &Region, address: R, width: Width) -> Label {
        let (address, e) = (g(address), &mut self.e);
        if region.value == 0 {
            let (low, ones) = (region.mask.trailing_zeros(), region.mask.count_ones());
            if e.dp_imm(Dp::Tst, T0_UNUSED, address, region.mask) {
            } else if region.mask >> low == u32::MAX >> (32 - ones) {
                e.field(T1, address, low, ones);
                e.dp_imm(Dp::Cmp, T0_UNUSED, T1, 0);
            } else {
                e.imm(T1, region.mask);
                e.dp(Dp::Tst, T0_UNUSED, address, T1);
            }
        } else {
            e.imm(T1, region.mask);
            e.dp(Dp::And, T1, address, T1);
            if !e.dp_imm(Dp::Cmp, T0_UNUSED, T1, region.value) {
                e.imm(T2, region.value);
                e.dp(Dp::Cmp, T0_UNUSED, T1, T2);
            }
        }
        let miss = e.branch_if(Cc::Ne);
        e.field(T1, address, 0, region.size.ilog2());
        if width != Width::Byte {
            e.dp_imm(Dp::Bic, T1, T1, width.bytes() - 1);
        }
        miss
    }

    fn avoid_code(&mut self) -> Label {
        self.e.shift_imm(Shift::Right, T2, T1, CodeMap::PAGE_SHIFT);
        self.e.ldr(FAR, SP, PAGES);
        self.e.load_at(T2, FAR, T2, 1, false);
        self.e.dp_imm(Dp::Cmp, T0_UNUSED, T2, 0);
        self.e.branch_if(Cc::Ne)
    }

    fn load(&mut self, d: R, region: usize, width: Width, signed: bool) {
        let base = self.base(region);
        self.e.load_at(g(d), base, T1, width.bytes(), signed);
    }

    fn store(&mut self, value: Operand, region: usize, width: Width) {
        let base = self.base(region);
        let value = self.get(value, T3);
        self.e.store_at(value, base, T1, width.bytes());
    }

    fn call(&mut self, function: Function) {
        let budget = offset_of!(Runtime, budget) as u32;
        self.e.ldr(T0, SP, RUNTIME);
        self.e.str(BUDGET, T0, budget);
        self.e.ldr(FAR, T0, Runtime::offset(function));
        self.e.blx(FAR);
        self.e.ldr(FAR, SP, RUNTIME);
        self.e.ldr(BUDGET, FAR, budget);
    }

    fn bind(&mut self, label: Label) {
        self.e.bind(label);
    }

    fn jump(&mut self, to: u32) {
        let from = self.origin + self.e.len();
        self.e.jump(from, to / 4);
    }

    fn spend(&mut self, cycles: u32) -> Label {
        if !self.e.dp_imm(Dp::SubFlags, BUDGET, BUDGET, cycles) {
            self.e.imm(FAR, cycles);
            self.e.dp(Dp::SubFlags, BUDGET, BUDGET, FAR);
        }
        self.e.branch_if(Cc::Le)
    }

    fn jump_to_target(&mut self) -> Label {
        let e = &mut self.e;
        e.field(T1, T0, 2, TARGETS.ilog2());
        e.ldr(T2, SP, TABLE);
        e.add_shifted(T2, T2, T1, size_of::<Target>().ilog2());
        e.ldr(T3, T2, offset_of!(Target, pc) as u32);
        e.ldr(FAR, T2, offset_of!(Target, code) as u32);
        e.dp(Dp::Cmp, T0_UNUSED, T3, T0);
        let missing = e.branch_if(Cc::Ne);
        e.bx(FAR);
        missing
    }
}

impl Asm {
    fn base(&mut self, region: usize) -> G {
        if region == 0 {
            return FIRST_REGION;
        }
        self.e.ldr(FAR, SP, SECOND_REGION);
        FAR
    }
}

/// Make the instruction side see what the data side wrote.
#[allow(unsafe_code, reason = "cache maintenance")]
pub(crate) unsafe fn synchronize(start: *mut u8, len: usize) {
    // `cacheflush`, which the libc crate does not name for every system.
    const CACHE_FLUSH: libc::c_long = 0x000f_0002;
    let start = start as usize;
    // SAFETY: cache maintenance of memory that the caller owns.
    unsafe { libc::syscall(CACHE_FLUSH, start, start + len, 0) };
}
