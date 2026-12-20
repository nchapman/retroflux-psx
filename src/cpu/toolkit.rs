// SPDX-License-Identifier: GPL-2.0-or-later
// Beetle PSX mednafen/psx/cpu_run.h at 0e58788ab10521f18a96c5b0a956589044a7c6c1.
// Copyright (C) 2011-2016 Mednafen Team. See NOTICE-Beetle.
use super::{Cpu, Exception, Flow, Outcome};

impl Cpu {
    // None leaves the fetched word and pipeline untouched for stock execution.
    #[inline(always)]
    #[retroflux_cpu::decoder(32)]
    pub(super) fn toolkit(&mut self, word: u32) -> Option<Outcome> {
        match word {
            Add("000000 rs:r5 rt:r5 rd:r5 ..... 100000") => {
                Some(self.alu(rd, [rs, rt], |[a, b]| {
                    (a as i32)
                        .checked_add(b as i32)
                        .map(|v| v as u32)
                        .ok_or(Exception::Overflow)
                }))
            }
            Addu("000000 rs:r5 rt:r5 rd:r5 ..... 100001") => {
                Some(self.alu(rd, [rs, rt], |[a, b]| Ok(a.wrapping_add(b))))
            }
            Addiu("001001 rs:r5 rt:r5 imm:s16") => {
                Some(self.alu(rt, [rs], |[a]| Ok(a.wrapping_add(imm))))
            }
            Sll("000000 ..... rt:r5 rd:r5 shift:u5 000000") => {
                Some(self.alu(rd, [rt], |[b]| Ok(b << shift)))
            }
            _ => None,
        }
    }

    // Both reads and replacement end overlap. Latch before writeback, even
    // when a source aliases the destination or ADD raises overflow.
    fn alu<const N: usize>(
        &mut self,
        dst: usize,
        src: [usize; N],
        compute: impl FnOnce([u32; N]) -> Result<u32, Exception>,
    ) -> Outcome {
        for reg in src.into_iter().chain([dst]) {
            if reg != 0 {
                self.overlap[reg] = 0;
            }
        }
        let operands = src.map(|reg| self.gpr[reg]);
        self.commit_load(None);
        self.gpr[dst] = compute(operands)?;
        Ok(Flow::Next)
    }
}

#[cfg(test)]
mod tests;
