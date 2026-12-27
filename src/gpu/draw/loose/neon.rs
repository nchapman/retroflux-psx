//! The ARM64 version. Handheld cores run instructions in order and are slow
//! to move values between register files, so the compiler needs this spelled
//! out: left to itself it works on one pixel at a time.
//!
//! Safety: Every ARM64 target of this crate has NEON, which is all that most of
//! these functions need. The loads and stores go through references to exactly
//! as many values as they move.
use super::{FLAT, PLAIN, Page, RAW, Row, Shape, Vram, dither_at};
use crate::gpu::draw::raster::Paint;
use std::arch::aarch64::*;

/// A coordinate steps by one texel per pixel.
const ONE: u32 = 1 << 12;

pub(super) fn draw<const DEPTH: u32, const LIGHT: u8>(shape: Shape<'_>, rows: &[Row]) {
    let Shape { vram, page, dx, .. } = shape;
    let paint = Brush::new(shape.paint);
    let [.., du, dv] = dx;
    if DEPTH == PLAIN {
        draw_rows::<PLAIN, LIGHT, _>(vram, &paint, rows, &dx, |_| |_: &Vram| splat(0x8000));
        return;
    }
    let palette = &Palette::new(shape.palette);
    if du == ONE && dv == 0 && page.keep[0] == 255 {
        draw_rows::<DEPTH, LIGHT, _>(vram, &paint, rows, &dx, |row| {
            let [.., u, v] = row.attr;
            let line = Line::<DEPTH>::new(&page, v);
            let mut u = u >> 12;
            move |vram: &Vram| {
                let texels = line.texels(vram, u, palette);
                u = u.wrapping_add(8);
                texels
            }
        });
    } else {
        let lookup = &Lookup::<DEPTH>::new(&page);
        let [du, dv] = &[Slope::new(du), Slope::new(dv)];
        draw_rows::<DEPTH, LIGHT, _>(vram, &paint, rows, &dx, |row| {
            let [.., u, v] = row.attr;
            let [mut u, mut v] = [du.from(u), dv.from(v)];
            move |vram: &Vram| lookup.texels(vram, u.next(du), v.next(dv), palette)
        });
    }
}

/// Draw rows, given what finds the texels of each.
#[inline(always)]
fn draw_rows<const DEPTH: u32, const LIGHT: u8, T: FnMut(&Vram) -> uint16x8_t>(
    vram: &mut Vram,
    brush: &Brush,
    rows: &[Row],
    dx: &[u32; 5],
    texels_of: impl Fn(&Row) -> T,
) {
    let slopes = &[Slope::new(dx[0]), Slope::new(dx[1]), Slope::new(dx[2])];
    for row in rows {
        let mut texels = texels_of(row);
        let dither = load_signed(dither_at(brush.paint, row.start));
        let [r, g, b, ..] = row.attr;
        let flat = [level(r), level(g), level(b)];
        let [dr, dg, db] = slopes;
        let [mut r, mut g, mut b] = [dr.from(r), dg.from(g), db.from(b)];
        let mut start = row.start;
        while start < row.end {
            let left = row.end - start;
            let mut tex = texels(vram);
            if left < 8 {
                // Clear texels keep the pixels past the end of the row.
                tex = first(tex, left as u16);
            }
            let pixels = if LIGHT == RAW {
                tex
            } else {
                let light = if LIGHT == FLAT {
                    flat
                } else {
                    [r.level(dr), g.level(dg), b.level(db)]
                };
                if DEPTH == PLAIN {
                    color(light, dither)
                } else {
                    shade(tex, light, dither)
                }
            };
            if let Some(dst) = vram[start..].first_chunk_mut::<8>() {
                brush.write(dst, tex, pixels);
            } else {
                let dst = &mut vram[start..row.end];
                brush.paint.write_some(dst, store(tex), store(pixels));
            }
            start += 8;
        }
    }
}

/// The first few of eight texels, and none after them.
#[inline(always)]
fn first(tex: uint16x8_t, count: u16) -> uint16x8_t {
    let lanes = join(pack(0, 1, 2, 3), pack(4, 5, 6, 7));
    // SAFETY: See the top of this file.
    unsafe { vandq_u16(tex, vcltq_u16(lanes, vdupq_n_u16(count))) }
}

/// The same light on eight pixels.
#[inline(always)]
fn level(color: u32) -> int16x8_t {
    // SAFETY: See the top of this file.
    unsafe { vdupq_n_s16(((color >> 12) & 255) as i16) }
}

#[inline(always)]
fn load(from: &[u16; 8]) -> uint16x8_t {
    // SAFETY: See the top of this file.
    unsafe { vld1q_u16(from.as_ptr()) }
}

#[inline(always)]
fn load_signed(from: &[i16; 8]) -> int16x8_t {
    // SAFETY: See the top of this file.
    unsafe { vld1q_s16(from.as_ptr()) }
}

#[inline(always)]
fn store(from: uint16x8_t) -> [u16; 8] {
    // SAFETY: See the top of this file.
    unsafe {
        let mut to = [0; 8];
        vst1q_u16(to.as_mut_ptr(), from);
        to
    }
}

#[inline(always)]
fn splat(value: u16) -> uint16x8_t {
    // SAFETY: See the top of this file.
    unsafe { vdupq_n_u16(value) }
}

/// How a value changes from pixel to pixel.
struct Slope {
    /// By how much each of eight neighbors differs from the first.
    lanes: [uint32x4_t; 2],
    /// By how much each differs from the one eight further on.
    step: uint32x4_t,
}

impl Slope {
    #[inline(always)]
    fn new(step: u32) -> Self {
        // SAFETY: See the top of this file.
        unsafe {
            let first = vmulq_n_u32(vmovl_u16(vcreate_u16(pack(0, 1, 2, 3))), step);
            Self {
                lanes: [first, vaddq_u32(first, vdupq_n_u32(step.wrapping_mul(4)))],
                step: vdupq_n_u32(step.wrapping_mul(8)),
            }
        }
    }

    #[inline(always)]
    fn from(&self, start: u32) -> Ramp {
        // SAFETY: See the top of this file.
        unsafe {
            let start = vdupq_n_u32(start);
            let [a, b] = self.lanes;
            Ramp([vaddq_u32(start, a), vaddq_u32(start, b)])
        }
    }
}

/// A changing value at eight neighboring pixels.
struct Ramp([uint32x4_t; 2]);

impl Ramp {
    /// The next eight as light.
    #[inline(always)]
    fn level(&mut self, slope: &Slope) -> int16x8_t {
        // SAFETY: See the top of this file.
        unsafe { vreinterpretq_s16_u16(vandq_u16(self.next(slope), vdupq_n_u16(255))) }
    }

    /// Bits 12 to 28 of the next eight.
    #[inline(always)]
    fn next(&mut self, slope: &Slope) -> uint16x8_t {
        // SAFETY: See the top of this file.
        unsafe {
            let [a, b] = self.0;
            self.0 = [vaddq_u32(a, slope.step), vaddq_u32(b, slope.step)];
            vshrn_high_n_u32::<12>(vshrn_n_u32::<12>(a), b)
        }
    }
}

/// See `shade_batch`.
#[inline(always)]
fn shade(tex: uint16x8_t, light: [int16x8_t; 3], dither: int16x8_t) -> uint16x8_t {
    // SAFETY: See the top of this file.
    unsafe {
        let five = vdupq_n_u16(31);
        let [r, g, b] = [
            (vandq_u16(tex, five), light[0]),
            (vandq_u16(vshrq_n_u16::<5>(tex), five), light[1]),
            (vandq_u16(vshrq_n_u16::<10>(tex), five), light[2]),
        ]
        .map(|(value, light)| {
            let scaled = vmulq_s16(vreinterpretq_s16_u16(value), light);
            vsraq_n_s16::<4>(dither, scaled)
        });
        // The top bit comes from the texel.
        vorrq_u16(join_channels(r, g, b), vandq_u16(tex, vdupq_n_u16(0x8000)))
    }
}

/// See `color_batch`.
#[inline(always)]
fn color(light: [int16x8_t; 3], dither: int16x8_t) -> uint16x8_t {
    // SAFETY: See the top of this file.
    let [r, g, b] = light.map(|light| unsafe { vaddq_s16(light, dither) });
    join_channels(r, g, b)
}

/// Make pixels from channels with eight bits, some of them out of range.
#[inline(always)]
fn join_channels(r: int16x8_t, g: int16x8_t, b: int16x8_t) -> uint16x8_t {
    // SAFETY: See the top of this file.
    unsafe {
        let [r, g, b] = [r, g, b].map(|c| vmin_u8(vqshrun_n_s16::<3>(c), vdup_n_u8(31)));
        let blue = vshlq_n_u16::<10>(vmovl_u8(b));
        vorrq_u16(vorrq_u16(vmovl_u8(r), vshll_n_u8::<5>(g)), blue)
    }
}

/// Merges pixels with those below.
struct Brush {
    paint: Paint,
    /// Look at the pixels below even if all of the new ones are solid.
    reads: bool,
    force: uint16x8_t,
    check: uint16x8_t,
}

impl Brush {
    #[inline(always)]
    fn new(paint: Paint) -> Self {
        Self {
            paint,
            reads: paint.check != 0 || paint.blend.is_some(),
            force: splat(paint.force),
            check: splat(paint.check),
        }
    }

    /// See `Paint::write_loosely`.
    #[inline(always)]
    fn write(&self, dst: &mut [u16; 8], tex: uint16x8_t, pixels: uint16x8_t) {
        if cfg!(feature = "profile") {
            // That one counts.
            self.paint.write_loosely(dst, store(tex), store(pixels));
            return;
        }
        // SAFETY: See the top of this file.
        unsafe {
            let mut keep = vceqzq_u16(tex);
            // A byte for each pixel.
            let clear = vget_lane_u64::<0>(vreinterpret_u64_u8(vmovn_u16(keep)));
            if clear == u64::MAX {
                return;
            }
            let mut pixels = pixels;
            if clear != 0 || self.reads {
                let back = load(dst);
                if let Some(mode) = self.paint.blend {
                    let translucent = vcltzq_s16(vreinterpretq_s16_u16(tex));
                    pixels = vbslq_u16(translucent, blend(back, pixels, mode), pixels);
                }
                keep = vorrq_u16(keep, vtstq_u16(back, self.check));
                pixels = vbslq_u16(keep, back, vorrq_u16(pixels, self.force));
            } else {
                pixels = vorrq_u16(pixels, self.force);
            }
            *dst = store(pixels);
        }
    }
}

/// See `raster::blend`.
#[inline(always)]
fn blend(back: uint16x8_t, fore: uint16x8_t, mode: u32) -> uint16x8_t {
    // SAFETY: See the top of this file.
    unsafe {
        let top = vandq_u16(fore, vdupq_n_u16(0x8000));
        if mode == 0 {
            let shared = vandq_u16(vandq_u16(back, fore), vdupq_n_u16(0x7fff));
            let either = vandq_u16(veorq_u16(back, fore), vdupq_n_u16(0x7bde));
            return vorrq_u16(top, vsraq_n_u16::<1>(shared, either));
        }
        let fore = if mode == 3 {
            vandq_u16(vshrq_n_u16::<2>(fore), vdupq_n_u16(0x1ce7))
        } else {
            fore
        };
        let [r, g, b] = [31, 31 << 5, 31 << 10].map(|channel| {
            let channel = vdupq_n_u16(channel);
            let [back, fore] = [vandq_u16(back, channel), vandq_u16(fore, channel)];
            if mode == 2 {
                vqsubq_u16(back, fore)
            } else {
                vminq_u16(vaddq_u16(back, fore), channel)
            }
        });
        vorrq_u16(vorrq_u16(top, r), vorrq_u16(g, b))
    }
}

/// A color table, with the low and the high bytes of its first 16 colors
/// apart, for looking up eight at once.
struct Palette<'a> {
    colors: &'a [u16; 256],
    low: uint8x16_t,
    high: uint8x16_t,
}

impl<'a> Palette<'a> {
    #[inline(always)]
    fn new(colors: &'a [u16; 256]) -> Self {
        // SAFETY: See the top of this file.
        unsafe {
            let [a, b] = [0, 1].map(|i| vreinterpretq_u8_u16(load(&colors.as_chunks().0[i])));
            Self {
                colors,
                low: vuzp1q_u8(a, b),
                high: vuzp2q_u8(a, b),
            }
        }
    }

    /// For entries below 16.
    #[inline(always)]
    fn sixteen(&self, entries: uint8x8_t) -> uint16x8_t {
        // SAFETY: See the top of this file.
        unsafe {
            let low = vqtbl1_u8(self.low, entries);
            let high = vqtbl1_u8(self.high, entries);
            vreinterpretq_u16_u8(vcombine_u8(vzip1_u8(low, high), vzip2_u8(low, high)))
        }
    }

    #[inline(always)]
    fn all(&self, entries: u64) -> uint16x8_t {
        let color = |shift: u32| self.colors[(entries >> shift) as usize & 255];
        join(
            pack(color(0), color(8), color(16), color(24)),
            pack(color(32), color(40), color(48), color(56)),
        )
    }
}

/// Four values as one vector's half, without going through memory.
#[inline(always)]
fn pack(a: u16, b: u16, c: u16, d: u16) -> u64 {
    u64::from(a) | u64::from(b) << 16 | u64::from(c) << 32 | u64::from(d) << 48
}

#[inline(always)]
fn join(low: u64, high: u64) -> uint16x8_t {
    // SAFETY: See the top of this file.
    unsafe { vcombine_u16(vcreate_u16(low), vcreate_u16(high)) }
}

/// Finds texels next to each other in a row.
struct Line<const DEPTH: u32> {
    /// The index of the row in VRAM.
    index: u32,
    column: u32,
}

impl<const DEPTH: u32> Line<DEPTH> {
    #[inline(always)]
    fn new(page: &Page, v: u32) -> Self {
        Self {
            index: page.top | ((v >> 12) & page.keep[1] | page.set[1]) << 10,
            column: page.column,
        }
    }

    /// Eight texels from an unmasked U on.
    #[inline(always)]
    fn texels(&self, vram: &Vram, u: u32, palette: &Palette<'_>) -> uint16x8_t {
        // The texture repeats after 256 texels, and VRAM after 1024 columns.
        let first = (u & 255) >> (2 - DEPTH);
        let word = |i: u32| {
            let column = self.column + ((first + i) & ((64 << DEPTH) - 1));
            vram[((self.index | column & 1023) & 0x7_ffff) as usize]
        };
        if DEPTH == 2 {
            return join(
                pack(word(0), word(1), word(2), word(3)),
                pack(word(4), word(5), word(6), word(7)),
            );
        }
        if DEPTH == 0 {
            let bits = pack(word(0), word(1), word(2), 0) >> ((u & 3) * 4);
            // SAFETY: See the top of this file.
            let entries = unsafe {
                let pairs = vcreate_u8(bits);
                let low = vand_u8(pairs, vdup_n_u8(15));
                vzip1_u8(low, vshr_n_u8::<4>(pairs))
            };
            return palette.sixteen(entries);
        }
        let bits = pack(word(0), word(1), word(2), word(3));
        palette.all(if u & 1 != 0 {
            bits >> 8 | u64::from(word(4)) << 56
        } else {
            bits
        })
    }
}

/// Finds texels anywhere in a page.
struct Lookup<const DEPTH: u32> {
    keep: [uint16x8_t; 2],
    set: [uint16x8_t; 2],
    column: uint16x8_t,
    top: uint32x4_t,
}

impl<const DEPTH: u32> Lookup<DEPTH> {
    #[inline(always)]
    fn new(page: &Page) -> Self {
        // SAFETY: See the top of this file.
        unsafe {
            Self {
                keep: page.keep.map(|keep| vdupq_n_u16(keep as u16)),
                set: page.set.map(|set| vdupq_n_u16(set as u16)),
                column: vdupq_n_u16(page.column as u16),
                top: vdupq_n_u32(page.top),
            }
        }
    }

    #[inline(always)]
    fn texels(
        &self,
        vram: &Vram,
        u: uint16x8_t,
        v: uint16x8_t,
        palette: &Palette<'_>,
    ) -> uint16x8_t {
        // SAFETY: See the top of this file.
        unsafe {
            let u = vorrq_u16(vandq_u16(u, self.keep[0]), self.set[0]);
            let v = vorrq_u16(vandq_u16(v, self.keep[1]), self.set[1]);
            let words = match DEPTH {
                0 => vshrq_n_u16::<2>(u),
                1 => vshrq_n_u16::<1>(u),
                _ => u,
            };
            let mut columns = vaddq_u16(words, self.column);
            if DEPTH != 0 {
                columns = vandq_u16(columns, vdupq_n_u16(1023));
            }
            let low = vaddw_u16(self.top, vget_low_u16(columns));
            let low = vaddq_u32(low, vshll_n_u16::<10>(vget_low_u16(v)));
            let high = vaddw_high_u16(self.top, columns);
            let high = vaddq_u32(high, vshll_high_n_u16::<10>(v));
            let [low, high] = [vreinterpretq_u64_u32(low), vreinterpretq_u64_u32(high)];
            let word = |index: u64| vram[index as usize & 0x7_ffff];
            let four = |ab: u64, cd: u64| pack(word(ab), word(ab >> 32), word(cd), word(cd >> 32));
            let words = join(
                four(vgetq_lane_u64::<0>(low), vgetq_lane_u64::<1>(low)),
                four(vgetq_lane_u64::<0>(high), vgetq_lane_u64::<1>(high)),
            );
            if DEPTH == 2 {
                return words;
            }
            // Shift each texel down by its place in its word.
            let (places, bits, entry) = if DEPTH == 0 { (3, 4, 15) } else { (1, 8, 255) };
            let shifts = vmulq_n_u16(vandq_u16(u, vdupq_n_u16(places)), bits);
            let shifted = vshlq_u16(words, vnegq_s16(vreinterpretq_s16_u16(shifts)));
            let entries = vmovn_u16(vandq_u16(shifted, vdupq_n_u16(entry)));
            if DEPTH == 0 {
                palette.sixteen(entries)
            } else {
                palette.all(vget_lane_u64::<0>(vreinterpret_u64_u8(entries)))
            }
        }
    }
}
