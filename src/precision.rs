//! Follows vertices from the GTE to the GPU without the console's rounding.
//!
//! The GTE rounds every projected vertex to whole pixels, which makes slow
//! motion wobble and scaled edges jump. This keeps the unrounded position and
//! depth beside each place a packed vertex can be copied to: registers, RAM
//! and the GPU's FIFO. Nothing here is visible to the guest, and a tag only
//! counts where the word beside it is still the vertex it was made for. Code
//! that computes coordinates loses the tag, and draws the console's own.
//!
//! The approach is PGXP's, by iCatButler (2016), as maintained in Beetle PSX
//! 0e58788 `pgxp/`; GPL-2.0-or-later, see NOTICE-Beetle. The copies followed
//! are those of its "memory only" mode, without its cache of positions, and
//! from its "memory + CPU" mode the moves between registers and the shifts and
//! masks that make room for flags.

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

// A coordinate that was not copied along with the other one.
const MISSING: f32 = f32::INFINITY;

// The bits of a packed vertex that the GPU reads.
const POSITION: u32 = 0x07ff_07ff;

/// A vertex as it left the GTE, or a lone coordinate in the low half of a
/// word. Zero depth marks an empty tag.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Tag {
    packed: u32,
    x: f32,
    y: f32,
    z: f32,
    /// How far the word is shifted left. Programs keep flags in the low bits.
    shift: u8,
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
            shift: 0,
        }
    }

    /// The vertex, provided that `word` still is its packed form.
    pub fn vertex(self, word: u32) -> Option<Precise> {
        let whole = self.z > 0. && self.shift == 0 && self.x != MISSING && self.y != MISSING;
        (whole && self.packed == word).then(|| Precise {
            x: self.x.into(),
            y: self.y.into(),
            z: self.z.into(),
        })
    }

    /// Whether `word` still holds what this describes.
    fn matches(self, word: u32) -> bool {
        self.packed == (word as i32 >> self.shift) as u32
    }

    /// After `word` is shifted left. Its sign has to survive.
    fn shifted(self, by: u32, word: u32) -> Self {
        let result = Self {
            shift: by as u8,
            ..self
        };
        if self.shift == 0 && result.matches(word << by) {
            result
        } else {
            Self::default()
        }
    }

    /// After a shifted word is shifted back, which drops any flags.
    fn unshifted(self, by: u32) -> Self {
        if u32::from(self.shift) == by {
            Self { shift: 0, ..self }
        } else {
            Self::default()
        }
    }

    /// After bits that the GPU ignores have changed.
    fn flagged(self, word: u32) -> Self {
        if self.shift == 0 {
            Self {
                packed: word,
                ..self
            }
        } else {
            Self::default()
        }
    }

    /// What remains when `value` is loaded from one half of the word.
    fn half(self, high: bool, value: u32) -> Self {
        let (from, x) = if high {
            (self.packed >> 16, self.y)
        } else {
            (self.packed, self.x)
        };
        if self.z > 0. && self.shift == 0 && x != MISSING && same_half(from, value) {
            Self {
                packed: value,
                x,
                y: MISSING,
                z: self.z,
                shift: 0,
            }
        } else {
            Self::default()
        }
    }

    /// Replace one half of the word by the low half of `value`.
    fn with_half(mut self, high: bool, from: Self, value: u32) -> Self {
        let from = from.half(false, value);
        // Halves of different vertices make a corner whose depth is unknown.
        let related = from.z <= 0. || from.z == self.z;
        if self.z <= 0. || self.shift != 0 || !related {
            (self.x, self.y, self.shift) = (MISSING, MISSING, 0);
        }
        let x = if from.z > 0. {
            self.z = from.z;
            from.x
        } else {
            MISSING
        };
        if high {
            self.y = x;
            self.packed = (self.packed & 0xffff) | (value << 16);
        } else {
            self.x = x;
            self.packed = (self.packed & !0xffff) | (value & 0xffff);
        }
        self
    }
}

fn same_half(a: u32, b: u32) -> bool {
    a as u16 == b as u16
}

/// A CPU register as an instruction reads it.
#[derive(Clone, Copy, Debug)]
pub struct Source {
    /// Its number.
    pub register: usize,
    /// What the instruction sees in it.
    pub value: u32,
    /// The previous instruction loads this register, so `value` is still
    /// what it held before.
    pub loading: bool,
}

/// One copy of a word that could be a packed vertex, or of a half that could
/// be a coordinate.
#[derive(Clone, Copy, Debug)]
pub enum Move {
    /// MFC2 of data register `.0` to CPU register `.1`.
    FromGte(usize, usize),
    /// MTC2 of CPU register `.0` to data register `.1`.
    ToGte(Source, usize),
    /// Whole word from a physical address to a CPU register.
    Load(u32, usize),
    /// LH or LHU from a physical address to a CPU register, and the result.
    LoadHalf(u32, usize, u32),
    /// Any other load to a CPU register.
    LoadOther(usize),
    /// The load in progress to a CPU register never arrives, because the
    /// current instruction loads the same one.
    Cancel(usize),
    /// Whole word of a CPU register to a physical address.
    Store(Source, u32),
    /// SH of a CPU register to a physical address.
    StoreHalf(Source, u32),
    /// Any other store to a physical address.
    StoreOther(u32),
    /// Move from CPU register `.0` to `.1`.
    Copy(Source, usize),
    /// AND of two CPU registers into a third.
    And(Source, Source, usize),
    /// OR of two CPU registers into a third.
    Or(Source, Source, usize),
    /// SLL of CPU register `.0` into `.1` by `.2` bits.
    ShiftLeft(Source, usize, u32),
    /// SRA of CPU register `.0` into `.1` by `.2` bits.
    ShiftRight(Source, usize, u32),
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
    // Which of those are not empty. Most copies are of other things, and
    // stay clear of the large table.
    tagged: Box<[u64]>,
    registers: [Tag; 32],
    // The same for registers, by bit.
    held: u32,
    // The register that was loaded last, if it held anything before. An
    // instruction in the load's delay slot still sees that.
    delayed: Option<(usize, Tag)>,
    // SXY0, SXY1 and SXY2.
    screen: [Tag; 3],
}

impl Default for Tracker {
    fn default() -> Self {
        Self {
            memory: vec![Tag::default(); RAM_WORDS + SCRATCH_WORDS].into(),
            tagged: vec![0; (RAM_WORDS + SCRATCH_WORDS).div_ceil(64)].into(),
            registers: Default::default(),
            held: 0,
            delayed: Default::default(),
            screen: Default::default(),
        }
    }
}

impl Tracker {
    /// Forget everything, such as when another machine state takes over.
    pub fn clear(&mut self) {
        self.tagged.fill(0);
        self.held = 0;
        self.delayed = None;
        self.screen = Default::default();
    }

    /// The GTE projected a vertex and pushed its screen FIFO.
    pub fn project(&mut self, tag: Tag) {
        self.screen = [self.screen[1], self.screen[2], tag];
    }

    /// Follow a copy. Returns the tag of a word that goes to the GPU.
    // Inlined, so that each instruction is left with one of these checks.
    #[inline(always)]
    pub fn follow(&mut self, step: Move) -> Option<Tag> {
        // Nearly all of them are of other things.
        match step {
            Move::Load(address, to) | Move::LoadHalf(address, to, _) if !self.tagged(address) => {
                self.load(to, Tag::default());
                None
            }
            Move::LoadOther(to) => {
                self.load(to, Tag::default());
                None
            }
            Move::Cancel(to) => {
                let before = self.delayed.take().filter(|(r, _)| *r == to & 31);
                self.set(to, before.map_or_else(Tag::default, |(_, tag)| tag));
                None
            }
            Move::StoreOther(address) => self.store(address, Tag::default()),
            Move::Store(from, address) if address != GP0 && !self.holds(from) => {
                self.store(address, Tag::default())
            }
            Move::StoreHalf(from, address) if !self.holds(from) && !self.tagged(address) => None,
            Move::Copy(from, to)
            | Move::ShiftLeft(from, to, ..)
            | Move::ShiftRight(from, to, ..)
                if !self.holds(from) =>
            {
                self.set(to, Tag::default());
                None
            }
            Move::And(a, b, to) | Move::Or(a, b, to) if !self.holds(a) && !self.holds(b) => {
                self.set(to, Tag::default());
                None
            }
            _ => self.follow_vertex(step),
        }
    }

    #[inline(never)]
    fn follow_vertex(&mut self, step: Move) -> Option<Tag> {
        match step {
            Move::FromGte(from, to) => self.load(to, self.gte(from)),
            Move::ToGte(from, to) => self.set_gte(to, self.register(from)),
            Move::Load(address, to) => self.load(to, self.memory(address)),
            Move::LoadHalf(address, to, value) => {
                self.load(to, self.memory(address).half(address & 2 != 0, value));
            }
            Move::LoadGte(address, to) => self.set_gte(to, self.memory(address)),
            Move::Store(from, address) => return self.store(address, self.register(from)),
            Move::StoreHalf(from, address) => {
                let value = from.value;
                let from = self.register(from);
                let high = address & 2 != 0;
                self.store(address, self.memory(address).with_half(high, from, value));
            }
            Move::Copy(from, to) => self.set(to, self.register(from)),
            Move::And(a, b, to) => {
                let keeps = |mask: Source| mask.value & POSITION == POSITION;
                self.set(to, self.masked(a, b, keeps, a.value & b.value));
            }
            Move::Or(a, b, to) => {
                let keeps = |mask: Source| mask.value & POSITION == 0;
                self.set(to, self.masked(a, b, keeps, a.value | b.value));
            }
            Move::ShiftLeft(from, to, by) => {
                self.set(to, self.register(from).shifted(by, from.value));
            }
            Move::ShiftRight(from, to, by) => {
                self.set(to, self.register(from).unshifted(by));
            }
            Move::LoadOther(_) | Move::Cancel(_) | Move::StoreOther(_) => {}
            Move::StoreGte(from, address) => return self.store(address, self.gte(from)),
        }
        None
    }

    /// The tag beside a word of RAM or scratchpad at a physical address.
    pub fn memory(&self, address: u32) -> Tag {
        match slot(address) {
            Some(i) if self.tagged(address) => self.memory[i],
            _ => Tag::default(),
        }
    }

    /// Something other than the CPU wrote a word at a physical address.
    #[inline]
    pub fn overwrite(&mut self, address: u32) {
        self.store(address, Tag::default());
    }

    #[inline]
    fn tagged(&self, address: u32) -> bool {
        slot(address).is_some_and(|i| self.tagged[i / 64] >> (i % 64) & 1 != 0)
    }

    // Programs keep flags in the bits of a vertex that the GPU ignores. A mask
    // that `keeps` the others leaves it the same vertex.
    fn masked(&self, a: Source, b: Source, keeps: impl Fn(Source) -> bool, word: u32) -> Tag {
        // Below a shifted vertex, there is room for any flags.
        for tag in [self.register(a), self.register(b)] {
            if tag.shift != 0 && tag.matches(word) {
                return tag;
            }
        }
        let from = match (keeps(a), keeps(b)) {
            (_, true) if self.holds(a) => a,
            (true, _) => b,
            _ => return Tag::default(),
        };
        let tag = self.register(from);
        if from.value == word {
            tag
        } else {
            tag.flagged(word)
        }
    }

    /// Whether the source could have a tag.
    #[inline]
    fn holds(&self, from: Source) -> bool {
        if from.loading {
            self.delayed.is_some_and(|(r, _)| r == from.register)
        } else {
            self.held >> (from.register & 31) & 1 != 0
        }
    }

    /// Register zero never holds anything.
    #[inline]
    fn set(&mut self, register: usize, tag: Tag) {
        let register = register & 31;
        let bit = (1 << register) & !1;
        if tag.z > 0. {
            self.registers[register] = tag;
            self.held |= bit;
        } else {
            self.held &= !bit;
        }
    }

    #[inline]
    fn load(&mut self, register: usize, tag: Tag) {
        let register = register & 31;
        let held = self.held >> register & 1 != 0;
        self.delayed = held.then(|| (register, self.registers[register]));
        self.set(register, tag);
    }

    fn register(&self, from: Source) -> Tag {
        let tag = match self.delayed {
            _ if !self.holds(from) => return Tag::default(),
            Some((_, before)) if from.loading => before,
            _ => self.registers[from.register & 31],
        };
        if tag.matches(from.value) {
            tag
        } else {
            Tag::default()
        }
    }

    #[inline]
    fn store(&mut self, address: u32, tag: Tag) -> Option<Tag> {
        if let Some(i) = slot(address) {
            let bit = 1 << (i % 64);
            if tag.z > 0. {
                self.memory[i] = tag;
                self.tagged[i / 64] |= bit;
            } else {
                self.tagged[i / 64] &= !bit;
            }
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

#[inline]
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

    fn cpu(register: usize, value: u32) -> Source {
        Source {
            register,
            value,
            loading: false,
        }
    }

    fn before_load(register: usize, value: u32) -> Source {
        Source {
            loading: true,
            ..cpu(register, value)
        }
    }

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
            vec![Move::FromGte(15, 9), Move::Store(cpu(9, WORD), 0x1f80_0010)],
            vec![Move::FromGte(14, 8), Move::Copy(cpu(8, WORD), 9)],
            vec![Move::FromGte(14, 8), Move::ToGte(cpu(8, WORD), 14)],
            vec![Move::StoreGte(14, 4), Move::LoadGte(4, 15)],
        ] {
            let mut tracker = Tracker::default();
            tracker.project(tag());
            let mut last = None;
            for &step in &path {
                last = tracker.follow(step);
            }
            let end = match *path.last().unwrap() {
                Move::FromGte(_, r) | Move::Load(_, r) | Move::Copy(_, r) => {
                    tracker.follow(Move::Store(cpu(r, WORD), GP0))
                }
                Move::Store(_, address) => Some(tracker.memory(address)),
                Move::LoadGte(_, r) | Move::ToGte(_, r) => tracker.follow(Move::StoreGte(r, GP0)),
                _ => last,
            };
            assert_eq!(end, Some(tag()), "{path:?}");
        }
    }

    #[test]
    fn coordinates_can_be_copied_one_by_one() {
        let (x, y) = (WORD & 0xffff, WORD >> 16);
        for order in [[0, 2], [2, 0]] {
            let mut tracker = Tracker::default();
            tracker.project(tag());
            tracker.follow(Move::StoreGte(14, 0x1000));
            for offset in order {
                let value = if offset == 0 { x } else { y };
                assert_eq!(tracker.memory(0x2000).vertex(WORD), None);
                tracker.follow(Move::LoadHalf(0x1000 + offset, 8, value));
                tracker.follow(Move::StoreHalf(cpu(8, value), 0x2000 + offset));
            }
            assert_eq!(tracker.memory(0x2000), tag());
            // X straight from the packed word, then a Y computed elsewhere.
            tracker.follow(Move::Load(0x1000, 8));
            tracker.follow(Move::StoreHalf(cpu(8, WORD), 0x2000));
            assert_eq!(tracker.memory(0x2000), tag());
            tracker.follow(Move::StoreHalf(cpu(9, y), 0x2002));
            assert_eq!(tracker.memory(0x2000).vertex(WORD), None);
        }
    }

    #[test]
    fn a_vertex_survives_flags_below_it() {
        // Negative coordinates, which only an arithmetic shift restores.
        let word = 0xfff0_fff8;
        let vertex = Precise {
            x: -7.5,
            y: -15.75,
            z: 900.,
        };
        let tag = Tag::new(word, vertex);
        let back = |flagged: u32, by: u32| {
            let mut tracker = Tracker::default();
            tracker.project(tag);
            tracker.follow(Move::FromGte(14, 8));
            tracker.follow(Move::ShiftLeft(cpu(8, word), 9, 5));
            tracker.follow(Move::Store(cpu(9, flagged), 0x1000));
            assert_eq!(tracker.memory(0x1000).vertex(word), None);
            tracker.follow(Move::Load(0x1000, 9));
            tracker.follow(Move::ShiftRight(cpu(9, flagged), 9, by));
            let value = (flagged as i32 >> by) as u32;
            tracker
                .follow(Move::Store(cpu(9, value), GP0))
                .unwrap()
                .vertex(value)
        };
        for flags in [0, 1, 31] {
            assert_eq!(back((word << 5) | flags, 5), Some(vertex));
        }
        assert_eq!(back(word << 5, 4), None);
        assert_eq!(back((word << 5) + 32, 5), None);
        // Bits that fell off the top are gone for good.
        assert_eq!(tag.shifted(15, word), Tag::default());
    }

    #[test]
    fn a_shifted_vertex_survives_flags_from_a_register() {
        let shifted = WORD << 5;
        let mut tracker = Tracker::default();
        tracker.project(tag());
        tracker.follow(Move::FromGte(14, 8));
        tracker.follow(Move::ShiftLeft(cpu(8, WORD), 8, 5));
        tracker.follow(Move::Or(cpu(8, shifted), cpu(9, 0x13), 8));
        tracker.follow(Move::And(cpu(9, !0x12), cpu(8, shifted | 0x13), 10));
        let mut stored = |register, value, word| {
            tracker.follow(Move::ShiftRight(cpu(register, value), 11, 5));
            let tag = tracker.follow(Move::Store(cpu(11, word), GP0)).unwrap();
            tag.vertex(word)
        };
        assert_eq!(stored(8, shifted | 0x13, WORD), tag().vertex(WORD));
        assert_eq!(stored(10, shifted | 1, WORD), tag().vertex(WORD));
        // Flags that reach into the vertex change it.
        tracker.follow(Move::Or(cpu(8, shifted | 0x13), cpu(9, 0x20), 8));
        let word = WORD | 1;
        tracker.follow(Move::ShiftRight(cpu(8, word << 5 | 0x13), 11, 5));
        let stored = tracker.follow(Move::Store(cpu(11, word), GP0));
        assert_eq!(stored, Some(Tag::default()));
    }

    #[test]
    fn a_vertex_survives_flags_in_bits_the_gpu_ignores() {
        const FLAGS: u32 = 0x4000_4000;
        let vertex = tag().vertex(WORD);
        let combine = |step: fn(Source, Source, usize) -> Move, a: u32, b: u32, word: u32| {
            let mut tracker = Tracker::default();
            tracker.project(tag());
            tracker.follow(Move::FromGte(14, 8));
            tracker.follow(step(cpu(8, a), cpu(9, b), 10));
            let left = tracker.follow(Move::Store(cpu(10, word), GP0)).unwrap();
            tracker.follow(step(cpu(9, b), cpu(8, a), 10));
            let right = tracker.follow(Move::Store(cpu(10, word), GP0)).unwrap();
            assert_eq!(left, right);
            left.vertex(word)
        };
        assert_eq!(combine(Move::Or, WORD, FLAGS, WORD | FLAGS), vertex);
        assert_eq!(combine(Move::Or, WORD, 0, WORD), vertex);
        assert_eq!(combine(Move::And, WORD, !FLAGS, WORD & !FLAGS), vertex);
        // Masks that could move the vertex, even if they do not move this one.
        for mask in [1, 0x400, 1 << 16, 0x400 << 16] {
            assert_eq!(combine(Move::Or, WORD, mask, WORD | mask), None);
            assert_eq!(combine(Move::And, WORD, !mask, WORD & !mask), None);
        }
        // The register has changed since.
        let other = WORD + 1;
        assert_eq!(combine(Move::Or, other, FLAGS, other | FLAGS), None);
    }

    #[test]
    fn a_coordinate_is_not_a_vertex() {
        let mut tracker = Tracker::default();
        let vertex = tag().vertex(WORD).unwrap();
        // With Y zero, X alone looks like the whole word.
        let word = WORD & 0xffff;
        let level = Tag::new(word, Precise { y: 0.5, ..vertex });
        tracker.project(level);
        tracker.follow(Move::StoreGte(14, 0x1000));
        tracker.follow(Move::LoadHalf(0x1000, 8, word));
        tracker.follow(Move::Store(cpu(8, word), 0x2000));
        assert_eq!(tracker.memory(0x2000).vertex(word), None);
        tracker.follow(Move::StoreHalf(cpu(8, word), 0x3000));
        assert_eq!(tracker.memory(0x3000).vertex(word), None);
        // Loading a changed coordinate carries nothing.
        tracker.follow(Move::LoadHalf(0x1000, 8, word + 1));
        tracker.follow(Move::StoreHalf(cpu(8, word + 1), 0x4000));
        assert_eq!(tracker.memory(0x4000), Tag::default());
    }

    #[test]
    fn only_the_instruction_after_a_load_copies_the_previous_vertex() {
        // The same pixel, so the word cannot tell the two apart.
        let old = tag();
        let new = Tag { x: 52.5, ..old };
        let mut tracker = Tracker::default();
        tracker.project(old);
        tracker.follow(Move::FromGte(14, 8));
        tracker.project(new);
        tracker.follow(Move::FromGte(14, 8));
        let store = |tracker: &mut Tracker, from| tracker.follow(Move::Store(from, GP0)).unwrap();
        assert_eq!(store(&mut tracker, before_load(8, WORD)), old);
        assert_eq!(store(&mut tracker, cpu(8, WORD)), new);
        // An unknown word stays unknown, even if it looks like the old one.
        tracker.follow(Move::Load(0x1000, 8));
        assert_eq!(store(&mut tracker, before_load(8, WORD)), new);
        assert_eq!(store(&mut tracker, cpu(8, WORD)), Tag::default());
        assert_eq!(store(&mut tracker, before_load(9, WORD)), Tag::default());
    }

    #[test]
    fn a_canceled_load_leaves_the_vertex_from_before_it() {
        // The same pixel, so the word cannot tell them apart.
        let old = tag();
        let new = Tag { x: 52.5, ..old };
        for before in [old, Tag::default()] {
            let mut tracker = Tracker::default();
            tracker.project(before);
            tracker.follow(Move::FromGte(14, 8));
            tracker.project(new);
            tracker.follow(Move::FromGte(14, 8));
            tracker.follow(Move::Cancel(8));
            tracker.follow(Move::Load(0x1000, 8));
            let stored = tracker.follow(Move::Store(before_load(8, WORD), GP0));
            assert_eq!(stored, Some(before));
        }
    }

    #[test]
    fn halves_of_different_vertices_do_not_make_one() {
        let near = tag();
        let far = Tag { z: 400., ..near };
        let store = |tracker: &mut Tracker, tag, high| {
            tracker.project(tag);
            tracker.follow(Move::StoreGte(14, 0x1000));
            let value = if high { WORD >> 16 } else { WORD & 0xffff };
            tracker.follow(Move::LoadHalf(0x1000 | u32::from(high) << 1, 8, value));
            tracker.follow(Move::StoreHalf(
                cpu(8, value),
                0x2000 | u32::from(high) << 1,
            ));
        };
        let mut tracker = Tracker::default();
        store(&mut tracker, near, false);
        store(&mut tracker, far, true);
        assert_eq!(tracker.memory(0x2000).vertex(WORD), None);
        // Both halves of the next one replace whatever was there.
        store(&mut tracker, far, false);
        assert_eq!(tracker.memory(0x2000).vertex(WORD), far.vertex(WORD));
    }

    #[test]
    fn a_move_after_a_load_replaces_what_was_loaded() {
        let mut tracker = Tracker::default();
        tracker.project(tag());
        tracker.follow(Move::FromGte(14, 8));
        tracker.follow(Move::Load(0x1000, 9));
        tracker.follow(Move::Copy(cpu(8, WORD), 9));
        let stored = tracker.follow(Move::Store(cpu(9, WORD), GP0));
        assert_eq!(stored, Some(tag()));
    }

    #[test]
    fn other_loads_and_stores_leave_no_vertex_behind() {
        let mut tracker = Tracker::default();
        tracker.project(tag());
        tracker.follow(Move::FromGte(14, 8));
        tracker.follow(Move::LoadOther(8));
        let stored = tracker.follow(Move::Store(cpu(8, WORD), GP0));
        assert_eq!(stored, Some(Tag::default()));
        for address in [0x1000, 0x1f80_0010] {
            tracker.follow(Move::StoreGte(14, address));
            assert_eq!(tracker.memory(address), tag());
            tracker.follow(Move::StoreOther(address + 1));
            assert_eq!(tracker.memory(address), Tag::default());
            tracker.follow(Move::StoreGte(14, address));
            tracker.overwrite(address);
            assert_eq!(tracker.memory(address), Tag::default());
        }
    }

    #[test]
    fn register_zero_never_holds_a_vertex() {
        let origin = Tag { packed: 0, ..tag() };
        let mut tracker = Tracker::default();
        tracker.project(origin);
        tracker.follow(Move::FromGte(14, 0));
        for from in [cpu(0, 0), before_load(0, 0)] {
            let stored = tracker.follow(Move::Store(from, GP0));
            assert_eq!(stored, Some(Tag::default()));
        }
    }

    #[test]
    fn clearing_forgets_every_place() {
        let mut tracker = Tracker::default();
        tracker.project(tag());
        tracker.follow(Move::StoreGte(14, 0x1000));
        tracker.follow(Move::FromGte(14, 8));
        tracker.follow(Move::FromGte(14, 8));
        tracker.clear();
        assert_eq!(tracker.memory(0x1000), Tag::default());
        for from in [cpu(8, WORD), before_load(8, WORD)] {
            let stored = tracker.follow(Move::Store(from, GP0));
            assert_eq!(stored, Some(Tag::default()));
        }
        let stored = tracker.follow(Move::StoreGte(14, GP0));
        assert_eq!(stored, Some(Tag::default()));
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
