// SPDX-License-Identifier: GPL-2.0-or-later
use super::*;
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

impl State for SerialState {
    const SIZE: usize =
        6 * u16::SIZE + 2 * Shift::SIZE + 3 * u32::SIZE + 8 + Port::SIZE + 2 * DualShock::SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        let c = &self.controller;
        w.write(&c.mode)?;
        w.write(&c.control)?;
        w.write(&c.baud)?;
        w.write(&c.tx)?;
        w.write(&c.rx)?;
        w.write(&c.available)?;
        w.write(&c.divider)?;
        w.write(&c.ack_delay)?;
        w.write(&c.ack_left)?;
        w.write(&c.irq)?;
        w.write(&self.buttons)?;
        w.write(&self.written)?;
        w.write(&self.port)?;
        w.write(&self.pads)?;
        w.write(&self.toggle.digital_start)?;
        w.write(&self.toggle.combo)?;
        w.write(&self.toggle.seconds)?;
        w.write(&self.socket2.pad)?;
        w.write(&self.socket2.card)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let offset = r.position();
        let controller = Controller {
            mode: r.read()?,
            control: r.read()?,
            baud: r.read()?,
            tx: r.read()?,
            rx: r.read()?,
            available: r.read()?,
            divider: r.read()?,
            ack_delay: r.read()?,
            ack_left: r.read()?,
            irq: r.read()?,
        };
        let buttons: [u16; 2] = r.read()?;
        let written: [bool; 2] = r.read()?;
        let port: Port = r.read()?;
        let pads: [DualShock; 2] = r.read()?;
        let toggle = Toggle {
            digital_start: r.read()?,
            combo: r.read()?,
            seconds: r.read()?,
        };
        let socket2 = Socket2 {
            pad: r.read()?,
            card: r.read()?,
        };
        if !controller.valid()
            || toggle.seconds > 5
            || (toggle.combo == 0 && toggle != Toggle::default())
            || (toggle.combo != 0 && !TOGGLE_MASKS.contains(&toggle.combo))
            || !port.valid_controller(&controller, socket2, &pads[controller.slot()])
            || pads.iter().enumerate().any(|(slot, pad)| {
                !pad.valid_hold(
                    toggle,
                    buttons[slot],
                    controller.selected() && controller.slot() == slot,
                )
            })
            || (!socket2.pad && pads[1].enabled())
            || (!socket2.pad && buttons[1] != 0)
            || (!socket2.card && written[1])
        {
            return Err(Error::new(
                offset,
                Kind::Invariant("invalid serial controller"),
            ));
        }
        Ok(Self {
            controller,
            socket2,
            pads,
            toggle,
            buttons,
            written,
            port,
        })
    }
}

impl Controller {
    fn valid(&self) -> bool {
        let active = self.rx.remaining != 0 || self.tx.remaining != 0;
        self.mode & !MODE_MASK == 0
            && self.control & !CONTROL_MASK == 0
            && (u16::from(self.rx.byte) << self.rx.remaining) <= 0xff
            && !(self.rx.pending && self.control & 4 != 0)
            && !(self.tx.pending && self.control & 1 != 0)
            && !(self.available && (self.rx.pending || self.rx.remaining != 0))
            && active == (self.divider != 0)
            && (!active || self.control & 5 != 0)
            // A baud write does not rephase an already scheduled bit.
            && self.divider <= u32::from(u16::MAX) << 6
            && self.ack_left <= 32
    }
}

impl State for Shift {
    const SIZE: usize = 3;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.byte)?;
        w.write(&self.pending)?;
        w.write(&self.remaining)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let shift = Self {
            byte: r.read()?,
            pending: r.read()?,
            remaining: r.read()?,
        };
        if shift.remaining > 8 || (shift.pending && shift.remaining != 0) {
            return Err(Error::new(
                r.position() - 1,
                Kind::Invariant("invalid serial shift count"),
            ));
        }
        Ok(shift)
    }
}
