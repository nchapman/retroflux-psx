//! R3000A integer interpreter, system control and geometry coprocessors.
//!
//! Port of Beetle PSX `mednafen/psx/cpu.c`, `cpu.h`, `cpu_run.h` and the
//! stock read costs in `libretro.c`, revision 0e58788ab10521f18a96c5b0a956589044a7c6c1.
//! Copyright (C) 2011-2016 Mednafen Team. GPL-2.0-or-later, without warranty.

mod cop0;
mod cop2;
mod memory;
mod state;
#[cfg(test)]
mod tests;
#[cfg(feature = "cpu-toolkit")]
mod toolkit;

use crate::gte::Gte;
use cop0::{CAUSE, Exception, SR};
use memory::Cache;

/// Physical, little-endian CPU bus. Widths are 1–4 bytes, including 3 for
/// partial words. The CPU handles segment aliases and the BIU register.
pub trait Bus {
    /// Service deadlines through an MMIO transaction's absolute CPU timestamp.
    fn synchronize(&mut self, _cycle: u64) {}
    /// Read the low `width` bytes, including instruction fetches.
    fn read(&mut self, address: u32, width: u32) -> u32;
    /// Write the low `width` bytes in one transaction.
    fn write(&mut self, address: u32, width: u32, value: u32);
    /// RAM store with pre-translation provenance for physical byte watches.
    #[cfg(feature = "diagnostics")]
    fn write_ram(&mut self, physical: u32, _logical: u32, _pc: u32, width: u32, value: u32) {
        self.write(physical, width, value);
    }
}

#[derive(Clone, Copy)]
struct Load {
    reg: usize,
    value: u32,
    latency: u8,
}

/// Power-on state includes the branch and load pipelines, HI/LO and I-cache.
#[derive(Clone)]
pub struct Cpu {
    pc: u32,
    next: u32,
    delay_taken: Option<bool>,
    gpr: [u32; 32],
    cop0: [u32; 16],
    hi: u32,
    lo: u32,
    muldiv_done: u64,
    gte: Gte,
    gte_done: u64,
    cycles: u64,
    dma_steal: u8,
    load: Option<Load>,
    overlap: [u8; 32],
    active: usize,
    cache: Cache,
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
            gpr: [0; 32],
            cop0,
            hi: 0,
            lo: 0,
            muldiv_done: 0,
            gte: Gte::default(),
            gte_done: 0,
            cycles: 0,
            dma_steal: 0,
            load: None,
            overlap: [0; 32],
            active: 0,
            cache: Cache::default(),
        }
    }
}

#[derive(Clone, Copy)]
struct Instruction {
    word: u32,
    op: u32,
    rs: usize,
    rt: usize,
    rd: usize,
    a: u32,
    b: u32,
    imm: u32,
}

impl Instruction {
    fn decode(word: u32, regs: &[u32; 32]) -> Self {
        let rs = (word >> 21 & 31) as usize;
        let rt = (word >> 16 & 31) as usize;
        Self {
            word,
            op: word >> 26,
            rs,
            rt,
            rd: (word >> 11 & 31) as usize,
            a: regs[rs],
            b: regs[rt],
            imm: word as i16 as u32,
        }
    }

    // Consuming or replacing a register ends the overlap of its memory read.
    #[inline(always)]
    fn dependencies(self) -> [usize; 3] {
        let Self { rs, rt, rd, .. } = self;
        match self.op {
            0 => match self.word & 63 {
                0 | 2 | 3 => [rt, rd, 0],
                4 | 6 | 7 | 32..=39 | 42 | 43 => [rs, rt, rd],
                8 | 9 => [rs, rd, 0],
                16 | 18 => [rd, 0, 0],
                17 | 19 => [rs, 0, 0],
                24..=27 => [rs, rt, 0],
                _ => [0; 3],
            },
            1 if rt & 30 == 16 => [rs, 31, 0],
            1 | 6 | 7 | 32..=38 => [rs, 0, 0],
            3 => [31, 0, 0],
            4 | 5 | 8..=14 | 40..=43 | 46 => [rs, rt, 0],
            15 => [rt, 0, 0],
            _ => [0; 3],
        }
    }
}

enum Flow {
    Next,
    Branch(bool, u32),
}

type Outcome = Result<Flow, Exception>;

impl Cpu {
    /// Virtual address of the instruction to execute next.
    pub fn pc(&self) -> u32 {
        self.pc
    }

    /// Stock-clock cycles since power-on, including stalls and fetches.
    pub fn cycles(&self) -> u64 {
        self.cycles
    }

    /// Committed general register (index 0–31), excluding any delayed load.
    pub fn reg(&self, index: usize) -> u32 {
        self.gpr[index]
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

    /// Advance to a scheduler event while DMA holds the CPU off the bus.
    pub fn stall(&mut self, cycles: u32) {
        self.cycles += u64::from(cycles);
        self.overlap[self.active] = 0;
    }

    fn issue_clock(&mut self) {
        if self.overlap[self.active] == 0 {
            self.cycles += 1;
        } else {
            self.overlap[self.active] -= 1;
        }
    }

    /// Execute one instruction or take an exception. Independent cached
    /// instructions can overlap a load and add no cycles to the timestamp.
    pub fn step(&mut self, bus: &mut impl Bus) {
        #[cfg(feature = "cpu-toolkit")]
        self.step_with(bus, |cpu, bus, word| {
            toolkit::Direct { cpu, bus }.toolkit(word)
        });
        #[cfg(not(feature = "cpu-toolkit"))]
        self.step_with(bus, |_, _, _| None);
    }

    fn step_with<B: Bus>(
        &mut self,
        bus: &mut B,
        try_execute: impl FnOnce(&mut Self, &mut B, u32) -> Option<Outcome>,
    ) {
        if self.pc & 3 != 0 {
            self.exception(Exception::Load(self.pc), 0);
            return;
        }
        let word = self.fetch(bus);
        self.issue_clock();

        let status = self.cop0[SR];
        let irq = status & 1 != 0 && status & self.cop0[CAUSE] & 0xff00 != 0;
        let result = if irq && word >> 26 != 18 {
            self.commit_load(None);
            Err(Exception::Interrupt)
        } else if let Some(result) = try_execute(self, bus, word) {
            result
        } else {
            let i = self.latch(word);
            self.execute(bus, i)
        };
        self.gpr[0] = 0;
        match result {
            Err(e) => self.exception(e, word),
            Ok(flow) => {
                self.pc = self.next;
                self.next = self.next.wrapping_add(4);
                self.delay_taken = match flow {
                    Flow::Next => None,
                    Flow::Branch(taken, target) => {
                        if taken {
                            self.next = target;
                        }
                        Some(taken)
                    }
                };
            }
        }
    }

    // Keep the operand snapshot in the issuing row, not a by-value
    // Instruction returned across a call on every stock instruction.
    #[inline(always)]
    fn latch(&mut self, word: u32) -> Instruction {
        let i = Instruction::decode(word, &self.gpr);
        for reg in i.dependencies() {
            self.end_overlap(reg);
        }
        i
    }

    fn end_overlap(&mut self, reg: usize) {
        if reg != 0 {
            self.overlap[reg] = 0;
        }
    }

    // Operands were latched at decode. A second load to the same destination
    // cancels writeback; LWL/LWR can still forward the uncommitted value.
    fn commit_load(&mut self, replacing: Option<usize>) -> Option<u32> {
        let Some(load) = self.load.take() else {
            // DO_LDS ORs even the dummy destination (0x22 & 31) into the
            // overlap selector, so an empty slot can redirect the next tick.
            self.active |= 2;
            return None;
        };
        let canceled = replacing == Some(load.reg);
        let reg = if canceled { 0 } else { load.reg };
        self.gpr[reg] = load.value;
        self.overlap[reg] = load.latency;
        // Beetle's DO_LDS uses OR, even for consecutive distinct destinations.
        self.active |= reg;
        canceled.then_some(load.value)
    }

    fn branch(&self, i: Instruction, taken: bool) -> Flow {
        Flow::Branch(taken, self.next.wrapping_add(i.imm << 2))
    }

    fn execute(&mut self, bus: &mut impl Bus, i: Instruction) -> Outcome {
        if (32..=38).contains(&i.op) {
            return self.load_memory(bus, i);
        }
        if i.op == 16 {
            return self.system(i);
        }
        if matches!(i.op, 17..=19 | 48..=51 | 56..=59) {
            return self.coprocessor(bus, i);
        }
        self.commit_load(None);
        let Instruction {
            op,
            a,
            b,
            rt,
            imm,
            word,
            ..
        } = i;
        match op {
            0 => return self.special(i),
            1 => {
                if rt & 30 == 16 {
                    self.gpr[31] = self.next.wrapping_add(4);
                }
                return Ok(self.branch(i, ((a as i32) < 0) != (rt & 1 != 0)));
            }
            2 | 3 => {
                if op == 3 {
                    self.gpr[31] = self.next.wrapping_add(4);
                }
                return Ok(Flow::Branch(
                    true,
                    (self.next & 0xf000_0000) | ((word & 0x03ff_ffff) << 2),
                ));
            }
            4 => return Ok(self.branch(i, a == b)),
            5 => return Ok(self.branch(i, a != b)),
            6 => return Ok(self.branch(i, a as i32 <= 0)),
            7 => return Ok(self.branch(i, a as i32 > 0)),
            8 => {
                self.gpr[rt] = (a as i32)
                    .checked_add(imm as i32)
                    .ok_or(Exception::Overflow)? as u32
            }
            9 => self.gpr[rt] = a.wrapping_add(imm),
            10 => self.gpr[rt] = u32::from((a as i32) < imm as i32),
            11 => self.gpr[rt] = u32::from(a < imm),
            12 => self.gpr[rt] = a & word & 0xffff,
            13 => self.gpr[rt] = a | (word & 0xffff),
            14 => self.gpr[rt] = a ^ (word & 0xffff),
            15 => self.gpr[rt] = word << 16,
            40..=43 | 46 => self.store_memory(bus, i)?,
            _ => return Err(Exception::Reserved),
        }
        Ok(Flow::Next)
    }

    fn special(&mut self, i: Instruction) -> Outcome {
        let Instruction { word, rd, a, b, .. } = i;
        let shift = word >> 6 & 31;
        let func = word & 63;
        match func {
            0 => self.gpr[rd] = b << shift,
            2 => self.gpr[rd] = b >> shift,
            3 => self.gpr[rd] = (b as i32 >> shift) as u32,
            4 => self.gpr[rd] = b.wrapping_shl(a),
            6 => self.gpr[rd] = b.wrapping_shr(a),
            7 => self.gpr[rd] = (b as i32).wrapping_shr(a) as u32,
            8 | 9 => {
                if func == 9 {
                    self.gpr[rd] = self.next.wrapping_add(4);
                }
                return Ok(Flow::Branch(true, a));
            }
            12 => return Err(Exception::Syscall),
            13 => return Err(Exception::Break),
            16 | 18 => {
                let stall = self.muldiv_done.saturating_sub(self.cycles);
                // Beetle forwards HI/LO one cycle early only at this boundary.
                if stall == 1 {
                    self.muldiv_done = self.cycles;
                } else {
                    self.overlap[self.active] =
                        self.overlap[self.active].saturating_sub(stall as u8);
                    self.cycles += stall;
                }
                self.gpr[rd] = if func == 16 { self.hi } else { self.lo };
            }
            17 => self.hi = a,
            19 => self.lo = a,
            24 | 25 => self.multiply(a, b, func == 24),
            26 | 27 => self.divide(a, b, func == 26),
            32 => {
                self.gpr[rd] = (a as i32)
                    .checked_add(b as i32)
                    .ok_or(Exception::Overflow)? as u32
            }
            33 => self.gpr[rd] = a.wrapping_add(b),
            34 => {
                self.gpr[rd] = (a as i32)
                    .checked_sub(b as i32)
                    .ok_or(Exception::Overflow)? as u32
            }
            35 => self.gpr[rd] = a.wrapping_sub(b),
            36 => self.gpr[rd] = a & b,
            37 => self.gpr[rd] = a | b,
            38 => self.gpr[rd] = a ^ b,
            39 => self.gpr[rd] = !(a | b),
            42 => self.gpr[rd] = u32::from((a as i32) < b as i32),
            43 => self.gpr[rd] = u32::from(a < b),
            _ => return Err(Exception::Reserved),
        }
        Ok(Flow::Next)
    }

    fn multiply(&mut self, a: u32, b: u32, signed: bool) {
        let product = if signed {
            (a as i32 as i64 * b as i32 as i64) as u64
        } else {
            u64::from(a) * u64::from(b)
        };
        self.lo = product as u32;
        self.hi = (product >> 32) as u32;
        let magnitude = if signed && (a as i32) < 0 { !a } else { a };
        self.muldiv_done = self.cycles
            + match magnitude.leading_zeros() {
                0..=11 => 14,
                12..=20 => 10,
                _ => 7,
            };
    }

    fn divide(&mut self, a: u32, b: u32, signed: bool) {
        (self.lo, self.hi) = if b == 0 {
            (
                if signed && (a as i32) < 0 {
                    1
                } else {
                    u32::MAX
                },
                a,
            )
        } else if signed {
            let (a, b) = (a as i32, b as i32);
            (a.wrapping_div(b) as u32, a.wrapping_rem(b) as u32)
        } else {
            (a / b, a % b)
        };
        self.muldiv_done = self.cycles + 37;
    }
}
