// SPDX-License-Identifier: GPL-2.0-or-later
//! Patches of single games, after Beetle PSX `patch_manager/patch_manager.c`
//! at the revision in NOTICE-Beetle.
//!
//! A patch is code of its own in memory that no console has, and a few words
//! of the game that lead there. Before each frame, a patch that is on goes in
//! wherever all of the game's own words are found, and one that is off comes
//! out. So a game that loads its code late, a reset and a state from another
//! setting are all the same case.
//!
//! The code takes none of the console's time. See `cpu/patch.rs`.

mod burning_road;
mod final_fantasy_vii;
mod ridge_racer;
mod ridge_racer_revolution;
pub(crate) mod unpack;
mod wipeout;

use crate::bus::Memory;
use crate::cpu::Cpu;
use crate::widescreen::{Squeeze, Widescreen};
use retroflux_state::{Error, Kind, Reader, Result, Writer};
use std::ops::Range;

/// Where patches ask for what only the machine can do. A console has nothing
/// there. A request is the address of a few words, and is done when the write
/// ends. The word after them becomes 1 if it worked, and 0 if not.
pub(crate) mod port {
    /// 1 has the game's own code take no time either, until 0. It must not wait
    /// for anything.
    pub const FREE: u32 = 0x1f80_2068;
    /// Sectors from the disc to RAM: the first sector, how many bytes, where to.
    pub const DISC: u32 = 0x1f80_2078;
    /// From RAM to the memory of the SPU: its transfer address as in the
    /// register, where from, how many bytes.
    pub const SPU: u32 = 0x1f80_207c;
    /// Reads which formats can be unpacked. The request: the format, with the
    /// top bit if the file is on the disc, where it is (or its first sector),
    /// how long at most, where to in RAM and how much room there is. Two words
    /// follow: how many bytes that became, or 0, and how many it took.
    pub const UNPACK: u32 = 0x1f80_2080;
}

/// Where the code for wider pictures keeps whether the picture is one, and the
/// scale. Of its [`Data`], the first word and the fifth (`struct rr_ws`).
const WIDE: u32 = 0;
const WIDE_SCALE: u32 = 16;

const GAMES: &[Game] = &[
    ridge_racer::USA,
    ridge_racer_revolution::USA,
    wipeout::USA,
    burning_road::USA,
    final_fantasy_vii::USA,
];

/// What patches do for a player, who chooses for all games at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Feature {
    /// Files come from the disc image without waiting for the drive.
    FastIo,
    /// Races are shown wider, with their 2D in its right shape and place.
    Widescreen,
    /// Races are drawn farther, and in detail farther.
    DrawDistance,
}

struct Game {
    serials: &'static [&'static str],
    patches: &'static [Patch],
}

pub(crate) struct Patch {
    pub feature: Feature,
    /// Whether the game loads this code over other code. It may then still be
    /// copying it, so the patch waits until two looks in a row find the same.
    pub settles: bool,
    pub needs: Needs,
    pub words: &'static [Word],
    /// All memory that the code writes. States keep it.
    pub data: &'static [Data],
    pub code_at: u32,
    pub code: &'static [u32],
}

/// Memory that starts out as zeros when a patch goes in.
pub(crate) struct Data {
    pub at: u32,
    pub words: u32,
}

/// One word of the game's code.
pub(crate) struct Word {
    at: u32,
    original: u32,
    patched: u32,
}

impl Word {
    pub const fn new(at: u32, original: u32, patched: u32) -> Self {
        Self {
            at,
            original,
            patched,
        }
    }

    /// Have a call go to another place.
    pub const fn call(at: u32, from: u32, to: u32) -> Self {
        Self::new(at, jal(from), jal(to))
    }
}

const fn jal(target: u32) -> u32 {
    3 << 26 | (target & 0x0fff_ffff) >> 2
}

const fn jump(target: u32) -> u32 {
    2 << 26 | (target & 0x0fff_ffff) >> 2
}

const NOP: u32 = 0;

const fn physical(address: u32) -> u32 {
    address & 0x1fff_ffff
}

/// The patches of one game, and which of them are on.
#[derive(Default)]
pub(crate) struct Patches {
    patches: &'static [Patch],
    on: Vec<Feature>,
    wide: Option<Widescreen>,
    /// What each patch last found where it goes, or 0.
    marks: Vec<u32>,
}

impl Patches {
    pub fn choose(&mut self, on: Vec<Feature>) {
        self.on = on;
    }

    pub fn widen(&mut self, wide: Option<Widescreen>) {
        self.wide = wide;
    }

    /// What the player chose, if it changes this game.
    pub fn widescreen(&self) -> Option<Widescreen> {
        self.wide
            .filter(|wide| wide.any_game || self.wide_state().is_some())
    }

    pub fn squeeze(&self) -> Squeeze {
        match (self.widescreen(), self.wide_state()) {
            (None, _) => Squeeze::Never,
            (Some(wide), None) => Squeeze::Always(wide.squeeze),
            (Some(wide), Some(state)) => Squeeze::While(state + WIDE, wide.squeeze),
        }
    }

    fn wide_patch(&self) -> Option<&'static Patch> {
        let mut patches = self.patches.iter();
        patches.find(|patch| patch.feature == Feature::Widescreen)
    }

    fn wide_state(&self) -> Option<u32> {
        self.wide_patch().map(|patch| physical(patch.data[0].at))
    }

    fn is_on(&self, feature: Feature) -> bool {
        match feature {
            Feature::Widescreen => self.wide.is_some(),
            _ => self.on.contains(&feature),
        }
    }

    pub fn find(&mut self, serial: &str) {
        let game = GAMES.iter().find(|game| game.serials.contains(&serial));
        self.patches = game.map_or(&[], |game| game.patches);
    }

    #[cfg(test)]
    pub fn new(patches: &'static [Patch], on: Vec<Feature>) -> Self {
        Self {
            patches,
            on,
            wide: None,
            marks: Vec::new(),
        }
    }

    /// Whether the game has a patch for this, and it is on.
    pub fn does(&self, feature: Feature) -> bool {
        self.is_on(feature) && self.patches.iter().any(|patch| patch.feature == feature)
    }

    /// Give patches their memory, as after power-on. Those that are off have it
    /// too: a state can be from the moment that the game goes into one.
    pub fn mount(&mut self, memory: &mut Memory) {
        self.marks = vec![0; self.patches.len()];
        memory.mount_patches(!self.patches.is_empty());
        for patch in self.patches {
            for (at, &word) in (physical(patch.code_at)..).step_by(4).zip(patch.code) {
                memory.write(at, 4, word);
            }
        }
    }

    /// Bring the game's code to what is on.
    pub fn sync(&mut self, memory: &mut Memory, cpu: &mut Cpu) {
        for (i, patch) in self.patches.iter().enumerate() {
            let on = self.is_on(patch.feature);
            let last = &mut self.marks[i];
            let change = |word: &Word| {
                if on {
                    (word.original, word.patched)
                } else {
                    (word.patched, word.original)
                }
            };
            let applies = |word: &Word| memory.read(physical(word.at), 4) == change(word).0;
            if !patch.words.iter().all(applies) {
                continue;
            }
            if on && patch.settles {
                let mark = patch.mark(memory);
                if std::mem::replace(last, mark) != mark {
                    continue;
                }
            }
            // The game may send a list again that leads to what a patch left.
            for area in patch.data.iter().filter(|_| on) {
                memory.patch_memory(area.range()).fill(0);
            }
            for word in patch.words {
                let at = physical(word.at);
                memory.write(at, 4, change(word).1);
                cpu.refresh_cached(at, change(word).1);
            }
        }
        // Each time, for a state can be from another shape of screen.
        if let (Some(wide), Some(patch)) = (self.wide, self.wide_patch())
            && patch.is_in(memory)
        {
            let state = physical(patch.data[0].at);
            memory.write(state + WIDE_SCALE, 4, wide.squeeze);
        }
        let settings: Vec<_> = self
            .at_work(memory)
            .filter_map(|patch| patch.needs.setting)
            .collect();
        for (at, setting) in settings {
            memory.write(physical(at), 4, setting);
        }
    }

    /// How much faster the GPU has to draw now, as a power of two.
    pub fn gpu_shift(&self, memory: &Memory) -> u32 {
        let shifts = self.at_work(memory).map(|patch| patch.needs.gpu_shift);
        shifts.max().unwrap_or(0)
    }

    /// Patches that are on and in the game.
    fn at_work(&self, memory: &Memory) -> impl Iterator<Item = &'static Patch> {
        let patches = self.patches.iter();
        patches.filter(|patch| self.is_on(patch.feature) && patch.is_in(memory))
    }

    fn data(&self) -> impl Iterator<Item = &'static Data> + use<> {
        self.patches.iter().flat_map(|patch| patch.data)
    }

    /// How much a state has to keep. It depends on the game, not on what is on.
    pub fn state_bytes(&self) -> usize {
        let data = self.data().map(|area| 4 + area.range().len());
        4 * self.patches.len() + data.sum::<usize>()
    }

    /// The rest of the patches' memory is the same after a [`Self::mount`].
    pub fn encode(&self, memory: &Memory, w: &mut Writer<'_>) -> Result<()> {
        for mark in &self.marks {
            w.write(mark)?;
        }
        for area in self.data() {
            w.write(&area.at)?;
            w.bytes(memory.patch_bytes(area.range()))?;
        }
        Ok(())
    }

    /// # Errors
    /// Rejects what the patches of another game keep.
    pub fn decode<'a>(&self, r: &mut Reader<'a>) -> Result<Kept<'a>> {
        let marks = self
            .patches
            .iter()
            .map(|_| r.read())
            .collect::<Result<_>>()?;
        let mut data = Vec::new();
        for area in self.data() {
            if r.read::<u32>()? != area.at {
                let reason = Kind::Invariant("patches of another game");
                return Err(Error::new(r.position(), reason));
            }
            data.push(r.bytes(area.range().len())?);
        }
        Ok(Kept { marks, data })
    }

    pub fn restore(&mut self, memory: &mut Memory, kept: Kept<'_>) {
        self.marks = kept.marks;
        for (area, bytes) in self.data().zip(kept.data) {
            memory.patch_memory(area.range()).copy_from_slice(bytes);
        }
    }
}

/// What a state has of a game's patches.
pub(crate) struct Kept<'a> {
    marks: Vec<u32>,
    data: Vec<&'a [u8]>,
}

/// What a patch has to have besides its memory.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Needs {
    /// A word that its code reads how it is set from, and that word.
    pub setting: Option<(u32, u32)>,
    /// How much faster the GPU has to draw, as a power of two.
    pub gpu_shift: u32,
}

pub(crate) const NOTHING: Needs = Needs {
    setting: None,
    gpu_shift: 0,
};

impl Patch {
    fn is_in(&self, memory: &Memory) -> bool {
        let patched = |word: &Word| memory.read(physical(word.at), 4) == word.patched;
        self.words.iter().all(patched)
    }

    /// Stands for the code from the first word to the last, as Beetle's
    /// `pm_group_span_mark`. Of a long stretch, it takes only some words.
    fn mark(&self, memory: &Memory) -> u32 {
        let places = || self.words.iter().map(|word| physical(word.at));
        let (Some(first), Some(last)) = (places().min(), places().max()) else {
            return 0;
        };
        let step = (((last - first) / 1024) & !3).max(4);
        (first..=last)
            .step_by(step as usize)
            .fold(0x811c_9dc5, |mark: u32, at| {
                (mark ^ memory.read(at, 4)).wrapping_mul(0x0100_0193)
            })
    }
}

impl Data {
    const fn range(&self) -> Range<u32> {
        let at = physical(self.at);
        at..at + 4 * self.words
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::{PATCH_BASE, PATCH_BYTES};

    #[test]
    fn every_patch_keeps_to_its_own_memory_and_leads_there() {
        let limits = PATCH_BASE..PATCH_BASE + PATCH_BYTES as u32;
        for game in GAMES {
            let mut areas = Vec::new();
            let area = |at, words: usize| physical(at)..physical(at) + 4 * words as u32;
            let mut sites = Vec::new();
            for patch in game.patches {
                let code = area(patch.code_at, patch.code.len());
                let entries = game.patches.iter().map(|p| area(p.code_at, p.code.len()));
                let entries: Vec<_> = entries.collect();
                for word in patch.words {
                    // A jump, or an address in a table.
                    let target = match word.patched >> 26 {
                        2 | 3 => (word.patched & 0x03ff_ffff) << 2,
                        _ => physical(word.patched),
                    };
                    let leads = entries.iter().any(|code| code.contains(&target));
                    // Or what a call replaced, moved into its delay slot.
                    let moved = patch.words.iter().any(|call| {
                        call.at + 4 == word.at
                            && call.patched >> 26 == 3
                            && call.original == word.patched
                    });
                    // Or the same instruction with another number.
                    let number = (word.original ^ word.patched) >> 16 == 0;
                    let fits = leads || moved || number || word.patched == NOP;
                    assert!(fits, "{:?} {:x}", game.serials, word.at);
                    assert_ne!(word.original, word.patched);
                    sites.push(word.at);
                }
                areas.push(code);
                areas.extend(patch.data.iter().map(Data::range));
            }
            areas.retain(|area| !area.is_empty());
            areas.sort_by_key(|area| area.start);
            assert!(areas.windows(2).all(|pair| pair[0].end <= pair[1].start));
            assert!(
                areas
                    .iter()
                    .all(|a| a.start % 4 == 0 && limits.start <= a.start && a.end <= limits.end)
            );
            assert!(
                sites
                    .iter()
                    .all(|at| at % 4 == 0 && physical(*at) < 0x20_0000)
            );
            sites.sort_unstable();
            assert!(sites.windows(2).all(|pair| pair[0] != pair[1]));
        }
    }

    // Finds stores at addresses that straight code puts together from
    // constants. Those through other pointers do not show.
    fn stores(code: &[u32]) -> Vec<u32> {
        let mut known = [None; 32];
        let mut found = Vec::new();
        for word in code {
            let [from, to, result] = [21, 16, 11].map(|bit| (word >> bit & 31) as usize);
            let low = word & 0xffff;
            let sum = known[from].map(|at: u32| at.wrapping_add_signed((low as i16).into()));
            match word >> 26 {
                0 => known[result] = None,
                8 | 9 => known[to] = sum,
                0x0d => known[to] = known[from].map(|at| at | low),
                0x0f => known[to] = Some(low << 16),
                0x0a..=0x0e | 0x20..=0x26 => known[to] = None,
                0x28..=0x2e => found.extend(sum),
                _ => {}
            }
        }
        found
    }

    #[test]
    fn states_keep_whatever_patches_store() {
        let own = PATCH_BASE..PATCH_BASE + PATCH_BYTES as u32;
        for game in GAMES {
            let areas: Vec<_> = game.patches.iter().flat_map(|patch| patch.data).collect();
            let mut found = 0;
            for at in game.patches.iter().flat_map(|patch| stores(patch.code)) {
                let at = physical(at);
                if own.contains(&at) {
                    let kept = areas.iter().any(|area| area.range().contains(&at));
                    assert!(kept, "{:?}: {at:x}", game.serials);
                    found += 1;
                }
            }
            assert_ne!(found, 0, "{:?}", game.serials);
        }
    }

    #[test]
    fn calls_replace_the_words_that_beetle_expects() {
        let words = ridge_racer::USA.patches[0].words;
        let originals: Vec<_> = words.iter().map(|word| word.original).collect();
        assert_eq!(originals, [0x0c01_29f2, 0x0c01_29ea, 0x0c00_b2af]);
    }
}
