//! R3000A integer interpreter, system control and geometry coprocessors.
//!
//! Port of Beetle PSX `mednafen/psx/cpu.c`, `cpu.h`, `cpu_run.h` and the
//! stock read costs in `libretro.c`, revision 0e58788ab10521f18a96c5b0a956589044a7c6c1.
//! Copyright (C) 2011-2016 Mednafen Team. GPL-2.0-or-later, without warranty.

mod cop0;
mod dispatch;
pub(crate) use dispatch::BatchBus;
mod cop2;
mod memory;
mod patch;
mod poll;
mod recompiler;
pub(crate) use poll::PollWindow;
pub(crate) use recompiler::{Compiled, Recompiler};
mod state;
#[cfg(test)]
mod tests;
mod toolkit;

use crate::gte::Gte;
use crate::precision::{Move, Source, Tag};
use bytemuck::{Pod, Zeroable};
use cop0::{CAUSE, Exception, SR};
use memory::Cache;
use std::ops::Range;

const HI: usize = 32;
const LO: usize = 33;
const SLOTS: usize = 34;
// Of the instruction cache.
const LINES: usize = 256;

/// Physical, little-endian CPU bus. Widths are 1–4 bytes, including 3 for
/// partial words. The CPU handles segment aliases and the BIU register.
pub trait Bus {
    /// Report copies of possible vertices for geometry correction. Constant,
    /// so that the stock interpreter contains no trace of it.
    const TRACKS_VERTICES: bool = false;
    /// The GTE pushed its screen FIFO.
    fn project_vertex(&mut self, _tag: Tag) {}
    /// Called before a store reaches the bus.
    fn follow_vertex(&mut self, _step: Move) {}

    /// Whether there are patches of the game, in memory of their own.
    fn has_patches(&self) -> bool {
        false
    }
    /// Take every access to be made at this cycle, for code that takes no time.
    fn hold_clock(&mut self, _cycle: Option<u64>) {}
    /// Whether a patch has code of the game run as part of it.
    fn in_free_section(&self) -> bool {
        false
    }
    /// The next stretch of RAM that a patch had the machine write.
    fn take_written(&mut self) -> Option<Range<u32>> {
        None
    }

    /// Service deadlines through an MMIO transaction's absolute CPU timestamp.
    fn synchronize(&mut self, _cycle: u64) {}
    /// Write a device register if nothing else has to know. Otherwise the
    /// caller synchronizes and writes as usual.
    fn write_quietly(&mut self, _cycle: u64, _address: u32, _value: u32) -> bool {
        false
    }
    /// Observe a device register at the specified dispatch cycle.
    fn read_device(&mut self, cycle: u64, address: u32, width: u32) -> u32 {
        self.synchronize(cycle);
        self.read(address, width)
    }

    /// Read the low `width` bytes, including instruction fetches.
    fn read(&mut self, address: u32, width: u32) -> u32;
    /// Return a side-effect-free RAM line when the entire line is mapped.
    /// Only words from the requested offset onward participate in the fill.
    fn ram_line(&mut self, _address: u32) -> Option<[u32; 4]> {
        None
    }
    /// Write the low `width` bytes in one transaction.
    fn write(&mut self, address: u32, width: u32, value: u32);
    /// RAM store with pre-translation provenance for physical byte watches.
    #[cfg(feature = "diagnostics")]
    fn write_ram(&mut self, physical: u32, _logical: u32, _pc: u32, width: u32, value: u32) {
        self.write(physical, width, value);
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Load {
    reg: usize,
    value: u32,
    latency: u8,
}

/// Side by side, so that generated code finds each at one offset.
#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct Registers {
    // HI and LO follow the general registers.
    gpr: [u32; SLOTS],
    gte: Gte,
    // What generated code knows of the instruction cache. See `Place`.
    lines: [u32; LINES],
}

impl Default for Registers {
    fn default() -> Self {
        Self::zeroed()
    }
}

/// Power-on state includes the branch and load pipelines, HI/LO and I-cache.
// Keep the delay flag next to the PCs, not beyond the 8 KiB cache.
// Only field order matters here; snapshots use the explicit state codec.
#[derive(Clone)]
#[repr(C)]
pub struct Cpu {
    pc: u32,
    next: u32,
    delay_taken: Option<bool>,
    registers: Registers,
    cop0: [u32; 16],
    muldiv_done: u64,
    gte_done: u64,
    cycles: u64,
    dma_steal: u8,
    load: Option<Load>,
    overlap: [u8; 32],
    active: usize,
    cache: Cache,
    #[cfg(feature = "timing-controls")]
    pub(crate) issue_cost: crate::timing::Cost,
    #[cfg(test)]
    pub(crate) poll_folded: bool,
}

impl Default for Cpu {
    fn default() -> Self {
        let mut cop0 = [0; 16];
        cop0[SR] = 0x0060_0000; // BEV and TS
        cop0[15] = 2;
        Self {
            pc: 0xbfc0_0000,
            next: 0xbfc0_0004,
            delay_taken: None,
            registers: Registers::default(),
            cop0,
            muldiv_done: 0,
            gte_done: 0,
            cycles: 0,
            dma_steal: 0,
            load: None,
            overlap: [0; 32],
            active: 0,
            cache: Cache::default(),
            #[cfg(feature = "timing-controls")]
            issue_cost: Default::default(),
            #[cfg(test)]
            poll_folded: false,
        }
    }
}

enum Flow {
    Next,
    // Even a failed condition puts the following instruction in a delay slot.
    NotTaken,
    Taken(u32),
}

type Outcome = Result<Flow, Exception>;

impl Cpu {
    /// Virtual address of the instruction to execute next.
    pub fn pc(&self) -> u32 {
        self.pc
    }

    pub(crate) fn adopt(&mut self, cpu: Self) {
        #[cfg(feature = "timing-controls")]
        let cpu = Self {
            issue_cost: self.issue_cost.restarted(),
            ..cpu
        };
        *self = cpu;
    }

    /// Stock-clock cycles since power-on, including stalls and fetches.
    pub fn cycles(&self) -> u64 {
        self.cycles
    }

    /// Committed general register (index 0–31), excluding any delayed load.
    pub fn reg(&self, index: usize) -> u32 {
        self.registers.gpr[index]
    }

    /// Raw COP0 register (index 0–15), without instruction side effects.
    pub fn cop0(&self, index: usize) -> u32 {
        self.cop0[index]
    }

    /// Drive the PSX interrupt controller output (hardware interrupt 0).
    pub fn set_irq(&mut self, asserted: bool) {
        self.cop0[CAUSE] = (self.cop0[CAUSE] & !0x400) | (u32::from(asserted) << 10);
    }

    /// Set the DMA arbitration cost applied to external data reads, not fetches.
    pub fn set_dma_cycle_steal(&mut self, cycles: u32) {
        self.dma_steal = cycles.min(200) as u8;
    }

    // The selector is the OR of five-bit destinations. State decoding
    // validates it; expose the same bound at each dynamic array access.
    #[inline(always)]
    fn active_overlap(&mut self) -> &mut u8 {
        debug_assert!(self.active < 32);
        &mut self.overlap[self.active & 31]
    }

    /// Advance to a scheduler event while DMA holds the CPU off the bus.
    pub fn stall(&mut self, cycles: u32) {
        self.cycles += u64::from(cycles);
        *self.active_overlap() = 0;
    }

    // DMA holds still fetch and consume a tick, but do not retire a load or PC.
    #[inline(always)]
    fn timed_fetch(&mut self, bus: &mut impl Bus) -> u32 {
        let word = self.fetch(bus);
        self.tick();
        word
    }

    #[inline(always)]
    fn tick(&mut self) {
        let overlap = self.active_overlap();
        if *overlap == 0 {
            #[cfg(not(feature = "timing-controls"))]
            let tick = 1;
            #[cfg(feature = "timing-controls")]
            let tick = u64::from(self.issue_cost.charge(1));
            self.cycles += tick;
        } else {
            *overlap -= 1;
        }
    }

    /// Execute one instruction or take an exception. Independent cached
    /// instructions can overlap a load and add no cycles to the timestamp.
    #[inline(always)]
    pub fn step(&mut self, bus: &mut impl Bus) {
        if let Some(word) = self.begin_step(bus) {
            let result = self.execute(bus, word);
            self.retire(word, result);
        }
    }

    fn irq_pending(&self) -> bool {
        let status = self.cop0[SR];
        status & 1 != 0 && status & self.cop0[CAUSE] & 0xff00 != 0
    }

    #[inline(always)]
    fn begin_step(&mut self, bus: &mut impl Bus) -> Option<u32> {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::CpuSteps, 1);
        // A fetch fault precedes even IRQ arbitration. No instruction issues,
        // so a load from the branch slot survives into the exception handler.
        if self.pc & 3 != 0 {
            self.exception(Exception::Load(self.pc), 0);
            return None;
        }
        if self.is_in_patch(bus) {
            self.run_patch(bus);
            return None;
        }
        let word = self.timed_fetch(bus);
        self.arbitrate(word)
    }

    // Take a pending interrupt instead of the instruction just fetched.
    #[inline(always)]
    fn arbitrate(&mut self, word: u32) -> Option<u32> {
        let irq = self.irq_pending();
        // COP2 defers the interrupt, unlike LWC2/SWC2. The fetched word
        // supplies Cause.CE even when an interrupt preempts its execution.
        if irq && word >> 26 != 0x12 {
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::CpuInterrupts, 1);
            let result = self.trap(Exception::Interrupt);
            self.retire(word, result);
            None
        } else {
            #[cfg(feature = "profile")]
            {
                crate::profile::add(crate::profile::Counter::CpuInstructions, 1);
                crate::profile::opcode(word);
            }
            Some(word)
        }
    }

    #[inline(always)]
    fn retire(&mut self, word: u32, result: Outcome) {
        self.registers.gpr[0] = 0;
        match result {
            Err(e) => self.exception(e, word),
            Ok(flow) => self.advance(flow),
        }
    }

    fn advance(&mut self, flow: Flow) {
        // The queued PC is the next instruction even for a branch in a slot.
        // Only a successful issue may discard the old exception context.
        self.pc = self.next;
        let sequential = self.pc.wrapping_add(4);
        (self.next, self.delay_taken) = match flow {
            Flow::Next => (sequential, None),
            Flow::NotTaken => (sequential, Some(false)),
            Flow::Taken(target) => (target, Some(true)),
        };
    }

    // For traps before operand issue. Once a handler has retired the pending
    // load, return Err directly: even an empty commit changes overlap timing.
    fn trap(&mut self, fault: Exception) -> Outcome {
        self.commit_load(None);
        Err(fault)
    }

    fn end_overlap(&mut self, reg: usize) {
        self.end_overlaps([reg]);
    }

    // Register zero never ends its overlap. Putting that back is cheaper than
    // a branch, which would depend on each instruction's operands.
    #[inline(always)]
    fn end_overlaps<const N: usize>(&mut self, registers: [usize; N]) {
        let zero = self.overlap[0];
        for reg in registers {
            self.overlap[reg & 31] = 0;
        }
        self.overlap[0] = zero;
    }

    // A second load to the same destination cancels writeback; LWL/LWR
    // can still forward the uncommitted value.
    #[inline(always)]
    fn replace_load<B: Bus>(&mut self, bus: &mut B, reg: usize) -> Option<u32> {
        let canceled = self.commit_load(Some(reg));
        if B::TRACKS_VERTICES && canceled.is_some() {
            bus.follow_vertex(Move::Cancel(reg));
        }
        canceled
    }

    #[inline(always)]
    fn source(&self, register: usize) -> Source {
        Source {
            register: register as u8,
            value: self.registers.gpr[register],
            loading: self.load.as_ref().is_some_and(|load| load.reg == register),
        }
    }

    fn commit_load(&mut self, replacing: Option<usize>) -> Option<u32> {
        let Some(load) = self.load else {
            // DO_LDS ORs even the dummy destination (0x22 & 31) into the
            // overlap selector, so an empty slot can redirect the next tick.
            self.active |= 2;
            return None;
        };
        self.load = None;
        debug_assert!(load.reg < 32);
        let canceled = replacing == Some(load.reg);
        let reg = if canceled { 0 } else { load.reg & 31 };
        self.registers.gpr[reg] = load.value;
        self.overlap[reg] = load.latency;
        // Beetle's DO_LDS uses OR, even for consecutive distinct destinations.
        self.active |= reg;
        canceled.then_some(load.value)
    }

    fn branch(&self, imm: u32, taken: bool) -> Flow {
        if taken {
            Flow::Taken(self.next.wrapping_add(imm << 2))
        } else {
            Flow::NotTaken
        }
    }
}
