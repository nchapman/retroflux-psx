// SPDX-License-Identifier: GPL-2.0-or-later
//! Test-only predecode of wrapping additions. Cache facts about the fetched
//! word, never live register values. Other operations fall back before issue.
use super::super::{Alu, Cpu, Outcome, Word, integer};
use super::{Load, Probe, assert_same};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Input {
    Reg(usize),
    Imm(u32),
}

impl Input {
    fn read(self, regs: &[u32; 32]) -> u32 {
        match self {
            Self::Reg(i) => regs[i],
            Self::Imm(value) => value,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Sum(Input, Input);

impl Word for Input {
    type Result = Option<Sum>;

    fn add(self, rhs: Self) -> Self::Result {
        Some(Sum(self, rhs))
    }

    fn signed_add(self, _: Self) -> Self::Result {
        None
    }

    fn shift_left(self, _: u32) -> Self::Result {
        None
    }
}

struct Recorder;

impl Alu for Recorder {
    type Word = Input;
    type Output = (usize, Sum);

    fn reg(&mut self, index: usize) -> Input {
        Input::Reg(index)
    }

    fn constant(&self, value: u32) -> Input {
        Input::Imm(value)
    }

    fn write(
        &mut self,
        dst: usize,
        compute: impl FnOnce(&mut Self) -> Option<Sum>,
    ) -> Option<Self::Output> {
        Some((dst, compute(self)?))
    }
}

#[derive(Clone, Copy)]
struct Prepared {
    word: u32,
    dst: usize,
    sum: Sum,
}

impl Prepared {
    fn new(word: u32) -> Option<Self> {
        let (dst, sum) = integer(&mut Recorder, word)?;
        Some(Self { word, dst, sum })
    }

    fn issue(
        self,
        cpu: &mut Cpu,
        fetched: u32,
        eval: impl FnOnce(&[u32; 32]) -> u32,
    ) -> Option<Outcome> {
        if fetched != self.word {
            return None;
        }
        cpu.write(self.dst, |cpu| {
            for input in [self.sum.0, self.sum.1] {
                if let Input::Reg(i) = input {
                    cpu.end_overlap(i);
                }
            }
            Ok(eval(&cpu.gpr))
        })
    }

    fn cached(self, cpu: &mut Cpu, fetched: u32) -> Option<Outcome> {
        self.issue(cpu, fetched, |regs| {
            self.sum.0.read(regs).wrapping_add(self.sum.1.read(regs))
        })
    }
}

// Reuse each plan with different live operands, load destinations and words.
// A stale entry must not even clear overlap before returning to stock.
const CASES: [u32; 8] = [
    0x0022_0821,
    0x0022_0021,
    0x0021_1021,
    0x0020_1021,
    0x0002_0821,
    0x2421_8000,
    0x2422_7fff,
    0x2402_ffff,
];

fn verify(plan: Prepared, mut run: impl FnMut(&mut Cpu, u32) -> Option<Outcome>) {
    for value in [0, 1, u32::MAX, 0x8000_0000] {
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
                let mut candidate = stock.clone();
                let mut reference = Probe::new(word);
                let mut actual = reference.clone();
                stock.step_with(&mut reference, |_, _| None);
                let mut hit = false;
                candidate.step_with(&mut actual, |cpu, fetched| {
                    let result = run(cpu, fetched);
                    hit = result.is_some();
                    result
                });
                assert_eq!(hit, word == plan.word, "prepared {word:08x}");
                assert_eq!(reference.events, actual.events, "bus {word:08x}");
                assert_same(word, &stock, &candidate);
            }
        }
    }
}

#[test]
fn prepared_additions_rebind_live_values_and_reject_stale_words() {
    for word in CASES {
        let plan = Prepared::new(word).unwrap();
        verify(plan, |cpu, fetched| plan.cached(cpu, fetched));
    }
    for word in [0x0022_1820, 0, 0x8c22_0000] {
        assert!(Prepared::new(word).is_none());
    }
}
