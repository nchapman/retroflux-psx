// SPDX-License-Identifier: GPL-2.0-or-later
// Beetle PSX mednafen/psx/cpu_run.h at 0e58788ab10521f18a96c5b0a956589044a7c6c1.
// Copyright (C) 2011-2016 Mednafen Team. See NOTICE-Beetle.
use super::memory::{Access::*, Mem};
use super::{Bus, Cpu, Exception, Flow, Outcome};
use crate::precision::Move;
use alu::*;
use retroflux_cpu::decoder;

mod alu;

impl Cpu {
    // Latch operands before issue. Consuming or replacing a register ends
    // overlap *before* the previous load can install its own latency.
    #[inline(always)]
    fn issue<const N: usize>(&mut self, dependencies: [usize; N]) {
        for reg in dependencies {
            self.end_overlap(reg);
        }
        self.commit_load(None);
    }

    #[inline(always)]
    fn issue_writer<const N: usize>(&mut self, sources: [usize; N], dst: usize) {
        self.end_overlap(dst);
        self.issue(sources);
    }

    #[inline(always)]
    fn write_result<const N: usize>(
        &mut self,
        sources: [usize; N],
        dst: usize,
        value: u32,
    ) -> Outcome {
        self.issue_writer(sources, dst);
        self.gpr[dst] = value;
        Ok(Flow::Next)
    }

    fn checked_result<const N: usize>(
        &mut self,
        sources: [usize; N],
        dst: usize,
        (value, overflow): (u32, bool),
    ) -> Outcome {
        self.issue_writer(sources, dst);
        if overflow {
            return Err(Exception::Overflow);
        }
        self.gpr[dst] = value;
        Ok(Flow::Next)
    }

    // Link wins over a pending load to the same register. The branch condition
    // or register target must already be latched when the link aliases a source.
    fn issue_link<const N: usize>(&mut self, sources: [usize; N], dst: usize) {
        self.issue_writer(sources, dst);
        self.gpr[dst] = self.next.wrapping_add(4);
    }

    fn conditional<const N: usize>(
        &mut self,
        sources: [usize; N],
        imm: u32,
        taken: bool,
    ) -> Outcome {
        self.issue(sources);
        Ok(self.branch(imm, taken))
    }

    // Matching full 32-bit prefix ranges produced a branch chain on arm64.
    // Match the six-bit primary selector directly and share the I-type fields.
    #[decoder(8)]
    #[inline(always)]
    pub(super) fn execute<B: Bus>(&mut self, bus: &mut B, word: u32) -> Outcome {
        let op = (word >> 26) as u8;
        let rs = (word >> 21 & 31) as usize;
        let rt = (word >> 16 & 31) as usize;
        let imm = word as i16 as u32;
        let bits = word & 0xffff;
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
                    self.issue([]);
                    return Ok(Flow::Next);
                }
                let rd = (word >> 11 & 31) as usize;
                let shift = word >> 6 & 31;
                // ADDU and OR with $zero are how programs copy a register. AND
                // and OR can also change flags beside a vertex.
                // Other results keep the register's tag, which only counts if
                // the word is the same. Some games compute a vertex they had.
                if B::TRACKS_VERTICES {
                    match word & 63 {
                        0x00 if shift != 0 => {
                            bus.follow_vertex(Move::ShiftLeft(self.source(rt), rd, shift));
                        }
                        0x24 => {
                            bus.follow_vertex(Move::And(self.source(rs), self.source(rt), rd));
                        }
                        0x25 => {
                            bus.follow_vertex(Move::Or(self.source(rs), self.source(rt), rd));
                        }
                        0x03 if shift != 0 => {
                            bus.follow_vertex(Move::ShiftRight(self.source(rt), rd, shift));
                        }
                        0x21 if rs == 0 || rt == 0 => {
                            bus.follow_vertex(Move::Copy(self.source(rs | rt), rd));
                        }
                        _ => {}
                    }
                }
                self.special((word & 63) as u8, rs, rt, rd, shift)
            }
            // Every REGIMM selector branches by its low bit. Only 16/17 link,
            // including when the condition is false.
            Regimm(0x01) => {
                let taken = ((self.gpr[rs] as i32) < 0) != (rt & 1 != 0);
                if matches!(rt, 16 | 17) {
                    self.issue_link([rs], 31);
                } else {
                    self.issue([rs]);
                }
                Ok(self.branch(imm, taken))
            }
            Jump("0000001 link:bool") => {
                let target = word & 0x03ff_ffff;
                if link {
                    self.issue_link([], 31);
                } else {
                    self.issue([]);
                }
                Ok(Flow::Taken((self.next & 0xf000_0000) | (target << 2)))
            }
            Beq(0x04) => self.conditional([rs, rt], imm, self.gpr[rs] == self.gpr[rt]),
            Bne(0x05) => self.conditional([rs, rt], imm, self.gpr[rs] != self.gpr[rt]),
            Blez(0x06) => self.conditional([rs], imm, self.gpr[rs] as i32 <= 0),
            Bgtz(0x07) => self.conditional([rs], imm, self.gpr[rs] as i32 > 0),
            Addi(0x08) => self.checked_result([rs], rt, add(self.gpr[rs], imm)),
            Addiu(0x09) => self.write_result([rs], rt, addu(self.gpr[rs], imm)),
            // Both comparisons sign-extend the immediate, even SLTIU.
            Slti(0x0a) => self.write_result([rs], rt, slt(self.gpr[rs], imm)),
            Sltiu(0x0b) => self.write_result([rs], rt, sltu(self.gpr[rs], imm)),
            Andi(0x0c) => self.write_result([rs], rt, self.gpr[rs] & bits),
            Ori(0x0d) => self.write_result([rs], rt, self.gpr[rs] | bits),
            Xori(0x0e) => self.write_result([rs], rt, self.gpr[rs] ^ bits),
            Lui(0x0f) => self.write_result([], rt, bits << 16),
            Cop0(0x10) => self.system(bus, word),
            Cop1(0x11) => self.cop13(1, word),
            Cop2(0x12) => self.cop2(bus, word),
            Cop3(0x13) => self.cop13(3, word),
            Lb(0x20) => self.load_memory(bus, mem, SignedByte),
            Lh(0x21) => self.load_memory(bus, mem, SignedHalf),
            Lwl(0x22) => self.load_memory(bus, mem, Left),
            Lw(0x23) => self.load_memory(bus, mem, Full),
            Lbu(0x24) => self.load_memory(bus, mem, Byte),
            Lhu(0x25) => self.load_memory(bus, mem, Half),
            Lwr(0x26) => self.load_memory(bus, mem, Right),
            Sb(0x28) => self.store_memory(bus, mem, Byte),
            Sh(0x29) => self.store_memory(bus, mem, Half),
            Swl(0x2a) => self.store_memory(bus, mem, Left),
            Sw(0x2b) => self.store_memory(bus, mem, Full),
            Swr(0x2e) => self.store_memory(bus, mem, Right),
            Lwc("001100 cop:u2") => self.load_cop(bus, cop, mem),
            Swc("001110 cop:u2") => self.store_cop(bus, cop, mem),
            _ => self.trap(Exception::Reserved),
        }
    }

    #[decoder(8)]
    #[inline(always)]
    fn special(&mut self, function: u8, rs: usize, rt: usize, rd: usize, shift: u32) -> Outcome {
        let (a, b) = (self.gpr[rs], self.gpr[rt]);
        let both = [rs, rt];
        match function {
            Sll(0x00) => self.write_result([rt], rd, sll(b, shift)),
            Srl(0x02) => self.write_result([rt], rd, srl(b, shift)),
            Sra(0x03) => self.write_result([rt], rd, sra(b, shift)),
            Sllv(0x04) => self.write_result(both, rd, sll(b, a)),
            Srlv(0x06) => self.write_result(both, rd, srl(b, a)),
            Srav(0x07) => self.write_result(both, rd, sra(b, a)),
            JumpRegister("0000100 link:bool") => {
                if link {
                    self.issue_link([rs], rd);
                } else {
                    // Beetle tracks rd as a dependency even for JR.
                    self.issue([rs, rd]);
                }
                Ok(Flow::Taken(a))
            }
            Syscall(0x0c) => self.trap(Exception::Syscall),
            Break(0x0d) => self.trap(Exception::Break),
            Mfhi(0x10) => self.read_product(rd, self.hi),
            Mthi(0x11) => {
                self.issue([rs]);
                self.hi = a;
                Ok(Flow::Next)
            }
            Mflo(0x12) => self.read_product(rd, self.lo),
            Mtlo(0x13) => {
                self.issue([rs]);
                self.lo = a;
                Ok(Flow::Next)
            }
            Mult("0001100 unsigned:bool") => self.write_hilo(both, multiply(a, b, unsigned)),
            Div("0001101 unsigned:bool") => self.write_hilo(both, divide(a, b, unsigned)),
            Add(0x20) => self.checked_result(both, rd, add(a, b)),
            Addu(0x21) => self.write_result(both, rd, addu(a, b)),
            Sub(0x22) => self.checked_result(both, rd, sub(a, b)),
            Subu(0x23) => self.write_result(both, rd, subu(a, b)),
            And(0x24) => self.write_result(both, rd, a & b),
            Or(0x25) => self.write_result(both, rd, a | b),
            Xor(0x26) => self.write_result(both, rd, a ^ b),
            Nor(0x27) => self.write_result(both, rd, !(a | b)),
            Slt(0x2a) => self.write_result(both, rd, slt(a, b)),
            Sltu(0x2b) => self.write_result(both, rd, sltu(a, b)),
            _ => self.trap(Exception::Reserved),
        }
    }

    fn write_hilo(&mut self, sources: [usize; 2], result: HiLo) -> Outcome {
        self.issue(sources);
        self.hi = result.hi;
        self.lo = result.lo;
        self.muldiv_done = self.cycles + result.latency;
        Ok(Flow::Next)
    }

    fn read_product(&mut self, rd: usize, value: u32) -> Outcome {
        self.issue([rd]);
        let stall = self.muldiv_done.saturating_sub(self.cycles);
        // Beetle forwards HI/LO one cycle early only at this boundary.
        if stall == 1 {
            self.muldiv_done = self.cycles;
        } else {
            let overlap = self.active_overlap();
            *overlap = overlap.saturating_sub(stall as u8);
            self.cycles += stall;
        }
        self.gpr[rd] = value;
        Ok(Flow::Next)
    }
}

#[cfg(test)]
mod tests;
