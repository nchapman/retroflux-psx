// SPDX-License-Identifier: GPL-2.0-or-later
//! Code of a game's patch. As in Beetle PSX 0e58788 (cpu.c, CPU_FREE_FETCH),
//! it takes none of the console's time: the clock stands still, no interrupt
//! is taken, and the pipeline goes on as if it had not run.

use super::memory::physical;
use super::{Bus, Cpu, Load};
use crate::bus::{PATCH_BASE, PATCH_BYTES};

/// A patch that runs for longer than this waits for something, which cannot
/// happen while the clock stands still. So it then pays for its time.
const LIMIT: u64 = 1 << 24;

fn is_patch(pc: u32) -> bool {
    physical(pc).wrapping_sub(PATCH_BASE) < PATCH_BYTES as u32
}

impl Cpu {
    /// Whether a patch, not the game, runs next.
    #[inline(always)]
    pub(super) fn is_in_patch(&self, bus: &impl Bus) -> bool {
        is_patch(self.pc) && bus.has_patches()
    }

    /// Run a patch until it goes back to the game.
    #[inline(never)]
    pub(super) fn run_patch(&mut self, bus: &mut impl Bus) {
        let now = self.cycles;
        let (load, overlap, active) = (self.load, self.overlap, self.active);
        let (gte_done, muldiv_done) = (self.gte_done, self.muldiv_done);
        bus.hold_clock(Some(now));
        let mut left = LIMIT;
        while (is_patch(self.pc) || bus.in_free_section()) && self.pc & 3 == 0 && left != 0 {
            let word = bus.read(physical(self.pc), 4);
            let result = self.execute(bus, word);
            self.retire(word, result);
            self.cycles = now;
            left -= 1;
        }
        // It can be code, of which the cache may have what was there before.
        while let Some(written) = bus.take_written() {
            for address in written.step_by(4) {
                let word = bus.read(address, 4);
                self.refresh_cached(address, word);
            }
        }
        bus.hold_clock(None);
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
