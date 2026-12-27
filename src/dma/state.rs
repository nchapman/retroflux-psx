// SPDX-License-Identifier: GPL-2.0-or-later
use super::*;
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

impl State for Dma {
    const SIZE: usize = 3 * u32::SIZE + 1 + 7 * (2 * Transfer::SIZE + 2);

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.control)?;
        w.write(&self.irq_control)?;
        w.write(&self.irq_flags)?;
        w.write(&self.phase)?;
        for c in &self.channels {
            w.write(&c.transfer)?;
            w.write(&c.kick)?;
            w.write(&c.drain.is_some())?;
            w.write(&c.drain.unwrap_or_default())?;
        }
        Ok(())
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let offset = r.position();
        let mut dma = Self {
            control: r.read()?,
            irq_control: r.read()?,
            irq_flags: r.read()?,
            phase: r.read()?,
            ..Self::default()
        };
        if dma.irq_control & !IRQ_MASK != 0 || dma.irq_flags > 0x7f || dma.phase >= EVENT_CLOCKS {
            return Err(Error::new(
                offset,
                Kind::Invariant("invalid DMA registers or phase"),
            ));
        }
        for (index, channel) in dma.channels.iter_mut().enumerate() {
            let offset = r.position();
            let t: Transfer = r.read()?;
            let kick: bool = r.read()?;
            let draining: bool = r.read()?;
            let old: Transfer = r.read()?;
            if !t.valid(index)
                || (kick && (t.control & START == 0 || t.remaining != 0 || t.clocks != 0))
                || (draining
                    && (!old.valid(index)
                        || old.control & START != 0
                        || (t.control & START != 0 && !kick)))
                || (!draining && old != Transfer::default())
            {
                return Err(Error::new(offset, Kind::Invariant("invalid DMA channel")));
            }
            *channel = Channel {
                transfer: t,
                kick,
                drain: draining.then_some(old),
            };
            dma.scheduled |= channel.schedule_bit(index);
        }
        Ok(dma)
    }
}

impl Transfer {
    fn valid(&self, index: usize) -> bool {
        let control_ok = if index == OTC {
            self.control == 0 || self.control & !OTC_MASK == 2
        } else {
            self.control & !CHANNEL_MASK == 0
        };
        // The last packet may overrun the budget, and loose timing runs ahead.
        // Even so, no packet has more words than this, at 48 clocks each.
        let max_debt = i64::from(AHEAD) + 48 * 0x1_0000;
        control_ok
            && self.base <= ADDRESS
            && self.cursor <= ADDRESS
            && (-max_debt..=0).contains(&self.clocks)
    }
}

impl State for Transfer {
    const SIZE: usize = 4 * u32::SIZE + u16::SIZE + i64::SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.base)?;
        w.write(&self.block)?;
        w.write(&self.control)?;
        w.write(&self.cursor)?;
        w.write(&self.remaining)?;
        w.write(&self.clocks)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self {
            base: r.read()?,
            block: r.read()?,
            control: r.read()?,
            cursor: r.read()?,
            remaining: r.read()?,
            clocks: r.read()?,
        })
    }
}
