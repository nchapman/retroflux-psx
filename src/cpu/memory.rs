use super::{Bus, Cpu, Exception, Flow, LINES, Load, Outcome, SR};
use crate::precision::Move;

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
        cpu.registers.gpr[self.rs].wrapping_add(self.offset)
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

pub(super) fn physical(address: u32) -> u32 {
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

// Compare the PC directly with a word's address on the hot path. Bit 1
// marks an invalid word, even when the tag and stale data are retained.
#[derive(Clone, Copy)]
struct Slot {
    address: u32,
    data: u32,
}

#[derive(Clone, Copy)]
struct Line([Slot; 4]);

impl Line {
    fn retag(&mut self, tag: u32, valid: u32) {
        for (i, slot) in self.0.iter_mut().enumerate() {
            slot.address = tag | (i as u32) << 2 | (u32::from(valid & (1 << i) == 0) << 1);
        }
    }
}

impl Default for Line {
    fn default() -> Self {
        Self(
            [Slot {
                address: 2,
                data: 0,
            }; 4],
        )
    }
}

/// Where an instruction goes in the cache, for generated code. That keeps one
/// word for each line: the tag, plus the first word that is there. The others
/// follow it. Zero is an empty line.
pub(super) struct Place {
    pub line: usize,
    pub tag: u32,
    pub word: u32,
}

impl Place {
    /// The tag is small for KSEG0, where nearly all code runs.
    pub(super) fn of(pc: u32) -> Self {
        Self {
            line: (pc >> 4 & 255) as usize,
            tag: ((pc >> 12 ^ 0x8_0000) << 2) + 4,
            word: pc >> 2 & 3,
        }
    }

    pub(super) fn is_in(&self, held: u32) -> bool {
        held.wrapping_sub(self.tag) <= self.word
    }

    /// How long it takes to fetch this and the rest of the line.
    pub(super) fn cycles(&self) -> u32 {
        7 - self.word
    }

    // The address of the first word that is there.
    fn first(line: usize, held: u32) -> Option<u32> {
        let held = held.checked_sub(4)?;
        Some((held >> 2 ^ 0x8_0000) << 12 | (line as u32) << 4 | (held & 3) << 2)
    }

    // What to keep for a line of the real cache.
    fn held(line: &Line) -> u32 {
        let is_there = |i: &usize| line.0[*i].address & 2 == 0;
        let missing = 4 - (0..4).rev().take_while(is_there).count();
        line.0.get(missing).map_or(0, |slot| {
            let place = Self::of(slot.address);
            place.tag + place.word
        })
    }
}

#[derive(Clone)]
pub(super) struct Cache {
    control: u32,
    lines: [Line; LINES],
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
    // Returns the line if its tag changed.
    fn isolate(&mut self, address: u32, value: u32) -> Option<usize> {
        if self.control & ENABLE == 0 {
            return None;
        }
        let index = (address >> 4 & 255) as usize;
        let line = &mut self.lines[index];
        let shifted = value << (8 * (address & 3));
        if self.control & 7 == 0 {
            line.0[(address >> 2 & 3) as usize].data = shifted;
            None
        } else {
            line.retag(
                address & !15,
                if self.control & 4 != 0 {
                    shifted & 15
                } else {
                    0
                },
            );
            Some(index)
        }
    }
}

impl Cpu {
    // DMA holds the PC, not the fetch stage. Repeated uncached fetches
    // can straddle an event; only cache hits can skip to the exact deadline.
    pub(crate) fn halt_fetch(&mut self, bus: &mut impl Bus, until_event: u32) {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::CpuHaltFetches, 1);
        if self.is_in_patch(bus) {
            self.cycles += u64::from(until_event);
            return;
        }
        let deadline = self.cycles + u64::from(until_event);
        self.timed_fetch(bus);
        if self.pc < 0xa000_0000 && self.cache.control & ENABLE != 0 && self.cycles < deadline {
            self.stall((deadline - self.cycles) as u32);
        }
    }

    #[cfg(test)]
    pub(super) fn enable_cache(&mut self) {
        self.cache.control = ENABLE;
    }

    #[inline(always)]
    pub(super) fn cache_enabled(&self) -> bool {
        self.cache.control & ENABLE != 0
    }

    pub(super) fn cached_word(&self, pc: u32) -> Option<u32> {
        self.valid_word(pc).filter(|_| self.cache_enabled())
    }

    /// A word that an enabled cache holds for this aligned address.
    #[inline(always)]
    pub(super) fn valid_word(&self, pc: u32) -> Option<u32> {
        let slot = self.cache.lines[(pc >> 4 & 255) as usize].0[(pc >> 2 & 3) as usize];
        (slot.address == pc).then_some(slot.data)
    }

    /// A word of RAM was changed from outside the console. Without this, the
    /// program could go on with the old one.
    pub(crate) fn refresh_cached(&mut self, address: u32, word: u32) {
        let line = &mut self.cache.lines[(address >> 4 & 255) as usize];
        let slot = &mut line.0[(address >> 2 & 3) as usize];
        // Neither an invalid word nor one from outside of RAM is this one.
        if physical(slot.address) < 0x80_0000 && (slot.address ^ address) & 0x1f_ffff == 0 {
            slot.data = word;
        }
    }

    /// The same, by what generated code knows of the cache.
    pub(super) fn noted_word(&self, bus: &mut impl Bus, pc: u32) -> Option<u32> {
        let place = Place::of(pc);
        let held = pc < 0xa000_0000
            && self.cache_enabled()
            && place.is_in(self.registers.lines[place.line]);
        held.then(|| bus.read(physical(pc), 4))
    }

    /// Before generated code runs, which only keeps note of the cache.
    pub(crate) fn note_cache(&mut self) {
        for (held, line) in self.registers.lines.iter_mut().zip(&self.cache.lines) {
            *held = Place::held(line);
        }
    }

    /// Fill the cache by those notes, for the interpreter to go on.
    pub(crate) fn recall_cache(&mut self, read: impl Fn(u32) -> u32) {
        for (i, line) in self.cache.lines.iter_mut().enumerate() {
            *line = Line::default();
            if let Some(first) = Place::first(i, self.registers.lines[i]) {
                line.retag(first & !15, 15 << (first >> 2 & 3));
                for slot in &mut line.0 {
                    slot.data = read(physical(slot.address & !3));
                }
            }
        }
    }

    pub(super) fn stop_overlap(&mut self) {
        *self.active_overlap() = 0;
        self.active = 0;
    }

    #[inline(always)]
    pub(super) fn fetch(&mut self, bus: &mut impl Bus) -> u32 {
        let pc = self.pc;
        let index = (pc >> 4 & 255) as usize;
        let offset = (pc >> 2 & 3) as usize;
        let slot = self.cache.lines[index].0[offset];
        let enabled = self.cache.control & ENABLE != 0;
        if enabled && slot.address == pc & !3 {
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::CpuCacheHits, 1);
            return slot.data;
        }
        self.fetch_miss(bus, enabled)
    }

    #[inline(never)]
    fn fetch_miss(&mut self, bus: &mut impl Bus, enabled: bool) -> u32 {
        let pc = self.pc;
        let index = (pc >> 4 & 255) as usize;
        let offset = (pc >> 2 & 3) as usize;
        self.stop_overlap();
        if pc >= 0xa000_0000 || !enabled {
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::CpuUncachedFetches, 1);
            self.cycles += 4;
            return bus.read(physical(pc), 4);
        }
        #[cfg(feature = "profile")]
        {
            crate::profile::add(crate::profile::Counter::CpuCacheMisses, 1);
            crate::profile::add(
                crate::profile::Counter::CpuCacheFillWords,
                (4 - offset) as u64,
            );
        }
        // Only the requested word through the end of the line become valid.
        let line = &mut self.cache.lines[index];
        if let Some(words) = bus.ram_line(physical(pc)) {
            self.cycles += 7 - offset as u64;
            let base = pc & !15;
            if offset == 0 {
                line.0 = std::array::from_fn(|i| Slot {
                    address: base | (i as u32 * 4),
                    data: words[i],
                });
                return words[0];
            }
            // Earlier slots lose validity but retain their stale data.
            line.retag(base, 15 << offset);
            for (slot, word) in line.0.iter_mut().zip(words).skip(offset) {
                slot.data = word;
            }
            return words[offset];
        }
        line.retag(pc & !15, 15 << offset);
        self.cycles += 3;
        for slot in &mut line.0[offset..] {
            self.cycles += 1;
            slot.data = bus.read(physical(slot.address), 4);
        }
        line.0[offset].data
    }

    #[inline(always)]
    pub(super) fn read_data(
        &mut self,
        bus: &mut impl Bus,
        address: u32,
        width: u32,
        consecutive: bool,
        target: LoadTarget,
    ) -> (u32, u8) {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::CpuDataReads, 1);
        let tail = match target {
            LoadTarget::Gpr => 2,
            LoadTarget::Coprocessor => 1,
        };
        self.stop_overlap();
        let address = physical(address);
        if address < 0x80_0000 {
            let latency = self.dma_steal + 3 + tail;
            self.cycles += u64::from(latency) + if consecutive { 0 } else { 2 };
            return (bus.read(address, width) & mask(width), latency);
        }
        if (SCRATCH..SCRATCH + 1024).contains(&address) {
            return (bus.read(address, width) & mask(width), 0);
        }
        self.read_external(bus, address, width, consecutive, tail)
    }

    // Keep device waits and synchronization out of each specialized RAM load.
    #[inline(never)]
    fn read_external(
        &mut self,
        bus: &mut impl Bus,
        address: u32,
        width: u32,
        consecutive: bool,
        tail: u8,
    ) -> (u32, u8) {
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
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::CpuMmioReads, 1);
            return (
                bus.read_device(dispatch, address, width) & mask(width),
                latency,
            );
        }
        let value = if address == BIU {
            self.cache.control
        } else {
            bus.read(address, width)
        };
        (value & mask(width), latency)
    }

    #[inline(always)]
    pub(super) fn load_memory<B: Bus>(&mut self, bus: &mut B, mem: Mem, access: Access) -> Outcome {
        let address = mem.address(self);
        self.end_overlap(mem.rs);
        // A fault retires even a matching load; only a valid read replaces it.
        let Some((start, width)) = access.span(address) else {
            return self.trap(Exception::Load(address));
        };
        let consecutive = self.load.is_some();
        let old = self.registers.gpr[mem.rt];
        let previous = self.replace_load(bus, mem.rt).unwrap_or(old);
        let (data, latency) = self.read_data(bus, start, width, consecutive, LoadTarget::Gpr);
        let value = access.load_value(width, data, previous);
        if B::TRACKS_VERTICES {
            let from = physical(start);
            match width {
                4 => bus.follow_vertex(Move::Load(from, mem.rt)),
                2 if matches!(access, Access::Half | Access::SignedHalf) => {
                    bus.follow_vertex(Move::LoadHalf(from, mem.rt, value));
                }
                _ => bus.follow_vertex(Move::LoadOther(mem.rt)),
            }
        }
        self.load = Some(Load {
            reg: mem.rt,
            value,
            latency,
        });
        Ok(Flow::Next)
    }

    #[inline(always)]
    pub(super) fn store_memory<B: Bus>(
        &mut self,
        bus: &mut B,
        mem: Mem,
        access: Access,
    ) -> Outcome {
        let address = mem.address(self);
        self.end_overlap(mem.rs);
        self.end_overlap(mem.rt);
        // Stores source the live GPR, never the pending load. As for SWC2,
        // retire that load after the transaction or alignment check.
        let result = if let Some((start, width)) = access.span(address) {
            let mut value = self.registers.gpr[mem.rt];
            if matches!(access, Access::Left) {
                value >>= 8 * (4 - width);
            }
            if B::TRACKS_VERTICES && !self.isolated() {
                let to = physical(start);
                match width {
                    4 => bus.follow_vertex(Move::Store(self.source(mem.rt), to)),
                    2 if matches!(access, Access::Half) => {
                        bus.follow_vertex(Move::StoreHalf(self.source(mem.rt), to));
                    }
                    _ => bus.follow_vertex(Move::StoreOther(to)),
                }
            }
            self.write_data(bus, start, width, value);
            Ok(Flow::Next)
        } else {
            Err(Exception::Store(address))
        };
        self.commit_load(None);
        result
    }

    /// Whether stores go to the instruction cache instead of the bus.
    #[inline(always)]
    pub(super) fn isolated(&self) -> bool {
        self.cop0[SR] & 0x10000 != 0
    }

    #[inline(always)]
    pub(super) fn write_data(&mut self, bus: &mut impl Bus, start: u32, width: u32, value: u32) {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::CpuDataWrites, 1);
        let value = value & mask(width);
        if self.isolated() {
            if let Some(line) = self.cache.isolate(start, value) {
                self.registers.lines[line] = Place::held(&self.cache.lines[line]);
            }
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
                #[cfg(feature = "profile")]
                crate::profile::add(crate::profile::Counter::CpuMmioWrites, 1);
                if bus.write_quietly(self.cycles, address, value) {
                    return;
                }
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
        let mut valid = 0u32;
        for (i, slot) in self.0.iter().enumerate() {
            valid |= u32::from(slot.address & 2 == 0) << i;
        }
        w.write(&(self.0[0].address & !15))?;
        w.write(&valid)?;
        w.write(&self.0.map(|slot| slot.data))
    }

    fn decode(r: &mut Reader<'_>) -> retroflux_state::Result<Self> {
        let tag: u32 = r.read()?;
        let pos = r.position();
        let valid: u32 = r.read()?;
        if tag & 15 != 0 || valid > 15 {
            return Err(Error::new(
                pos - 4,
                Kind::Invariant("invalid instruction cache tag or valid mask"),
            ));
        }
        let words: [u32; 4] = r.read()?;
        let mut line = Self(words.map(|data| Slot { address: 0, data }));
        line.retag(tag, valid);
        Ok(line)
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
            let tag = line.0[0].address & !15;
            let untagged = tag == 0 && line.0.iter().all(|s| s.address & 2 != 0);
            if !untagged && tag & 0xfff != (i as u32) << 4 {
                return Err(Error::new(
                    offset + u32::SIZE + i * Line::SIZE,
                    Kind::Invariant("invalid instruction cache tag or valid mask"),
                ));
            }
        }
        Ok(Self { control, lines })
    }
}
