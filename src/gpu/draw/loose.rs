//! Drawing with loose timing, eight pixels at a time.
//!
//! This reads texels straight from VRAM, not through the console's texture
//! cache. The pixels are the same unless a program draws with a texture that
//! it has just changed and counts on the old one still being cached.
//!
//! A shape's rows are gathered first, because most are short: starting over
//! for each would take longer than its pixels do.
#[cfg(target_arch = "aarch64")]
#[allow(unsafe_code, reason = "uses vector instructions")]
mod neon;

use super::Style;
use super::raster::{DITHER, Paint, Span};
#[cfg(any(test, not(target_arch = "aarch64")))]
use super::raster::{color_batch, shade_batch};
use crate::gpu::canvas::{Canvas, Pen};
use std::ops::Range;

type Vram = [u16; 1 << 19];

/// The depth of a shape that has no texture.
const PLAIN: u32 = 3;

/// How pixels are lit: not at all, all of a row alike, or each differently.
const RAW: u8 = 0;
const FLAT: u8 = 1;
const GOURAUD: u8 = 2;

/// Part of a shape that is on one line.
struct Row {
    /// The first pixel in VRAM, and the one after the last.
    start: usize,
    end: usize,
    attr: [u32; 5],
}

/// Keeps a shape's rows for later.
#[derive(Default)]
pub(super) struct Rows {
    rows: Vec<Row>,
    dx: [u32; 5],
}

impl Pen for Rows {
    // What a shape costs is estimated elsewhere.
    fn charge(&mut self, _: i32) {}

    #[inline]
    fn span(&mut self, _: &Style, y: i32, xs: Range<i32>, span: Span) {
        let base = y as usize * 1024;
        self.dx = span.dx;
        self.rows.push(Row {
            start: base + xs.start as usize,
            end: base + xs.end as usize,
            attr: span.attr,
        });
    }
}

/// Reused memory for a shape's rows.
#[derive(Default)]
pub(in crate::gpu) struct Scratch(Rows);

/// A copy starts out with nothing to reuse.
impl Clone for Scratch {
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// Everything about a shape but its rows.
struct Shape<'a> {
    vram: &'a mut Vram,
    palette: &'a [u16; 256],
    page: Page,
    paint: Paint,
    dx: [u32; 5],
}

impl Canvas {
    /// Draw a shape, given what sends its rows to a pen.
    pub(super) fn draw_loosely(&mut self, style: &Style, shape: impl FnOnce(&mut Rows)) {
        let mut scratch = std::mem::take(&mut self.scratch);
        let gathered = &mut scratch.0;
        gathered.rows.clear();
        shape(gathered);
        self.draw_rows(style, gathered);
        self.scratch = scratch;
    }

    fn draw_rows(&mut self, style: &Style, Rows { rows, dx }: &Rows) {
        #[cfg(feature = "profile")]
        crate::profile::add(
            crate::profile::Counter::GpuRasterPixels,
            rows.iter().map(|row| (row.end - row.start) as u64).sum(),
        );
        let paint = style.paint;
        let flat = dx[..3] == [0; 3];
        let textured = style.op & 4 != 0;
        if !textured && flat && !paint.dither && paint.blend.is_none() && paint.check == 0 {
            for row in rows {
                let span = Span {
                    attr: row.attr,
                    dx: *dx,
                };
                let color = super::raster::color(span.rgb(), 0) | paint.force;
                #[cfg(feature = "profile")]
                crate::profile::add(
                    crate::profile::Counter::GpuDrawWrites,
                    (row.end - row.start) as u64,
                );
                self.vram[row.start..row.end].fill(color);
            }
            return;
        }
        // Full brightness changes nothing.
        let full = |row: &Row| row.attr[..3].iter().all(|c| (c >> 12) & 255 == 128);
        let raw =
            textured && (style.op & 1 != 0 || (flat && !paint.dither && rows.iter().all(full)));
        let shape = Shape {
            vram: (&mut *self.vram).try_into().expect("1024 by 512"),
            palette: &self.cache.palette,
            page: Page::new(style.mode, style.window),
            paint,
            dx: *dx,
        };
        match (if textured { style.depth() } else { PLAIN }, raw, flat) {
            (0, true, _) => shape.draw::<0, RAW>(rows),
            (0, _, true) => shape.draw::<0, FLAT>(rows),
            (0, ..) => shape.draw::<0, GOURAUD>(rows),
            (1, true, _) => shape.draw::<1, RAW>(rows),
            (1, _, true) => shape.draw::<1, FLAT>(rows),
            (1, ..) => shape.draw::<1, GOURAUD>(rows),
            (PLAIN, _, true) => shape.draw::<PLAIN, FLAT>(rows),
            (PLAIN, ..) => shape.draw::<PLAIN, GOURAUD>(rows),
            (_, true, _) => shape.draw::<2, RAW>(rows),
            (_, _, true) => shape.draw::<2, FLAT>(rows),
            _ => shape.draw::<2, GOURAUD>(rows),
        }
    }
}

/// What dithering adds to eight pixels from an index in VRAM on.
#[inline(always)]
fn dither_at(paint: Paint, index: usize) -> &'static [i16; 8] {
    static OFFSETS: [[[i16; 8]; 4]; 4] = {
        let mut offsets = [[[0; 8]; 4]; 4];
        let mut i = 0;
        while i < 128 {
            let (y, x, lane) = (i / 32, i / 8 % 4, i % 8);
            offsets[y][x][lane] = DITHER[y][(x + lane) % 4] as i16;
            i += 1;
        }
        offsets
    };
    if paint.dither {
        &OFFSETS[index / 1024 % 4][index % 4]
    } else {
        &[0; 8]
    }
}

/// A texture page, seen through the texture window.
struct Page {
    // What the window leaves of U and V, and what it puts there instead.
    keep: [u32; 2],
    set: [u32; 2],
    column: u32,
    /// The index of the page's first row.
    top: u32,
}

impl Page {
    fn new(mode: u32, window: u32) -> Self {
        let masks = [window & 31, (window >> 5) & 31].map(|m| m << 3);
        let offsets = [(window >> 10) & 31, (window >> 15) & 31].map(|o| o << 3);
        Self {
            keep: masks.map(|mask| 255 & !mask),
            set: [offsets[0] & masks[0], offsets[1] & masks[1]],
            column: (mode & 15) * 64,
            top: (mode & 16) << 14,
        }
    }
}

impl Shape<'_> {
    fn draw<const DEPTH: u32, const LIGHT: u8>(self, rows: &[Row]) {
        #[cfg(all(test, target_arch = "aarch64"))]
        if tests::PORTABLY.get() {
            return self.draw_portably::<DEPTH, LIGHT>(rows);
        }
        #[cfg(target_arch = "aarch64")]
        neon::draw::<DEPTH, LIGHT>(self, rows);
        #[cfg(not(target_arch = "aarch64"))]
        self.draw_portably::<DEPTH, LIGHT>(rows);
    }

    /// For CPUs without a version of their own.
    #[cfg(any(test, not(target_arch = "aarch64")))]
    fn draw_portably<const DEPTH: u32, const LIGHT: u8>(self, rows: &[Row]) {
        for row in rows {
            let [r, g, b, mut u, mut v] = row.attr;
            let mut span = Span {
                attr: [r, g, b, 0, 0],
                dx: self.dx,
            };
            let dither = *dither_at(self.paint, row.start);
            for start in (row.start..row.end).step_by(8) {
                let count = (row.end - start).min(8);
                // Collect the texels in registers. Reading eight stores back
                // as one vector would stall.
                let mut halves = [0_u64; 2];
                for lane in 0..count {
                    let texel = self.texel::<DEPTH>(u, v);
                    halves[lane / 4] |= u64::from(texel) << (16 * (lane % 4));
                    u = u.wrapping_add(self.dx[3]);
                    v = v.wrapping_add(self.dx[4]);
                }
                let tex: [u16; 8] =
                    std::array::from_fn(|i| (halves[i / 4] >> (16 * (i % 4))) as u16);
                let pixels = match (DEPTH, LIGHT) {
                    (PLAIN, _) => color_batch(&span, dither),
                    (_, RAW) => tex,
                    _ => shade_batch(&span, tex, dither),
                };
                if LIGHT == GOURAUD {
                    for i in 0..3 {
                        span.attr[i] = span.attr[i].wrapping_add(span.dx[i].wrapping_mul(8));
                    }
                }
                // Past the end of the row the texels are clear, which keeps
                // the pixels there.
                if let Some(dst) = self.vram[start..].first_chunk_mut::<8>() {
                    self.paint.write_loosely(dst, tex, pixels);
                } else {
                    let dst = &mut self.vram[start..row.end];
                    self.paint.write_some(dst, tex, pixels);
                }
            }
        }
    }

    #[cfg(any(test, not(target_arch = "aarch64")))]
    #[inline(always)]
    fn texel<const DEPTH: u32>(&self, u: u32, v: u32) -> u16 {
        if DEPTH == PLAIN {
            // Neither clear nor exempt from blending.
            return 0x8000;
        }
        let Page {
            keep,
            set,
            column,
            top,
        } = self.page;
        let x = (u >> 12) & keep[0] | set[0];
        let y = (v >> 12) & keep[1] | set[1];
        let index = top | y << 10 | (column + (x >> (2 - DEPTH))) & 1023;
        let word = self.vram[(index & 0x7_ffff) as usize];
        match DEPTH {
            0 => self.palette[usize::from(word >> ((x & 3) * 4)) & 15],
            1 => self.palette[usize::from(word >> ((x & 1) * 8)) & 255],
            _ => word,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::{Gpu, Op};
    use std::cell::Cell;

    thread_local!(pub static PORTABLY: Cell<bool> = const { Cell::new(false) });

    #[test]
    fn rows_match_when_no_latch_is_stale() {
        for portably in [false, true] {
            PORTABLY.set(portably);
            compare_rows();
        }
    }

    fn compare_rows() {
        let mut exact = Gpu::default();
        for (i, word) in exact.canvas.vram.iter_mut().enumerate() {
            *word = if i % 5 == 0 {
                0
            } else {
                (i as u16).wrapping_mul(0x9e37)
            };
        }
        exact.canvas.cache.palette = std::array::from_fn(|i| (i as u16).wrapping_mul(0xb573));
        let mut loose = exact.clone();
        loose.set_loose(true);
        let mut case = 0;
        for depth in 0..3 {
            // The last two have no texture.
            for op in [0x34, 0x35, 0x36, 0x37, 0x30, 0x32] {
                for blend in 0..4 {
                    for (width, step, window) in [
                        (1, [4096, 0], 0),
                        (7, [900, 0xffff_f000], 0x85421),
                        (8, [4096, 0], 0x01421),
                        (29, [0xffff_f000, 700], 0),
                    ] {
                        case += 1;
                        let dither = (case & 1) << 9;
                        let mode = 15 | (depth << 7) | (blend << 5) | dither;
                        for g in [&mut exact, &mut loose] {
                            g.set_mode(mode);
                            g.drawing.mask = case & 3;
                            g.drawing.window = window;
                            g.perform(Op::ForgetTexture, 0);
                            let style = Style::new(&g.drawing, op, None);
                            // Full brightness takes a shortcut.
                            let light = if case % 3 == 0 { 128 } else { 90 };
                            let mut span = Span::new([light, light, light, 250, 9]);
                            if case % 3 != 0 {
                                span.dx[..3].copy_from_slice(&[0x3210, 0xffff_a123, 77]);
                            }
                            span.dx[3..].copy_from_slice(&step);
                            let y = 256 + case as i32 % 200;
                            let xs = 3..3 + width;
                            if g.canvas.loose {
                                g.canvas
                                    .draw_loosely(&style, |pen| pen.span(&style, y, xs, span));
                            } else {
                                g.canvas.span(&style, y, xs, span);
                            }
                        }
                        assert!(exact.canvas.vram == loose.canvas.vram, "case {case}");
                    }
                }
            }
        }
    }
}
