//! Follows vertices from the GTE to the GPU without the console's rounding.
//!
//! The GTE rounds every projected vertex to whole pixels, which makes slow
//! motion wobble and scaled edges jump. This keeps the unrounded position and
//! depth beside each place a packed vertex can be copied to: registers, RAM
//! and the GPU's FIFO. Nothing here is visible to the guest, and a tag only
//! counts where the word beside it is still the vertex it was made for. Code
//! that repacks coordinates loses the tag; the GPU then looks for a recently
//! projected vertex at the same place, or uses the console's own.
//!
//! The approach is PGXP's, by iCatButler (2016), as maintained in Beetle PSX
//! 0e58788 `pgxp/`; GPL-2.0-or-later, see NOTICE-Beetle.

/// Unrounded screen position and view depth.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Precise {
    /// Native pixels, without the drawing offset.
    pub x: f64,
    /// Native pixels, without the drawing offset.
    pub y: f64,
    /// The projection's divisor. Zero if unknown.
    pub z: f64,
}

/// A vertex as it left the GTE. Zero depth marks an empty tag.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Tag {
    packed: u32,
    x: f32,
    y: f32,
    z: f32,
}

impl Tag {
    /// Empty if the console's own arithmetic overflowed to somewhere else.
    pub fn new(packed: u32, vertex: Precise) -> Self {
        // The console drops the fractions of view coordinates, which its
        // division magnifies up to twice, and more off-center when near.
        let tolerance = (4. + 1024. / vertex.z).min(16.);
        let near = |exact: f64, word: u32| (exact - f64::from(word as i16)).abs() <= tolerance;
        if !(near(vertex.x, packed) && near(vertex.y, packed >> 16)) {
            return Self::default();
        }
        Self {
            packed,
            x: vertex.x as f32,
            y: vertex.y as f32,
            z: vertex.z as f32,
        }
    }

    /// The word that this describes.
    pub fn packed(self) -> u32 {
        self.packed
    }

    /// The vertex, provided that `word` still is its packed form.
    pub fn vertex(self, word: u32) -> Option<Precise> {
        (self.z > 0. && self.packed == word).then(|| Precise {
            x: self.x.into(),
            y: self.y.into(),
            z: self.z.into(),
        })
    }
}

/// One copy of a word that could be a packed vertex.
#[derive(Clone, Copy, Debug)]
pub enum Move {
    /// MFC2 of data register `.0` to CPU register `.1`.
    FromGte(usize, usize),
    /// MTC2 of CPU register `.0` to data register `.1`.
    ToGte(usize, usize),
    /// LW from a physical address to a CPU register.
    Load(u32, usize),
    /// SW of a CPU register to a physical address.
    Store(usize, u32),
    /// LWC2 from a physical address to a data register.
    LoadGte(u32, usize),
    /// SWC2 of a data register to a physical address.
    StoreGte(usize, u32),
}

const RAM_WORDS: usize = 0x20_0000 / 4;
const SCRATCH_WORDS: usize = 1024 / 4;
const GP0: u32 = 0x1f80_1810;

/// Tags of every place that the console can keep a packed vertex.
#[derive(Clone)]
pub struct Tracker {
    // Main RAM followed by the scratchpad.
    memory: Box<[Tag]>,
    registers: [Tag; 32],
    // SXY0, SXY1 and SXY2.
    screen: [Tag; 3],
}

impl Default for Tracker {
    fn default() -> Self {
        Self {
            memory: vec![Tag::default(); RAM_WORDS + SCRATCH_WORDS].into(),
            registers: Default::default(),
            screen: Default::default(),
        }
    }
}

impl Tracker {
    /// Forget everything, such as when another machine state takes over.
    pub fn clear(&mut self) {
        self.memory.fill(Tag::default());
        self.registers = Default::default();
        self.screen = Default::default();
    }

    /// The GTE projected a vertex and pushed its screen FIFO.
    pub fn project(&mut self, tag: Tag) {
        self.screen = [self.screen[1], self.screen[2], tag];
    }

    /// Follow a copy. Returns the tag of a word that goes to the GPU.
    pub fn follow(&mut self, step: Move) -> Option<Tag> {
        match step {
            Move::FromGte(from, to) => self.registers[to & 31] = self.gte(from),
            Move::ToGte(from, to) => self.set_gte(to, self.registers[from & 31]),
            Move::Load(address, to) => self.registers[to & 31] = self.memory(address),
            Move::LoadGte(address, to) => self.set_gte(to, self.memory(address)),
            Move::Store(from, address) => return self.store(address, self.registers[from & 31]),
            Move::StoreGte(from, address) => return self.store(address, self.gte(from)),
        }
        None
    }

    /// The tag beside a word of RAM or scratchpad at a physical address.
    pub fn memory(&self, address: u32) -> Tag {
        slot(address).map_or(Tag::default(), |i| self.memory[i])
    }

    fn store(&mut self, address: u32, tag: Tag) -> Option<Tag> {
        if let Some(i) = slot(address) {
            self.memory[i] = tag;
        }
        (address == GP0).then_some(tag)
    }

    fn gte(&self, register: usize) -> Tag {
        match register {
            12..=14 => self.screen[register - 12],
            15 => self.screen[2],
            _ => Tag::default(),
        }
    }

    fn set_gte(&mut self, register: usize, tag: Tag) {
        match register {
            12..=14 => self.screen[register - 12] = tag,
            15 => self.project(tag),
            _ => {}
        }
    }
}

fn slot(address: u32) -> Option<usize> {
    let word = address as usize / 4;
    match address {
        0..=0x7f_ffff => Some(word % RAM_WORDS),
        0x1f80_0000..=0x1f80_03ff => Some(RAM_WORDS + word % SCRATCH_WORDS),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORD: u32 = 0x0012_0034;

    fn tag() -> Tag {
        let vertex = Precise {
            x: 52.25,
            y: 18.5,
            z: 900.,
        };
        Tag::new(WORD, vertex)
    }

    #[test]
    fn every_copy_path_from_the_screen_fifo_reaches_the_gpu() {
        for path in [
            vec![Move::StoreGte(14, GP0)],
            vec![Move::StoreGte(15, 0x1000), Move::Load(0x20_1000, 8)],
            vec![Move::FromGte(14, 8)],
            vec![Move::FromGte(15, 9), Move::Store(9, 0x1f80_0010)],
            vec![Move::StoreGte(14, 4), Move::LoadGte(4, 15)],
        ] {
            let mut tracker = Tracker::default();
            tracker.project(tag());
            let mut last = None;
            for &step in &path {
                last = tracker.follow(step);
            }
            let end = match *path.last().unwrap() {
                Move::FromGte(_, r) | Move::Load(_, r) => tracker.follow(Move::Store(r, GP0)),
                Move::Store(_, address) => Some(tracker.memory(address)),
                Move::LoadGte(_, r) => tracker.follow(Move::StoreGte(r, GP0)),
                _ => last,
            };
            assert_eq!(end, Some(tag()), "{path:?}");
        }
    }

    #[test]
    fn a_tag_only_vouches_for_the_word_it_was_made_for() {
        assert_eq!(tag().vertex(WORD).unwrap().x, 52.25);
        assert_eq!(tag().vertex(WORD + 1), None);
        assert_eq!(Tag::default().vertex(0), None);
        for x in [512., 1e30, f64::INFINITY, f64::NAN] {
            let vertex = tag().vertex(WORD).unwrap();
            assert_eq!(Tag::new(WORD, Precise { x, ..vertex }), Tag::default());
        }
    }

    #[test]
    fn the_screen_fifo_shifts_like_the_gte() {
        let mut tracker = Tracker::default();
        let tags = [1, 2, 3, 4].map(|packed| Tag { packed, ..tag() });
        for tag in tags {
            tracker.project(tag);
        }
        assert_eq!(
            [12, 13, 14, 15].map(|r| tracker.gte(r)),
            [tags[1], tags[2], tags[3], tags[3]]
        );
        // SXY2 replaces the tail, SXYP pushes.
        tracker.set_gte(14, tags[0]);
        tracker.set_gte(15, tags[1]);
        assert_eq!(tracker.screen, [tags[2], tags[0], tags[1]]);
        tracker.clear();
        assert_eq!(tracker.gte(14), Tag::default());
    }

    #[test]
    fn untracked_addresses_and_registers_carry_nothing() {
        let mut tracker = Tracker::default();
        tracker.project(tag());
        tracker.follow(Move::StoreGte(14, 0x1f00_0000));
        assert_eq!(tracker.memory(0x1f00_0000), Tag::default());
        tracker.follow(Move::FromGte(13, 8));
        tracker.follow(Move::FromGte(24, 9));
        assert_eq!(tracker.registers[8..10], [Tag::default(); 2]);
    }
}
