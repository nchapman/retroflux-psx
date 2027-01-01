//! Versioned stock NTSC-U continuation. Immutable media, host card bytes and
//! already delivered audio are not part of the emulated execution stream.
use super::{Cpu, Dma, Interrupts, System, Timers, link::Link};
use crate::{bus::MemoryState, cd::Drive, frontio::SerialState, gpu::Gpu, mdec::Mdec, spu::Spu};
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

const PROFILE: &[u8; 8] = b"PSX-US01";
const VERSION: u16 = 14;
// Old open trays always retained a selection. Only the new open, empty
// state needs a spare bit in the eight-slot index.
const OPEN_EMPTY: u8 = 0x80;
const DIGEST: usize = 32;
const HEADER: usize = PROFILE.len() + 2 + 1 + 2 * DIGEST;

fn invalid(reason: &'static str) -> Error {
    Error::new(0, Kind::Invariant(reason))
}

impl System {
    /// State size of a console whose game has no patches.
    pub const STATE_BYTES: usize = HEADER
        + MemoryState::SIZE
        + Cpu::SIZE
        + Interrupts::SIZE
        + Timers::SIZE
        + Dma::SIZE
        + 4
        + bool::SIZE
        + SerialState::SIZE
        + <[[u8; 2]; 2]>::SIZE
        + Link::SIZE
        + Gpu::SIZE
        + Spu::SIZE
        + Mdec::SIZE
        + Drive::SIZE
        + DIGEST;

    /// Fixed once the discs are in the drive. Patches add what they keep.
    pub fn state_bytes(&self) -> usize {
        Self::STATE_BYTES + self.patches.state_bytes()
    }

    /// Encode the machine without the host-owned memory card.
    ///
    /// # Errors
    /// Rejects an incorrectly sized buffer or out-of-range device state.
    pub fn serialize(&self, bytes: &mut [u8]) -> Result<()> {
        if bytes.len() != self.state_bytes() {
            return Err(invalid("incorrect snapshot size"));
        }
        let (body, digest) = bytes.split_at_mut(bytes.len() - DIGEST);
        let mut w = Writer::new(body);
        let bus = &self.bus;
        let d = &bus.devices;
        w.bytes(PROFILE)?;
        w.version(VERSION)?;
        w.write(&(bus.selected | if bus.open_empty { OPEN_EMPTY } else { 0 }))?;
        w.bytes(d.memory.firmware_id().as_bytes())?;
        w.bytes(&self.disc_id())?;
        d.memory.snapshot().encode(&mut w)?;
        self.patches.encode(&d.memory, &mut w)?;
        if self.recompiler.is_some() {
            let mut cpu = self.cpu.clone();
            cpu.recall_cache(|address| d.memory.read(address, 4));
            w.write(&cpu)?;
        } else {
            w.write(&self.cpu)?;
        }
        w.write(&bus.interrupts)?;
        w.write(&bus.timers)?;
        w.write(&bus.dma)?;
        w.write(&bus.dma_elapsed)?;
        w.write(&bus.drive_first)?;
        w.write(&bus.serial.serial_state())?;
        w.write(&self.motor_output)?;
        w.write(&bus.link)?;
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
        if bytes.len() != self.state_bytes() {
            return Err(invalid("incorrect snapshot size"));
        }
        let (body, digest) = bytes.split_at(bytes.len() - DIGEST);
        if digest != blake3::hash(body).as_bytes() {
            return Err(invalid("corrupt snapshot"));
        }
        let mut r = Reader::new(body);
        if r.bytes(PROFILE.len())? != PROFILE {
            return Err(invalid("wrong system configuration"));
        }
        r.version(VERSION)?;
        let slot = r.read::<u8>()?;
        let selected = slot & !OPEN_EMPTY;
        let open_empty = slot & OPEN_EMPTY != 0;
        if usize::from(selected) >= self.bus.discs.len().max(1) {
            return Err(invalid("disc index outside mounted set"));
        }
        if r.bytes(DIGEST)? != self.bus.devices.memory.firmware_id().as_bytes()
            || r.bytes(DIGEST)? != self.disc_id()
        {
            return Err(invalid("wrong BIOS or disc"));
        }
        let memory = MemoryState::decode(&mut r)?;
        let patches = self.patches.decode(&mut r)?;
        let cpu = r.read::<Cpu>()?;
        let interrupts = r.read::<Interrupts>()?;
        let timers = r.read::<Timers>()?;
        let dma = r.read::<Dma>()?;
        let dma_elapsed = r.read::<u32>()?;
        let drive_first = r.read::<bool>()?;
        let serial = r.read::<SerialState>()?;
        let motor_output = r.read::<[[u8; 2]; 2]>()?;
        let link = r.read::<Link>()?;
        let gpu = r.read::<Gpu>()?;
        let spu = r.read::<Spu>()?;
        let mdec = r.read::<Mdec>()?;
        let cd = r.read::<Drive>()?;
        r.finish()?;
        if open_empty && cd.tray() != crate::cd::Tray::Open {
            return Err(invalid("cleared open selection requires an open tray"));
        }
        if cd.tray() != crate::cd::Tray::Loaded && self.bus.discs.is_empty() {
            return Err(invalid("tray changes require mounted media"));
        }
        if dma_elapsed >= dma.next_event_in() {
            return Err(invalid("overdue DMA event"));
        }
        let levels = interrupts.levels();
        if (levels & 2 != 0) != gpu.irq_pending()
            || (levels & 4 != 0) != cd.irq()
            || (levels & 8 != 0) != dma.irq()
            || (levels & 256 != 0) != link.irq
            || (levels & 512 != 0) != spu.irq_asserted()
        {
            return Err(invalid("device and IRQ line disagree"));
        }
        let bus = &mut self.bus;
        // Last fallible step: restore_serial checks the startup profile before
        // assigning. Nothing below it can reject the staged machine.
        bus.serial.restore_serial(serial).map_err(invalid)?;
        self.motor_output = motor_output;
        memory.apply(&mut bus.devices.memory);
        self.patches.restore(&mut bus.devices.memory, patches);
        self.audio.clear();
        self.cpu.adopt(cpu);
        bus.interrupts = interrupts;
        bus.timers = timers;
        bus.dma = dma;
        bus.dma_elapsed = dma_elapsed;
        bus.drive_first = drive_first;
        bus.link = link;
        bus.devices.gpu.adopt(gpu);
        if let Some(tracker) = &mut bus.devices.tracker {
            tracker.clear();
        }
        bus.devices.spu = spu;
        bus.devices.mdec = mdec;
        // The decoded drive already contains the tray/seek timers. Re-inserting
        // through the live control path would restart spin-up and raise an IRQ.
        bus.selected = selected;
        bus.open_empty = open_empty;
        bus.devices.cd = cd;
        self.restart_recompiler();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::Memory;

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn core_disc_id_follows_cue_siblings_across_mounts() -> std::io::Result<()> {
        use crate::{
            Core,
            media::{DiscImage, SECTOR_BYTES},
            mode,
        };
        use retroflux_sdk::{Emulator, PathContent};
        use std::fs;

        let sheet = b"FILE data.bin BINARY\nTRACK 01 MODE2/2352\nINDEX 01 00:00:00\n\
                      FILE audio.bin BINARY\nTRACK 02 AUDIO\nINDEX 01 00:00:00\n";
        let mut hash = blake3::Hasher::new();
        let content_id = *hash.update(&[1]).update(sheet).finalize().as_bytes();
        let mount_id = |audio: u8| -> std::io::Result<[u8; 32]> {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("disc.cue");
            let mut data = [0; SECTOR_BYTES];
            data[1..11].fill(0xff);
            data[15] = 2;
            fs::write(&path, sheet)?;
            fs::write(dir.path().join("data.bin"), data)?;
            fs::write(dir.path().join("audio.bin"), [audio; SECTOR_BYTES])?;
            let disc = DiscImage::from_content(PathContent {
                file: fs::File::open(&path)?,
                source: path,
                size: sheet.len() as u64,
            })?;
            let mut system = System::from_memory(Memory::with_program(&[]));
            system.bus.discs.push(disc);
            let mut core = Core {
                disc_menu: crate::disc_menu::Menu::boot(&mut system, "1").unwrap(),
                cpu_notice: None,
                told: None,
                system,
                av: mode(320, 240, 2560, true, None),
            };
            let id = core.disc_id();
            core.reset().unwrap();
            assert_eq!(core.disc_id(), id);
            Ok(id)
        };
        let id = mount_id(7)?;
        assert_ne!(id, content_id);
        assert_eq!(id, mount_id(7)?);
        assert_ne!(id, mount_id(8)?);
        Ok(())
    }

    #[test]
    fn rejected_socket_profiles_preserve_core_av_audio_cards_and_continuation() {
        use crate::{CARD2, Core, PAD1, PAD2, frontio::CARD_SIZE, mode, socket2};
        use retroflux_sdk::Emulator;

        const { assert!(Core::ATOMIC_RESTORE) };
        let make = |options: &[(&str, &str)]| {
            let mut system = System::configured(Memory::with_program(&[0]), socket2(options));
            system
                .controllers()
                .configure_dualshock([PAD1, PAD2].map(|key| options.contains(&(key, "dualshock"))));
            Core {
                disc_menu: crate::disc_menu::Menu::boot(&mut system, "1").unwrap(),
                cpu_notice: None,
                told: None,
                system,
                av: mode(320, 240, 2560, true, None),
            }
        };
        let pad = (PAD2, "enabled");
        let card = (CARD2, "enabled");
        let mut live = make(&[pad, card]);
        assert_eq!(live.save_ram_bytes(), 2 * CARD_SIZE);
        let mut cards = vec![0; live.save_ram_bytes()];
        live.init_save_ram(&mut cards);
        assert_eq!(cards[..CARD_SIZE], cards[CARD_SIZE..]);
        cards[8192] = 1;
        cards[CARD_SIZE + 8192] = 2;
        live.system.card_mut().copy_from_slice(&cards);
        let ptr = live.system.card().as_ptr();
        live.reset().unwrap();
        live.system.step().unwrap();
        live.system.audio.push([123, -456]);
        let av = live.av_info();
        let mut before = vec![0; Core::STATE_BYTES];
        live.serialize(&mut before).unwrap();
        let mut bytes = before.clone();
        for options in [
            &[][..],
            &[pad],
            &[card],
            &[pad, card, (PAD1, "dualshock")],
            &[(PAD2, "dualshock"), card],
        ] {
            let other = make(options);
            assert_eq!(
                other.save_ram_bytes(),
                if options.contains(&card) {
                    2 * CARD_SIZE
                } else {
                    CARD_SIZE
                }
            );
            other.serialize(&mut bytes).unwrap();
            let err = live.unserialize(&bytes).unwrap_err();
            assert!(
                err.to_string()
                    .contains("wrong controller or card configuration"),
                "{err}"
            );
            live.serialize(&mut bytes).unwrap();
            assert!(bytes == before);
            assert_eq!(live.av_info(), av);
            assert_eq!(live.system.audio(), [[123, -456]]);
            assert_eq!(live.system.card().as_ptr(), ptr);
            assert_eq!(live.system.card(), cards);
        }
        live.system.step().unwrap();
        live.system.card_mut()[CARD_SIZE] = 42;
        live.unserialize(&before).unwrap();
        assert_eq!(live.system.card()[CARD_SIZE], 42);
        assert!(live.system.audio().is_empty());
        live.serialize(&mut bytes).unwrap();
        assert!(bytes == before);
    }

    #[test]
    fn incompatible_and_inconsistent_states_leave_the_live_machine_intact() {
        let mut machine = System::from_memory(Memory::with_program(&[0]));
        let mut bytes = vec![0; System::STATE_BYTES];
        machine.serialize(&mut bytes).unwrap();
        machine.step().unwrap();
        machine.card_mut()[8192] = 0x55;
        machine.bus.devices.memory.ram_mut()[0] = 0xaa;
        let ptr = machine.ram().as_ptr();
        let mut before = bytes.clone();
        machine.serialize(&mut before).unwrap();
        assert!(machine.unserialize(&bytes[1..]).is_err());
        let mut broken = bytes.clone();
        broken[HEADER] ^= 1;
        assert!(machine.unserialize(&broken).is_err());
        let irq = HEADER + MemoryState::SIZE + Cpu::SIZE;
        for (offset, bit) in [
            (PROFILE.len(), 1),
            (PROFILE.len() + 2, 1),
            (PROFILE.len() + 2, OPEN_EMPTY),
            (HEADER - DIGEST, 1),
            (HEADER - 2 * DIGEST, 1),
            (irq, 8),
        ] {
            broken.copy_from_slice(&bytes);
            let (body, digest) = broken.split_at_mut(System::STATE_BYTES - DIGEST);
            body[offset] ^= bit;
            digest.copy_from_slice(blake3::hash(body).as_bytes());
            assert!(machine.unserialize(&broken).is_err());
        }
        machine.serialize(&mut broken).unwrap();
        assert!(before == broken);
        assert_eq!(machine.ram().as_ptr(), ptr);
        assert_eq!(machine.card()[8192], 0x55);
    }
}
