//! PlayStation sound processor, ported from Mednafen / Beetle PSX
//! `mednafen/psx/spu.c` and `spu.h` at 0e58788ab10521f18a96c5b0a956589044a7c6c1.
//! Credit to the Mednafen Team and Beetle PSX contributors (GPL-2.0-or-later).
//!
//! Advance through the access timestamp **before** each register or DMA access.
//! Sample edges consume one stereo pair from the CD controller (even when muted).
//! Poll [`Spu::irq_asserted`] after accesses and sample edges; SPUSTAT is delayed.
//! Draining output does not disturb the sample clock, capture rings or filters.

mod block;
mod envelope;
mod gaussian;
mod reverb;
mod state;
#[cfg(test)]
mod tests;
mod voice;

use crate::saturate_pcm as sat;
use block::Waiting;
use envelope::Sweep;
use retroflux_dsp::StereoQueue;
use reverb::Reverb;
use voice::Voice;

/// Stock 33.8688 MHz machine cycles per 44.1 kHz stereo sample.
pub const CYCLES_PER_SAMPLE: u32 = 768;
const MAX_PENDING: usize = 4096;
const RAM_MASK: usize = 0x3ffff; // RAM addresses here are halfwords.

#[derive(Clone)]
struct Ram {
    words: Box<[u16]>,
    irq_address: usize,
    irq_enabled: bool,
    asserted: bool,
}

impl Default for Ram {
    fn default() -> Self {
        Self {
            words: vec![0; RAM_MASK + 1].into_boxed_slice(),
            irq_address: 0,
            irq_enabled: false,
            asserted: false,
        }
    }
}

impl Ram {
    fn check(&mut self, address: usize) {
        self.asserted |= self.irq_enabled && self.irq_address == address;
    }

    fn read(&mut self, address: usize) -> u16 {
        self.check(address);
        self.words[address]
    }

    fn write(&mut self, address: usize, value: u16) {
        self.check(address);
        self.words[address] = value;
    }
}

#[derive(Clone, Default)]
struct Noise {
    divider: u32,
    counter: u32,
    bits: u16,
}

impl Noise {
    fn clock(&mut self, control: u16) {
        let rate = u32::from(control >> 8 & 63);
        self.divider += (2 << (rate >> 2)).min(0x8000);
        if self.divider < 0x8000 {
            return;
        }
        self.divider = 0;
        self.counter += if rate >= 60 { 8 } else { 4 + (rate & 3) };
        if self.counter >= 8 {
            self.counter &= 7;
            let x = self.bits;
            self.bits = (x << 1) | ((1 ^ (x >> 15) ^ (x >> 12) ^ (x >> 11) ^ (x >> 10)) & 1);
        }
    }
}

/// One powered SPU, including 512 KiB of sound RAM and undrained output.
#[derive(Clone, Default)]
pub struct Spu {
    ram: Ram,
    voices: [Voice; 24],
    master: [Sweep; 2],
    global: [u16; 32], // Halfwords relative to 0x1f80_1d80.
    aux: [u16; 16],
    key_on: u32,
    key_off: u32,
    transfer: usize,
    capture: usize,
    noise: Noise,
    reverb: Reverb,
    elapsed: u32,
    waiting: Waiting,
    output: StereoQueue<MAX_PENDING>,
}

impl Spu {
    /// Live interrupt level; cleared by disabling SPU IRQ in SPUCNT.
    pub fn irq_asserted(&self) -> bool {
        self.ram.asserted
    }

    /// Read a halfword at a physical address. Reading the data port advances it.
    pub fn read(&mut self, address: u32) -> u16 {
        self.settle();
        let offset = address as usize & 0x3fe;
        match offset {
            0..0x180 => self.voices[offset / 16].read(offset % 16 / 2),
            0x1a8 => self.read_data(),
            0x1b8 | 0x1ba => self.master[(offset / 2) & 1].current,
            0x1bc => 0,
            0x180..0x1c0 => self.global[(offset - 0x180) / 2],
            0x1c0..0x200 => self.reverb.regs[(offset - 0x1c0) / 2],
            0x200..0x260 => self.voices[(offset - 0x200) / 4].volume[(offset / 2) & 1].current,
            0x260..0x280 => self.aux[(offset - 0x260) / 2],
            _ => 0xffff,
        }
    }

    /// Write a physical register. Key strobes take effect after the next mix;
    /// at stock CPU speed the last write to each half wins.
    pub fn write(&mut self, address: u32, value: u16) {
        self.settle();
        let offset = address as usize & 0x3fe;
        match offset {
            0..0x180 => self.voices[offset / 16].write(offset % 16 / 2, value),
            0x180..0x1c0 => {
                self.global[(offset - 0x180) / 2] = value;
                let word = usize::from(value) * 4;
                match offset {
                    0x188 | 0x18a | 0x18c | 0x18e => {
                        let keys = if offset < 0x18c {
                            &mut self.key_on
                        } else {
                            &mut self.key_off
                        };
                        let shift = (offset & 2) * 8;
                        *keys = (*keys & !(0xffff << shift)) | (u32::from(value) << shift);
                    }
                    0x1a2 => self.reverb.set_base(word),
                    0x1a4 => self.ram.irq_address = word,
                    0x1a6 => self.transfer = word,
                    0x1a8 => self.write_data(value),
                    0x1aa => {
                        self.ram.irq_enabled = value & 0x40 != 0;
                        self.ram.asserted &= self.ram.irq_enabled;
                    }
                    0x1b8 | 0x1ba => self.master[(offset / 2) & 1].current = value,
                    _ => {}
                }
                if matches!(offset, 0x1a4 | 0x1a6 | 0x1aa) {
                    self.ram.check(self.transfer);
                }
            }
            0x1c0..0x200 => self.reverb.regs[(offset - 0x1c0) / 2] = value,
            0x200..0x260 => {
                self.voices[(offset - 0x200) / 4].volume[(offset / 2) & 1].current = value
            }
            0x260..0x280 => self.aux[(offset - 0x260) / 2] = value,
            _ => {}
        }
    }

    fn advance_port(&mut self) {
        self.transfer = (self.transfer + 1) & RAM_MASK;
        self.ram.check(self.transfer);
    }

    fn read_data(&mut self) -> u16 {
        let value = self.ram.read(self.transfer);
        self.advance_port();
        value
    }

    fn write_data(&mut self, value: u16) {
        self.ram.write(self.transfer, value);
        self.advance_port();
    }

    /// DMA channel 4, low halfword first. The port is always ready.
    pub fn dma_write(&mut self, value: u32) {
        self.settle();
        self.write_data(value as u16);
        self.write_data((value >> 16) as u16);
    }

    /// DMA channel 4 read, sharing the CPU data-port cursor.
    pub fn dma_read(&mut self) -> u32 {
        self.settle();
        let low = u32::from(self.read_data());
        low | (u32::from(self.read_data()) << 16)
    }

    pub(crate) fn irq_enabled(&self) -> bool {
        self.ram.irq_enabled
    }

    /// Cycles remaining until the next sample edge, in 1..=768.
    pub fn cycles_until_sample(&self) -> u32 {
        CYCLES_PER_SAMPLE - self.elapsed
    }

    /// Advance by elapsed CPU cycles with silent CD input.
    pub fn advance(&mut self, cycles: u32) {
        self.advance_with_cd(cycles, || [0; 2]);
    }

    /// Advance by elapsed CPU cycles, pulling CD-DA/XA once per due sample.
    pub fn advance_with_cd(&mut self, mut cycles: u32, mut cd: impl FnMut() -> [i16; 2]) {
        while cycles >= self.cycles_until_sample() {
            cycles -= self.cycles_until_sample();
            self.elapsed = 0;
            self.queue(cd());
        }
        self.elapsed += cycles;
    }

    /// Drain completed stereo frames in chronological order. Drain once per
    /// video frame; only the first 4096 pairs between drains are retained.
    pub fn drain_samples(&mut self) -> impl Iterator<Item = [i16; 2]> + '_ {
        self.settle();
        self.output.drain(self.output.len())
    }

    /// Submit all pending pairs in order as one borrowed batch, even if empty.
    /// A failed submission consumes the batch too.
    pub fn drain_batch<T>(&mut self, write: impl FnOnce(&[[i16; 2]]) -> T) -> T {
        self.settle();
        self.output.drain_batch(write)
    }

    /// Replace the previous frame with all pending pairs in chronological order.
    /// Reuse the destination's capacity. An empty drain clears the destination.
    pub fn drain_frame(&mut self, frame: &mut Vec<[i16; 2]>) {
        frame.clear();
        self.drain_batch(|pairs| frame.extend_from_slice(pairs));
    }

    fn mask(&self, index: usize) -> u32 {
        u32::from(self.global[index]) | (u32::from(self.global[index + 1]) << 16)
    }

    fn mix(&mut self, cd: [i16; 2]) {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::SpuMixes, 1);
        let control = self.global[0x15];
        let half = self.global[0x16] == 4 && self.capture & 0x100 != 0;
        self.global[0x17] =
            (control & 63) | (u16::from(self.ram.asserted) << 6) | (u16::from(half) << 11);
        let (mut dry, mut wet) = self.mix_voices(control);
        if control & 0x4000 == 0 {
            dry = [0; 2];
            wet = [0; 2];
        }
        for ch in 0..2 {
            self.ram.write(ch * 0x200 + self.capture, cd[ch] as u16);
            if control & 1 != 0 {
                let input = (i32::from(cd[ch]) * i32::from(self.global[24 + ch] as i16)) >> 15;
                dry[ch] += input;
                if control & 4 != 0 {
                    wet[ch] += input;
                }
            }
        }
        self.capture = (self.capture + 1) & 511;
        self.noise.clock(control);
        let echo = self.reverb.run(
            &mut self.ram,
            wet.map(sat),
            control & 128 != 0,
            self.global[2] | self.global[3] != 0,
        );
        let pair = std::array::from_fn(|ch| {
            let echo = (i32::from(echo[ch]) * i32::from(self.global[2 + ch] as i16)) >> 15;
            self.finish(ch, dry[ch] + echo)
        });
        // The machine drains once per frame. Keep clocking hardware even if a
        // standalone caller fails to drain before the snapshot buffer fills.
        self.output.try_push(pair);
    }

    // Master volume and headroom.
    fn finish(&mut self, ch: usize, sample: i32) -> i16 {
        let out = sat(self.master[ch].apply(i32::from(sat(sample)), self.global[ch]));
        ((i32::from(out) * 3 + 2) >> 2) as i16
    }

    fn mix_voices(&mut self, control: u16) -> ([i32; 2], [i32; 2]) {
        let fm = self.mask(8) & !1;
        let noise = self.mask(10);
        let send = self.mask(12);
        let mut end = self.mask(14);
        let mut dry = [0; 2];
        let mut wet = [0; 2];
        let mut previous = 0;
        for (i, voice) in self.voices.iter_mut().enumerate() {
            let bit = 1 << i;
            let key_on = self.key_on & bit != 0;
            let noisy = noise & bit != 0;
            // Released non-looping voices freeze, but captures still receive
            // silence. With IRQ enabled even a silent decoder must walk RAM.
            if !self.ram.irq_enabled && !key_on && !noisy && voice.silent() {
                previous = 0;
            } else {
                #[cfg(feature = "profile")]
                crate::profile::add(crate::profile::Counter::SpuVoiceSteps, 1);
                if voice.decode(&mut self.ram, noisy) {
                    end |= bit;
                }
                let modulation = if fm & bit != 0 { previous } else { 0 };
                if !key_on && voice.advance_released(modulation) {
                    #[cfg(feature = "profile")]
                    crate::profile::add(crate::profile::Counter::SpuReleasedSteps, 1);
                    previous = 0;
                } else {
                    previous = voice.sample(noisy.then_some(self.noise.bits as i16));
                    for ch in 0..2 {
                        let out = voice.volume[ch].apply(previous, voice.read(ch));
                        dry[ch] += out;
                        if send & bit != 0 {
                            wet[ch] += out;
                        }
                    }
                    voice.advance(
                        modulation,
                        key_on,
                        self.key_off & bit != 0,
                        control & 0x8000 != 0,
                    );
                    if key_on {
                        end &= !bit;
                    }
                }
            }
            if i == 1 || i == 3 {
                self.ram
                    .write(0x400 + (i / 2) * 0x200 + self.capture, previous as u16);
            }
        }
        self.global[14] = end as u16;
        self.global[15] = (end >> 16) as u16;
        self.key_on = 0;
        self.key_off = 0;
        (dry, wet)
    }
}
