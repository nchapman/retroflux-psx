use super::{Cpu, Instruction, Load};

impl Cpu {
    // Only MFC2/CFC2 can overlap the interlock with later instructions.
    pub(super) fn wait_gte(&mut self) -> u8 {
        let stall = self.gte_done.saturating_sub(self.cycles);
        self.cycles += stall;
        stall as u8
    }

    pub(super) fn cop2(&mut self, i: Instruction) {
        match i.rs {
            0 | 2 => {
                let latency = self.wait_gte();
                let value = if i.rs == 0 {
                    self.gte.read_data(i.rd)
                } else {
                    self.gte.read_control(i.rd)
                };
                self.load = Some(Load {
                    reg: i.rt,
                    value,
                    latency,
                });
            }
            4 => {
                self.wait_gte();
                self.gte.write_data(i.rd, i.b);
            }
            6 => {
                self.wait_gte();
                self.gte.write_control(i.rd, i.b);
            }
            16..=31 => {
                self.wait_gte();
                self.gte_done = self.cycles + self.gte.execute(i.word);
            }
            _ => (),
        }
    }
}
