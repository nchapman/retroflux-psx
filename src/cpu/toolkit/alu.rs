// SPDX-License-Identifier: GPL-2.0-or-later
// Beetle PSX mednafen/psx/{cpu.c,cpu_run.h} at 0e58788ab10521f18a96c5b0a956589044a7c6c1.
// Copyright (C) 2011-2016 Mednafen Team. See NOTICE-Beetle.
//! Integer results from latched operands. Issue, traps and writeback stay in the CPU.
use retroflux_cpu::Word;

pub(super) fn add<W: Word>(a: W, b: W) -> (W, W::Flag) {
    a.overflowing_signed_add(b)
}

pub(super) fn sub<W: Word<Bits = u32> + Clone>(a: W, b: W) -> (W, W::Flag) {
    let diff = a.sub_flags(b, false.into(), 0);
    (diff.value, diff.overflow)
}

pub(super) fn addu<W: Word>(a: W, b: W) -> W {
    a.wrapping_add(b)
}

pub(super) fn subu<W: Word>(a: W, b: W) -> W {
    a.wrapping_sub(b)
}

// Wrapping shifts use only the low five bits of a variable count.
pub(super) fn sll<W: Word>(value: W, shift: u32) -> W {
    value.wrapping_shl(shift)
}

pub(super) fn srl(value: u32, shift: u32) -> u32 {
    value.wrapping_shr(shift)
}

pub(super) fn sra(value: u32, shift: u32) -> u32 {
    (value as i32).wrapping_shr(shift) as u32
}

pub(super) fn slt(a: u32, b: u32) -> u32 {
    u32::from((a as i32) < b as i32)
}

pub(super) fn sltu(a: u32, b: u32) -> u32 {
    u32::from(a < b)
}

pub(super) struct HiLo {
    pub hi: u32,
    pub lo: u32,
    pub latency: u64,
}

pub(super) fn multiply(a: u32, b: u32, unsigned: bool) -> HiLo {
    // Only rs sets the latency. MULT counts redundant sign bits, not abs(rs).
    let (product, timing_bits) = if unsigned {
        (u64::from(a) * u64::from(b), a)
    } else {
        let product = i64::from(a as i32) * i64::from(b as i32);
        (product as u64, if (a as i32) < 0 { !a } else { a })
    };
    HiLo {
        hi: (product >> 32) as u32,
        lo: product as u32,
        latency: match timing_bits.leading_zeros() {
            0..=11 => 14,
            12..=20 => 10,
            _ => 7,
        },
    }
}

pub(super) fn divide(a: u32, b: u32, unsigned: bool) -> HiLo {
    // Neither a zero divisor nor MIN / -1 traps or shortens the wait.
    let (lo, hi) = if b == 0 {
        let quotient = if unsigned || (a as i32) >= 0 {
            u32::MAX
        } else {
            1
        };
        (quotient, a)
    } else if unsigned {
        (a / b, a % b)
    } else {
        let (a, b) = (a as i32, b as i32);
        (a.wrapping_div(b) as u32, a.wrapping_rem(b) as u32)
    };
    HiLo {
        hi,
        lo,
        latency: 37,
    }
}
