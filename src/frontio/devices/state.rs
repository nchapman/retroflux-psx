// SPDX-License-Identifier: GPL-2.0-or-later
use super::super::{Controller, Socket2};
use super::*;
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

impl State for Port {
    const SIZE: usize = 3 + Phase::SIZE + u32::SIZE + 1 + u16::SIZE + 1 + SECTOR + 6;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.bits)?;
        w.write(&self.input)?;
        w.write(&self.output)?;
        w.write(&self.phase)?;
        w.write(&self.ack)?;
        w.write(&self.writing)?;
        w.write(&(self.sector as u16))?;
        w.write(&self.checksum)?;
        w.bytes(&self.staged)?;
        w.write(&self.response)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let offset = r.position();
        let mut port = Self {
            bits: r.read()?,
            input: r.read()?,
            output: r.read()?,
            phase: r.read()?,
            ack: r.read()?,
            writing: r.read()?,
            sector: r.read::<u16>()?.into(),
            checksum: r.read()?,
            staged: [0; SECTOR],
            response: [0; 6],
        };
        r.bytes_into(&mut port.staged)?;
        port.response = r.read()?;
        if port.bits >= 8 || port.input >> port.bits != 0 || !port.valid_phase() {
            return Err(Error::new(offset, Kind::Invariant("invalid serial port")));
        }
        Ok(port)
    }
}

impl Port {
    pub(in crate::frontio) fn valid_controller(
        &self,
        c: &Controller,
        socket2: Socket2,
        pad: &DualShock,
    ) -> bool {
        // ACK length identifies the selected device throughout its transaction.
        if c.slot() == 1 && ((self.ack == 64 && !socket2.pad) || (self.ack == 256 && !socket2.card))
        {
            return false;
        }
        pad.valid_phase(self.phase, self.output, &self.response)
            && (c.selected() || (self.bits == 0 && matches!(self.phase, Phase::Select)))
            && c.ack_delay <= self.ack
            && (c.ack_delay == 0 || (self.bits == 0 && c.ack_left == 0))
            && (c.ack_left == 0 || self.ack != 0)
    }

    fn valid_phase(&self) -> bool {
        use Phase::*;
        let in_range = self.sector < CARD_SIZE / SECTOR;
        match self.phase {
            Select => self.ack == 0 && !self.writing && self.output == 0xff,
            PadCommand | PadLow(_) | PadHigh(_) | Enter(_) | Shock(_, _) => {
                self.ack == 64 && !self.writing
            }
            CardCommand => self.ack == 256 && !self.writing,
            CardId | CardReady | AddressHigh => self.ack == 256,
            AddressLow => self.ack == 256 && self.sector & 0xff == 0,
            // Invalid guest addresses are legal until ReadAck converts them
            // to the sentinel that terminates the read at ReadLow.
            ReadAck => self.ack == 256 && !self.writing,
            ReadHigh | ReadLow => {
                self.ack == 256 && !self.writing && (in_range || self.sector == 0xffff)
            }
            ReadData(_) | ReadChecksum | ReadEnd => self.ack == 256 && !self.writing && in_range,
            WriteData(_) | WriteChecksum | WriteAck | WriteEnd => self.ack == 256 && self.writing,
            Done => matches!(self.ack, 0 | 64 | 256) && (!self.writing || self.ack == 256),
        }
    }
}

impl State for Phase {
    // Tag plus two bytes for latched pad data or a sector cursor.
    const SIZE: usize = 3;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        use Phase::*;
        w.bytes(&match *self {
            Select => [0, 0, 0],
            PadCommand => [1, 0, 0],
            PadLow([lo, hi]) => [2, lo, hi],
            PadHigh(hi) => [3, hi, 0],
            CardCommand => [4, 0, 0],
            CardId => [5, 0, 0],
            CardReady => [6, 0, 0],
            AddressHigh => [7, 0, 0],
            AddressLow => [8, 0, 0],
            ReadAck => [9, 0, 0],
            ReadHigh => [10, 0, 0],
            ReadLow => [11, 0, 0],
            ReadData(i) => [12, i as u8, 0],
            ReadChecksum => [13, 0, 0],
            ReadEnd => [14, 0, 0],
            WriteData(i) => [15, i as u8, 0],
            WriteChecksum => [16, 0, 0],
            WriteAck => [17, 0, 0],
            WriteEnd => [18, 0, 0],
            Done => [19, 0, 0],
            Enter(i) => [20, i, 0],
            Shock(cmd, i) => [21, cmd, i],
        })
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        use Phase::*;
        let offset = r.position();
        Ok(match r.read::<[u8; 3]>()? {
            [0, 0, 0] => Select,
            [1, 0, 0] => PadCommand,
            [2, lo, hi] => PadLow([lo, hi]),
            [3, hi, 0] => PadHigh(hi),
            [4, 0, 0] => CardCommand,
            [5, 0, 0] => CardId,
            [6, 0, 0] => CardReady,
            [7, 0, 0] => AddressHigh,
            [8, 0, 0] => AddressLow,
            [9, 0, 0] => ReadAck,
            [10, 0, 0] => ReadHigh,
            [11, 0, 0] => ReadLow,
            [12, i, 0] if usize::from(i) < SECTOR => ReadData(i.into()),
            [13, 0, 0] => ReadChecksum,
            [14, 0, 0] => ReadEnd,
            [15, i, 0] if usize::from(i) < SECTOR => WriteData(i.into()),
            [16, 0, 0] => WriteChecksum,
            [17, 0, 0] => WriteAck,
            [18, 0, 0] => WriteEnd,
            [19, 0, 0] => Done,
            [20, i, 0] => Enter(i),
            [21, cmd, i] => Shock(cmd, i),
            _ => {
                return Err(Error::new(
                    offset,
                    Kind::Invariant("invalid serial phase or payload"),
                ));
            }
        })
    }
}
