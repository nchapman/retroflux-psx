// SPDX-License-Identifier: GPL-2.0-or-later
//! Stock-clock PSX CD controller. Source-informed port of Mednafen / Beetle
//! PSX `mednafen/psx/cdc.c`, `cdc_fifo.h`, `mednafen/cdrom/CDAccess_CHD.c`
//! and `libretro.c` at 0e58788ab10521f18a96c5b0a956589044a7c6c1.
//!
//! Power on with verified media already mounted. Advance before bus accesses,
//! sample the IRQ line after events and writes, and pull one audio sample per
//! SPU tick **after** coincident CD events. A clone retains all continuation
//! state but no media handles. The caller can change the selected disc only
//! while the tray is open; the drive does not access it until spin-up ends.
//!
//! The bus mirrors these four registers through 0x1f80180f. Beetle performs
//! one byte operation even on wider accesses, with read waits of 6, 12 or 24
//! clocks for byte, halfword or word respectively. The bus owns those waits.
//! Channel 3 reads unconditionally; [`Drive::data_ready`] is the controller
//! status bit, not a DMA stall condition.

mod audio;
mod command;
mod sector;
mod state;
#[cfg(test)]
mod tests;

use audio::Audio;
use command::{Command, Jitter, Phase};
use std::collections::VecDeque;
use std::io;

const CLOCK: u32 = 33_868_800;
const READY: u8 = 1;
const COMPLETE: u8 = 2;
const ACK: u8 = 3;
const END: u8 = 4;
const ERROR: u8 = 5;

/// Immutable track layout. Track numbers are one-based; LBA 0 is 00:02:00.
#[derive(Clone, Copy, Debug)]
pub struct Track {
    /// First sector of index 01.
    pub start_lba: u32,
    /// Frames of index 00 immediately preceding the start, excluding lead-in.
    pub pregap: u32,
    /// True if index 00 is backed by recorded bytes.
    pub stored_pregap: bool,
    /// True for CD-DA, false for Mode 2 raw data.
    pub audio: bool,
}

/// Bounded, synchronous access to a validated, single-session disc. Tracks
/// cover the program area contiguously, including any virtual pregaps.
pub trait Disc {
    /// Number of tracks, 1..=99.
    fn track_count(&self) -> u8;
    /// Layout of a track numbered 1 through `track_count()` inclusive.
    fn track(&self, number: u8) -> Track;
    /// Exclusive upper bound of the program area in sectors.
    fn lead_out_lba(&self) -> u32;
    /// Licensed region (e.g. `Some(*b"SCEA")`), or `None` for a music CD.
    fn disc_id(&self) -> Option<[u8; 4]>;
    /// Supply a recorded sector, including sync and header for data or
    /// interleaved signed little-endian 16-bit stereo samples for audio.
    ///
    /// # Errors
    /// Host read/decode failures must propagate, never substitute bytes.
    fn read_sector(&mut self, lba: u32) -> io::Result<[u8; 2352]>;
}

// Discriminants are part of the fixed state layout.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Motion {
    Stopped = 0,
    Paused = 1,
    Standby = 2,
    Physical = 3,
    Logical = 4,
    Verify = 5,
    Playing = 6,
    Reading = 7,
}

impl Motion {
    fn holding(self) -> bool {
        matches!(self, Self::Paused | Self::Standby)
    }
    fn seeking(self) -> bool {
        matches!(self, Self::Physical | Self::Logical | Self::Verify)
    }
}

#[derive(Clone, Default)]
struct Response {
    bytes: [u8; 16],
    count: u8,
    pos: u8,
}

impl Response {
    fn new(bytes: &[u8]) -> Self {
        let mut result = Self {
            count: bytes.len() as u8,
            ..Self::default()
        };
        result.bytes[..bytes.len()].copy_from_slice(bytes);
        result
    }
}

#[derive(Clone)]
struct Data {
    sector: [u8; 2340],
    size: usize,
    fifo: [u8; 4096],
    pos: usize,
    end: usize,
}

impl Data {
    fn request(&mut self, value: u8) {
        if value & 0x80 != 0 {
            if self.pos != self.end {
                return;
            }
            self.pos = 0;
            // A second transfer without a new sector exposes the stale sector
            // buffer, then zero padding to the full FIFO size.
            self.end = if self.size == 0 {
                self.fifo[..2340].copy_from_slice(&self.sector);
                self.fifo[2340..].fill(0);
                4096
            } else {
                self.fifo[..self.size].copy_from_slice(&self.sector[..self.size]);
                std::mem::take(&mut self.size)
            };
        } else if value & 0x40 != 0 {
            self.pos = (self.pos + 4).min(self.end);
        } else {
            self.pos = self.end;
        }
    }
    fn pop(&mut self) -> u8 {
        if self.pos == self.end {
            return 0;
        }
        let byte = self.fifo[self.pos];
        self.pos += 1;
        byte
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tray {
    Loaded,
    Open,
    Empty,
}

/// Controller registers, sequencer, optics, decoder and audio history.
#[derive(Clone)]
pub struct Drive {
    bank: u8,
    command: Command,
    jitter: Jitter,
    result: Response,
    flags: u8,
    mask: u8,
    inhibit: u32,
    pending: Option<(u8, Response)>,
    tray: Tray,
    startup_in: u32,
    changed: bool,
    mode: u8,
    filter: [u8; 2],
    motion: Motion,
    after_seek: Motion,
    failed: bool,
    logical: bool,
    retries: u8,
    location: i32,
    dirty: bool,
    target: i32,
    lba: i32,
    sector_in: u32,
    sectors_read: u32,
    pipe: VecDeque<[u8; 2352]>,
    header: Option<[u8; 8]>,
    position: [u8; 8],
    data_track: bool,
    data: Box<Data>,
    audio: Audio,
    scan: i32,
    play_track: Option<u8>,
    report_delay: u32,
    last_frame: u8,
}

impl Default for Drive {
    fn default() -> Self {
        Self {
            bank: 0,
            command: Command::default(),
            jitter: Jitter::default(),
            result: Response::default(),
            flags: 0,
            mask: 0,
            inhibit: 0,
            pending: None,
            tray: Tray::Loaded,
            startup_in: 0,
            changed: true,
            mode: 0x20,
            filter: [0; 2],
            motion: Motion::Stopped,
            after_seek: Motion::Stopped,
            failed: true,
            logical: false,
            retries: 0,
            location: 0,
            dirty: true,
            target: 0,
            lba: 0,
            sector_in: 0,
            sectors_read: 0,
            pipe: VecDeque::with_capacity(2),
            header: None,
            position: [0; 8],
            data_track: false,
            data: Box::new(Data {
                sector: [0; 2340],
                size: 0,
                fifo: [0; 4096],
                pos: 0,
                end: 0,
            }),
            audio: Audio::default(),
            scan: 0,
            play_track: None,
            report_delay: 0,
            last_frame: 0xff,
        }
    }
}

impl Drive {
    pub(crate) fn tray(&self) -> Tray {
        self.tray
    }

    pub(crate) fn power(&mut self) {
        *self = Self {
            tray: self.tray,
            ..Self::default()
        };
    }

    /// Apply a lid edge at the current clock. Beetle's DMForceStop cancels
    /// queued sector reports, not the latched IRQ, DMA bytes or decoded audio.
    pub(crate) fn set_tray(&mut self, tray: Tray) {
        if tray == self.tray {
            return;
        }
        self.tray = tray;
        self.header = None;
        if tray != Tray::Loaded {
            if !matches!(self.motion, Motion::Paused | Motion::Stopped)
                || self.command.phase == Phase::Second
            {
                self.command.op = 0;
                self.command.phase = Phase::Start;
                self.command.count = 0;
                self.command.delay = 0;
            }
            // DMForceStop leaves an earlier insertion timer running. It
            // may still set the motor bit, but cannot make absent media ready.
            self.sector_in = 0;
            self.motion = Motion::Stopped;
            self.failed = true;
            self.pending = None;
            self.clear_pipe();
        } else {
            self.startup_in = CLOCK;
            self.changed = true;
        }
    }

    fn disc_ready(&self) -> bool {
        self.tray == Tray::Loaded && self.startup_in == 0
    }

    /// Level of the CD interrupt output (I_STAT bit 2 source).
    pub fn irq(&self) -> bool {
        self.flags & self.mask & 31 != 0
    }

    /// Whether the CPU/DMA data FIFO has at least one byte.
    pub fn data_ready(&self) -> bool {
        self.data.pos != self.data.end
    }

    /// CPU clocks to the next controller event, excluding SPU sample ticks.
    pub fn next_event(&self) -> Option<u32> {
        let ready = if self.flags & 15 == 0 {
            self.inhibit
        } else {
            0
        };
        // The optics cannot have a sector scheduled during spin-up.
        let mechanical = self.startup_in.max(self.sector_in);
        crate::earliest_countdown(self.command.delay, mechanical, ready)
    }

    /// Run elapsed CPU clocks, preserving the order of simultaneous events.
    /// Split at SPU ticks and any point where the machine must observe IRQs.
    ///
    /// # Errors
    /// A host media failure aborts emulation; discard this continuation and
    /// restore a known checkpoint. Guest seek errors instead produce INT5.
    pub fn advance(&mut self, mut clocks: u32, disc: &mut impl Disc) -> io::Result<()> {
        while clocks != 0 {
            let Some(next) = self.next_event() else { break };
            let step = clocks.min(next);
            clocks -= step;
            self.advance_step(step, disc)?;
        }
        Ok(())
    }

    // The system scheduler has already bounded this step by next_event().
    // Preserve advance's no-event behavior even with a pending response.
    #[inline]
    pub(crate) fn advance_step(&mut self, step: u32, disc: &mut impl Disc) -> io::Result<()> {
        debug_assert!(self.next_event().is_none_or(|n| step <= n));
        if self.startup_in != 0 {
            self.startup_in -= step;
            if self.startup_in == 0 {
                self.target = self.lba;
                self.logical = false;
                self.motion = Motion::Paused;
            }
        }
        if self.flags & 15 == 0
            && (self.inhibit != 0 || self.sector_in != 0 || self.command.delay != 0)
        {
            self.inhibit = self.inhibit.saturating_sub(step);
            self.deliver();
        }
        if self.sector_in != 0 {
            self.report_delay = self.report_delay.saturating_sub(step);
            self.sector_in -= step;
            if self.sector_in == 0 {
                self.sector_tick(disc)?;
            }
        }
        if self.command.delay != 0 {
            self.command.delay -= step;
            if self.command.delay == 0 {
                self.command.delay = if self.inhibit != 0 {
                    self.inhibit
                } else {
                    self.command_tick(disc)
                };
            }
        }
        Ok(())
    }

    /// Inspect a register byte at 0x1f801800..=0x1f801803 (or offset 0..=3).
    pub fn peek(&self, addr: u32) -> u8 {
        match addr & 3 {
            0 => {
                let c = &self.command;
                self.bank
                    | (u8::from(c.read == c.write) << 3)
                    | (u8::from(c.write.wrapping_sub(c.read) & 16 == 0) << 4)
                    | (u8::from(self.result.count != 0) << 5)
                    | (u8::from(self.data_ready()) << 6)
                    | (u8::from(c.delay != 0 && c.phase != Phase::Second) << 7)
            }
            1 => self.result.bytes[self.result.pos as usize],
            2 if self.data_ready() => self.data.fifo[self.data.pos],
            2 => 0,
            _ if self.bank & 1 != 0 => 0xe0 | self.flags,
            _ => 0xff,
        }
    }

    /// Read a register byte, advancing the result or data FIFO when selected.
    pub fn read(&mut self, addr: u32) -> u8 {
        let v = self.peek(addr);
        match addr & 3 {
            1 => {
                self.result.pos = (self.result.pos + 1) & 15;
                self.result.count = self.result.count.wrapping_sub(1) & 31;
            }
            2 => return self.data.pop(),
            _ => {}
        }
        v
    }

    /// Consume a little-endian channel 3 word. Empty lanes read as zero.
    pub fn dma_read(&mut self) -> u32 {
        u32::from_le_bytes(std::array::from_fn(|_| self.data.pop()))
    }

    /// Write one register byte at the current emulated time.
    pub fn write(&mut self, addr: u32, value: u8) {
        match (self.bank, addr & 3) {
            (_, 0) => self.bank = value & 3,
            (0, 1) => {
                self.command.op = value;
                self.command.phase = Phase::Start;
                self.command.count = 0;
                self.command.delay = 12_315 + self.jitter.draw(3000);
            }
            (0, 2) => {
                let c = &mut self.command;
                c.fifo[(c.write & 15) as usize] = value;
                c.write = (c.write + 1) & 31;
            }
            (0, 3) => {
                self.data.request(value);
                if value & 0x20 != 0 {
                    self.flags |= 16;
                }
            }
            (1, 2) => self.mask = value,
            (1, 3) => {
                self.flags &= !value;
                if value & 0x80 != 0 {
                    // Interface reset does not reseed the system RNG or erase
                    // the stale bytes visible on an empty sector request.
                    let mut reset = Self {
                        jitter: self.jitter,
                        logical: self.logical,
                        tray: self.tray,
                        startup_in: self.startup_in,
                        ..Self::default()
                    };
                    reset.data.sector = self.data.sector;
                    *self = reset;
                }
                if value & 0x40 != 0 {
                    self.command.read = 0;
                    self.command.write = 0;
                }
            }
            (2, 2) => self.audio.pending[0][0] = value,
            (2, 3) => self.audio.pending[0][1] = value,
            (3, 1) => self.audio.pending[1][1] = value,
            (3, 2) => self.audio.pending[1][0] = value,
            (3, 3) if value & 0x20 != 0 => self.audio.volume = self.audio.pending,
            _ => {}
        }
    }

    /// Drain one 44.1 kHz stereo pair for the SPU, including CD volume/mute.
    pub fn audio_sample(&mut self) -> [i16; 2] {
        self.audio.sample()
    }

    fn status(&mut self) -> u8 {
        let changed = std::mem::take(&mut self.changed);
        let state = match self.motion {
            Motion::Stopped => 0,
            Motion::Playing => 0x82,
            Motion::Reading if self.header.is_some() => 0x22,
            Motion::Paused | Motion::Standby => 2,
            _ => 0x42,
        };
        state | (u8::from(self.tray != Tray::Loaded || changed) << 4)
    }

    fn respond(&mut self, irq: u8, bytes: &[u8]) {
        self.result = Response::new(bytes);
        self.raise(irq);
    }
    fn raise(&mut self, irq: u8) {
        self.flags = (self.flags & 16) | irq;
        self.inhibit = 2000;
    }
    fn queue(&mut self, irq: u8, bytes: &[u8]) {
        self.pending = Some((irq, Response::new(bytes)));
        self.deliver();
    }
    fn deliver(&mut self) {
        if self.inhibit == 0
            && let Some((irq, response)) = self.pending.take()
        {
            self.result = response;
            self.raise(irq);
        }
    }
    fn interval(&self) -> u32 {
        (CLOCK / 75) >> (self.mode >> 7)
    }
    fn clear_pipe(&mut self) {
        self.pipe.clear();
        self.sectors_read = 0;
    }
}
