//! The ADSR and volume sweep units share the same rate generator.
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

#[derive(Clone, Debug, Default)]
struct Divider(u32);

impl Divider {
    // Slow rates reduce the divider step rather than the level delta. The
    // all-ones rate freezes the divider only when its step rounds to zero.
    fn clock(
        &mut self,
        rate: u16,
        stop: u16,
        exp: bool,
        down: bool,
        negative: bool,
        current: u16,
    ) -> Option<i32> {
        let mut delta = 7 - i32::from(rate & 3);
        if negative {
            delta = !delta;
        }
        delta <<= 0x2f_u16.saturating_sub(rate) / 4;
        let mut step = 32768u32 >> (rate.saturating_sub(0x2c) / 4);
        if exp && down {
            delta = (delta * i32::from(current as i16)) >> 15;
        } else if exp && current & 0x7fff >= 0x6000 {
            match rate {
                0..0x28 => delta >>= 2,
                0x28..0x2c => {
                    delta >>= 1;
                    step >>= 1;
                }
                _ => step >>= 2,
            }
        }
        self.0 += step.max(u32::from(rate < stop));
        if self.0 < 0x8000 {
            return None;
        }
        self.0 = 0;
        Some(delta)
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Sweep {
    pub current: u16,
    divider: Divider,
}

impl Sweep {
    /// Mix using the previous volume before applying this edge's sweep.
    pub fn apply(&mut self, input: i32, control: u16) -> i32 {
        let out = (input * i32::from(self.current as i16)) >> 15;
        if control & 0x8000 == 0 {
            self.current = control << 1;
        } else {
            self.clock(control);
        }
        out
    }

    /// [`Self::apply`] to each of `input`.
    pub fn apply_all(&mut self, input: &[i32], control: u16, out: &mut [i32]) {
        let Some((&first, rest)) = input.split_first() else {
            return;
        };
        out[0] = self.apply(first, control);
        let out = &mut out[1..];
        if control & 0x8000 == 0 {
            let volume = i32::from(self.current as i16);
            for (out, input) in out.iter_mut().zip(rest) {
                *out = (input * volume) >> 15;
            }
        } else {
            for (out, &input) in out.iter_mut().zip(rest) {
                *out = self.apply(input, control);
            }
        }
    }

    fn clock(&mut self, control: u16) {
        let exp = control & 0x4000 != 0;
        let down = control & 0x2000 != 0;
        let inverse = control & 0x1000 != 0;
        let polarity = if inverse { u16::MAX } else { 0 };
        let old = self.current;
        if down && !(inverse && exp) && (old == 0 || (old ^ polarity) & 0x8000 != 0) {
            self.current = 0;
            return;
        }
        let level = if exp && down { old } else { old ^ polarity };
        let Some(delta) = self.divider.clock(
            control & 127,
            127,
            exp,
            down,
            (down ^ inverse) || (down && exp),
            level,
        ) else {
            return;
        };
        if down || old ^ polarity != 0x7fff {
            self.current = old.wrapping_add(delta as u16);
            if !down && (self.current ^ old) & (self.current ^ polarity) & 0x8000 != 0 {
                self.current = 0x7fff ^ polarity;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Phase {
    #[default]
    Attack = 0,
    Decay = 1,
    Sustain = 2,
    Release = 3,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Envelope {
    phase: Phase,
    pub level: u16,
    divider: Divider,
}

impl Envelope {
    pub fn released(&self) -> bool {
        self.phase == Phase::Release && self.level == 0
    }

    pub fn clock_released(&mut self, high: u16) -> bool {
        if !self.released() {
            return false;
        }
        // A decreasing envelope cannot leave zero. The divider still
        // advances and remains observable after a level write or restore.
        self.divider
            .clock((high & 31) * 4, 124, high & 32 != 0, true, true, 0);
        true
    }

    /// [`Self::clock_released`] `count` times, while [`Self::released`].
    pub fn rest(&mut self, high: u16, count: usize) {
        let rate = u32::from(high & 31) * 4;
        let step = (0x8000 >> (rate.saturating_sub(0x2c) / 4)).max(u32::from(rate < 124));
        let divider = &mut self.divider.0;
        let count = count as u32;
        // It starts again from zero, whatever it is beyond the limit.
        let first = (0x8000 - *divider).div_ceil(step.max(1));
        if step == 0 || count < first {
            *divider += count * step;
        } else {
            *divider = (count - first) % 0x8000_u32.div_ceil(step) * step;
        }
    }

    pub fn stop(&mut self) {
        self.phase = Phase::Release;
        self.level = 0;
    }

    pub fn key_off(&mut self) {
        if self.phase != Phase::Release {
            self.phase = Phase::Release;
            self.divider.0 = 0;
        }
    }

    pub fn clock(&mut self, low: u16, high: u16, sustain_threshold: u16) {
        use Phase::*;
        if self.phase == Attack && self.level == 0x7fff {
            self.phase = Decay;
        }
        let (rate, stop, exp, down) = match self.phase {
            Attack => (low >> 8 & 127, 127, low & 0x8000 != 0, false),
            Decay => ((low >> 4 & 15) * 4, 124, true, true),
            Sustain => (high >> 6 & 127, 127, high & 0x8000 != 0, high & 0x4000 != 0),
            Release => ((high & 31) * 4, 124, high & 32 != 0, true),
        };
        let old = self.level;
        let Some(delta) = self.divider.clock(rate, stop, exp, down, down, old) else {
            return;
        };
        self.level = old.wrapping_add(delta as u16);
        if self.level & 0x8000 != 0 && (self.phase != Attack || old & 0x8000 == 0) {
            self.level = if down { 0 } else { 0x7fff };
        }
        if self.phase == Decay && self.level < sustain_threshold {
            self.phase = Sustain;
        }
    }
}

impl State for Divider {
    const SIZE: usize = u16::SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&(self.0 as u16))
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let value = r.read::<u16>()?;
        if value >= 0x8000 {
            return Err(Error::new(
                r.position() - 2,
                Kind::Invariant("invalid SPU divider"),
            ));
        }
        Ok(Self(u32::from(value)))
    }
}

impl State for Sweep {
    const SIZE: usize = u16::SIZE + Divider::SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.current)?;
        w.write(&self.divider)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self {
            current: r.read()?,
            divider: r.read()?,
        })
    }
}

impl State for Envelope {
    const SIZE: usize = u8::SIZE + u16::SIZE + Divider::SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&(self.phase as u8))?;
        w.write(&self.level)?;
        w.write(&self.divider)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let phase = match r.read()? {
            0 => Phase::Attack,
            1 => Phase::Decay,
            2 => Phase::Sustain,
            3 => Phase::Release,
            value => {
                return Err(Error::new(
                    r.position() - 1,
                    Kind::Invalid {
                        field: "ADSR phase",
                        value,
                    },
                ));
            }
        };
        Ok(Self {
            phase,
            level: r.read()?,
            divider: r.read()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resting_is_the_same_as_clocking_a_released_voice() {
        // The exponential bit changes nothing at level zero, but goes along.
        for high in 0..64 {
            for start in (0..0x8000).step_by(0x123).chain([1, 0x7fff]) {
                let mut stepped = Envelope::default();
                stepped.stop();
                stepped.divider.0 = start;
                let begun = stepped.clone();
                for count in 0..=600 {
                    let mut rested = begun.clone();
                    rested.rest(high, count);
                    let context = (high, start, count);
                    assert_eq!(rested.divider.0, stepped.divider.0, "{context:?}");
                    assert_eq!(rested.level, stepped.level, "{context:?}");
                    stepped.clock_released(high);
                }
            }
        }
    }
}
