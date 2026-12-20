use super::{Bus, Cpu, Flow, Instruction, Load, Outcome};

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

    pub(super) fn system(&mut self, i: Instruction) -> Outcome {
        let Instruction { rs, rt, rd, b, .. } = i;
        let reserved = matches!(rd, 0..=2 | 4 | 10);
        let transfer = rs == 0 && !reserved && rd < 16;
        self.commit_load(transfer.then_some(rt));
        match rs {
            0 | 4 if reserved => return Err(Exception::Reserved),
            0 if transfer => {
                self.load = Some(Load {
                    reg: rt,
                    value: self.cop0[rd],
                    latency: 0,
                })
            }
            2 | 6 => return Err(Exception::Reserved),
            4 => match rd {
                3 | 5 | 9 | 11 => self.cop0[rd] = b,
                7 => self.cop0[rd] = b & 0xff80_003f,
                SR => self.cop0[SR] = b & !0x0d80_00c0,
                CAUSE => self.cop0[CAUSE] = (self.cop0[CAUSE] & !0x300) | (b & 0x300),
                _ => (),
            },
            8 | 12 => return Ok(self.branch(i, rt & 1 == 0)),
            16..=31 => match i.word & 31 {
                1 | 2 | 6 | 8 => return Err(Exception::Reserved),
                16 => {
                    let status = self.cop0[SR];
                    self.cop0[SR] = (status & !15) | ((status >> 2) & 15);
                }
                _ => (),
            },
            _ => (),
        }
        Ok(Flow::Next)
    }

    pub(super) fn coprocessor(&mut self, bus: &mut impl Bus, i: Instruction) -> Outcome {
        let number = i.op & 3;
        let enabled = self.cop0[SR] & (1 << (28 + number)) != 0;
        let consecutive = self.load.is_some();
        let address = i.a.wrapping_add(i.imm);

        // Only SWC2 retires the previous load after the store or fault.
        if i.op == 58 {
            let result = if !enabled {
                Err(Exception::Unusable)
            } else if address & 3 != 0 {
                Err(Exception::Store(address))
            } else {
                self.wait_gte();
                self.write_data(bus, address, 4, self.gte.read_data(i.rt));
                Ok(Flow::Next)
            };
            self.commit_load(None);
            return result;
        }

        let transfer = enabled && i.op == 18 && matches!(i.rs, 0 | 2);
        self.commit_load(transfer.then_some(i.rt));
        if !enabled {
            return Err(Exception::Unusable);
        }
        match i.op {
            17..=19 if matches!(i.rs, 8 | 12) => return Ok(self.branch(i, i.rt & 1 == 0)),
            18 => self.cop2(i),
            48..=51 if address & 3 != 0 => return Err(Exception::Load(address)),
            56..=59 if address & 3 != 0 => return Err(Exception::Store(address)),
            50 => {
                self.wait_gte();
                let (value, _) = self.read_data(bus, address, 4, consecutive, true);
                self.gte.write_data(i.rt, value);
            }
            48..=51 => {
                self.read_data(bus, address, 4, consecutive, true);
            }
            _ => (),
        }
        Ok(Flow::Next)
    }
}
