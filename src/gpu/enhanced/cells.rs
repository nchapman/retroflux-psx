//! Which parts of native VRAM a renderer reads, and which have changed.
use super::prim::Texture;
use super::{Rect, unwrap};

/// 16x16 blocks of native VRAM, a bit per column in each row.
#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct Cells(pub [u64; 32]);

impl Cells {
    pub const ALL: Self = Self([u64::MAX; 32]);

    pub fn new(rect: Rect) -> Self {
        let mut cells = Self::default();
        for [x, y, w, h] in unwrap(rect) {
            let columns = (x + w - 1) / 16 - x / 16 + 1;
            let mask = (u64::MAX >> (64 - columns)) << (x / 16);
            for row in &mut cells.0[(y / 16) as usize..=((y + h - 1) / 16) as usize] {
                *row |= mask;
            }
        }
        cells
    }

    pub fn and(self, other: Self) -> Self {
        Self(std::array::from_fn(|i| self.0[i] & other.0[i]))
    }

    pub fn overlaps(self, other: Self) -> bool {
        self.and(other) != Self::default()
    }

    pub fn insert(&mut self, other: Self) {
        for (row, more) in self.0.iter_mut().zip(other.0) {
            *row |= more;
        }
    }
}

/// Every block of native VRAM that a texture can sample.
pub(super) fn texture_cells(t: &Texture) -> Cells {
    let [[u0, u1], [v0, v1]] = t.reach;
    let words = 2 - t.depth();
    let (x0, x1) = (u0 >> words, u1 >> words);
    let page = [(t.mode & 15) as i32 * 64, (t.mode & 16) as i32 * 16];
    Cells::new([page[0] + x0, page[1] + v0, x1 - x0 + 1, v1 - v0 + 1])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_cover_wrapped_rectangles() {
        let cells = Cells::new([1020, 500, 10, 20]);
        assert_eq!(cells.0[31], 1 << 63 | 1);
        assert_eq!(cells.0[0], 1 << 63 | 1);
        assert!(cells.0[1..31].iter().all(|&row| row == 0));
        assert!(Cells::new([0, 0, 1024, 512]).0 == [u64::MAX; 32]);
        assert!(Cells::new([16, 16, 16, 16]).0[1] == 2);
        assert!(!Cells::new([0, 0, 16, 16]).overlaps(Cells::new([16, 0, 16, 16])));
    }
}
