//! Optional picture at higher internal resolution, drawn beside the console's.
//!
//! The stock rasterizer stays the only source of VRAM, timing, readbacks and
//! save states. This module receives the same resolved draws, never answers
//! the guest, and rebuilds itself from native VRAM after a restore. Until the
//! game redraws, a restored picture therefore has only native detail.
//!
//! Textures sample native VRAM as it is when a draw starts. The console's
//! texture cache can hold older texels if a program overwrites a texture
//! without GP0(01); which ones depends on the order of native pixels, so
//! there is no equivalent for scaled ones.
//!
//! Policies for scaling 2D and dithering follow Beetle PSX 0e58788
//! (gpu_polygon.c, gpu_uv_phase.h, gpu.c), GPL-2.0-or-later; see NOTICE-Beetle.
pub(super) mod prim;
mod software;
#[cfg(test)]
mod tests;
mod vertices;

use super::display::{MAX_ROWS, STRIDE};
use prim::Prim;
use software::Software;
pub(super) use software::Source;
use std::ops::Range;
pub(super) use vertices::Vertices;

/// Left, top, width, height in native pixels, without wrapping.
type Rect = [i32; 4];

/// GP0(80) between rectangles that may wrap around VRAM.
#[derive(Clone, Copy)]
pub(super) struct Copy {
    pub from: [i32; 2],
    pub to: [i32; 2],
    pub size: [i32; 2],
    pub force: u16,
    pub check: u16,
}

impl Copy {
    // The console reads ahead only a burst of 128 pixels at a time, in scan
    // order. That shows if the destination overlaps the source ahead of it.
    fn feeds_back(&self) -> bool {
        let offset = |axis: usize, size: i32| (self.to[axis] - self.from[axis]) & (size - 1);
        let (dx, dy) = (offset(0, 1024), offset(1, 512));
        let [w, h] = self.size;
        if dy == 0 {
            dx != 0 && dx < w && w > 128
        } else {
            dy < h && (dx < w || 1024 - dx < w)
        }
    }
}

/// Where the enhanced picture places polygon corners.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum Geometry {
    /// On the whole native pixels the console rounds them to.
    #[default]
    Console,
    /// Where the GTE projected them.
    Precise,
    /// Also interpolate textures by depth, not across the screen.
    Perspective,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Settings {
    /// Draw at `1 << shift` times the native resolution.
    pub shift: u32,
    pub geometry: Geometry,
}

/// How the console scanned out one line.
pub(super) struct Line {
    /// Row of the woven surface.
    pub y: usize,
    /// Dots written, including blanked borders.
    pub width: usize,
    pub visible: Range<usize>,
    pub source: LineSource,
}

pub(super) enum LineSource {
    Blank,
    /// 15-bit pixels starting at this VRAM position.
    Vram {
        x: usize,
        y: usize,
    },
    /// 24-bit video, which only exists at native resolution.
    Video,
}

#[derive(Clone)]
pub(super) struct Enhanced {
    pub geometry: Geometry,
    pub vertices: Vertices,
    surface: Software,
    // Mirrors of the display's woven surface and its last presentation.
    woven: Vec<u32>,
    published: Vec<u32>,
    published_width: usize,
}

fn rgb888(pixel: u16) -> u32 {
    let p = u32::from(pixel);
    ((p & 31) << 19) | ((p & 0x3e0) << 6) | ((p & 0x7c00) >> 7)
}

// Split a rectangle where it crosses the right or bottom edge of VRAM.
fn unwrap([x, y, w, h]: Rect) -> impl Iterator<Item = Rect> {
    let (x, y) = (x & 1023, y & 511);
    let columns = [(x, w.min(1024 - x)), (0, x + w - 1024)];
    let rows = [(y, h.min(512 - y)), (0, y + h - 512)];
    rows.into_iter()
        .flat_map(move |(y, h)| columns.map(|(x, w)| [x, y, w, h]))
        .filter(|&[_, _, w, h]| w > 0 && h > 0)
}

impl Enhanced {
    pub fn new(settings: Settings) -> Self {
        let shift = settings.shift;
        Self {
            geometry: settings.geometry,
            vertices: Vertices::new(settings.geometry, 0),
            surface: Software::new(shift),
            woven: vec![0; (STRIDE * MAX_ROWS) << (2 * shift)],
            published: Vec::new(),
            published_width: 0,
        }
    }

    #[cfg(test)]
    pub fn pixel(&self, x: usize, y: usize) -> u16 {
        self.surface.row(y)[x]
    }

    pub fn shift(&self) -> u32 {
        self.surface.shift
    }

    pub fn draw(&mut self, prim: &Prim, source: Source<'_>) {
        self.surface.draw(prim, source);
    }

    pub fn fill(&mut self, rgb: u32, rect: Rect, skip: Option<u32>, source: Source<'_>) {
        for rect in unwrap(rect) {
            self.draw(&Prim::fill(rgb, rect, skip, self.shift()), source);
        }
    }

    /// Follow a completed native copy.
    pub fn copy(&mut self, copy: Copy, vram: &[u16]) {
        if copy.feeds_back() {
            let [x, y] = copy.to;
            let [w, h] = copy.size;
            self.seed(vram, [x, y, w, h]);
        } else {
            self.surface.copy(copy);
        }
    }

    /// Adopt native pixels that have no scaled counterpart.
    pub fn seed(&mut self, vram: &[u16], rect: Rect) {
        for rect in unwrap(rect) {
            self.surface.seed(vram, rect);
        }
    }

    /// Adopt one native row of a rectangle that is still being uploaded.
    pub fn seed_row(&mut self, vram: &[u16], [x, y, w, h]: Rect, row: i32) {
        if (row - y) & 511 < h {
            self.seed(vram, [x, row, w, 1]);
        }
    }

    /// Start over from the native machine, which sharpens as it redraws.
    pub fn restore(&mut self, vram: &[u16], woven: &[u32], published: (&[u32], usize)) {
        self.seed(vram, [0, 0, 1024, 512]);
        let shift = self.shift();
        self.woven.clear();
        magnify(woven, STRIDE, shift, &mut self.woven);
        let (pixels, width) = published;
        self.published.clear();
        magnify(pixels, width, shift, &mut self.published);
        self.published_width = width << shift;
    }

    pub fn scan(&mut self, line: &Line, native: &[u32]) {
        let shift = self.shift();
        let stride = STRIDE << shift;
        let visible = line.visible.start << shift..line.visible.end << shift;
        for sub in 0..1 << shift {
            let row = &mut self.woven[((line.y << shift) + sub) * stride..][..line.width << shift];
            row[..visible.start].fill(0);
            row[visible.end..].fill(0);
            let row = &mut row[visible.clone()];
            match line.source {
                LineSource::Blank => row.fill(0),
                LineSource::Vram { x, y } => {
                    let source = self.surface.row((y << shift) + sub);
                    let tail = &source[x << shift..];
                    let (first, wrapped) = row.split_at_mut(tail.len().min(row.len()));
                    for (out, input) in [(first, tail), (wrapped, source)] {
                        for (pixel, &word) in out.iter_mut().zip(input) {
                            *pixel = rgb888(word);
                        }
                    }
                }
                LineSource::Video => {
                    let native = &native[line.visible.clone()];
                    for (block, &pixel) in row.chunks_exact_mut(1 << shift).zip(native) {
                        block.fill(pixel);
                    }
                }
            }
        }
    }

    /// Mirror the columns that the display clears at the top of a field.
    pub fn clear(&mut self, rows: usize, columns: usize) {
        let shift = self.shift();
        let stride = STRIDE << shift;
        for row in self.woven.chunks_exact_mut(stride).take(rows << shift) {
            row[..columns << shift].fill(0);
        }
    }

    pub fn publish(&mut self, x: usize, width: usize, height: usize) {
        let shift = self.shift();
        let stride = STRIDE << shift;
        self.vertices.next_frame();
        self.published_width = width << shift;
        self.published.clear();
        for row in self.woven.chunks_exact(stride).take(height << shift) {
            self.published
                .extend_from_slice(&row[x << shift..(x + width) << shift]);
        }
    }

    /// Last presented picture and its width.
    pub fn frame(&self) -> (&[u32], usize) {
        (&self.published, self.published_width)
    }
}

fn magnify(pixels: &[u32], width: usize, shift: u32, out: &mut Vec<u32>) {
    for row in pixels.chunks_exact(width.max(1)) {
        let start = out.len();
        out.extend(
            row.iter()
                .flat_map(|&pixel| std::iter::repeat_n(pixel, 1 << shift)),
        );
        for _ in 1..1 << shift {
            out.extend_from_within(start..start + (width << shift));
        }
    }
}
