use super::{Bus, Cpu, Exception, Flow, Load, Outcome, SR};

/// I-type memory operands. Keep the register indices for overlap tracking;
/// sample the base before retiring the preceding load, even if rs == rt.
#[derive(Clone, Copy)]
pub(super) struct Mem {
    pub rs: usize,
    pub rt: usize,
    pub offset: u32,
}

impl Mem {
    pub(super) fn address(self, cpu: &Cpu) -> u32 {
        cpu.gpr[self.rs].wrapping_add(self.offset)
    }
}

pub(super) enum LoadTarget {
    Gpr,
    Coprocessor,
}

#[derive(Clone, Copy)]
pub(super) enum Access {
    Byte,
    SignedByte,
    Half,
    SignedHalf,
    Full,
    Left,
    Right,
}

impl Access {
    fn span(self, address: u32) -> Option<(u32, u32)> {
        let lane = address & 3;
        match self {
            Self::Byte | Self::SignedByte => Some((address, 1)),
            Self::Half | Self::SignedHalf if lane & 1 == 0 => Some((address, 2)),
            Self::Full if lane == 0 => Some((address, 4)),
            Self::Left => Some((address & !3, lane + 1)),
            Self::Right => Some((address, 4 - lane)),
            _ => None,
        }
    }

    // The bus supplies only the selected bytes. Left transfers use the high
    // end of rt; right transfers use its low end, including 3-byte strobes.
    fn load_value(self, width: u32, data: u32, previous: u32) -> u32 {
        match self {
            Self::SignedByte => data as i8 as u32,
            Self::SignedHalf => data as i16 as u32,
            Self::Left => {
                let shift = 8 * (4 - width);
                (previous & !(mask(width) << shift)) | (data << shift)
            }
            Self::Right => (previous & !mask(width)) | data,
            Self::Byte | Self::Half | Self::Full => data,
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
        self.timed_fetch(bus);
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
        target: LoadTarget,
    ) -> (u32, u8) {
        let tail = match target {
            LoadTarget::Gpr => 2,
            LoadTarget::Coprocessor => 1,
        };
        self.stop_overlap();
        let address = physical(address);
        let latency = if (SCRATCH..SCRATCH + 1024).contains(&address) {
            0
        } else {
            if !consecutive {
                self.cycles += 2;
            }
            let device_wait = wait(address, width);
            let latency = self.dma_steal + device_wait + tail;
            let arrival = self.cycles + u64::from(self.dma_steal);
            self.cycles += u64::from(latency);
            if (0x1f80_1000..=0x1f80_2fff).contains(&address) {
                // Only SPU and serial catch up through the register wait.
                // The load-use tail never advances the device at dispatch.
                let dispatch = match address {
                    0x1f80_1040..=0x1f80_105f | 0x1f80_1c00..=0x1f80_1fff => {
                        arrival + u64::from(device_wait)
                    }
                    _ => arrival,
                };
                bus.synchronize(dispatch);
            }
            latency
        };
        let value = if address == BIU {
            self.cache.control
        } else {
            bus.read(address, width)
        };
        (value & mask(width), latency)
    }

    #[inline(always)]
    pub(super) fn load_memory(&mut self, bus: &mut impl Bus, mem: Mem, access: Access) -> Outcome {
        let address = mem.address(self);
        self.end_overlap(mem.rs);
        // A fault retires even a matching load; only a valid read replaces it.
        let Some((start, width)) = access.span(address) else {
            return self.trap(Exception::Load(address));
        };
        let consecutive = self.load.is_some();
        let old = self.gpr[mem.rt];
        let previous = self.commit_load(Some(mem.rt)).unwrap_or(old);
        let (data, latency) = self.read_data(bus, start, width, consecutive, LoadTarget::Gpr);
        self.load = Some(Load {
            reg: mem.rt,
            value: access.load_value(width, data, previous),
            latency,
        });
        Ok(Flow::Next)
    }

    pub(super) fn store_memory(&mut self, bus: &mut impl Bus, mem: Mem, access: Access) -> Outcome {
        let address = mem.address(self);
        self.end_overlap(mem.rs);
        self.end_overlap(mem.rt);
        // Stores source the live GPR, never the pending load. As for SWC2,
        // retire that load after the transaction or alignment check.
        let result = if let Some((start, width)) = access.span(address) {
            let mut value = self.gpr[mem.rt];
            if matches!(access, Access::Left) {
                value >>= 8 * (4 - width);
            }
            self.write_data(bus, start, width, value);
            Ok(Flow::Next)
        } else {
            Err(Exception::Store(address))
        };
        self.commit_load(None);
        result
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
