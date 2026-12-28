//! PSX root counters. Ported from Mednafen / Beetle PSX `mednafen/psx/timer.c`
//! at 0e58788ab10521f18a96c5b0a956589044a7c6c1 (GPL-2.0-or-later).
//! Advance to each bus or GPU event before applying it, then drain IRQ pulses.

mod state;

const BASE: u32 = 0x1f80_1100;
const RESET_AT_TARGET: u32 = 0x008;
const TARGET_IRQ: u32 = 0x010;
const OVERFLOW_IRQ: u32 = 0x020;
const REPEAT: u32 = 0x040;
const GPU_CLOCK: u32 = 0x100;
const DIVIDE_BY_8: u32 = 0x200;
const MATCHED: u32 = 0x0800;
const OVERFLOWED: u32 = 0x1000;
const WRAP: u32 = 0x1_0000;

#[derive(Clone, Copy, Default, PartialEq)]
enum Gate {
    #[default]
    Stopped,
    WaitForVblank,
    Running,
}

#[derive(Clone, Default)]
struct Timer {
    mode: u32,
    count: u32,
    target: u32,
    phase: u32,
    gate: Gate,
    irq_done: bool,
    pending: bool,
}

impl Timer {
    fn trigger(&mut self, enable: u32) -> bool {
        if self.mode & enable == 0 || self.irq_done {
            return false;
        }
        self.irq_done = true;
        self.pending = true;
        true
    }

    fn target_match(&mut self) -> bool {
        self.mode |= MATCHED;
        if self.mode & RESET_AT_TARGET != 0 {
            self.count %= self.target.max(1);
        }
        self.trigger(TARGET_IRQ) && (self.count == 0 || self.count == self.target)
    }

    fn check_match(&mut self) {
        if self.count == self.target {
            self.target_match();
        }
    }

    fn reset_on_edge(&mut self) {
        self.count = 0;
        self.check_match();
    }

    fn held_at_zero(&self) -> bool {
        self.mode & RESET_AT_TARGET != 0 && self.target == 0 && self.count == 0
    }

    #[inline]
    fn clock(&mut self, index: usize, mut clocks: u32) {
        if self.gate != Gate::Running {
            clocks = 0;
        }
        if index == 2 {
            // The divider keeps its phase across mode writes, even while bypassed.
            let total = self.phase.wrapping_add(clocks);
            self.phase = total & 7;
            if self.mode & DIVIDE_BY_8 != 0 {
                clocks = total >> 3;
            }
            if self.mode & 1 != 0 {
                clocks = 0;
            }
        }
        if self.held_at_zero() {
            self.target_match();
            return;
        }
        if clocks == 0 {
            return;
        }
        let before = self.count;
        self.count = before.wrapping_add(clocks);
        if self.mode & REPEAT != 0 {
            self.irq_done = false;
        }
        // Until the first target or carry, no status flags or pulses change.
        let boundary = if before < self.target {
            self.target
        } else {
            WRAP
        };
        if self.count >= boundary {
            self.cross_boundary(before);
        }
    }

    #[inline(never)]
    fn cross_boundary(&mut self, before: u32) {
        // Beetle evaluates the target before carry, even for a batched wrap.
        let mut exact = false;
        if before < self.target || self.count >= WRAP + self.target {
            exact = self.target_match();
        }
        if self.count >= WRAP {
            self.mode |= OVERFLOWED;
            self.count &= 0xffff;
            exact |= self.trigger(OVERFLOW_IRQ) && self.count == 0;
        }
        // A pulse on the final tick stays disarmed until the next increment.
        if self.mode & REPEAT != 0 && !exact {
            self.irq_done = false;
        }
    }

    fn ticks_to_match(&self) -> u32 {
        let end = if self.mode & (RESET_AT_TARGET | TARGET_IRQ) != 0 && self.count < self.target {
            self.target
        } else {
            WRAP
        };
        end - self.count
    }

    fn deadline(&self, index: usize) -> Option<u32> {
        if self.mode & (TARGET_IRQ | OVERFLOW_IRQ) == 0 {
            return None;
        }
        if self.held_at_zero() && !self.irq_done {
            return Some(1);
        }
        if self.gate != Gate::Running
            || (index < 2 && self.mode & GPU_CLOCK != 0)
            || (index == 2 && self.mode & 1 != 0)
        {
            return None;
        }
        let ticks = self.ticks_to_match();
        Some(if index == 2 && self.mode & DIVIDE_BY_8 != 0 {
            ticks * 8 - self.phase
        } else {
            ticks
        })
    }
}

/// Three independent counters, including GPU synchronization and unconsumed IRQs.
#[derive(Clone, Default)]
pub struct Timers {
    channels: [Timer; 3],
    vblank: bool,
    hretrace: bool,
}

impl Timers {
    pub(crate) fn scanline_count(&self) -> Option<u32> {
        self.counts_scanlines().then_some(self.channels[1].count)
    }

    /// Whether the end of a scan line does more than count, and so has to
    /// arrive on time.
    pub(crate) fn follows_lines(&self) -> bool {
        self.counts_scanlines() && self.channels[1].mode & (TARGET_IRQ | OVERFLOW_IRQ) != 0
            || self.channels[0].mode & (GPU_CLOCK | 1) != 0
    }

    pub(crate) fn counts_scanlines(&self) -> bool {
        self.channels[1].mode & GPU_CLOCK != 0
    }

    /// Advance by elapsed stock CPU cycles, not an absolute timestamp.
    pub fn advance(&mut self, cycles: u32) {
        for (index, timer) in self.channels.iter_mut().enumerate() {
            // TIMER_Update skips bit 8 on all three counters, including timer 2.
            if timer.mode & GPU_CLOCK == 0 {
                timer.clock(index, cycles);
            }
        }
    }

    /// CPU cycles to the next timer service, capped at Beetle's stock 8 * EventCycles.
    pub fn next_event_in(&self) -> u32 {
        self.irq_deadline().min(8 * 128)
    }

    pub(crate) fn irq_deadline(&self) -> u32 {
        self.channels
            .iter()
            .enumerate()
            .filter_map(|(i, t)| t.deadline(i))
            .fold(u32::MAX, u32::min)
    }

    /// Clocks in which a counter of dots cannot reach its interrupt yet. Exact
    /// timing has no use for this: it delivers dots after each instruction.
    pub(crate) fn dot_deadline(&self) -> u32 {
        // The widest picture has a dot every 2.5 clocks.
        const FASTEST: u32 = 2;
        let timer = &self.channels[0];
        if self.dot_clock_active()
            && timer.mode & (TARGET_IRQ | OVERFLOW_IRQ) != 0
            && timer.gate == Gate::Running
        {
            timer.ticks_to_match() * FASTEST
        } else {
            u32::MAX
        }
    }

    // Even with IRQs disabled an overflow and target match must not
    // be combined across a wrap when coalescing service intervals.
    pub(crate) fn quiet_limit(&self) -> u32 {
        self.channels
            .iter()
            .map(|t| WRAP - t.count)
            .min()
            .unwrap_or(WRAP)
    }

    /// The same for loose timing, in clocks that cannot pass a wrap by more
    /// than one tick. Exact timing would stop more often than it has to.
    pub(crate) fn loose_limit(&self) -> u32 {
        // Every scan line is longer than this.
        const LINE: u32 = 2000;
        let clocks = |(index, timer): (usize, &Timer)| {
            let ticks = WRAP - timer.count;
            match index {
                _ if timer.gate != Gate::Running => u32::MAX,
                1 if timer.mode & GPU_CLOCK != 0 => ticks * LINE,
                2 if timer.mode & 1 != 0 => u32::MAX,
                2 if timer.mode & DIVIDE_BY_8 != 0 => ticks * 8 - timer.phase,
                _ => ticks,
            }
        };
        self.channels
            .iter()
            .enumerate()
            .map(clocks)
            .fold(u32::MAX, u32::min)
    }

    /// Drain pulses as I_STAT bits 4..=6. OR into the interrupt latch before acknowledgement.
    pub fn take_irqs(&mut self) -> u16 {
        let mut mask = 0;
        for (index, timer) in self.channels.iter_mut().enumerate() {
            if std::mem::take(&mut timer.pending) {
                mask |= 1 << (4 + index);
            }
        }
        mask
    }

    /// Whether GPU dot clocks must be delivered to timer 0.
    pub fn dot_clock_active(&self) -> bool {
        self.channels[0].mode & GPU_CLOCK != 0
    }

    /// Supply elapsed GPU dot clocks.
    pub fn add_dot_clocks(&mut self, count: u32) {
        if self.dot_clock_active() {
            self.channels[0].clock(0, count);
        }
    }

    /// Set horizontal retrace level. Call `clock_hretrace` separately on entry.
    pub fn set_hretrace(&mut self, active: bool) {
        let timer = &mut self.channels[0];
        if self.hretrace && !active && timer.mode & 7 == 3 {
            timer.reset_on_edge();
        }
        self.hretrace = active;
    }

    /// Supply horizontal retraces to timer 1.
    pub fn clock_hretrace(&mut self, count: u32) {
        if count != 0 && self.channels[1].mode & GPU_CLOCK != 0 {
            self.channels[1].clock(1, count);
        }
    }

    /// Update timer 1's gate and reset logic on vertical blank transitions.
    pub fn set_vblank(&mut self, active: bool) {
        if self.vblank == active {
            return;
        }
        self.vblank = active;
        let timer = &mut self.channels[1];
        match timer.mode & 7 {
            1 | 5 => timer.gate = Self::initial_gate(timer.mode, active),
            7 if active && timer.gate == Gate::WaitForVblank => timer.gate = Gate::Stopped,
            7 if !active && timer.gate == Gate::Stopped => timer.gate = Gate::Running,
            _ => {}
        }
        if !active && matches!(timer.mode & 7, 3 | 5) {
            timer.reset_on_edge();
        }
    }

    fn initial_gate(mode: u32, vblank: bool) -> Gate {
        match mode & 7 {
            1 if vblank => Gate::Stopped,
            5 if !vblank => Gate::Stopped,
            7 => Gate::WaitForVblank,
            _ => Gate::Running,
        }
    }

    /// Read a physical timer register, including lane shifting and status side effects.
    pub fn read(&mut self, address: u32) -> u32 {
        let index = (address.wrapping_sub(BASE) >> 4) as usize;
        if index >= 3 {
            return 0;
        }
        self.advance(0);
        let timer = &mut self.channels[index];
        let value = match address & 0xc {
            0 => timer.count,
            4 => {
                let status = timer.mode;
                timer.mode &= !OVERFLOWED;
                if timer.count != timer.target {
                    timer.mode &= !MATCHED;
                }
                status
            }
            8 => timer.target,
            _ => 0,
        };
        value >> ((address & 3) * 8)
    }

    /// Write a physical timer register. Timer 0 mode writes also require waking an idle GPU.
    pub fn write(&mut self, address: u32, value: u32) {
        self.advance(0);
        let index = (address.wrapping_sub(BASE) >> 4) as usize;
        let Some(timer) = self.channels.get_mut(index) else {
            return;
        };
        let value = (value << ((address & 3) * 8)) & 0xffff;
        match address & 0xc {
            0 => {
                timer.irq_done = false;
                timer.count = value;
            }
            4 => {
                timer.mode = (value & 0x3ff) | (timer.mode & 0x1c00);
                timer.irq_done = false;
                timer.count = 0;
                timer.gate = if index == 1 {
                    Self::initial_gate(timer.mode, self.vblank)
                } else {
                    Gate::Running
                };
            }
            8 => timer.target = value,
            _ => {}
        }
        timer.check_match();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u32 = BASE;
    const T1: u32 = BASE + 0x10;
    const T2: u32 = BASE + 0x20;
    const MODE: u32 = 4;
    const TARGET: u32 = 8;

    #[test]
    fn physical_lanes_and_power_on_gate() {
        let mut t = Timers::default();
        t.write(T1, 0xabcd_1234);
        t.advance(100);
        assert_eq!(t.read(T1), 0x1234);
        assert_eq!(t.read(T1 + 1), 0x12);
        assert_eq!(t.read(T1 + 2), 0);
        t.write(T1 + 1, 0x56);
        assert_eq!(t.read(T1), 0x5600);
        t.write(T1 + 12, 123);
        assert_eq!(t.read(T1 + 12), 0);
        assert_eq!(t.read(T2 + 16), 0);
        t.write(T1 + MODE, 0xffff);
        assert_eq!(t.read(T1), 0);
        assert_eq!(t.read(T1 + MODE), 0x3ff | MATCHED);
    }

    #[test]
    fn one_shot_rearms_on_count_write_not_target_write() {
        let mut t = Timers::default();
        t.write(T0 + TARGET, 3);
        t.write(T0 + MODE, TARGET_IRQ);
        assert_eq!(t.next_event_in(), 3);
        t.advance(3);
        assert_eq!(t.take_irqs(), 0x10);
        assert_eq!(t.read(T0 + MODE), TARGET_IRQ | MATCHED);
        assert_eq!(t.read(T0 + MODE), TARGET_IRQ | MATCHED);
        t.advance(1);
        assert_eq!(t.read(T0 + MODE), TARGET_IRQ | MATCHED);
        assert_eq!(t.read(T0 + MODE), TARGET_IRQ);
        t.write(T0 + TARGET, 4);
        assert_eq!(t.take_irqs(), 0);
        t.write(T0, 4);
        assert_eq!(t.take_irqs(), 0x10);
    }

    #[test]
    fn repeated_target_reset_preserves_remainder_and_coalesces_irq_pulses() {
        let mut t = Timers::default();
        for base in [T0, T1, T2] {
            t.write(base + TARGET, 5);
            t.write(base + MODE, RESET_AT_TARGET | TARGET_IRQ | REPEAT);
        }
        t.advance(12);
        assert_eq!(t.take_irqs(), 0x70);
        assert_eq!(t.take_irqs(), 0);
        assert_eq!(t.read(T0), 2);
        assert_eq!(t.next_event_in(), 3);
        t.advance(3);
        assert_eq!(t.read(T1), 0);
        assert_eq!(t.take_irqs(), 0x70);
    }

    #[test]
    fn target_behind_count_matches_only_after_wrap_and_before_carry() {
        let mut t = Timers::default();
        t.write(T0 + TARGET, 5);
        t.write(
            T0 + MODE,
            RESET_AT_TARGET | TARGET_IRQ | OVERFLOW_IRQ | REPEAT,
        );
        t.write(T0, 6);
        t.advance(WRAP - 7);
        assert_eq!(t.read(T0), 0xffff);
        assert_eq!(t.take_irqs(), 0);
        // The batch reaches target after wrapping. Beetle reduces the full
        // count modulo target before checking overflow, suppressing carry.
        t.advance(6);
        assert_eq!(t.read(T0), (WRAP + 5) % 5);
        assert_eq!(t.read(T0 + MODE) & (MATCHED | OVERFLOWED), MATCHED);
        assert_eq!(t.take_irqs(), 0x10);
    }

    #[test]
    fn zero_target_holds_even_with_repeat_enabled() {
        let mut t = Timers::default();
        t.write(T0 + MODE, RESET_AT_TARGET | TARGET_IRQ | REPEAT);
        assert_eq!(t.take_irqs(), 0x10);
        t.advance(20);
        assert_eq!(t.read(T0), 0);
        assert_eq!(t.take_irqs(), 0);
    }

    #[test]
    fn divider_carries_across_mode_write_and_overflow_clears_on_read() {
        let mut t = Timers::default();
        t.write(T2 + MODE, 0);
        t.advance(5);
        t.write(T2 + MODE, DIVIDE_BY_8 | OVERFLOW_IRQ);
        t.write(T2, 0xfffe);
        assert_eq!(t.next_event_in(), 11);
        t.advance(10);
        assert_eq!(t.read(T2), 0xffff);
        assert_eq!(t.next_event_in(), 1);
        t.advance(1);
        assert_eq!(t.take_irqs(), 0x40);
        assert_eq!(t.read(T2), 0);
        assert_eq!(t.read(T2 + MODE) & OVERFLOWED, OVERFLOWED);
        assert_eq!(t.read(T2 + MODE) & OVERFLOWED, 0);
        for mode in [1, GPU_CLOCK] {
            t.write(T2 + MODE, mode);
            t.advance(100);
            assert_eq!(t.read(T2), 0);
        }
    }

    #[test]
    fn dot_clock_and_retrace_are_separate_from_cpu_time() {
        let mut t = Timers::default();
        t.write(T0 + MODE, GPU_CLOCK | 3);
        t.write(T1 + MODE, GPU_CLOCK | 1);
        t.advance(50);
        t.add_dot_clocks(17);
        t.set_hretrace(true);
        t.clock_hretrace(1);
        assert_eq!(t.read(T0), 17);
        assert_eq!(t.read(T1), 1);
        t.set_hretrace(false);
        assert_eq!(t.read(T0), 0);
        t.set_vblank(true);
        t.clock_hretrace(1);
        assert_eq!(t.read(T1), 1);
    }

    #[test]
    fn vblank_gate_modes_and_full_blank_wait() {
        for (mode, expected) in [
            (1, [1, 1, 4]),
            (3, [1, 3, 3]),
            (5, [0, 2, 0]),
            (7, [0, 0, 3]),
        ] {
            let mut t = Timers::default();
            t.write(T1 + MODE, mode);
            t.advance(1);
            assert_eq!(t.read(T1), expected[0]);
            t.set_vblank(true);
            t.advance(2);
            assert_eq!(t.read(T1), expected[1]);
            t.set_vblank(false);
            t.advance(3);
            assert_eq!(t.read(T1), expected[2]);
        }
        let mut t = Timers::default();
        t.set_vblank(true);
        t.write(T1 + MODE, 7);
        t.set_vblank(false);
        t.advance(10);
        assert_eq!(t.read(T1), 0);
    }

    #[test]
    fn snapshot_resumes_blank_edges_pending_irq_and_divider() {
        use retroflux_state::{State, decode, encode};
        let mut timers = Timers::default();
        timers.write(T0 + TARGET, 3);
        timers.write(T0 + MODE, 3 | TARGET_IRQ);
        timers.write(T1 + MODE, 7);
        timers.write(T2 + TARGET, 1);
        timers.write(T2 + MODE, DIVIDE_BY_8 | TARGET_IRQ);
        timers.advance(5);
        timers.set_hretrace(true);
        timers.set_vblank(true);
        let mut bytes = [0; Timers::SIZE];
        encode(&timers, &mut bytes).unwrap();
        let mut branch: Timers = decode(&bytes).unwrap();
        for t in [&mut timers, &mut branch] {
            assert_eq!(t.take_irqs(), 0x10);
            assert_eq!(t.next_event_in(), 3);
            t.set_hretrace(false);
            t.set_vblank(false);
            t.advance(3);
            assert_eq!(t.read(T0), 3);
            assert_eq!(t.read(T1), 3);
            assert_eq!(t.take_irqs(), 0x40);
        }
        encode(&timers, &mut bytes).unwrap();
        let mut resumed = [0; Timers::SIZE];
        encode(&branch, &mut resumed).unwrap();
        assert_eq!(bytes, resumed);
    }

    #[test]
    fn snapshot_rejects_reserved_mode_invalid_gate_and_divider() {
        use retroflux_state::{State, decode, encode};
        let mut bytes = [0; Timers::SIZE];
        encode(&Timers::default(), &mut bytes).unwrap();
        for (offset, value) in [(0, 2), (3, 0x80), (9, 3), (9, 1), (28, 8)] {
            let mut bad = bytes;
            bad[offset] = value;
            assert!(decode::<Timers>(&bad).is_err(), "offset {offset}");
        }
    }
}
