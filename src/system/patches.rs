// SPDX-License-Identifier: GPL-2.0-or-later
//! What the machine does for the patches of a game. See [`crate::patch`].

use super::{System, SystemBus};
use crate::cd::Tray;
use crate::dma::DmaBus;
use crate::media::DATA_BYTES;
use crate::patch::{DiscRead, Feature};

impl System {
    /// Before power-on, choose what patches of the inserted game may do.
    pub(crate) fn patch_game(&mut self, on: Vec<Feature>) {
        self.patches.choose(on);
        self.find_patches();
    }

    /// Before power-on, for the disc that is in the drive.
    pub(super) fn find_patches(&mut self) {
        let disc = self.bus.discs.get_mut(usize::from(self.bus.selected));
        let serial = disc.and_then(|disc| disc.serial()).unwrap_or_default();
        self.patches.find(&serial);
        self.mount_patches();
    }

    fn mount_patches(&mut self) {
        self.bus.fast_io = self.patches.does(Feature::FastIo);
        self.patches.mount(&mut self.bus.devices.memory);
    }
}

impl SystemBus {
    /// Whether a patch would get sectors if it asked now.
    pub(super) fn lends_disc(&self) -> bool {
        self.fast_io
            && self.devices.cd.tray() == Tray::Loaded
            && usize::from(self.selected) < self.discs.len()
    }

    // Beetle PSX libretro.c, PatchManagerImageRead. The patch leaves a request
    // that fails to the drive, which reports what is wrong with the disc.
    pub(super) fn read_disc_at_once(&mut self, address: u32) {
        if self.devices.memory.has_patches() {
            let request = DiscRead::fetch(&self.devices.memory, address);
            let done = self.lends_disc() && self.copy_sectors(&request).is_some();
            request.answer(&mut self.devices.memory, done);
        }
    }

    fn copy_sectors(&mut self, request: &DiscRead) -> Option<()> {
        let ram = self.devices.memory.ram().len() as u32;
        let start = request.to % ram;
        let end = start.checked_add(request.bytes)?;
        if request.bytes == 0 || end > ram {
            return None;
        }
        let disc = self.discs.get_mut(usize::from(self.selected))?;
        let sectors = (start..end).step_by(DATA_BYTES);
        for (lba, to) in (request.lba..).zip(sectors) {
            let data = disc.file_data(lba)?;
            let wanted = data.len().min((end - to) as usize);
            for (at, bytes) in (to..).step_by(4).zip(data[..wanted].chunks(4)) {
                let mut word = self.devices.ram_read(at).to_le_bytes();
                word[..bytes.len()].copy_from_slice(bytes);
                self.devices.ram_write(at, u32::from_le_bytes(word));
            }
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::discs;
    use super::*;
    use crate::bus::Memory;
    use crate::media::SECTOR_BYTES;
    use crate::patch::{DISC_PORT, Data, Patch, Patches, Word};

    const CODE: u32 = 0x8080_0020;
    const COUNT: u32 = 0x8080_0000;
    const CALL: u32 = 0x1008;
    const RESULT: usize = 0x100;

    // Counts its calls in its own memory, and copies that to RAM. In between it
    // takes its time.
    const COUNTER: &[u32] = &[
        0x3c08_8080, // lui   t0,0x8080
        0x8d09_0000, // lw    t1,0(t0)
        0x240a_0010, // li    t2,16
        0x2529_0001, // addiu t1,t1,1
        0xad09_0000, // sw    t1,0(t0)
        0x254a_ffff, // addiu t2,t2,-1
        0x1540_fffe, // bnez  t2,-2
        0,
        0x03e0_0008, // jr    ra
        0xac09_0100, // sw    t1,0x100(zero)
    ];
    const RETURN: &[u32] = &[0x03e0_0008, 0];

    const WORDS: &[Word] = &[Word::call(0x8000_0000 | CALL, 0x8000_2000, CODE)];

    const fn patch(code: &'static [u32]) -> Patch {
        Patch {
            feature: Feature::FastIo,
            words: WORDS,
            data: Data {
                at: COUNT,
                words: 1,
            },
            code_at: CODE,
            code,
        }
    }

    // Calls 0x2000, which does nothing, forever.
    fn game(patches: &'static [Patch], on: bool) -> System {
        let boot = [
            0x3c01_fffe, // lui r1,0xfffe
            0x3402_0804, // li  r2,0x804
            0xac22_0130, // sw  r2,0x130(r1) (cache on)
            0x3c03_8000, // lui r3,0x8000
            0x3463_1000, // ori r3,r3,0x1000
            0x0060_0008, // jr  r3
            0,
        ];
        let mut system = System::from_memory(Memory::with_program(&boot));
        let memory = &mut system.bus.devices.memory;
        for (at, word) in [
            (0x1000, 0x2610_0001), // addiu s0,s0,1
            (0x1004, 0x8c04_0200), // lw    a0,0x200(zero)
            (CALL, 0x0c00_0800),   // jal   0x2000
            (0x100c, 0x8c05_0204), // lw    a1,0x204(zero)
            (0x1010, 0x00a5_3021), // addu  a2,a1,a1
            (0x1014, 0x0800_0400), // j     0x1000
            (0x1018, 0xac06_0208), // sw    a2,0x208(zero)
            (0x2000, RETURN[0]),
            (0x204, 21),
        ] {
            memory.write(at, 4, word);
        }
        system.patches = Patches::new(patches, if on { vec![Feature::FastIo] } else { vec![] });
        system.mount_patches();
        system
    }

    fn result(system: &System) -> u32 {
        u32::from_le_bytes(system.ram()[RESULT..][..4].try_into().unwrap())
    }

    #[test]
    fn patches_take_no_time_however_long_they_are() {
        for recompile in [false, true] {
            let run = |patches| {
                let mut system = game(patches, true);
                if recompile && !system.recompile(true) {
                    return None;
                }
                for _ in 0..3 {
                    system.run_frame(0).unwrap();
                }
                assert_eq!(system.ram()[0x208], 42);
                Some((system.cpu.cycles(), system.cpu.reg(16), result(&system)))
            };
            let long = run(const { &[patch(COUNTER)] });
            let short = run(const { &[patch(RETURN)] });
            let Some((long, short)) = long.zip(short) else {
                continue;
            };
            assert_eq!((long.0, long.1), (short.0, short.1));
            assert!(long.1 > 1000);
            assert!(long.2.abs_diff(long.1) <= 1, "{long:?}");
        }
    }

    #[test]
    fn states_move_between_settings_and_keep_what_a_patch_knows() {
        const GAME: &[Patch] = &[patch(COUNTER)];
        let mut on = game(GAME, true);
        on.run_frame(0).unwrap();
        let mut state = vec![0; System::STATE_BYTES];
        on.serialize(&mut state).unwrap();

        let mut other = game(GAME, true);
        other.unserialize(&state).unwrap();
        let mut off = game(GAME, false);
        off.unserialize(&state).unwrap();
        let before = result(&on);
        for system in [&mut on, &mut other, &mut off] {
            system.run_frame(0).unwrap();
        }
        assert!(result(&on) > before);
        assert_eq!(result(&other), result(&on));
        assert_eq!(other.ram(), on.ram());
        // The instruction cache still had the call when it was taken out.
        assert!(result(&off) <= before + 1);
        assert_eq!(off.bus.devices.memory.read(CALL, 4), 0x0c00_0800);
        off.serialize(&mut state).unwrap();
        on.unserialize(&state).unwrap();
        on.run_frame(0).unwrap();
        // It starts afresh.
        assert!((1..before).contains(&(result(&on) / 2)), "{}", result(&on));
    }

    #[test]
    fn a_state_from_the_way_into_a_patch_goes_on_without_it() {
        const GAME: &[Patch] = &[patch(COUNTER)];
        let mut on = game(GAME, true);
        on.patches.sync(&mut on.bus.devices.memory, &mut on.cpu);
        while on.cpu.pc() != CODE {
            on.step().unwrap();
        }
        let mut state = vec![0; System::STATE_BYTES];
        on.serialize(&mut state).unwrap();
        let mut off = game(GAME, false);
        off.unserialize(&state).unwrap();
        off.run_frame(0).unwrap();
        assert_eq!(result(&off), 1);
        assert!(off.cpu.reg(16) > 1000);
    }

    fn numbered(count: u8) -> Vec<[u8; SECTOR_BYTES]> {
        (0..count)
            .map(|n| {
                let mut sector = discs::sector();
                sector[24..24 + DATA_BYTES].fill(n);
                sector
            })
            .collect()
    }

    fn read(system: &mut System, request: [u32; 3]) -> bool {
        for (at, word) in (0x300..).step_by(4).zip(request) {
            system.bus.write(at, 4, word);
        }
        system.bus.write(0x30c, 4, 7);
        system.bus.write(DISC_PORT, 4, 0x8000_0300);
        system.bus.read(0x30c, 4) == 1
    }

    #[test]
    fn patches_get_sectors_at_once() {
        let mut system = discs::with_sectors([numbered(4)]);
        system.patches = Patches::new(const { &[patch(RETURN)] }, vec![Feature::FastIo]);
        system.mount_patches();
        assert_eq!(system.bus.read(DISC_PORT, 4), 1);
        system.bus.write(0x1800, 4, 0x5555_5555);
        system.bus.write(0x1804, 4, 0x5555_5555);
        // One sector, and part of the next.
        assert!(read(&mut system, [2, 2048 + 6, 0x8000_1000]));
        assert!(system.ram()[0x1000..0x1800].iter().all(|&byte| byte == 2));
        assert_eq!(system.ram()[0x1800..0x1808], [3, 3, 3, 3, 3, 3, 0x55, 0x55]);
        for refused in [
            [3, 4096, 0x8000_1000], // past the end of the disc
            [0, 0, 0x8000_1000],    // nothing
            [0, 2048, 0x801f_fc00], // past the end of RAM
            [0, u32::MAX, 0x8000_1000],
        ] {
            assert!(!read(&mut system, refused), "{refused:x?}");
        }
        system.change_disc(None).unwrap();
        assert_eq!(system.bus.read(DISC_PORT, 4), 0);
        assert!(!read(&mut system, [2, 2048, 0x8000_1000]));
    }

    #[test]
    fn nothing_answers_without_patches() {
        for on in [None, Some(false)] {
            let mut system = discs::with_sectors([numbered(4)]);
            if let Some(on) = on {
                let features = if on { vec![Feature::FastIo] } else { vec![] };
                system.patches = Patches::new(const { &[patch(RETURN)] }, features);
                system.mount_patches();
            }
            assert_eq!(system.bus.read(DISC_PORT, 4), 0);
            assert!(!read(&mut system, [2, 2048, 0x8000_1000]));
            assert_eq!(system.ram()[0x1000], 0);
        }
    }

    // As much of a file system as it takes to find the program.
    fn disc_of(program: &str) -> Vec<[u8; SECTOR_BYTES]> {
        let mut sectors = vec![discs::sector(); 24];
        let entry = |name: &[u8], at: u32, bytes: u32| {
            let mut entry = vec![0; 33];
            entry[2..6].copy_from_slice(&at.to_le_bytes());
            entry[10..14].copy_from_slice(&bytes.to_le_bytes());
            entry[32] = name.len() as u8;
            entry.extend(name);
            entry.resize(entry.len().next_multiple_of(2), 0);
            entry[0] = entry.len() as u8;
            entry
        };
        let mut put = |lba: usize, at: usize, bytes: &[u8]| {
            sectors[lba][24 + at..][..bytes.len()].copy_from_slice(bytes);
        };
        put(16, 0, b"\x01CD001");
        put(16, 156, &entry(&[0], 20, 4096));
        put(20, 0, &entry(b"OTHER.BIN;1", 23, 1));
        put(21, 0, &entry(b"SYSTEM.CNF;1", 22, 40));
        put(22, 0, format!("BOOT = cdrom:\\{program};1\r\n").as_bytes());
        sectors
    }

    #[test]
    fn the_disc_that_boots_decides_which_patches_there_are() {
        let discs = ["SLUS_999.99", "SCUS_943.00"].map(disc_of);
        let mut system = discs::with_sectors(discs);
        system.patch_game(vec![Feature::FastIo]);
        assert!(!system.bus.lends_disc());
        system.boot_disc(2);
        assert!(system.bus.lends_disc());
        system.reset();
        assert_eq!(system.bus.devices.memory.read(0x84_0020, 4), 0x0821_0010);
        system.patch_game(vec![]);
        assert!(!system.bus.lends_disc());
        assert!(system.bus.devices.memory.has_patches());
        system.boot_disc(1);
        assert!(!system.bus.devices.memory.has_patches());
    }
}
