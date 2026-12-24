//! CPU renderer for resolved draws, and the reference for every other one.
//!
//! Pixels are drawn in vectors of eight at multiples of eight columns. Lanes
//! outside a primitive hold texel zero, which is transparent.
use super::super::draw::{Paint, color};
use super::prim::{Attribute, Perspective, Prim, TILE, Texture};
use super::{Copy, Rect};
use bytemuck::cast;
use std::ops::Range;
use wide::{f32x8, i16x8, i32x8, u16x8, u32x8};

const LANES: usize = 8;

// Constant vectors are made in `const` blocks. Otherwise Apple targets fill
// them at run time through a library call.
/// VRAM at `1 << shift` subpixels per native pixel on each axis.
#[derive(Clone)]
pub(in crate::gpu) struct Software {
    pub shift: u32,
    pub pixels: Vec<u16>,
    dither: [DitherRow; 4],
}

/// Dither for each native column modulo four that a block can start at.
type DitherRow = [i16x8; 4];

const UNDITHERED: DitherRow = [i16x8::ZERO; 4];

fn dither_row(shift: u32, y: usize) -> DitherRow {
    let paint = Paint {
        dither: true,
        ..Paint::default()
    };
    let row = paint.row(y as i32);
    std::array::from_fn(|first| {
        let lane = |lane: usize| row[(first + (lane >> shift)) & 3] as i16;
        i16x8::from_array(std::array::from_fn(lane))
    })
}

/// What textures read: native VRAM before the draw and the latched palette.
#[derive(Clone, Copy)]
pub(in crate::gpu) struct Source<'a> {
    pub vram: &'a [u16],
    pub palette: &'a [u16; 256],
}

impl Source<'_> {
    #[inline(always)]
    fn texels<const DEPTH: u32>(self, t: &Texture, [u, v]: [u32x8; 2]) -> u16x8 {
        // One page of VRAM bounds every read.
        const WORDS: usize = 1024 * 512;
        let vram: &[u16; WORDS] = self.vram.first_chunk().unwrap();
        let window = |value: u32x8, bits: u32| {
            let mask = (bits & 31) << 3;
            (value & u32x8::splat(255 & !mask)) | u32x8::splat((bits >> 7) & mask)
        };
        let u = window(u, t.window);
        let v = window(v, t.window >> 5) + u32x8::splat((t.mode & 16) * 16);
        let x = u32x8::splat((t.mode & 15) * 64) + (u >> (2 - DEPTH));
        let at = ((v << 10_u32) | (x & const { u32x8::splat(1023) })).to_array();
        let u = u.to_array();
        u16x8::from_array(std::array::from_fn(|i| {
            let word = vram[at[i] as usize % WORDS];
            match DEPTH {
                0 => self.palette[usize::from(word >> ((u[i] & 3) * 4) & 15)],
                1 => self.palette[usize::from(word >> ((u[i] & 1) * 8) & 255)],
                _ => word,
            }
        }))
    }
}

/// `n / w` for positive operands with a quotient below 512; larger ones only
/// stay large. An estimate from the reciprocal is off by one at most.
#[inline(always)]
fn divide(n: i32x8, w: i32x8, reciprocal: f32x8) -> i32x8 {
    let estimate = f32x8::from_i32x8(n) * reciprocal;
    // Machines disagree on conversions that overflow.
    let q = estimate
        .fast_min(const { f32x8::splat(1024.) })
        .fast_trunc_int();
    let rest = n - q * w;
    // Comparisons yield 0 or -1.
    q + rest.simd_lt(i32x8::ZERO) - (const { i32x8::splat(-1) } - rest.simd_lt(w))
}

/// Perspective planes, evaluated from the left edge of each tile. That way no
/// renderer needs more than 32 bits per pixel and all of them round alike.
struct Corrected<'a> {
    perspective: &'a Perspective,
    slopes: [[i32; 2]; 3],
    // Multiples of the horizontal slope.
    steps: [i32x8; 3],
    y: i32,
    tile: i32,
    anchor: [i32; 3],
}

impl<'a> Corrected<'a> {
    fn new(perspective: &'a Perspective) -> Self {
        let slopes = perspective.planes.map(|p| p.slopes());
        let lanes = i32x8::from_array(std::array::from_fn(|lane| lane as i32));
        Self {
            perspective,
            slopes,
            steps: slopes.map(|[dx, _]| i32x8::splat(dx) * lanes),
            y: 0,
            tile: -1,
            anchor: [0; 3],
        }
    }

    fn row(&mut self, y: i32) {
        self.y = y;
        self.tile = -1;
    }

    #[inline(always)]
    fn block(&mut self, x: i32) -> [u32x8; 2] {
        let (tx, ty) = (x & -TILE, self.y & -TILE);
        if tx != self.tile {
            self.tile = tx;
            for (i, anchor) in self.anchor.iter_mut().enumerate() {
                let down = self.slopes[i][1].wrapping_mul(self.y - ty);
                *anchor = self.perspective.planes[i].at(tx, ty).wrapping_add(down);
            }
        }
        let plane = |i: usize| {
            let right = self.slopes[i][0].wrapping_mul(x - tx);
            i32x8::splat(self.anchor[i].wrapping_add(right)) + self.steps[i]
        };
        let w = plane(0).max(i32x8::ONE);
        let reciprocal = f32x8::ONE / f32x8::from_i32x8(w);
        let Perspective { low, high, .. } = self.perspective;
        let texel = |axis: usize| {
            let n = plane(1 + axis).max(i32x8::ZERO);
            let texel = divide(n, w, reciprocal);
            cast(
                texel
                    .max(i32x8::splat(low[axis]))
                    .min(i32x8::splat(high[axis])),
            )
        };
        [texel(0), texel(1)]
    }
}

/// Top byte of an attribute along a row.
#[derive(Clone, Copy)]
struct Ramp {
    attribute: Attribute,
    shift: u32,
    first: u32,
    // Blocks are aligned to any scale, so all have the same steps.
    steps: u32x8,
}

impl Ramp {
    fn new(attribute: Attribute, shift: u32) -> Self {
        let step = |lane: usize| attribute.dx.wrapping_mul(lane as u32 >> shift);
        Self {
            attribute,
            shift,
            first: 0,
            steps: u32x8::from_array(std::array::from_fn(step)),
        }
    }

    fn row(&mut self, y: i32) {
        self.first = self.attribute.at(0, y >> self.shift);
    }

    #[inline(always)]
    fn block(&self, x: i32) -> u32x8 {
        let right = self.attribute.dx.wrapping_mul((x >> self.shift) as u32);
        (u32x8::splat(self.first.wrapping_add(right)) + self.steps) >> 24_u32
    }
}

/// All bits of the lanes that are inside a span.
#[inline(always)]
fn inside(x: i32, xs: &Range<i32>) -> u16x8 {
    // Coordinates fit 15 bits even at the largest scale.
    let lanes = i16x8::splat(x as i16) + const { i16x8::from_array([0, 1, 2, 3, 4, 5, 6, 7]) };
    let start = i16x8::splat(xs.start as i16 - 1);
    let end = i16x8::splat(xs.end as i16);
    cast(lanes.simd_gt(start) & lanes.simd_lt(end))
}

/// Color channels in units of 1/8.
#[inline(always)]
fn pack(rgb: [i16x8; 3], dither: i16x8) -> u16x8 {
    let [r, g, b] = rgb.map(|c| {
        let c = (c + dither) >> 3_u32;
        cast::<_, u16x8>(c.max(i16x8::ZERO).min(const { i16x8::splat(31) }))
    });
    r | (g << 5_u32) | (b << 10_u32)
}

#[inline(always)]
fn modulate(tex: u16x8, light: [i16x8; 3], dither: i16x8) -> u16x8 {
    let channel = |i: u32| -> i16x8 { cast((tex >> (5 * i)) & const { u16x8::splat(31) }) };
    // The largest product is 31 * 255.
    let rgb = std::array::from_fn(|i| (channel(i as u32) * light[i]) >> 4_u32);
    pack(rgb, dither) | (tex & const { u16x8::splat(0x8000) })
}

/// The console's four ways to mix 15-bit pixels. Bit 15 of the result is
/// undefined. Carries between channels turn into saturation.
#[inline(always)]
fn blend(back: u16x8, fore: u16x8, mode: u32) -> u16x8 {
    let color = const { u16x8::splat(0x7fff) };
    let (b, f) = (back & color, fore & color);
    match mode {
        0 => (b & f) + (((b ^ f) & const { u16x8::splat(0x7bde) }) >> 1_u32),
        2 => {
            let guards = const { u16x8::splat(0x8420) };
            let difference = b - f + guards;
            let kept = (difference - ((b ^ f) & guards)) & guards;
            (difference - kept) & (kept - (kept >> 5_u32))
        }
        _ => {
            let f = if mode == 3 {
                (f >> 2_u32) & const { u16x8::splat(0x1ce7) }
            } else {
                f
            };
            let sum = b + f;
            let carry =
                (sum - ((b ^ f) & const { u16x8::splat(0x8421) })) & const { u16x8::splat(0x8420) };
            (sum - carry) | (carry - (carry >> 5_u32))
        }
    }
}

/// Write the lanes whose texel is not zero, and blend those with bit 15.
#[inline(always)]
fn write(paint: Paint, dst: &mut [u16; LANES], texels: u16x8, mut pixels: u16x8) {
    let high = const { u16x8::splat(0x8000) };
    let back = u16x8::from_array(*dst);
    if let Some(mode) = paint.blend {
        let mixed = (blend(back, pixels, mode) & !high) | (pixels & high);
        pixels = (texels & high).simd_eq(high).select(mixed, pixels);
    }
    let mut keep = texels.simd_eq(u16x8::ZERO);
    if paint.check != 0 {
        keep |= (back & high).simd_eq(high);
    }
    let pixels = pixels | u16x8::splat(paint.force);
    *dst = keep.select(back, pixels).to_array();
}

impl Software {
    pub fn new(shift: u32) -> Self {
        Self {
            shift,
            pixels: vec![0; (1024 * 512) << (2 * shift)],
            dither: std::array::from_fn(|y| dither_row(shift, y)),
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
        let Some(texture) = &prim.texture else {
            return self.shaded(prim);
        };
        match texture.depth() {
            0 => self.textured::<0>(prim, texture, source),
            1 => self.textured::<1>(prim, texture, source),
            _ => self.textured::<2>(prim, texture, source),
        }
    }

    fn textured<const DEPTH: u32>(&mut self, prim: &Prim, t: &Texture, source: Source<'_>) {
        // Neutral light leaves texels as they are.
        let neutral = !prim.paint.dither && prim.flat() == Some([128; 3]);
        if t.raw || neutral {
            self.textured_rows::<DEPTH, true>(prim, t, source);
        } else {
            self.textured_rows::<DEPTH, false>(prim, t, source);
        }
    }

    fn textured_rows<const DEPTH: u32, const RAW: bool>(
        &mut self,
        prim: &Prim,
        t: &Texture,
        source: Source<'_>,
    ) {
        if let Some(p) = &t.perspective {
            let mut uv = Corrected::new(p);
            self.rows(prim, |line, row, xs| {
                uv.row(line.y);
                line.textured::<RAW>(row, xs, |x| source.texels::<DEPTH>(t, uv.block(x)));
            });
        } else {
            let shift = if prim.native_uv { self.shift } else { 0 };
            let mut uv = [3, 4].map(|i| Ramp::new(prim.attr[i], shift));
            self.rows(prim, |line, row, xs| {
                uv.iter_mut().for_each(|ramp| ramp.row(line.y));
                line.textured::<RAW>(row, xs, |x| {
                    source.texels::<DEPTH>(t, [uv[0].block(x), uv[1].block(x)])
                });
            });
        }
    }

    fn shaded(&mut self, prim: &Prim) {
        let paint = prim.paint;
        if let Some(rgb) = prim.flat()
            && !paint.dither
        {
            let flat = color(rgb, 0);
            let plain = paint.blend.is_none() && paint.check == 0;
            return self.rows(prim, |line, row, xs| {
                if plain {
                    row[xs.start as usize..xs.end as usize].fill(flat | paint.force);
                } else {
                    line.blocks(row, xs, |_, inside, dst| {
                        write(paint, dst, inside, u16x8::splat(flat));
                    });
                }
            });
        }
        self.rows(prim, |line, row, xs| {
            line.blocks(row, xs, |x, inside, dst| {
                write(paint, dst, inside, pack(line.light(x), line.dither(x)));
            });
        });
    }

    fn rows(&mut self, prim: &Prim, mut draw: impl FnMut(&Line, &mut [u16], Range<i32>)) {
        let shift = self.shift;
        let stride = 1024 << shift;
        let mut line = Line::new(prim, shift);
        for (y, [start, end]) in prim.rows() {
            let native = y >> shift;
            if start >= end || prim.skip == Some(native as u32 & 1) {
                continue;
            }
            line.row(y);
            if prim.paint.dither {
                line.dither = &self.dither[native as usize & 3];
            }
            let row = &mut self.pixels[y as usize * stride..][..stride];
            draw(&line, row, start..end);
        }
    }
}

/// What all pixels of a primitive's row have in common.
struct Line<'a> {
    y: i32,
    shift: u32,
    paint: Paint,
    dither: &'a DitherRow,
    light: [Ramp; 3],
    flat: Option<[i16x8; 3]>,
}

impl Line<'_> {
    fn new(prim: &Prim, shift: u32) -> Self {
        let color_shift = if prim.native_color { shift } else { 0 };
        Self {
            y: 0,
            shift,
            paint: prim.paint,
            dither: &UNDITHERED,
            light: std::array::from_fn(|i| Ramp::new(prim.attr[i], color_shift)),
            flat: prim.flat().map(|rgb| rgb.map(|c| i16x8::splat(c as i16))),
        }
    }

    #[inline(always)]
    fn row(&mut self, y: i32) {
        self.y = y;
        if self.flat.is_none() {
            self.light.iter_mut().for_each(|ramp| ramp.row(y));
        }
    }

    #[inline(always)]
    fn light(&self, x: i32) -> [i16x8; 3] {
        if let Some(flat) = self.flat {
            return flat;
        }
        [0, 1, 2].map(|i| i16x8::from_i32x8_saturate(cast(self.light[i].block(x))))
    }

    #[inline(always)]
    fn dither(&self, x: i32) -> i16x8 {
        self.dither[(x >> self.shift) as usize & 3]
    }

    /// Visit the aligned blocks that a span touches.
    #[inline(always)]
    fn blocks(
        &self,
        row: &mut [u16],
        xs: Range<i32>,
        mut draw: impl FnMut(i32, u16x8, &mut [u16; LANES]),
    ) {
        let first = xs.start as usize / LANES;
        let end = (xs.end as usize).div_ceil(LANES);
        let blocks = &mut row.as_chunks_mut::<LANES>().0[first..end];
        for (i, block) in (first..).zip(blocks) {
            let x = (i * LANES) as i32;
            draw(x, inside(x, &xs), block);
        }
    }

    #[inline(always)]
    fn textured<const RAW: bool>(
        &self,
        row: &mut [u16],
        xs: Range<i32>,
        mut texels: impl FnMut(i32) -> u16x8,
    ) {
        self.blocks(row, xs, |x, inside, dst| {
            let texels = texels(x) & inside;
            let pixels = if RAW {
                texels
            } else {
                modulate(texels, self.light(x), self.dither(x))
            };
            write(self.paint, dst, texels, pixels);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimated_quotients_are_exact_in_the_range_of_texels() {
        let mut seed = 1_u32;
        let mut random = || {
            seed = seed.wrapping_mul(0x915f_77f5).wrapping_add(1);
            seed >> 8
        };
        for _ in 0..200_000 {
            let w = std::array::from_fn(|_| (random() >> (random() % 24)).clamp(1, 1 << 23) as i32);
            // Around exact multiples, where an estimate is most likely wrong.
            let n = std::array::from_fn(|i: usize| {
                let near = i64::from(w[i]) * i64::from(random() % 513);
                (near + i64::from(random() % 3) - 1).clamp(0, i64::from(i32::MAX)) as i32
            });
            let reciprocal = f32x8::from_array(w.map(|w| 1. / w as f32));
            let quotients =
                divide(i32x8::from_array(n), i32x8::from_array(w), reciprocal).to_array();
            for i in 0..8 {
                assert_eq!(quotients[i], n[i] / w[i], "{} / {}", n[i], w[i]);
            }
        }
    }

    #[test]
    fn quotients_beyond_the_texture_stay_beyond_it() {
        for n in [1 << 20, i32::MAX - 1, i32::MAX] {
            for w in [1, 2, 3, 1023] {
                let reciprocal = f32x8::splat(1. / w as f32);
                let quotients = divide(i32x8::splat(n), i32x8::splat(w), reciprocal);
                assert!(quotients.to_array()[0] >= 1023, "{n} / {w}");
            }
        }
    }

    #[test]
    fn vectors_blend_like_the_console() {
        for mode in 0..4 {
            for back in (0..0x8000_u16).step_by(7) {
                let fores: [u16; 8] = std::array::from_fn(|i| {
                    back.wrapping_mul(0x915f).wrapping_add(i as u16 * 0x1234)
                });
                let mixed = blend(u16x8::splat(back), u16x8::from_array(fores), mode).to_array();
                for (mixed, fore) in mixed.into_iter().zip(fores) {
                    let paint = Paint {
                        blend: Some(mode),
                        ..Paint::default()
                    };
                    let mut native = back;
                    paint.write(&mut native, fore, true);
                    assert_eq!(
                        mixed & 0x7fff,
                        native & 0x7fff,
                        "{mode}: {back:x}, {fore:x}"
                    );
                }
            }
        }
    }
}
