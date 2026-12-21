// SPDX-License-Identifier: GPL-2.0-or-later
// Beetle PSX mednafen/psx/cpu_run.h at 0e58788ab10521f18a96c5b0a956589044a7c6c1.
// Copyright (C) 2011-2016 Mednafen Team. See NOTICE-Beetle.
use super::memory::Access::*;
use super::{Bus, Cpu, Exception, Flow, Outcome};
use retroflux_cpu::{Word, decoder};

// Keep the arithmetic independent of issue so test expressions can rebind
// operands without recording any pipeline or bus effects.
fn add<W: Word>(a: W, b: W) -> (W, W::Flag) {
    a.overflowing_signed_add(b)
}

fn addu<W: Word>(a: W, b: W) -> W {
    a.wrapping_add(b)
}

fn subu<W: Word>(a: W, b: W) -> W {
    a.wrapping_sub(b)
}

fn sll<W: Word>(value: W, shift: u32) -> W {
    value.wrapping_shl(shift)
}

impl Cpu {
    // Latch operands before issue. Consuming or replacing a register ends
    // overlap *before* the previous load can install its own latency.
    fn issue<const N: usize>(&mut self, dependencies: [usize; N]) {
        for reg in dependencies {
            self.end_overlap(reg);
        }
        self.commit_load(None);
    }

    fn write_result<const N: usize>(
        &mut self,
        sources: [usize; N],
        dst: usize,
        value: u32,
    ) -> Outcome {
        self.checked_result(sources, dst, (value, false))
    }

    fn checked_result<const N: usize>(
        &mut self,
        sources: [usize; N],
        dst: usize,
        (value, overflow): (u32, bool),
    ) -> Outcome {
        self.end_overlap(dst);
        self.issue(sources);
        if overflow {
            return Err(Exception::Overflow);
        }
        self.gpr[dst] = value;
        Ok(Flow::Next)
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
    pub(super) fn execute(&mut self, bus: &mut impl Bus, word: u32) -> Outcome {
        let op = (word >> 26) as u8;
        let rs = (word >> 21 & 31) as usize;
        let rt = (word >> 16 & 31) as usize;
        let imm = word as i16 as u32;
        let bits = word & 0xffff;
        match op {
            Special(0x00) => {
                let rd = (word >> 11 & 31) as usize;
                let shift = word >> 6 & 31;
                self.special((word & 63) as u8, rs, rt, rd, shift)
            }
            // Every REGIMM selector branches by its low bit. Only 16/17 link,
            // including when the condition is false.
            Regimm(0x01) => {
                let taken = ((self.gpr[rs] as i32) < 0) != (rt & 1 != 0);
                if matches!(rt, 16 | 17) {
                    self.issue([rs, 31]);
                    self.gpr[31] = self.next.wrapping_add(4);
                } else {
                    self.issue([rs]);
                }
                Ok(self.branch(imm, taken))
            }
            Jump("0000001 link:bool") => {
                let target = word & 0x03ff_ffff;
                if link {
                    self.issue([31]);
                    self.gpr[31] = self.next.wrapping_add(4);
                } else {
                    self.issue([]);
                }
                Ok(Flow::Branch(
                    true,
                    (self.next & 0xf000_0000) | (target << 2),
                ))
            }
            Beq(0x04) => self.conditional([rs, rt], imm, self.gpr[rs] == self.gpr[rt]),
            Bne(0x05) => self.conditional([rs, rt], imm, self.gpr[rs] != self.gpr[rt]),
            Blez(0x06) => self.conditional([rs], imm, self.gpr[rs] as i32 <= 0),
            Bgtz(0x07) => self.conditional([rs], imm, self.gpr[rs] as i32 > 0),
            Addi(0x08) => self.checked_result([rs], rt, add(self.gpr[rs], imm)),
            Addiu(0x09) => self.write_result([rs], rt, addu(self.gpr[rs], imm)),
            Slti(0x0a) => {
                self.write_result([rs], rt, u32::from((self.gpr[rs] as i32) < imm as i32))
            }
            Sltiu(0x0b) => self.write_result([rs], rt, u32::from(self.gpr[rs] < imm)),
            Andi(0x0c) => self.write_result([rs], rt, self.gpr[rs] & bits),
            Ori(0x0d) => self.write_result([rs], rt, self.gpr[rs] | bits),
            Xori(0x0e) => self.write_result([rs], rt, self.gpr[rs] ^ bits),
            Lui(0x0f) => self.write_result([], rt, bits << 16),
            Cop0(0x10) => self.system(word),
            Cop1(0x11) => self.cop13(1, word),
            Cop2(0x12) => self.cop2(word),
            Cop3(0x13) => self.cop13(3, word),
            Lb(0x20) => self.load_memory(bus, rs, rt, imm, Byte, true),
            Lh(0x21) => self.load_memory(bus, rs, rt, imm, Half, true),
            Lwl(0x22) => self.load_memory(bus, rs, rt, imm, Left, false),
            Lw(0x23) => self.load_memory(bus, rs, rt, imm, Full, false),
            Lbu(0x24) => self.load_memory(bus, rs, rt, imm, Byte, false),
            Lhu(0x25) => self.load_memory(bus, rs, rt, imm, Half, false),
            Lwr(0x26) => self.load_memory(bus, rs, rt, imm, Right, false),
            Sb(0x28) => self.store_memory(bus, rs, rt, imm, Byte),
            Sh(0x29) => self.store_memory(bus, rs, rt, imm, Half),
            Swl(0x2a) => self.store_memory(bus, rs, rt, imm, Left),
            Sw(0x2b) => self.store_memory(bus, rs, rt, imm, Full),
            Swr(0x2e) => self.store_memory(bus, rs, rt, imm, Right),
            Lwc("001100 cop:u2") => self.load_cop(bus, cop, rt, self.gpr[rs].wrapping_add(imm)),
            Swc("001110 cop:u2") => self.store_cop(bus, cop, rt, self.gpr[rs].wrapping_add(imm)),
            _ => self.trap(Exception::Reserved),
        }
    }

    fn trap(&mut self, fault: Exception) -> Outcome {
        self.commit_load(None);
        Err(fault)
    }

    #[decoder(8)]
    fn special(&mut self, function: u8, rs: usize, rt: usize, rd: usize, shift: u32) -> Outcome {
        let (a, b) = (self.gpr[rs], self.gpr[rt]);
        let both = [rs, rt];
        match function {
            Sll(0x00) => self.write_result([rt], rd, sll(b, shift)),
            Srl(0x02) => self.write_result([rt], rd, b >> shift),
            Sra(0x03) => self.write_result([rt], rd, (b as i32 >> shift) as u32),
            Sllv(0x04) => self.write_result(both, rd, b.wrapping_shl(a)),
            Srlv(0x06) => self.write_result(both, rd, b.wrapping_shr(a)),
            Srav(0x07) => self.write_result(both, rd, (b as i32).wrapping_shr(a) as u32),
            JumpRegister("0000100 link:bool") => {
                self.issue([rs, rd]);
                if link {
                    self.gpr[rd] = self.next.wrapping_add(4);
                }
                Ok(Flow::Branch(true, a))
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
            Mult("0001100 unsigned:bool") => {
                self.issue(both);
                self.multiply(a, b, !unsigned);
                Ok(Flow::Next)
            }
            Div("0001101 unsigned:bool") => {
                self.issue(both);
                self.divide(a, b, !unsigned);
                Ok(Flow::Next)
            }
            Add(0x20) => self.checked_result(both, rd, add(a, b)),
            Addu(0x21) => self.write_result(both, rd, addu(a, b)),
            Sub(0x22) => {
                let (value, overflow) = (a as i32).overflowing_sub(b as i32);
                self.checked_result(both, rd, (value as u32, overflow))
            }
            Subu(0x23) => self.write_result(both, rd, subu(a, b)),
            And(0x24) => self.write_result(both, rd, a & b),
            Or(0x25) => self.write_result(both, rd, a | b),
            Xor(0x26) => self.write_result(both, rd, a ^ b),
            Nor(0x27) => self.write_result(both, rd, !(a | b)),
            Slt(0x2a) => self.write_result(both, rd, u32::from((a as i32) < b as i32)),
            Sltu(0x2b) => self.write_result(both, rd, u32::from(a < b)),
            _ => self.trap(Exception::Reserved),
        }
    }

    fn read_product(&mut self, rd: usize, value: u32) -> Outcome {
        self.issue([rd]);
        let stall = self.muldiv_done.saturating_sub(self.cycles);
        // Beetle forwards HI/LO one cycle early only at this boundary.
        if stall == 1 {
            self.muldiv_done = self.cycles;
        } else {
            self.overlap[self.active] = self.overlap[self.active].saturating_sub(stall as u8);
            self.cycles += stall;
        }
        self.gpr[rd] = value;
        Ok(Flow::Next)
    }
}

#[cfg(test)]
mod tests;
