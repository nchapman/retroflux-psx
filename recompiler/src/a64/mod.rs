//! ARM64.

mod encode;

use crate::compiler::{Runtime, TARGETS, Target};
use crate::emit::{Assembler, Function, Label, Operand, Place, R};
use crate::ir::{Bin, Cond};
use crate::{CodeMap, Region, Width};
use encode::{Cc, Encoder, SP, W, ZERO};
use std::mem::{offset_of, size_of};

/// Takes a block's address too.
pub(crate) type Enter = unsafe extern "C" fn(*mut Runtime, usize);

// Registers with one job throughout. Calls preserve them all.
const REGISTERS: u32 = 19;
const REGIONS: [u32; 2] = [20, 24];
const BUDGET: W = W(21);
const RUNTIME: u32 = 22;
const PAGES: u32 = 23;

const T0: W = W(0);
const T1: W = W(1);
const T2: W = W(2);
const T3: W = W(3);
const FAR: u32 = 16;

const FRAME: u32 = 512;

pub(crate) struct Asm {
    e: Encoder,
    // Where the block goes, in instructions.
    origin: u32,
}

fn w(r: R) -> W {
    W(u32::from(r.0))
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
    fn reg(&mut self, operand: Operand, scratch: W) -> W {
        match operand {
            Operand::Reg(r) => w(r),
            Operand::Imm(0) => ZERO,
            Operand::Imm(n) => {
                self.e.imm(scratch, n);
                scratch
            }
        }
    }

    // `scratch` can hold the second operand.
    fn compare(&mut self, a: Operand, b: Operand, scratch: W) {
        let a = self.reg(a, T0);
        if let Operand::Imm(n) = b
            && a != ZERO
            && self.e.cmp_imm(a, n)
        {
            return;
        }
        let b = self.reg(b, scratch);
        self.e.cmp(a, b);
    }

    fn bin_imm(&mut self, bin: Bin, d: W, n: W, imm: u32) -> bool {
        match bin {
            Bin::Add => return self.e.add_imm(d, n, imm),
            Bin::Sub => return self.e.add_imm(d, n, imm.wrapping_neg()),
            Bin::And => return self.e.and_imm(d, n, imm),
            Bin::Or => return self.e.orr_imm(d, n, imm),
            Bin::Xor if imm == u32::MAX => self.e.mvn(d, n),
            Bin::Xor => return self.e.eor_imm(d, n, imm),
            Bin::Shl => self.e.lsl_imm(d, n, imm & 31),
            Bin::Shr => self.e.lsr_imm(d, n, imm & 31),
            Bin::Sar => self.e.asr_imm(d, n, imm & 31),
            _ => return false,
        }
        true
    }

    fn settled(&mut self, place: Place, scratch: W) -> W {
        match place {
            Place::Known(n) => self.reg(Operand::Imm(n), scratch),
            Place::Held(r) => w(r),
            Place::Spilled(word) => {
                self.e.ldr(scratch, SP, word * 4);
                scratch
            }
        }
    }
}

impl Assembler for Asm {
    const SCRATCH: [R; 4] = [R(0), R(1), R(2), R(3)];
    #[rustfmt::skip]
    const VOLATILE: &'static [R] = &[
        R(4), R(5), R(6), R(7), R(8), R(9), R(10), R(11), R(12), R(13), R(14), R(15),
    ];
    const PRESERVED: &'static [R] = &[R(25), R(26), R(27), R(28)];
    const STACK: u32 = FRAME / 4;
    const DIVIDES: bool = true;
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
        let saved = [(29, 30), (19, 20), (21, 22), (23, 24), (25, 26), (27, 28)];
        let budget = offset_of!(Runtime, budget) as u32;
        let regions = offset_of!(Runtime, regions) as u32;
        let e = &mut self.e;
        e.sub_x(SP, SP, 96);
        for (i, &(x, y)) in saved.iter().enumerate() {
            e.stp_x(x, y, SP, 16 * i as u32);
        }
        e.sub_x(SP, SP, FRAME);
        e.mov_x(RUNTIME, 0);
        e.ldr_x(REGISTERS, 0, offset_of!(Runtime, registers) as u32);
        e.ldr_x(REGIONS[0], 0, regions);
        e.ldr_x(REGIONS[1], 0, regions + 8);
        e.ldr_x(PAGES, 0, offset_of!(Runtime, pages) as u32);
        e.ldr(BUDGET, 0, budget);
        e.br(1);
        let leave = self.here();
        let e = &mut self.e;
        e.str(BUDGET, RUNTIME, budget);
        e.str(T0, RUNTIME, offset_of!(Runtime, pc) as u32);
        e.str(T1, RUNTIME, offset_of!(Runtime, site) as u32);
        e.add_x(SP, SP, FRAME);
        for (i, &(x, y)) in saved.iter().enumerate() {
            e.ldp_x(x, y, SP, 16 * i as u32);
        }
        e.add_x(SP, SP, 96);
        e.ret();
        leave
    }

    fn link(site: u32, to: u32) -> (u32, [u8; 4]) {
        (site, Encoder::branch(site / 4, to / 4).to_le_bytes())
    }

    fn set(&mut self, d: R, n: u32) {
        self.e.imm(w(d), n);
    }

    fn copy(&mut self, d: R, from: R) {
        self.e.mov(w(d), w(from));
    }

    fn read_stack(&mut self, d: R, word: u32) {
        self.e.ldr(w(d), SP, word * 4);
    }

    fn write_stack(&mut self, word: u32, from: R) {
        self.e.str(w(from), SP, word * 4);
    }

    fn read_slot(&mut self, d: R, slot: u8) {
        self.e.ldr(w(d), REGISTERS, u32::from(slot) * 4);
    }

    fn write_slot(&mut self, slot: u8, value: Operand) {
        let value = self.reg(value, T1);
        self.e.str(value, REGISTERS, u32::from(slot) * 4);
    }

    // Neighbours go in pairs.
    fn write_slots(&mut self, writes: &[(u8, Place)]) {
        let mut rest = writes;
        while let [(slot, value), tail @ ..] = rest {
            let first = self.settled(*value, T1);
            let offset = u32::from(*slot) * 4;
            if let [(next, second), after @ ..] = tail
                && *next == slot + 1
            {
                let second = self.settled(*second, T2);
                self.e.stp(first, second, REGISTERS, offset);
                rest = after;
            } else {
                self.e.str(first, REGISTERS, offset);
                rest = tail;
            }
        }
    }

    fn bin(&mut self, bin: Bin, d: R, a: Operand, b: Operand) {
        let (d, n) = (w(d), self.reg(a, T0));
        if let Operand::Imm(imm) = b
            && n != ZERO
            && self.bin_imm(bin, d, n, imm)
        {
            return;
        }
        let m = self.reg(b, T1);
        let e = &mut self.e;
        match bin {
            Bin::Add => e.add(d, n, m),
            Bin::Sub => e.sub(d, n, m),
            Bin::And => e.and(d, n, m),
            Bin::Or => e.orr(d, n, m),
            Bin::Xor => e.eor(d, n, m),
            Bin::Shl => e.lsl(d, n, m),
            Bin::Shr => e.lsr(d, n, m),
            Bin::Sar => e.asr(d, n, m),
            Bin::Mul => e.mul(d, n, m),
            Bin::MulHighSigned => e.mul_high(d, n, m, true),
            Bin::MulHighUnsigned => e.mul_high(d, n, m, false),
            Bin::DivSigned => e.sdiv(d, n, m),
            Bin::DivUnsigned => e.udiv(d, n, m),
        }
    }

    fn test(&mut self, cond: Cond, d: R, a: Operand, b: Operand) {
        self.compare(a, b, T1);
        self.e.cset(w(d), condition(cond));
    }

    fn select(&mut self, cond: Cond, d: R, [a, b]: [Operand; 2], [yes, no]: [Operand; 2]) {
        let yes = self.reg(yes, T2);
        let no = self.reg(no, T3);
        self.compare(a, b, T1);
        self.e.csel(w(d), yes, no, condition(cond));
    }

    fn branch_if(&mut self, cond: Cond, a: Operand, b: Operand) -> Label {
        if let (Cond::Eq | Cond::Ne, Operand::Imm(0)) = (cond, b) {
            let a = self.reg(a, T0);
            return if cond == Cond::Eq {
                self.e.cbz(a)
            } else {
                self.e.cbnz(a)
            };
        }
        self.compare(a, b, T1);
        self.e.b_cond(condition(cond))
    }

    fn extend(&mut self, d: R, from: R, width: Width, signed: bool) {
        let bits = width.bytes() * 8;
        match (width, signed) {
            (Width::Word, _) => self.e.mov(w(d), w(from)),
            (_, true) => self.e.sign_extend(w(d), w(from), bits),
            (_, false) => self.e.field(w(d), w(from), 0, bits),
        }
    }

    fn enter_region(&mut self, region: &Region, address: R, width: Width) -> Label {
        let (address, e) = (w(address), &mut self.e);
        let mask = (region.size - 1) & !(width.bytes() - 1);
        if region.value == 0 {
            if !e.tst_imm(address, region.mask) {
                e.imm(T1, region.mask);
                e.tst(address, T1);
            }
        } else {
            if !e.and_imm(T1, address, region.mask) {
                e.imm(T1, region.mask);
                e.and(T1, address, T1);
            }
            if !e.cmp_imm(T1, region.value) {
                e.imm(T2, region.value);
                e.cmp(T1, T2);
            }
        }
        let miss = e.b_cond(Cc::Ne);
        if !e.and_imm(T1, address, mask) {
            e.imm(T1, mask);
            e.and(T1, address, T1);
        }
        miss
    }

    fn avoid_code(&mut self) -> Label {
        self.e.lsr_imm(T2, T1, CodeMap::PAGE_SHIFT);
        self.e.ldrb_at(T2, PAGES, T2);
        self.e.cbnz(T2)
    }

    fn load(&mut self, d: R, region: usize, width: Width, signed: bool) {
        self.e
            .load_at(w(d), REGIONS[region], T1, width.bytes(), signed);
    }

    fn store(&mut self, value: Operand, region: usize, width: Width) {
        let value = self.reg(value, T3);
        self.e.store_at(value, REGIONS[region], T1, width.bytes());
    }

    fn call(&mut self, function: Function) {
        let budget = offset_of!(Runtime, budget) as u32;
        let e = &mut self.e;
        e.str(BUDGET, RUNTIME, budget);
        e.mov_x(0, RUNTIME);
        e.ldr_x(FAR, RUNTIME, Runtime::offset(function));
        e.blr(FAR);
        e.ldr(BUDGET, RUNTIME, budget);
    }

    fn bind(&mut self, label: Label) {
        self.e.bind(label);
    }

    fn jump(&mut self, to: u32) {
        let from = self.origin + self.e.len();
        self.e.b_by((to / 4).wrapping_sub(from));
    }

    fn spend(&mut self, cycles: u32) -> Label {
        if cycles < 4096 {
            self.e.subs_imm(BUDGET, BUDGET, cycles);
        } else {
            self.e.imm(T2, cycles);
            self.e.subs(BUDGET, BUDGET, T2);
        }
        self.e.b_cond(Cc::Le)
    }

    fn jump_to_target(&mut self) -> Label {
        let e = &mut self.e;
        e.field(T1, T0, 2, TARGETS.ilog2());
        e.ldr_x(2, RUNTIME, offset_of!(Runtime, targets) as u32);
        e.add_x_shifted(2, 2, 1, size_of::<Target>().ilog2());
        e.ldr(T3, 2, offset_of!(Target, pc) as u32);
        e.ldr_x(FAR, 2, offset_of!(Target, code) as u32);
        e.cmp(T3, T0);
        let missing = e.b_cond(Cc::Ne);
        e.br(FAR);
        missing
    }
}

/// Make the instruction side see what the data side wrote.
#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "cache maintenance")]
pub(crate) unsafe fn synchronize(start: *mut u8, len: usize) {
    unsafe extern "C" {
        fn sys_icache_invalidate(start: *mut std::ffi::c_void, len: usize);
    }
    // SAFETY: the caller passes mapped memory.
    unsafe { sys_icache_invalidate(start.cast(), len) };
}

/// Make the instruction side see what the data side wrote.
#[cfg(not(target_os = "macos"))]
#[allow(unsafe_code, reason = "cache maintenance")]
pub(crate) unsafe fn synchronize(start: *mut u8, len: usize) {
    use std::arch::asm;
    let (start, end) = (start as usize, start as usize + len);
    let types: usize;
    // SAFETY: reads the cache line sizes, which user code may always do.
    unsafe { asm!("mrs {}, ctr_el0", out(reg) types, options(nomem, nostack)) };
    let data = 4 << (types >> 16 & 15);
    let instruction = 4 << (types & 15);
    // SAFETY: cache maintenance of memory that the caller owns.
    unsafe {
        for line in (start & !(data - 1)..end).step_by(data) {
            asm!("dc cvau, {}", in(reg) line, options(nostack));
        }
        asm!("dsb ish", options(nostack));
        for line in (start & !(instruction - 1)..end).step_by(instruction) {
            asm!("ic ivau, {}", in(reg) line, options(nostack));
        }
        asm!("dsb ish", "isb", options(nostack));
    }
}
