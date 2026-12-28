//! Native spans. See Beetle PSX 0e58788, gpu_polygon.c (DrawSpanVec_T).
//! Cache fills stay in pixel order, interleaved with writes
//! whenever the texture page can overlap the destination.
use super::super::canvas::{Canvas, Keys, Pen};
use super::{Drawing, Style};
use std::ops::Range;

pub(in crate::gpu) const DITHER: [[i32; 4]; 4] = [
    [-4, 0, -3, 1],
    [2, -2, 3, -1],
    [-3, 1, -4, 0],
    [3, -1, 2, -2],
];

// The rasterizer consumes bits 12..20 only. Wrapping arithmetic preserves
// those bits even for negative steps or very steep clipped triangles.
pub(in crate::gpu) struct Span {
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
    pub(super) fn rgb(&self) -> [i32; 3] {
        std::array::from_fn(|i| ((self.attr[i] >> 12) & 255) as i32)
    }
}

/// How a draw merges with the pixels below it.
#[derive(Clone, Copy, Default)]
pub(in crate::gpu) struct Paint {
    pub force: u16,
    pub check: u16,
    pub blend: Option<u32>,
    pub dither: bool,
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
    pub fn row(self, y: i32) -> [i32; 4] {
        if self.dither {
            DITHER[y as usize & 3]
        } else {
            [0; 4]
        }
    }

    #[inline]
    pub fn write(self, dst: &mut u16, mut pixel: u16, blendable: bool) {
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
pub(in crate::gpu) fn color(rgb: [i32; 3], dither: i32) -> u16 {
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

// Windowing only replaces bits within the 8-bit UV coordinates. The full
// page therefore bounds every read, including four-word aligned cache fills
// (both page edges are multiples of 64 words). The palette is already latched.
#[inline]
fn disjoint_page<const DEPTH: u32>(mode: u32, indices: &Range<usize>) -> bool {
    let page_y = (mode as usize & 16) << 4;
    if (indices.start / 1024) & 256 != page_y {
        return true;
    }
    // Rotate the clipped row so the possibly wrapped page starts at zero.
    let page_x = (mode as usize & 15) * 64;
    let x = indices.start.wrapping_sub(page_x) & 1023;
    x >= (64 << DEPTH) && x + indices.len() <= 1024
}

// Keep the color math independent of the serial texture cache walk. All
// intermediates fit in signed 16-bit lanes (the largest product is 31*255).
#[inline]
pub(super) fn shade_batch(span: &Span, tex: [u16; 8], dither: [i16; 8]) -> [u16; 8] {
    std::array::from_fn(|lane| {
        let channel = |i: usize| {
            let attr = span.attr[i].wrapping_add(span.dx[i].wrapping_mul(lane as u32));
            let light = ((attr >> 12) & 255) as i16;
            let value = ((tex[lane] >> (5 * i)) & 31) as i16;
            let scaled = (value * light) >> 4;
            ((scaled + dither[lane]) >> 3).clamp(0, 31) as u16
        };
        (tex[lane] & 0x8000) | channel(0) | channel(1) << 5 | channel(2) << 10
    })
}

/// Eight shaded pixels without a texture.
#[inline]
pub(super) fn color_batch(span: &Span, dither: [i16; 8]) -> [u16; 8] {
    std::array::from_fn(|lane| {
        let channel = |i: usize| {
            let attr = span.attr[i].wrapping_add(span.dx[i].wrapping_mul(lane as u32));
            let light = ((attr >> 12) & 255) as i16;
            ((light + dither[lane]) >> 3).clamp(0, 31) as u16
        };
        channel(0) | channel(1) << 5 | channel(2) << 10
    })
}

impl Paint {
    /// As [`Self::write_batch`], for the first pixels of one.
    #[inline(always)]
    pub(super) fn write_some(self, dst: &mut [u16], tex: [u16; 8], pixels: [u16; 8]) {
        if let Some(dst) = dst.first_chunk_mut::<8>() {
            return self.write_batch(dst, tex, pixels);
        }
        let mut whole = [0; 8];
        whole[..dst.len()].copy_from_slice(dst);
        self.write_batch(&mut whole, tex, pixels);
        dst.copy_from_slice(&whole[..dst.len()]);
    }

    /// As [`Self::write_batch`], but look at the pixels below only if they
    /// matter. They are often not in the CPU's cache.
    #[inline(always)]
    pub(super) fn write_loosely(self, dst: &mut [u16; 8], tex: [u16; 8], pixels: [u16; 8]) {
        let solid = tex.iter().fold(true, |solid, &texel| solid & (texel != 0));
        if solid && self.check == 0 && self.blend.is_none() {
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::GpuDrawWrites, 8);
            *dst = pixels.map(|pixel| pixel | self.force);
        } else if tex != [0; 8] {
            self.write_batch(dst, tex, pixels);
        }
    }

    #[inline(always)]
    fn write_batch(self, dst: &mut [u16; 8], tex: [u16; 8], mut pixels: [u16; 8]) {
        if let Some(mode) = self.blend {
            for i in 0..8 {
                let mixed = blend(dst[i], pixels[i], mode);
                if tex[i] & 0x8000 != 0 {
                    pixels[i] = mixed;
                }
            }
        }
        #[cfg(feature = "profile")]
        {
            use crate::profile::{Counter, add};
            let mut writes = 0;
            let mut blended = 0;
            for i in 0..8 {
                if tex[i] != 0 && dst[i] & self.check == 0 {
                    writes += 1;
                    blended += u64::from(self.blend.is_some() && tex[i] & 0x8000 != 0);
                }
            }
            add(Counter::GpuDrawWrites, writes);
            add(Counter::GpuBlendedPixels, blended);
        }
        for i in 0..8 {
            let write = (tex[i] != 0) & (dst[i] & self.check == 0);
            dst[i] = if write {
                pixels[i] | self.force
            } else {
                dst[i]
            };
        }
    }
}

// Window masks leave the low three U bits intact.
#[inline(always)]
fn texture_address<const DEPTH: u32>(u: u32, v: u32, mode: u32, window: u32) -> (u32, u32) {
    let apply = |value: u32, bits: u32| {
        let mask = (bits & 31) << 3;
        (value & 255 & !mask) | ((bits >> 7) & mask)
    };
    let u = apply(u, window);
    let v = apply(v, window >> 5);
    let x = ((mode & 15) * 64 + (u >> (2 - DEPTH))) & 1023;
    let y = (mode & 16) * 16 + v;
    (u, y * 1024 + (x & !3))
}

impl Pen for Keys {
    #[inline]
    fn charge(&mut self, clocks: i32) {
        self.cost += clocks;
    }

    // Texels cost nothing, but the lines that they are on do.
    #[inline]
    fn span(&mut self, style: &Style, _: i32, xs: Range<i32>, span: Span) {
        if style.op & 4 != 0 {
            match style.depth() {
                0 => self.fetch_span::<0>(style, xs.len(), span),
                1 => self.fetch_span::<1>(style, xs.len(), span),
                _ => self.fetch_span::<2>(style, xs.len(), span),
            }
        }
    }
}

impl Keys {
    fn fetch_span<const DEPTH: u32>(&mut self, style: &Style, mut len: usize, span: Span) {
        let [.., mut u, mut v] = span.attr;
        let [.., du, dv] = span.dx;
        // The previous line is always still there.
        let mut last = u32::MAX;
        // Steps that depended on the texel would make each wait for the last.
        if dv != 0 || !matches!(du as i32, 4096 | -4096) {
            for _ in 0..len {
                let (_, tag) = texture_address::<DEPTH>(u >> 12, v >> 12, style.mode, style.window);
                if tag != last {
                    self.fetch::<DEPTH>(tag);
                    last = tag;
                }
                u = u.wrapping_add(du);
                v = v.wrapping_add(dv);
            }
            return;
        }
        while len > 0 {
            let (_, tag) = texture_address::<DEPTH>(u >> 12, v >> 12, style.mode, style.window);
            if tag != last {
                self.fetch::<DEPTH>(tag);
                last = tag;
            }
            // Aligned texels share a line: skip to the next ones.
            let aligned = if DEPTH == 2 { 3 } else { 7 };
            let place = (u >> 12) & aligned;
            let run = if du == 4096 {
                aligned + 1 - place
            } else {
                place + 1
            };
            u = u.wrapping_add(du.wrapping_mul(run));
            len = len.saturating_sub(run as usize);
        }
    }
}

impl Pen for Canvas {
    #[inline]
    fn charge(&mut self, clocks: i32) {
        self.cache.keys.charge(clocks);
    }

    fn span(&mut self, style: &Style, y: i32, xs: Range<i32>, mut span: Span) {
        let Style { op, paint, .. } = *style;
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
                self.texture_span::<true>(style, dither, indices, span);
            } else {
                self.texture_span::<false>(style, dither, indices, span);
            }
            return;
        }
        let dst = &mut self.vram[indices];
        if paint.dither || span.dx[..3] != [0; 3] {
            let offsets = std::array::from_fn(|i| dither[(xs.start as usize + i) & 3] as i16);
            for dst in dst.chunks_mut(8) {
                // Blend all of them, as if they had come from a texture.
                let mut blends = [0; 8];
                blends[..dst.len()].fill(0x8000);
                paint.write_some(dst, blends, color_batch(&span, offsets));
                for i in 0..3 {
                    span.attr[i] = span.attr[i].wrapping_add(span.dx[i].wrapping_mul(8));
                }
            }
        } else {
            let flat = color(span.rgb(), 0);
            if paint.blend.is_none() && paint.check == 0 {
                #[cfg(feature = "profile")]
                crate::profile::add(crate::profile::Counter::GpuDrawWrites, dst.len() as u64);
                dst.fill(flat | paint.force);
            } else {
                let (batches, rest) = dst.as_chunks_mut::<8>();
                for batch in batches {
                    paint.write_batch(batch, [0x8000; 8], [flat; 8]);
                }
                for pixel in rest {
                    paint.write(pixel, flat, true);
                }
            }
        }
    }
}

impl Canvas {
    #[inline]
    fn texture_span<const RAW: bool>(
        &mut self,
        style: &Style,
        dither: [i32; 4],
        indices: Range<usize>,
        span: Span,
    ) {
        match style.depth() {
            0 => self.textured::<0, RAW>(style, dither, indices, span),
            1 => self.textured::<1, RAW>(style, dither, indices, span),
            _ => self.textured::<2, RAW>(style, dither, indices, span),
        }
    }

    fn textured<const DEPTH: u32, const RAW: bool>(
        &mut self,
        style: &Style,
        dither: [i32; 4],
        mut indices: Range<usize>,
        mut span: Span,
    ) {
        let Style {
            mode,
            window,
            paint,
            ..
        } = *style;
        #[cfg(feature = "profile")]
        {
            use crate::profile::{Counter::*, add};
            let n = indices.len() as u64;
            add(GpuTextureSamples, n);
            add(GpuTextureSpans, 1);
            if RAW {
                add(GpuRawSamples, n);
            }
            if n < 8 {
                add(GpuShortTextureSpans, 1);
                add(GpuShortSamples, n);
            } else if disjoint_page::<DEPTH>(mode, &indices) {
                add(GpuTailSamples, n % 8);
            } else {
                add(GpuFeedbackSamples, n);
            }
        }
        if indices.len() >= 8 && disjoint_page::<DEPTH>(mode, &indices) {
            let offsets = std::array::from_fn(|i| dither[(indices.start + i) & 3] as i16);
            while indices.len() >= 8 {
                let tex = if span.dx[3] == 4096 && span.dx[4] == 0 && span.attr[3] & (7 << 12) == 0
                {
                    #[cfg(feature = "profile")]
                    crate::profile::add(crate::profile::Counter::GpuHorizontalSamples, 8);
                    let u = span.attr[3] >> 12;
                    span.attr[3] = span.attr[3].wrapping_add(8 << 12);
                    self.horizontal_texels::<DEPTH>(u, span.attr[4] >> 12, mode, window)
                } else {
                    #[cfg(feature = "profile")]
                    crate::profile::add(crate::profile::Counter::GpuGatherSamples, 8);
                    std::array::from_fn(|_| {
                        let sample = self.texel::<DEPTH>(
                            span.attr[3] >> 12,
                            span.attr[4] >> 12,
                            mode,
                            window,
                        );
                        span.attr[3] = span.attr[3].wrapping_add(span.dx[3]);
                        span.attr[4] = span.attr[4].wrapping_add(span.dx[4]);
                        sample
                    })
                };
                let pixels = if RAW {
                    tex
                } else {
                    #[cfg(feature = "profile")]
                    crate::profile::add(
                        crate::profile::Counter::GpuModulatedPixels,
                        tex.iter().filter(|&&t| t != 0).count() as u64,
                    );
                    let shaded = shade_batch(&span, tex, offsets);
                    for i in 0..3 {
                        span.attr[i] = span.attr[i].wrapping_add(span.dx[i].wrapping_mul(8));
                    }
                    shaded
                };
                let dst = self.vram[indices.start..].first_chunk_mut::<8>().unwrap();
                paint.write_batch(dst, tex, pixels);
                indices.start += 8;
            }
        }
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
        let (u, line) = self.texture_line::<DEPTH>(u, v, mode, window);
        // Page bases are line aligned. Only the low six bits of the bit
        // offset select a texel within the fetched 64-bit line.
        let value = line.wrapping_shr(u << (2 + DEPTH));
        match DEPTH {
            0 => self.cache.palette[(value & 15) as usize],
            1 => self.cache.palette[(value & 255) as usize],
            _ => value as u16,
        }
    }

    // Window masks leave the low three U bits intact. Eight aligned texels
    // therefore touch just one cache line for indexed color, or two in
    // increasing fetch order for direct color. Only used on disjoint spans.
    #[inline]
    fn horizontal_texels<const DEPTH: u32>(
        &mut self,
        u: u32,
        v: u32,
        mode: u32,
        window: u32,
    ) -> [u16; 8] {
        let (first, line) = self.texture_line::<DEPTH>(u, v, mode, window);
        match DEPTH {
            0 => {
                let half = line >> ((first & 8) * 4);
                std::array::from_fn(|i| self.cache.palette[((half >> (4 * i)) & 15) as usize])
            }
            1 => line
                .to_le_bytes()
                .map(|index| self.cache.palette[index as usize]),
            _ => {
                let (_, second) = self.texture_line::<DEPTH>(u + 4, v, mode, window);
                std::array::from_fn(|i| ([line, second][i / 4] >> (16 * (i & 3))) as u16)
            }
        }
    }

    #[inline]
    fn texture_line<const DEPTH: u32>(
        &mut self,
        u: u32,
        v: u32,
        mode: u32,
        window: u32,
    ) -> (u32, u64) {
        let (u, tag) = texture_address::<DEPTH>(u, v, mode, window);
        let (slot, miss) = self.cache.keys.fetch::<DEPTH>(tag);
        if miss {
            let [w0, w1, w2, w3] = self.vram[tag as usize..]
                .first_chunk::<4>()
                .unwrap()
                .map(u64::from);
            self.cache.texture[slot] = w0 | (w1 << 16) | (w2 << 32) | (w3 << 48);
        }
        (u, self.cache.texture[slot])
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::{
        Gpu,
        canvas::{Op, Pen},
    };
    use super::{Span, Style, blend, disjoint_page};

    #[test]
    fn packed_line_selects_low_to_high_texels_at_each_depth() {
        let mut canvas = Gpu::default().canvas;
        canvas.cache.palette = std::array::from_fn(|i| 0x100 + i as u16);
        let words = [0x3210, 0x7654, 0xba98, 0xfedc];
        canvas.vram[4..8].copy_from_slice(&words);
        for i in 0..16 {
            assert_eq!(canvas.texel::<0>(16 + i, 0, 0, 0), 0x100 + i as u16);
        }
        Op::ForgetTexture.run(&mut canvas, &[]);
        for i in 0..8 {
            assert_eq!(canvas.texel::<1>(8 + i, 0, 0, 0), 0x110 + 0x22 * i as u16);
        }
        Op::ForgetTexture.run(&mut canvas, &[]);
        for (i, word) in words.into_iter().enumerate() {
            assert_eq!(canvas.texel::<2>(4 + i as u32, 0, 0, 0), word);
        }
    }

    #[test]
    fn texture_page_guard_covers_wrapped_columns_and_both_row_banks() {
        assert!(!disjoint_page::<2>(15, &(191..199)));
        assert!(disjoint_page::<2>(15, &(192..960)));
        assert!(!disjoint_page::<2>(15, &(952..961)));
        assert!(disjoint_page::<0>(15, &(0..8)));
        assert!(!disjoint_page::<1>(15, &(63..71)));
        assert!(disjoint_page::<1>(15, &(64..72)));
        let row = 256 * 1024;
        assert!(disjoint_page::<2>(15, &(row..row + 8)));
        assert!(!disjoint_page::<2>(31, &(row..row + 8)));
    }

    #[test]
    fn textured_batches_and_feedback_match_single_pixel_spans() {
        let mut gpu = Gpu::default();
        for (i, word) in gpu.canvas.vram.iter_mut().enumerate() {
            *word = if i % 5 == 0 {
                0
            } else {
                (i as u16).wrapping_mul(0x9e37)
            };
        }
        gpu.canvas.cache.palette = std::array::from_fn(|i| (i as u16).wrapping_mul(0xb573));
        let mut scalar = gpu.clone();
        for depth in 0..3 {
            for op in 0x34..=0x37 {
                for blend in 0..4 {
                    for mask in 0..4 {
                        // Disjoint row, disjoint columns and wrapped feedback.
                        for (x, y, width, window) in [
                            (1, 259, 8, 0x85421),
                            (602, 2, 23, 0),
                            (3, 0, 17, 0),
                            // Aligned horizontal batches cross U=255, with
                            // and without window bits replacing U and V.
                            (3, 260, 27, 0),
                            (7, 260, 27, 0x01421),
                        ] {
                            let mode = 15 | (depth << 7) | (blend << 5) | (((x & 1) as u32) << 9);
                            for g in [&mut gpu, &mut scalar] {
                                g.set_mode(mode);
                                g.drawing.mask = mask;
                                g.drawing.window = window;
                                g.perform(Op::ForgetTexture, 0);
                            }
                            compare_span(&mut gpu, &mut scalar, op, x, y, width);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn shaded_batches_match_single_pixel_spans() {
        let mut batched = Gpu::default();
        for (i, word) in batched.canvas.vram.iter_mut().enumerate() {
            *word = (i as u16).wrapping_mul(0x9e37);
        }
        let mut single = batched.clone();
        for (case, width) in (0..64).zip([1, 7, 8, 21].into_iter().cycle()) {
            let mut drawing = batched.drawing.clone();
            drawing.mode = (case & 3) << 5 | (case & 4) << 7;
            drawing.mask = case >> 3 & 3;
            let op = if case & 32 != 0 { 0x32 } else { 0x30 };
            let style = Style::new(&drawing, op, None);
            let mut span = Span::new([250, 7, 128, 0, 0]);
            span.dx = [0x3210, 0xffff_a123, 0x8123_4567, 0, 0];
            let (x, y) = (3, case as i32);
            batched
                .canvas
                .span(&style, y, x..x + width, Span { ..span });
            for i in x..x + width {
                let rgb = span.rgb();
                let pixel = &mut single.canvas.vram[(y * 1024 + i) as usize];
                style.paint.line_pixel(pixel, i, y, rgb);
                span.advance();
            }
            assert!(batched.canvas.vram == single.canvas.vram, "case {case}");
        }
    }

    fn compare_span(gpu: &mut Gpu, scalar: &mut Gpu, op: u8, x: i32, y: i32, width: i32) {
        // Jump between competing cache lines except on the feedback row.
        let style = Style::new(&gpu.drawing, op, None);
        let mut keys = gpu.canvas.cache.keys.clone();
        let horizontal = y == 260;
        let mut span = Span::new([250, 7, 128, if horizontal { 248 } else { 63 }, 0]);
        span.dx = [
            0x3210,
            0xffff_a123,
            0x8123_4567,
            4096,
            if horizontal || y == 0 { 0 } else { 64 << 12 },
        ];
        keys.span(&style, y, x..x + width, Span { ..span });
        #[cfg(feature = "profile")]
        let _ = crate::profile::take();
        gpu.canvas.span(&style, y, x..x + width, Span { ..span });
        #[cfg(feature = "profile")]
        let counts = crate::profile::take();
        for i in x..x + width {
            scalar.canvas.span(&style, y, i..i + 1, Span { ..span });
            span.advance();
        }
        #[cfg(feature = "profile")]
        {
            use crate::profile::Counter::*;
            let mut scalar_counts = crate::profile::take();
            // Batching changes the path, but not the sample count or any
            // emulated work (including cache misses and actual writes).
            let paths = [
                GpuShortSamples,
                GpuFeedbackSamples,
                GpuTailSamples,
                GpuHorizontalSamples,
                GpuGatherSamples,
            ];
            for work in [&counts, &scalar_counts] {
                let samples = paths.iter().map(|&c| work[c as usize].1).sum::<u64>();
                assert_eq!(samples, work[GpuTextureSamples as usize].1);
            }
            // The page begins at column 960. Only the wider texture
            // formats wrap back to the fixture at column 3 of row zero.
            let expected = match y {
                0 if gpu.drawing.mode & 0x180 != 0 => [0, 17, 0, 0, 0],
                0 => [0, 0, 1, 0, 16],
                2 => [0, 0, 7, 0, 16],
                259 => [0, 0, 0, 0, 8],
                260 => [0, 0, 3, 24, 0],
                _ => unreachable!(),
            };
            assert_eq!(paths.map(|c| counts[c as usize].1), expected);
            assert_eq!(counts[GpuTextureSpans as usize].1, 1);
            assert_eq!(counts[GpuShortTextureSpans as usize].1, 0);
            assert_eq!(scalar_counts[GpuShortSamples as usize].1, width as u64);
            assert_eq!(scalar_counts[GpuShortTextureSpans as usize].1, width as u64);
            for counter in paths
                .into_iter()
                .chain([GpuTextureSpans, GpuShortTextureSpans])
            {
                scalar_counts[counter as usize] = counts[counter as usize];
            }
            assert_eq!(scalar_counts, counts);
        }
        let start = (y * 1024 + x) as usize;
        let dst = start..start + width as usize;
        assert_eq!(gpu.canvas.vram[dst.clone()], scalar.canvas.vram[dst]);
        assert!(gpu.canvas.cache.keys == scalar.canvas.cache.keys);
        assert_eq!(gpu.canvas.cache.texture, scalar.canvas.cache.texture);
        // Timing alone fetches the same lines.
        assert!(gpu.canvas.cache.keys == keys);
    }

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
        gpu.set_mode(0x100);
        gpu.canvas.vram[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        gpu.rectangle(0x65, &[0, 1, 0, 0x10008]);
        // The first fetch latches 1..4. When U reaches 4 the second fetch
        // sees the write to X=4, but not the subsequent writes to X=5..7.
        assert_eq!(&gpu.canvas.vram[1..9], &[1, 2, 3, 4, 4, 6, 7, 8]);
        assert_eq!(gpu.credit, -16 - 8 - 2 * 4);
    }

    #[test]
    fn clipped_gouraud_span_keeps_signed_gradients_and_absolute_dither_phase() {
        let mut gpu = Gpu::default();
        gpu.drawing.clip = [0x402, 0x408];
        gpu.set_mode(0x200);
        // (-3, 0), (11, 0), (-3, 6): red falls as green rises, blue
        // depends only on Y. The first five pixels are clipped away.
        gpu.polygon(0x30, &[0xfe, 0xfffd, 0xfe00, 11, 0xfe00fe, 0x6fffd, 0]);
        assert_eq!(
            &gpu.canvas.vram[1025..1034],
            &[0, 0x1574, 0x15b2, 0x1610, 0x162d, 0x168b, 0x16c9, 0x1727, 0]
        );
    }
}
