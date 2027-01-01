//! Stock PSX DMA, ported from Mednafen / Beetle PSX `mednafen/psx/dma.c`
//! (libretro/beetle-psx-libretro 0e58788ab10521f18a96c5b0a956589044a7c6c1,
//! GPL-2.0-or-later). No PGXP hooks. Of patch memory, only lists for the
//! GPU. With loose timing transfers run ahead.
//!
//! The machine advances the GPU and MDEC first, then calls [`Dma::advance`]
//! at each DMA event and immediately before DMA register writes. After each
//! write call `advance(0, bus)` to commit same-tick bus work before sampling
//! CPU lines or doing another transaction. Reads do not run the controller.

mod state;

use crate::bus::PATCH_BYTES;

#[cfg(test)]
mod tests;

const BASE: u32 = 0x1f80_1080;
const EVENT_CLOCKS: u32 = 128;
// Beetle allows a bounded burst to retire an in-flight block at a CHCR rewrite.
const DRAIN_CLOCKS: u32 = 128 * 16;
/// How far loose timing may run ahead of the clock, in the bus's time and in
/// the GPU's. A list must not get far ahead of a program that changes it.
const AHEAD: u32 = 4096;
const IRQ_MASK: u32 = 0x00ff_803f;
const OTC_MASK: u32 = 0x5100_0000;
const CHANNEL_MASK: u32 = 0x7177_0703;
const START: u32 = 1 << 24;
const TRIGGER: u32 = 1 << 28;
const FROM_RAM: u32 = 1;
const CHOP: u32 = 1 << 8;
const BLOCK: u32 = 1 << 9;
const LIST: u32 = 1 << 10;
const ADDRESS: u32 = 0xff_ffff;
const RAM_MASK: u32 = 0x1f_ffff;
const FORCE_IRQ: u32 = 1 << 15;
const MASTER_IRQ: u32 = 1 << 23;
const MDEC_IN: usize = 0;
const MDEC_OUT: usize = 1;
const GPU: usize = 2;
const CD: usize = 3;
const SPU: usize = 4;
const OTC: usize = 6;

/// Borrowed machine resources. RAM addresses are aligned byte offsets in
/// standard 2 MiB RAM. Device accesses must use their real DMA/FIFO paths.
pub trait DmaBus {
    /// Fetch a list header or outgoing word.
    fn ram_read(&mut self, address: u32) -> u32;
    /// Commit a word to main RAM.
    fn ram_write(&mut self, address: u32, value: u32);
    /// MDEC input request line.
    fn mdec_can_write(&self) -> bool;
    /// MDEC output request line.
    fn mdec_can_read(&self) -> bool;
    /// Supply compressed data to MDEC.
    fn mdec_write(&mut self, value: u32);
    /// Return decoded data and its wrapping destination offset **in words**.
    fn mdec_read(&mut self) -> (u32, u32);
    /// Move up to `count` decoded words to RAM from `address` upwards, just as
    /// one at a time. Returns how many that was.
    fn mdec_read_run(&mut self, _address: u32, _count: u32) -> u32 {
        0
    }
    /// Whether the GPU can accept another block or list node.
    fn gpu_can_write(&self) -> bool;
    /// Whether to move many words at once and account for the time after.
    fn loose(&self) -> bool {
        false
    }
    /// Clocks until the GPU would be done with what it has.
    fn gpu_busy_clocks(&self) -> u32 {
        0
    }
    /// Submit GP0 data with its original 24-bit source address.
    fn gpu_write(&mut self, address: u32, value: u32);
    /// Submit up to `count` consecutive words from RAM at once, with loose
    /// timing. Returns how many that was.
    fn gpu_write_run(&mut self, _address: u32, _count: u32) -> u32 {
        0
    }
    /// A word of the memory that a game's patches have, by 24-bit address.
    fn patch_read(&mut self, _address: u32) -> Option<u32> {
        None
    }
    /// Submit GP0 data from there. Drawing it takes none of the console's time.
    fn gpu_write_free(&mut self, _value: u32) {}
    /// Read GPU transfer data.
    fn gpu_read(&mut self) -> u32;
    /// Consume a word from the CD data FIFO.
    fn cd_read(&mut self) -> u32;
    /// Write to the SPU transfer port.
    fn spu_write(&mut self, value: u32);
    /// Read from the SPU transfer port.
    fn spu_read(&mut self) -> u32;
}

/// All controller continuation state, including outstanding word costs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Dma {
    channels: [Channel; 7],
    // Derived from channel state, never serialized. A completed transfer
    // stays scheduled until the last word's clock debt has been paid.
    scheduled: u8,
    control: u32,
    irq_control: u32,
    irq_flags: u8,
    phase: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Channel {
    transfer: Transfer,
    drain: Option<Transfer>,
    kick: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Transfer {
    base: u32,
    block: u32,
    control: u32,
    cursor: u32,
    remaining: u16,
    clocks: i64,
}

impl Dma {
    /// Read a physical MMIO register, shifted down to the requested lane.
    pub fn read(&mut self, address: u32) -> u32 {
        let offset = address.wrapping_sub(BASE);
        let value = match offset & !3 {
            0x70 => self.control,
            0x74 => {
                self.irq_control | (u32::from(self.irq_flags) << 24) | (u32::from(self.irq()) << 31)
            }
            0..=0x6c => {
                let t = &self.channels[(offset >> 4) as usize].transfer;
                match offset & 12 {
                    0 => t.base,
                    4 => t.block,
                    _ => t.control,
                }
            }
            _ => 0,
        };
        value >> (8 * (offset & 3))
    }

    /// Latch a physical MMIO write. Beetle shifts rather than merging lanes.
    /// Follow with `advance(0, bus)` for immediate CHCR effects.
    pub fn write(&mut self, address: u32, value: u32) {
        let offset = address.wrapping_sub(BASE);
        let value = value << (8 * (offset & 3));
        match offset & !3 {
            0x70 => self.control = value,
            0x74 => {
                self.irq_control = value & IRQ_MASK;
                self.irq_flags &= !(value >> 24) as u8;
            }
            0..=0x6c => {
                let index = (offset >> 4) as usize;
                let channel = &mut self.channels[index];
                match offset & 12 {
                    0 => channel.transfer.base = value & ADDRESS,
                    4 => channel.transfer.block = value,
                    _ => {
                        channel.set_control(index, value);
                        self.scheduled =
                            (self.scheduled & !(1 << index)) | channel.schedule_bit(index);
                    }
                }
            }
            _ => (),
        }
    }

    /// DMA interrupt line to feed the machine's interrupt controller.
    pub fn irq(&self) -> bool {
        self.irq_control & FORCE_IRQ != 0
            || (self.irq_control & MASTER_IRQ != 0 && self.irq_flags != 0)
    }

    /// Stock CPU clocks until the next periodic update. Writes do not rephase it.
    pub fn next_event_in(&self) -> u32 {
        EVENT_CLOCKS - self.phase
    }

    /// Run one update with elapsed stock CPU clocks. Stop at each event or
    /// register write; do not call once per instruction or batch across events.
    pub fn advance(&mut self, clocks: u32, bus: &mut impl DmaBus) {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::DmaUpdates, 1);
        self.phase = (self.phase + clocks % EVENT_CLOCKS) % EVENT_CLOCKS;
        // Beetle grants independent budgets in channel order, not DPCR priority order.
        let mut pending = self.scheduled;
        while pending != 0 {
            let index = pending.trailing_zeros() as usize;
            pending &= pending - 1;
            let channel = &mut self.channels[index];
            let enabled = self.control & (8 << (4 * index)) != 0;
            if let Some(mut old) = channel.drain.take() {
                if old.run(index, enabled, DRAIN_CLOCKS, bus) == Outcome::Fault {
                    self.irq_control |= FORCE_IRQ;
                }
                if !channel.kick {
                    old.remaining = 0;
                    old.control = channel.transfer.control;
                    channel.transfer = old;
                }
            }
            let t = &mut channel.transfer;
            let mut outcome = Outcome::Pending;
            if std::mem::take(&mut channel.kick) {
                outcome = t.run(index, enabled, EVENT_CLOCKS / 2, bus);
            }
            // Inactive channels cannot request the bus, but a finished
            // transfer can still owe cycles from its last word.
            if clocks != 0 && (t.busy() || t.clocks != 0) {
                let later = t.run(index, enabled, clocks, bus);
                if later != Outcome::Pending {
                    outcome = later;
                }
            }
            // The kick and drain have both been consumed.
            if !t.busy() && t.clocks == 0 {
                self.scheduled &= !(1 << index);
            }
            match outcome {
                Outcome::Fault => self.irq_control |= FORCE_IRQ,
                Outcome::Complete if self.irq_control & (1 << (16 + index)) != 0 => {
                    self.irq_flags |= 1 << index;
                }
                _ => (),
            }
        }
    }

    // Portion of an idle interval ending on the final service tick.
    pub(crate) fn idle_service(&self, elapsed: u32) -> u32 {
        elapsed - (self.phase + elapsed) % EVENT_CLOCKS
    }

    // As in Beetle 0e58788 dma.c, the request line gates only the next
    // packet. A channel with payload remaining must still get every grant.
    pub(crate) fn waiting_for_gpu(&self, bus: &impl DmaBus) -> bool {
        let gpu = &self.channels[GPU];
        self.scheduled == 1 << GPU
            && !gpu.kick
            && gpu.drain.is_none()
            && gpu.transfer.remaining == 0
            && gpu.transfer.control & FROM_RAM != 0
            && !bus.gpu_can_write()
    }

    /// With loose timing, clocks since the last service until a transfer can
    /// go on by itself. `elapsed` of them have passed.
    ///
    /// While the picture decoder is `decoding`, its own transfers always do.
    /// Then only the interrupt at the end of one counts.
    pub(crate) fn quiet_clocks(&self, elapsed: u32, decoding: bool, bus: &impl DmaBus) -> u32 {
        let mut quiet = u32::MAX;
        let mut pending = self.scheduled;
        while pending != 0 {
            let index = pending.trailing_zeros() as usize;
            pending &= pending - 1;
            let channel = &self.channels[index];
            let t = &channel.transfer;
            if channel.kick || channel.drain.is_some() {
                return 0;
            }
            if decoding && matches!(index, MDEC_IN | MDEC_OUT) {
                if t.busy() && self.interrupts_after(index) {
                    quiet = quiet.min(t.decoding_clocks());
                }
                continue;
            }
            let mut wait = 1 + t.clocks.unsigned_abs() as u32;
            // One that is not as far ahead as it may be has stopped for the GPU.
            if index == GPU
                && t.remaining == 0
                && t.control & FROM_RAM != 0
                && !t.list_done()
                && (t.control & LIST == 0 || t.clocks > -i64::from(AHEAD))
            {
                wait = wait.max(elapsed + bus.gpu_busy_clocks());
            }
            if t.busy() && t.remaining == 0 && !t.list_done() {
                let enabled = self.control & (8 << (4 * index)) != 0;
                // Only a register or another device can change this.
                if !enabled || !t.ready(index, bus) {
                    continue;
                }
            }
            quiet = quiet.min(wait);
        }
        if quiet == u32::MAX {
            return quiet;
        }
        // Services stay on their grid.
        let first = self.next_event_in();
        first + quiet.saturating_sub(first).next_multiple_of(EVENT_CLOCKS) - elapsed
    }

    fn interrupts_after(&self, index: usize) -> bool {
        self.irq_control & MASTER_IRQ != 0 && self.irq_control & (1 << (16 + index)) != 0
    }

    pub(crate) fn idle(&self) -> bool {
        self.scheduled == 0
            || self
                .channels
                .iter()
                .all(|c| !c.transfer.busy() && !c.kick && c.drain.is_none())
    }

    /// Whether GPU DMA is started or still inside a packet.
    pub fn gpu_busy(&self) -> bool {
        self.channels[GPU].transfer.busy()
    }

    /// Whether a pending transfer may modify main RAM.
    pub fn may_write_ram(&self) -> bool {
        self.channels
            .iter()
            .any(|c| c.transfer.busy() && c.transfer.control & FROM_RAM == 0)
    }

    /// CPU halt request after servicing the current tick.
    pub fn cpu_halted(&self, bus: &impl DmaBus) -> bool {
        if self.scheduled == 0 {
            return false;
        }
        // Loosely timed transfers have moved their words before the CPU waits.
        if bus.loose()
            && (0..)
                .zip(&self.channels)
                .any(|(index, c)| c.transfer.owes_halt(index))
        {
            return true;
        }
        let gpu = &self.channels[GPU].transfer;
        self.channels
            .iter()
            .any(|c| c.transfer.control & (START | 0x700) == START && c.transfer.remaining != 0)
            || (gpu.control & (START | 0x701) == START | BLOCK | FROM_RAM
                && (gpu.remaining != 0
                    || (self.control & 0x800 != 0
                        && bus.gpu_can_write()
                        // Commands that would fill the FIFO have left it.
                        && !(bus.loose() && bus.gpu_busy_clocks() >= AHEAD))))
    }

    /// Additional CPU read cycles while a GPU read block can run.
    pub fn cycle_steal(&self, bus: &impl DmaBus) -> u32 {
        let gpu = &self.channels[GPU].transfer;
        if gpu.control & (START | 0x701) == START | BLOCK
            && self.control & 0x800 != 0
            && !self.cpu_halted(bus)
            && gpu.ready(GPU, bus)
        {
            (gpu.block & 0xffff).saturating_sub(1)
        } else {
            0
        }
    }
}

impl Channel {
    fn schedule_bit(&self, index: usize) -> u8 {
        u8::from(
            self.transfer.busy() || self.transfer.clocks != 0 || self.kick || self.drain.is_some(),
        ) << index
    }

    fn set_control(&mut self, index: usize, value: u32) {
        let t = &mut self.transfer;
        if t.control & START != 0 {
            // On stop or restart, finish at most the current block under the
            // old mode. A restart keeps the newly programmed MADR and BCR.
            t.control &= !START;
            self.drain = Some(*t);
        }
        t.control = if index == OTC {
            (value & OTC_MASK) | 2
        } else {
            value & CHANNEL_MASK
        };
        self.kick = t.control & START != 0;
        if self.kick {
            t.remaining = 0;
            t.clocks = 0;
        }
    }
}

#[derive(PartialEq, Eq)]
enum Outcome {
    Pending,
    Complete,
    Fault,
}

impl Transfer {
    fn busy(&self) -> bool {
        self.control & START != 0 || self.remaining != 0
    }

    /// A list whose last node was sent, if its end is still to be signalled.
    fn list_done(&self) -> bool {
        self.control & (START | LIST) == START | LIST && self.remaining == 0 && self.base == ADDRESS
    }

    /// The least that the picture decoder takes for the rest of this. Only an
    /// input that is mostly padding could end sooner.
    fn decoding_clocks(&self) -> u32 {
        // What both of its buffers can hold is there already.
        const READY: u32 = 32 + BLOCK_WORDS;
        // Of the largest pixels.
        const BLOCK_WORDS: u32 = 48;
        const BLOCK_CLOCKS: u32 = 512;
        let (size, blocks) = (self.block & 0xffff, self.block >> 16);
        let later = if self.control & BLOCK != 0 {
            size * blocks
        } else {
            0
        };
        let words = later + u32::from(self.remaining);
        words.saturating_sub(READY) / BLOCK_WORDS * BLOCK_CLOCKS
    }

    /// Whether this kept the bus from the CPU for clocks that have yet to pass.
    fn owes_halt(&self, index: usize) -> bool {
        self.clocks < 0
            && (self.control & 0x700 == 0
                || (index == GPU && self.control & 0x701 == BLOCK | FROM_RAM))
    }

    /// Whether loose timing goes on with this transfer.
    fn runs_ahead(&self, index: usize, bus: &mut impl DmaBus) -> bool {
        match index {
            // The decoder sets the pace.
            MDEC_IN | MDEC_OUT => self.clocks > 0,
            _ if self.list_done() => self.clocks > 0,
            // Nothing waits for these, so a program that starts the next one as
            // this ends would get ahead. The last word keeps to its time.
            CD | SPU if self.control & 0x700 != 0 => {
                self.clocks > 0 || (self.remaining != 0 && !self.at_last_word())
            }
            _ => {
                self.clocks > -i64::from(AHEAD)
                    && (self.remaining != 0
                        || index != GPU
                        || bus.gpu_busy_clocks() < AHEAD
                        || self.at_empty_node(bus))
            }
        }
    }

    fn at_last_word(&self) -> bool {
        self.remaining == 1 && (self.control & BLOCK == 0 || self.block >> 16 == 0)
    }

    /// Whether a list goes on with a node that has nothing for the GPU, which
    /// need not wait for it. Some games clear the screen and then pass
    /// thousands of these.
    fn at_empty_node(&self, bus: &mut impl DmaBus) -> bool {
        self.control & LIST != 0
            && self.base & 0x80_0000 == 0
            && bus.ram_read(self.base & RAM_MASK & !3) >> 24 == 0
    }

    fn ready(&self, index: usize, bus: &impl DmaBus) -> bool {
        match index {
            MDEC_IN => bus.mdec_can_write(),
            MDEC_OUT => bus.mdec_can_read(),
            GPU => self.control & FROM_RAM == 0 || bus.gpu_can_write(),
            CD | SPU => true,
            OTC => self.control & TRIGGER != 0,
            _ => false,
        }
    }

    fn run(&mut self, index: usize, enabled: bool, clocks: u32, bus: &mut impl DmaBus) -> Outcome {
        self.clocks += i64::from(clocks);
        let mut outcome = Outcome::Pending;
        let loose = bus.loose();
        // Only a list that leads back to itself could take this many.
        let mut free_steps = PATCH_BYTES / 4;
        while self.busy()
            && if loose {
                self.runs_ahead(index, bus)
            } else {
                self.clocks > 0
            }
        {
            // Request lines gate a whole packet, not each payload word.
            let reload = self.remaining == 0;
            // The end is due once the time for the words has passed.
            if loose && enabled && self.list_done() {
                outcome = Outcome::Complete;
                break;
            }
            if reload && (!enabled || !self.ready(index, bus)) {
                break;
            }
            let header = reload && self.control & LIST != 0;
            if reload || self.control & CHOP != 0 {
                self.cursor = self.base;
                if !header {
                    self.remaining = self.block as u16;
                }
            }
            if header && self.cursor == ADDRESS {
                outcome = Outcome::Complete;
                break;
            }
            if reload && !header && self.control & BLOCK != 0 {
                self.block = self.block.wrapping_sub(1 << 16);
                if index == GPU {
                    self.clocks -= 7;
                }
            }
            if self.cursor & 0x80_0000 != 0 {
                free_steps = free_steps.saturating_sub(1);
                if free_steps == 0 || !self.patch_step(index, header, bus) {
                    outcome = Outcome::Fault;
                    break;
                }
            } else if header {
                let word = bus.ram_read(self.cursor & RAM_MASK & !3);
                self.take_header(word);
                self.clocks -= if self.remaining == 0 { 10 } else { 15 };
            } else if !(loose && index == GPU && self.send_run(bus))
                && !(index == MDEC_OUT && self.receive_run(bus))
            {
                self.payload(index, bus);
            }
            if self.control & CHOP != 0 {
                self.base = self.cursor;
                self.block = (self.block & 0xffff_0000) | u32::from(self.remaining);
            }
            // Signal completion even if the last word exhausted the budget.
            if self.remaining == 0
                && self.control & START != 0
                && !(loose && self.list_done())
                && self.at_end()
            {
                outcome = Outcome::Complete;
                break;
            }
        }
        if outcome != Outcome::Pending {
            self.control &= !(START | TRIGGER);
        }
        // Only debt survives a stall or idle interval.
        self.clocks = self.clocks.min(0);
        outcome
    }

    fn take_header(&mut self, word: u32) {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::DmaListHeaders, 1);
        self.cursor = (self.cursor + 4) & ADDRESS;
        self.remaining = (word >> 24) as u16;
        self.base = word & ADDRESS;
    }

    /// One word of a list in the memory of a game's patches, which takes none
    /// of the console's time. Nothing else may be there.
    fn patch_step(&mut self, index: usize, header: bool, bus: &mut impl DmaBus) -> bool {
        const TO_GPU: u32 = LIST | FROM_RAM;
        if index != GPU || self.control & (TO_GPU | BLOCK | CHOP | 2) != TO_GPU {
            return false;
        }
        let Some(word) = bus.patch_read(self.cursor & !3) else {
            return false;
        };
        if header {
            self.take_header(word);
        } else {
            bus.gpu_write_free(word);
            self.cursor = (self.cursor + 4) & ADDRESS;
            self.remaining -= 1;
        }
        true
    }

    fn at_end(&mut self) -> bool {
        if self.control & LIST != 0 {
            self.base == ADDRESS
        } else if self.control & BLOCK != 0 {
            self.base = self.cursor;
            self.block >> 16 == 0
        } else {
            true
        }
    }

    // Move many words from RAM to the GPU, if possible.
    fn send_run(&mut self, bus: &mut impl DmaBus) -> bool {
        if self.control & (FROM_RAM | CHOP | 2) != FROM_RAM {
            return false;
        }
        let sent = bus.gpu_write_run(self.cursor & RAM_MASK & !3, self.remaining.into());
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::DmaGpuWords, sent.into());
        self.clocks -= i64::from(sent);
        self.cursor = (self.cursor + 4 * sent) & ADDRESS;
        self.remaining -= sent as u16;
        sent != 0
    }

    // Move decoded words to RAM, as many as there is time for.
    fn receive_run(&mut self, bus: &mut impl DmaBus) -> bool {
        // Up to where the address wraps or becomes invalid.
        let space = (0x80_0000 - (self.cursor & 0x7f_ffff)) / 4;
        if self.control & (FROM_RAM | CHOP | 2) != 0 || self.clocks <= 0 {
            return false;
        }
        let count = i64::from(self.remaining).min(self.clocks) as u32;
        let moved = bus.mdec_read_run(self.cursor, count.min(space));
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::DmaMdecOutWords, moved.into());
        self.clocks -= i64::from(moved);
        self.cursor = (self.cursor + 4 * moved) & ADDRESS;
        self.remaining -= moved as u16;
        moved != 0
    }

    fn payload(&mut self, index: usize, bus: &mut impl DmaBus) {
        let outgoing = self.control & FROM_RAM != 0;
        if outgoing {
            let word = bus.ram_read(self.cursor & RAM_MASK & !3);
            match index {
                MDEC_IN => bus.mdec_write(word),
                GPU => bus.gpu_write(self.cursor, word),
                SPU => bus.spu_write(word),
                _ => (),
            }
        } else {
            let (word, offset) = match index {
                MDEC_OUT => bus.mdec_read(),
                GPU => (bus.gpu_read(), 0),
                CD => (bus.cd_read(), 0),
                SPU => (bus.spu_read(), 0),
                OTC if self.remaining == 1 => (ADDRESS, 0),
                OTC => (self.cursor.wrapping_sub(4) & RAM_MASK, 0),
                _ => (0, 0),
            };
            bus.ram_write(self.cursor.wrapping_add(offset << 2) & RAM_MASK & !3, word);
        }
        #[cfg(feature = "profile")]
        match index {
            MDEC_IN => crate::profile::add(crate::profile::Counter::DmaMdecInWords, 1),
            MDEC_OUT => crate::profile::add(crate::profile::Counter::DmaMdecOutWords, 1),
            GPU => crate::profile::add(crate::profile::Counter::DmaGpuWords, 1),
            CD => crate::profile::add(crate::profile::Counter::DmaCdWords, 1),
            SPU => crate::profile::add(crate::profile::Counter::DmaSpuWords, 1),
            OTC => crate::profile::add(crate::profile::Counter::DmaOtcWords, 1),
            _ => (),
        }
        let overhead = match index {
            SPU => 47,
            CD if !outgoing => 8,
            _ if self.control & CHOP != 0 => 7,
            _ => 0,
        };
        self.clocks -= 1 + overhead;
        self.cursor = if self.control & 2 != 0 {
            self.cursor.wrapping_sub(4)
        } else {
            self.cursor + 4
        } & ADDRESS;
        // BCR zero denotes 65536 words; zero-sized list nodes skip payload instead.
        self.remaining = self.remaining.wrapping_sub(1);
    }
}
