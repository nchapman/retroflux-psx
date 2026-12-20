//! Versioned stock NTSC-U continuation. Immutable media, host card bytes and
//! already delivered audio are not part of the emulated execution stream.
use super::{Cpu, Dma, Interrupts, System, Timers};
use crate::{bus::MemoryState, cd::Drive, frontio::SerialState, gpu::Gpu, mdec::Mdec, spu::Spu};
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

const PROFILE: &[u8; 8] = b"PSX-US01";
const VERSION: u16 = 1;
const DIGEST: usize = 32;
const HEADER: usize = PROFILE.len() + 2 + 2 * DIGEST;

fn invalid(reason: &'static str) -> Error {
    Error::new(0, Kind::Invariant(reason))
}

impl System {
    /// Fixed state size for the stock hardware profile.
    pub const STATE_BYTES: usize = HEADER
        + MemoryState::SIZE
        + Cpu::SIZE
        + Interrupts::SIZE
        + Timers::SIZE
        + Dma::SIZE
        + 4
        + SerialState::SIZE
        + Gpu::SIZE
        + Spu::SIZE
        + Mdec::SIZE
        + Drive::SIZE
        + DIGEST;

    fn disc_id(&self) -> [u8; 32] {
        self.bus.disc.as_ref().map_or([0; 32], |d| d.identity())
    }

    /// Encode the machine without the host-owned memory card.
    ///
    /// # Errors
    /// Rejects an incorrectly sized buffer or out-of-range device state.
    pub fn serialize(&self, bytes: &mut [u8]) -> Result<()> {
        if bytes.len() != Self::STATE_BYTES {
            return Err(invalid("incorrect snapshot size"));
        }
        let (body, digest) = bytes.split_at_mut(Self::STATE_BYTES - DIGEST);
        let mut w = Writer::new(body);
        let bus = &self.bus;
        let d = &bus.devices;
        w.bytes(PROFILE)?;
        w.version(VERSION)?;
        w.bytes(d.memory.firmware_id().as_bytes())?;
        w.bytes(&self.disc_id())?;
        d.memory.snapshot().encode(&mut w)?;
        w.write(&self.cpu)?;
        w.write(&bus.interrupts)?;
        w.write(&bus.timers)?;
        w.write(&bus.dma)?;
        w.write(&bus.dma_elapsed)?;
        w.write(&bus.serial.serial_state())?;
        w.write(&d.gpu)?;
        w.write(&d.spu)?;
        w.write(&d.mdec)?;
        w.write(&d.cd)?;
        w.finish()?;
        digest.copy_from_slice(blake3::hash(body).as_bytes());
        Ok(())
    }

    /// Restore transactionally, retaining RAM addresses, the open disc and card.
    ///
    /// # Errors
    /// Rejects incompatible, corrupt or inconsistent snapshots before commit.
    pub fn unserialize(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.len() != Self::STATE_BYTES {
            return Err(invalid("incorrect snapshot size"));
        }
        let (body, digest) = bytes.split_at(Self::STATE_BYTES - DIGEST);
        if digest != blake3::hash(body).as_bytes() {
            return Err(invalid("corrupt snapshot"));
        }
        let mut r = Reader::new(body);
        if r.bytes(PROFILE.len())? != PROFILE {
            return Err(invalid("wrong system configuration"));
        }
        r.version(VERSION)?;
        if r.bytes(DIGEST)? != self.bus.devices.memory.firmware_id().as_bytes()
            || r.bytes(DIGEST)? != self.disc_id()
        {
            return Err(invalid("wrong BIOS or disc"));
        }
        let memory = MemoryState::decode(&mut r)?;
        let cpu = r.read::<Cpu>()?;
        let interrupts = r.read::<Interrupts>()?;
        let timers = r.read::<Timers>()?;
        let dma = r.read::<Dma>()?;
        let dma_elapsed = r.read::<u32>()?;
        let serial = r.read::<SerialState>()?;
        let gpu = r.read::<Gpu>()?;
        let spu = r.read::<Spu>()?;
        let mdec = r.read::<Mdec>()?;
        let cd = r.read::<Drive>()?;
        r.finish()?;
        if dma_elapsed >= dma.next_event_in() {
            return Err(invalid("overdue DMA event"));
        }
        let levels = interrupts.levels();
        if (levels & 2 != 0) != gpu.irq_pending()
            || (levels & 4 != 0) != cd.irq()
            || (levels & 8 != 0) != dma.irq()
            || (levels & 512 != 0) != spu.irq_asserted()
        {
            return Err(invalid("device and IRQ line disagree"));
        }
        let bus = &mut self.bus;
        memory.apply(&mut bus.devices.memory);
        self.audio.clear();
        self.cpu = cpu;
        bus.interrupts = interrupts;
        bus.timers = timers;
        bus.dma = dma;
        bus.dma_elapsed = dma_elapsed;
        bus.serial.restore_serial(serial);
        bus.devices.gpu = gpu;
        bus.devices.spu = spu;
        bus.devices.mdec = mdec;
        bus.devices.cd = cd;
        Ok(())
    }
}
