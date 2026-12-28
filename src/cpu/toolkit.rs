// SPDX-License-Identifier: GPL-2.0-or-later
// Beetle PSX mednafen/psx/cpu_run.h at 0e58788ab10521f18a96c5b0a956589044a7c6c1.
// Copyright (C) 2011-2016 Mednafen Team. See NOTICE-Beetle.
//! What every instruction does, once. [`Direct`] does it now. The recompiler
//! records it instead (see [`super::recompiler`]).
use super::memory::{Access::*, Mem};
use super::{Bus, Cpu, Exception, Flow, HI, LO, Outcome};
use crate::precision::Move;
use alu::*;
use retroflux_cpu::{Word, decoder};
use retroflux_recompiler::Int;

pub(super) mod alu;

/// The pipeline that an instruction runs on.
pub(super) trait Pipeline: Sized {
    type Value: Int;
    type Outcome;

    /// A committed register, not one that is still loading.
    fn read(&self, reg: usize) -> Self::Value;
    /// Change a register after issue.
    fn write(&mut self, reg: usize, value: Self::Value);
    /// Consuming or replacing a register ends its overlap.
    fn end_overlaps<const N: usize>(&mut self, registers: [usize; N]);
    /// Retire the previous load.
    fn commit(&mut self);
    /// Go on to the next instruction.
    fn done(&mut self) -> Self::Outcome;
    /// As `done`, unless `overflow` discards the result.
    fn done_unless_overflow(
        &mut self,
        dst: usize,
        value: Self::Value,
        overflow: <Self::Value as Word>::Flag,
    ) -> Self::Outcome;
    /// The address after the next instruction's, where a call returns to.
    fn return_address(&self) -> u32;
    /// Branch relative to the next instruction, after it.
    fn branch(&mut self, imm: u32, taken: <Self::Value as Word>::Flag) -> Self::Outcome;
    /// Go to an address after the next instruction.
    fn jump(&mut self, target: Self::Value) -> Self::Outcome;
    /// Go to a word within this 256 MiB after the next instruction.
    fn jump_near(&mut self, target: u32) -> Self::Outcome;
    /// Fault before issue.
    fn trap(&mut self, fault: Exception) -> Self::Outcome;
    /// HI and LO will take a while.
    fn start_product(&mut self, source: Self::Value, duration: Duration);
    /// Wait for HI and LO.
    fn wait_product(&mut self);
    fn load_memory(&mut self, mem: Mem, access: super::memory::Access) -> Self::Outcome;
    fn store_memory(&mut self, mem: Mem, access: super::memory::Access) -> Self::Outcome;
    fn system(&mut self, word: u32) -> Self::Outcome;
    fn geometry(&mut self, word: u32) -> Self::Outcome;
    fn absent(&mut self, number: u32, word: u32) -> Self::Outcome;
    fn load_cop(&mut self, number: u32, mem: Mem) -> Self::Outcome;
    fn store_cop(&mut self, number: u32, mem: Mem) -> Self::Outcome;
    /// Called before arithmetic that can copy a vertex.
    #[inline(always)]
    fn follow(&mut self, _word: u32) {}

    // Latch operands before issue. Consuming or replacing a register ends
    // overlap *before* the previous load can install its own latency.
    #[inline(always)]
    fn issue<const N: usize>(&mut self, dependencies: [usize; N]) {
        self.end_overlaps(dependencies);
        self.commit();
    }

    #[inline(always)]
    fn issue_writer<const N: usize>(&mut self, sources: [usize; N], dst: usize) {
        self.end_overlaps([dst]);
        self.issue(sources);
    }

    #[inline(always)]
    fn write_result<const N: usize>(
        &mut self,
        sources: [usize; N],
        dst: usize,
        value: Self::Value,
    ) -> Self::Outcome {
        self.issue_writer(sources, dst);
        self.write(dst, value);
        self.done()
    }

    #[inline(always)]
    fn checked_result<const N: usize>(
        &mut self,
        sources: [usize; N],
        dst: usize,
        (value, overflow): (Self::Value, <Self::Value as Word>::Flag),
    ) -> Self::Outcome {
        self.issue_writer(sources, dst);
        self.done_unless_overflow(dst, value, overflow)
    }

    // Link wins over a pending load to the same register. The branch condition
    // or register target must already be latched when the link aliases a source.
    #[inline(always)]
    fn issue_link<const N: usize>(&mut self, sources: [usize; N], dst: usize) {
        self.issue_writer(sources, dst);
        let link = self.return_address();
        self.write(dst, constant::<Self>(link));
    }

    #[inline(always)]
    fn conditional<const N: usize>(
        &mut self,
        sources: [usize; N],
        imm: u32,
        taken: <Self::Value as Word>::Flag,
    ) -> Self::Outcome {
        self.issue(sources);
        self.branch(imm, taken)
    }

    #[inline(always)]
    fn write_product(
        &mut self,
        sources: [usize; 2],
        (lo, hi): (Self::Value, Self::Value),
        duration: Duration,
    ) -> Self::Outcome {
        let source = self.read(sources[0]);
        self.issue(sources);
        self.write(HI, hi);
        self.write(LO, lo);
        self.start_product(source, duration);
        self.done()
    }

    #[inline(always)]
    fn read_product(&mut self, rd: usize, half: usize) -> Self::Outcome {
        let value = self.read(half);
        self.issue([rd]);
        self.wait_product();
        self.write(rd, value);
        self.done()
    }
}

#[inline(always)]
fn constant<P: Pipeline>(n: u32) -> P::Value {
    <P::Value as Word>::constant(n)
}

// Matching full 32-bit prefix ranges produced a branch chain on arm64.
// Match the six-bit primary selector directly and share the I-type fields.
#[decoder(8)]
#[inline(always)]
pub(super) fn execute<P: Pipeline>(p: &mut P, word: u32) -> P::Outcome {
    let op = (word >> 26) as u8;
    let rs = (word >> 21 & 31) as usize;
    let rt = (word >> 16 & 31) as usize;
    let imm = word as i16 as u32;
    let signed = constant::<P>(imm);
    let bits = constant::<P>(word & 0xffff);
    let zero = constant::<P>(0);
    let mem = Mem {
        rs,
        rt,
        offset: imm,
    };
    match op {
        Special(0x00) => {
            // SLL $zero,$zero,0 has no register dependencies. It still
            // issues the preceding load, including its overlap selector.
            if word == 0 {
                p.issue([]);
                return p.done();
            }
            let rd = (word >> 11 & 31) as usize;
            let shift = word >> 6 & 31;
            p.follow(word);
            special(p, (word & 63) as u8, rs, rt, rd, shift)
        }
        // Every REGIMM selector branches by its low bit. Only 16/17 link,
        // including when the condition is false.
        Regimm(0x01) => {
            let negative = p.read(rs).high_bit();
            let taken = if rt & 1 != 0 { !negative } else { negative };
            if matches!(rt, 16 | 17) {
                p.issue_link([rs], 31);
            } else {
                p.issue([rs]);
            }
            p.branch(imm, taken)
        }
        Jump("0000001 link:bool") => {
            let target = word & 0x03ff_ffff;
            if link {
                p.issue_link([], 31);
            } else {
                p.issue([]);
            }
            p.jump_near(target)
        }
        Beq(0x04) => p.conditional([rs, rt], imm, p.read(rs).equals(p.read(rt))),
        Bne(0x05) => p.conditional([rs, rt], imm, !p.read(rs).equals(p.read(rt))),
        Blez(0x06) => p.conditional([rs], imm, !zero.less_signed(p.read(rs))),
        Bgtz(0x07) => p.conditional([rs], imm, zero.less_signed(p.read(rs))),
        Addi(0x08) => p.checked_result([rs], rt, add(p.read(rs), signed)),
        Addiu(0x09) => p.write_result([rs], rt, addu(p.read(rs), signed)),
        // Both comparisons sign-extend the immediate, even SLTIU.
        Slti(0x0a) => p.write_result([rs], rt, slt(p.read(rs), signed)),
        Sltiu(0x0b) => p.write_result([rs], rt, sltu(p.read(rs), signed)),
        Andi(0x0c) => p.write_result([rs], rt, p.read(rs) & bits),
        Ori(0x0d) => p.write_result([rs], rt, p.read(rs) | bits),
        Xori(0x0e) => p.write_result([rs], rt, p.read(rs) ^ bits),
        Lui(0x0f) => p.write_result([], rt, bits.wrapping_shl(16)),
        Cop0(0x10) => p.system(word),
        Cop1(0x11) => p.absent(1, word),
        Cop2(0x12) => p.geometry(word),
        Cop3(0x13) => p.absent(3, word),
        Lb(0x20) => p.load_memory(mem, SignedByte),
        Lh(0x21) => p.load_memory(mem, SignedHalf),
        Lwl(0x22) => p.load_memory(mem, Left),
        Lw(0x23) => p.load_memory(mem, Full),
        Lbu(0x24) => p.load_memory(mem, Byte),
        Lhu(0x25) => p.load_memory(mem, Half),
        Lwr(0x26) => p.load_memory(mem, Right),
        Sb(0x28) => p.store_memory(mem, Byte),
        Sh(0x29) => p.store_memory(mem, Half),
        Swl(0x2a) => p.store_memory(mem, Left),
        Sw(0x2b) => p.store_memory(mem, Full),
        Swr(0x2e) => p.store_memory(mem, Right),
        Lwc("001100 cop:u2") => p.load_cop(cop, mem),
        Swc("001110 cop:u2") => p.store_cop(cop, mem),
        _ => p.trap(Exception::Reserved),
    }
}

#[decoder(8)]
#[inline(always)]
fn special<P: Pipeline>(
    p: &mut P,
    function: u8,
    rs: usize,
    rt: usize,
    rd: usize,
    shift: u32,
) -> P::Outcome {
    let (a, b) = (p.read(rs), p.read(rt));
    let both = [rs, rt];
    let fixed = constant::<P>(shift);
    match function {
        Sll(0x00) => p.write_result([rt], rd, sll(b, fixed)),
        Srl(0x02) => p.write_result([rt], rd, srl(b, fixed)),
        Sra(0x03) => p.write_result([rt], rd, sra(b, fixed)),
        Sllv(0x04) => p.write_result(both, rd, sll(b, a)),
        Srlv(0x06) => p.write_result(both, rd, srl(b, a)),
        Srav(0x07) => p.write_result(both, rd, sra(b, a)),
        JumpRegister("0000100 link:bool") => {
            if link {
                p.issue_link([rs], rd);
            } else {
                // Beetle tracks rd as a dependency even for JR.
                p.issue([rs, rd]);
            }
            p.jump(a)
        }
        Syscall(0x0c) => p.trap(Exception::Syscall),
        Break(0x0d) => p.trap(Exception::Break),
        Mfhi(0x10) => p.read_product(rd, HI),
        Mthi(0x11) => {
            p.issue([rs]);
            p.write(HI, a);
            p.done()
        }
        Mflo(0x12) => p.read_product(rd, LO),
        Mtlo(0x13) => {
            p.issue([rs]);
            p.write(LO, a);
            p.done()
        }
        Mult("0001100 unsigned:bool") => {
            p.write_product(both, multiply(a, b, unsigned), Duration::multiply(unsigned))
        }
        Div("0001101 unsigned:bool") => {
            p.write_product(both, divide(a, b, unsigned), Duration::Divide)
        }
        Add(0x20) => p.checked_result(both, rd, add(a, b)),
        Addu(0x21) => p.write_result(both, rd, addu(a, b)),
        Sub(0x22) => p.checked_result(both, rd, sub(a, b)),
        Subu(0x23) => p.write_result(both, rd, subu(a, b)),
        And(0x24) => p.write_result(both, rd, a & b),
        Or(0x25) => p.write_result(both, rd, a | b),
        Xor(0x26) => p.write_result(both, rd, a ^ b),
        Nor(0x27) => p.write_result(both, rd, (a | b).not()),
        Slt(0x2a) => p.write_result(both, rd, slt(a, b)),
        Sltu(0x2b) => p.write_result(both, rd, sltu(a, b)),
        _ => p.trap(Exception::Reserved),
    }
}

/// Runs instructions on the machine itself.
struct Direct<'a, B> {
    cpu: &'a mut Cpu,
    bus: &'a mut B,
}

impl Cpu {
    #[inline(always)]
    pub(super) fn execute<B: Bus>(&mut self, bus: &mut B, word: u32) -> Outcome {
        execute(&mut Direct { cpu: self, bus }, word)
    }
}

impl<B: Bus> Pipeline for Direct<'_, B> {
    type Value = u32;
    type Outcome = Outcome;

    #[inline(always)]
    fn read(&self, reg: usize) -> u32 {
        self.cpu.registers.gpr[reg]
    }
    #[inline(always)]
    fn write(&mut self, reg: usize, value: u32) {
        self.cpu.registers.gpr[reg] = value;
    }
    #[inline(always)]
    fn end_overlaps<const N: usize>(&mut self, registers: [usize; N]) {
        self.cpu.end_overlaps(registers);
    }
    #[inline(always)]
    fn commit(&mut self) {
        self.cpu.commit_load(None);
    }
    #[inline(always)]
    fn done(&mut self) -> Outcome {
        Ok(Flow::Next)
    }
    #[inline(always)]
    fn done_unless_overflow(&mut self, dst: usize, value: u32, overflow: bool) -> Outcome {
        if overflow {
            return Err(Exception::Overflow);
        }
        self.cpu.registers.gpr[dst] = value;
        Ok(Flow::Next)
    }
    #[inline(always)]
    fn return_address(&self) -> u32 {
        self.cpu.next.wrapping_add(4)
    }
    #[inline(always)]
    fn branch(&mut self, imm: u32, taken: bool) -> Outcome {
        Ok(self.cpu.branch(imm, taken))
    }
    #[inline(always)]
    fn jump(&mut self, target: u32) -> Outcome {
        Ok(Flow::Taken(target))
    }
    #[inline(always)]
    fn jump_near(&mut self, target: u32) -> Outcome {
        Ok(Flow::Taken((self.cpu.next & 0xf000_0000) | (target << 2)))
    }
    #[inline(always)]
    fn trap(&mut self, fault: Exception) -> Outcome {
        self.cpu.trap(fault)
    }
    #[inline(always)]
    fn start_product(&mut self, source: u32, duration: Duration) {
        self.cpu.muldiv_done = self.cpu.cycles + duration.cycles(source);
    }
    #[inline(always)]
    fn wait_product(&mut self) {
        let cpu = &mut *self.cpu;
        let stall = cpu.muldiv_done.saturating_sub(cpu.cycles);
        // Beetle forwards HI/LO one cycle early only at this boundary.
        if stall == 1 {
            cpu.muldiv_done = cpu.cycles;
        } else {
            let overlap = cpu.active_overlap();
            *overlap = overlap.saturating_sub(stall as u8);
            cpu.cycles += stall;
        }
    }
    #[inline(always)]
    fn load_memory(&mut self, mem: Mem, access: super::memory::Access) -> Outcome {
        self.cpu.load_memory(self.bus, mem, access)
    }
    #[inline(always)]
    fn store_memory(&mut self, mem: Mem, access: super::memory::Access) -> Outcome {
        self.cpu.store_memory(self.bus, mem, access)
    }
    #[inline(always)]
    fn system(&mut self, word: u32) -> Outcome {
        self.cpu.system(self.bus, word)
    }
    #[inline(always)]
    fn geometry(&mut self, word: u32) -> Outcome {
        self.cpu.cop2(self.bus, word)
    }
    #[inline(always)]
    fn absent(&mut self, number: u32, word: u32) -> Outcome {
        self.cpu.cop13(number, word)
    }
    #[inline(always)]
    fn load_cop(&mut self, number: u32, mem: Mem) -> Outcome {
        self.cpu.load_cop(self.bus, number, mem)
    }
    #[inline(always)]
    fn store_cop(&mut self, number: u32, mem: Mem) -> Outcome {
        self.cpu.store_cop(self.bus, number, mem)
    }

    #[inline(always)]
    fn follow(&mut self, word: u32) {
        let rs = (word >> 21 & 31) as usize;
        let rt = (word >> 16 & 31) as usize;
        let rd = (word >> 11 & 31) as usize;
        let shift = word >> 6 & 31;
        // ADDU and OR with $zero are how programs copy a register. AND
        // and OR can also change flags beside a vertex.
        // Other results keep the register's tag, which only counts if
        // the word is the same. Some games compute a vertex they had.
        if B::TRACKS_VERTICES {
            match word & 63 {
                0x00 if shift != 0 => {
                    self.bus
                        .follow_vertex(Move::ShiftLeft(self.cpu.source(rt), rd, shift));
                }
                0x24 => {
                    self.bus
                        .follow_vertex(Move::And(self.cpu.source(rs), self.cpu.source(rt), rd));
                }
                0x25 => {
                    self.bus
                        .follow_vertex(Move::Or(self.cpu.source(rs), self.cpu.source(rt), rd));
                }
                0x03 if shift != 0 => {
                    self.bus
                        .follow_vertex(Move::ShiftRight(self.cpu.source(rt), rd, shift));
                }
                0x21 if rs == 0 || rt == 0 => {
                    self.bus
                        .follow_vertex(Move::Copy(self.cpu.source(rs | rt), rd));
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests;
