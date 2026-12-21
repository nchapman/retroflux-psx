//! Run-length decoding, fixed-point inverse transform and pixel packing.

use retroflux_state::{Error, Kind, Reader, Result, State, Writer};
use std::collections::VecDeque;

type Matrix = [[i16; 8]; 8];
type Block = [[i8; 8]; 8];

// Scan position to transposed coefficient address.
const SCAN: [usize; 64] = [
    0, 8, 1, 2, 9, 16, 24, 17, 10, 3, 4, 11, 18, 25, 32, 40, 33, 26, 19, 12, 5, 6, 13, 20, 27, 34,
    41, 48, 56, 49, 42, 35, 28, 21, 14, 7, 15, 22, 29, 36, 43, 50, 57, 58, 51, 44, 37, 30, 23, 31,
    38, 45, 52, 59, 60, 53, 46, 39, 47, 54, 61, 62, 55, 63,
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Decoder {
    pub(super) table_index: usize,
    quant: [[u8; 4]; 32],
    matrix: Matrix,
    scale: i32,
    coeff: Matrix,
    position: usize,
    pub(super) block: usize,
    cr: Block,
    cb: Block,
}

impl Decoder {
    pub(super) fn reset(&mut self) {
        self.table_index = 0;
        self.scale = 0;
        self.coeff = Matrix::default();
        self.position = 0;
        self.block = 0;
    }

    pub(super) fn load(&mut self, command: u32, word: u32) {
        if command >> 29 == 2 {
            self.quant[self.table_index] = word.to_le_bytes();
        } else {
            let col = self.table_index / 4;
            let row = self.table_index % 4 * 2;
            self.matrix[row][col] = word as i16 >> 3;
            self.matrix[row + 1][col] = (word as i32 >> 19) as i16;
        }
        self.table_index += 1;
    }

    pub(super) fn begin(&mut self, command: u32) {
        self.position = 0;
        self.block = if command & (1 << 28) != 0 { 0 } else { 2 };
    }

    pub(super) fn decode(&mut self, command: u32, word: u32, pixels: &mut VecDeque<u32>) -> i64 {
        let mut clocks = 0;
        for code in [word as u16, (word >> 16) as u16] {
            if !self.coefficient(code) {
                continue;
            }
            clocks += 512;
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::MdecIdctBlocks, 1);
            let block = idct(&self.coeff, &self.matrix);
            match self.block {
                0 => self.cr = block,
                1 => self.cb = block,
                _ => self.encode(command, &block, pixels),
            }
            self.position = 0;
            self.block = if command & (1 << 28) != 0 {
                (self.block + 1) % 6
            } else {
                2
            };
        }
        clocks
    }

    // A DC code starts a fresh zero-filled block. AC runs can then skip
    // positions without writes, including runs past the end of the block.
    fn coefficient(&mut self, code: u16) -> bool {
        if code == 0xfe00 {
            return self.position != 0;
        }
        let dc = self.position == 0;
        if dc {
            self.coeff = Matrix::default();
            self.scale = i32::from(code >> 10);
        } else {
            self.position += usize::from(code >> 10);
            if self.position >= 64 {
                return true;
            }
        }
        let index = self.position + if self.block < 2 { 64 } else { 0 };
        let weight = i32::from(self.quant[index / 4][index % 4]);
        let q = if dc { weight } else { weight * self.scale };
        let level = i32::from((code as i16) << 6 >> 6);
        let value = if q == 0 {
            level * 32
        } else {
            let product = if dc { level * q } else { (level * q) >> 3 };
            product * 16 - level.signum() * 8
        };
        let addr = SCAN[self.position];
        self.coeff[addr / 8][addr % 8] = value.clamp(-16384, 16383) as i16;
        self.position += 1;
        self.position == 64
    }

    fn encode(&self, command: u32, y: &Block, pixels: &mut VecDeque<u32>) {
        let signed = command & (1 << 26) != 0;
        let depth = command >> 27 & 3;
        let mut bytes = [0u8; 192];
        let size = match depth {
            0 => {
                for (i, &sample) in y.as_flattened().iter().enumerate() {
                    let rounded = sample.saturating_add(8) as u8 >> 4;
                    bytes[i / 2] |= (rounded ^ if signed { 0 } else { 8 }) << (4 * (i % 2));
                }
                32
            }
            1 => {
                for (dst, &sample) in bytes.iter_mut().zip(y.as_flattened()) {
                    *dst = sample as u8 ^ if signed { 0 } else { 128 };
                }
                64
            }
            _ => {
                let stride = if depth == 2 { 3 } else { 2 };
                let quadrant = self.block - 2;
                let mask = ((command >> 10) as u16 & 0x8000) | if signed { 0x4210 } else { 0 };
                for (i, &sample) in y.as_flattened().iter().enumerate() {
                    let row = quadrant / 2 * 4 + i / 16;
                    let col = quadrant % 2 * 4 + i % 8 / 2;
                    let rgb = rgb(sample, self.cb[row][col], self.cr[row][col]);
                    let pos = i * stride;
                    if depth == 2 {
                        let rgb = rgb.map(|c| c ^ if signed { 128 } else { 0 });
                        bytes[pos..pos + 3].copy_from_slice(&rgb);
                    } else {
                        let [r, g, b] = rgb.map(|c| ((u16::from(c) + 4) >> 3).min(31));
                        let pixel = (r | g << 5 | b << 10) ^ mask;
                        bytes[pos..pos + 2].copy_from_slice(&pixel.to_le_bytes());
                    }
                }
                stride * 64
            }
        };
        pixels.extend(
            bytes[..size]
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(u32::from_le_bytes),
        );
    }
}

fn clamp9(value: i32) -> i8 {
    (value << 23 >> 23).clamp(-128, 127) as i8
}

fn dot(row: &[i16; 8], weights: &[i16; 8]) -> i32 {
    let sum: i32 = row
        .iter()
        .zip(weights)
        .map(|(&a, &b)| i32::from(a) * i32::from(b))
        .sum();
    (sum + 0x4000) >> 15
}

fn idct(coeff: &Matrix, matrix: &Matrix) -> Block {
    let mut transposed = Matrix::default();
    for (i, row) in coeff.iter().enumerate() {
        for (dest, weights) in transposed.iter_mut().zip(matrix) {
            dest[i] = dot(row, weights) as i16;
        }
    }
    transposed.map(|row| matrix.map(|weights| clamp9(dot(&row, &weights))))
}

fn rgb(y: i8, cb: i8, cr: i8) -> [u8; 3] {
    let cb = i32::from(cb);
    let cr = i32::from(cr);
    // Beetle truncates the two green products at different precisions.
    let green = ((-88 * cb) & !31) + ((-183 * cr) & !7);
    [359 * cr, green, 454 * cb].map(|v| clamp9(i32::from(y) + ((v + 128) >> 8)) as u8 ^ 128)
}

impl State for Decoder {
    const SIZE: usize = 4 + 128 + 2 * Matrix::SIZE + 2 * Block::SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&(self.table_index as u8))?;
        w.write(&self.quant)?;
        w.write(&self.matrix)?;
        w.write(&(self.scale as u8))?;
        w.write(&self.coeff)?;
        w.write(&(self.position as u8))?;
        w.write(&(self.block as u8))?;
        w.write(&self.cr)?;
        w.write(&self.cb)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let offset = r.position();
        let decoder = Self {
            table_index: usize::from(r.read::<u8>()?),
            quant: r.read()?,
            matrix: r.read()?,
            scale: i32::from(r.read::<u8>()?),
            coeff: r.read()?,
            position: usize::from(r.read::<u8>()?),
            block: usize::from(r.read::<u8>()?),
            cr: r.read()?,
            cb: r.read()?,
        };
        // Preserve the input bounds used by both fixed-point dot products.
        if decoder.table_index > 32
            || decoder.scale > 63
            || decoder.position >= 64
            || decoder.block >= 6
            || decoder
                .matrix
                .as_flattened()
                .iter()
                .any(|x| !(-4096..4096).contains(x))
            || decoder
                .coeff
                .as_flattened()
                .iter()
                .any(|x| !(-16384..16384).contains(x))
        {
            return Err(Error::new(offset, Kind::Invariant("invalid MDEC decoder")));
        }
        Ok(decoder)
    }
}
