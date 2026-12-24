//! Precise vertices for the words of the GP0 FIFO.
use crate::precision::{Precise, Tag};
use std::collections::VecDeque;

#[derive(Clone)]
pub(in crate::gpu) struct Vertices {
    /// For the next word to arrive.
    pub next: Tag,
    queue: VecDeque<Option<Precise>>,
    // The command being issued, and the corners that a quad's first half
    // shares with its second.
    packet: [Option<Precise>; 9],
    shared: [Option<Precise>; 2],
    /// Whether every corner of the polygon is known so far.
    pub whole: bool,
}

impl Vertices {
    /// Start with `queued` FIFO words whose origin is unknown.
    pub fn new(queued: usize) -> Self {
        Self {
            next: Tag::default(),
            queue: vec![None; queued].into(),
            packet: Default::default(),
            shared: Default::default(),
            whole: false,
        }
    }

    pub fn push(&mut self, packed: u32) {
        let vertex = std::mem::take(&mut self.next).vertex(packed);
        self.queue.push_back(vertex);
    }

    pub fn pop(&mut self, words: usize) {
        for (i, word) in self.queue.drain(..words).enumerate() {
            if let Some(slot) = self.packet.get_mut(i) {
                *slot = word;
            }
        }
    }

    /// The corners of a triangle, given where each position is in the current
    /// command. A quad's second half reuses two of the first half's.
    pub fn triangle(&mut self, words: [usize; 3], second: bool) -> [Option<Precise>; 3] {
        let mut corners = words.map(|word| self.packet[word]);
        if second {
            corners[..2].copy_from_slice(&self.shared);
        }
        self.whole = (!second || self.whole) && corners.iter().all(Option::is_some);
        self.shared = [corners[1], corners[2]];
        corners
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const POINTS: [u32; 3] = [0x0010_0020, 0x0030_0048, 0x0050_0012];

    fn tag(packed: u32, z: f64) -> Tag {
        let vertex = Precise {
            x: f64::from(packed & 0xffff) + 0.25,
            y: f64::from(packed >> 16) + 0.75,
            z,
        };
        Tag::new(packed, vertex)
    }

    fn draw(v: &mut Vertices, tags: [Tag; 3]) -> [Option<Precise>; 3] {
        for (word, tag) in POINTS.into_iter().zip(tags) {
            v.next = tag;
            v.push(word);
        }
        v.pop(3);
        v.triangle([0, 1, 2], false)
    }

    #[test]
    fn corners_without_a_tag_of_their_own_stay_where_they_are() {
        let mut v = Vertices::new(0);
        let [a, _, c] = POINTS.map(|p| tag(p, 100.));
        let of = |i: usize, tag: Tag| tag.vertex(POINTS[i]);
        let mixed = draw(&mut v, [a, Tag::default(), c]);
        assert_eq!(mixed, [of(0, a), None, of(2, c)]);
        // Nor does a vertex that was drawn before lend its place.
        assert_eq!(draw(&mut v, [Tag::default(); 3]), [None; 3]);
        // A tag for another word says nothing.
        assert_eq!(draw(&mut v, [c, a, a]), [None; 3]);
    }

    #[test]
    fn the_second_half_of_a_quad_shares_two_corners() {
        let mut v = Vertices::new(0);
        let [_, b, c] = draw(&mut v, POINTS.map(|p| tag(p, 100.)));
        v.next = tag(POINTS[0], 50.);
        v.push(POINTS[0]);
        v.pop(1);
        let d = tag(POINTS[0], 50.).vertex(POINTS[0]);
        assert_eq!(v.triangle([0, 0, 0], true), [b, c, d]);
    }
}
