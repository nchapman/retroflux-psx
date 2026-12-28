// SPDX-License-Identifier: GPL-2.0-or-later
// Beetle PSX mednafen/psx/{cpu.c,cpu_run.h} at 0e58788ab10521f18a96c5b0a956589044a7c6c1.
// Copyright (C) 2011-2016 Mednafen Team. See NOTICE-Beetle.
//! Integer results from latched operands. Issue, traps and writeback stay in the CPU.
use retroflux_cpu::Word;
use retroflux_recompiler::Int;

pub(super) fn add<W: Word>(a: W, b: W) -> (W, W::Flag) {
    a.overflowing_signed_add(b)
}

pub(super) fn sub<W: Word>(a: W, b: W) -> (W, W::Flag) {
    a.overflowing_signed_sub(b)
}

pub(super) fn addu<W: Word>(a: W, b: W) -> W {
    a.wrapping_add(b)
}

pub(super) fn subu<W: Word>(a: W, b: W) -> W {
    a.wrapping_sub(b)
}

// Wrapping shifts use only the low five bits of a variable count.
#[inline(always)]
pub(super) fn sll<I: Int>(value: I, shift: I) -> I {
    value.shl(shift)
}

#[inline(always)]
pub(super) fn srl<I: Int>(value: I, shift: I) -> I {
    value.shr(shift)
}

#[inline(always)]
pub(super) fn sra<I: Int>(value: I, shift: I) -> I {
    value.sar(shift)
}

#[inline(always)]
pub(super) fn slt<I: Int>(a: I, b: I) -> I {
    I::from_flag(a.less_signed(b))
}

#[inline(always)]
pub(super) fn sltu<I: Int>(a: I, b: I) -> I {
    I::from_flag(a.less_unsigned(b))
}

/// LO and HI.
#[inline(always)]
pub(super) fn multiply<I: Int>(a: I, b: I, unsigned: bool) -> (I, I) {
    a.multiply(b, !unsigned)
}

/// LO and HI. Neither a zero divisor nor MIN / -1 traps.
#[inline(always)]
pub(super) fn divide<I: Int>(a: I, b: I, unsigned: bool) -> (I, I) {
    let (quotient, remainder) = a.divide(b, !unsigned);
    let all = I::constant(u32::MAX);
    let nothing = if unsigned {
        all
    } else {
        I::select(a.high_bit(), I::constant(1), all)
    };
    (I::select(b.is_zero(), nothing, quotient), remainder)
}

/// How long HI and LO take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::cpu) enum Duration {
    // A zero divisor does not shorten the wait.
    Divide,
    Signed,
    Unsigned,
}

impl Duration {
    pub(super) fn multiply(unsigned: bool) -> Self {
        if unsigned {
            Self::Unsigned
        } else {
            Self::Signed
        }
    }

    // Only rs sets the latency. MULT counts redundant sign bits, not abs(rs).
    #[inline(always)]
    pub(in crate::cpu) fn cycles(self, source: u32) -> u64 {
        let bits = match self {
            Self::Divide => return 37,
            Self::Signed if (source as i32) < 0 => !source,
            Self::Signed | Self::Unsigned => source,
        };
        match bits.leading_zeros() {
            0..=11 => 14,
            12..=20 => 10,
            _ => 7,
        }
    }
}
