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

mod ridge_racer;

use crate::bus::Memory;
use crate::cpu::Cpu;

/// Reads whether a patch can have sectors from the disc at once. Writing the
/// address of a [`DiscRead`] does it. Nothing else answers there.
pub(crate) const DISC_PORT: u32 = 0x1f80_2078;

const GAMES: &[Game] = &[ridge_racer::USA];

/// What patches do for a player, who chooses for all games at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Feature {
    /// Files come from the disc image without waiting for the drive.
    FastIo,
}

struct Game {
    serial: &'static str,
    patches: &'static [Patch],
}

pub(crate) struct Patch {
    pub feature: Feature,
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

/// One word of the game's code.
pub(crate) struct Word {
    at: u32,
    original: u32,
    patched: u32,
}

impl Word {
    /// Have a call go to another place.
    pub const fn call(at: u32, from: u32, to: u32) -> Self {
        Self {
            at,
            original: jal(from),
            patched: jal(to),
        }
    }
}

const fn jal(target: u32) -> u32 {
    3 << 26 | (target & 0x0fff_ffff) >> 2
}

const fn physical(address: u32) -> u32 {
    address & 0x1fff_ffff
}

/// A request for sectors, as four words in memory: the first sector, how many
/// bytes, where to in RAM, and whether it is done, for the answer.
pub(crate) struct DiscRead {
    pub lba: u32,
    pub bytes: u32,
    pub to: u32,
    done_at: u32,
}

impl DiscRead {
    pub fn fetch(memory: &Memory, address: u32) -> Self {
        let at = physical(address) & !3;
        Self {
            lba: memory.read(at, 4),
            bytes: memory.read(at + 4, 4),
            to: physical(memory.read(at + 8, 4)) & !3,
            done_at: at + 12,
        }
    }

    pub fn answer(self, memory: &mut Memory, done: bool) {
        memory.write(self.done_at, 4, done.into());
    }
}

/// The patches of one game, and which of them are on.
#[derive(Default)]
pub(crate) struct Patches {
    patches: &'static [Patch],
    on: Vec<Feature>,
}

impl Patches {
    /// How many words of data the patches of a game may keep, for states.
    pub const DATA_WORDS: usize = 16;

    pub fn choose(&mut self, on: Vec<Feature>) {
        self.on = on;
    }

    pub fn find(&mut self, serial: &str) {
        let game = GAMES.iter().find(|game| game.serial == serial);
        self.patches = game.map_or(&[], |game| game.patches);
    }

    #[cfg(test)]
    pub fn new(patches: &'static [Patch], on: Vec<Feature>) -> Self {
        Self { patches, on }
    }

    /// Whether the game has a patch for this, and it is on.
    pub fn does(&self, feature: Feature) -> bool {
        self.on.contains(&feature) && self.patches.iter().any(|patch| patch.feature == feature)
    }

    /// Give patches their memory, as after power-on. Those that are off have it
    /// too: a state can be from the moment that the game goes into one.
    pub fn mount(&self, memory: &mut Memory) {
        memory.mount_patches(!self.patches.is_empty());
        for patch in self.patches {
            for (at, &word) in (physical(patch.code_at)..).step_by(4).zip(patch.code) {
                memory.write(at, 4, word);
            }
        }
    }

    /// Bring the game's code to what is on.
    pub fn sync(&self, memory: &mut Memory, cpu: &mut Cpu) {
        for patch in self.patches {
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
    pub fn save(&self, memory: &Memory) -> [u32; Self::DATA_WORDS] {
        let mut saved = [0; Self::DATA_WORDS];
        for (word, at) in saved.iter_mut().zip(self.data()) {
            *word = memory.read(at, 4);
        }
        saved
    }

    pub fn restore(&self, memory: &mut Memory, saved: &[u32; Self::DATA_WORDS]) {
        for (&word, at) in saved.iter().zip(self.data()) {
            memory.write(at, 4, word);
        }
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
            let mut sites = Vec::new();
            for patch in game.patches {
                let code = physical(patch.code_at);
                let code = code..code + 4 * patch.code.len() as u32;
                for word in patch.words {
                    let target = (word.patched & 0x03ff_ffff) << 2;
                    assert!(code.contains(&target), "{}", game.serial);
                    assert_ne!(word.original, word.patched);
                    sites.push(word.at);
                }
                let data = physical(patch.data.at);
                areas.extend([code, data..data + 4 * patch.data.words]);
            }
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
            assert!(patches.data().count() <= Patches::DATA_WORDS);
        }
    }

    #[test]
    fn calls_replace_the_words_that_beetle_expects() {
        let words = ridge_racer::USA.patches[0].words;
        let originals: Vec<_> = words.iter().map(|word| word.original).collect();
        assert_eq!(originals, [0x0c01_29f2, 0x0c01_29ea, 0x0c00_b2af]);
    }
}
