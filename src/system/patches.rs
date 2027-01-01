// SPDX-License-Identifier: GPL-2.0-or-later
//! What the machine does for the patches of a game. See [`crate::patch`].

use super::{System, SystemBus};
use crate::cd::Tray;
use crate::dma::DmaBus;
use crate::media::DATA_BYTES;
use crate::patch::unpack::{FORMATS, unpack};
use crate::patch::{Feature, port};
use crate::widescreen::Widescreen;
use std::ops::Range;

impl System {
    /// Before power-on, choose what patches of the inserted game may do.
    pub(crate) fn patch_game(&mut self, on: Vec<Feature>) {
        self.patches.choose(on);
        self.find_patches();
    }

    /// Before power-on, choose how wide pictures are.
    pub(crate) fn widen(&mut self, wide: Option<Widescreen>) {
        self.patches.widen(wide);
        self.mount_patches();
    }

    /// Width over height of the picture, if it is a wider one.
    pub(crate) fn wide_aspect(&self) -> Option<f32> {
        self.patches.widescreen().map(|wide| wide.aspect)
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
        self.bus.squeeze = self.patches.squeeze();
        let had = self.bus.devices.memory.has_patches();
        self.patches.mount(&mut self.bus.devices.memory);
        // Generated code reaches this memory directly, if there is any.
        if self.recompiler.is_some() && self.bus.devices.memory.has_patches() != had {
            self.recompile(true);
        }
    }
}

impl SystemBus {
    /// Whether a patch would get sectors if it asked now.
    pub(super) fn lends_disc(&self) -> bool {
        self.fast_io
            && self.devices.cd.tray() == Tray::Loaded
            && usize::from(self.selected) < self.discs.len()
    }

    pub(super) fn read_port(&self, address: u32) -> u32 {
        match address {
            port::DISC | port::SPU => self.lends_disc().into(),
            port::UNPACK if self.lends_disc() => FORMATS,
            _ => 0,
        }
    }

    pub(super) fn write_port(&mut self, address: u32, value: u32) {
        if !self.devices.memory.has_patches() {
            return;
        }
        if address == port::FREE {
            let sections = &mut self.patch_run.sections;
            *sections = match value {
                0 => sections.saturating_sub(1),
                _ => *sections + 1,
            };
            return;
        }
        let at = value & 0x1fff_fffc;
        if address == port::UNPACK {
            let done = self.unpack(self.request(at)).unwrap_or_default();
            self.devices.memory.write(at + 20, 4, done.0);
            self.devices.memory.write(at + 24, 4, done.1);
            return;
        }
        let done = self.lends_disc()
            && match address {
                port::DISC => self.copy_sectors(self.request(at)),
                port::SPU => self.copy_samples(self.request(at)),
                _ => None,
            }
            .is_some();
        self.devices.memory.write(at + 12, 4, done.into());
    }

    fn request<const WORDS: usize>(&self, at: u32) -> [u32; WORDS] {
        std::array::from_fn(|n| self.devices.memory.read(at + 4 * n as u32, 4))
    }

    /// Where in RAM so many bytes are, if all of them are.
    fn stretch(&self, from: u32, bytes: u32) -> Option<Range<u32>> {
        let ram = self.devices.memory.ram().len() as u32;
        let start = from % ram;
        let end = start.checked_add(bytes)?;
        (bytes != 0 && end <= ram).then_some(start..end)
    }

    // Beetle PSX libretro.c, PatchManagerImageRead. The patch leaves a request
    // that fails to the drive, which reports what is wrong with the disc.
    fn copy_sectors(&mut self, [first, bytes, to]: [u32; 3]) -> Option<()> {
        let to = self.stretch(to & !3, bytes)?;
        let end = to.end;
        for (lba, to) in (first..).zip(to.step_by(DATA_BYTES)) {
            let data = self.sector(lba)?;
            self.store(to, &data[..data.len().min((end - to) as usize)]);
        }
        Some(())
    }

    fn sector(&mut self, lba: u32) -> Option<[u8; DATA_BYTES]> {
        let disc = self.discs.get_mut(usize::from(self.selected))?;
        disc.file_data(lba)
    }

    /// Put bytes in RAM, at a whole word's address.
    fn store(&mut self, to: u32, bytes: &[u8]) {
        self.patch_run.written.push(to..to + bytes.len() as u32);
        for (at, bytes) in (to..).step_by(4).zip(bytes.chunks(4)) {
            let mut word = self.devices.ram_read(at).to_le_bytes();
            word[..bytes.len()].copy_from_slice(bytes);
            self.devices.ram_write(at, u32::from_le_bytes(word));
        }
    }

    // Beetle PSX libretro.c, PatchManagerUnpack. All of it or nothing.
    fn unpack(&mut self, [format, from, bytes, to, room]: [u32; 5]) -> Option<(u32, u32)> {
        const ON_DISC: u32 = 1 << 31;
        if !self.lends_disc() || to % 4 != 0 || bytes > 0x80_0000 {
            return None;
        }
        let to = self.stretch(to, room)?;
        let mut packed = Vec::new();
        if format & ON_DISC != 0 {
            for lba in (from..).take((bytes as usize).div_ceil(DATA_BYTES)) {
                packed.extend(self.sector(lba)?);
            }
            packed.truncate(bytes as usize);
        } else {
            let from = self.stretch(from, bytes)?;
            packed.extend(&self.devices.memory.ram()[from.start as usize..from.end as usize]);
        }
        let unpacked = unpack(format & !ON_DISC, &packed, room as usize)?;
        self.store(to.start, &unpacked.bytes);
        Some((unpacked.bytes.len() as u32, unpacked.used as u32))
    }

    // Beetle PSX libretro.c, PatchManagerSpuWrite. What DMA would leave there,
    // with the interrupt for its address.
    fn copy_samples(&mut self, [transfer, from, bytes]: [u32; 3]) -> Option<()> {
        const TRANSFER: u32 = 0x1f80_1da6;
        const DATA: u32 = 0x1f80_1da8;
        if from % 2 != 0 || bytes > 0x8_0000 {
            return None;
        }
        let from = self.stretch(from, bytes.next_multiple_of(2))?;
        self.devices.spu.write(TRANSFER, transfer as u16);
        for at in from.step_by(2) {
            let sample = self.devices.memory.read(at, 2);
            self.devices.spu.write(DATA, sample as u16);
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
    use crate::patch::{Data, NOTHING, Needs, Patch, Patches, Word};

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
            settles: false,
            needs: NOTHING,
            words: WORDS,
            data: &[Data {
                at: COUNT,
                words: 1,
            }],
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
    fn patches_run_as_generated_code_too() {
        let recorded = |patches| {
            let mut system = game(patches, true);
            system.recompile(true).then(|| {
                system.run_frame(0).unwrap();
                system.recompiler.as_ref().unwrap().stats().recorded
            })
        };
        // Both are called as often, by the same code of the game.
        let long = recorded(const { &[patch(COUNTER)] });
        let short = recorded(const { &[patch(RETURN)] });
        if let Some((long, short)) = long.zip(short) {
            assert!(long > short, "{long} blocks, {short} without the loop");
        }
    }

    #[test]
    fn waits_for_a_product_do_not_add_up_while_the_clock_stands_still() {
        // Once, goes back and forth between its own code and the game's.
        const MULTIPLY: &[u32] = &[
            0x03e0_8821, // move  s1,ra
            0x8c0b_0100, // lw    t3,0x100(zero)
            0,
            0x1560_000c, // bnez  t3,12
            0x2409_0001, // li    t1,1
            0x3c08_1f80, // lui   t0,0x1f80
            0xad09_2068, // sw    t1,0x2068(t0)
            0xac09_0100, // sw    t1,0x100(zero)
            0x240a_2000, // li    t2,0x2000
            0x0000_5812, // mflo  t3
            0,
            0x0129_0018, // mult  t1,t1
            0x0c00_0c00, // jal   0x3000
            0x254a_ffff, // addiu t2,t2,-1
            0x1540_fffa, // bnez  t2,-6
            0,
            0x3c08_1f80, // lui   t0,0x1f80
            0xad00_2068, // sw    zero,0x2068(t0)
            0x0220_0008, // jr    s1
            0,
        ];
        for recompile in [false, true] {
            let run = |patches| {
                let mut system = game(patches, true);
                system.bus.devices.memory.write(0x3000, 4, RETURN[0]);
                if recompile && !system.recompile(true) {
                    return None;
                }
                system.run_frame(0).unwrap();
                Some((system.cpu.cycles(), system.cpu.reg(16)))
            };
            let long = run(const { &[patch(MULTIPLY)] });
            let short = run(const { &[patch(RETURN)] });
            assert_eq!(long, short, "recompile: {recompile}");
        }
    }

    #[test]
    fn devices_and_sections_are_free_in_either_mode() {
        // Reads a device, then has the game's routine at 0x3000 run for free.
        const BUSY: &[u32] = &[
            0x03e0_8821, // move  s1,ra
            0x3c08_1f80, // lui   t0,0x1f80
            0x8d0b_10b8, // lw    t3,0x10b8(t0)
            0x2409_0001, // li    t1,1
            0x0c00_0c00, // jal   0x3000
            0xad09_2068, // sw    t1,0x2068(t0)
            0x3c08_1f80, // lui   t0,0x1f80
            0xad00_2068, // sw    zero,0x2068(t0)
            0x0220_0008, // jr    s1
            0xac0a_0100, // sw    t2,0x100(zero)
        ];
        for recompile in [false, true] {
            let run = |patches| {
                let mut system = game(patches, true);
                // Counts t2 up to 64.
                let work = [
                    0x240a_0000, // li    t2,0
                    0x254a_0001, // addiu t2,t2,1
                    0x294c_0040, // slti  t4,t2,64
                    0x1580_fffd, // bnez  t4,-3
                    0,
                    RETURN[0],
                    0,
                ];
                for (at, word) in (0x3000..).step_by(4).zip(work) {
                    system.bus.devices.memory.write(at, 4, word);
                }
                if recompile && !system.recompile(true) {
                    return None;
                }
                for _ in 0..3 {
                    system.run_frame(0).unwrap();
                }
                Some((system.cpu.cycles(), system.cpu.reg(16), result(&system)))
            };
            let busy = run(const { &[patch(BUSY)] });
            let short = run(const { &[patch(RETURN)] });
            let Some((busy, short)) = busy.zip(short) else {
                continue;
            };
            assert_eq!((busy.0, busy.1), (short.0, short.1), "{recompile}");
            assert_eq!(busy.2, 64);
        }
    }

    #[test]
    fn patches_leave_the_instruction_cache_alone_in_either_mode() {
        // Where the lines would be those of the loop that calls it.
        const AT: u32 = 0x8080_1000;
        const SAME_LINES: Patch = Patch {
            words: &[Word::call(0x8000_0000 | CALL, 0x8000_2000, AT)],
            code_at: AT,
            ..patch(COUNTER)
        };
        for recompile in [false, true] {
            let run = |patches| {
                let mut system = game(patches, true);
                if recompile && !system.recompile(true) {
                    return None;
                }
                for _ in 0..3 {
                    system.run_frame(0).unwrap();
                }
                Some((system.cpu.cycles(), system.cpu.reg(16)))
            };
            let same = run(const { &[SAME_LINES] });
            let other = run(const { &[patch(COUNTER)] });
            assert_eq!(same, other, "{recompile}");
        }
    }

    #[test]
    fn a_patch_that_never_ends_fails_the_frame() {
        const FOREVER: &[u32] = &[0x1000_ffff, 0]; // b -1
        for recompile in [false, true] {
            let mut system = game(const { &[patch(FOREVER)] }, true);
            if recompile && !system.recompile(true) {
                continue;
            }
            let before = system.cpu.cycles();
            // The frame fails instead, as it does for a game that shows nothing.
            assert!(system.run_frame(0).is_err());
            assert!(system.cpu.cycles() > before);
        }
    }

    // Unpacking a file of Wipeout takes three million instructions.
    #[test]
    fn long_work_is_free_too() {
        const LONG: &[u32] = &[
            0x3c0a_0018, // lui   t2,0x18
            0x254a_ffff, // addiu t2,t2,-1
            0x1540_fffe, // bnez  t2,-2
            0,
            0x03e0_0008, // jr    ra
            0,
        ];
        let mut system = game(const { &[patch(LONG)] }, true);
        system
            .patches
            .sync(&mut system.bus.devices.memory, &mut system.cpu);
        while system.cpu.pc() != CODE {
            system.step().unwrap();
        }
        let before = system.cpu.cycles();
        system.step().unwrap();
        assert_eq!(system.cpu.pc(), 0x8000_1010);
        assert_eq!(system.cpu.cycles(), before);
    }

    #[test]
    fn code_of_the_game_is_free_in_a_section() {
        // Both call a routine of the game that takes a while.
        const SECTION: &[u32] = &[
            0x03e0_8821, // move  s1,ra
            0x3c08_1f80, // lui   t0,0x1f80
            0x2409_0001, // li    t1,1
            0x0c00_0c00, // jal   0x3000
            0xad09_2068, // sw    t1,0x2068(t0)
            0x3c08_1f80, // lui   t0,0x1f80
            0x0220_0008, // jr    s1
            0xad00_2068, // sw    zero,0x2068(t0)
        ];
        // As above, with a section in the section that ends before the call.
        const NESTED: &[u32] = &[
            0x03e0_8821, // move  s1,ra
            0x3c08_1f80, // lui   t0,0x1f80
            0x2409_0001, // li    t1,1
            0xad09_2068, // sw    t1,0x2068(t0)
            0xad09_2068, // sw    t1,0x2068(t0)
            0x0c00_0c00, // jal   0x3000
            0xad00_2068, // sw    zero,0x2068(t0)
            0x3c08_1f80, // lui   t0,0x1f80
            0x0220_0008, // jr    s1
            0xad00_2068, // sw    zero,0x2068(t0)
        ];
        const PLAIN: &[u32] = &[
            0x03e0_8821, // move  s1,ra
            0x0c00_0c00, // jal   0x3000
            0,
            0x0220_0008, // jr    s1
            0,
        ];
        let cost = |patches| {
            let mut system = game(patches, true);
            let work = [0x240a_0040, 0x254a_ffff, 0x1540_fffe, 0, RETURN[0], 0];
            for (at, word) in (0x3000..).step_by(4).zip(work) {
                system.bus.devices.memory.write(at, 4, word);
            }
            system
                .patches
                .sync(&mut system.bus.devices.memory, &mut system.cpu);
            while system.cpu.pc() != CODE {
                system.step().unwrap();
            }
            let before = system.cpu.cycles();
            while system.cpu.pc() != 0x8000_1010 {
                system.step().unwrap();
            }
            assert_eq!(system.cpu.reg(10), 0);
            assert!(system.bus.patch_run.sections == 0);
            system.cpu.cycles() - before
        };
        assert_eq!(cost(const { &[patch(SECTION)] }), 0);
        assert_eq!(cost(const { &[patch(NESTED)] }), 0);
        assert!(cost(const { &[patch(PLAIN)] }) > 128);
    }

    #[test]
    fn the_game_goes_on_with_code_that_a_patch_brought() {
        // Has the machine read a sector over the code that called it.
        const LOADER: &[u32] = &[
            0x3c08_1f80, // lui   t0,0x1f80
            0x2409_0300, // li    t1,0x300
            0x03e0_0008, // jr    ra
            0xad09_2078, // sw    t1,0x2078(t0)
        ];
        let mut sectors = numbered(2);
        for word in sectors[1][24..24 + DATA_BYTES].as_chunks_mut().0 {
            *word = 0x2611_0007_u32.to_le_bytes(); // addiu s1,s0,7
        }
        let mut system = game(const { &[patch(LOADER)] }, true);
        system.bus.discs = discs::with_sectors([sectors]).bus.discs;
        system.bus.devices.cd = discs::with_sectors([numbered(2)]).bus.devices.cd;
        assert!(system.bus.lends_disc());
        for (at, word) in (0x300..).step_by(4).zip([1, 2048, 0x8000_1000]) {
            system.bus.write(at, 4, word);
        }
        // Once around without the patch, so that the cache has the old code.
        for pc in [0x8000_1018, 0x8000_1000] {
            while system.cpu.pc() != pc {
                system.step().unwrap();
            }
        }
        system
            .patches
            .sync(&mut system.bus.devices.memory, &mut system.cpu);
        while system.cpu.pc() != 0x8000_1018 {
            system.step().unwrap();
        }
        assert_eq!(system.bus.read(0x30c, 4), 1);
        assert_eq!(system.cpu.reg(17), system.cpu.reg(16) + 7);
    }

    #[test]
    fn patches_do_not_see_what_the_game_sends_to_the_gpu() {
        const LOOK: &[u32] = &[
            0x3c08_1f80, // lui   t0,0x1f80
            0x8d09_10a8, // lw    t1,0x10a8(t0)
            0x8d0a_10b8, // lw    t2,0x10b8(t0)
            0x03e0_0008, // jr    ra
            0,
        ];
        let mut system = game(const { &[patch(LOOK)] }, true);
        system.bus.write(0x1f80_10a8, 4, 0x0000_0401);
        system.bus.write(0x1f80_10b8, 4, 0x0000_0200);
        assert_ne!(system.bus.read(0x1f80_10a8, 4), 0);
        system
            .patches
            .sync(&mut system.bus.devices.memory, &mut system.cpu);
        while system.cpu.pc() != 0x8000_1010 {
            system.step().unwrap();
        }
        assert_eq!((system.cpu.reg(9), system.cpu.reg(10)), (0, 0x200));
    }

    #[test]
    fn states_move_between_settings_and_keep_what_a_patch_knows() {
        const GAME: &[Patch] = &[patch(COUNTER)];
        let mut on = game(GAME, true);
        on.run_frame(0).unwrap();
        let mut state = vec![0; on.state_bytes()];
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
    fn states_have_room_for_all_that_the_patches_of_a_game_keep() {
        const LARGE: &[Patch] = &[Patch {
            data: &[Data {
                at: 0x8081_0000,
                words: 0x2_0000,
            }],
            ..patch(RETURN)
        }];
        const ELSEWHERE: &[Patch] = &[Patch {
            data: &[Data {
                at: 0x8081_0004,
                words: 0x2_0000,
            }],
            ..patch(RETURN)
        }];
        let last = 0x0088_fffc;
        let mut system = game(LARGE, true);
        assert!(system.state_bytes() > System::STATE_BYTES + 0x8_0000);
        assert_eq!(system.state_bytes(), game(LARGE, false).state_bytes());
        system.bus.devices.memory.write(last, 4, 42);
        let mut state = vec![0; system.state_bytes()];
        system.serialize(&mut state).unwrap();
        system.reset();
        assert_eq!(system.bus.devices.memory.read(last, 4), 0);
        system.unserialize(&state).unwrap();
        assert_eq!(system.bus.devices.memory.read(last, 4), 42);
        // Of the same size, but not for the same patches.
        let mut other = game(ELSEWHERE, true);
        assert_eq!(other.state_bytes(), state.len());
        assert!(other.unserialize(&state).is_err());
        assert_eq!(other.bus.devices.memory.read(last, 4), 0);
        assert_eq!(game(&[], true).state_bytes(), System::STATE_BYTES);
    }

    #[test]
    fn a_patch_waits_for_the_game_to_finish_loading() {
        const GAME: &[Patch] = &[Patch {
            settles: true,
            needs: NOTHING,
            words: &[
                Word::call(CALL, 0x8000_2000, CODE),
                Word::new(0x1010, 0x00a5_3021, 0x00a5_3021 | 1 << 6),
            ],
            ..patch(RETURN)
        }];
        let look = |system: &mut System| {
            let memory = &mut system.bus.devices.memory;
            system.patches.sync(memory, &mut system.cpu);
            memory.read(CALL, 4) != 0x0c00_0800
        };
        let mut system = game(GAME, true);
        assert!(!look(&mut system));
        // One word in between is new, although it is none that the patch has.
        system.bus.devices.memory.write(0x100c, 4, 0x8c05_0208);
        assert!(!look(&mut system));
        // A state from here goes on with the patch at the same moment.
        let mut state = vec![0; system.state_bytes()];
        system.serialize(&mut state).unwrap();
        assert!(look(&mut system));
        let mut other = game(GAME, true);
        other.unserialize(&state).unwrap();
        assert!(look(&mut other));
    }

    #[test]
    fn a_state_from_the_way_into_a_patch_goes_on_without_it() {
        const GAME: &[Patch] = &[patch(COUNTER)];
        let mut on = game(GAME, true);
        on.patches.sync(&mut on.bus.devices.memory, &mut on.cpu);
        while on.cpu.pc() != CODE {
            on.step().unwrap();
        }
        let mut state = vec![0; on.state_bytes()];
        on.serialize(&mut state).unwrap();
        let mut off = game(GAME, false);
        off.unserialize(&state).unwrap();
        off.run_frame(0).unwrap();
        assert_eq!(result(&off), 1);
        assert!(off.cpu.reg(16) > 1000);
    }

    #[test]
    fn widescreen_squeezes_what_a_patch_says_or_any_game_if_asked() {
        const WIDE: &[Patch] = &[Patch {
            feature: Feature::Widescreen,
            data: &[Data {
                at: COUNT,
                words: 5,
            }],
            ..patch(RETURN)
        }];
        let squeeze = |system: &System| {
            let memory = &system.bus.devices.memory;
            system.bus.squeeze.now(|word| memory.read(word, 4))
        };
        let chosen = |any_game| {
            Some(Widescreen {
                aspect: 16. / 9.,
                squeeze: 49152,
                any_game,
            })
        };
        for any_game in [false, true] {
            let mut system = game(WIDE, false);
            system.widen(chosen(any_game));
            assert_eq!(system.wide_aspect(), Some(16. / 9.));
            system.run_frame(0).unwrap();
            assert_eq!(system.bus.devices.memory.read(0x80_0010, 4), 49152);
            assert_eq!(squeeze(&system), 65536);
            system.bus.devices.memory.write(0x80_0000, 4, 1);
            assert_eq!(squeeze(&system), 49152);
            // A state brings the scale of the screen that it was made for.
            system.bus.devices.memory.write(0x80_0010, 4, 24576);
            system.run_frame(0).unwrap();
            assert_eq!(system.bus.devices.memory.read(0x80_0010, 4), 49152);

            let mut other = game(&[], false);
            other.widen(chosen(any_game));
            assert_eq!(other.wide_aspect().is_some(), any_game);
            assert_eq!(squeeze(&other), if any_game { 49152 } else { 65536 });
        }
        let mut off = game(WIDE, false);
        off.run_frame(0).unwrap();
        off.bus.devices.memory.write(0x80_0000, 4, 1);
        assert_eq!((off.wide_aspect(), squeeze(&off)), (None, 65536));
        assert_eq!(off.bus.devices.memory.read(CALL, 4), 0x0c00_0800);
    }

    #[test]
    fn a_patch_gets_its_setting_and_a_faster_gpu_only_while_it_is_on() {
        const FAR: &[Patch] = &[Patch {
            needs: Needs {
                setting: Some((COUNT, 4)),
                gpu_shift: 3,
            },
            ..patch(RETURN)
        }];
        for (on, setting, shift) in [(true, 4, 3), (false, 0, 0)] {
            let mut system = game(FAR, on);
            system.run_frame(0).unwrap();
            let memory = &system.bus.devices.memory;
            assert_eq!(memory.read(0x80_0000, 4), setting);
            assert_eq!(system.patches.gpu_shift(memory), shift);
        }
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
        system.bus.write(port::DISC, 4, 0x8000_0300);
        system.bus.read(0x30c, 4) == 1
    }

    #[test]
    fn patches_get_sectors_at_once() {
        let mut system = discs::with_sectors([numbered(4)]);
        system.patches = Patches::new(const { &[patch(RETURN)] }, vec![Feature::FastIo]);
        system.mount_patches();
        assert_eq!(system.bus.read(port::DISC, 4), 1);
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
        assert_eq!(system.bus.read(port::DISC, 4), 0);
        assert!(!read(&mut system, [2, 2048, 0x8000_1000]));
    }

    #[test]
    fn patches_send_samples_at_once() {
        let mut system = discs::with_sectors([numbered(1)]);
        system.patches = Patches::new(const { &[patch(RETURN)] }, vec![Feature::FastIo]);
        system.mount_patches();
        system.bus.write(0x1000, 4, 0x2222_1111);
        system.bus.write(0x1004, 4, 0x4444_3333);
        let mut send = |request: [u32; 3]| {
            for (at, word) in (0x300..).step_by(4).zip(request) {
                system.bus.write(at, 4, word);
            }
            system.bus.write(port::SPU, 4, 0x8000_0300);
            system.bus.read(0x30c, 4) == 1
        };
        // An odd byte brings its whole halfword.
        assert!(send([0x200, 0x8000_1002, 5]));
        for refused in [
            [0x200, 0x8000_1001, 4],        // from an odd address
            [0x200, 0x8000_1000, 0],        // nothing
            [0x200, 0x8000_1000, 0x8_0002], // more than there is room for
            [0x200, 0x801f_fffe, 4],        // past the end of RAM
            [0x200, 0x8000_1000, u32::MAX],
        ] {
            assert!(!send(refused), "{refused:x?}");
        }
        system.bus.write(0x1f80_1da6, 2, 0x200);
        let sent = [0; 3].map(|_: u32| system.bus.read(0x1f80_1da8, 2));
        assert_eq!(sent, [0x2222, 0x3333, 0x4444]);
    }

    #[test]
    fn patches_have_files_unpacked() {
        // LZSS: a byte, and three of it from there on.
        let packed = [4, 0, 0, 0, 1, 5, 0xee, 0xf0];
        let mut sectors = numbered(2);
        sectors[1][24..32].copy_from_slice(&packed);
        let mut system = discs::with_sectors([sectors]);
        system.patches = Patches::new(const { &[patch(RETURN)] }, vec![Feature::FastIo]);
        system.mount_patches();
        assert_eq!(system.bus.read(port::UNPACK, 4), 0b110);
        for (at, half) in (0x2000..).step_by(2).zip(packed.as_chunks().0) {
            system.bus.write(at, 2, u16::from_le_bytes(*half).into());
        }
        let mut unpack = |request: [u32; 5]| {
            for (at, word) in (0x300..).step_by(4).zip(request) {
                system.bus.write(at, 4, word);
            }
            system.bus.write(0x1000, 4, 0);
            system.bus.write(port::UNPACK, 4, 0x8000_0300);
            [0x314, 0x318, 0x1000].map(|at| system.bus.read(at, 4))
        };
        let done = [4, 8, 0x0505_0505];
        assert_eq!(unpack([1, 0x8000_2000, 64, 0x8000_1000, 4]), done);
        assert_eq!(unpack([1 << 31 | 1, 1, 64, 0x8000_1000, 4]), done);
        for refused in [
            [1, 0x8000_2000, 64, 0x8000_1000, 3],   // no room
            [1, 0x8000_2000, 7, 0x8000_1000, 4],    // cut short
            [3, 0x8000_2000, 64, 0x8000_1000, 4],   // no such format
            [1 << 31 | 1, 1, 4096, 0x8000_1000, 4], // past the end of the disc
            [1, 0x8000_2000, u32::MAX, 0x8000_1000, 4],
            [1, 0x8000_2000, 64, 0x801f_fffc, 8],
        ] {
            assert_eq!(unpack(refused), [0; 3], "{refused:x?}");
        }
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
            assert_eq!(system.bus.read(port::DISC, 4), 0);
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
