//! Mixes many samples together, one voice after the other. Gives the same
//! bits as [`Spu::mix`] once for each, but spends far less on voices that
//! have little to do.
//!
//! That works while no voice plays what this block writes: what the captures
//! and the reverb leave in sound RAM. Where one might, or a RAM access could
//! raise the interrupt, we do mix one sample at a time.

use super::{Ram, Spu, sat, voice::Voice};

pub(super) const LONGEST: usize = 32;
// The four capture rings.
const CAPTURES: usize = 0x800;

/// CD input of samples that are due, but not mixed yet.
#[derive(Clone, Default)]
pub(super) struct Waiting {
    cd: [[i16; 2]; LONGEST],
    count: usize,
}

type Mono = [i32; LONGEST];

// What the voices add up to, for each side.
struct Mix {
    dry: [Mono; 2],
    wet: [Mono; 2],
    // What voices 1 and 3 leave in RAM.
    captured: [Mono; 2],
}

impl Spu {
    /// Mix one more sample, now or later.
    #[inline]
    pub(super) fn queue(&mut self, cd: [i16; 2]) {
        self.waiting.cd[self.waiting.count] = cd;
        self.waiting.count += 1;
        if self.waiting.count == LONGEST || self.ram.irq_enabled {
            self.mix_waiting();
        }
    }

    /// Catch up with the clock. Do this before anything looks or interferes.
    #[inline]
    pub(super) fn settle(&mut self) {
        if self.waiting.count != 0 {
            self.mix_waiting();
        }
    }

    pub(super) fn is_settled(&self) -> bool {
        self.waiting.count == 0
    }

    #[inline(never)]
    fn mix_waiting(&mut self) {
        let Waiting { cd, count } = self.waiting;
        self.waiting.count = 0;
        let mut cd = &cd[..count];
        // Keys only act on the first sample after they are struck.
        while let Some((&first, rest)) = cd.split_first()
            && (self.key_on | self.key_off != 0 || !self.can_mix_block(cd.len()))
        {
            self.mix(first);
            cd = rest;
        }
        if !cd.is_empty() {
            self.mix_block(cd);
        }
    }

    fn can_mix_block(&self, count: usize) -> bool {
        let free = CAPTURES..self.reverb.first_write(self.global[0x15] & 128 != 0);
        let noise = self.mask(10);
        !self.ram.irq_enabled
            && self.voices.iter().enumerate().all(|(i, voice)| {
                noise & 1 << i == 0 && voice.silent() || voice.reads_within(&self.ram, &free, count)
            })
    }

    fn mix_block(&mut self, cd: &[[i16; 2]]) {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::SpuMixes, cd.len() as u64);
        let control = self.global[0x15];
        let mut mix = self.voices_block(control, cd.len());
        if control & 0x4000 == 0 {
            mix.dry = [[0; LONGEST]; 2];
            mix.wet = [[0; LONGEST]; 2];
        }
        for ch in 0..2 {
            if control & 1 != 0 {
                let volume = i32::from(self.global[24 + ch] as i16);
                for (i, pair) in cd.iter().enumerate() {
                    let input = (i32::from(pair[ch]) * volume) >> 15;
                    mix.dry[ch][i] += input;
                    if control & 4 != 0 {
                        mix.wet[ch][i] += input;
                    }
                }
            }
        }
        let half = self.global[0x16] == 4;
        let last = (self.capture + cd.len() - 1) & 0x100 != 0;
        self.global[0x17] =
            (control & 63) | (u16::from(self.ram.asserted) << 6) | (u16::from(half && last) << 11);
        let gains = [2, 3].map(|i| i32::from(self.global[i] as i16));
        for (i, input) in cd.iter().enumerate() {
            // The reverb can read the captures.
            for (ring, value) in [
                input[0] as u16,
                input[1] as u16,
                mix.captured[0][i] as u16,
                mix.captured[1][i] as u16,
            ]
            .into_iter()
            .enumerate()
            {
                self.ram.write(ring * 0x200 + self.capture, value);
            }
            self.capture = (self.capture + 1) & 511;
            let echo = self.reverb.run(
                &mut self.ram,
                [sat(mix.wet[0][i]), sat(mix.wet[1][i])],
                control & 128 != 0,
                gains != [0; 2],
            );
            let pair = std::array::from_fn(|ch| {
                let dry = mix.dry[ch][i] + ((i32::from(echo[ch]) * gains[ch]) >> 15);
                self.finish(ch, dry)
            });
            self.output.try_push(pair);
        }
    }

    fn voices_block(&mut self, control: u16, count: usize) -> Mix {
        let fm = self.mask(8) & !1;
        let noise = self.mask(10);
        let send = self.mask(12);
        let mut end = self.mask(14);
        let mut noises = [0; LONGEST];
        for value in &mut noises[..count] {
            *value = self.noise.bits as i16;
            self.noise.clock(control);
        }
        let mut mix = Mix {
            dry: [[0; LONGEST]; 2],
            wet: [[0; LONGEST]; 2],
            captured: [[0; LONGEST]; 2],
        };
        // What the previous voice played, unless that was silence.
        let mut out = [0; LONGEST];
        let mut heard = false;
        for (i, voice) in self.voices.iter_mut().enumerate() {
            let bit = 1 << i;
            let noise = (noise & bit != 0).then_some(&noises);
            let modulated = fm & bit != 0 && heard;
            if noise.is_none() && voice.silent() {
                heard = false;
                continue;
            }
            let played = voice.play(
                &mut self.ram,
                &mut out[..count],
                noise,
                modulated,
                control & 0x8000 != 0,
            );
            if played.ended {
                end |= bit;
            }
            heard = played.heard != 0;
            if !heard {
                continue;
            }
            for ch in 0..2 {
                add(&mut mix.dry[ch], &played.sides[ch]);
                if send & bit != 0 {
                    add(&mut mix.wet[ch], &played.sides[ch]);
                }
            }
            if i == 1 || i == 3 {
                mix.captured[i / 2] = out;
            }
        }
        self.global[14] = end as u16;
        self.global[15] = (end >> 16) as u16;
        mix
    }
}

fn add(to: &mut Mono, samples: &Mono) {
    for (to, sample) in to.iter_mut().zip(samples) {
        *to += sample;
    }
}

struct Played {
    // Reached the end of its data.
    ended: bool,
    // Samples until it fell silent.
    heard: usize,
    // At the volume of each side.
    sides: [Mono; 2],
}

impl Voice {
    // Whether everything that it fetches for `count` samples is in `free`.
    fn reads_within(&self, ram: &Ram, free: &std::ops::Range<usize>, count: usize) -> bool {
        // A header and a word for each sample, then as many again if it finds
        // a new loop point on the way and goes back there.
        let within = |start: usize| start >= free.start && start + 4 * count < free.end;
        let start = self.address & !7;
        if !within(start) {
            return false;
        }
        // Sounds that play once often leave the loop point somewhere odd.
        let mut headers = (start..=start + 2 * count).step_by(8);
        let ends = self.header & 0x100 != 0 || headers.any(|at| ram.words[at] & 0x100 != 0);
        !ends || within(self.loop_address & !7)
    }

    // Without a key strobe. `out` comes with what modulates this voice, and
    // leaves with what it plays before its volume.
    fn play(
        &mut self,
        ram: &mut Ram,
        out: &mut [i32],
        noise: Option<&[i16; LONGEST]>,
        modulated: bool,
        enabled: bool,
    ) -> Played {
        let mut played = Played {
            ended: false,
            heard: out.len(),
            sides: [[0; LONGEST]; 2],
        };
        let mut decoded = false;
        for i in 0..out.len() {
            if noise.is_none() && self.silent() {
                played.heard = i;
                break;
            }
            played.ended |= self.step(ram, noise.is_some());
            if self.is_resting() {
                played.heard = i;
                decoded = true;
                break;
            }
            let by = if modulated { out[i] } else { 0 };
            out[i] = self.sample(noise.map(|noise| noise[i]));
            self.advance(by, false, false, enabled);
        }
        let heard = played.heard;
        if heard != 0 {
            for ch in 0..2 {
                let control = self.read(ch);
                self.volume[ch].apply_all(&out[..heard], control, &mut played.sides[ch]);
            }
        }
        // It rests for good, but its position is still visible.
        if modulated {
            for &by in &out[heard..] {
                if !std::mem::take(&mut decoded) {
                    if noise.is_none() && self.silent() {
                        break;
                    }
                    played.ended |= self.step(ram, noise.is_some());
                }
                count_released(1);
                self.advance_released(by);
            }
        } else if heard < out.len() {
            let count = out.len() - heard;
            played.ended |= self.play_rest(ram, count, noise.is_some(), decoded);
        }
        out[heard..].fill(0);
        played
    }

    // `count` samples of a voice that `is_resting`, if nothing modulates it.
    fn play_rest(&mut self, ram: &mut Ram, count: usize, noise: bool, mut decoded: bool) -> bool {
        let mut ended = false;
        let mut left = count;
        while left != 0 {
            if !std::mem::take(&mut decoded) {
                if !noise && self.silent() {
                    break;
                }
                ended |= self.step(ram, noise);
            }
            // Nothing happens until it needs data, unless what it just read
            // says to stop.
            let run = if !noise && self.silent() {
                1
            } else {
                self.samples_before_decoding().min(left)
            };
            count_steps(run - 1);
            count_released(run);
            self.skip(run);
            left -= run;
        }
        self.rest(count - left);
        ended
    }

    fn step(&mut self, ram: &mut Ram, noise: bool) -> bool {
        count_steps(1);
        self.decode(ram, noise)
    }
}

fn count_steps(_count: usize) {
    #[cfg(feature = "profile")]
    crate::profile::add(crate::profile::Counter::SpuVoiceSteps, _count as u64);
}

fn count_released(_count: usize) {
    #[cfg(feature = "profile")]
    crate::profile::add(crate::profile::Counter::SpuReleasedSteps, _count as u64);
}
