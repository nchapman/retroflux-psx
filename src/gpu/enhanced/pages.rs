//! Texture pages with their palettes applied, for GPUs to sample directly.
//!
//! Decoding a texel anew for every pixel that shows it is most of the work on
//! a small GPU, yet games rarely change their textures. So each combination of
//! page, depth, window and palette gets a layer of an array texture, and only
//! the blocks that draws can reach are decoded.
use super::cells::Cells;
use super::prim::Texture;
use super::{Rect, Source};
use std::collections::HashMap;

/// Edge of a page in texels.
pub(super) const PAGE: usize = 256;
/// Every OpenGL ES 3.0 device has this many layers.
pub(super) const LAYERS: usize = 256;
/// A layer of opaque white, for draws without a texture.
pub(super) const WHITE: u16 = 0;
/// Edge of a block in texels.
const BLOCK: usize = 32;
const BLOCKS: usize = PAGE / BLOCK;
const _: () = assert!(BLOCKS * BLOCKS == u64::BITS as usize);

/// Page and depth, window, and a number for the palette's colors.
type Key = (u32, u32, u64);

struct Layer {
    key: Key,
    colors: Vec<u16>,
    /// When each block was decoded, or 0.
    decoded: [u64; BLOCKS * BLOCKS],
    /// A bit for each decoded block with texels that are not to be drawn.
    holes: u64,
    /// The last batch that samples it.
    used: u64,
}

/// Decoded texels to write to a layer, before the draws of a batch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Upload {
    pub layer: u16,
    /// Left, top, width, height in texels.
    pub area: [usize; 4],
    /// The first of its pixels, which are in rows.
    pub start: usize,
}

/// What a batch writes to the layers.
#[derive(Default)]
pub(super) struct Uploads {
    pub list: Vec<Upload>,
    pub pixels: Vec<u16>,
}

impl Uploads {
    pub fn clear(&mut self) {
        self.list.clear();
        self.pixels.clear();
    }
}

pub(super) struct Pages {
    layers: Vec<Layer>,
    index: HashMap<Key, u16>,
    /// When each cell of native VRAM last changed.
    changed: Vec<u64>,
    /// Every draw advances this, which 32 bits would not last a day.
    now: u64,
    /// The palette of the last draw, its number, and its colors for the GPU.
    palette: Vec<u16>,
    number: u64,
    colors: Vec<u16>,
}

/// Red, green, blue and mask from the highest bit, as in `5_5_5_1`.
pub(super) fn rgba5551(pixel: u16) -> u16 {
    (pixel & 0x1f) << 11 | (pixel & 0x3e0) << 1 | (pixel >> 9) & 0x3e | pixel >> 15
}

fn number(colors: &[u16]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325 ^ colors.len() as u64;
    for four in colors.as_chunks::<4>().0 {
        let word = four
            .iter()
            .fold(0, |word, &color| word << 16 | u64::from(color));
        hash = (hash ^ word).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        hash ^= hash >> 29;
    }
    hash
}

impl Pages {
    pub fn new() -> Self {
        let white = Layer {
            key: (u32::MAX, 0, 0),
            colors: Vec::new(),
            decoded: [0; BLOCKS * BLOCKS],
            holes: 0,
            used: u64::MAX,
        };
        Self {
            layers: vec![white],
            index: HashMap::new(),
            changed: vec![1; 32 * 64],
            now: 1,
            palette: Vec::new(),
            number: 0,
            colors: Vec::new(),
        }
    }

    /// Native pixels are about to change, or have.
    pub fn touch(&mut self, rect: Rect) {
        self.now += 1;
        for (row, mut mask) in Cells::new(rect).0.into_iter().enumerate() {
            while mask != 0 {
                self.changed[64 * row + mask.trailing_zeros() as usize] = self.now;
                mask &= mask - 1;
            }
        }
    }

    /// The layer that holds what this texture can sample now, and whether all
    /// of that is to be drawn. `batch` is the number of the one being recorded,
    /// whose uploads all precede its draws.
    /// Returns nothing if its draws need every layer already.
    pub fn find(
        &mut self,
        texture: &Texture,
        source: Source<'_>,
        batch: u64,
        uploads: &mut Uploads,
    ) -> Option<(u16, bool)> {
        let depth = texture.depth();
        self.latch(&source.palette[..[16, 256, 0][depth as usize]]);
        let window = texture.window & 0xf_ffff;
        let key = (texture.mode & 0x1f | depth << 7, window, self.number);
        let known = self.index.get(&key).copied();
        // Do not trust the number alone.
        let known = known.filter(|&n| self.layers[n as usize].colors == self.colors);
        let mut layer = match known {
            Some(layer) => layer,
            None => self.assign(key, batch)?,
        };
        let page = Page::new(key);
        let blocks = blocks(texture);
        let stale = |pages: &Self, layer: u16, block: usize| {
            pages.layers[layer as usize].decoded[block] < page.changed(pages, block)
        };
        let holds = &self.layers[layer as usize];
        let conflict = holds.used == batch
            && blocks
                .clone()
                .any(|block| holds.decoded[block] != 0 && stale(self, layer, block));
        if conflict {
            // Earlier draws of this batch need the texels as they were.
            layer = self.assign(key, batch)?;
        }
        self.layers[layer as usize].used = batch;
        let mut reached = 0;
        for block in blocks {
            reached |= 1 << block;
            if stale(self, layer, block) {
                let start = uploads.pixels.len();
                page.decode(block, source.vram, &self.colors, layer, uploads);
                let hole = uploads.pixels[start..].contains(&0);
                let layer = &mut self.layers[layer as usize];
                layer.decoded[block] = self.now;
                layer.holes = layer.holes & !(1 << block) | u64::from(hole) << block;
            }
        }
        Some((layer, self.layers[layer as usize].holes & reached == 0))
    }

    /// Remember a draw's palette. Consecutive ones mostly share it.
    fn latch(&mut self, palette: &[u16]) {
        if self.palette != palette || self.number == 0 {
            self.palette.clear();
            self.palette.extend_from_slice(palette);
            self.number = number(palette).max(1);
            self.colors.clear();
            self.colors.extend(palette.iter().map(|&p| rgba5551(p)));
        }
    }

    /// Give a key a layer without contents.
    fn assign(&mut self, key: Key, batch: u64) -> Option<u16> {
        let n = if self.layers.len() < LAYERS {
            self.layers.push(Layer {
                key,
                colors: Vec::new(),
                decoded: [0; BLOCKS * BLOCKS],
                holes: 0,
                used: 0,
            });
            self.layers.len() - 1
        } else {
            let oldest = |&n: &usize| self.layers[n].used;
            let n = (0..LAYERS).min_by_key(oldest)?;
            if self.layers[n].used >= batch {
                return None;
            }
            n
        };
        let old = self.layers[n].key;
        if self.index.get(&old) == Some(&(n as u16)) {
            self.index.remove(&old);
        }
        let layer = &mut self.layers[n];
        layer.key = key;
        layer.colors.clone_from(&self.colors);
        layer.decoded.fill(0);
        self.index.insert(key, n as u16);
        Some(n as u16)
    }
}

/// Every block that a texture can sample, in rows.
fn blocks(texture: &Texture) -> impl Iterator<Item = usize> + Clone + use<> {
    let [[u0, u1], [v0, v1]] = texture.reach.map(|r| r.map(|t| t as usize / BLOCK));
    (v0..=v1).flat_map(move |v| (u0..=u1).map(move |u| v * BLOCKS + u))
}

/// Where a page is in native VRAM and how to read it.
struct Page {
    x: usize,
    y: usize,
    depth: u32,
    window: u32,
}

impl Page {
    fn new((mode, window, _): Key) -> Self {
        Self {
            x: (mode as usize & 15) * 64,
            y: (mode as usize & 16) * 16,
            depth: mode >> 7,
            window,
        }
    }

    /// When any pixel of a block last changed.
    fn changed(&self, pages: &Pages, block: usize) -> u64 {
        let texels = 2 - self.depth;
        // A window rearranges the page: be content with all of it.
        let [left, top, side] = if self.window == 0 {
            [block % BLOCKS * BLOCK, block / BLOCKS * BLOCK, BLOCK]
        } else {
            [0, 0, PAGE]
        };
        let (first, last) = (left >> texels, (left + side - 1) >> texels);
        let mut newest = 0;
        for row in (self.y + top) / 16..=(self.y + top + side - 1) / 16 {
            for column in (self.x + first) / 16..=(self.x + last) / 16 {
                newest = newest.max(pages.changed[64 * row + (column & 63)]);
            }
        }
        newest
    }

    fn decode(
        &self,
        block: usize,
        vram: &[u16],
        colors: &[u16],
        layer: u16,
        uploads: &mut Uploads,
    ) {
        let [left, top] = [block % BLOCKS, block / BLOCKS].map(|v| v * BLOCK);
        uploads.list.push(Upload {
            layer,
            area: [left, top, BLOCK, BLOCK],
            start: uploads.pixels.len(),
        });
        let [mask_x, mask_y, at_x, at_y] =
            [0, 5, 10, 15].map(|bit| (self.window as usize >> bit & 31) * 8);
        let texels = 2 - self.depth;
        for v in top..top + BLOCK {
            let v = v & !mask_y | at_y & mask_y;
            let row = &vram[(self.y + v) * 1024..][..1024];
            let word = |u: usize| row[(self.x + (u >> texels)) & 1023];
            let columns = left..left + BLOCK;
            if self.window != 0 {
                uploads.pixels.extend(columns.map(|u| {
                    let u = u & !mask_x | at_x & mask_x;
                    match self.depth {
                        0 => colors[usize::from(word(u) >> (4 * (u & 3)) & 15)],
                        1 => colors[usize::from(word(u) >> (8 * (u & 1)) & 255)],
                        _ => rgba5551(word(u)),
                    }
                }));
                continue;
            }
            match self.depth {
                0 => uploads.pixels.extend(columns.step_by(4).flat_map(|u| {
                    let word = word(u);
                    [0, 4, 8, 12].map(|bit| colors[usize::from(word >> bit & 15)])
                })),
                1 => uploads.pixels.extend(columns.step_by(2).flat_map(|u| {
                    let word = word(u);
                    [0, 8].map(|bit| colors[usize::from(word >> bit & 255)])
                })),
                _ => uploads.pixels.extend(columns.map(|u| rgba5551(word(u)))),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_texture_is_solid_until_a_block_that_it_reaches_has_a_transparent_texel() {
        let mut pages = Pages::new();
        let mut vram = vec![0x7fff; 1024 * 512];
        let texture = |right: u8| Texture {
            mode: 2 << 7,
            window: 0,
            raw: true,
            perspective: None,
            reach: [[0, right.into()], [0, 31]],
        };
        let solid = |pages: &mut Pages, vram: &[u16], right, batch| {
            let palette = &[0; 256];
            let source = Source { vram, palette };
            let mut uploads = Uploads::default();
            let found = pages.find(&texture(right), source, batch, &mut uploads);
            found.unwrap().1
        };
        assert!(solid(&mut pages, &vram, 63, 1));

        // In the second block.
        vram[40] = 0;
        pages.touch([40, 0, 1, 1]);
        assert!(solid(&mut pages, &vram, 31, 2));
        assert!(!solid(&mut pages, &vram, 63, 2));
        // Also when nothing is decoded again.
        assert!(!solid(&mut pages, &vram, 63, 3));

        // Black that is to be drawn has its mask set.
        vram[40] = 0x8000;
        pages.touch([40, 0, 1, 1]);
        assert!(solid(&mut pages, &vram, 63, 4));
    }
}
