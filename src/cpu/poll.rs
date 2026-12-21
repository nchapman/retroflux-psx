//! Cached polling loops. As in Beetle PSX 0e58788's CPU_PollStep, require a
//! repeatable turn before advancing time. No disc-specific lists or patches.
//! This is an effect check, not a second interpreter: even a rejected probe
//! makes progress exclusively through the ordinary instruction path.

use super::memory::physical;
use super::{Bus, CAUSE, Cpu, Load, SR};

// Only the integer pipeline can change in the accepted instruction subset.
struct Head {
    pc: u32,
    cycles: u64,
    gpr: [u32; 32],
    overlap: [u8; 32],
    active: usize,
    pending: Load,
    #[cfg(feature = "profile")]
    instructions: u64,
}

impl Head {
    // Count the actual path, including delay slots and the optional counter
    // prefix. Only a repeated turn contributes to the folded instruction total.
    fn step(&mut self, cpu: &mut Cpu, bus: &mut impl Bus) {
        #[cfg(feature = "profile")]
        {
            self.instructions += 1;
        }
        cpu.step(bus);
    }
}

enum Probe {
    Folded,
    RetryAtCounter,
}

// A single RAM word may be incremented/decremented once per turn. Its value
// may flow to one register and equality branches, never to other outputs or
// addresses. Stop *before* the first turn that could change a branch.
struct Counter {
    address: u32,
    reg: usize,
    delta: u32,
    value: u32,
    live: bool,
    limit: u32,
}

impl Counter {
    fn observe_load(&mut self, address: u32, reg: usize) -> Option<()> {
        let alias = address == self.address;
        if alias && reg != self.reg {
            return None;
        }
        if reg == self.reg {
            self.live = alias;
        }
        Some(())
    }

    fn observe_branch(&mut self, other: u32) {
        let distance = other.wrapping_sub(self.value).wrapping_mul(self.delta);
        self.limit = self.limit.min(distance.saturating_sub(1));
    }
}

impl Cpu {
    // For the system scheduler only: plain RAM, no other bus master or
    // interrupt transition before deadline. Never fold a public single step.
    #[inline]
    pub(crate) fn fold_poll(&mut self, bus: &mut impl Bus, deadline: u64) {
        if self.load.is_none()
            || deadline.saturating_sub(self.cycles) < 64
            || self.cached_word(self.pc) != Some(0)
        {
            return;
        }
        if let Some(Probe::RetryAtCounter) = self.probe_turn(bus, deadline) {
            // We found a counter partway around a read-only probe. Try
            // once at its load, where we can follow it for a whole turn.
            if deadline.saturating_sub(self.cycles) >= 64 {
                let _ = self.probe_turn(bus, deadline);
            }
        }
    }

    // Return the containing physical word for alias checks. Only full
    // words participate in the induction proof; narrow reads can truncate
    // or sign-extend a counter and change the first equality turn.
    fn ram_word(&self, word: u32, read_only: bool) -> Option<u32> {
        let base = self.gpr[(word >> 21 & 31) as usize];
        let addr = physical(base.wrapping_add(word as i16 as u32));
        let align = match word >> 26 {
            32 | 36 if read_only => 0,
            33 | 37 if read_only => 1,
            35 => 3,
            _ => return None,
        };
        (addr < 0x80_0000 && addr & align == 0).then_some(addr & 0x1f_fffc)
    }

    // LW r,off(base); NOP; ADDIU r,r,+/-1; SW r,off(base).
    // Do not coalesce stores when a diagnostic watch can observe them.
    fn counter_delta(&self, word: u32) -> Option<u32> {
        if cfg!(feature = "diagnostics") || word >> 26 != 35 {
            return None;
        }
        let r = word >> 16 & 31;
        let change = self.cached_word(self.pc.wrapping_add(4))?;
        let delta = change as i16 as u32;
        (r != 0
            && (word >> 21 & 31) != r
            && change >> 26 == 9
            && change >> 21 & 31 == r
            && change >> 16 & 31 == r
            && (delta == 1 || delta == u32::MAX)
            && self.cached_word(self.pc.wrapping_add(8))? == (word ^ (8 << 26)))
            .then_some(delta)
    }

    fn finish_turn(
        &mut self,
        bus: &mut impl Bus,
        deadline: u64,
        start: Head,
        counter: Option<Counter>,
    ) -> Option<Probe> {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::CpuPollTurns, 1);
        let next = self.load?;
        if self.pc != start.pc
            || self.gpr != start.gpr
            || self.active != start.active
            || self.overlap != start.overlap
            || next.reg != start.pending.reg
            || next.latency != start.pending.latency
            || next.value != counter.as_ref().map_or(start.pending.value, |c| c.value)
        {
            return None;
        }
        // The final RAM load costs at least five cycles. Leave the event-
        // crossing turn to step: subsequent cache hits may take zero cycles.
        let period = self.cycles - start.cycles;
        let mut turns = (deadline - 1).saturating_sub(self.cycles) / period;
        if let Some(c) = counter {
            turns = turns.min(u64::from(c.limit));
            if turns > 0 {
                let result = c.value.wrapping_add(c.delta.wrapping_mul(turns as u32));
                bus.write(c.address, 4, result);
                self.load.as_mut()?.value = result;
            }
        }
        #[cfg(feature = "profile")]
        {
            crate::profile::add(crate::profile::Counter::CpuFoldedTurns, turns);
            crate::profile::add(
                crate::profile::Counter::CpuFoldedInstructions,
                turns * start.instructions,
            );
            crate::profile::add(crate::profile::Counter::CpuFoldedCycles, turns * period);
        }
        self.cycles += turns * period;
        Some(Probe::Folded)
    }

    #[inline(never)]
    fn probe_turn(&mut self, bus: &mut impl Bus, deadline: u64) -> Option<Probe> {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::CpuPollProbes, 1);
        let pc = self.pc;
        let sr = self.cop0[SR];
        if self.delay_taken.is_some()
            || self.next != pc.wrapping_add(4)
            || pc & 3 != 0
            || sr & 0x10000 != 0
            || sr & 1 != 0 && sr & self.cop0[CAUSE] & 0xff00 != 0
            || self.cached_word(pc)? != 0
        {
            return None;
        }
        let head = pc.wrapping_sub(4);
        let load = self.cached_word(head)?;
        let pending = self.load?;
        if !matches!(load >> 26, 32 | 33 | 35..=37) || pending.reg != (load >> 16 & 31) as usize {
            return None;
        }
        let mut start = Head {
            pc,
            cycles: self.cycles,
            gpr: self.gpr,
            overlap: self.overlap,
            active: self.active,
            pending,
            #[cfg(feature = "profile")]
            instructions: 0,
        };
        let mut counter = if let Some(delta) = self.counter_delta(load) {
            let address = self.ram_word(load, false)?;
            for _ in 0..3 {
                start.step(self, bus);
            }
            Some(Counter {
                address,
                reg: pending.reg,
                delta,
                value: self.gpr[pending.reg],
                live: true,
                limit: u32::MAX,
            })
        } else {
            None
        };
        // Every accepted instruction is a cache hit. Branches and loads
        // consume their NOP delay slot here, so check time for both ticks.
        for _ in 0..24 {
            if self.cycles + 1 >= deadline {
                return None;
            }
            let word = self.cached_word(self.pc)?;
            let rs = (word >> 21 & 31) as usize;
            let rt = (word >> 16 & 31) as usize;
            let live = counter.as_ref().filter(|c| c.live).map(|c| c.reg);
            let uses = live == Some(rs) || live == Some(rt);
            match word >> 26 {
                32 | 33 | 35..=37 if live != Some(rs) => {
                    let address = self.ram_word(word, counter.is_none())?;
                    let last = self.pc == head;
                    start.step(self, bus);
                    if last {
                        // An induction value must no longer be visible in
                        // registers at the head, only in RAM and the load.
                        if live.is_some() {
                            return None;
                        }
                        return self.finish_turn(bus, deadline, start, counter);
                    }
                    if self.cycles >= deadline || self.cached_word(self.pc)? != 0 {
                        return None;
                    }
                    if let Some(c) = &mut counter {
                        c.observe_load(address, rt)?;
                    } else if self.counter_delta(word).is_some() {
                        return Some(Probe::RetryAtCounter);
                    }
                }
                4 | 5 => {
                    if uses && rs != rt {
                        let c = counter.as_mut()?;
                        c.observe_branch(self.gpr[if rs == c.reg { rt } else { rs }]);
                    }
                    if self.cached_word(self.next)? != 0 {
                        return None;
                    }
                    start.step(self, bus);
                }
                9..=15 if live != Some(rs) => {
                    if live == Some(rt) {
                        counter.as_mut()?.live = false;
                    }
                }
                0 if !uses && matches!(word & 63, 0 | 2..=4 | 6 | 7 | 33 | 35..=39 | 42 | 43) => {
                    if live == Some((word >> 11 & 31) as usize) {
                        counter.as_mut()?.live = false;
                    }
                }
                _ => return None,
            }
            start.step(self, bus);
        }
        None
    }
}
