// SPDX-License-Identifier: GPL-2.0-or-later
//! DualShock protocol from Mednafen / Beetle PSX `mednafen/psx/frontio.c`
//! (merged dualshock.cpp, lines 1892–2971, 0e58788ab10521f18a96c5b0a956589044a7c6c1).

use super::Phase;
use crate::frontio::Toggle;
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hold {
    WaitForRelease,
    Ready,
    Remaining(u32),
}

#[derive(Clone, PartialEq, Eq)]
pub(in crate::frontio) struct DualShock {
    enabled: bool,
    axes: [u8; 4],
    hold: Hold,
    analog: bool,
    locked: bool,
    config: bool,
    // The first configuration entry permanently ends Dual Analog compatibility.
    negotiated: bool,
    mapping: [u8; 6],
    motors: [u8; 2],
}

impl Default for DualShock {
    fn default() -> Self {
        Self::new(false, false)
    }
}

impl DualShock {
    pub(in crate::frontio) fn new(enabled: bool, digital_start: bool) -> Self {
        Self {
            enabled,
            axes: [128; 4],
            hold: Hold::WaitForRelease,
            analog: enabled && !digital_start,
            locked: false,
            config: false,
            negotiated: false,
            mapping: [0xff; 6],
            motors: [0; 2],
        }
    }

    pub(in crate::frontio) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(in crate::frontio) fn set_sticks(&mut self, axes: [u8; 4]) {
        if self.enabled {
            self.axes = axes;
        }
    }

    pub(in crate::frontio) fn advance_hold(&mut self, clocks: u32) {
        if let Hold::Remaining(left) = &mut self.hold {
            *left = left.saturating_sub(clocks);
        }
    }

    // Evaluate only on input sampling with DTR low, or on its falling edge.
    // Even zero delay needs a second check; a locked attempt is consumed.
    pub(in crate::frontio) fn check_toggle(&mut self, buttons: u16, toggle: Toggle) {
        if !self.enabled || toggle.combo == 0 {
            return;
        }
        if buttons != toggle.combo {
            self.hold = Hold::Ready;
        } else {
            match self.hold {
                Hold::Ready => self.hold = Hold::Remaining(toggle.clocks()),
                Hold::Remaining(0) => {
                    self.hold = Hold::WaitForRelease;
                    if !self.locked {
                        self.analog = !self.analog;
                    }
                }
                _ => {}
            }
        }
    }

    pub(in crate::frontio) fn valid_hold(
        &self,
        toggle: Toggle,
        buttons: u16,
        selected: bool,
    ) -> bool {
        if !self.enabled || toggle.combo == 0 {
            return self.hold == Hold::WaitForRelease;
        }
        match self.hold {
            Hold::WaitForRelease => true,
            Hold::Ready => selected || buttons != toggle.combo,
            Hold::Remaining(left) => {
                left <= toggle.clocks() && (selected || buttons == toggle.combo)
            }
        }
    }

    pub(super) fn id(&self) -> u8 {
        if self.config {
            0xf3
        } else if self.analog {
            0x73
        } else {
            0x41
        }
    }

    fn poll(&self, buttons: u16) -> [u8; 6] {
        let [lo, hi] = (!buttons).to_le_bytes();
        let [rx, ry, lx, ly] = self.axes;
        [lo, hi, rx, ry, lx, ly]
    }

    fn length(&self, phase: Phase) -> u8 {
        match phase {
            Phase::Enter(_) if !self.analog => 2,
            Phase::Shock(0x42, _) if !self.analog && !self.config => {
                if self.mapping[2] <= 1 {
                    4
                } else {
                    2
                }
            }
            _ => 6,
        }
    }

    pub(super) fn valid_phase(&self, phase: Phase, output: u8, data: &[u8; 6]) -> bool {
        let valid_cursor = |i: u8| {
            self.enabled
                && i <= self.length(phase)
                && output
                    == if i == 0 {
                        0x5a
                    } else {
                        data[usize::from(i - 1)]
                    }
        };
        match phase {
            Phase::PadCommand => output == self.id(),
            Phase::PadLow(_) | Phase::PadHigh(_) => !self.enabled,
            Phase::Enter(i) => valid_cursor(i) && (i >= 2 || !self.config),
            Phase::Shock(cmd, i) => {
                valid_cursor(i)
                    && (cmd == 0x42
                        || ((0x40..=0x4f).contains(&cmd)
                            && (self.config || (cmd == 0x43 && self.negotiated && i >= 2))))
            }
            _ => true,
        }
    }

    // Cursor zero receives the byte opposite 0x5a. Cursor 1..=6 receives
    // payload, including a possible final mapping write with no further ACK.
    pub(super) fn exchange(
        &mut self,
        phase: Phase,
        input: u8,
        buttons: u16,
        data: &mut [u8; 6],
    ) -> (Phase, Option<u8>) {
        use Phase::*;
        let (next, i) = match phase {
            PadCommand if !self.config && input == 0x43 => {
                *data = self.poll(buttons);
                return (Enter(0), Some(0x5a));
            }
            PadCommand if input == 0x42 || (self.config && (0x40..=0x4f).contains(&input)) => {
                return (Shock(input, 0), Some(0x5a));
            }
            Enter(i) => {
                if i == 1 && input == 1 {
                    self.config = true;
                    if !self.negotiated {
                        self.motors = [0; 2];
                        self.negotiated = true;
                    }
                }
                (Enter(i + 1), i)
            }
            Shock(cmd, i) => {
                match (cmd, i) {
                    (0x42, 0) => {
                        *data = self.poll(buttons);
                        if !self.analog && !self.config {
                            data[2..].fill(0);
                        }
                    }
                    (0x42, _) => self.motor_input(i, input),
                    (_, 0) if input != 0 => return (Done, None),
                    (0x4d, 0) => *data = self.mapping,
                    (0x4d, _) => self.mapping[usize::from(i - 1)] = input,
                    (0x45, 0) => *data = [1, 2, self.analog.into(), 2, 1, 0],
                    (_, 0) => *data = [0; 6],
                    (0x43, 1) if input == 0 => self.config = false,
                    (0x44, 1) if input <= 1 => self.analog = input == 1,
                    (0x44, 2) if matches!(input, 2 | 3) => self.locked = input == 3,
                    (0x46, 1) if input == 0 => *data = [0, 0, 1, 2, 0, 10],
                    (0x46, 1) if input == 1 => *data = [0, 0, 1, 1, 1, 20],
                    (0x47, 1) if input == 0 => *data = [0, 0, 2, 0, 1, 0],
                    (0x48, 1) if input <= 1 => {
                        *data = [0, 0, 0, 0, 1, self.motors[usize::from(input)]]
                    }
                    (0x4c, 1) if input <= 1 => data[3] = if input == 0 { 4 } else { 7 },
                    _ => {}
                }
                (Shock(cmd, i + 1), i)
            }
            _ => return (Done, None),
        };
        if i == self.length(phase) {
            (Done, None)
        } else {
            (next, Some(data[usize::from(i)]))
        }
    }

    // Weak is binary. Before configuration, the older Dual Analog protocol
    // enables it with a two-byte pattern instead of an actuator map.
    pub(in crate::frontio) fn motors(&self) -> [u8; 2] {
        let [weak, strong] = self.motors;
        if self.negotiated {
            [if weak == 1 { 255 } else { 0 }, strong]
        } else {
            [
                if weak & 0xc0 == 0x40 && strong & 1 != 0 {
                    255
                } else {
                    0
                },
                0,
            ]
        }
    }

    fn motor_input(&mut self, i: u8, input: u8) {
        if !self.negotiated {
            if i <= 2 {
                self.motors[usize::from(i - 1)] = input;
            }
            return;
        }
        let weak = !self.mapping[2..].contains(&0);
        match (i, self.mapping) {
            (1, [0, ..]) | (2, [_, 0, ..]) if weak => self.motors[0] = input,
            (2, [_, 1, ..]) | (3, [_, 0, 1, ..]) => self.motors[1] = input,
            _ => {}
        }
    }
}

impl State for DualShock {
    const SIZE: usize = 5 + 4 + i32::SIZE + 6 + 2;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.enabled)?;
        w.write(&self.axes)?;
        w.write(&match self.hold {
            Hold::WaitForRelease => -2,
            Hold::Ready => -1,
            Hold::Remaining(left) => left as i32,
        })?;
        w.write(&self.analog)?;
        w.write(&self.locked)?;
        w.write(&self.config)?;
        w.write(&self.negotiated)?;
        w.write(&self.mapping)?;
        w.write(&self.motors)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let offset = r.position();
        let pad = Self {
            enabled: r.read()?,
            axes: r.read()?,
            hold: match r.read::<i32>()? {
                -2 => Hold::WaitForRelease,
                -1 => Hold::Ready,
                left => Hold::Remaining(left as u32),
            },
            analog: r.read()?,
            locked: r.read()?,
            config: r.read()?,
            negotiated: r.read()?,
            mapping: r.read()?,
            motors: r.read()?,
        };
        if (!pad.enabled && pad != Self::default())
            || (!pad.negotiated && (pad.config || pad.locked || pad.mapping != [0xff; 6]))
        {
            return Err(Error::new(
                offset,
                Kind::Invariant("invalid DualShock state"),
            ));
        }
        Ok(pad)
    }
}
