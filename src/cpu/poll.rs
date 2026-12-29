//! Polling loops in cache and immutable firmware. Like Beetle PSX 0e58788's
//! CPU_PollStep, require a repeatable turn before advancing time. No
//! disc-specific lists or patches.
//! This is an effect check, not a second interpreter: even a rejected probe
//! makes progress exclusively through the ordinary instruction path.

use super::memory::physical;
use super::{BatchBus, Bus, CAUSE, Cpu, Load, SR};

#[derive(Clone, Copy)]
pub(crate) struct PollWindow {
    pub scanlines: bool,
    pub gpu_status: bool,
    pub cd_bank: u8,
    /// Devices follow loosely, and the CPU takes the time of generated code.
    /// Then only the drive is known to stay as it is within a window.
    pub loose: bool,
}

// What the drive says of its queues and its interrupt, in any bank.
fn is_drive_status(op: u32, addr: u32) -> bool {
    op == 36 && matches!(addr, 0x1f80_1800 | 0x1f80_1803)
}

// Only the integer pipeline can change in the accepted instruction subset.
struct Head {
    pc: u32,
    cycles: u64,
    gpr: [u32; super::SLOTS],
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
        self.count();
        cpu.step(bus);
    }

    fn count(&mut self) {
        #[cfg(feature = "profile")]
        {
            self.instructions += 1;
        }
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

// Same base and displacement; ignore only the destination register.
fn same_load(first: u32, second: u32) -> bool {
    first >> 26 == 35 && (first ^ second) & !0x001f_0000 == 0
}

fn uncached_bios(pc: u32) -> bool {
    (0xbfc0_0000..0xbfc8_0000).contains(&pc)
}

impl Cpu {
    // Search only at the start of a scheduler window. The short prefix
    // covers a load, comparison and back edge without charging every
    // instruction in a compute-heavy batch for the poll checks.
    #[inline(never)]
    pub(crate) fn seek_poll<B: BatchBus>(
        &mut self,
        bus: &mut B,
        deadline: u64,
        window: PollWindow,
    ) {
        // A fractional issue tick invalidates the proof of a constant period.
        #[cfg(feature = "timing-controls")]
        if self.issue_cost.changed() {
            return;
        }
        // Long firmware waits may call into cached RAM and return to ROM.
        // The link register is only a search hint; prove every instruction.
        let budget = deadline.saturating_sub(self.cycles);
        if budget >= 512
            && [self.pc, self.next, self.registers.gpr[31]]
                .into_iter()
                .any(uncached_bios)
        {
            for _ in 0..16 {
                if self.load.is_some() {
                    self.fixed_turn(bus, deadline, window);
                    return;
                }
                self.step(bus);
                if bus.accessed() || self.cycles >= deadline {
                    return;
                }
            }
            return;
        }
        for _ in 0..8 {
            let Some(word) = self.cached_word(self.pc) else {
                return;
            };
            if self.load.is_some() {
                // A load followed by JR can be a polling subroutine. Only
                // attempt it when the whole call path can be checked.
                let returns = word & 0xfc00_003f == 8
                    || (budget >= 256
                        && word >> 26 == 9
                        && self
                            .cached_word(self.next)
                            .is_some_and(|w| w & 0xfc00_003f == 8));
                if returns || self.previous_device_read(window) {
                    self.fixed_turn(bus, deadline, window);
                    return;
                }
                if word == 0 {
                    self.fold_poll(bus, deadline);
                    return;
                }
            }
            if word != 0
                && !matches!(word >> 26, 4 | 5 | 15 | 32 | 33 | 35..=37)
                && !(word >> 26 == 0 && matches!(word & 63, 42 | 43))
            {
                return;
            }
            self.step(bus);
            if bus.accessed() || self.cycles >= deadline {
                return;
            }
        }
    }

    /// The same for generated code, which goes through most loops fast enough,
    /// but not through waits for the drive: it has to ask each time. Libraries
    /// of Sony that most programs contain select a bank, then read its flags.
    #[inline(never)]
    pub(crate) fn seek_drive_poll(
        &mut self,
        bus: &mut impl BatchBus,
        deadline: u64,
        window: PollWindow,
    ) {
        // A wait has set its registers long before, so look ahead for the read.
        let ahead = (0..8).map(|n| self.pc.wrapping_add(4 * n)).find(|&pc| {
            self.quick_word(bus, pc, window)
                .is_some_and(|word| is_drive_status(word >> 26, self.operand_address(word)))
        });
        let Some(read) = ahead else {
            return;
        };
        loop {
            let pc = self.pc;
            let word = self.quick_word(bus, pc, window);
            // Wider stores could select a bank too, but no wait needs any.
            let is_refused = |word: u32| word >> 26 > 40 || self.selects_another_bank(word, window);
            if word.is_none_or(is_refused) {
                return;
            }
            self.poll_step(bus, window);
            if bus.accessed() || self.cycles >= deadline {
                return;
            }
            if pc == read {
                self.fixed_turn(bus, deadline, window);
                return;
            }
            if self.pc != pc.wrapping_add(4) {
                return;
            }
        }
    }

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

    fn poll_head(&self) -> Option<Head> {
        let pc = self.pc;
        let sr = self.cop0[SR];
        if self.delay_taken.is_some()
            || self.next != pc.wrapping_add(4)
            || pc & 3 != 0
            || sr & 0x10000 != 0
            || sr & 1 != 0 && sr & self.cop0[CAUSE] & 0xff00 != 0
        {
            return None;
        }
        Some(Head {
            pc,
            cycles: self.cycles,
            gpr: self.registers.gpr,
            overlap: self.overlap,
            active: self.active,
            pending: self.load?,
            #[cfg(feature = "profile")]
            instructions: 0,
        })
    }

    // Only passive loads with no intervening source edge can end a
    // repeatable turn. See CpuPort::read_device for the window bounds
    // and Beetle 0e58788 TIMER_Read and PS_CDC_Read for the narrow reads.
    fn stable_read(op: u32, addr: u32, window: PollWindow) -> bool {
        match (op, addr) {
            _ if window.loose => false,
            (37, 0x1f80_1110) => window.scanlines,
            (35, 0x1f80_1814) => window.gpu_status,
            (35, 0x1f80_10a8) | (35 | 37, 0x1f80_1044 | 0x1f80_1074) | (36, 0x1f80_1803) => true,
            _ => false,
        }
    }

    fn previous_device_read(&self, window: PollWindow) -> bool {
        self.cached_word(self.pc.wrapping_sub(4)).is_some_and(|w| {
            let addr =
                physical(self.registers.gpr[(w >> 21 & 31) as usize].wrapping_add(w as i16 as u32));
            Self::stable_read(w >> 26, addr, window)
        })
    }

    #[inline(never)]
    fn fixed_turn(
        &mut self,
        bus: &mut impl BatchBus,
        deadline: u64,
        window: PollWindow,
    ) -> Option<Probe> {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::CpuPollProbes, 1);
        let mut start = self.poll_head()?;
        for _ in 0..128 {
            if self.cycles >= deadline || self.pc & 3 != 0 {
                return None;
            }
            // A cache miss normally mutates the instruction cache. In
            // uncached firmware it reads immutable ROM instead. Prefer
            // a matching cache slot just as fetch() does.
            let word = self.quick_word(bus, self.pc, window)?;
            let rs = (word >> 21 & 31) as usize;
            let addr = physical(self.registers.gpr[rs].wrapping_add(word as i16 as u32));
            match word >> 26 {
                0 if matches!(word & 63, 0 | 2..=4 | 6..=9 | 33 | 35..=39 | 42 | 43) => (),
                2..=7 | 9..=15 => (),
                // ADD is pure only when it cannot enter the trap handler.
                0 if word & 63 == 32
                    && (self.registers.gpr[rs] as i32)
                        .checked_add(self.registers.gpr[(word >> 16 & 31) as usize] as i32)
                        .is_some() => {}
                // PS_CDC_Write at offset zero only selects a bank. Re-selecting
                // the current bank still synchronizes, but changes no deadline.
                40 if addr == 0x1f80_1800 && !self.selects_another_bank(word, window) => {}
                op if window.loose && is_drive_status(op, addr) => (),
                op if Self::stable_read(op, addr, window) => {
                    // The only allowed device read ends the probe. Issue it normally
                    // (including synchronization) even if the read overshoots.
                    start.count();
                    self.poll_step(bus, window);
                    if self.cycles >= deadline
                        || self.delay_taken.is_some()
                        || self.next != start.pc.wrapping_add(4)
                    {
                        return None;
                    }
                    return self.finish_turn(bus, deadline, start, None);
                }
                // Firmware can load constants from its own immutable image.
                35 if (0x1fc0_0000..0x1fc8_0000).contains(&addr) && addr & 3 == 0 => (),
                32 | 33 | 35..=37 => {
                    self.ram_word(word, true)?;
                }
                // Only unchanged RAM stores are invisible, and never with watches.
                43 if !cfg!(feature = "diagnostics")
                    && addr < 0x80_0000
                    && addr & 3 == 0
                    && bus.read(addr, 4) == self.registers.gpr[(word >> 16 & 31) as usize] => {}
                _ => return None,
            }
            start.count();
            self.poll_step(bus, window);
            // With loose timing, nothing that a wait may do ends the window.
            if window.loose && bus.accessed() {
                return None;
            }
            if self.pc == start.pc
                && self.delay_taken.is_none()
                && self.next == self.pc.wrapping_add(4)
                // The same subroutine can be visited several times in a turn.
                && self.registers.gpr == start.gpr
            {
                return self.finish_turn(bus, deadline, start, None);
            }
        }
        None
    }

    // An instruction that takes no time to fetch, or the same each time.
    fn quick_word(&self, bus: &mut impl Bus, pc: u32, window: PollWindow) -> Option<u32> {
        let held = if window.loose {
            self.noted_word(bus, pc)
        } else {
            self.cached_word(pc)
        };
        held.or_else(|| uncached_bios(pc).then(|| bus.read(physical(pc), 4)))
    }

    fn poll_step(&mut self, bus: &mut impl BatchBus, window: PollWindow) {
        if window.loose {
            self.step_by_lines(bus);
        } else {
            self.step(bus);
        }
    }

    fn operand_address(&self, word: u32) -> u32 {
        let base = self.registers.gpr[(word >> 21 & 31) as usize];
        physical(base.wrapping_add(word as i16 as u32))
    }

    fn selects_another_bank(&self, word: u32, window: PollWindow) -> bool {
        word >> 26 == 40
            && self.operand_address(word) == 0x1f80_1800
            && self.registers.gpr[(word >> 16 & 31) as usize] as u8 & 3 != window.cd_bank
    }

    // Return the containing physical word for alias checks. Only full
    // words participate in the induction proof; narrow reads can truncate
    // or sign-extend a counter and change the first equality turn.
    fn ram_word(&self, word: u32, read_only: bool) -> Option<u32> {
        let base = self.registers.gpr[(word >> 21 & 31) as usize];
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

    // A post-update loop can use two copies of the old RAM word:
    // LW a; LW b; NOP; ADDIU c,b,+/-1; BEQ/BNE a,zero; SW c (delay slot).
    // At the NOP, a and the pending load hold the test value. b and c
    // are both overwritten before use. Prove the rest of the turn cannot
    // observe or alter these registers or the changing RAM word.
    #[inline(never)]
    fn post_update(
        &mut self,
        bus: &mut impl Bus,
        deadline: u64,
        mut start: Head,
        load: u32,
    ) -> Option<Probe> {
        let pc = start.pc;
        let first = self.cached_word(pc.wrapping_sub(8))?;
        let change = self.cached_word(pc.wrapping_add(4))?;
        let test = self.cached_word(pc.wrapping_add(8))?;
        let store = self.cached_word(pc.wrapping_add(12))?;
        let reg = |w: u32| (w >> 16 & 31) as usize;
        let source = |w: u32| (w >> 21 & 31) as usize;
        let (a, b, c) = (reg(first), reg(load), reg(change));
        let delta = change as i16 as u32;
        let carried = [a, b, c];
        let old = start.pending.value;
        if carried.contains(&0)
            || carried.contains(&source(load))
            || a == b
            || a == c
            || b == c
            || self.registers.gpr[a] != old
            || change >> 26 != 9
            || source(change) != b
            || !matches!(delta, 1 | u32::MAX)
            || !matches!(test >> 26, 4 | 5)
            || source(test) != a
            || reg(test) != 0
            || reg(store) != c
            || !same_load(load, store ^ (8 << 26))
        {
            return None;
        }
        let address = self.ram_word(load, false)?;
        let value = old.wrapping_add(delta);
        for _ in 0..4 {
            start.step(self, bus);
        }
        for _ in 0..24 {
            if self.cycles >= deadline {
                return None;
            }
            let w = self.cached_word(self.pc)?;
            if self.pc == pc.wrapping_sub(8) {
                if self.delay_taken.is_some()
                    || self.next != pc.wrapping_sub(4)
                    || self.ram_word(w, false)? != address
                {
                    return None;
                }
                start.step(self, bus);
                // A delayed writeback at the first load can change the base.
                if self.cycles >= deadline || self.ram_word(load, false)? != address {
                    return None;
                }
                start.step(self, bus);
                if self.registers.gpr[a] != value
                    || self.registers.gpr[b] != old
                    || self.registers.gpr[c] != value
                {
                    return None;
                }
                // The three proven outputs advance together. All other
                // pipeline state must still pass the normal equality check.
                for r in carried {
                    start.gpr[r] = self.registers.gpr[r];
                }
                let counter = Counter {
                    address,
                    reg: b,
                    delta,
                    value,
                    live: false,
                    // The branch tests the old value, not the stored one.
                    limit: old.wrapping_neg().wrapping_mul(delta).saturating_sub(1),
                };
                let result = self.finish_turn(bus, deadline, start, Some(counter))?;
                let advance = self.load?.value.wrapping_sub(value);
                for r in carried {
                    self.registers.gpr[r] = self.registers.gpr[r].wrapping_add(advance);
                }
                return Some(result);
            }
            if carried.contains(&source(w)) || carried.contains(&reg(w)) {
                return None;
            }
            match w >> 26 {
                0 if matches!(w & 63, 0 | 2..=4 | 6 | 7 | 33 | 35..=39 | 42 | 43)
                    && !carried.contains(&((w >> 11 & 31) as usize)) => {}
                4 | 5 | 9..=15 => (),
                35 if self.ram_word(w, false)? != address => (),
                _ => return None,
            }
            start.step(self, bus);
        }
        None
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
            || self.registers.gpr != start.gpr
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
        #[cfg(test)]
        {
            self.poll_folded |= turns != 0;
        }
        self.cycles += turns * period;
        Some(Probe::Folded)
    }

    #[inline(never)]
    fn probe_turn(&mut self, bus: &mut impl Bus, deadline: u64) -> Option<Probe> {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::CpuPollProbes, 1);
        let start = self.poll_head()?;
        if self.cached_word(start.pc)? != 0 {
            return None;
        }
        let head = start.pc.wrapping_sub(4);
        let load = self.cached_word(head)?;
        let pending = start.pending;
        if !matches!(load >> 26, 32 | 33 | 35..=37) || pending.reg != (load >> 16 & 31) as usize {
            return None;
        }
        if !cfg!(feature = "diagnostics")
            && load >> 26 == 35
            && self
                .cached_word(head.wrapping_sub(4))
                .is_some_and(|w| same_load(w, load))
        {
            return self.post_update(bus, deadline, start, load);
        }
        self.probe_body(bus, deadline, start, load)
    }

    fn probe_body(
        &mut self,
        bus: &mut impl Bus,
        deadline: u64,
        mut start: Head,
        load: u32,
    ) -> Option<Probe> {
        let head = start.pc.wrapping_sub(4);
        let pending = start.pending;
        let mut counter = if let Some(delta) = self.counter_delta(load) {
            let address = self.ram_word(load, false)?;
            for _ in 0..3 {
                start.step(self, bus);
            }
            Some(Counter {
                address,
                reg: pending.reg,
                delta,
                value: self.registers.gpr[pending.reg],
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

                    if self.cycles >= deadline {
                        return None;
                    }
                    let slot = self.cached_word(self.pc)?;
                    if counter.is_none()
                        && !cfg!(feature = "diagnostics")
                        && same_load(word, slot)
                        && self.ram_word(slot, false)? == address
                    {
                        start.step(self, bus);
                        return Some(Probe::RetryAtCounter);
                    }
                    if slot != 0 {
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
                        c.observe_branch(self.registers.gpr[if rs == c.reg { rt } else { rs }]);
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
