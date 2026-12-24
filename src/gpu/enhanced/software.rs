//! CPU renderer for resolved draws, and the reference for every other one.
use super::super::draw::{color, modulate};
use super::prim::{Perspective, Prim, TILE, Texture};
use super::{Copy, Rect};
use std::ops::Range;

/// VRAM at `1 << shift` subpixels per native pixel on each axis.
#[derive(Clone)]
pub(in crate::gpu) struct Software {
    pub shift: u32,
    pub pixels: Vec<u16>,
}

/// What textures read: native VRAM before the draw and the latched palette.
#[derive(Clone, Copy)]
pub(in crate::gpu) struct Source<'a> {
    pub vram: &'a [u16],
    pub palette: &'a [u16; 256],
}

impl Source<'_> {
    #[inline]
    fn texel<const DEPTH: u32>(self, t: &Texture, u: u32, v: u32) -> u16 {
        let apply = |value: u32, bits: u32| {
            let mask = (bits & 31) << 3;
            (value & 255 & !mask) | ((bits >> 7) & mask)
        };
        let u = apply(u, t.window);
        let v = apply(v, t.window >> 5);
        let x = ((t.mode & 15) * 64 + (u >> (2 - DEPTH))) & 1023;
        let word = self.vram[(((t.mode & 16) * 16 + v) * 1024 + x) as usize];
        match DEPTH {
            0 => self.palette[usize::from(word >> ((u & 3) * 4) & 15)],
            1 => self.palette[usize::from(word >> ((u & 1) * 8) & 255)],
            _ => word,
        }
    }
}

// Interpolate relative to the tile a pixel is in, so that no renderer needs
// more than 32 bits per pixel and all of them round alike.
fn corrected(p: &Perspective, xs: Range<i32>, y: i32) -> impl Iterator<Item = [u32; 2]> {
    let slopes = p.planes.map(|p| p.slopes());
    let mut x = xs.start;
    let mut value = [0_i32; 3];
    std::iter::from_fn(move || {
        if x >= xs.end {
            return None;
        }
        if x == xs.start || x % TILE == 0 {
            let (tx, ty) = (x & -TILE, y & -TILE);
            value = std::array::from_fn(|i| {
                p.planes[i]
                    .at(tx, ty)
                    .wrapping_add(slopes[i][0].wrapping_mul(x - tx))
                    .wrapping_add(slopes[i][1].wrapping_mul(y - ty))
            });
        }
        let weight = value[0].max(1);
        let uv = [0, 1].map(|i| {
            let texel = value[1 + i].max(0) / weight;
            texel.clamp(p.low[i], p.high[i]) as u32
        });
        for (v, s) in value.iter_mut().zip(slopes) {
            *v = v.wrapping_add(s[0]);
        }
        x += 1;
        Some(uv)
    })
}

impl Software {
    pub fn new(shift: u32) -> Self {
        Self {
            shift,
            pixels: vec![0; (1024 * 512) << (2 * shift)],
        }
    }

    /// One scaled row of VRAM.
    pub fn row(&self, y: usize) -> &[u16] {
        let stride = 1024 << self.shift;
        &self.pixels[y * stride..][..stride]
    }

    fn row_mut(&mut self, y: usize) -> &mut [u16] {
        let stride = 1024 << self.shift;
        &mut self.pixels[y * stride..][..stride]
    }

    /// Replace a rectangle with replicated native pixels.
    pub fn seed(&mut self, vram: &[u16], [x, y, w, h]: Rect) {
        let shift = self.shift;
        let (x, y, w, h) = (x as usize, y as usize, w as usize, h as usize);
        let stride = 1024 << shift;
        for native in y..y + h {
            let first = native << shift;
            let row = &mut self.row_mut(first)[x << shift..][..w << shift];
            let source = &vram[native * 1024 + x..][..w];
            for (block, &pixel) in row.chunks_exact_mut(1 << shift).zip(source) {
                block.fill(pixel);
            }
            let start = first * stride + (x << shift);
            for sub in 1..1 << shift {
                self.pixels
                    .copy_within(start..start + (w << shift), start + sub * stride);
            }
        }
    }

    /// Move a rectangle whose source and destination do not interfere.
    pub fn copy(&mut self, copy: Copy) {
        let shift = self.shift;
        let Copy {
            from,
            to,
            size: [w, h],
            force,
            check,
        } = copy;
        let mut row = vec![0; (w as usize) << shift];
        let columns = (1024 << shift) - 1;
        let rows = (512 << shift) - 1;
        for y in 0..(h as usize) << shift {
            let source = self.row((((from[1] as usize) << shift) + y) & rows);
            for (x, pixel) in row.iter_mut().enumerate() {
                *pixel = source[(((from[0] as usize) << shift) + x) & columns];
            }
            let target = self.row_mut((((to[1] as usize) << shift) + y) & rows);
            for (x, &pixel) in row.iter().enumerate() {
                let dst = &mut target[(((to[0] as usize) << shift) + x) & columns];
                if *dst & check == 0 {
                    *dst = pixel | force;
                }
            }
        }
    }

    pub fn draw(&mut self, prim: &Prim, source: Source<'_>) {
        let shift = self.shift;
        let Some(texture) = &prim.texture else {
            return self.rows(prim, |row, xs, y| shaded(prim, shift, row, xs, y));
        };
        match texture.depth() {
            0 => self.textured::<0>(prim, texture, source),
            1 => self.textured::<1>(prim, texture, source),
            _ => self.textured::<2>(prim, texture, source),
        }
    }

    fn rows(&mut self, prim: &Prim, mut draw: impl FnMut(&mut [u16], Range<i32>, i32)) {
        for y in prim.bounds[1]..prim.bounds[3] {
            if prim.skip == Some((y >> self.shift) as u32 & 1) {
                continue;
            }
            let [start, end] = prim.span(y);
            if start < end {
                draw(self.row_mut(y as usize), start..end, y);
            }
        }
    }

    fn textured<const DEPTH: u32>(&mut self, prim: &Prim, t: &Texture, source: Source<'_>) {
        let shift = self.shift;
        if t.raw {
            self.textured_rows::<DEPTH, true>(prim, t, source, shift);
        } else {
            self.textured_rows::<DEPTH, false>(prim, t, source, shift);
        }
    }

    fn textured_rows<const DEPTH: u32, const RAW: bool>(
        &mut self,
        prim: &Prim,
        t: &Texture,
        source: Source<'_>,
        shift: u32,
    ) {
        let uv_shift = if prim.native_uv { shift } else { 0 };
        self.rows(prim, |row, xs, y| {
            let line = Line {
                prim,
                texture: t,
                source,
                shift,
                y,
            };
            if let Some(p) = &t.perspective {
                line.draw::<DEPTH, RAW>(row, xs.clone(), corrected(p, xs, y));
            } else {
                let uv = xs
                    .clone()
                    .map(|x| [3, 4].map(|i| prim.attr[i].at(x >> uv_shift, y >> uv_shift) >> 24));
                line.draw::<DEPTH, RAW>(row, xs, uv);
            }
        });
    }
}

struct Line<'a> {
    prim: &'a Prim,
    texture: &'a Texture,
    source: Source<'a>,
    shift: u32,
    y: i32,
}

impl Line<'_> {
    #[inline]
    fn draw<const DEPTH: u32, const RAW: bool>(
        &self,
        row: &mut [u16],
        xs: Range<i32>,
        uv: impl Iterator<Item = [u32; 2]>,
    ) {
        let paint = self.prim.paint;
        let dither = paint.row(self.y >> self.shift);
        let color_shift = if self.prim.native_color {
            self.shift
        } else {
            0
        };
        let mut last = [u32::MAX; 2];
        let mut tex = 0;
        for (x, uv) in xs.zip(uv) {
            // Magnification repeats most texels.
            if uv != last {
                last = uv;
                tex = self.source.texel::<DEPTH>(self.texture, uv[0], uv[1]);
            }
            if tex == 0 {
                continue;
            }
            let pixel = if RAW {
                tex
            } else {
                let rgb = rgb(self.prim, x >> color_shift, self.y >> color_shift);
                modulate(tex, rgb, dither[(x >> self.shift) as usize & 3])
            };
            paint.write(&mut row[x as usize], pixel, tex & 0x8000 != 0);
        }
    }
}

#[inline]
fn rgb(prim: &Prim, x: i32, y: i32) -> [i32; 3] {
    std::array::from_fn(|i| (prim.attr[i].at(x, y) >> 24) as i32)
}

fn shaded(prim: &Prim, shift: u32, row: &mut [u16], xs: Range<i32>, y: i32) {
    let paint = prim.paint;
    let color_shift = if prim.native_color { shift } else { 0 };
    let dither = paint.row(y >> shift);
    let gradient = prim.attr[..3].iter().any(|a| a.dx != 0);
    if gradient || paint.dither {
        for x in xs {
            let rgb = rgb(prim, x >> color_shift, y >> color_shift);
            let pixel = color(rgb, dither[(x >> shift) as usize & 3]);
            paint.write(&mut row[x as usize], pixel, true);
        }
        return;
    }
    let flat = color(rgb(prim, 0, y >> color_shift), 0);
    let row = &mut row[xs.start as usize..xs.end as usize];
    if paint.blend.is_none() && paint.check == 0 {
        row.fill(flat | paint.force);
    } else {
        for pixel in row {
            paint.write(pixel, flat, true);
        }
    }
}
