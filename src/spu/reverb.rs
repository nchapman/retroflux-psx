//! Alternating left/right half-rate reverb engine. Reads (and their IRQs)
//! continue when the control register disables work-area writes.
use super::{RAM_MASK, Ram, sat};
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

const FIR: [i32; 20] = [
    -1, 2, -10, 35, -103, 266, -616, 1332, -2960, 10246, 10246, -2960, 1332, -616, 266, -103, 35,
    -10, 2, -1,
];

#[derive(Clone, Default)]
pub(super) struct Reverb {
    pub regs: [u16; 32],
    base: usize,
    cursor: usize,
    pos: usize,
    input: [[[i16; 32]; 2]; 2],
    output: [[i16; 32]; 2],
}

impl Reverb {
    pub fn set_base(&mut self, base: usize) {
        self.base = base;
        self.cursor = base;
    }

    /// Where the lowest address that this can write is. Past the end of RAM
    /// if it writes nothing.
    pub fn first_write(&self, enabled: bool) -> usize {
        if !enabled {
            return RAM_MASK + 1;
        }
        let furthest = [10, 11, 18, 19, 26, 27, 28, 29]
            .map(|r| usize::from(self.regs[r]) * 4)
            .into_iter()
            .fold(0, usize::max);
        // An address beyond the end wraps to the base, but only once.
        if furthest <= RAM_MASK + 1 - self.base {
            self.base
        } else {
            0
        }
    }

    fn address(&self, offset: u16, previous: bool) -> usize {
        let relative = (usize::from(offset) * 4).wrapping_sub(usize::from(previous)) & RAM_MASK;
        let address = self.cursor + relative;
        if address > RAM_MASK {
            (address + self.base) & RAM_MASK
        } else {
            address
        }
    }

    fn channel(&self, ram: &mut Ram, ch: usize, input: i32, write: bool) -> i16 {
        // Register indices are halfwords relative to 1f801dc0.
        let r = &self.regs;
        let coeff = |index: usize| i32::from(r[index] as i16);
        let fetch = |ram: &mut Ram, offset, previous| {
            i32::from(ram.read(self.address(offset, previous)) as i16)
        };
        let alpha = coeff(2);
        let reflect = |ram: &mut Ram, source: usize, dest: usize| {
            let incoming = fetch(ram, r[source], false);
            let drive =
                sat((((incoming * coeff(7)) >> 14) + ((input * coeff(30 + ch)) >> 14)) >> 1);
            let last = fetch(ram, r[dest], true);
            let feedback = match (alpha, last) {
                (-32768, -32768) => 0,
                (-32768, _) => last * -65536,
                _ => last * (32768 - alpha),
            };
            sat((((i32::from(drive) * alpha) >> 14) + (feedback >> 14)) >> 1)
        };
        // Both reflections sample old RAM, even when the destinations alias.
        if write {
            let same = reflect(ram, 16 + ch, 10 + ch);
            let cross = reflect(ram, 24 + (ch ^ 1), 18 + ch);
            ram.write(self.address(r[10 + ch], false), same as u16);
            ram.write(self.address(r[18 + ch], false), cross as u16);
        } else if ram.irq_enabled {
            // The reflections only feed work-area writes. Keep the four
            // read-side IRQ checks even when their values are discarded.
            ram.check(self.address(r[16 + ch], false));
            ram.check(self.address(r[10 + ch], true));
            ram.check(self.address(r[24 + (ch ^ 1)], false));
            ram.check(self.address(r[18 + ch], true));
        }
        let mut comb = 0;
        for (i, src) in [12, 14, 20, 22].into_iter().enumerate() {
            comb += (fetch(ram, r[src + ch], false) * coeff(3 + i)) >> 14;
        }
        let dest_a = r[26 + ch];
        let dest_b = r[28 + ch];
        let a = fetch(ram, dest_a.wrapping_sub(r[0]), false);
        let b = fetch(ram, dest_b.wrapping_sub(r[1]), false);
        let neg = |x: i32| (-x).min(32767);
        let first = sat((comb + ((a * neg(coeff(8))) >> 14)) >> 1);
        let second =
            sat(a + ((((i32::from(first) * coeff(8)) >> 14) + ((b * neg(coeff(9))) >> 14)) >> 1));
        if write {
            ram.write(self.address(dest_a, false), first as u16);
            ram.write(self.address(dest_b, false), second as u16);
        }
        sat(b + ((i32::from(second) * coeff(9)) >> 15))
    }

    pub fn run(&mut self, ram: &mut Ram, input: [i16; 2], write: bool, audible: bool) -> [i16; 2] {
        // Split the 64-sample input rings by parity: all FIR taps except
        // the central one access the same parity as the current sample.
        let parity = self.pos & 1;
        let index = self.pos / 2;
        let ch = parity ^ 1;
        for (i, sample) in input.into_iter().enumerate() {
            self.input[i][parity][index] = sample;
        }
        let start = (index + 32 - 19) & 31;
        let middle = (self.pos + 64 - 19) & 63;
        let mut down = i32::from(self.input[ch][parity ^ 1][middle / 2]) * 0x4000;
        // Keep collecting input for later re-enabling, but only filter
        // it when the reflection stage can write its result.
        if write {
            for (i, tap) in FIR.into_iter().enumerate() {
                down += tap * i32::from(self.input[ch][parity][(start + i) & 31]);
            }
        }
        self.output[ch][index] = self.channel(ram, ch, i32::from(sat(down >> 15)), write);
        if ch == 1 {
            self.cursor = (self.cursor + 1) & RAM_MASK;
            if self.cursor == 0 {
                self.cursor = self.base;
            }
        }
        self.pos = (self.pos + 1) & 63;
        // The output FIR has no state of its own. Keep the half-rate
        // history and RAM traffic above, even with both return gains zero.
        if !audible {
            return [0; 2];
        }
        let mut up = 0;
        for (i, tap) in FIR.into_iter().enumerate() {
            up += tap * i32::from(self.output[ch][(start + i) & 31]);
        }
        let mut pair = [0; 2];
        pair[ch] = sat(up >> 14);
        pair[ch ^ 1] = self.output[ch ^ 1][(start + 9) & 31];
        pair
    }
}

impl Reverb {
    pub(super) const SIZE: usize = 32 * u16::SIZE + u32::SIZE + 6 * 32 * i16::SIZE;

    pub(super) fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.regs)?;
        w.write(&(self.cursor as u32))?;
        w.write(&self.input)?;
        w.write(&self.output)
    }

    pub(super) fn decode(r: &mut Reader<'_>, base: usize, capture: usize) -> Result<Self> {
        let regs = r.read()?;
        let cursor = r.read::<u32>()? as usize;
        if !(base..=RAM_MASK).contains(&cursor) {
            return Err(Error::new(
                r.position() - 4,
                Kind::Invariant("invalid SPU reverb cursor"),
            ));
        }
        // The FIR and capture rings both advance exactly once per sample.
        Ok(Self {
            regs,
            base,
            cursor,
            pos: capture & 63,
            input: r.read()?,
            output: r.read()?,
        })
    }
}
