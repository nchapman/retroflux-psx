//! Fixed-point matrix, projection, clipping and ordering-table operations.

use super::{Gte, Mode, UNSQUEEZED};
use crate::precision::Precise;

// Four fixed-point refinement steps per bucket, evaluated only at compile
// time. Rounding a normalized depth up can select one past the last bucket.
const RECIPROCAL: [i64; 257] = {
    let mut seeds = [0; 257];
    let mut i = 0;
    while i < 256 {
        let mut x = 512;
        let mut step = 0;
        while step < 4 {
            x = (x * ((1 << 19) - (256 + i as i64) * x)) >> 18;
            step += 1;
        }
        seeds[i] = (x + 1) >> 1;
        i += 1;
    }
    seeds[256] = seeds[255];
    seeds
};

fn xy(word: i32) -> [i64; 2] {
    [word as i16 as i64, (word >> 16) as i64]
}

/// A matrix and what to add to its products.
pub(super) struct Transform {
    rows: [[i32; 3]; 3],
    offset: [i64; 3],
    /// Drop the first product, as the console does with the far color.
    drops: bool,
    /// Sums might leave 44 bits.
    wide: bool,
}

impl Gte {
    fn matrix(&self, matrix: usize) -> [[i32; 3]; 3] {
        if matrix == 3 {
            // Reserved MVMVA selection uses RGBC, IR0 and rotation entries.
            let red = (self.data[6] & 255) << 4;
            let [a, b] = [1, 2].map(|i| i32::from(self.control[i] as i16));
            return [[-red, red, self.data[8]], [a; 3], [b; 3]];
        }
        let low = |i: usize| i32::from(self.control[matrix * 8 + i] as i16);
        let high = |i: usize| self.control[matrix * 8 + i] as i32 >> 16;
        [
            [low(0), high(0), low(1)],
            [high(1), low(2), high(2)],
            [low(3), high(3), low(4)],
        ]
    }

    pub(super) fn transform(&self, matrix: usize, add: usize) -> Transform {
        let offset: [i32; 3] = if add == 3 {
            [0; 3]
        } else {
            std::array::from_fn(|row| self.control[add * 8 + 5 + row] as i32)
        };
        Transform {
            rows: self.matrix(matrix),
            offset: offset.map(|value| i64::from(value) << 12),
            drops: add == 2,
            // A row's products add up to at most 3 << 30.
            wide: offset
                .iter()
                .any(|value| value.unsigned_abs() > (1 << 31) - (1 << 20)),
        }
    }

    fn vector(&self, vector: usize) -> [i32; 3] {
        if vector == 3 {
            return [9, 10, 11].map(|i| self.data[i]);
        }
        let xy = self.data[vector * 2];
        [i32::from(xy as i16), xy >> 16, self.data[vector * 2 + 1]]
    }

    pub(super) fn multiply(
        &mut self,
        mode: Mode,
        transform: &Transform,
        vector: usize,
        project: bool,
    ) {
        let input = self.vector(vector);
        let sums = if transform.wide || transform.drops {
            self.add_with_care(mode, transform, input)
        } else {
            transform.sums(input)
        };
        for (row, sum) in sums.into_iter().enumerate() {
            let mac = (sum >> mode.shift) as i32;
            self.data[25 + row] = mac;
            self.data[9 + row] = if project && row == 2 {
                // RTPS/RTPT test IR3 overflow on Z at a fixed shift even
                // when the actual IR3 write uses sf=0 or limit mode.
                let z = (sum >> 12) as i32;
                self.limit(z, -32768, 32767, 22);
                self.data.copy_within(17..20, 16);
                self.data[19] = self.limit(z, 0, 65535, 18);
                mac.clamp(mode.ir_min, 32767)
            } else {
                self.limit(mac, mode.ir_min, 32767, 24 - row)
            };
        }
    }

    /// [`Transform::sums`], with what happens beyond 44 bits.
    fn add_with_care(&mut self, mode: Mode, transform: &Transform, input: [i32; 3]) -> [i64; 3] {
        std::array::from_fn(|row| {
            let mut sum = transform.offset[row];
            for (col, input) in input.into_iter().enumerate() {
                let product = i64::from(transform.rows[row][col]) * i64::from(input);
                sum = self.wrap_mac(row, sum + product, true);
                // MVMVA with far color discards the first partial sum, not
                // the flags that would have resulted from writing it to IR.
                if transform.drops && col == 0 {
                    self.limit((sum >> mode.shift) as i32, -32768, 32767, 24 - row);
                    sum = 0;
                }
            }
            sum
        })
    }

    fn divide(&mut self) -> i64 {
        let h = self.control[26] as u16 as i64;
        let depth = self.data[19] as u16;
        if 2 * i64::from(depth) <= h {
            self.control[31] |= 1 << 17;
            return 0x1ffff;
        }
        let shift = depth.leading_zeros();
        let d = i64::from(depth) << shift;
        let x = RECIPROCAL[((d - 0x8000 + 64) >> 7) as usize];
        let error = (128 - d * x) >> 8;
        let reciprocal = (x * (131072 + error) + 128) >> 8;
        ((((h << shift) * reciprocal) + 32768) >> 16).min(0x1ffff)
    }

    fn check_mac0(&mut self, value: i64) {
        if value < i64::from(i32::MIN) {
            self.control[31] |= 1 << 15;
        }
        if value > i64::from(i32::MAX) {
            self.control[31] |= 1 << 16;
        }
    }

    pub(super) fn project(&mut self, mode: Mode, count: usize) {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::GteProjectedVertices, count as u64);
        let mut scale = 0;
        let transform = self.transform(0, 0);
        for vector in 0..count {
            self.multiply(mode, &transform, vector, true);
            scale = self.divide();
            let mut packed = 0;
            for (axis, squeeze) in [mode.squeeze, UNSQUEEZED].into_iter().enumerate() {
                let offset = self.control[24 + axis] as i32 as i64;
                let side = scale * i64::from(self.data[9 + axis]);
                let screen = offset + ((side * i64::from(squeeze)) >> 16);
                self.check_mac0(screen);
                let coord = self.limit((screen >> 16) as i32, -1024, 1023, 14 - axis);
                packed |= (coord as u16 as u32) << (axis * 16);
            }
            self.write_data(15, packed);
        }
        // RTPT depth-cues only the last vertex.
        let cue = self.control[28] as i32 as i64 + scale * self.control[27] as i32 as i64;
        self.check_mac0(cue);
        self.data[24] = cue as i32;
        self.data[8] = self.limit((cue >> 12) as i32, 0, 4096, 12);
    }

    /// Where the vertices that a command is about to project would land
    /// without rounding, oldest first, and how many there are. Their depth is
    /// zero if unknown. Like Beetle 0e58788 `pgxp_gte.c`, this repeats the
    /// projection beside the console's.
    pub(crate) fn precise(&self, word: u32, squeeze: u32) -> ([Precise; 3], usize) {
        let count = match word & 63 {
            0 | 1 => 1,
            0x30 => 3,
            _ => 0,
        };
        // Unshifted results do not leave usable coordinates in IR1 and IR2.
        let usable = word >> 19 & 1 != 0;
        // Bit 10 limits IR1 and IR2 to positive values.
        let least = if word & 0x400 != 0 { 0. } else { -32768. };
        let rows = self.matrix(0);
        let project = |vector: usize| {
            if vector >= count || !usable {
                return Precise::default();
            }
            let input = self.vector(vector).map(i64::from);
            let view: [f64; 3] = std::array::from_fn(|row| {
                let coeff = rows[row].map(i64::from);
                let sum: i64 = (0..3).map(|i| coeff[i] * input[i]).sum();
                sum as f64 / 4096. + f64::from(self.control[5 + row] as i32)
            });
            // The division saturates where depth is at most half of H.
            let h = f64::from(self.control[26] as u16);
            let z = view[2].clamp(h / 2., 65535.);
            let squeeze = f64::from(squeeze) / f64::from(UNSQUEEZED);
            let [x, y] = [(0, squeeze), (1, 1.)].map(|(axis, squeeze)| {
                let offset = f64::from(self.control[24 + axis] as i32) / 65536.;
                let eye = view[axis].clamp(least, 32767.);
                (offset + eye * h / z * squeeze).clamp(-1024., 1023.)
            });
            Precise { x, y, z }
        };
        (std::array::from_fn(project), count)
    }

    pub(super) fn nclip(&mut self) {
        let [[ax, ay], [bx, by], [cx, cy]] = [12, 13, 14].map(|r| xy(self.data[r]));
        let area = (bx - ax) * (cy - ay) - (by - ay) * (cx - ax);
        self.check_mac0(area);
        self.data[24] = area as i32;
    }

    pub(super) fn average_z(&mut self, count: usize) {
        let sum: i32 = self.data[20 - count..20].iter().sum();
        let average = i64::from(sum) * self.control[26 + count] as i32 as i64;
        self.check_mac0(average);
        self.data[24] = average as i32;
        // Preserve overflow direction when MAC0 has wrapped.
        self.data[7] = self.limit((average >> 12) as i32, 0, 65535, 18);
    }

    pub(super) fn outer_product(&mut self, mode: Mode) {
        let [x, y, z] = [0, 2, 4].map(|i| self.control[i] as i16 as i64);
        let [a, b, c] = self.ir();
        self.store_vector(mode, [y * c - z * b, z * a - x * c, x * b - y * a]);
    }
}

impl Transform {
    fn sums(&self, [x, y, z]: [i32; 3]) -> [i64; 3] {
        std::array::from_fn(|row| {
            let [a, b, c] = self.rows[row];
            // Each factor has 16 bits.
            self.offset[row] + i64::from(a * x) + i64::from(b * y) + i64::from(c * z)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_that_cannot_overflow_need_no_care() {
        let mut seed = 1_u32;
        let mut random = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed.rotate_left(16)
        };
        const EDGES: [u32; 6] = [
            0x8000_8000,
            0x7fff_7fff,
            0x8000_7fff,
            0x7ff0_0000,
            0x8010_0000,
            0x7fef_ffff,
        ];
        let (mut plain, mut flagged) = (0, 0);
        for _ in 0..100_000 {
            let mut gte = Gte::default();
            for reg in 0..32 {
                let mut value = || match random() % 3 {
                    0 => EDGES[random() as usize % EDGES.len()],
                    1 => random(),
                    _ => (random() as i32 >> 18) as u32,
                };
                gte.write_data(reg, value());
                gte.write_control(reg, value());
            }
            let word = random();
            let mode = Mode {
                shift: if word & 1 != 0 { 12 } else { 0 },
                ir_min: if word & 2 != 0 { 0 } else { -32768 },
                squeeze: UNSQUEEZED,
            };
            let field = |bit: u32| (word >> bit & 3) as usize;
            let transform = gte.transform(field(2), field(4));
            let input = gte.vector(field(6));
            gte.control[31] = 0;

            let expected = gte.add_with_care(mode, &transform, input);

            if transform.wide || transform.drops {
                flagged += u32::from(gte.control[31] != 0);
                continue;
            }
            assert_eq!(transform.sums(input), expected);
            assert_eq!(gte.control[31], 0);
            plain += 1;
        }
        assert!(plain > 10_000 && flagged > 1_000, "{plain} {flagged}");
    }
}
