// SPDX-License-Identifier: GPL-2.0-or-later
use super::{CAUSE, Cache, Cpu, Gte, HI, LO, Load, Registers, SLOTS, SR};
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

// Register zero is a real delayed-load destination, including for timing.
const NO_LOAD: u8 = 32;
const MAX_LATENCY: u8 = 200 + 36 + 2; // DMA contention + SPU word + load tail

impl State for Cpu {
    const SIZE: usize = 2 * u32::SIZE + u8::SIZE // PC pair and branch slot
        + <[u32; 32]>::SIZE + <[u32; 16]>::SIZE + 2 * u32::SIZE
        + 3 * u64::SIZE + u8::SIZE // clocks and DMA steal
        + 2 * u8::SIZE + u32::SIZE // delayed load
        + <[u8; 32]>::SIZE + u8::SIZE
        + Gte::SIZE + Cache::SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.pc)?;
        w.write(&self.next)?;
        w.write(&self.delay_taken.map_or(0, |taken| 1 + u8::from(taken)))?;
        for register in &self.registers.gpr[..32] {
            w.write(register)?;
        }
        w.write(&self.cop0)?;
        w.write(&self.registers.gpr[HI])?;
        w.write(&self.registers.gpr[LO])?;
        w.write(&self.cycles)?;
        w.write(&self.muldiv_done)?;
        w.write(&self.gte_done)?;
        w.write(&self.dma_steal)?;
        w.write(&self.load.map_or(NO_LOAD, |ld| ld.reg as u8))?;
        w.write(&self.load.map_or(0, |ld| ld.value))?;
        w.write(&self.load.map_or(0, |ld| ld.latency))?;
        w.write(&self.overlap)?;
        w.write(&(self.active as u8))?;
        w.write(&self.registers.gte)?;
        w.write(&self.cache)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let offset = r.position();
        let mut cpu = Self {
            pc: r.read()?,
            next: r.read()?,
            delay_taken: match r.read::<u8>()? {
                0 => None,
                1 => Some(false),
                2 => Some(true),
                value => {
                    return Err(Error::new(
                        r.position() - 1,
                        Kind::Invalid {
                            field: "branch slot",
                            value,
                        },
                    ));
                }
            },
            registers: Registers {
                gpr: read_registers(r)?,
                ..Registers::default()
            },
            cop0: r.read()?,
            ..Self::default()
        };
        cpu.registers.gpr[HI] = r.read()?;
        cpu.registers.gpr[LO] = r.read()?;
        cpu = Self {
            cycles: r.read()?,
            muldiv_done: r.read()?,
            gte_done: r.read()?,
            dma_steal: r.read()?,
            load: read_load(r)?,
            overlap: r.read()?,
            active: usize::from(r.read::<u8>()?),
            ..cpu
        };
        cpu.registers.gte = r.read()?;
        cpu.cache = r.read()?;
        cpu.validate(offset)?;
        Ok(cpu)
    }
}

fn read_registers(r: &mut Reader<'_>) -> Result<[u32; SLOTS]> {
    let mut gpr = [0; SLOTS];
    for register in &mut gpr[..32] {
        *register = r.read()?;
    }
    Ok(gpr)
}

fn read_load(r: &mut Reader<'_>) -> Result<Option<Load>> {
    let offset = r.position();
    let reg = r.read::<u8>()?;
    let value = r.read()?;
    let latency = r.read()?;
    match reg {
        0..=31 if latency <= MAX_LATENCY => Ok(Some(Load {
            reg: usize::from(reg),
            value,
            latency,
        })),
        NO_LOAD if value == 0 && latency == 0 => Ok(None),
        _ => Err(Error::new(offset, Kind::Invariant("invalid delayed load"))),
    }
}

impl Cpu {
    fn validate(&self, offset: usize) -> Result<()> {
        let invalid = |message| Error::new(offset, Kind::Invariant(message));
        // A JR can leave a misaligned target pending until the next fetch.
        if self.delay_taken != Some(true) && self.next != self.pc.wrapping_add(4) {
            return Err(invalid("nonsequential PC without taken branch"));
        }
        if self.delay_taken.is_some() && self.load.is_some() {
            return Err(invalid("simultaneous branch and load issue"));
        }
        // CAUSE.BT is only set alongside the branch-delay exception bit.
        let cause = self.cop0[CAUSE];
        if self.registers.gpr[0] != 0
            || self.cop0[15] != 2
            || [0, 1, 2, 4, 10].iter().any(|&i| self.cop0[i] != 0)
            || self.cop0[7] & !0xff80_003f != 0
            || self.cop0[SR] & 0x0d80_00c0 != 0
            || cause & !0xf000_077c != 0
            || !matches!((cause >> 2) & 31, 0 | 4 | 5 | 8..=12)
            || cause >> 30 == 1
        {
            return Err(invalid("invalid CPU register bits"));
        }
        if self.active >= 32
            || self.dma_steal > 200
            || self.overlap.iter().any(|&n| n > MAX_LATENCY)
        {
            return Err(invalid("invalid read overlap or DMA contention"));
        }
        // Leave arithmetic headroom for scheduler deadlines. Expired issue
        // times persist; only future distances are bounded (DIV and NCDT).
        if self.cycles > i64::MAX as u64
            || self.muldiv_done.saturating_sub(self.cycles) > 37
            || self.gte_done.saturating_sub(self.cycles) > 43
        {
            return Err(invalid("invalid CPU clock or completion time"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::Bus;
    use retroflux_state::{decode, encode};

    struct Ram([u32; 4]);

    impl Bus for Ram {
        fn read(&mut self, address: u32, width: u32) -> u32 {
            assert_eq!(width, 4);
            self.0[address as usize / 4]
        }

        fn write(&mut self, _: u32, _: u32, _: u32) {
            panic!("unexpected store");
        }
    }

    fn save(cpu: &Cpu) -> Vec<u8> {
        let mut bytes = vec![0; Cpu::SIZE];
        encode(cpu, &mut bytes).unwrap();
        bytes
    }

    #[test]
    fn resumes_load_branch_and_overlap_from_stale_partial_line() {
        let mut cpu = Cpu {
            pc: 4,
            next: 8,
            ..Cpu::default()
        };
        let mut ram = Ram([42, 0x8c01_0000, 0x1000_fffe, 0x2422_0001]); // lw; beq; addiu
        cpu.write_data(&mut ram, 0xfffe_0130, 4, 0x800);
        cpu.set_dma_cycle_steal(3);
        cpu.step(&mut ram);
        let checkpoint = save(&cpu);
        ram.0[1..].fill(0); // An I-cache hit must not see the new instructions.
        cpu.step(&mut ram);
        let branch = save(&cpu);
        cpu.step(&mut ram);
        assert_eq!((cpu.pc(), cpu.reg(2)), (4, 43));
        cpu.step(&mut ram);
        let continued = save(&cpu);

        let mut restored: Cpu = decode(&checkpoint).unwrap();
        restored.step(&mut ram);
        assert_eq!(save(&restored), branch);
        let mut restored: Cpu = decode(&branch).unwrap();
        restored.step(&mut ram);
        restored.step(&mut ram);
        assert_eq!(save(&restored), continued);
    }

    #[test]
    fn isolated_tag_write_can_expose_an_invalid_word_after_restore() {
        let mut cpu = Cpu::default();
        let mut ram = Ram([0; 4]);
        cpu.write_data(&mut ram, 0xfffe_0130, 4, 0x800);
        cpu.cop0[SR] |= 1 << 16;
        cpu.write_data(&mut ram, 0x1234, 4, 0x2401_002a);
        let mut cpu: Cpu = decode(&save(&cpu)).unwrap();
        cpu.cop0[SR] &= !(1 << 16);
        cpu.write_data(&mut ram, 0xfffe_0130, 4, 0x804);
        cpu.cop0[SR] |= 1 << 16;
        cpu.write_data(&mut ram, 0x1230, 4, 2);
        cpu.pc = 0x1234;
        cpu.next = 0x1238;
        let mut cpu: Cpu = decode(&save(&cpu)).unwrap();
        cpu.step(&mut ram);
        assert_eq!(cpu.reg(1), 42);
    }

    #[test]
    fn zero_destination_and_not_taken_slot_are_not_empty() {
        let mut cpu = Cpu {
            pc: 0,
            next: 4,
            ..Cpu::default()
        };
        let mut ram = Ram([0x8c00_0000, 0x1400_0000, 0x0000_000c, 0]); // lw r0; bne; syscall
        cpu.step(&mut ram);
        let mut cpu: Cpu = decode(&save(&cpu)).unwrap();
        assert_eq!(cpu.load.unwrap().reg, 0);
        cpu.step(&mut ram);
        let mut cpu: Cpu = decode(&save(&cpu)).unwrap();
        cpu.step(&mut ram);
        assert_eq!(cpu.cop0(CAUSE), 0x8000_0020);
        assert_eq!(cpu.cop0(14), 4);
    }

    #[test]
    fn resumes_busy_units_and_pending_unaligned_jump() {
        let mut cpu = Cpu {
            pc: 0,
            next: 4,
            ..Cpu::default()
        };
        cpu.cop0[SR] |= 1 << 30;
        cpu.registers.gpr[1] = 17;
        cpu.registers.gpr[2] = 3;
        cpu.registers.gte.write_data(30, 1);
        let mut ram = Ram([0x0022_001a, 0x4a00_0016, 0x0020_0008, 0x4803_f800]); // div; ncdt; jr; mfc2
        for _ in 0..3 {
            cpu.step(&mut ram);
        }
        let mut restored: Cpu = decode(&save(&cpu)).unwrap();
        assert_eq!(
            (restored.registers.gpr[LO], restored.registers.gpr[HI]),
            (5, 2)
        );
        assert!(restored.muldiv_done > restored.cycles && restored.gte_done > restored.cycles);
        for _ in 0..2 {
            cpu.step(&mut ram);
            restored.step(&mut ram);
            assert_eq!(save(&restored), save(&cpu));
            restored = decode(&save(&restored)).unwrap();
        }
        assert_eq!(restored.cop0(8), 17);
    }

    #[test]
    fn rejects_invalid_pipeline_clocks_and_cache() {
        let bytes = save(&Cpu::default());
        assert_eq!(bytes.len(), 6677);
        assert!(decode::<Cpu>(&bytes).is_ok());
        assert!(decode::<Cpu>(&bytes[1..]).is_err());
        let cache = Cpu::SIZE - Cache::SIZE;
        for (offset, value) in [
            (4, 0),          // next PC
            (8, 3),          // delay tag
            (9, 1),          // r0
            (216, 0xff),     // cycle high byte
            (217, 38),       // DIV deadline
            (225, 44),       // GTE deadline
            (233, 201),      // DMA
            (234, 33),       // load register
            (235, 1),        // absent load payload
            (240, 239),      // overlap
            (272, 32),       // active register
            (cache, 0x40),   // BIU
            (cache + 4, 16), // wrong line index
            (cache + 8, 16), // valid mask
        ] {
            let mut bad = bytes.clone();
            bad[offset] = value;
            assert!(decode::<Cpu>(&bad).is_err(), "byte {offset}");
        }
    }
}
