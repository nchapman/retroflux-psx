//! Beetle `sio.c` with no link cable. The sender shifts even with CTS low;
//! there is no receive traffic and the outgoing data bits have no observer.
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

const ENABLE: u16 = 1;
const ACK: u16 = 0x10;
const RESET: u16 = 0x40;
const TX_IRQ: u16 = 0x400;

#[derive(Default)]
pub(super) struct Link {
    mode: u16,
    control: u16,
    baud: u16,
    remaining: u32,
    held: bool,
    committed: bool,
    pub(super) irq: bool,
}

impl Link {
    pub(super) fn read(&self, address: u32) -> u32 {
        let value = match address & 14 {
            0 => 0xff,
            4 => {
                u16::from(!self.held)
                    | (u16::from(!self.held && self.remaining == 0) << 2)
                    | (u16::from(self.irq) << 9)
            }
            8 => self.mode,
            10 => self.control,
            14 => self.baud,
            _ => 0,
        };
        u32::from(value) >> (8 * (address & 1))
    }

    pub(super) fn write(&mut self, address: u32, value: u32) {
        // SIO_Write replaces the selected register with the shifted bus
        // value, including zeroes in any unaddressed byte lane.
        let word = (value << (8 * (address & 1))) as u16;
        match address & 14 {
            0 => self.held = true,
            8 => self.mode = word,
            10 if word & RESET != 0 => *self = Self::default(),
            10 => {
                self.control = word & !ACK;
                if word & ACK != 0 {
                    self.irq = false;
                }
            }
            14 => self.baud = word,
            _ => return,
        }
        // Disabling TX does not cancel a byte already promised to the shifter.
        self.committed |= self.held && self.control & ENABLE != 0;
        self.start();
    }

    fn start(&mut self) {
        if !self.committed || self.remaining != 0 {
            return;
        }
        self.held = false;
        self.committed = false;
        let factor = [1, 1, 16, 64][usize::from(self.mode & 3)];
        let data = 5 + u32::from((self.mode >> 2) & 3);
        let parity = u32::from(self.mode & 0x10 != 0);
        let stop = if self.mode & 0xc0 == 0xc0 { 2 } else { 1 };
        self.remaining = (1 + data + parity + stop) * (factor * u32::from(self.baud)).max(8);
    }

    pub(super) fn next_event(&self) -> u32 {
        if self.remaining == 0 {
            u32::MAX
        } else {
            self.remaining
        }
    }

    pub(super) fn advance(&mut self, clocks: u32) {
        if self.remaining != 0 {
            self.remaining -= clocks;
            if self.remaining == 0 {
                self.irq |= self.control & TX_IRQ != 0;
                self.start();
            }
        }
    }
}

impl State for Link {
    const SIZE: usize = 3 * u16::SIZE + u32::SIZE + 3 * bool::SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.mode)?;
        w.write(&self.control)?;
        w.write(&self.baud)?;
        w.write(&self.remaining)?;
        w.write(&self.held)?;
        w.write(&self.committed)?;
        w.write(&self.irq)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let port = Self {
            mode: r.read()?,
            control: r.read()?,
            baud: r.read()?,
            remaining: r.read()?,
            held: r.read()?,
            committed: r.read()?,
            irq: r.read()?,
        };
        if port.control & (ACK | RESET) != 0
            || port.remaining > 12 * 64 * u32::from(u16::MAX)
            || (port.committed && (!port.held || port.remaining == 0))
            || (port.held && port.control & ENABLE != 0 && !port.committed)
        {
            return Err(Error::new(0, Kind::Invariant("invalid SIO1 transmitter")));
        }
        Ok(port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baud_and_framing_are_latched_when_the_byte_starts() {
        let mut link = Link::default();
        link.write(8, 0xde); // 8 data, parity, 2 stop bits, 16x
        link.write(14, 3);
        link.write(10, ENABLE.into());
        link.write(0, 0);
        link.write(15, 1);
        assert_eq!(link.read(14), 0x100);
        assert_eq!(link.next_event(), 12 * 16 * 3);
        link.write(10, RESET.into());
        assert_eq!(link.next_event(), u32::MAX);
        assert_eq!(link.read(14), 0);
        assert_eq!(link.read(4), 5);
    }
}
