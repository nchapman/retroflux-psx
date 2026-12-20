// SPDX-License-Identifier: GPL-2.0-or-later
// Beetle PSX mednafen/psx/cpu_run.h at 0e58788ab10521f18a96c5b0a956589044a7c6c1.
// Copyright (C) 2011-2016 Mednafen Team. See NOTICE-Beetle.
use super::{Cpu, Exception, Flow, Outcome};
use retroflux_cpu::Word;

// A read is a dependency. Finish evaluating the expression before retiring
// the previous load, even when the destination aliases one of the sources.
#[inline(always)]
#[retroflux_cpu::decoder(32)]
fn integer<A: Alu>(alu: &mut A, word: u32) -> Option<A::Output> {
    match word {
        Add("000000 rs:r5 rt:r5 rd:r5 ..... 100000") => {
            let (sum, overflow) = alu.reg(rs).overflowing_signed_add(alu.reg(rt));
            alu.finish(rd, sum, Some(overflow))
        }
        Addu("000000 rs:r5 rt:r5 rd:r5 ..... 100001") => {
            alu.write(rd, |r| r.reg(rs).wrapping_add(r.reg(rt)))
        }
        Subu("000000 rs:r5 rt:r5 rd:r5 ..... 100011") => {
            alu.write(rd, |r| r.reg(rs).wrapping_sub(r.reg(rt)))
        }
        Addiu("001001 rs:r5 rt:r5 imm:s16") => {
            alu.write(rt, |r| r.reg(rs).wrapping_add(Word::constant(imm)))
        }
        Sll("000000 ..... rt:r5 rd:r5 shift:u5 000000") => {
            alu.write(rd, |r| r.reg(rt).wrapping_shl(shift))
        }
        _ => None,
    }
}

// Only register access and retirement are guest-specific. Arithmetic and
// predicates are shared with other word widths, including symbolic inputs.
trait Alu {
    type Value: Word<Bits = u32>;
    type Output;

    fn reg(&mut self, index: usize) -> Self::Value;
    fn finish(
        &mut self,
        dst: usize,
        value: Self::Value,
        overflow: Option<<Self::Value as Word>::Flag>,
    ) -> Option<Self::Output>;

    fn write(
        &mut self,
        dst: usize,
        compute: impl FnOnce(&mut Self) -> Self::Value,
    ) -> Option<Self::Output> {
        let value = compute(self);
        self.finish(dst, value, None)
    }
}

impl Cpu {
    #[inline(always)]
    pub(super) fn toolkit(&mut self, word: u32) -> Option<Outcome> {
        integer(self, word)
    }

    fn end_overlap(&mut self, reg: usize) {
        if reg != 0 {
            self.overlap[reg] = 0;
        }
    }
}

impl Alu for Cpu {
    type Value = u32;
    type Output = Outcome;

    fn reg(&mut self, index: usize) -> u32 {
        self.end_overlap(index);
        self.gpr[index]
    }

    fn finish(&mut self, dst: usize, value: u32, overflow: Option<bool>) -> Option<Outcome> {
        self.end_overlap(dst);
        // Even a trapping ADD commits the previous load, but not its own result.
        self.commit_load(None);
        if overflow == Some(true) {
            return Some(Err(Exception::Overflow));
        }
        self.gpr[dst] = value;
        Some(Ok(Flow::Next))
    }
}

#[cfg(test)]
mod tests;
