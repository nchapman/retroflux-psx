// SPDX-License-Identifier: GPL-2.0-or-later
// Beetle PSX mednafen/psx/cpu_run.h at 0e58788ab10521f18a96c5b0a956589044a7c6c1.
// Copyright (C) 2011-2016 Mednafen Team. See NOTICE-Beetle.
use super::{Cpu, Exception, Flow, Outcome};

// A read is a dependency. Keep all reads inside the expression so writeback
// can't change the values seen by this instruction, even for aliased operands.
#[inline(always)]
#[retroflux_cpu::decoder(32)]
fn integer<A: Alu>(alu: &mut A, word: u32) -> Option<A::Output> {
    match word {
        Add("000000 rs:r5 rt:r5 rd:r5 ..... 100000") => {
            alu.write(rd, |r| r.reg(rs).signed_add(r.reg(rt)))
        }
        Addu("000000 rs:r5 rt:r5 rd:r5 ..... 100001") => {
            alu.write(rd, |r| r.reg(rs).add(r.reg(rt)))
        }
        Addiu("001001 rs:r5 rt:r5 imm:s16") => alu.write(rt, |r| r.reg(rs).add(r.constant(imm))),
        Sll("000000 ..... rt:r5 rd:r5 shift:u5 000000") => {
            alu.write(rd, |r| r.reg(rt).shift_left(shift))
        }
        _ => None,
    }
}

trait Alu {
    type Word: Word;
    type Output;

    fn reg(&mut self, index: usize) -> Self::Word;
    fn constant(&self, value: u32) -> Self::Word;
    fn write(
        &mut self,
        dst: usize,
        compute: impl FnOnce(&mut Self) -> <Self::Word as Word>::Result,
    ) -> Option<Self::Output>;
}

// Direct execution computes a value or overflow; recording builds an expression.
trait Word: Sized {
    type Result;
    fn add(self, rhs: Self) -> Self::Result;
    fn signed_add(self, rhs: Self) -> Self::Result;
    fn shift_left(self, amount: u32) -> Self::Result;
}

impl Word for u32 {
    type Result = Result<u32, Exception>;

    fn add(self, rhs: Self) -> Self::Result {
        Ok(self.wrapping_add(rhs))
    }

    fn signed_add(self, rhs: Self) -> Self::Result {
        (self as i32)
            .checked_add(rhs as i32)
            .map(|v| v as u32)
            .ok_or(Exception::Overflow)
    }

    fn shift_left(self, amount: u32) -> Self::Result {
        Ok(self << amount)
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
    type Word = u32;
    type Output = Outcome;

    fn reg(&mut self, index: usize) -> u32 {
        self.end_overlap(index);
        self.gpr[index]
    }

    fn constant(&self, value: u32) -> u32 {
        value
    }

    fn write(
        &mut self,
        dst: usize,
        compute: impl FnOnce(&mut Self) -> Result<u32, Exception>,
    ) -> Option<Outcome> {
        let result = compute(self);
        self.end_overlap(dst);
        // Even a trapping ADD commits the previous load, but not its own result.
        self.commit_load(None);
        Some(result.map(|value| {
            self.gpr[dst] = value;
            Flow::Next
        }))
    }
}

#[cfg(test)]
mod tests;
