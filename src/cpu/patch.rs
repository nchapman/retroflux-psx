// SPDX-License-Identifier: GPL-2.0-or-later
//! Code of a game's patch. As in Beetle PSX 0e58788 (cpu.c, CPU_FREE_FETCH),
//! it takes none of the console's time: the clock stands still, no interrupt
//! is taken, and the pipeline goes on as if it had not run.

use super::memory::physical;
use super::{Bus, Cpu, Load};
use crate::bus::{PATCH_BASE, PATCH_BYTES};
use std::ops::Range;

/// A patch that runs for longer than this waits for something, which cannot
/// happen while the clock stands still. So it then pays for its time.
const LIMIT: u64 = 1 << 24;

/// What the CPU and the machine share while a patch runs. Between instructions
/// of the game it is empty, so states leave it out.
#[derive(Default)]
pub struct PatchRun {
    /// When the patch began. Every access is made at this cycle.
    pub(crate) clock: Option<u64>,
    /// How many free sections are open, one in the other. In them, code of the
    /// game is part of the patch.
    pub(crate) sections: u32,
    /// Where in RAM the patch had the machine put something.
    pub(crate) written: Vec<Range<u32>>,
}

/// Cycles that generated code may take for each instruction of [`LIMIT`].
const CYCLES: u64 = 8;

pub(super) fn is_patch(pc: u32) -> bool {
    physical(pc).wrapping_sub(PATCH_BASE) < PATCH_BYTES as u32
}

impl Cpu {
    /// Whether a patch, not the game, runs next.
    #[inline(always)]
    pub(super) fn is_in_patch(&self, bus: &mut impl Bus) -> bool {
        is_patch(self.pc) && bus.patch_run().is_some()
    }

    /// Run a patch until it goes back to the game.
    #[inline(never)]
    pub(super) fn run_patch(&mut self, bus: &mut impl Bus) {
        self.run_patch_with(bus, |_, _, _| false);
    }

    /// The same, but have `generated` run what it can of the patch until a
    /// deadline. If it returns false, it did nothing, and the next instruction is
    /// interpreted.
    pub(super) fn run_patch_with<B: Bus>(
        &mut self,
        bus: &mut B,
        mut generated: impl FnMut(&mut Self, &mut B, u64) -> bool,
    ) {
        let Some(run) = bus.patch_run() else { return };
        let now = self.cycles;
        *run = PatchRun {
            clock: Some(now),
            ..PatchRun::default()
        };
        let (load, overlap, active) = (self.load, self.overlap, self.active);
        let (gte_done, muldiv_done) = (self.gte_done, self.muldiv_done);
        let mut left = LIMIT;
        let in_section = |bus: &mut _| Bus::patch_run(bus).is_some_and(|run| run.sections != 0);
        while (is_patch(self.pc) || in_section(bus)) && self.pc & 3 == 0 && left != 0 {
            if generated(self, bus, now + left * CYCLES) {
                let took = self.cycles - now;
                left = left.saturating_sub(took.div_ceil(CYCLES).max(1));
                self.cycles = now;
                // Or the next one would wait for all the time that this one took.
                self.gte_done = self.gte_done.min(now);
                self.muldiv_done = self.muldiv_done.min(now);
                continue;
            }
            let word = bus.read(physical(self.pc), 4);
            let result = self.execute(bus, word);
            self.retire(word, result);
            self.cycles = now;
            left -= 1;
        }
        // It can be code, of which the cache may have what was there before.
        let run = bus.patch_run().map(std::mem::take).unwrap_or_default();
        for address in run.written.into_iter().flat_map(|at| at.step_by(4)) {
            let word = bus.read(address, 4);
            self.refresh_cached(address, word);
        }
        if left == 0 {
            self.cycles += LIMIT;
        }
        // The patch's last load is done. The game's own, if the patch cut in
        // before it was, still takes the time that it would have.
        if let Some(last) = self.load {
            self.registers.gpr[last.reg] = last.value;
            self.registers.gpr[0] = 0;
        }
        self.load = load.map(|load| Load {
            value: self.registers.gpr[load.reg],
            ..load
        });
        (self.overlap, self.active) = (overlap, active);
        (self.gte_done, self.muldiv_done) = (gte_done, muldiv_done);
    }
}
