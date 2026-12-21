// SPDX-License-Identifier: GPL-2.0-or-later
//! Fixed-width continuation. The enclosing machine binds the disc and version.
use super::{
    Audio, CLOCK, Command, Data, Drive, END, Jitter, Motion, Phase, READY, Response, Tray,
};
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};
use std::collections::VecDeque;

pub(super) fn check(r: &Reader<'_>, valid: bool, reason: &'static str) -> Result<()> {
    if valid {
        Ok(())
    } else {
        Err(Error::new(r.position(), Kind::Invariant(reason)))
    }
}

pub(super) fn padding(r: &mut Reader<'_>, size: usize) -> Result<()> {
    let bytes = r.bytes(size)?;
    check(r, bytes.iter().all(|&b| b == 0), "nonzero CD padding")
}

impl TryFrom<u8> for Tray {
    type Error = ();
    fn try_from(value: u8) -> std::result::Result<Self, ()> {
        Ok(match value {
            0 => Self::Loaded,
            1 => Self::Open,
            2 => Self::Empty,
            _ => return Err(()),
        })
    }
}

impl TryFrom<u8> for Motion {
    type Error = ();
    fn try_from(value: u8) -> std::result::Result<Self, ()> {
        Ok(match value {
            0 => Self::Stopped,
            1 => Self::Paused,
            2 => Self::Standby,
            3 => Self::Physical,
            4 => Self::Logical,
            5 => Self::Verify,
            6 => Self::Playing,
            7 => Self::Reading,
            _ => return Err(()),
        })
    }
}

impl State for Response {
    const SIZE: usize = 16 + 2;
    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.bytes(&self.bytes)?;
        w.bytes(&[self.count, self.pos])
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let bytes = r.read()?;
        let [count, pos] = r.read::<[u8; 2]>()?;
        // Reads from an empty result FIFO wrap the five-bit count.
        check(r, count < 32 && pos < 16, "invalid CD response cursor")?;
        Ok(Self { bytes, count, pos })
    }
}

impl State for Data {
    const SIZE: usize = 2340 + 4096 + 3 * u16::SIZE;
    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.bytes(&self.sector)?;
        w.bytes(&self.fifo)?;
        w.write(&[self.size as u16, self.pos as u16, self.end as u16])
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let mut sector = [0; 2340];
        let mut fifo = [0; 4096];
        r.bytes_into(&mut sector)?;
        r.bytes_into(&mut fifo)?;
        let [size, pos, end] = r.read::<[u16; 3]>()?.map(usize::from);
        check(
            r,
            matches!(size, 0 | 2048 | 2328 | 2340),
            "invalid CD sector length",
        )?;
        check(
            r,
            pos <= end && matches!(end, 0 | 2048 | 2328 | 2340 | 4096),
            "invalid CD data FIFO",
        )?;
        Ok(Self {
            sector,
            size,
            fifo,
            pos,
            end,
        })
    }
}

fn pending_response(r: &mut Reader<'_>) -> Result<Option<(u8, Response)>> {
    let irq = r.read()?;
    if irq == 0 {
        padding(r, Response::SIZE)?;
        return Ok(None);
    }
    let response: Response = r.read()?;
    check(
        r,
        response.pos == 0 && matches!((irq, response.count), (READY, 1 | 8) | (END, 1)),
        "invalid CD pending response",
    )?;
    Ok(Some((irq, response)))
}

fn sector_pipe(r: &mut Reader<'_>) -> Result<VecDeque<[u8; 2352]>> {
    let len = usize::from(r.read::<u8>()?);
    check(r, len <= 2, "invalid CD sector pipe length")?;
    let mut pipe = VecDeque::with_capacity(2);
    for _ in 0..len {
        let mut raw = [0; 2352];
        r.bytes_into(&mut raw)?;
        pipe.push_back(raw);
    }
    padding(r, (2 - len) * 2352)?;
    Ok(pipe)
}

impl State for Drive {
    const SIZE: usize = 1
        + Command::SIZE
        + Jitter::SIZE
        + Response::SIZE
        + 6
        + 1
        + Response::SIZE
        + u8::SIZE
        + u32::SIZE
        + 4
        + 5
        + 1
        + 5 * u32::SIZE
        + 1
        + 2 * 2352
        + 9
        + 8
        + 1
        + Data::SIZE
        + Audio::SIZE
        + 10;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.bank)?;
        w.write(&self.command)?;
        w.write(&self.jitter)?;
        w.write(&self.result)?;
        w.bytes(&[self.flags, self.mask])?;
        w.write(&self.inhibit)?;
        if let Some((irq, response)) = &self.pending {
            w.write(irq)?;
            w.write(response)?;
        } else {
            w.bytes(&[0; 1 + Response::SIZE])?;
        }
        w.write(&(self.tray as u8))?;
        w.write(&self.startup_in)?;
        w.write(&self.changed)?;
        w.write(&self.mode)?;
        w.bytes(&self.filter)?;
        w.bytes(&[self.motion as u8, self.after_seek as u8])?;
        w.write(&self.failed)?;
        w.write(&self.logical)?;
        w.write(&self.retries)?;
        w.write(&self.location)?;
        w.write(&self.dirty)?;
        w.write(&self.target)?;
        w.write(&self.lba)?;
        w.write(&self.sector_in)?;
        w.write(&self.sectors_read)?;
        w.write(&(self.pipe.len() as u8))?;
        for raw in &self.pipe {
            w.bytes(raw)?;
        }
        for _ in self.pipe.len()..2 {
            w.bytes(&[0; 2352])?;
        }
        w.write(&self.header.is_some())?;
        w.bytes(&self.header.unwrap_or_default())?;
        w.bytes(&self.position)?;
        w.write(&self.data_track)?;
        w.write(self.data.as_ref())?;
        w.write(&self.audio)?;
        w.write(&self.scan)?;
        w.write(&self.play_track.unwrap_or(0))?;
        w.write(&self.report_delay)?;
        w.write(&self.last_frame)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let drive = Self {
            bank: r.read()?,
            command: r.read()?,
            jitter: r.read()?,
            result: r.read()?,
            flags: r.read()?,
            mask: r.read()?,
            inhibit: r.read()?,
            pending: pending_response(r)?,
            tray: r.tag("CD tray")?,
            startup_in: r.read()?,
            changed: r.read()?,
            mode: r.read()?,
            filter: r.read()?,
            motion: r.tag("CD motion")?,
            after_seek: r.tag("CD post-seek motion")?,
            failed: r.read()?,
            logical: r.read()?,
            retries: r.read()?,
            location: r.read()?,
            dirty: r.read()?,
            target: r.read()?,
            lba: r.read()?,
            sector_in: r.read()?,
            sectors_read: r.read()?,
            pipe: sector_pipe(r)?,
            header: if r.read()? {
                Some(r.read()?)
            } else {
                padding(r, 8)?;
                None
            },
            position: r.read()?,
            data_track: r.read()?,
            data: Box::new(r.read()?),
            audio: r.read()?,
            scan: r.read()?,
            play_track: match r.read()? {
                0 => None,
                n => Some(n),
            },
            report_delay: r.read()?,
            last_frame: r.read()?,
        };
        drive.validate(r)?;
        Ok(drive)
    }
}

impl Drive {
    fn validate(&self, r: &Reader<'_>) -> Result<()> {
        check(
            r,
            self.bank < 4 && self.flags & !0x17 == 0 && self.flags & 7 <= 5,
            "invalid CD register",
        )?;
        check(
            r,
            self.inhibit <= 2000
                && (self.inhibit != 0 || (self.pending.is_none() && self.flags & 7 == 0)),
            "invalid CD IRQ timing",
        )?;
        if !self.disc_ready() {
            // Only Reset, ReadT and ReadTOC can reach phase two without
            // media. In particular a forged GetID must not inspect the disc.
            let command = &self.command;
            check(
                r,
                self.startup_in <= CLOCK
                    && matches!(self.motion, Motion::Stopped | Motion::Paused)
                    && self.sector_in == 0
                    && self.sectors_read == 0
                    && self.pipe.is_empty()
                    && self.header.is_none()
                    && self.pending.is_none()
                    && (command.phase != Phase::Second
                        || command.delay == 0
                        || matches!(command.op, 10 | 0x12 | 0x1e)),
                "invalid CD state without ready media",
            )?;
        }
        // Allow lead-in, pause rewind, and scan overshoot beyond the maximum
        // 100-minute disc plus the controller's 300-sector lead-out grace.
        let head = -154..=450_311;
        check(
            r,
            (-150..=449_849).contains(&self.location)
                && head.contains(&self.lba)
                && head.contains(&self.target),
            "invalid CD address",
        )?;
        check(
            r,
            self.retries <= 128 && self.sector_in <= 4 * CLOCK && !self.after_seek.seeking(),
            "invalid CD seek parameters",
        )?;
        check(
            r,
            self.sector_in != 0 || self.motion.holding() || self.motion == Motion::Stopped,
            "missing CD sector deadline",
        )?;
        if self.motion.seeking() {
            let valid = match self.motion {
                Motion::Physical => self.after_seek.holding() || self.after_seek == Motion::Playing,
                Motion::Logical | Motion::Verify => {
                    self.after_seek.holding() || self.after_seek == Motion::Reading
                }
                _ => false,
            };
            check(
                r,
                valid && !self.failed && (self.motion != Motion::Verify || self.logical),
                "inconsistent CD seek",
            )?;
        }
        check(
            r,
            matches!(self.scan, -12 | 0 | 12)
                && matches!(self.last_frame, 0..=7 | 0xff)
                && self.report_delay <= 24_000_000,
            "invalid CD playback state",
        )?;
        let [track, index, m, s, f, am, asec, af] = self.position;
        check(
            r,
            self.position == [0; 8]
                || (index <= 1
                    && (1..=0x99).contains(&track)
                    && m <= 0x99
                    && am <= 0xa0
                    && s <= 0x59
                    && asec <= 0x59
                    && f <= 0x74
                    && af <= 0x74
                    && self.position.iter().all(|v| v & 15 <= 9)),
            "invalid CD sub-Q position",
        )?;
        // Explicit Play uses a binary number; autopause latches BCD sub-Q.
        check(
            r,
            self.play_track
                .is_none_or(|n| n <= 99 || (n <= 0x99 && n & 15 <= 9)),
            "invalid CD play track",
        )
    }
}
