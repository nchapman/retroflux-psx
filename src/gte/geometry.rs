//! Fixed-point matrix, projection, clipping and ordering-table operations.

use super::{Gte, Mode};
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

impl Gte {
    fn matrix_row(&self, matrix: usize, row: usize) -> [i64; 3] {
        if matrix == 3 {
            // Reserved MVMVA selection uses RGBC, IR0 and rotation entries.
            let red = i64::from(self.data[6] & 255) << 4;
            return match row {
                0 => [-red, red, i64::from(self.data[8])],
                _ => [self.control[row] as i16 as i64; 3],
            };
        }
        std::array::from_fn(|col| {
            let index = row * 3 + col;
            let packed = self.control[matrix * 8 + index / 2];
            (packed >> (16 * (index % 2))) as i16 as i64
        })
    }

    pub(super) fn multiply(
        &mut self,
        mode: Mode,
        matrix: usize,
        vector: usize,
        add: usize,
        project: bool,
    ) {
        let input = if vector == 3 {
            self.ir()
        } else {
            let [x, y] = xy(self.data[vector * 2]);
            [x, y, i64::from(self.data[vector * 2 + 1])]
        };
        for row in 0..3 {
            let coeff = self.matrix_row(matrix, row);
            let mut acc = if add == 3 {
                0
            } else {
                (self.control[add * 8 + 5 + row] as i32 as i64) << 12
            };
            for col in 0..3 {
                acc = self.wrap_mac(row, acc + coeff[col] * input[col], true);
                // MVMVA with far color discards the first partial sum, not
                // the flags that would have resulted from writing it to IR.
                if add == 2 && col == 0 {
                    self.limit((acc >> mode.shift) as i32, -32768, 32767, 24 - row);
                    acc = 0;
                }
            }
            let mac = (acc >> mode.shift) as i32;
            self.data[25 + row] = mac;
            self.data[9 + row] = if project && row == 2 {
                // RTPS/RTPT test IR3 overflow on Z at a fixed shift even
                // when the actual IR3 write uses sf=0 or limit mode.
                let z = (acc >> 12) as i32;
                self.limit(z, -32768, 32767, 22);
                self.data.copy_within(17..20, 16);
                self.data[19] = self.limit(z, 0, 65535, 18);
                mac.clamp(mode.ir_min, 32767)
            } else {
                self.limit(mac, mode.ir_min, 32767, 24 - row)
            };
        }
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
        for vector in 0..count {
            self.multiply(mode, 0, vector, 0, true);
            scale = self.divide();
            let mut packed = 0;
            for axis in 0..2 {
                let offset = self.control[24 + axis] as i32 as i64;
                let screen = offset + scale * i64::from(self.data[9 + axis]);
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
    pub(crate) fn precise(&self, word: u32) -> ([Precise; 3], usize) {
        let count = match word & 63 {
            0 | 1 => 1,
            0x30 => 3,
            _ => 0,
        };
        // Unshifted results do not leave usable coordinates in IR1 and IR2.
        let usable = word >> 19 & 1 != 0;
        // Bit 10 limits IR1 and IR2 to positive values.
        let least = if word & 0x400 != 0 { 0. } else { -32768. };
        let project = |vector: usize| {
            if vector >= count || !usable {
                return Precise::default();
            }
            let [x, y] = xy(self.data[vector * 2]);
            let input = [x, y, i64::from(self.data[vector * 2 + 1])];
            let view: [f64; 3] = std::array::from_fn(|row| {
                let coeff = self.matrix_row(0, row);
                let sum: i64 = (0..3).map(|i| coeff[i] * input[i]).sum();
                sum as f64 / 4096. + f64::from(self.control[5 + row] as i32)
            });
            // The division saturates where depth is at most half of H.
            let h = f64::from(self.control[26] as u16);
            let z = view[2].clamp(h / 2., 65535.);
            let [x, y] = [0, 1].map(|axis| {
                let offset = f64::from(self.control[24 + axis] as i32) / 65536.;
                let eye = view[axis].clamp(least, 32767.);
                (offset + eye * h / z).clamp(-1024., 1023.)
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
