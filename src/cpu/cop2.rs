use super::{Cpu, Exception, Flow, Load, Outcome};
use retroflux_cpu::decoder;

impl Cpu {
    // Only MFC2/CFC2 can overlap the interlock with later instructions.
    pub(super) fn wait_gte(&mut self) -> u8 {
        let stall = self.gte_done.saturating_sub(self.cycles);
        self.cycles += stall;
        stall as u8
    }

    #[decoder(32)]
    pub(super) fn cop2(&mut self, word: u32) -> Outcome {
        if !self.cop_enabled(2) {
            self.commit_load(None);
            return Err(Exception::Unusable);
        }
        match word {
            FromGte("...... 000 control:bool 0 rt:r5 rd:r5 ...........") => {
                self.commit_load(Some(rt));
                let latency = self.wait_gte();
                let value = if control {
                    self.gte.read_control(rd)
                } else {
                    self.gte.read_data(rd)
                };
                self.load = Some(Load {
                    reg: rt,
                    value,
                    latency,
                });
                Ok(Flow::Next)
            }
            ToGte("...... 001 control:bool 0 rt:r5 rd:r5 ...........") => {
                let value = self.gpr[rt];
                self.commit_load(None);
                self.wait_gte();
                if control {
                    self.gte.write_control(rd, value);
                } else {
                    self.gte.write_data(rd, value);
                }
                Ok(Flow::Next)
            }
            Bc2("...... 01.00 .... sense:bool imm:s16") => {
                self.commit_load(None);
                Ok(self.branch(imm, !sense))
            }
            Command("...... 1.... ..... ................") => {
                self.commit_load(None);
                self.wait_gte();
                self.gte_done = self.cycles + self.gte.execute(word);
                Ok(Flow::Next)
            }
            _ => {
                self.commit_load(None);
                Ok(Flow::Next)
            }
        }
    }
}
