// SPDX-License-Identifier: GPL-2.0-or-later
//! CD-DA and XA decoder and post-resampling volume matrix.
use super::state::{check, padding};
use retroflux_state::{Reader, Result, State, Writer};

// First four phases of Beetle's CDADPCMImpulse (cdc.c); phases 4..6
// are the reversed kernels of phases 2..0.
const FIR: [[i16; 25]; 4] = [
    [
        0, -5, 17, -35, 70, -23, -68, 347, -839, 2062, -4681, 15367, 21472, -5882, 2810, -1352,
        635, -235, 26, 43, -35, 16, -8, 2, 0,
    ],
    [
        0, -2, 10, -34, 65, -84, 52, 9, -266, 1024, -2680, 9036, 26516, -6016, 3021, -1571, 848,
        -365, 107, 10, -16, 17, -8, 3, -1,
    ],
    [
        -2, 0, 3, -19, 60, -75, 162, -227, 306, -67, -615, 3229, 29883, -4532, 2488, -1471, 882,
        -424, 166, -27, 5, 6, -8, 3, -1,
    ],
    [
        -1, 3, -2, -5, 31, -74, 179, -402, 689, -926, 1272, -1446, 31033, -1446, 1272, -926, 689,
        -402, 179, -74, 31, -5, -2, 3, -1,
    ],
];

fn clip(value: i32) -> i16 {
    value.clamp(-32768, 32767) as i16
}

#[derive(Clone)]
pub(super) struct Audio {
    pub(super) pending: [[u8; 2]; 2],
    pub(super) volume: [[u8; 2]; 2],
    pub(super) muted: bool,
    samples: Vec<[i16; 2]>,
    pos: usize,
    rate: usize,
    previous: [[i32; 2]; 2],
    window: [[i16; 2]; 25],
    phase: usize,
}

impl Default for Audio {
    fn default() -> Self {
        let unity = [[128, 0], [0, 128]];
        Self {
            pending: unity,
            volume: unity,
            muted: false,
            samples: Vec::with_capacity(MAX_PAIRS),
            pos: 0,
            rate: 0,
            previous: [[0; 2]; 2],
            window: [[0; 2]; 25],
            phase: 0,
        }
    }
}
impl Audio {
    pub(super) fn clear(&mut self) {
        self.samples.clear();
        self.pos = 0;
        self.phase = 0;
        self.window.fill([0; 2]);
        self.previous.fill([0; 2]);
    }

    pub(super) fn cdda(&mut self, raw: &[u8; 2352], double: bool) {
        if self.pos < self.samples.len() {
            return;
        }
        self.pos = 0;
        self.samples.clear();
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::CdCddaSectors, 1);
        self.rate = if double { 14 } else { 7 };
        self.samples.extend(raw.as_chunks::<4>().0.iter().map(|p| {
            [
                i16::from_le_bytes([p[0], p[1]]),
                i16::from_le_bytes([p[2], p[3]]),
            ]
        }));
    }

    pub(super) fn xa(&mut self, raw: &[u8; 2352]) {
        if self.pos < self.samples.len() {
            return;
        }
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::CdXaSectors, 1);
        let coding = raw[19];
        let packed = coding & 16 == 0;
        let units = if packed { 8 } else { 4 };
        let channels = 1 + usize::from(coding & 1);
        self.rate = if coding & 4 == 0 { 6 } else { 3 };
        self.pos = 0;
        self.samples.resize(18 * units * 28 / channels, [0; 2]);
        for (g, group) in raw[24..2328].as_chunks::<128>().0.iter().enumerate() {
            for unit in 0..units {
                let param = unit % 4 + 8 * (unit / 4);
                let control = group[param];
                let valid = control == group[param + 4];
                let channel = unit % channels;
                let base = (g * units + unit) / channels * 28;
                let history = &mut self.previous[channel];
                for (i, row) in group[16..].as_chunks::<4>().0.iter().enumerate() {
                    let bits = if packed {
                        (row[unit / 2] >> (4 * (unit % 2))) << 4
                    } else {
                        row[unit]
                    };
                    let sample = adpcm(bits, control, history);
                    // Bad duplicate parameters silence the unit, but still
                    // update the predictor for subsequent units.
                    self.samples[base + i][channel] = if valid { sample } else { 0 };
                    if channels == 1 {
                        self.samples[base + i][1] = self.samples[base + i][0];
                    }
                }
            }
        }
    }

    fn resample(&mut self) -> [i16; 2] {
        let kernel = &FIR[self.phase.min(6 - self.phase)];
        let output = std::array::from_fn(|ch| {
            let mut acc = 0i32;
            for (i, sample) in self.window.iter().enumerate() {
                let weight = kernel[if self.phase <= 3 { i } else { 24 - i }];
                acc = acc.wrapping_add(i32::from(weight) * i32::from(sample[ch]));
            }
            clip(acc >> 15)
        });
        self.phase += self.rate;
        if self.phase >= 7 {
            self.phase -= 7;
            self.window.rotate_left(1);
            self.window[24] = self.samples[self.pos];
            self.pos += 1;
        }
        output
    }

    pub(super) fn sample(&mut self) -> [i16; 2] {
        if self.pos == self.samples.len() {
            return [0; 2];
        }
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::CdAudioSamples, 1);
        let [left, right] = if self.rate >= 7 {
            self.pos += self.rate / 7;
            self.samples[self.pos - 1]
        } else {
            self.resample()
        };
        if self.muted {
            return [0; 2];
        }
        std::array::from_fn(|ch| {
            let l = i32::from(left) * i32::from(self.volume[0][ch]);
            let r = i32::from(right) * i32::from(self.volume[1][ch]);
            clip((l >> 7) + (r >> 7))
        })
    }
}

fn adpcm(bits: u8, control: u8, history: &mut [i32; 2]) -> i16 {
    let (a, b) = match control >> 4 {
        1 => (60, 0),
        2 => (115, -52),
        3 => (98, -55),
        4 => (122, -60),
        _ => (0, 0),
    };
    let value = (i32::from(bits as i8) << 8) >> (control & 15);
    let sample = clip(value + ((history[0] * a) >> 6) + ((history[1] * b) >> 6));
    *history = [i32::from(sample), history[0]];
    sample
}

// One mono, four-bit XA sector is the largest decoded queue.
const MAX_PAIRS: usize = 18 * 8 * 28;

impl State for Audio {
    const SIZE: usize = 2 * 4 + 1 + 2 * u16::SIZE + 2 + (2 + 25 + MAX_PAIRS) * <[i16; 2]>::SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.pending)?;
        w.write(&self.volume)?;
        w.write(&self.muted)?;
        w.write(&(self.samples.len() as u16))?;
        w.write(&(self.pos as u16))?;
        w.bytes(&[self.rate as u8, self.phase as u8])?;
        // Predictors are clipped samples widened for the ADPCM arithmetic.
        for history in self.previous {
            w.write(&history.map(|sample| sample as i16))?;
        }
        w.write(&self.window)?;
        for pair in &self.samples {
            w.write(pair)?;
        }
        w.bytes(&[0; MAX_PAIRS * 4][self.samples.len() * 4..])
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let pending = r.read()?;
        let volume = r.read()?;
        let muted = r.read()?;
        let len = usize::from(r.read::<u16>()?);
        let pos = usize::from(r.read::<u16>()?);
        let [rate, phase] = r.read::<[u8; 2]>()?.map(usize::from);
        // Clearing a stream resets the phase but retains the previous rate.
        let valid = match (len, rate) {
            (0, 0 | 3 | 6 | 7 | 14) => phase == 0,
            (588, 7) | (1008 | 2016 | MAX_PAIRS, 3 | 6) => true,
            (588, 14) => pos.is_multiple_of(2),
            _ => false,
        };
        check(
            r,
            valid && pos <= len && phase < 7,
            "invalid CD audio queue",
        )?;
        let previous = r.read::<[[i16; 2]; 2]>()?.map(|pair| pair.map(i32::from));
        let window = r.read()?;
        let mut samples = Vec::with_capacity(MAX_PAIRS);
        for _ in 0..len {
            samples.push(r.read()?);
        }
        padding(r, (MAX_PAIRS - len) * 4)?;
        Ok(Self {
            pending,
            volume,
            muted,
            samples,
            pos,
            rate,
            previous,
            window,
            phase,
        })
    }
}
