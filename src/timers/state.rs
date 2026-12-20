// SPDX-License-Identifier: GPL-2.0-or-later
use super::*;
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

impl State for Timers {
    const SIZE: usize = 2 + 3 * (3 * u16::SIZE + 4);

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.vblank)?;
        w.write(&self.hretrace)?;
        for t in &self.channels {
            w.write(&(t.mode as u16))?;
            w.write(&(t.count as u16))?;
            w.write(&(t.target as u16))?;
            w.write(&(t.phase as u8))?;
            w.write(&match t.gate {
                Gate::Stopped => 0u8,
                Gate::WaitForVblank => 1,
                Gate::Running => 2,
            })?;
            w.write(&t.irq_done)?;
            w.write(&t.pending)?;
        }
        Ok(())
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let mut timers = Self {
            vblank: r.read()?,
            hretrace: r.read()?,
            ..Self::default()
        };
        for (index, t) in timers.channels.iter_mut().enumerate() {
            let offset = r.position();
            t.mode = r.read::<u16>()?.into();
            t.count = r.read::<u16>()?.into();
            t.target = r.read::<u16>()?.into();
            t.phase = r.read::<u8>()?.into();
            t.gate = match r.read::<u8>()? {
                0 => Gate::Stopped,
                1 => Gate::WaitForVblank,
                2 => Gate::Running,
                value => {
                    return Err(Error::new(
                        r.position() - 1,
                        Kind::Invalid {
                            field: "timer gate",
                            value,
                        },
                    ));
                }
            };
            t.irq_done = r.read()?;
            t.pending = r.read()?;
            if t.mode & !(0x3ff | MATCHED | OVERFLOWED) != 0
                || t.phase > if index == 2 { 7 } else { 0 }
                || !t.valid_gate(index, timers.vblank)
                || (t.irq_done && t.mode & (TARGET_IRQ | OVERFLOW_IRQ) == 0)
            {
                return Err(Error::new(offset, Kind::Invariant("invalid timer channel")));
            }
        }
        Ok(timers)
    }
}

impl Timer {
    fn valid_gate(&self, index: usize, vblank: bool) -> bool {
        // Before the first mode write even a free-running timer is stopped.
        if self.mode & 0x3ff == 0 && self.gate == Gate::Stopped {
            return true;
        }
        if index != 1 {
            return self.gate == Gate::Running;
        }
        if self.mode & 7 == 7 {
            return self.gate != Gate::Stopped || vblank;
        }
        self.gate == Timers::initial_gate(self.mode, vblank)
    }
}
