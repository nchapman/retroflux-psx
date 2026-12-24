//! Precise vertices for the words of the GP0 FIFO.
use super::Geometry;
use crate::precision::{Precise, Tag};
use std::collections::VecDeque;

/// Presentations, counting the one in progress, for which a projection can be
/// drawn. Games that miss frames or draw from a second buffer need a few.
const LIFETIME: u32 = 4;
const RECENT: usize = 1 << 16;
/// Relative depth difference between vertices that share a pixel, above which
/// recovering either one's depth would be a guess.
const SAME_DEPTH: f64 = 1. / 64.;

#[derive(Clone, Copy, Default)]
struct Projection {
    tag: Tag,
    // Zero is never current.
    expires: u32,
    ambiguous_until: u32,
}

/// A packed position and the vertex that it is known to be a copy of.
#[derive(Clone, Copy, Default)]
pub(in crate::gpu) struct Word {
    /// Unknown after a restore.
    packed: Option<u32>,
    vertex: Option<Precise>,
}

#[derive(Clone)]
pub(in crate::gpu) struct Vertices {
    /// For the next word to arrive.
    pub next: Tag,
    queue: VecDeque<Word>,
    // The command being issued, and the corners that a quad's first half
    // shares with its second.
    packet: [Word; 9],
    shared: [Option<Precise>; 2],
    // Projections by packed position. Empty without geometry correction.
    recent: Box<[Projection]>,
    frame: u32,
}

impl Vertices {
    /// Start with `queued` FIFO words whose origin is unknown.
    pub fn new(geometry: Geometry, queued: usize) -> Self {
        let recent = if geometry == Geometry::Console {
            0
        } else {
            RECENT
        };
        Self {
            next: Tag::default(),
            queue: vec![Word::default(); queued].into(),
            packet: Default::default(),
            shared: Default::default(),
            recent: vec![Projection::default(); recent].into(),
            frame: 0,
        }
    }

    pub fn push(&mut self, packed: u32) {
        let vertex = std::mem::take(&mut self.next).vertex(packed);
        self.queue.push_back(Word {
            packed: Some(packed),
            vertex,
        });
    }

    pub fn pop(&mut self, words: usize) {
        for (i, word) in self.queue.drain(..words).enumerate() {
            if let Some(slot) = self.packet.get_mut(i) {
                *slot = word;
            }
        }
    }

    pub fn next_frame(&mut self) {
        self.frame += 1;
    }

    /// Remember where the GTE projected a vertex.
    pub fn project(&mut self, tag: Tag) {
        let Some(vertex) = tag.vertex(tag.packed()) else {
            return;
        };
        let frame = self.frame;
        let Some(slot) = self.recent.get_mut(hash(tag.packed())) else {
            return;
        };
        let expires = frame + LIFETIME;
        let ambiguous_until = match slot.tag.vertex(tag.packed()) {
            Some(old) if slot.expires > frame => {
                if (old.z - vertex.z).abs() > SAME_DEPTH * vertex.z {
                    expires
                } else {
                    slot.ambiguous_until
                }
            }
            _ => 0,
        };
        *slot = Projection {
            tag,
            expires,
            ambiguous_until,
        };
    }

    /// Programs that repack coordinates lose the tag but not the position.
    /// Without its tag, a vertex that landed on a pixel with several depths
    /// has a position only.
    fn recover(&self, word: Word) -> Option<Precise> {
        word.vertex.or_else(|| {
            let packed = word.packed?;
            let recent = self.recent.get(hash(packed))?;
            let vertex = recent.tag.vertex(packed)?;
            (recent.expires > self.frame).then_some(Precise {
                z: if recent.ambiguous_until > self.frame {
                    0.
                } else {
                    vertex.z
                },
                ..vertex
            })
        })
    }

    /// The corners of a triangle, given where each position is in the current
    /// command. A quad's second half reuses two of the first half's.
    pub fn triangle(&mut self, words: [usize; 3], second: bool) -> [Option<Precise>; 3] {
        let corners = words.map(|word| self.packet[word]);
        // Some 2D vertex will always sit where a 3D one happened to land. Two
        // in one triangle are rarely a coincidence, and make an edge that
        // most of its neighbors move as well.
        let recovered = corners.map(|word| self.recover(word));
        let resolved = if second {
            // The halves must agree on their common edge.
            let [a, b] = self.shared;
            let c = if a.or(b).is_some() {
                recovered[2]
            } else {
                corners[2].vertex
            };
            [a, b, c]
        } else if recovered.iter().flatten().count() >= 2 {
            recovered
        } else {
            corners.map(|word| word.vertex)
        };
        self.shared = [resolved[1], resolved[2]];
        resolved
    }
}

fn hash(packed: u32) -> usize {
    (packed.wrapping_mul(0x9e37_79b1) >> 16) as usize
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

    fn projected(points: &[u32]) -> Vertices {
        let mut v = Vertices::new(Geometry::Precise, 0);
        for &point in points {
            v.project(tag(point, 100.));
        }
        v
    }

    #[test]
    fn repacked_vertices_are_recovered_for_whole_edges_only() {
        let untagged = [Tag::default(); 3];
        let all = POINTS.map(|p| tag(p, 100.).vertex(p));
        assert_eq!(draw(&mut projected(&POINTS), untagged), all);
        let edge = [all[0], all[1], None];
        assert_eq!(draw(&mut projected(&POINTS[..2]), untagged), edge);
        assert_eq!(draw(&mut projected(&POINTS[..1]), untagged), [None; 3]);
        // A tag counts on its own, and with recovered neighbors.
        let one = [tag(POINTS[0], 100.), Tag::default(), Tag::default()];
        assert_eq!(draw(&mut projected(&[]), one), [all[0], None, None]);
        assert_eq!(draw(&mut projected(&POINTS[1..]), one), all);
    }

    #[test]
    fn a_pixel_with_two_depths_recovers_a_position_only() {
        let mut v = projected(&POINTS);
        v.project(tag(POINTS[1], 900.));
        let [a, b, _] = draw(&mut v, [Tag::default(); 3]).map(Option::unwrap);
        assert_eq!((a.z, b.z), (100., 0.));
        assert_eq!(b.x, 72.25);
        // Its own tag still knows better.
        let [_, b, _] = draw(&mut v, POINTS.map(|p| tag(p, 100.))).map(Option::unwrap);
        assert_eq!(b.z, 100.);
    }

    #[test]
    fn ambiguity_ends_once_only_one_depth_remains() {
        let mut v = projected(&POINTS);
        v.project(tag(POINTS[1], 900.));
        let depth = |v: &mut Vertices| draw(v, [Tag::default(); 3])[1].unwrap().z;
        for _ in 0..LIFETIME {
            assert_eq!(depth(&mut v), 0.);
            v.next_frame();
            for point in POINTS {
                v.project(tag(point, 900.));
            }
        }
        assert_eq!(depth(&mut v), 900.);
    }

    #[test]
    fn halves_of_a_quad_agree_when_only_some_corners_are_recovered() {
        let fourth = 0x0060_0060;
        let words = [POINTS[0], POINTS[1], POINTS[2], fourth];
        for known in 0..16 {
            let points: Vec<_> = (0..4)
                .filter(|i| known >> i & 1 != 0)
                .map(|i| words[i])
                .collect();
            let mut v = projected(&points);
            let [_, b, c] = draw(&mut v, [Tag::default(); 3]);
            v.push(fourth);
            v.pop(1);
            let [again_b, again_c, _] = v.triangle([0; 3], true);
            assert_eq!([b, c], [again_b, again_c], "corners {known:04b}");
        }
    }

    #[test]
    fn projections_expire() {
        let mut v = projected(&POINTS);
        for _ in 1..LIFETIME {
            v.next_frame();
        }
        assert!(draw(&mut v, [Tag::default(); 3])[0].is_some());
        v.next_frame();
        assert_eq!(draw(&mut v, [Tag::default(); 3]), [None; 3]);
    }

    #[test]
    fn the_second_half_of_a_quad_shares_two_corners() {
        let mut v = projected(&[]);
        let [_, b, c] = draw(&mut v, POINTS.map(|p| tag(p, 100.)));
        v.next = tag(POINTS[0], 50.);
        v.push(POINTS[0]);
        v.pop(1);
        let d = tag(POINTS[0], 50.).vertex(POINTS[0]);
        assert_eq!(v.triangle([0, 0, 0], true), [b, c, d]);
    }
}
