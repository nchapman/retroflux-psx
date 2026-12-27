//! Four-sample ADPCM decoder and pitch/interpolation pipeline.
use super::{
    RAM_MASK, Ram,
    envelope::{Envelope, Sweep},
    gaussian, sat,
};
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

#[derive(Clone, Debug, Default)]
pub(super) struct Voice {
    regs: [u16; 6],
    pub volume: [Sweep; 2],
    envelope: Envelope,
    sustain_threshold: u16,
    pub loop_address: usize,
    manual_loop: bool,
    pub address: usize,
    pub header: u16,
    history: [i32; 2],
    decoded: [i16; 32],
    read_pos: usize,
    available: usize,
    delay: u8,
    phase: usize,
}

impl Voice {
    pub fn read(&self, index: usize) -> u16 {
        match index {
            6 => self.envelope.level,
            7 => (self.loop_address >> 2) as u16,
            _ => self.regs[index],
        }
    }

    pub fn write(&mut self, index: usize, value: u16) {
        match index {
            4 | 5 => {
                self.regs[index] = value;
                // Power-on leaves the cached threshold at zero until the
                // first write to either ADSR register, even a write of zero.
                self.sustain_threshold = ((self.regs[4] & 15) + 1) << 11;
            }
            6 => self.envelope.level = value,
            7 => {
                self.loop_address = usize::from(value) * 4;
                self.manual_loop = true;
            }
            _ => self.regs[index] = value,
        }
    }

    pub fn silent(&self) -> bool {
        self.envelope.released() && self.header & 0x200 == 0 && self.delay == 0
    }

    /// Return the delayed block-end flag. A stalled decoder tests the last
    /// fetched address, not the next (possibly not yet started) block.
    #[inline(always)]
    pub fn decode(&mut self, ram: &mut Ram, noise: bool) -> bool {
        // A full decoder can still clear the manual loop latch during
        // startup or raise an IRQ from its last fetch address.
        if self.available >= 11 && self.delay == 0 && !ram.irq_enabled {
            return false;
        }
        self.run_decoder(ram, noise)
    }

    #[inline(never)]
    fn run_decoder(&mut self, ram: &mut Ram, noise: bool) -> bool {
        if self.delay != 0 {
            self.manual_loop = false;
        }
        if self.available >= 11 {
            let last = self.address.wrapping_sub(1) & RAM_MASK;
            ram.check(last);
            ram.check(last & !7);
            return false;
        }
        let end = self.address & 7 == 0 && self.header & 0x100 != 0;
        if end {
            self.address = self.loop_address & !7;
            if self.header & 0x200 == 0 && !noise {
                self.envelope.stop();
            }
        }
        ram.check(self.address);
        ram.check(self.address & !7);
        if self.address & 7 == 0 {
            self.header = ram.words[self.address];
            if self.header & 0x400 != 0 && !self.manual_loop {
                self.loop_address = self.address;
            }
            self.address += 1;
        }
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::SpuAdpcmWords, 1);
        let mut data = ram.words[self.address];
        self.address = (self.address + 1) & RAM_MASK;
        let mut shift = self.header & 15;
        if shift > 12 {
            shift = 8;
            data &= 0x8888;
        }
        // Unpack independently before applying any history-dependent filter.
        // Even unfiltered words seed the history of the following block.
        let mut samples: [i16; 4] = std::array::from_fn(|i| {
            let nibble = data >> (i * 4);
            ((nibble << 12) as i16) >> shift
        });
        let coefficients = match self.header >> 4 & 15 {
            1 => Some((60, 0)),
            2 => Some((115, -52)),
            3 => Some((98, -55)),
            4 => Some((122, -60)),
            _ => None,
        };
        if let Some((a, b)) = coefficients {
            let [mut recent, mut older] = self.history;
            for sample in &mut samples {
                *sample = sat(i32::from(*sample) + ((recent * a) >> 6) + ((older * b) >> 6));
                older = recent;
                recent = i32::from(*sample);
            }
        }
        self.history = [i32::from(samples[3]), i32::from(samples[2])];
        for (i, sample) in samples.into_iter().enumerate() {
            self.decoded[(self.read_pos + self.available + i) & 31] = sample;
        }
        self.available += 4;
        end
    }

    /// Released, with nothing left that sweeps. Only a key strobe ends that.
    pub fn is_resting(&self) -> bool {
        self.delay == 0 && (self.regs[0] | self.regs[1]) & 0x8000 == 0 && self.envelope.released()
    }

    // Called after decoder/IRQ processing, with no key-on. Key-off and
    // disabling the SPU both leave a fully released envelope unchanged.
    pub fn advance_released(&mut self, modulation: i32) -> bool {
        if !self.is_resting() || !self.envelope.clock_released(self.regs[5]) {
            return false;
        }
        self.settle_volume();
        self.advance_pitch(modulation);
        true
    }

    pub fn sample(&self, noise: Option<i16>) -> i32 {
        let signal = if let Some(value) = noise {
            i32::from(value)
        } else {
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::SpuInterpolations, 1);
            let mut sum = 0;
            for (i, tap) in gaussian::taps(self.phase >> 4).into_iter().enumerate() {
                sum += i32::from(self.decoded[(self.read_pos + i) & 31]) * tap;
            }
            sum >> 15
        };
        (signal * i32::from(self.envelope.level as i16)) >> 15
    }

    fn advance_pitch(&mut self, modulation: i32) {
        let pitch = self.regs[2];
        // Only the modulation product treats the carrier pitch as signed.
        let step = i32::from(pitch) + ((i32::from(pitch as i16) * modulation) >> 15);
        self.phase += (step as usize).min(0x3fff);
        let used = self.phase >> 12;
        self.phase &= 0xfff;
        self.read_pos = (self.read_pos + used) & 31;
        self.available -= used;
    }

    // Unmodulated.
    fn pitch_step(&self) -> usize {
        usize::from(self.regs[2]).min(0x3fff)
    }

    /// How long it can go on without [`Self::decode`], from the sample that it
    /// just decoded for. At least 1.
    pub fn samples_before_decoding(&self) -> usize {
        let step = self.pitch_step();
        let Some(spare) = self.available.checked_sub(10).filter(|&spare| spare != 0) else {
            return 1;
        };
        if step == 0 {
            return usize::MAX;
        }
        ((spare << 12) - self.phase).div_ceil(step)
    }

    /// Move on by `count` samples, no more than the above.
    pub fn skip(&mut self, count: usize) {
        self.phase += count * self.pitch_step();
        let used = self.phase >> 12;
        self.phase &= 0xfff;
        self.read_pos = (self.read_pos + used) & 31;
        self.available -= used;
    }

    /// The rest of what `count` of [`Self::advance_released`] do.
    pub fn rest(&mut self, count: usize) {
        if count != 0 {
            self.settle_volume();
            self.envelope.rest(self.regs[5], count);
        }
    }

    // Without sweeps.
    fn settle_volume(&mut self) {
        for (volume, control) in self.volume.iter_mut().zip(self.regs) {
            volume.current = control << 1;
        }
    }

    pub fn advance(&mut self, modulation: i32, on: bool, off: bool, enabled: bool) {
        if self.delay != 0 {
            self.delay -= 1;
        } else {
            self.envelope
                .clock(self.regs[4], self.regs[5], self.sustain_threshold);
            self.advance_pitch(modulation);
        }
        if off && self.delay < 3 {
            self.envelope.key_off();
        }
        if on {
            self.envelope = Envelope::default();
            self.delay = 4;
            self.phase = 0;
            self.history = [0; 2];
            self.available = 0;
            self.read_pos = 0;
            self.header = 0;
            self.address = (usize::from(self.regs[3]) * 4) & !7;
            self.manual_loop = false;
        }
        if !enabled {
            self.envelope.stop();
        }
    }
}

impl State for Voice {
    const SIZE: usize = <[u16; 6]>::SIZE
        + 2 * Sweep::SIZE
        + Envelope::SIZE
        + u16::SIZE
        + 2 * u32::SIZE
        + bool::SIZE
        + u16::SIZE
        + 2 * i16::SIZE
        + 32 * i16::SIZE
        + 3 * u8::SIZE
        + u16::SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.regs)?;
        w.write(&self.volume)?;
        w.write(&self.envelope)?;
        w.write(&self.sustain_threshold)?;
        w.write(&(self.loop_address as u32))?;
        w.write(&self.manual_loop)?;
        w.write(&(self.address as u32))?;
        w.write(&self.header)?;
        w.write(&self.history.map(|sample| sample as i16))?;
        w.write(&self.decoded)?;
        w.write(&(self.read_pos as u8))?;
        w.write(&(self.available as u8))?;
        w.write(&self.delay)?;
        w.write(&(self.phase as u16))
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let offset = r.position();
        let voice = Self {
            regs: r.read()?,
            volume: r.read()?,
            envelope: r.read()?,
            sustain_threshold: r.read()?,
            loop_address: r.read::<u32>()? as usize,
            manual_loop: r.read()?,
            address: r.read::<u32>()? as usize,
            header: r.read()?,
            history: r.read::<[i16; 2]>()?.map(i32::from),
            decoded: r.read()?,
            read_pos: usize::from(r.read::<u8>()?),
            available: usize::from(r.read::<u8>()?),
            delay: r.read()?,
            phase: usize::from(r.read::<u16>()?),
        };
        let unwritten = voice.sustain_threshold == 0 && voice.regs[4..] == [0, 0];
        // The ADPCM writer advances four slots only when fewer than 11 remain.
        if voice.address > RAM_MASK
            || voice.loop_address > RAM_MASK
            || voice.loop_address & 3 != 0
            || voice.read_pos >= 32
            || voice.available > 14
            || (voice.read_pos + voice.available) & 3 != 0
            || voice.delay > 4
            || voice.phase >= 4096
            || (!unwritten && voice.sustain_threshold != ((voice.regs[4] & 15) + 1) << 11)
        {
            return Err(Error::new(offset, Kind::Invariant("invalid SPU voice")));
        }
        Ok(voice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unfiltered_nibbles_are_signed_independently_and_seed_the_next_block() {
        let mut ram = Ram::default();
        ram.words[7] = 0x87f1;
        ram.words[8] = 0x001c; // predictor 1, shift 12
        let mut voice = Voice {
            address: 7,
            header: 12,
            read_pos: 28,
            ..Voice::default()
        };
        voice.decode(&mut ram, false);
        assert_eq!(voice.decoded[28..], [1, -1, 7, -8]);
        assert_eq!(voice.history, [-8, 7]);
        voice.decode(&mut ram, false);
        assert_eq!(voice.decoded[..4], [-8; 4]);
        assert_eq!(voice.available, 8);
    }

    #[test]
    fn full_decoder_holds_position_but_observes_startup_and_irq() {
        let mut ram = Ram::default();
        let mut voice = Voice {
            address: 16,
            available: 12,
            manual_loop: true,
            ..Voice::default()
        };
        voice.decode(&mut ram, false);
        assert!(voice.manual_loop);
        voice.delay = 1;
        voice.decode(&mut ram, false);
        assert!(!voice.manual_loop);
        voice.delay = 0;
        ram.irq_enabled = true;
        ram.irq_address = 8; // aligned block of the last word, not the next
        voice.decode(&mut ram, false);
        assert!(ram.asserted);
        assert_eq!((voice.address, voice.available), (16, 12));
    }
}
