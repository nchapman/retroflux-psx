//! Motion decoder, ported from Mednafen / Beetle PSX `mednafen/psx/mdec.c`,
//! `FastFIFO.h` and `mdec_idct.h` (libretro/beetle-psx-libretro revision
//! 0e58788ab10521f18a96c5b0a956589044a7c6c1, GPL-2.0-or-later).
//!
//! Run [`Mdec::advance`] at DMA updates **before** servicing channels. The
//! machine owns MMIO wait states and must wake any suspended DMA cadence on
//! writes and data reads. Request lines gate a block, not individual words.

use std::collections::VecDeque;

mod decode;
mod state;
#[cfg(test)]
mod tests;

const FIFO_WORDS: usize = 32;
const EVENT_CLOCKS: i64 = 128;

/// All MDEC continuation state. Default is cold power-on; a control-port
/// reset, unlike power-on, retains the quantization and scale tables.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mdec {
    control: u32,
    command: u32,
    phase: Phase,
    clocks: i64,
    remaining: u16,
    input: VecDeque<u32>,
    output: VecDeque<u32>,
    pixels: VecDeque<u32>,
    decoder: decode::Decoder,
    row: u8,
    row_left: u8,
    row_words: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Idle = 0,
    Start = 1,
    Parameter = 2,
    Transform = 3,
    Drain = 4,
}

impl Mdec {
    /// Read MDEC0 (data) or MDEC1 (status) by physical address. CPU reads
    /// do not step the decoder or advance the DMA row cursor.
    pub fn read(&mut self, address: u32) -> u32 {
        if address & 4 == 0 {
            return self.output.pop_front().unwrap_or(0);
        }
        (u32::from(self.output.is_empty()) << 31)
            | (u32::from(self.input.len() == FIFO_WORDS) << 30)
            | (u32::from(self.phase != Phase::Idle) << 29)
            | (u32::from(self.dma_can_write()) << 28)
            | (u32::from(self.dma_can_read()) << 27)
            | ((self.command >> 2) & 0x0780_0000)
            | u32::from(self.remaining)
    }

    /// Write MDEC0 (command/parameter) or MDEC1 (control) by physical address.
    pub fn write(&mut self, address: u32, value: u32) {
        if address & 4 == 0 {
            if self.phase == Phase::Idle {
                self.clocks = self.clocks.max(1);
            }
            self.dma_write(value);
        } else {
            if value & (1 << 31) != 0 {
                self.phase = Phase::Idle;
                self.command = 0;
                self.remaining = 0;
                self.clocks = 0;
                self.input.clear();
                self.output.clear();
                self.pixels.clear();
                self.decoder.reset();
            }
            self.control = value & 0x7fff_ffff;
        }
    }

    /// Whether no amount of elapsed time alone can make progress.
    pub fn is_blocked(&self) -> bool {
        match self.phase {
            Phase::Idle | Phase::Parameter => self.input.is_empty(),
            Phase::Drain => self.output.len() == FIFO_WORDS,
            Phase::Start | Phase::Transform => false,
        }
    }

    /// Channel 0 request: space for an entire 32-word burst.
    pub fn dma_can_write(&self) -> bool {
        self.control & (1 << 30) != 0
            && self.phase != Phase::Idle
            && self.remaining != u16::MAX
            && self.input.is_empty()
    }

    /// Channel 1 request: a complete 32-word burst is available.
    pub fn dma_can_read(&self) -> bool {
        self.control & (1 << 29) != 0 && self.output.len() == FIFO_WORDS
    }

    /// Transfer one channel 0 word. Writes to a full FIFO are discarded.
    pub fn dma_write(&mut self, value: u32) {
        if self.input.len() < FIFO_WORDS {
            self.input.push_back(value);
            self.advance(0);
        }
    }

    /// Return a channel 1 word and a wrapping RAM displacement in **words**.
    /// The two horizontal 8x8 blocks interleave into 16-pixel scanlines.
    pub fn dma_read(&mut self) -> (u32, u32) {
        let Some(value) = self.output.pop_front() else {
            return (0, 0);
        };
        let offset = scatter(self.row, self.row_words);
        self.row_left = self.row_left.wrapping_sub(1);
        if self.row_left == 0 {
            self.row_left = self.row_words;
            self.row = self.row.wrapping_add(1);
        }
        self.advance(0);
        (value, offset)
    }

    /// Do the same as [`Mdec::dma_read`] for each of `words`, all at once.
    /// Returns how many it filled, which is none where that would differ.
    pub fn dma_read_run(&mut self, words: &mut [(u32, u32)]) -> usize {
        let ready = match self.phase {
            // Each word that leaves makes room for one of these.
            Phase::Drain if self.output.len() == FIFO_WORDS => self.pixels.len(),
            Phase::Idle | Phase::Parameter if self.input.is_empty() => FIFO_WORDS,
            Phase::Start | Phase::Transform if self.clocks <= 0 => FIFO_WORDS,
            _ => 0,
        };
        let count = words.len().min(ready).min(self.output.len());
        for (slot, value) in words.iter_mut().zip(self.output.drain(..count)) {
            *slot = (value, scatter(self.row, self.row_words));
            self.row_left = self.row_left.wrapping_sub(1);
            if self.row_left == 0 {
                self.row_left = self.row_words;
                self.row = self.row.wrapping_add(1);
            }
        }
        if count != 0 {
            self.advance(0);
        }
        count
    }

    /// Add elapsed CPU clocks at a DMA service point. Like Beetle, credit is
    /// capped at one stock event interval; debt carries across events and
    /// a timed phase resumes only on **positive** credit.
    pub fn advance(&mut self, clocks: u32) {
        self.clocks = (self.clocks + i64::from(clocks)).min(EVENT_CLOCKS);
        loop {
            match self.phase {
                Phase::Idle => {
                    let Some(command) = self.input.pop_front() else {
                        return;
                    };
                    #[cfg(feature = "profile")]
                    crate::profile::add(crate::profile::Counter::MdecCommands, 1);
                    self.command = command;
                    self.clocks -= 1;
                    self.phase = Phase::Start;
                }
                Phase::Start if self.clocks > 0 => self.start(),
                Phase::Parameter => {
                    let Some(word) = self.input.pop_front() else {
                        return;
                    };
                    self.remaining = self.remaining.wrapping_sub(1);
                    if self.command >> 29 == 1 {
                        #[cfg(feature = "profile")]
                        crate::profile::add(crate::profile::Counter::MdecDecodeWords, 1);
                        self.clocks -= self.decoder.decode(self.command, word, &mut self.pixels);
                        self.phase = Phase::Transform;
                    } else {
                        self.decoder.load(self.command, word);
                        self.finish_word();
                    }
                }
                Phase::Transform if self.clocks > 0 => self.phase = Phase::Drain,
                Phase::Drain => {
                    let count = (FIFO_WORDS - self.output.len()).min(self.pixels.len());
                    self.output.extend(self.pixels.drain(..count));
                    if !self.pixels.is_empty() {
                        return;
                    }
                    self.finish_word();
                }
                _ => return,
            }
        }
    }

    fn start(&mut self) {
        let count = match self.command >> 29 {
            1 => {
                self.output.clear();
                self.decoder.begin(self.command);
                self.row_words = [0, 0, 6, 4][(self.command >> 27 & 3) as usize];
                self.row_left = self.row_words;
                self.row = 0;
                self.command as u16
            }
            2 | 3 => {
                self.decoder.table_index = 0;
                if self.command >> 29 == 2 && self.command & 1 == 0 {
                    16
                } else {
                    32
                }
            }
            _ => {
                self.remaining = self.command as u16;
                self.phase = Phase::Idle;
                return;
            }
        };
        // Zero-length decode still enters the parameter loop (65536 words).
        self.remaining = count.wrapping_sub(1);
        self.phase = Phase::Parameter;
    }

    fn finish_word(&mut self) {
        self.phase = if self.remaining == u16::MAX {
            Phase::Idle
        } else {
            Phase::Parameter
        };
    }
}

/// How far from the cursor a row's words go, in words.
fn scatter(row: u8, row_words: u8) -> u32 {
    let mut offset = i32::from(row & 7);
    if row & 8 != 0 {
        offset -= 7;
    }
    (offset * i32::from(row_words)) as u32
}
