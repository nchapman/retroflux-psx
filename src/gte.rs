//! PlayStation geometry transformation engine (COP2), stock interpreter mode.
//!
//! Port informed by Beetle PSX `mednafen/psx/gte.c` and `cpu_run.h`, revision
//! 0e58788ab10521f18a96c5b0a956589044a7c6c1. Credit to the Mednafen Team and
//! Beetle PSX contributors. GPL-2.0-or-later, without warranty; see COPYING.
//!
//! As in the interpreter, a command computes its results at issue. The CPU
//! owns the completion timestamp and must interlock **all** COP2 transfers
//! and commands against it. Cloning the CPU must preserve that deadline as
//! well as these registers. There is no separate GTE clock to advance.

mod color;
mod geometry;
mod state;
#[cfg(test)]
mod tests;

use bytemuck::{Pod, Zeroable};

/// Power-on state is all zero, including FLAG and the latched LZCR.
#[derive(Clone, Copy, Default, Pod, Zeroable)]
#[repr(C)]
pub struct Gte {
    data: [i32; 32],
    control: [u32; 32],
}

#[derive(Clone, Copy)]
struct Mode {
    shift: u32,
    ir_min: i32,
    /// See [`Gte::execute_squeezed`].
    squeeze: u32,
}

/// The console's own pictures are as wide as it projects them.
pub(crate) const UNSQUEEZED: u32 = 1 << 16;

impl Gte {
    /// MFC2/SWC2 read, including the screen FIFO mirror and packed IR views.
    pub fn read_data(&self, reg: usize) -> u32 {
        match reg & 31 {
            15 => self.data[14] as u32,
            28 | 29 => self.data[9..12].iter().rev().fold(0, |packed, &ir| {
                (packed << 5) | (ir >> 7).clamp(0, 31) as u32
            }),
            r => self.data[r] as u32,
        }
    }

    /// MTC2/LWC2 write. SXYP pushes the FIFO; SXY2 just replaces its tail.
    pub fn write_data(&mut self, reg: usize, value: u32) {
        let r = reg & 31;
        match r {
            1 | 3 | 5 | 8..=11 => self.data[r] = value as i16 as i32,
            7 | 16..=19 => self.data[r] = value as u16 as i32,
            15 => {
                self.data.copy_within(13..15, 12);
                self.data[14] = value as i32;
            }
            28 => {
                for i in 0..3 {
                    self.data[9 + i] = (((value >> (5 * i)) & 31) << 7) as i32;
                }
            }
            29 | 31 => {}
            30 => {
                self.data[30] = value as i32;
                self.data[31] = if value >> 31 == 0 {
                    value.leading_zeros()
                } else {
                    value.leading_ones()
                } as i32;
            }
            _ => self.data[r] = value as i32,
        }
    }

    /// CFC2 read. Even H reads back signed, though division uses unsigned H.
    pub fn read_control(&self, reg: usize) -> u32 {
        self.control[reg & 31]
    }

    /// CTC2 write. The FLAG summary excludes RGB, IR3 and IR0 saturation.
    pub fn write_control(&mut self, reg: usize, value: u32) {
        let r = reg & 31;
        self.control[r] = match r {
            4 | 12 | 20 | 26 | 27 | 29 | 30 => value as i16 as u32,
            31 => (value & 0x7fff_f000) | (u32::from(value & 0x7f87_e000 != 0) << 31),
            _ => value,
        };
    }

    /// What [`Self::execute`] returns for a command, known in advance.
    #[must_use]
    pub fn duration(word: u32) -> u64 {
        let cycles = match word & 63 {
            0x00 | 0x01 => 15,
            0x06 | 0x10 | 0x11 | 0x12 | 0x1a | 0x29 => 8,
            0x0c => 6,
            0x13 => 19,
            0x14 => 13,
            0x16 => 44,
            0x1b | 0x2a => 17,
            0x1c => 11,
            0x1e => 14,
            0x20 => 30,
            0x28 | 0x2d | 0x2e | 0x3d | 0x3e => 5,
            0x30 => 23,
            0x3f => 39,
            _ => 1,
        };
        cycles - 1
    }

    /// Issue a full COP2 instruction word. Add the returned cycles to the CPU
    /// issue timestamp (the instruction's own cycle is already accounted for).
    /// Unassigned functions clear FLAG but introduce no additional latency.
    #[must_use]
    pub fn execute(&mut self, word: u32) -> u64 {
        self.execute_squeezed(word, UNSQUEEZED)
    }

    /// The same, but have projected vertices only `squeeze` / 65536 as far to
    /// either side. On a screen that is wider by as much, they show more of the
    /// world in its right shape. Beetle does this in `TransformXY`.
    #[must_use]
    pub(crate) fn execute_squeezed(&mut self, word: u32, squeeze: u32) -> u64 {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::GteCommands, 1);
        let mode = Mode {
            shift: if word & (1 << 19) != 0 { 12 } else { 0 },
            ir_min: if word & (1 << 10) != 0 { 0 } else { -32768 },
            squeeze,
        };
        self.control[31] = 0;
        let op = word & 63;
        match op {
            0x00 | 0x01 => {
                self.project(mode, 1);
            }
            0x06 => {
                self.nclip();
            }
            0x0c => {
                self.outer_product(mode);
            }
            0x10 | 0x11 | 0x1a | 0x29 => {
                self.depth_cue(mode, op);
            }
            0x12 => {
                let field = |bit: u32| ((word >> bit) & 3) as usize;
                let transform = self.transform(field(17), field(13));
                self.multiply(mode, &transform, field(15), false);
            }
            0x13 | 0x14 | 0x16 | 0x1b | 0x1c | 0x1e | 0x20 | 0x3f => self.lighting(mode, op),
            0x28 => {
                self.store_vector(mode, self.ir().map(|v| v * v));
            }
            0x2a => {
                for _ in 0..3 {
                    self.depth_cue(mode, op);
                }
            }
            0x2d | 0x2e => {
                self.average_z(if op == 0x2d { 3 } else { 4 });
            }
            0x30 => {
                self.project(mode, 3);
            }
            0x3d | 0x3e => {
                self.general_product(mode, op == 0x3e);
            }
            _ => {}
        }
        self.write_control(31, self.control[31]);
        Self::duration(word)
    }

    fn ir(&self) -> [i64; 3] {
        [9, 10, 11].map(|i| i64::from(self.data[i]))
    }

    fn limit(&mut self, value: i32, min: i32, max: i32, flag: usize) -> i32 {
        let result = value.clamp(min, max);
        if result != value {
            self.control[31] |= 1 << flag;
        }
        result
    }

    // Beetle's color/GPL overflow test includes the maximum positive value;
    // its matrix adder instead flags only on crossing the signed 44-bit range.
    fn wrap_mac(&mut self, lane: usize, value: i64, matrix: bool) -> i64 {
        if value >= (1_i64 << 43) - i64::from(!matrix) {
            self.control[31] |= 1 << (30 - lane);
        } else if value < -(1_i64 << 43) {
            self.control[31] |= 1 << (27 - lane);
        }
        (value << 20) >> 20
    }

    fn store_vector(&mut self, mode: Mode, values: [i64; 3]) {
        for (i, value) in values.into_iter().enumerate() {
            let mac = (value >> mode.shift) as i32;
            self.data[25 + i] = mac;
            self.data[9 + i] = self.limit(mac, mode.ir_min, 32767, 24 - i);
        }
    }
}
