use super::{Bus, Cpu, Exception, Flow, Load, Outcome};
use crate::precision::{Move, Tag};
use retroflux_cpu::decoder;

impl Cpu {
    // Only MFC2/CFC2 can overlap the interlock with later instructions.
    pub(super) fn wait_gte(&mut self) -> u8 {
        let stall = self.gte_done.saturating_sub(self.cycles);
        self.cycles += stall;
        stall as u8
    }

    #[inline(always)]
    #[decoder(32)]
    pub(super) fn cop2<B: Bus>(&mut self, bus: &mut B, word: u32) -> Outcome {
        if !self.cop_enabled(2) {
            return self.trap(Exception::Unusable);
        }
        match word {
            FromGte("...... 000 control:bool 0 rt:r5 rd:r5 ...........") => {
                self.replace_load(bus, rt);
                let latency = self.wait_gte();
                let value = if control {
                    if B::TRACKS_VERTICES {
                        bus.follow_vertex(Move::LoadOther(rt));
                    }
                    self.registers.gte.read_control(rd)
                } else {
                    if B::TRACKS_VERTICES {
                        bus.follow_vertex(Move::FromGte(rd, rt));
                    }
                    self.registers.gte.read_data(rd)
                };
                self.load = Some(Load {
                    reg: rt,
                    value,
                    latency,
                });
                Ok(Flow::Next)
            }
            ToGte("...... 001 control:bool 0 rt:r5 rd:r5 ...........") => {
                let source = self.source(rt);
                self.commit_load(None);
                self.wait_gte();
                if control {
                    self.registers.gte.write_control(rd, source.value);
                } else {
                    self.registers.gte.write_data(rd, source.value);
                    if B::TRACKS_VERTICES {
                        bus.follow_vertex(Move::ToGte(source, rd));
                    }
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
                self.gte_done = self.cycles
                    + if B::TRACKS_VERTICES {
                        self.project_tracked(bus, word)
                    } else {
                        self.registers.gte.execute_squeezed(word, bus.squeeze())
                    };
                Ok(Flow::Next)
            }
            _ => {
                self.commit_load(None);
                Ok(Flow::Next)
            }
        }
    }

    #[inline(never)]
    fn project_tracked(&mut self, bus: &mut impl Bus, word: u32) -> u64 {
        // Compute from the inputs that the command is about to overwrite.
        let squeeze = bus.squeeze();
        let (vertices, count) = self.registers.gte.precise(word, squeeze);
        let cycles = self.registers.gte.execute_squeezed(word, squeeze);
        for (i, vertex) in vertices.into_iter().take(count).enumerate() {
            let packed = self.registers.gte.read_data(15 - count + i);
            bus.project_vertex(Tag::new(packed, vertex));
        }
        cycles
    }
}
