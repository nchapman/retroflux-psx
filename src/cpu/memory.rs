use super::{Bus, Cpu, Exception, Flow, Load, Outcome, SR};

#[derive(Clone, Copy)]
pub(super) enum Access {
    Byte,
    Half,
    Full,
    Left,
    Right,
}

impl Access {
    fn span(self, address: u32) -> Option<(u32, u32)> {
        let lane = address & 3;
        match self {
            Self::Byte => Some((address, 1)),
            Self::Half if lane & 1 == 0 => Some((address, 2)),
            Self::Full if lane == 0 => Some((address, 4)),
            Self::Left => Some((address & !3, lane + 1)),
            Self::Right => Some((address, 4 - lane)),
            _ => None,
        }
    }
}

const BIU: u32 = 0xfffe_0130;
const ENABLE: u32 = 0x800;
const SCRATCH: u32 = 0x1f80_0000;

fn physical(address: u32) -> u32 {
    match address >> 29 {
        4 | 5 => address & 0x1fff_ffff,
        _ => address,
    }
}

fn mask(width: u32) -> u32 {
    u32::MAX >> (32 - width * 8)
}

// Stock PSX_MemRead costs before dynamic DMA contention and the CPU load tail.
fn wait(address: u32, width: u32) -> u8 {
    match address {
        0..=0x007f_ffff => 3,
        0x1f80_1c00..=0x1f80_1fff if width == 4 => 36,
        0x1f80_1c00..=0x1f80_1fff => 16,
        0x1f80_1800..=0x1f80_180f => match width {
            1 => 6,
            2 => 12,
            _ => 24,
        },
        0x1f80_1000..=0x1f80_1023
        | 0x1f80_1040..=0x1f80_105f
        | 0x1f80_1070..=0x1f80_1077
        | 0x1f80_1080..=0x1f80_113f
        | 0x1f80_1810..=0x1f80_1827 => 1,
        _ => 0,
    }
}

#[derive(Clone, Copy, Default)]
struct Line {
    tag: u32,
    valid: u32,
    words: [u32; 4],
}

#[derive(Clone)]
pub(super) struct Cache {
    control: u32,
    lines: [Line; 256],
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            control: 0,
            lines: [Line::default(); 256],
        }
    }
}

impl Cache {
    fn isolate(&mut self, address: u32, value: u32) {
        if self.control & ENABLE == 0 {
            return;
        }
        let line = &mut self.lines[(address >> 4 & 255) as usize];
        let shifted = value << (8 * (address & 3));
        if self.control & 7 == 0 {
            line.words[(address >> 2 & 3) as usize] = shifted;
        } else {
            line.tag = address & !15;
            line.valid = if self.control & 4 != 0 {
                shifted & 15
            } else {
                0
            };
        }
    }
}

impl Cpu {
    // DMA holds the PC, not the fetch stage. Repeated uncached fetches
    // can straddle an event; only cache hits can skip to the exact deadline.
    pub(crate) fn halt_fetch(&mut self, bus: &mut impl Bus, until_event: u32) {
        let deadline = self.cycles + u64::from(until_event);
        self.fetch(bus);
        self.issue_clock();
        if self.pc < 0xa000_0000 && self.cache.control & ENABLE != 0 && self.cycles < deadline {
            self.stall((deadline - self.cycles) as u32);
        }
    }

    fn stop_overlap(&mut self) {
        self.overlap[self.active] = 0;
        self.active = 0;
    }

    pub(super) fn fetch(&mut self, bus: &mut impl Bus) -> u32 {
        let pc = self.pc;
        let index = (pc >> 4 & 255) as usize;
        let offset = (pc >> 2 & 3) as usize;
        let line = &self.cache.lines[index];
        let enabled = self.cache.control & ENABLE != 0;
        if enabled && line.tag == pc & !15 && line.valid & (1 << offset) != 0 {
            return line.words[offset];
        }
        self.stop_overlap();
        if pc >= 0xa000_0000 || !enabled {
            self.cycles += 4;
            return bus.read(physical(pc), 4);
        }
        // Only the requested word through the end of the line become valid.
        let line = &mut self.cache.lines[index];
        line.tag = pc & !15;
        line.valid = (15 << offset) & 15;
        self.cycles += 3;
        for n in offset..4 {
            self.cycles += 1;
            line.words[n] = bus.read(physical(line.tag + 4 * n as u32), 4);
        }
        line.words[offset]
    }

    pub(super) fn read_data(
        &mut self,
        bus: &mut impl Bus,
        address: u32,
        width: u32,
        consecutive: bool,
        cop: bool,
    ) -> (u32, u8) {
        self.stop_overlap();
        let address = physical(address);
        let latency = if (SCRATCH..SCRATCH + 1024).contains(&address) {
            0
        } else {
            if !consecutive {
                self.cycles += 2;
            }
            self.dma_steal + wait(address, width) + if cop { 1 } else { 2 }
        };
        self.cycles += u64::from(latency);
        if (0x1f80_1000..=0x1f80_2fff).contains(&address) {
            // The final load-use delay follows the device's own read strobe.
            let strobe = self.cycles - if cop { 1 } else { 2 };
            // Dispatch before the register wait. Only SPU and serial reads
            // catch up through the wait; timers add their last clock locally.
            let dispatch = match address {
                0x1f80_1040..=0x1f80_105f | 0x1f80_1c00..=0x1f80_1fff => strobe,
                _ => strobe - u64::from(wait(address, width)),
            };
            bus.synchronize(dispatch);
        }
        let value = if address == BIU {
            self.cache.control
        } else {
            bus.read(address, width)
        };
        (value & mask(width), latency)
    }

    #[inline(always)]
    pub(super) fn load_memory(
        &mut self,
        bus: &mut impl Bus,
        rs: usize,
        rt: usize,
        imm: u32,
        access: Access,
        signed: bool,
    ) -> Outcome {
        let address = self.gpr[rs].wrapping_add(imm);
        let old = self.gpr[rt];
        self.end_overlap(rs);
        let Some((start, width)) = access.span(address) else {
            self.commit_load(None);
            return Err(Exception::Load(address));
        };
        let consecutive = self.load.is_some();
        let previous = self.commit_load(Some(rt)).unwrap_or(old);
        let (data, latency) = self.read_data(bus, start, width, consecutive, false);
        let value = match access {
            Access::Byte if signed => data as i8 as u32,
            Access::Half if signed => data as i16 as u32,
            Access::Left => {
                let shift = 8 * (4 - width);
                (previous & !(mask(width) << shift)) | (data << shift)
            }
            Access::Right => (previous & !mask(width)) | data,
            _ => data,
        };
        self.load = Some(Load {
            reg: rt,
            value,
            latency,
        });
        Ok(Flow::Next)
    }

    pub(super) fn store_memory(
        &mut self,
        bus: &mut impl Bus,
        rs: usize,
        rt: usize,
        imm: u32,
        access: Access,
    ) -> Outcome {
        let address = self.gpr[rs].wrapping_add(imm);
        let mut value = self.gpr[rt];
        self.end_overlap(rs);
        self.end_overlap(rt);
        self.commit_load(None);
        let (start, width) = access.span(address).ok_or(Exception::Store(address))?;
        if matches!(access, Access::Left) {
            value >>= 8 * (4 - width);
        }
        self.write_data(bus, start, width, value);
        Ok(Flow::Next)
    }

    pub(super) fn write_data(&mut self, bus: &mut impl Bus, start: u32, width: u32, value: u32) {
        let value = value & mask(width);
        if self.cop0[SR] & 0x10000 != 0 {
            self.cache.isolate(start, value);
            if self.cache.control & 0x81 == 0x80 {
                bus.write(SCRATCH | (start & 1023), width, value);
            }
        } else if start == BIU {
            self.cache.control = value & !0x440;
        } else {
            let address = physical(start);
            #[cfg(feature = "diagnostics")]
            if address < 0x80_0000 {
                return bus.write_ram(address, start, self.pc, width, value);
            }
            if (0x1f80_1000..=0x1f80_2fff).contains(&address) {
                bus.synchronize(self.cycles);
            }
            bus.write(address, width, value);
        }
    }
}

use retroflux_state::{Error, Kind, Reader, State, Writer};

// Isolated writes can expose previously invalid words. Preserve all four
// words even for disabled or partially filled lines, not just cache hits.
impl State for Line {
    const SIZE: usize = 2 * u32::SIZE + <[u32; 4]>::SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> retroflux_state::Result<()> {
        w.write(&self.tag)?;
        w.write(&self.valid)?;
        w.write(&self.words)
    }

    fn decode(r: &mut Reader<'_>) -> retroflux_state::Result<Self> {
        Ok(Self {
            tag: r.read()?,
            valid: r.read()?,
            words: r.read()?,
        })
    }
}

impl State for Cache {
    const SIZE: usize = u32::SIZE + <[Line; 256]>::SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> retroflux_state::Result<()> {
        w.write(&self.control)?;
        w.write(&self.lines)
    }

    fn decode(r: &mut Reader<'_>) -> retroflux_state::Result<Self> {
        let offset = r.position();
        let control: u32 = r.read()?;
        if control & 0x440 != 0 {
            return Err(Error::new(offset, Kind::Invariant("reserved BIU bits")));
        }
        let lines: [Line; 256] = r.read()?;
        for (i, line) in lines.iter().enumerate() {
            let untagged = line.tag == 0 && line.valid == 0;
            if line.valid > 15 || (!untagged && line.tag & 0xfff != (i as u32) << 4) {
                return Err(Error::new(
                    offset + u32::SIZE + i * Line::SIZE,
                    Kind::Invariant("invalid instruction cache tag or valid mask"),
                ));
            }
        }
        Ok(Self { control, lines })
    }
}
