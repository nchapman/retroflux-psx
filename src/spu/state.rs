use super::{CYCLES_PER_SAMPLE, MAX_PENDING, Noise, RAM_MASK, Ram, Reverb, Spu, Sweep, Voice};
use retroflux_dsp::StereoQueue;
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

const RAM_BYTES: usize = (RAM_MASK + 1) * u16::SIZE;
const SAMPLE_BYTES: usize = <[i16; 2]>::SIZE;

impl State for Spu {
    const SIZE: usize = 24 * Voice::SIZE
        + 2 * Sweep::SIZE
        + (32 + 16) * u16::SIZE
        + 3 * u32::SIZE
        + u16::SIZE
        + bool::SIZE
        + RAM_BYTES
        + 2 * u32::SIZE
        + u16::SIZE
        + Reverb::SIZE
        + u32::SIZE
        + u16::SIZE
        + MAX_PENDING * SAMPLE_BYTES;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        if !self.is_settled() {
            let mut settled = self.clone();
            settled.settle();
            return settled.encode(w);
        }
        w.write(&self.voices)?;
        w.write(&self.master)?;
        w.write(&self.global)?;
        w.write(&self.aux)?;
        w.write(&self.key_on)?;
        w.write(&self.key_off)?;
        w.write(&(self.transfer as u32))?;
        w.write(&(self.capture as u16))?;
        w.write(&self.ram.asserted)?;
        for word in &self.ram.words {
            w.bytes(&word.to_le_bytes())?;
        }
        w.write(&self.noise.divider)?;
        w.write(&self.noise.counter)?;
        w.write(&self.noise.bits)?;
        self.reverb.encode(w)?;
        w.write(&self.elapsed)?;
        w.write(&(self.output.len() as u16))?;
        for pair in self.output.iter() {
            w.write(pair)?;
        }
        w.bytes(
            &[0; MAX_PENDING * SAMPLE_BYTES][..(MAX_PENDING - self.output.len()) * SAMPLE_BYTES],
        )
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let offset = r.position();
        let voices = r.read()?;
        let master = r.read()?;
        let global: [u16; 32] = r.read()?;
        let aux = r.read()?;
        let key_on: u32 = r.read()?;
        let key_off: u32 = r.read()?;
        // Mixing clears the strobes, not the readable register halves.
        for (keys, halves) in [(key_on, &global[4..6]), (key_off, &global[6..8])] {
            for (i, &value) in halves.iter().enumerate() {
                let pending = (keys >> (i * 16)) as u16;
                if pending != 0 && pending != value {
                    return Err(Error::new(
                        offset,
                        Kind::Invariant("invalid SPU key strobe"),
                    ));
                }
            }
        }
        let transfer = r.read::<u32>()? as usize;
        let capture = usize::from(r.read::<u16>()?);
        let asserted = r.read()?;
        let irq_address = usize::from(global[0x12]) * 4;
        let irq_enabled = global[0x15] & 0x40 != 0;
        if transfer > RAM_MASK
            || capture >= 512
            || (asserted && !irq_enabled)
            || (irq_enabled && transfer == irq_address && !asserted)
        {
            return Err(Error::new(
                offset,
                Kind::Invariant("invalid SPU RAM cursor or IRQ"),
            ));
        }
        let words = r
            .bytes(RAM_BYTES)?
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect();
        let ram = Ram {
            words,
            irq_address,
            irq_enabled,
            asserted,
        };
        let noise = Noise {
            divider: r.read()?,
            counter: r.read()?,
            bits: r.read()?,
        };
        let reverb = Reverb::decode(r, usize::from(global[0x11]) * 4, capture)?;
        let elapsed = r.read()?;
        let count = usize::from(r.read::<u16>()?);
        if noise.divider >= 0x8000
            || noise.counter >= 8
            || elapsed >= CYCLES_PER_SAMPLE
            || count > MAX_PENDING
        {
            return Err(Error::new(
                offset,
                Kind::Invariant("invalid SPU clock or sample count"),
            ));
        }
        let mut output = StereoQueue::default();
        for _ in 0..count {
            output.try_push(r.read()?);
        }
        if r.bytes((MAX_PENDING - count) * SAMPLE_BYTES)?
            .iter()
            .any(|&b| b != 0)
        {
            return Err(Error::new(
                r.position(),
                Kind::Invariant("SPU output padding"),
            ));
        }
        Ok(Self {
            ram,
            voices,
            master,
            global,
            aux,
            key_on,
            key_off,
            transfer,
            capture,
            noise,
            reverb,
            elapsed,
            waiting: Default::default(),
            output,
        })
    }
}
