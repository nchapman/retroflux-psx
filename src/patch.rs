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
    pub words: &'static [Word],
    pub data: Data,
    pub code_at: u32,
    pub code: &'static [u32],
}

/// Memory that the code keeps something in. It starts out as zeros.
pub(crate) struct Data {
    pub at: u32,
    pub words: u32,
}

impl Data {
    /// For a patch that leads into the code of another one.
    const NONE: Self = Self { at: 0, words: 0 };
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
    /// What each patch last found where it goes, or 0.
    marks: Vec<u32>,
}

impl Patches {
    /// How many words the patches of a game may keep in states.
    pub const STATE_WORDS: usize = 32;

    pub fn choose(&mut self, on: Vec<Feature>) {
        self.on = on;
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
            marks: Vec::new(),
        }
    }

    /// Whether the game has a patch for this, and it is on.
    pub fn does(&self, feature: Feature) -> bool {
        self.on.contains(&feature) && self.patches.iter().any(|patch| patch.feature == feature)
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
        for (patch, last) in self.patches.iter().zip(&mut self.marks) {
            let on = self.on.contains(&patch.feature);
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
            for at in patch.data.addresses() {
                memory.write(at, 4, 0);
            }
            for word in patch.words {
                let at = physical(word.at);
                memory.write(at, 4, change(word).1);
                cpu.refresh_cached(at, change(word).1);
            }
        }
    }

    fn data(&self) -> impl Iterator<Item = u32> {
        self.patches.iter().flat_map(|patch| patch.data.addresses())
    }

    /// What a state has to keep. The rest is the same after a [`Self::mount`].
    pub fn save(&self, memory: &Memory) -> [u32; Self::STATE_WORDS] {
        let mut saved = [0; Self::STATE_WORDS];
        let (marks, data) = saved.split_at_mut(self.marks.len());
        marks.copy_from_slice(&self.marks);
        for (word, at) in data.iter_mut().zip(self.data()) {
            *word = memory.read(at, 4);
        }
        saved
    }

    pub fn restore(&mut self, memory: &mut Memory, saved: &[u32; Self::STATE_WORDS]) {
        let (marks, data) = saved.split_at(self.marks.len());
        self.marks.copy_from_slice(marks);
        for (&word, at) in data.iter().zip(self.data()) {
            memory.write(at, 4, word);
        }
    }
}

impl Patch {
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
    fn addresses(&self) -> impl Iterator<Item = u32> + use<> {
        let at = physical(self.at);
        (0..self.words).map(move |n| at + 4 * n)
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
                    assert!(leads || word.patched == NOP, "{:?}", game.serials);
                    assert_ne!(word.original, word.patched);
                    sites.push(word.at);
                }
                areas.extend([code, area(patch.data.at, patch.data.words as usize)]);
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
            let patches = Patches::new(game.patches, vec![]);
            assert!(game.patches.len() + patches.data().count() <= Patches::STATE_WORDS);
        }
    }

    #[test]
    fn calls_replace_the_words_that_beetle_expects() {
        let words = ridge_racer::USA.patches[0].words;
        let originals: Vec<_> = words.iter().map(|word| word.original).collect();
        assert_eq!(originals, [0x0c01_29f2, 0x0c01_29ea, 0x0c00_b2af]);
    }
}
