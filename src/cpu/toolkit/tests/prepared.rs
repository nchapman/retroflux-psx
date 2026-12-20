// SPDX-License-Identifier: GPL-2.0-or-later
//! Test-only predecode. Record input identities before optimization so an
//! algebraic simplification cannot erase a dependency or cache a live value.
use super::super::Alu;
use super::{Cpu, Direct, Load, Outcome, Plan, Probe, compare_with, integer};
use retroflux_cpu::record::{Expr, Flag};

struct Recorder {
    word: u32,
    reads: Vec<usize>,
}

impl Alu for Recorder {
    type Value = Expr<u32, usize>;
    type Output = Prepared;

    fn reg(&mut self, index: usize) -> Self::Value {
        self.reads.push(index);
        Expr::Input(index)
    }

    fn finish(
        &mut self,
        dst: usize,
        value: Self::Value,
        overflow: Option<Flag<u32, usize>>,
    ) -> Option<Prepared> {
        Some(Prepared {
            word: self.word,
            reads: std::mem::take(&mut self.reads),
            dst,
            value,
            overflow,
        })
    }
}

struct Prepared {
    word: u32,
    reads: Vec<usize>,
    dst: usize,
    value: Expr<u32, usize>,
    overflow: Option<Flag<u32, usize>>,
}

impl Prepared {
    fn new(word: u32) -> Option<Self> {
        integer(
            &mut Recorder {
                word,
                reads: Vec::new(),
            },
            Plan::decode(word),
        )
    }

    fn issue(
        &self,
        direct: &mut Direct<'_, Probe>,
        fetched: u32,
        eval: impl FnOnce(&[u32; 32]) -> u32,
    ) -> Option<Outcome> {
        if fetched != self.word {
            return None;
        }
        for &reg in &self.reads {
            direct.cpu.end_overlap(reg);
        }
        let value = eval(&direct.cpu.gpr);
        let overflow = self
            .overflow
            .as_ref()
            .map(|flag| flag.eval(|i| direct.cpu.gpr[i]));
        direct.finish(self.dst, value, overflow)
    }

    fn cached(&self, direct: &mut Direct<'_, Probe>, fetched: u32) -> Option<Outcome> {
        self.issue(direct, fetched, |regs| self.value.eval(|i| regs[i]))
    }
}

// Reuse each plan with different live operands, load destinations and words.
// A stale entry must not even clear overlap before returning to stock.
const CASES: [u32; 11] = [
    0x0022_0821,
    0x0022_0021,
    0x0021_1021,
    0x0020_1021,
    0x0002_0821,
    0x2421_8000,
    0x2422_7fff,
    0x2402_ffff,
    0x0022_0823, // SUBU r1, r1, r2
    0x0002_0823, // SUBU r1, zero, r2 (noncommutative)
    0x0020_1023, // SUBU r2, r1, zero
];

fn verify(plan: &Prepared, mut run: impl FnMut(&mut Direct<'_, Probe>, u32) -> Option<Outcome>) {
    for value in [0, 1, u32::MAX, 0x8000_0000, 0x7fff_ffff] {
        for pending in [None, Some(1), Some(2)] {
            for word in [plan.word, plan.word ^ (1 << 21), 0x8c22_0000] {
                let mut stock = Cpu::default();
                stock.gpr[1] = value;
                stock.gpr[2] = 3;
                stock.overlap.fill(2);
                stock.load = pending.map(|reg| Load {
                    reg,
                    value: 42,
                    latency: 5,
                });
                compare_with(stock, word, word == plan.word, &mut run);
            }
        }
    }
}

#[test]
fn prepared_rows_rebind_live_values_and_reject_stale_words() {
    for word in CASES.into_iter().chain([0x0022_0820, 0x0002_17c0, 0]) {
        let plan = Prepared::new(word).unwrap();
        verify(&plan, |direct, fetched| plan.cached(direct, fetched));
        let compact = Plan::decode(word);
        verify(&plan, |direct, fetched| compact.guarded(direct, fetched));
    }
    for word in [
        0x0022_1822,
        0x1022_0000,
        0x1422_0000,
        0x8c22_0000,
        0xac22_0000,
    ] {
        assert!(Prepared::new(word).is_none());
    }
}
