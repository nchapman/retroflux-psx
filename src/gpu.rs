//! NTSC PlayStation GPU. Source-informed port of Mednafen / Beetle PSX
//! 0e58788ab10521f18a96c5b0a956589044a7c6c1, mednafen/psx/gpu.c,
//! gpu_{common,raster,update,uv_phase}.h, gpu_{line,polygon,sprite}.c,
//! rhi/rhi_intf.c and libretro.c. Mednafen Team and libretro contributors,
//! GPL-2.0-or-later; see COPYING.

use std::collections::VecDeque;

mod canvas;
mod display;
mod draw;
mod enhanced;
mod state;
#[cfg(test)]
mod tests;
mod transfer;
mod worker;

use crate::precision::Tag;
use canvas::{Canvas, Clut, Lendable, Op};
use display::{Display, Scan};
use draw::{Drawing, Vertex};
use enhanced::Enhancement;
pub(crate) use enhanced::Picture;
pub(crate) use enhanced::{Geometry, MAX_SOFTWARE_SHIFT, Settings};
#[cfg(feature = "hardware")]
pub(crate) use enhanced::{gles::Gles, hardware::Drawer, vulkan::Vulkan};
use transfer::Cursor;
use worker::Worker;

#[derive(Clone, Copy, Default)]
enum Pending {
    #[default]
    Command,
    Upload(Cursor),
    Download(Cursor),
    Quad(u8, [Vertex; 2]),
    Polyline(u8, Vertex),
}

/// GPU registers, command and transfer state, VRAM and the running scanout.
#[cfg_attr(test, derive(Clone))]
pub struct Gpu {
    canvas: Lendable,
    worker: Worker,
    fifo: VecDeque<u32>,
    /// Which words of the queue a patch sent, a bit for each.
    free: u32,
    pending: Pending,
    credit: i32,
    /// Credit for each clock. A patch may need the GPU to draw faster.
    pace: i32,
    #[cfg(feature = "timing-controls")]
    pub(crate) draw_cost: crate::timing::Cost,
    drawing: Drawing,
    display: Display,
    scan: Scan,
    dma: u32,
    irq: bool,
    data: u32,
    latch: u32,
    // Never part of a save state, and never read back by the console. The
    // picture itself is with the canvas.
    enhancement: Option<Box<Enhancement>>,
    /// Trade exact timing for speed: run commands as they arrive, and only
    /// estimate how long they take. The whole machine asks this, for the CPU,
    /// transfers, timers and the drive follow. A setting, not part of a save
    /// state.
    loose: bool,
    /// The last palette asked for, which need not be asked for again.
    palette: Option<Clut>,
}

/// Credit that the console's GPU gets for each clock.
const PACE: i32 = 2;
const MAX_SPEED_SHIFT: u32 = 3;
/// The most that drawing can owe: at most one primitive issues on positive
/// credit, for two clocks per pixel plus a four-clock texture miss and
/// setup/palette costs.
const MAX_COST: i32 = 6 * 1024 * 512 + 1024;

const LONGEST_COMMAND: usize = 9;

fn ends_polyline(word: u32) -> bool {
    word & 0xf000_f000 == 0x5000_5000
}

impl Default for Gpu {
    fn default() -> Self {
        Self {
            canvas: Canvas::default().into(),
            worker: Worker::default(),
            fifo: VecDeque::with_capacity(32),
            free: 0,
            pending: Pending::Command,
            credit: 0,
            pace: PACE,
            drawing: Drawing::default(),
            display: Display::default(),
            scan: Scan::default(),
            dma: 0,
            irq: false,
            data: 0,
            latch: 0,
            enhancement: None,
            loose: false,
            #[cfg(feature = "timing-controls")]
            draw_cost: Default::default(),
            palette: None,
        }
    }
}

impl Gpu {
    /// Physical GPUREAD / GPUSTAT. A subword read still consumes a whole word.
    pub fn read(&mut self, address: u32) -> u32 {
        let word = match address & !3 {
            0x1f80_1810 => self.read_data(),
            0x1f80_1814 => self.status(),
            _ => 0,
        };
        word >> (8 * (address & 3))
    }

    /// Physical GP0 / GP1 write. DMA data words go to 0x1f80_1810 as well.
    pub fn write(&mut self, address: u32, value: u32) {
        let word = value << (8 * (address & 3));
        match address & !3 {
            0x1f80_1810 if self.can_write() => {
                self.fifo.push_back(word);
                if let Some(e) = &mut self.enhancement {
                    e.vertices.push(word);
                }
                self.issue_ready();
            }
            0x1f80_1814 => self.control(word),
            _ => {}
        }
    }

    /// GP0 write from a list of a patch. A command that starts with such a word
    /// takes no time to draw, as in Beetle (`GPU_WriteDMAPatch`), so what the
    /// game draws goes on as it would have.
    pub(crate) fn write_free(&mut self, word: u32) {
        if self.can_write() {
            self.free |= 1 << self.fifo.len();
        }
        self.write(0x1f80_1810, word);
    }

    /// Whether one more GP0 word would only wait for the rest of its command.
    pub(crate) fn would_queue(&self, word: u32) -> bool {
        let waits = !matches!(self.pending, Pending::Upload(_) | Pending::Download(_));
        let first = self.fifo.front().copied().unwrap_or(word);
        waits && self.fifo.len() + 1 < self.next_command(first).1
    }

    /// See [`Self::loose`]. Not while the canvas is lent.
    pub(crate) fn set_loose(&mut self, on: bool) {
        self.loose = on;
        self.canvas.loose = on;
        if on {
            // Nothing replaces what the cache holds from here on, so it would
            // be out of date for a machine with exact timing.
            self.canvas.cache.keys.forget_texture();
        }
    }

    pub(crate) fn loose(&self) -> bool {
        self.loose
    }

    /// Describe the vertex that the next GP0 word is a copy of.
    pub(crate) fn tag(&mut self, tag: Tag) {
        if let Some(e) = &mut self.enhancement {
            e.vertices.next = tag;
        }
    }

    #[cfg(test)]
    pub(crate) fn scaled(&mut self, x: usize, y: usize) -> u16 {
        self.canvas.enhanced.as_mut().unwrap().pixel(x, y)
    }

    /// Largest dimensions of the enhanced picture relative to the console's.
    /// The host asks before it lends a GPU, so this does not shrink if there
    /// turns out to be none.
    pub fn video_scale(&self) -> u32 {
        let enhancement = self.enhancement.as_ref();
        enhancement.map_or(1, |e| 1 << e.settings.shift)
    }

    /// The next `words` queued words are leaving the FIFO.
    fn popped(&mut self, words: usize) {
        self.free >>= words;
        if let Some(e) = &mut self.enhancement {
            e.vertices.pop(words);
        }
    }

    /// IRQ1 level. Cleared by GP1(02h) or GPU reset, not by I_STAT.
    pub fn irq_pending(&self) -> bool {
        self.irq
    }

    /// Whether GPUREAD is supplying VRAM rather than the GPU info register.
    pub fn read_ready(&self) -> bool {
        matches!(self.pending, Pending::Download(_))
    }

    /// GP0 input capacity, distinct from the DMA block readiness bit.
    pub fn can_write(&self) -> bool {
        self.fifo.len() < 16
            || (matches!(self.pending, Pending::Command)
                && self.fifo.len() < 16 + Self::threshold(self.fifo[0]))
    }

    /// GPUSTAT bit 28: ready to start another DMA block or linked-list node.
    pub fn dma_ready(&self) -> bool {
        match self.pending {
            Pending::Quad(..) | Pending::Polyline(..) => false,
            Pending::Command => {
                self.fifo.is_empty() || self.fifo.len() < Self::threshold(self.fifo[0])
            }
            _ => self.fifo.is_empty(),
        }
    }

    fn threshold(first: u32) -> usize {
        let op = first >> 24;
        match op {
            0x02 => 3,
            0x60..=0x7f if op & 4 != 0 || op & 0x18 == 0 => 3,
            1 | 0x60..=0xdf | 0xe1 | 0xe2 | 0xe6 => 2,
            _ => 1,
        }
    }

    // Between command and scan edges, only the idle bit can change:
    // servicing draw clocks may pay off an empty FIFO's outstanding work.
    pub(crate) fn status_stable_until_event(&self) -> bool {
        self.credit >= 0 || !self.fifo.is_empty() || !matches!(self.pending, Pending::Command)
    }

    /// Non-consuming GPUSTAT inspection.
    pub fn status(&self) -> u32 {
        let idle =
            self.fifo.is_empty() && matches!(self.pending, Pending::Command) && self.credit >= 0;
        let mode = self.display.mode;
        (self.drawing.mode & 0x7ff)
            | (self.drawing.mask << 11)
            | (u32::from(!self.scan.field) << 13)
            | ((mode & 0x80) << 7)
            | ((self.drawing.mode & 0x800) << 4)
            | ((mode & 0x40) << 10)
            | ((mode & 0x3f) << 17)
            | (u32::from(self.display.off) << 23)
            | (u32::from(self.irq) << 24)
            | ((self.dma & 2) << 24)
            | (u32::from(idle) << 26)
            | (u32::from(self.read_ready()) << 27)
            | (u32::from(self.dma_ready()) << 28)
            | (self.dma << 29)
            | ((self.scan.read_y & 1) << 31)
    }

    fn control(&mut self, word: u32) {
        match word >> 24 {
            0 | 1 => {
                if self.enhancement.is_some() {
                    self.perform(Op::Abort, 0);
                }
                self.popped(self.fifo.len());
                self.fifo.clear();
                self.pending = Pending::Command;
                self.credit = self.credit.max(0);
                if word >> 24 == 0 {
                    self.drawing = Drawing::default();
                    self.palette = None;
                    self.perform(Op::Reset, 0);
                    self.reset_display();
                    self.irq = false;
                    self.dma = 0;
                    // GPUREAD survives a soft reset, its partial-update latch does not.
                    self.latch = 0;
                }
            }
            2 => self.irq = false,
            3 => self.display.off = word & 1 != 0,
            4 => self.dma = word & 3,
            5 => {
                self.display.x = word & 0x3fe;
                self.display.y = (word >> 10) & 511;
            }
            6 => self.display.horizontal = [word & 4095, (word >> 12) & 4095],
            7 => self.display.vertical = [word & 1023, (word >> 10) & 1023],
            8 => {
                self.display.mode = word & 255;
                self.update_display_timing();
            }
            9 => self.drawing.allow_disable = word & 1 != 0,
            0x10 => {
                self.latch = match word & 15 {
                    2 => (self.latch & !0xfffff) | self.drawing.window,
                    3 | 4 => (self.latch & !0xfffff) | self.drawing.clip[(word & 15) as usize - 3],
                    5 => (self.latch & !0x3fffff) | self.drawing.offset,
                    7 => 2,
                    8 => 0,
                    _ => return,
                };
                self.data = self.latch;
            }
            _ => {}
        }
    }

    /// Draw faster than the console, by a power of two. Scanout stays as it is.
    pub(crate) fn speed_up(&mut self, shift: u32) {
        self.pace = PACE << shift.min(MAX_SPEED_SHIFT);
    }

    /// The most credit that can be saved up.
    const fn most_credit(pace: i32) -> i32 {
        128 * pace
    }

    fn needs_credit(op: u8) -> bool {
        matches!(op, 1 | 2 | 0x1f..=0xdf | 0xe1 | 0xe2 | 0xe6)
    }

    // Beetle 0e58788: timed commands cannot issue while DrawTimeAvail
    // is negative. Include unpaid clocks and stop strictly before zero.
    pub(crate) fn quiet_clocks(&self) -> u32 {
        let Some(&first) = self.fifo.front() else {
            return u32::MAX;
        };
        if self.loose {
            // What is left waits for more words, or for a download to end.
            return u32::MAX;
        }
        let op = match self.pending {
            Pending::Command => (first >> 24) as u8,
            Pending::Polyline(op, _) | Pending::Quad(op, _) => op,
            Pending::Upload(_) | Pending::Download(_) => return 0,
        };
        if self.credit >= 0 || !Self::needs_credit(op) {
            return 0;
        }
        let unpaid = (self.credit.unsigned_abs() - 1) / self.pace as u32;
        unpaid.saturating_sub(self.elapsed_draw())
    }

    /// Clocks until the drawing so far would be done.
    pub(crate) fn busy_clocks(&self) -> u32 {
        let owed = self.credit.min(0).unsigned_abs().div_ceil(self.pace as u32);
        owed.saturating_sub(self.elapsed_draw())
    }

    /// Commands do not wait with loose timing, so what they owe adds up. Stay
    /// within what a state may hold.
    fn limit_debt(&mut self) {
        if self.loose {
            self.credit = self.credit.max(-MAX_COST);
        }
    }

    fn issue_ready(&mut self) {
        self.issue();
        // Exact timing leaves the next command to the next service.
        while self.loose && !self.fifo.is_empty() {
            let before = self.fifo.len();
            self.issue();
            if self.fifo.len() == before {
                break;
            }
        }
    }

    fn issue(&mut self) {
        let Some(&first) = self.fifo.front() else {
            return;
        };
        let (op, len) = match self.pending {
            Pending::Download(_) => return,
            Pending::Upload(cursor) => {
                self.popped(1);
                self.fifo.pop_front();
                self.upload(cursor, &[first]);
                return;
            }
            _ => self.next_command(first),
        };
        if self.credit < 0 && !self.loose && Self::needs_credit(op) {
            return;
        }
        if self.fifo.len() < len {
            return;
        }
        let mut packet = [0; LONGEST_COMMAND];
        let free = (self.free & 1 != 0).then_some(self.credit);
        self.popped(len);
        for (dst, word) in packet.iter_mut().zip(self.fifo.drain(..len)) {
            *dst = word;
        }
        #[cfg(feature = "timing-controls")]
        let before = self.credit;
        self.execute(op, &packet);
        #[cfg(feature = "timing-controls")]
        self.scale_draw_charge(before);
        self.credit = free.unwrap_or(self.credit);
        self.limit_debt();
    }

    // Change only new GP0 work, never outstanding debt from a snapshot.
    #[cfg(feature = "timing-controls")]
    fn scale_draw_charge(&mut self, before: i32) {
        if self.draw_cost.changed() {
            let cost = self.draw_cost.charge((before - self.credit) as u32);
            self.credit = (before - cost as i32).max(-MAX_COST);
        }
    }

    /// Run whole commands from many GP0 words at once. Any other timing than
    /// loose has to see each word arrive.
    pub(crate) fn write_loosely(&mut self, mut words: &[u32]) {
        debug_assert!(self.loose);
        while let Some((&first, rest)) = words.split_first() {
            // Words that wait go first, and enhancements follow each one.
            if self.fifo.is_empty() && self.enhancement.is_none() {
                match self.pending {
                    Pending::Download(_) => {}
                    Pending::Upload(cursor) => {
                        let sent = self.upload(cursor, words);
                        words = &words[sent..];
                        continue;
                    }
                    _ => {
                        let (op, len) = self.next_command(first);
                        if let Some((command, rest)) = words.split_at_checked(len) {
                            let mut packet = [0; LONGEST_COMMAND];
                            packet[..len].copy_from_slice(command);
                            self.execute(op, &packet);
                            self.limit_debt();
                            words = rest;
                            continue;
                        }
                    }
                }
            }
            self.write(0x1f80_1810, first);
            words = rest;
        }
    }

    // The opcode and the number of words of the command, or the part of one,
    // that starts with `first`.
    fn next_command(&self, first: u32) -> (u8, usize) {
        let op = match self.pending {
            Pending::Polyline(op, _) | Pending::Quad(op, _) => op,
            _ => (first >> 24) as u8,
        };
        let shaded = usize::from(op & 16 != 0);
        let textured = usize::from(op & 4 != 0);
        let len = match self.pending {
            Pending::Quad(..) => 1 + shaded + textured,
            Pending::Polyline(..) if ends_polyline(first) => 1,
            Pending::Polyline(..) => 1 + shaded,
            _ => match op {
                0x20..=0x3f => 4 + 3 * textured + 2 * shaded,
                0x40..=0x5f => 3 + shaded,
                0x60..=0x7f => 2 + textured + usize::from(op & 0x18 == 0),
                0x80..=0x9f => 4,
                2 | 0xa0..=0xdf => 3,
                _ => 1,
            },
        };
        (op, len)
    }

    fn execute(&mut self, op: u8, packet: &[u32; LONGEST_COMMAND]) {
        let first = packet[0];
        if matches!(self.pending, Pending::Polyline(..)) && ends_polyline(first) {
            self.pending = Pending::Command;
            return;
        }
        if matches!(self.pending, Pending::Command) && Self::needs_credit(op) {
            self.credit -= 2;
        }
        #[cfg(feature = "profile")]
        if matches!(self.pending, Pending::Command) {
            crate::profile::add(crate::profile::Counter::GpuGp0Commands, 1);
        }
        match op {
            1 => {
                self.palette = None;
                self.perform(Op::Forget, 0);
            }
            2 => self.fill(first, packet[1], packet[2]),
            0x1f => self.irq = true,
            0x20..=0x3f => self.polygon(op, packet),
            0x40..=0x5f => self.line(op, packet),
            0x60..=0x7f => self.rectangle(op, packet),
            0x80..=0x9f => self.copy(packet[1], packet[2], packet[3]),
            0xa0..=0xdf => self.transfer(op, packet[1], packet[2]),
            0xe1 => self.set_mode(first),
            0xe2 => self.drawing.window = first & 0xfffff,
            0xe3 | 0xe4 => self.drawing.clip[usize::from(op - 0xe3)] = first & 0xfffff,
            0xe5 => self.drawing.offset = first & 0x3fffff,
            0xe6 => self.drawing.mask = first & 3,
            _ => {}
        }
    }
}
