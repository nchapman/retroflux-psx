use super::memory::{LoadTarget, Mem, physical};
use super::{Bus, Cpu, Flow, Load, Outcome};
use crate::precision::Move;
use retroflux_cpu::decoder;

pub(super) const SR: usize = 12;
pub(super) const CAUSE: usize = 13;
const EPC: usize = 14;
const TAR: usize = 6;
const BAD_ADDRESS: usize = 8;

pub(super) enum Exception {
    Interrupt,
    Load(u32),
    Store(u32),
    Syscall,
    Break,
    Reserved,
    Unusable,
    Overflow,
}

impl Cpu {
    pub(super) fn exception(&mut self, fault: Exception, word: u32) {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::CpuExceptions, 1);
        let code = match fault {
            Exception::Interrupt => 0,
            Exception::Load(address) => {
                self.cop0[BAD_ADDRESS] = address;
                4
            }
            Exception::Store(address) => {
                self.cop0[BAD_ADDRESS] = address;
                5
            }
            Exception::Syscall => 8,
            Exception::Break => 9,
            Exception::Reserved => 10,
            Exception::Unusable => 11,
            Exception::Overflow => 12,
        };
        let mut cause = (self.cop0[CAUSE] & 0xff00) | (code << 2) | ((word << 2) & 0x3000_0000);
        self.cop0[EPC] = self.pc;
        if let Some(taken) = self.delay_taken.take() {
            cause |= 0x8000_0000 | (u32::from(taken) << 30);
            self.cop0[EPC] = self.pc.wrapping_sub(4);
            self.cop0[TAR] = self.next;
        }
        self.cop0[CAUSE] = cause;
        let status = self.cop0[SR];
        self.cop0[SR] = (status & !63) | ((status << 2) & 63);
        self.pc = if status & (1 << 22) != 0 {
            0xbfc0_0180
        } else {
            0x8000_0080
        };
        self.next = self.pc + 4;
    }

    #[decoder(32)]
    pub(super) fn system<B: Bus>(&mut self, bus: &mut B, word: u32) -> Outcome {
        match word {
            Mfc0("...... 00000 rt:r5 rd:r5 ...........") => {
                let reserved = matches!(rd, 0..=2 | 4 | 10);
                let transfer = !reserved && rd < 16;
                if transfer {
                    self.replace_load(bus, rt);
                } else {
                    self.commit_load(None);
                }
                if reserved {
                    return Err(Exception::Reserved);
                }
                if transfer {
                    if B::TRACKS_VERTICES {
                        bus.follow_vertex(Move::LoadOther(rt));
                    }
                    self.load = Some(Load {
                        reg: rt,
                        value: self.cop0[rd],
                        latency: 0,
                    });
                }
                Ok(Flow::Next)
            }
            Mtc0("...... 00100 rt:r5 rd:r5 ...........") => {
                let value = self.registers.gpr[rt];
                self.commit_load(None);
                match rd {
                    0..=2 | 4 | 10 => return Err(Exception::Reserved),
                    3 | 5 | 9 | 11 => self.cop0[rd] = value,
                    7 => self.cop0[rd] = value & 0xff80_003f,
                    SR => self.cop0[SR] = value & !0x0d80_00c0,
                    CAUSE => self.cop0[CAUSE] = (self.cop0[CAUSE] & !0x300) | (value & 0x300),
                    _ => (),
                }
                Ok(Flow::Next)
            }
            ControlTransfer("...... 00.10 ..... ................") => {
                self.trap(Exception::Reserved)
            }
            Bc0("...... 01.00 .... sense:bool imm:s16") => {
                self.commit_load(None);
                Ok(self.branch(imm, !sense))
            }
            // CPU_RunReal selects the operation with five bits, not six.
            Command("...... 1.... ..... ........... command:b5") => {
                self.commit_load(None);
                self.system_command(command)
            }
            _ => {
                self.commit_load(None);
                Ok(Flow::Next)
            }
        }
    }

    #[decoder(8)]
    fn system_command(&mut self, command: u8) -> Outcome {
        match command {
            Tlbr(0x01) => Err(Exception::Reserved),
            Tlbwi(0x02) => Err(Exception::Reserved),
            Tlbwr(0x06) => Err(Exception::Reserved),
            Tlbp(0x08) => Err(Exception::Reserved),
            Rfe(0x10) => {
                let status = self.cop0[SR];
                self.cop0[SR] = (status & !15) | ((status >> 2) & 15);
                Ok(Flow::Next)
            }
            _ => Ok(Flow::Next),
        }
    }

    pub(super) fn cop_enabled(&self, number: u32) -> bool {
        self.cop0[SR] & (1 << (28 + number)) != 0
    }

    #[decoder(32)]
    pub(super) fn cop13(&mut self, number: u32, word: u32) -> Outcome {
        self.commit_load(None);
        if !self.cop_enabled(number) {
            return Err(Exception::Unusable);
        }
        match word {
            Branch("...... 01.00 .... sense:bool imm:s16") => Ok(self.branch(imm, !sense)),
            _ => Ok(Flow::Next),
        }
    }

    pub(super) fn load_cop<B: Bus>(&mut self, bus: &mut B, number: u32, mem: Mem) -> Outcome {
        let address = mem.address(self);
        let consecutive = self.load.is_some();
        self.commit_load(None);
        if !self.cop_enabled(number) {
            return Err(Exception::Unusable);
        }
        if address & 3 != 0 {
            return Err(Exception::Load(address));
        }
        if number == 2 {
            self.wait_gte();
        }
        let (value, _) = self.read_data(bus, address, 4, consecutive, LoadTarget::Coprocessor);
        if number == 2 {
            self.registers.gte.write_data(mem.rt, value);
            if B::TRACKS_VERTICES {
                bus.follow_vertex(Move::LoadGte(physical(address), mem.rt));
            }
        }
        Ok(Flow::Next)
    }

    pub(super) fn store_cop<B: Bus>(&mut self, bus: &mut B, number: u32, mem: Mem) -> Outcome {
        let address = mem.address(self);
        // Only SWC2 retires the previous load after the store or fault.
        if number != 2 {
            self.commit_load(None);
        }
        let result = if !self.cop_enabled(number) {
            Err(Exception::Unusable)
        } else if address & 3 != 0 {
            Err(Exception::Store(address))
        } else {
            if number == 2 {
                self.wait_gte();
                if B::TRACKS_VERTICES && !self.isolated() {
                    bus.follow_vertex(Move::StoreGte(mem.rt, physical(address)));
                }
                self.write_data(bus, address, 4, self.registers.gte.read_data(mem.rt));
            }
            Ok(Flow::Next)
        };
        if number == 2 {
            self.commit_load(None);
        }
        result
    }
}
