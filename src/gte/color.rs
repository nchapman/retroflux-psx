//! Lighting, depth cue and color FIFO operations.

use super::{Gte, Mode};

fn rgb(word: i32) -> [i64; 3] {
    [0, 8, 16].map(|shift| i64::from((word >> shift) as u8) << 4)
}

impl Gte {
    fn push_color(&mut self) {
        let mut packed = self.data[6] & !0x00ff_ffff;
        for i in 0..3 {
            let channel = self.limit(self.data[25 + i] >> 4, 0, 255, 21 - i);
            packed |= channel << (i * 8);
        }
        self.data.copy_within(21..23, 20);
        self.data[22] = packed;
    }

    fn modulated(&self) -> [i64; 3] {
        let color = rgb(self.data[6]);
        let ir = self.ir();
        std::array::from_fn(|i| color[i] * ir[i])
    }

    pub(super) fn depth_cue(&mut self, mode: Mode, op: u32) {
        let base = match op {
            0x10 => rgb(self.data[6]).map(|v| v << 12),  // DPCS
            0x11 => self.ir().map(|v| v << 12),          // INTPL
            0x2a => rgb(self.data[20]).map(|v| v << 12), // DPCT
            _ => self.modulated(),                       // DCPL, CDP, NCDS/T
        };
        let blended = std::array::from_fn(|i| {
            let far = (self.control[21 + i] as i32 as i64) << 12;
            let delta = (self.wrap_mac(i, far - base[i], false) >> mode.shift) as i32;
            // The difference is always signed, even when lm is set.
            let step = self.limit(delta, -32768, 32767, 24 - i);
            base[i] + i64::from(self.data[8]) * i64::from(step)
        });
        self.store_vector(mode, blended);
        self.push_color();
    }

    pub(super) fn lighting(&mut self, mode: Mode, op: u32) -> u64 {
        let (count, cycles) = match op {
            0x13 => (1, 19), // NCDS
            0x14 => (1, 13), // CDP
            0x16 => (3, 44), // NCDT
            0x1b => (1, 17), // NCCS
            0x1c => (1, 11), // CC
            0x1e => (1, 14), // NCS
            0x20 => (3, 30), // NCT
            _ => (3, 39),    // NCCT
        };
        for vector in 0..count {
            if !matches!(op, 0x14 | 0x1c) {
                self.multiply(mode, 1, vector, 3, false);
            }
            self.multiply(mode, 2, 3, 1, false);
            if matches!(op, 0x13 | 0x14 | 0x16) {
                self.depth_cue(mode, op);
            } else {
                if !matches!(op, 0x1e | 0x20) {
                    self.store_vector(mode, self.modulated());
                }
                self.push_color();
            }
        }
        cycles
    }

    pub(super) fn general_product(&mut self, mode: Mode, accumulate: bool) {
        let mut product = self.ir().map(|v| v * i64::from(self.data[8]));
        if accumulate {
            for (i, value) in product.iter_mut().enumerate() {
                let prior = i64::from(self.data[25 + i]) << mode.shift;
                *value = self.wrap_mac(i, prior + *value, false);
            }
        }
        self.store_vector(mode, product);
        self.push_color();
    }
}
