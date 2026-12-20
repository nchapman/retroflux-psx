//! Stock NTSC-U power-on, CPU bus and device deadlines.

mod devices;
mod state;
use crate::bus::{Interrupts, Memory, mask};
use crate::cpu::{Bus, Cpu};
use crate::dma::Dma;
use crate::frontio::FrontIo;
use crate::media::ChdDisc;
use crate::timers::Timers;
use devices::Devices;
use std::io;

/// All mutable console state belongs to one instance.
pub struct System {
    cpu: Cpu,
    bus: SystemBus,
    audio: Vec<[i16; 2]>,
}

struct SystemBus {
    devices: Devices,
    disc: Option<ChdDisc>,
    interrupts: Interrupts,
    serial: FrontIo,
    timers: Timers,
    dma: Dma,
    dma_elapsed: u32,
}

impl System {
    /// Power up at the CPU reset vector with an empty formatted card.
    ///
    /// # Errors
    /// Rejects unknown or damaged firmware before executing any instructions.
    pub fn power(name: &str, bios: &[u8]) -> Result<Self, &'static str> {
        let mut timers = Timers::default();
        timers.set_vblank(true);
        Ok(Self {
            cpu: Cpu::default(),
            bus: SystemBus {
                devices: Devices::new(Memory::new(name, bios)?),
                interrupts: Interrupts::default(),
                serial: FrontIo::default(),
                timers,
                dma: Dma::default(),
                dma_elapsed: 0,
                disc: None,
            },
            audio: Vec::new(),
        })
    }

    /// Mount one disc for the lifetime of this console.
    ///
    /// # Errors
    /// Fails if firmware validation or initial media access fails.
    pub fn load(name: &str, bios: &[u8], mut disc: ChdDisc) -> io::Result<Self> {
        let mut system = Self::power(name, bios).map_err(io::Error::other)?;
        disc.read_sector(0)?;
        system.bus.disc = Some(disc);
        Ok(system)
    }

    /// Reset guest hardware without replacing media, RAM mappings or card bytes.
    pub fn reset(&mut self) {
        self.cpu = Cpu::default();
        self.audio.clear();
        let bus = &mut self.bus;
        bus.devices.memory.reset();
        bus.devices.gpu = Default::default();
        bus.devices.spu = Default::default();
        bus.devices.mdec = Default::default();
        bus.devices.cd = Default::default();
        bus.interrupts = Default::default();
        bus.serial.restore_serial(FrontIo::default().serial_state());
        bus.timers = Timers::default();
        bus.timers.set_vblank(true);
        bus.dma = Default::default();
        bus.dma_elapsed = 0;
    }

    /// Non-consuming CPU inspection.
    pub fn cpu(&self) -> &Cpu {
        &self.cpu
    }
    /// System memory without the bus mirrors.
    pub fn ram(&self) -> &[u8] {
        self.bus.devices.memory.ram()
    }
    /// Slot one nonvolatile bytes.
    pub fn card(&self) -> &[u8] {
        self.bus.serial.card()
    }
    /// Import a host card before the next serial transfer.
    pub fn card_mut(&mut self) -> &mut [u8] {
        self.bus.serial.card_mut()
    }
    /// Last completed display and its dimensions.
    pub fn frame(&self) -> (&[u32], usize, usize) {
        self.bus.devices.gpu.frame()
    }
    /// Stereo sample pairs produced by the last frame.
    pub fn audio(&self) -> &[[i16; 2]] {
        &self.audio
    }

    /// Execute until display publication, not a rounded CPU cycle quota.
    ///
    /// # Errors
    /// Propagates host media failures and a stalled raster.
    pub fn run_frame(&mut self, buttons: u16) -> io::Result<()> {
        self.bus.serial.set_buttons(buttons);
        let start = self.bus.devices.gpu.frame_count();
        let limit = self.cpu.cycles() + 3_000_000;
        while self.bus.devices.gpu.frame_count() == start {
            self.step()?;
            if self.cpu.cycles() >= limit {
                return Err(io::Error::other("display deadline exceeded"));
            }
        }
        self.audio.clear();
        self.audio.extend(self.bus.devices.spu.drain_samples());
        Ok(())
    }

    /// Issue one instruction or wait through the next DMA arbitration point.
    ///
    /// # Errors
    /// Fails when the mounted media cannot supply requested sectors.
    pub fn step(&mut self) -> io::Result<()> {
        let before = self.cpu.cycles();
        let bus = &mut self.bus;
        if bus.dma.cpu_halted(&bus.devices) {
            self.cpu.stall(bus.dma.next_event_in() - bus.dma_elapsed);
        } else {
            self.cpu
                .set_dma_cycle_steal(bus.dma.cycle_steal(&bus.devices));
            self.cpu.set_irq(bus.interrupts.pending());
            self.cpu.step(bus);
        }
        bus.advance((self.cpu.cycles() - before) as u32)
    }
}

impl SystemBus {
    fn sample_lines(&mut self) {
        let pulses = self.timers.take_irqs();
        self.interrupts.set(pulses, true);
        self.interrupts.set(pulses, false);
        self.interrupts.set(1 << 1, self.devices.gpu.irq_pending());
        self.interrupts.set(1 << 2, self.devices.cd.irq());
        self.interrupts.set(1 << 3, self.dma.irq());
        self.interrupts.set(1 << 7, self.serial.irq());
        self.interrupts.set(1 << 9, self.devices.spu.irq_asserted());
    }

    fn advance(&mut self, mut elapsed: u32) -> io::Result<()> {
        while elapsed > 0 {
            let d = &mut self.devices;
            let step = elapsed
                .min(d.gpu.cycles_until_event() as u32)
                .min(self.dma.next_event_in() - self.dma_elapsed)
                .min(self.timers.next_event_in())
                .min(d.spu.cycles_until_sample())
                .min(d.cd.next_event().unwrap_or(u32::MAX))
                .min(self.serial.next_event().unwrap_or(u32::MAX));
            debug_assert!(step > 0);
            elapsed -= step;
            self.timers.advance(step);
            let dots = d.gpu.dot_clocks();
            let blank = d.gpu.hblank();
            d.gpu.advance(u64::from(step));
            self.timers
                .add_dot_clocks((d.gpu.dot_clocks() - dots) as u32);
            if blank != d.gpu.hblank() {
                self.timers.set_hretrace(!blank);
                if !blank {
                    self.timers.clock_hretrace();
                } else {
                    self.timers.set_vblank(d.gpu.vblank());
                    self.interrupts.set(1, d.gpu.vblank());
                }
            }
            if let Some(disc) = self.disc.as_mut() {
                d.cd.advance(step, disc)?;
            }
            d.spu.advance_with_cd(step, || d.cd.audio_sample());
            d.mdec.advance(step);
            self.dma_elapsed += step;
            if self.dma_elapsed == self.dma.next_event_in() {
                self.service_dma();
            }
            self.serial.advance(step);
            self.sample_lines();
        }
        Ok(())
    }

    fn service_dma(&mut self) {
        self.dma
            .advance(std::mem::take(&mut self.dma_elapsed), &mut self.devices);
    }
}

impl Bus for SystemBus {
    fn read(&mut self, address: u32, width: u32) -> u32 {
        let value = match address {
            0x1f80_1040..=0x1f80_104f => self.serial.read(address, width),
            0x1f80_1070..=0x1f80_1077 => self.interrupts.read(address),
            0x1f80_1080..=0x1f80_10ff => self.dma.read(address),
            0x1f80_1100..=0x1f80_113f => self.timers.read(address),
            0x1f80_1800..=0x1f80_180f => u32::from(self.devices.cd.read(address)),
            0x1f80_1810..=0x1f80_1817 => self.devices.gpu.read(address),
            0x1f80_1820..=0x1f80_1827 => self.devices.mdec.read(address),
            0x1f80_1c00..=0x1f80_1fff => self.devices.read_spu(address, width),
            _ => return self.devices.memory.read(address, width),
        };
        self.sample_lines();
        value & mask(width)
    }

    fn write(&mut self, address: u32, width: u32, value: u32) {
        let value = value & mask(width);
        match address {
            0x1f80_1040..=0x1f80_104f => self.serial.write(address, width, value),
            0x1f80_1070..=0x1f80_1077 => self.interrupts.write(address, value),
            0x1f80_1080..=0x1f80_10ff => {
                self.service_dma();
                self.dma.write(address, value);
                self.service_dma();
            }
            0x1f80_1100..=0x1f80_113f => self.timers.write(address, value),
            0x1f80_1800..=0x1f80_180f => self.devices.cd.write(address, value as u8),
            0x1f80_1810..=0x1f80_1817 => self.devices.gpu.write(address, value),
            0x1f80_1820..=0x1f80_1827 => self.devices.mdec.write(address, value),
            0x1f80_1c00..=0x1f80_1fff => self.devices.write_spu(address, width, value),
            _ => return self.devices.memory.write(address, width, value),
        }
        self.sample_lines();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::BIOS_NAME;

    #[test]
    #[ignore = "requires the pinned local US BIOS and PSX_DISC"]
    fn boot_disc() {
        let bios = std::fs::read(format!("firmware/{BIOS_NAME}")).unwrap();
        let disc = ChdDisc::open(std::env::var_os("PSX_DISC").unwrap()).unwrap();
        let mut machine = System::load(BIOS_NAME, &bios, disc).unwrap();
        let mut checkpoint = vec![0; System::STATE_BYTES];
        let mut expected = checkpoint.clone();
        let mut actual = checkpoint.clone();
        for i in 1..=std::env::var("PSX_FRAMES")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(2)
        {
            let branch = i <= 2 || i % 30 == 0 || (100..=110).contains(&i);
            if branch {
                machine.serialize(&mut checkpoint).unwrap();
            }
            machine.run_frame(0).unwrap();
            if branch {
                machine.serialize(&mut expected).unwrap();
                let audio = machine.audio().to_vec();
                machine
                    .unserialize(&checkpoint)
                    .unwrap_or_else(|e| panic!("frame {i}: {e}"));
                machine.run_frame(0).unwrap();
                machine.serialize(&mut actual).unwrap();
                assert!(expected == actual, "continuation diverged at {i}");
                assert!(audio == machine.audio());
            }
            let (pixels, w, h) = machine.frame();
            if i < 8 || i % 30 == 0 {
                eprintln!(
                    "{i}: cycle={} pc={:08x} status={:08x} cause={:08x} {w}x{h} nonzero={} audio={} ram={}",
                    machine.cpu.cycles(),
                    machine.cpu.pc(),
                    machine.cpu.cop0(12),
                    machine.cpu.cop0(13),
                    pixels.iter().filter(|&&p| p & 0xffffff != 0).count(),
                    machine.audio.len(),
                    blake3::hash(machine.ram())
                );
            }
            assert_eq!(pixels.len(), w * h);
            assert!(!pixels.is_empty());
            assert!(!machine.audio.is_empty());
        }
    }

    #[test]
    #[ignore = "requires the pinned local US BIOS"]
    fn boot_rom_initializes_ram() {
        let bytes = std::fs::read(format!("firmware/{BIOS_NAME}")).unwrap();
        let mut machine = System::power(BIOS_NAME, &bytes).unwrap();
        assert_eq!(machine.cpu().pc(), 0xbfc0_0000);
        assert!(machine.ram().iter().all(|&b| b == 0));
        while machine.cpu().cycles() < 500_000 {
            machine.step().unwrap();
        }
        assert_ne!(&machine.ram()[..8], &[0; 8]);
        assert!(machine.cpu().pc() < machine.ram().len() as u32);
        assert_eq!(machine.cpu().cop0(13) & 0x7c, 0);
    }
}
