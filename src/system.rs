//! Stock NTSC-U power-on and CPU bus orchestration.

use crate::bus::{Interrupts, Memory, mask};
use crate::cpu::{Bus, Cpu};
use crate::frontio::FrontIo;
use crate::timers::Timers;

/// All mutable console state belongs to one instance.
pub struct System {
    cpu: Cpu,
    bus: SystemBus,
}

struct SystemBus {
    memory: Memory,
    interrupts: Interrupts,
    serial: FrontIo,
    timers: Timers,
}

impl System {
    /// Power up at the CPU reset vector with an empty formatted card.
    ///
    /// # Errors
    /// Rejects unknown or damaged firmware before executing any instructions.
    pub fn power(name: &str, bios: &[u8]) -> Result<Self, &'static str> {
        Ok(Self {
            cpu: Cpu::default(),
            bus: SystemBus {
                memory: Memory::new(name, bios)?,
                interrupts: Interrupts::default(),
                serial: FrontIo::default(),
                timers: Timers::default(),
            },
        })
    }

    /// Non-consuming CPU inspection.
    pub fn cpu(&self) -> &Cpu {
        &self.cpu
    }

    /// System memory without the bus mirrors.
    pub fn ram(&self) -> &[u8] {
        self.bus.memory.ram()
    }

    /// Slot one nonvolatile bytes.
    pub fn card(&self) -> &[u8] {
        self.bus.serial.card()
    }

    /// Execute through the first instruction boundary at or after `deadline`.
    pub fn run_until(&mut self, deadline: u64) {
        while self.cpu.cycles() < deadline {
            self.step();
        }
    }

    /// Issue a single instruction, including its bus waits.
    pub fn step(&mut self) {
        let before = self.cpu.cycles();
        self.cpu.set_irq(self.bus.interrupts.pending());
        self.cpu.step(&mut self.bus);
        self.bus.advance((self.cpu.cycles() - before) as u32);
    }
}

impl SystemBus {
    fn sample_lines(&mut self) {
        let pulses = self.timers.take_irqs();
        self.interrupts.set(pulses, true);
        self.interrupts.set(pulses, false);
        self.interrupts.set(1 << 7, self.serial.irq());
    }

    fn advance(&mut self, elapsed: u32) {
        self.timers.advance(elapsed);
        self.serial.advance(elapsed);
        self.sample_lines();
    }
}

impl Bus for SystemBus {
    fn read(&mut self, address: u32, width: u32) -> u32 {
        let value = match address {
            0x1f80_1040..=0x1f80_104f => self.serial.read(address, width),
            0x1f80_1070..=0x1f80_1077 => self.interrupts.read(address),
            0x1f80_1100..=0x1f80_113f => self.timers.read(address),
            _ => return self.memory.read(address, width),
        };
        value & mask(width)
    }

    fn write(&mut self, address: u32, width: u32, value: u32) {
        let value = value & mask(width);
        match address {
            0x1f80_1040..=0x1f80_104f => self.serial.write(address, width, value),
            0x1f80_1070..=0x1f80_1077 => self.interrupts.write(address, value),
            0x1f80_1100..=0x1f80_113f => self.timers.write(address, value),
            _ => return self.memory.write(address, width, value),
        }
        self.sample_lines();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::BIOS_NAME;

    #[test]
    #[ignore = "requires the pinned local US BIOS"]
    fn boot_rom_initializes_ram() {
        let bytes = std::fs::read(format!("firmware/{BIOS_NAME}")).unwrap();
        let mut machine = System::power(BIOS_NAME, &bytes).unwrap();
        assert_eq!(machine.cpu().pc(), 0xbfc0_0000);
        assert!(machine.ram().iter().all(|&b| b == 0));
        machine.run_until(500_000);
        // The BIOS has installed the kernel vectors and entered RAM code.
        assert_ne!(&machine.ram()[..8], &[0; 8]);
        assert!(machine.cpu().pc() < machine.ram().len() as u32);
        assert_eq!(machine.cpu().cop0(13) & 0x7c, 0);
    }
}
