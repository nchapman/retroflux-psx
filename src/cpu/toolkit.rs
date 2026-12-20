// SPDX-License-Identifier: GPL-2.0-or-later
// Beetle PSX mednafen/psx/cpu_run.h at 0e58788ab10521f18a96c5b0a956589044a7c6c1.
// Copyright (C) 2011-2016 Mednafen Team. See NOTICE-Beetle.
use super::{Bus, Cpu, Exception, Flow, Instruction, Outcome};
use retroflux_cpu::Word;

// A read is a dependency. Finish evaluating the expression before retiring
// the previous load, even when the destination aliases one of the sources.
#[inline(always)]
#[retroflux_cpu::decoder(32, plan = Plan)]
fn integer<A: Alu>(alu: &mut A, plan: Plan) -> Option<A::Output> {
    match plan {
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
        // The guest latches these operands and their dependencies together.
        Beq("000100 ..... ..... ................") => {
            alu.issue_cpu(plan.word(), |cpu, i| Ok(cpu.branch(i, i.a == i.b)))
        }
        Bne("000101 ..... ..... ................") => {
            alu.issue_cpu(plan.word(), |cpu, i| Ok(cpu.branch(i, i.a != i.b)))
        }
        Lw("100011 ..... ..... ................") => alu.load(plan.word()),
        Sw("101011 ..... ..... ................") => alu.store(plan.word()),
        _ => None,
    }
}

// Only GPR arithmetic and its predicates can be recorded. Branches and memory
// operations need the live machine, so a recorder declines them before issue.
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

    // For CPU-only effects with ordinary load retirement. Read sources
    // from the snapshot, not the GPRs: the previous load has committed
    // by the time run starts. Loads decide cancellation themselves.
    fn issue_cpu(
        &mut self,
        _word: u32,
        _run: impl FnOnce(&mut Cpu, Instruction) -> Outcome,
    ) -> Option<Self::Output> {
        None
    }

    fn load(&mut self, _word: u32) -> Option<Self::Output> {
        None
    }

    fn store(&mut self, _word: u32) -> Option<Self::Output> {
        None
    }
}

pub(super) struct Direct<'a, B> {
    pub(super) cpu: &'a mut Cpu,
    pub(super) bus: &'a mut B,
}

impl<B: Bus> Direct<'_, B> {
    #[inline(always)]
    pub(super) fn toolkit(&mut self, word: u32) -> Option<Outcome> {
        integer(self, Plan::decode(word))
    }
}

impl<B: Bus> Alu for Direct<'_, B> {
    type Value = u32;
    type Output = Outcome;

    fn reg(&mut self, index: usize) -> u32 {
        self.cpu.end_overlap(index);
        self.cpu.gpr[index]
    }

    fn finish(&mut self, dst: usize, value: u32, overflow: Option<bool>) -> Option<Outcome> {
        self.cpu.end_overlap(dst);
        // Even a trapping ADD commits the previous load, but not its own result.
        self.cpu.commit_load(None);
        if overflow == Some(true) {
            return Some(Err(Exception::Overflow));
        }
        self.cpu.gpr[dst] = value;
        Some(Ok(Flow::Next))
    }

    fn issue_cpu(
        &mut self,
        word: u32,
        run: impl FnOnce(&mut Cpu, Instruction) -> Outcome,
    ) -> Option<Outcome> {
        let i = self.cpu.latch(word);
        self.cpu.commit_load(None);
        Some(run(self.cpu, i))
    }

    fn load(&mut self, word: u32) -> Option<Outcome> {
        let i = self.cpu.latch(word);
        // load_memory alone decides whether to cancel the previous load.
        Some(self.cpu.load_memory(self.bus, i))
    }

    fn store(&mut self, word: u32) -> Option<Outcome> {
        let i = self.cpu.latch(word);
        self.cpu.commit_load(None);
        Some(self.cpu.store_memory(self.bus, i).map(|()| Flow::Next))
    }
}

#[cfg(test)]
mod tests;
