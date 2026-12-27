//! 32-bit ARM, version 7 and later. The code is not Thumb.

mod encode;

use crate::compiler::{Runtime, TARGETS, Target};
use crate::emit::{Assembler, Function, Label, Operand, R};
use crate::ir::{Bin, Cond};
use crate::{CodeMap, FloatMode, FloatOp, Region, Width};
use encode::{Cc, D, Dp, Encoder, FAR, Fp, G, S, SP, Shift};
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

const F0: S = S(0);
const F1: S = S(1);
// For double precision, in the first six of the others.
const D0: D = D(0);
const D1: D = D(1);
const D2: D = D(2);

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
    debug_assert!(!r.is_float());
    G(u32::from(r.0))
}

fn s(r: R) -> S {
    debug_assert!(r.is_float());
    S(u32::from(r.0) - 32)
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
            Operand::Reg(r) if r.is_float() => {
                self.e.bits(scratch, s(r));
                scratch
            }
            Operand::Reg(r) => g(r),
            Operand::Imm(n) => {
                self.e.imm(scratch, n);
                scratch
            }
        }
    }

    // Constants go through `FAR`.
    fn number(&mut self, operand: Operand, scratch: S) -> S {
        match operand {
            Operand::Reg(r) => s(r),
            Operand::Imm(n) => {
                self.e.imm(FAR, n);
                self.e.number(scratch, FAR);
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
    #[rustfmt::skip]
    const FLOATS: &'static [R] = &[
        R(38), R(39), R(40), R(41), R(42), R(43), R(44), R(45), R(46), R(47),
    ];
    // Some of these processors cannot.
    const FUSES: bool = false;
    const STACK: u32 = SECOND_REGION / 4;
    // Some of these processors cannot.
    const DIVIDES: bool = false;
    const SITE: u32 = 4;

    fn new(origin: u32, buffer: Vec<u8>) -> Self {
        Self {
            e: Encoder::new(buffer),
            origin: origin / 4,
        }
    }

    fn here(&self) -> u32 {
        (self.origin + self.e.len()) * 4
    }

    fn finish(self) -> Vec<u8> {
        self.e.finish()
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
        match (d.is_float(), from.is_float()) {
            (false, false) => self.e.mov(g(d), g(from)),
            (false, true) => self.e.bits(g(d), s(from)),
            (true, false) => self.e.number(s(d), g(from)),
            (true, true) => self.e.fp(Fp::Move, s(d), s(from)),
        }
    }

    fn read_stack(&mut self, d: R, word: u32) {
        self.read(d, SP, word * 4);
    }

    fn write_stack(&mut self, word: u32, from: R) {
        self.write(from, SP, word * 4);
    }

    fn read_slot(&mut self, d: R, slot: u16) {
        self.read(d, REGISTERS, u32::from(slot) * 4);
    }

    fn write_slot(&mut self, slot: u16, value: Operand) {
        if let Operand::Reg(r) = value {
            return self.write(r, REGISTERS, u32::from(slot) * 4);
        }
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
            Width::Word => self.copy(d, from),
            _ => self.e.extend(g(d), g(from), width.bytes(), signed),
        }
    }

    fn float(&mut self, op: FloatOp, _: FloatMode, d: R, args: &[Operand]) {
        if op == FloatOp::FromInt {
            let from = self.get(args[0], T0);
            self.e.number(F0, from);
            return self.e.fp(Fp::FromInt, s(d), F0);
        }
        let a = self.number(args[0], F0);
        if op == FloatOp::MulAdd {
            // Exact until the sum, and cutting off digits twice is no
            // different from once.
            self.e.widen(D0, a);
            let b = self.number(args[1], D1.half());
            self.e.widen(D1, b);
            self.e.mul_wide(D0, D1);
            let c = self.number(args[2], D1.half());
            self.e.widen(D1, c);
            self.e.add_wide(D0, D1);
            return self.e.narrow(s(d), D0);
        }
        let b = args.get(1).map_or(a, |&b| self.number(b, F1));
        let e = &mut self.e;
        match op {
            FloatOp::Add => e.fp2(Fp::Add, s(d), a, b),
            FloatOp::Sub => e.fp2(Fp::Sub, s(d), a, b),
            FloatOp::Mul => e.fp2(Fp::Mul, s(d), a, b),
            FloatOp::Div => e.fp2(Fp::Div, s(d), a, b),
            FloatOp::Sqrt => e.fp(Fp::Sqrt, s(d), a),
            FloatOp::Neg => e.fp(Fp::Neg, s(d), a),
            FloatOp::Abs => e.fp(Fp::Abs, s(d), a),
            FloatOp::ToInt => {
                e.fp(Fp::ToInt, F0, a);
                e.bits(g(d), F0);
            }
            FloatOp::Equal | FloatOp::Less => {
                e.fp_compare(a, b);
                e.flag(if op == FloatOp::Equal { Cc::Eq } else { Cc::Mi }, g(d));
            }
            FloatOp::FromInt | FloatOp::MulAdd => {}
        }
    }

    fn dot(&mut self, d: R, terms: &[[Operand; 2]]) {
        for (i, &[a, b]) in terms.iter().enumerate() {
            let first = if i == 0 { D0 } else { D1 };
            let a = self.number(a, first.half());
            self.e.widen(first, a);
            let b = self.number(b, D2.half());
            self.e.widen(D2, b);
            self.e.mul_wide(first, D2);
            if i > 0 {
                self.e.add_wide(D0, D1);
            }
        }
        self.e.narrow(s(d), D0);
    }

    fn expect_mode(&mut self, number: u32) -> Label {
        self.e.ldr(FAR, SP, RUNTIME);
        self.e.ldr(FAR, FAR, offset_of!(Runtime, mode) as u32);
        self.e.dp_imm(Dp::Cmp, T0_UNUSED, FAR, number);
        self.e.branch_if(Cc::Ne)
    }

    fn enter_mode(&mut self, number: u32) {
        self.e.ldr(T1, SP, RUNTIME);
        self.e.imm(FAR, number);
        self.e.str(FAR, T1, offset_of!(Runtime, mode) as u32);
        let control = offset_of!(Runtime, controls) as u32 + number * 4;
        self.e.ldr(FAR, T1, control);
        self.e.set_control(FAR);
    }

    fn enter_region(&mut self, region: &Region, address: R, width: Width, low: u32) -> Label {
        let (address, e) = (g(address), &mut self.e);
        let bits = region.mask | low;
        if region.value == 0 {
            let (first, ones) = (bits.trailing_zeros(), bits.count_ones());
            if e.dp_imm(Dp::Tst, T0_UNUSED, address, bits) {
            } else if bits >> first == u32::MAX >> (32 - ones) {
                e.field(T1, address, first, ones);
                e.dp_imm(Dp::Cmp, T0_UNUSED, T1, 0);
            } else {
                e.imm(T1, bits);
                e.dp(Dp::Tst, T0_UNUSED, address, T1);
            }
        } else {
            e.imm(T1, bits);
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

    fn branch_if_any(&mut self, r: R, bits: u32) -> Label {
        let done = self.e.dp_imm(Dp::Tst, T0_UNUSED, g(r), bits);
        debug_assert!(done, "eight bits");
        self.e.branch_if(Cc::Ne)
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
        if d.is_float() {
            self.e.load_at(T2, base, T1, 4, false);
            self.e.number(s(d), T2);
        } else {
            self.e.load_at(g(d), base, T1, width.bytes(), signed);
        }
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

    fn charge(&mut self, cycles: i32) {
        let op = if cycles < 0 { Dp::Add } else { Dp::Sub };
        let done = self.e.dp_imm(op, BUDGET, BUDGET, cycles.unsigned_abs());
        debug_assert!(done, "charges are small");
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
    fn read(&mut self, d: R, base: G, offset: u32) {
        if d.is_float() {
            self.e.ldr_float(s(d), base, offset);
        } else {
            self.e.ldr(g(d), base, offset);
        }
    }

    fn write(&mut self, from: R, base: G, offset: u32) {
        if from.is_float() {
            self.e.str_float(s(from), base, offset);
        } else {
            self.e.str(g(from), base, offset);
        }
    }

    fn base(&mut self, region: usize) -> G {
        if region == 0 {
            return FIRST_REGION;
        }
        self.e.ldr(FAR, SP, SECOND_REGION);
        FAR
    }
}

/// FPSCR for a mode. NaNs always have one form.
pub(crate) fn control_for(mode: FloatMode) -> u32 {
    1 << 25 | u32::from(mode.flush) << 24 | if mode.toward_zero { 3 << 22 } else { 0 }
}

/// FPSCR.
#[allow(unsafe_code, reason = "Rust has no name for this register")]
pub(crate) fn control() -> u32 {
    let control: u32;
    // SAFETY: only reads.
    unsafe { std::arch::asm!("vmrs {}, fpscr", out(reg) control, options(nomem, nostack)) };
    control
}

/// Set FPSCR.
#[allow(unsafe_code, reason = "Rust has no name for this register")]
pub(crate) unsafe fn set_control(control: u32) {
    // SAFETY: the caller restores what Rust expects.
    unsafe { std::arch::asm!("vmsr fpscr, {}", in(reg) control, options(nostack)) };
}

/// Make the instruction side see what the data side wrote.
#[allow(unsafe_code, reason = "cache maintenance")]
pub(crate) unsafe fn synchronize(written: *mut u8, run: *mut u8, len: usize) {
    // `cacheflush`, which the libc crate does not name for every system.
    const CACHE_FLUSH: libc::c_long = 0x000f_0002;
    let flush = |start: *mut u8| {
        let start = start as usize;
        // SAFETY: cache maintenance of memory that the caller owns.
        unsafe { libc::syscall(CACHE_FLUSH, start, start + len, 0) };
    };
    flush(written);
    if run != written {
        flush(run);
    }
}
