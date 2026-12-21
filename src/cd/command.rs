// SPDX-License-Identifier: GPL-2.0-or-later
//! HC05 command reception, response phases and mechanical timing.
use super::sector::{bcd, from_bcd, lba, msf};
use super::state::check;
use super::{ACK, CLOCK, COMPLETE, Disc, Drive, ERROR, Motion, Response};
use retroflux_state::{Reader, Result, State, Writer};

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Phase {
    #[default]
    Start,
    Receive(u8),
    Execute,
    Second,
}

#[derive(Clone, Default)]
pub(super) struct Command {
    pub(super) op: u8,
    pub(super) delay: u32,
    pub(super) phase: Phase,
    pub(super) fifo: [u8; 16],
    pub(super) read: u8,
    pub(super) write: u8,
    pub(super) count: usize,
    args: [u8; 32],
}

// The CD sequencer is the sole consumer of the pinned system PRNG. Keep
// rejection draws (not modulo reduction) to preserve subsequent deadlines.
#[derive(Clone, Copy)]
pub(super) struct Jitter {
    x: u32,
    y: u32,
    z: u32,
    carry: u32,
    lcg: u64,
}
impl Default for Jitter {
    fn default() -> Self {
        Self {
            x: 123456789,
            y: 987654321,
            z: 43219876,
            carry: 6543217,
            lcg: 0xdeadbeefcafebabe,
        }
    }
}
impl Jitter {
    pub(super) fn draw(&mut self, max: u32) -> u32 {
        let mask = (max + 1).next_power_of_two() - 1;
        loop {
            let product = 4_294_584_393 * u64::from(self.z) + u64::from(self.carry);
            self.z = product as u32;
            self.carry = (product >> 32) as u32;
            self.x = self.x.wrapping_mul(314_527_869).wrapping_add(1_234_567);
            self.y ^= self.y << 5;
            self.y ^= self.y >> 7;
            self.y ^= self.y << 22;
            self.lcg = self.lcg.wrapping_mul(19_073_486_328_125).wrapping_add(1);
            let sum = self.x.wrapping_add(self.y).wrapping_add(self.z);
            let value = (sum ^ (self.lcg >> 16) as u32) & mask;
            if value <= max {
                return value;
            }
        }
    }
}

impl Drive {
    pub(super) fn command_tick(&mut self, disc: &impl Disc) -> u32 {
        let cmd = &mut self.command;
        match cmd.phase {
            Phase::Start | Phase::Receive(_) => {
                if let Phase::Receive(arg) = cmd.phase
                    && cmd.count < cmd.args.len()
                {
                    cmd.args[cmd.count] = arg;
                    cmd.count += 1;
                }
                if cmd.read == cmd.write {
                    cmd.phase = Phase::Execute;
                    8500
                } else {
                    cmd.phase = Phase::Receive(cmd.fifo[(cmd.read & 15) as usize]);
                    cmd.read = (cmd.read + 1) & 31;
                    1815
                }
            }
            Phase::Execute => {
                #[cfg(feature = "profile")]
                crate::profile::add(crate::profile::Counter::CdCommands, 1);
                self.result = Response::default();
                cmd.phase = Phase::Second;
                let op = cmd.op;
                let count = std::mem::take(&mut cmd.count);
                let valid = match op {
                    2 => count == 3,
                    3 => count <= 1,
                    0x0d | 0x1d => count == 2,
                    0x0e | 0x12 | 0x14 | 0x19 => count == 1,
                    0x1f => (1..=6).contains(&count),
                    1..=0x16 | 0x1a..=0x1e => count == 0,
                    _ => return self.error(0x40),
                };
                if !valid {
                    return self.error(0x20);
                }
                let args = cmd.args;
                self.execute(op, &args[..count], disc)
            }
            Phase::Second => {
                self.result = Response::default();
                self.second(disc)
            }
        }
    }

    fn error(&mut self, code: u8) -> u32 {
        let status = self.status() | 1;
        self.respond(ERROR, &[status, code]);
        0
    }

    fn execute(&mut self, op: u8, args: &[u8], disc: &impl Disc) -> u32 {
        // Validate and handle commands that don't return the ordinary
        // pre-motion ACK before consuming the disc-change latch.
        match op {
            2 => {
                if args
                    .iter()
                    .zip([0x99, 0x59, 0x74])
                    .any(|(&v, max)| v & 15 > 9 || v > max)
                {
                    return self.error(0x10);
                }
                self.location = lba(args);
                self.dirty = true;
            }
            3..=9 | 0x10 | 0x11 | 0x13..=0x16 | 0x1a | 0x1b if !self.disc_ready() => {
                return self.error(0x80);
            }
            6 | 0x1b if disc.disc_id().is_none() => return self.error(0x40),
            7 if self.motion != Motion::Stopped => return self.error(0x20),
            0x10 => {
                let Some(header) = self.header else {
                    return self.error(0x80);
                };
                self.respond(ACK, &header);
                return 0;
            }
            0x11 => {
                let position = self.position;
                self.respond(ACK, &position);
                return 0;
            }
            0x14 if args[0] & 15 > 9
                || args[0] > 0x99
                || from_bcd(args[0]) > disc.track_count() =>
            {
                return self.error(0x10);
            }
            0x19 => return self.test_command(args[0]),
            0x1c => return 0,
            0x1f => return self.error(0x40),
            _ => {}
        }
        let status = self.status();
        self.respond(ACK, &[status]);
        match op {
            3 => self.play(disc, args.first().copied().unwrap_or(0)),
            4 => self.scan = 12,
            5 => self.scan = -12,
            6 | 0x1b => self.read_stream(disc),
            7 => {
                self.audio.clear();
                self.pending = None;
                self.clear_pipe();
                self.target = self.lba;
                self.logical = false;
                self.motion = Motion::Standby;
                return CLOCK / 10;
            }
            8 => {
                if self.motion == Motion::Stopped {
                    return 5000;
                }
                self.audio.clear();
                self.pending = None;
                self.clear_pipe();
                self.motion = Motion::Stopped;
                self.header = None;
                return 33_868;
            }
            9 => return self.pause(),
            10 => return self.reset_seek(disc),
            11 | 12 => self.audio.muted = op == 11,
            13 => self.filter.copy_from_slice(args),
            14 => self.mode = args[0],
            15 => self.respond(ACK, &[status, self.mode, 0, self.filter[0], self.filter[1]]),
            0x12 | 0x1a => return 33_868,
            0x13 => self.respond(ACK, &[status, 1, bcd(disc.track_count())]),
            0x14 => {
                let n = from_bcd(args[0]);
                let start = if n == 0 {
                    disc.lead_out_lba()
                } else {
                    disc.track(n).start_lba
                };
                let [m, s, _] = msf(start + 150);
                self.respond(ACK, &[status, m, s]);
            }
            0x15 | 0x16 => {
                if op == 0x15 {
                    self.clear_pipe();
                } else {
                    self.header = None;
                }
                self.seek(disc, self.location, op == 0x15, Motion::Standby);
                return self.sector_in;
            }
            0x1e => {
                self.header = None;
                if !self.disc_ready() {
                    // ReadTOC checks presence *after* writing its ACK. In the
                    // release build INT5 replaces INT3 but appends its bytes.
                    let error = self.status() | 1;
                    self.respond(ERROR, &[status, error, 0x80]);
                    return 26_000;
                }
                let delay = 30_000_000 + self.seek_time(0);
                self.target = 0;
                self.logical = false;
                self.motion = Motion::Paused;
                self.pending = None;
                return delay;
            }
            _ => {}
        }
        0
    }

    fn test_command(&mut self, arg: u8) -> u32 {
        match arg {
            0..=4 | 0x10..=0x1a => {
                let status = self.status();
                self.respond(ACK, &[status]);
            }
            5 => self.respond(ACK, &[0, 0]),
            0x20 => self.respond(ACK, &[0x97, 1, 0x10, 0xc2]),
            0x21 => self.respond(ACK, &[1]),
            0x22 => self.respond(ACK, b"for U/C"),
            0x23 | 0x24 => self.respond(ACK, b"CXD2545Q"),
            0x25 => self.respond(ACK, b"CXD1815Q"),
            0x51 => self.result = Response::new(&[1, 0, 0]),
            0x75 => self.result = Response::new(&[0, 0xc0, 0, 0]),
            _ => return self.error(0x10),
        }
        0
    }

    fn second(&mut self, disc: &impl Disc) -> u32 {
        let op = self.command.op;
        if matches!(op, 10 | 0x15 | 0x16) && self.motion.seeking() {
            return self.sector_in.max(256);
        }
        let status = self.status();
        match op {
            7 | 8 => {
                self.sector_in = 0;
                self.respond(COMPLETE, &[status]);
            }
            10 | 0x15 | 0x16 if self.failed => self.respond(ERROR, &[status | 4, 4]),
            0x1a => match disc.disc_id() {
                Some([a, b, c, d]) => self.respond(COMPLETE, &[status, 0, 0x20, 0, a, b, c, d]),
                None => self.respond(ERROR, &[status | 8, 0x90, 0, 0, 0xff, 0, 0, 0]),
            },
            _ => self.respond(COMPLETE, &[status]),
        }
        0
    }

    fn seek_time(&mut self, target: i32) -> u32 {
        let stopped = self.motion == Motion::Stopped;
        let distance = target.abs_diff(if stopped { 0 } else { self.lba });
        let travel = u64::from(distance) * u64::from(CLOCK) / (72 * 60 * 75);
        let settle = match distance {
            2250.. => CLOCK * 3 / 10,
            _ if self.motion == Motion::Paused => 2_475_904 >> (self.mode >> 7),
            3..=11 => 4 * self.interval(),
            _ => 0,
        };
        u32::from(stopped) * CLOCK + (travel as u32).max(20_000) + settle + self.jitter.draw(25_000)
    }

    fn seek(&mut self, disc: &impl Disc, target: i32, logical: bool, after: Motion) {
        self.sector_in = self.seek_time(target);
        self.pending = None;
        self.target = target;
        self.lba = target;
        self.retries = 128;
        // The pre-seek sub-Q probe can see up to 31 frames ahead.
        if target >= -31 {
            self.latch_position(disc, target.max(0));
        }
        self.failed = false;
        self.motion = if logical {
            Motion::Logical
        } else {
            Motion::Physical
        };
        self.after_seek = after;
    }

    fn reset_seek(&mut self, disc: &impl Disc) -> u32 {
        self.audio.muted = false;
        self.mode = 0x20;
        self.location = 0;
        if !self.disc_ready() {
            self.failed = false;
            return 70_000;
        }
        if self.motion.seeking() && self.after_seek == Motion::Paused && self.target == 0 {
            return 256;
        }
        self.audio.clear();
        self.data.size = 0;
        self.clear_pipe();
        self.seek(disc, 0, self.logical, Motion::Paused);
        self.sector_in = self.sector_in.max(self.jitter.draw(3_250_000));
        4_100_000
    }

    fn pause(&mut self) -> u32 {
        if matches!(self.motion, Motion::Paused | Motion::Stopped) {
            return 5000;
        }
        self.lba -= self.sectors_read.min(4) as i32;
        self.clear_pipe();
        self.pending = None;
        self.target = self.lba;
        self.motion = Motion::Paused;
        self.sector_in = self.interval();
        let radius = i64::from(self.lba) * 42596 / 4500;
        (((1_124_584 + radius) as u32 * 2) >> (self.mode >> 7)) + self.jitter.draw(100_000)
    }

    fn play(&mut self, disc: &impl Disc, track: u8) {
        self.pending = None;
        self.scan = 0;
        if track != 0 || self.dirty || self.motion != Motion::Playing {
            self.audio.clear();
            self.clear_pipe();
            self.header = None;
            self.last_frame = 0xff;
            self.play_track = (track != 0).then(|| from_bcd(track).clamp(1, disc.track_count()));
            let target = match self.play_track {
                Some(n) => disc.track(n).start_lba as i32,
                None if self.dirty => self.location,
                None => self.lba,
            };
            self.seek(disc, target, false, Motion::Playing);
        }
        self.dirty = false;
    }

    fn read_stream(&mut self, disc: &impl Disc) {
        let continuing = matches!(self.motion, Motion::Logical | Motion::Verify)
            && self.target == self.location
            && self.after_seek == Motion::Reading;
        if !continuing && (self.dirty || self.motion != Motion::Reading) {
            self.audio.clear();
            self.clear_pipe();
            self.data.size = 0;
            self.header = None;
            let target = if self.dirty {
                self.location
            } else if self.motion.holding() {
                self.target
            } else {
                self.lba
            };
            self.seek(disc, target, true, Motion::Reading);
            self.sector_in += self.interval();
        }
        self.dirty = false;
    }
}

impl State for Jitter {
    const SIZE: usize = 4 * u32::SIZE + u64::SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&[self.x, self.y, self.z, self.carry])?;
        w.write(&self.lcg)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let [x, y, z, carry] = r.read()?;
        check(
            r,
            y != 0 && carry < 4_294_584_393,
            "invalid CD jitter state",
        )?;
        Ok(Self {
            x,
            y,
            z,
            carry,
            lcg: r.read()?,
        })
    }
}

impl State for Command {
    const SIZE: usize = 1 + u32::SIZE + 2 + 16 + 3 + 32;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.op)?;
        w.write(&self.delay)?;
        w.bytes(&match self.phase {
            Phase::Start => [0, 0],
            Phase::Receive(arg) => [1, arg],
            Phase::Execute => [2, 0],
            Phase::Second => [3, 0],
        })?;
        w.bytes(&self.fifo)?;
        w.bytes(&[self.read, self.write, self.count as u8])?;
        w.bytes(&self.args)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let op = r.read()?;
        let delay = r.read()?;
        let phase = match r.read::<[u8; 2]>()? {
            [0, 0] => Phase::Start,
            [1, arg] => Phase::Receive(arg),
            [2, 0] => Phase::Execute,
            [3, 0] => Phase::Second,
            _ => {
                return Err(retroflux_state::Error::new(
                    r.position() - 2,
                    retroflux_state::Kind::Invariant("invalid CD command phase"),
                ));
            }
        };
        let fifo = r.read()?;
        let [read, write, count] = r.read::<[u8; 3]>()?;
        check(
            r,
            read < 32 && write < 32 && count <= 32,
            "invalid CD argument cursor",
        )?;
        let valid = match phase {
            Phase::Start => count == 0 && delay <= 15_315,
            Phase::Receive(_) => (1..=2000).contains(&delay),
            Phase::Execute => (1..=8500).contains(&delay),
            Phase::Second => {
                count == 0
                    && (delay == 0
                        || (matches!(op, 7..=10 | 0x12 | 0x15 | 0x16 | 0x1a | 0x1e)
                            && delay <= 4 * CLOCK))
            }
        };
        check(r, valid, "invalid CD command timing")?;
        Ok(Self {
            op,
            delay,
            phase,
            fifo,
            read,
            write,
            count: usize::from(count),
            args: r.read()?,
        })
    }
}
