//! Native spans. Texture lookups must stay interleaved with writes: a later
//! cache miss in the span can fetch a word just written by that same span.
use super::{Drawing, Gpu};
use std::ops::Range;

const DITHER: [[i32; 4]; 4] = [
    [-4, 0, -3, 1],
    [2, -2, 3, -1],
    [-3, 1, -4, 0],
    [3, -1, 2, -2],
];

// The rasterizer consumes bits 12..20 only. Wrapping arithmetic preserves
// those bits even for negative steps or very steep clipped triangles.
pub(super) struct Span {
    pub attr: [u32; 5],
    pub dx: [u32; 5],
}

impl Span {
    pub fn new(attr: [i32; 5]) -> Self {
        Self {
            attr: attr.map(|c| ((c as u32) << 12) + 2048),
            dx: [0; 5],
        }
    }

    #[inline]
    fn advance(&mut self) {
        for (value, step) in self.attr.iter_mut().zip(self.dx) {
            *value = value.wrapping_add(step);
        }
    }

    #[inline]
    fn rgb(&self) -> [i32; 3] {
        std::array::from_fn(|i| ((self.attr[i] >> 12) & 255) as i32)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Paint {
    force: u16,
    check: u16,
    blend: Option<u32>,
    dither: bool,
}

impl Paint {
    pub fn new(d: &Drawing, op: u8) -> Self {
        Self {
            force: (d.mask as u16 & 1) << 15,
            check: (d.mask as u16 & 2) << 14,
            blend: (op & 2 != 0).then_some((d.mode >> 5) & 3),
            dither: d.mode & 512 != 0
                && (op < 0x40 && op & 0x14 != 0 || (0x40..0x60).contains(&op)),
        }
    }

    #[inline]
    fn row(self, y: i32) -> [i32; 4] {
        if self.dither {
            DITHER[y as usize & 3]
        } else {
            [0; 4]
        }
    }

    #[inline]
    fn write(self, dst: &mut u16, mut pixel: u16, blendable: bool) {
        if *dst & self.check != 0 {
            return;
        }
        if blendable && let Some(mode) = self.blend {
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::GpuBlendedPixels, 1);
            pixel = blend(*dst, pixel, mode);
        }
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::GpuDrawWrites, 1);
        *dst = pixel | self.force;
    }

    pub fn line_pixel(self, dst: &mut u16, x: i32, y: i32, rgb: [i32; 3]) {
        self.write(dst, color(rgb, self.row(y)[x as usize & 3]), true);
    }
}

#[inline]
fn color(rgb: [i32; 3], dither: i32) -> u16 {
    let [r, g, b] = rgb.map(|c| ((c + dither) >> 3).clamp(0, 31) as u16);
    r | g << 5 | b << 10
}

#[inline]
fn modulate(tex: u16, rgb: [i32; 3], dither: i32) -> u16 {
    let scaled = std::array::from_fn(|i| (i32::from((tex >> (5 * i)) & 31) * rgb[i]) >> 4);
    color(scaled, dither) | (tex & 0x8000)
}

#[inline]
fn blend(back: u16, fore: u16, mode: u32) -> u16 {
    let high = fore & 0x8000;
    if mode == 0 {
        // Average without letting a channel's low bit leak into its neighbor.
        return high | ((back & fore & 0x7fff) + (((back ^ fore) & 0x7bde) >> 1));
    }
    // Move green above blue, leaving a carry/borrow bit per channel. Each
    // set carry expands to five ones for saturation, or five zeros on borrow.
    const CHANNELS: u32 = 0x03e0_7c1f;
    const CARRIES: u32 = 0x0400_8020;
    let widen = |p: u16| (u32::from(p) * 0x10001) & CHANNELS;
    let a = widen(back);
    let b = widen(fore);
    let result = if mode == 2 {
        let diff = (a | CARRIES) - b;
        let keep = diff & CARRIES;
        diff & (keep - (keep >> 5))
    } else {
        let sum = a + if mode == 3 { (b >> 2) & CHANNELS } else { b };
        let carry = sum & CARRIES;
        (sum | (carry - (carry >> 5))) & CHANNELS
    };
    high | (result | result >> 16) as u16
}

impl Gpu {
    pub(super) fn span(&mut self, op: u8, paint: Paint, y: i32, xs: Range<i32>, mut span: Span) {
        let base = y as usize * 1024;
        let indices = base + xs.start as usize..base + xs.end as usize;
        #[cfg(feature = "profile")]
        crate::profile::add(
            crate::profile::Counter::GpuRasterPixels,
            indices.len() as u64,
        );
        let dither = paint.row(y);
        if op & 4 != 0 {
            if op & 1 != 0 {
                self.texture_span::<true>(paint, dither, indices, span);
            } else {
                self.texture_span::<false>(paint, dither, indices, span);
            }
            return;
        }
        let dst = &mut self.vram[indices];
        if paint.dither || span.dx[..3] != [0; 3] {
            for (x, pixel) in xs.zip(dst) {
                paint.write(pixel, color(span.rgb(), dither[x as usize & 3]), true);
                span.advance();
            }
        } else {
            let flat = color(span.rgb(), 0);
            if paint.blend.is_none() && paint.check == 0 {
                #[cfg(feature = "profile")]
                crate::profile::add(crate::profile::Counter::GpuDrawWrites, dst.len() as u64);
                dst.fill(flat | paint.force);
            } else {
                for pixel in dst {
                    paint.write(pixel, flat, true);
                }
            }
        }
    }

    #[inline]
    fn texture_span<const RAW: bool>(
        &mut self,
        paint: Paint,
        dither: [i32; 4],
        indices: Range<usize>,
        span: Span,
    ) {
        match self.drawing.depth() {
            0 => self.textured::<0, RAW>(paint, dither, indices, span),
            1 => self.textured::<1, RAW>(paint, dither, indices, span),
            _ => self.textured::<2, RAW>(paint, dither, indices, span),
        }
    }

    fn textured<const DEPTH: u32, const RAW: bool>(
        &mut self,
        paint: Paint,
        dither: [i32; 4],
        indices: Range<usize>,
        mut span: Span,
    ) {
        #[cfg(feature = "profile")]
        crate::profile::add(
            crate::profile::Counter::GpuTextureSamples,
            indices.len() as u64,
        );
        let window = self.drawing.window;
        let mode = self.drawing.mode;
        for index in indices {
            let tex = self.texel::<DEPTH>(span.attr[3] >> 12, span.attr[4] >> 12, mode, window);
            if tex != 0 {
                let pixel = if RAW {
                    tex
                } else {
                    #[cfg(feature = "profile")]
                    crate::profile::add(crate::profile::Counter::GpuModulatedPixels, 1);
                    modulate(tex, span.rgb(), dither[index & 3])
                };
                paint.write(&mut self.vram[index], pixel, tex & 0x8000 != 0);
            }
            span.advance();
        }
    }

    #[inline]
    fn texel<const DEPTH: u32>(&mut self, u: u32, v: u32, mode: u32, window: u32) -> u16 {
        let d = &mut self.drawing;
        let apply = |value: u32, bits: u32| {
            let mask = (bits & 31) << 3;
            (value & 255 & !mask) | ((bits >> 7) & mask)
        };
        let u = apply(u, window);
        let v = apply(v, window >> 5);
        let x = ((mode & 15) * 64 + (u >> (2 - DEPTH))) & 1023;
        let y = (mode & 16) * 16 + v;
        let tag = y * 1024 + (x & !3);
        let slot = Drawing::texture_slot(DEPTH, tag);
        if d.tags[slot] != tag {
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::GpuTextureMisses, 1);
            self.credit -= 4;
            d.tags[slot] = tag;
            d.texture[slot].copy_from_slice(&self.vram[tag as usize..][..4]);
        }
        let word = d.texture[slot][(x & 3) as usize];
        match DEPTH {
            0 => d.palette[((word >> ((u & 3) * 4)) & 15) as usize],
            1 => d.palette[((word >> ((u & 1) * 8)) & 255) as usize],
            _ => word,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Gpu, blend};

    #[test]
    fn packed_blending_matches_independent_channels_and_preserves_foreground_mask() {
        for mode in 0..4 {
            for a in 0..32u16 {
                for b in 0..32u16 {
                    let back = a | ((31 - a) << 5) | (b << 10) | 0x8000;
                    let fore = b | ((31 - b) << 5) | (a << 10) | ((a & 1) << 15);
                    let mut expected = fore & 0x8000;
                    for shift in [0, 5, 10] {
                        let bg = (back >> shift) & 31;
                        let fg = (fore >> shift) & 31;
                        let channel = match mode {
                            0 => (bg + fg) / 2,
                            1 => (bg + fg).min(31),
                            2 => bg.saturating_sub(fg),
                            _ => (bg + fg / 4).min(31),
                        };
                        expected |= channel << shift;
                    }
                    assert_eq!(blend(back, fore, mode), expected);
                }
            }
        }
    }

    #[test]
    fn sprite_feedback_sees_earlier_writes_only_on_cache_misses() {
        let mut gpu = Gpu::default();
        gpu.drawing.clip = [0, 8];
        gpu.drawing.set_mode(0x100);
        gpu.vram[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        gpu.rectangle(0x65, &[0, 1, 0, 0x10008]);
        // The first fetch latches 1..4. When U reaches 4 the second fetch
        // sees the write to X=4, but not the subsequent writes to X=5..7.
        assert_eq!(&gpu.vram[1..9], &[1, 2, 3, 4, 4, 6, 7, 8]);
        assert_eq!(gpu.credit, -16 - 8 - 2 * 4);
    }

    #[test]
    fn clipped_gouraud_span_keeps_signed_gradients_and_absolute_dither_phase() {
        let mut gpu = Gpu::default();
        gpu.drawing.clip = [0x402, 0x408];
        gpu.drawing.set_mode(0x200);
        // (-3, 0), (11, 0), (-3, 6): red falls as green rises, blue
        // depends only on Y. The first five pixels are clipped away.
        gpu.polygon(0x30, &[0xfe, 0xfffd, 0xfe00, 11, 0xfe00fe, 0x6fffd, 0]);
        assert_eq!(
            &gpu.vram[1025..1034],
            &[0, 0x1574, 0x15b2, 0x1610, 0x162d, 0x168b, 0x16c9, 0x1727, 0]
        );
    }
}
