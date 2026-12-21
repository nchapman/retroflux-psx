// SPDX-License-Identifier: GPL-2.0-or-later
//! Optical head, synthesized CHD sub-Q, two-frame pipeline and data decoder.
use super::{Disc, Drive, END, Motion, READY};
use std::io;

pub(super) fn bcd(n: u8) -> u8 {
    (n / 10) << 4 | (n % 10)
}
pub(super) fn from_bcd(n: u8) -> u8 {
    (n >> 4) * 10 + (n & 15)
}
pub(super) fn msf(frames: u32) -> [u8; 3] {
    [frames / 4500, frames / 75 % 60, frames % 75].map(|n| bcd(n as u8))
}
pub(super) fn lba(address: &[u8]) -> i32 {
    address[..3]
        .iter()
        .zip([4500, 75, 1])
        .map(|(&v, scale)| i32::from(from_bcd(v)) * scale)
        .sum::<i32>()
        - 150
}

// Unrecorded Mode 2 pregaps are blank Form 2 sectors. The subheader and
// payload are identical in each, so the EDC does not depend on position.
fn gap_sector(absolute: [u8; 3]) -> [u8; 2352] {
    let mut raw = [0; 2352];
    raw[1..11].fill(0xff);
    raw[12..15].copy_from_slice(&absolute);
    raw[15] = 2;
    raw[18] = 0x20;
    raw[22] = 0x20;
    let mut edc = 0u32;
    for &v in &raw[16..2348] {
        edc ^= u32::from(v);
        for _ in 0..8 {
            edc = (edc >> 1) ^ if edc & 1 == 0 { 0 } else { 0xd8018001 };
        }
    }
    raw[2348..].copy_from_slice(&edc.to_le_bytes());
    raw
}

impl Drive {
    // Only the most recent *valid* Q packet is exposed through GetlocP.
    // Return true when the head is over recorded (rather than virtual) data.
    pub(super) fn latch_position(&mut self, disc: &impl Disc, sector: i32) -> bool {
        let frame = sector as u32;
        if frame >= disc.lead_out_lba() {
            return false;
        }
        let mut number = disc.track_count();
        let mut track = disc.track(number);
        while number > 1 && frame < track.start_lba - track.pregap {
            number -= 1;
            track = disc.track(number);
        }
        let index = frame >= track.start_lba;
        self.data_track = !track.audio
            && !(frame + 150 < track.start_lba && number > 1 && disc.track(number - 1).audio);
        let [m, s, f] = msf(frame.abs_diff(track.start_lba));
        let [am, asec, af] = msf(frame + 150);
        self.position = [bcd(number), u8::from(index), m, s, f, am, asec, af];
        index || track.stored_pregap
    }

    pub(super) fn sector_tick(&mut self, disc: &mut impl Disc) -> io::Result<()> {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::CdSectorTicks, 1);
        match self.motion {
            Motion::Stopped => return Ok(()),
            Motion::Physical => {
                self.logical = false;
                self.motion = self.after_seek;
                self.report_delay = 24_000_000;
                self.lba = if self.motion.holding() {
                    (self.target - 9).max(-150)
                } else {
                    self.target
                };
                // A physical landing contributes a period in addition to
                // the period scheduled by the immediate sector read below.
                self.sector_in = self.interval();
            }
            Motion::Logical => {
                self.lba = self.target;
                self.logical = true;
                self.motion = Motion::Verify;
            }
            _ => {}
        }
        if self.lba >= 337_350 && self.lba >= disc.lead_out_lba() as i32 + 300 {
            self.failed = true;
            self.motion = Motion::Stopped;
            self.clear_pipe();
            return Ok(());
        }
        // The previous Q latch classifies the sector being evicted, not the
        // Q packet belonging to that sector nor the one about to be read.
        if self.pipe.len() == 2
            && let Some(raw) = self.pipe.pop_front()
        {
            self.decode(&raw);
        }
        let raw = if self.latch_position(disc, self.lba) {
            disc.read_sector(self.lba as u32)?
        } else if self.lba >= 0 && (self.lba as u32) < disc.lead_out_lba() && self.data_track {
            gap_sector(msf(self.lba as u32 + 150))
        } else {
            // Virtual silence or the head hovering outside program space;
            // a host I/O failure above must never reach this branch.
            [0; 2352]
        };
        if self.motion == Motion::Playing && self.playback(&raw) {
            return Ok(());
        }
        self.pipe.push_back(raw);
        self.sector_in += self.interval();
        if self.motion == Motion::Playing && self.scan != 0 {
            self.lba = (self.lba + self.scan).max(0);
        } else {
            self.lba += 1;
        }
        if self.motion.holding() {
            if self.lba >= self.target + if self.logical { 2 } else { 0 } {
                self.lba = (self.lba - 9).max(-150);
            }
        } else {
            self.sectors_read = self.sectors_read.wrapping_add(1);
        }
        Ok(())
    }

    fn decode(&mut self, raw: &[u8; 2352]) {
        if self.data_track
            && (matches!(self.motion, Motion::Verify | Motion::Reading)
                || (self.logical && self.motion.holding()))
        {
            self.header = Some(std::array::from_fn(|i| raw[12 + i]));
        }
        if self.motion == Motion::Verify {
            let matched = if self.data_track {
                lba(&raw[12..15]) == self.target
            } else {
                self.mode & 1 != 0
            };
            if matched {
                self.motion = self.after_seek;
                self.report_delay = 24_000_000;
            } else if self.retries == 0 {
                self.logical = false;
                self.motion = Motion::Standby;
                self.failed = true;
            } else {
                self.retries -= 1;
            }
        }
        if !self.data_track {
            if self.motion == Motion::Playing
                || (self.motion == Motion::Reading && self.mode & 1 != 0)
            {
                self.audio.cdda(raw, self.mode & 0x80 != 0);
            }
            return;
        }
        if self.motion != Motion::Reading {
            return;
        }
        if self.mode & 0x40 != 0 && raw[15] == 2 && raw[18] & 0x64 == 0x64 {
            if self.mode & 8 == 0 || raw[16..18] == self.filter {
                self.audio.xa(raw);
            }
            return;
        }
        let bytes = match self.mode & 0x30 {
            0 => &raw[24..2072],
            0x20 => &raw[12..],
            _ => &raw[24..],
        };
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::CdDataSectors, 1);
        self.data.size = bytes.len();
        self.data.sector[..bytes.len()].copy_from_slice(bytes);
        let status = self.status();
        self.queue(READY, &[status]);
    }

    // Return true if autopause consumed the event without refilling the pipe.
    fn playback(&mut self, raw: &[u8; 2352]) -> bool {
        let [track, index, m, s, f, am, asec, af] = self.position;
        if self.mode & 2 != 0 && track != 0 && *self.play_track.get_or_insert(track) != track {
            let status = self.status();
            self.queue(END, &[status]);
            self.target = self.lba;
            self.motion = Motion::Paused;
            self.clear_pipe();
            self.sector_in = 0;
            return true;
        }
        let changed = self.last_frame != af >> 4;
        self.last_frame = af >> 4;
        if self.mode & 4 != 0 && self.report_delay == 0 && track != 0 && (changed || self.scan != 0)
        {
            let ch = usize::from(asec & 1) * 2;
            let peak = raw
                .as_chunks::<4>()
                .0
                .iter()
                .map(|pair| i16::from_le_bytes([pair[ch], pair[ch + 1]]).unsigned_abs())
                .max()
                .unwrap_or(0);
            let [lo, hi] = (peak.min(0x7fff) | (u16::from(asec & 1) << 15)).to_le_bytes();
            let [min, sec, frame] = if af & 0x10 != 0 {
                [m, s | 128, f]
            } else {
                [am, asec, af]
            };
            let status = self.status();
            self.queue(READY, &[status, track, index, min, sec, frame, lo, hi]);
        }
        false
    }
}
