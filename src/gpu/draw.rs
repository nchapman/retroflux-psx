//! Native-resolution drawing; all primitives and GP0 transfers share VRAM.
mod raster;

use super::enhanced::{
    Geometry, Held, Source,
    prim::{Corner, Prim, Target, triangle_area},
};
use super::{Gpu, Pending};
use crate::precision::Precise;
use raster::Span;
pub(super) use raster::{Paint, color};
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

#[derive(Clone, Copy, Default)]
pub(super) struct Vertex {
    pub x: i32,
    pub y: i32,
    // R, G, B, U, V before conversion to fixed point.
    pub attr: [i32; 5],
}

/// The vertex that anchors a triangle's attributes; later ones win ties.
pub(super) fn leftmost([a, b, c]: [Vertex; 3]) -> Vertex {
    if b.x <= a.x {
        if c.x <= b.x { c } else { b }
    } else if c.x < a.x {
        c
    } else {
        a
    }
}

#[derive(Clone)]
pub(super) struct Drawing {
    pub mode: u32,
    pub mask: u32,
    pub window: u32,
    pub clip: [u32; 2],
    pub offset: u32,
    pub allow_disable: bool,
    palette_key: u32,
    pub palette: [u16; 256],
    tags: [u32; 256],
    // Four VRAM words, low word first, matching the state's byte order.
    texture: [u64; 256],
}

impl Default for Drawing {
    fn default() -> Self {
        Self {
            mode: 0,
            mask: 0,
            window: 0,
            clip: [0; 2],
            offset: 0,
            allow_disable: false,
            palette_key: u32::MAX,
            palette: [0; 256],
            tags: [u32::MAX; 256],
            texture: [0; 256],
        }
    }
}

fn signed(value: u32) -> i32 {
    ((value << 21) as i32) >> 21
}

impl Drawing {
    pub fn invalidate_texture(&mut self) {
        self.tags.fill(u32::MAX);
    }
    pub fn invalidate(&mut self) {
        self.invalidate_texture();
        self.palette_key = u32::MAX;
    }

    pub fn set_mode(&mut self, word: u32) {
        let mode = word & if self.allow_disable { 0x3fff } else { 0x37ff };
        if (mode ^ self.mode) & 0x81f != 0 || (mode & 0x180 == 0) != (self.mode & 0x180 == 0) {
            self.invalidate_texture();
        }
        self.mode = mode;
    }

    fn depth(&self) -> u32 {
        ((self.mode >> 7) & 3).min(2)
    }

    fn texture_slot(depth: u32, tag: u32) -> usize {
        let x = tag & 1023;
        let y = tag >> 10;
        (if depth == 0 {
            (y & 63) * 4 + ((x >> 2) & 3)
        } else {
            (y & 31) * 8 + ((x >> 2) & 7)
        }) as usize
    }

    fn vertex(&self, xy: u32, rgb: u32, uv: u32) -> Vertex {
        let [r, g, b, _] = rgb.to_le_bytes();
        let [u, v, _, _] = uv.to_le_bytes();
        Vertex {
            x: signed(xy) + signed(self.offset),
            y: signed(xy >> 16) + signed(self.offset >> 11),
            attr: [r, g, b, u, v].map(i32::from),
        }
    }

    pub fn bounds(&self) -> [i32; 4] {
        let [a, b] = self.clip.map(|v| v as i32);
        [a & 1023, a >> 10, (b & 1023) + 1, ((b >> 10) + 1).min(512)]
    }
}

impl Gpu {
    /// Issue the same draw to the enhanced picture. Call this before drawing
    /// natively, while VRAM still holds what the primitive's texels read.
    /// `area` contains every native pixel that may change, if it is on screen.
    fn enhance(
        &mut self,
        area: impl FnOnce() -> [i32; 4],
        resolve: impl FnOnce(&Target<'_>) -> Option<Prim>,
    ) {
        let skip = self.skipped_rows();
        let Some(enhanced) = &mut self.enhanced else {
            return;
        };
        let target = Target {
            drawing: &self.drawing,
            skip: skip.filter(|_| !enhanced.settings.deinterlace),
            shift: enhanced.shift(),
            // Mapping one half of a quad differently would tear its texture.
            perspective: enhanced.settings.geometry == Geometry::Perspective
                && enhanced.vertices.whole,
        };
        if let Some(prim) = resolve(&target) {
            let source = Source {
                vram: &self.vram,
                palette: &self.drawing.palette,
            };
            enhanced.draw(&prim, source);
        }
        let [x0, y0, x1, y1] = area();
        let [left, top, right, bottom] = self.drawing.bounds();
        let (x0, y0) = (x0.max(left), y0.max(top));
        enhanced.touch([x0, y0, x1.min(right) - x0, y1.min(bottom) - y0]);
    }

    fn palette(&mut self, clut: u32) {
        let d = &mut self.drawing;
        let key = (clut & 0x7fff) | (d.depth() << 16);
        if d.depth() == 2 || key == d.palette_key {
            return;
        }
        d.palette_key = key;
        let count = if d.depth() == 0 { 16 } else { 256 };
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::GpuPaletteEntries, count as u64);
        self.credit -= count as i32;
        let base = (clut as usize * 16) & 0x7ffff;
        for (i, value) in d.palette[..count].iter_mut().enumerate() {
            *value = self.vram[(base & !1023) | ((base + i) & 1023)];
        }
    }

    pub(super) fn rectangle(&mut self, op: u8, words: &[u32]) {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::GpuRectangles, 1);
        self.credit -= 16;
        let textured = op & 4 != 0;
        if textured {
            self.palette(words[2] >> 16);
        }
        let size = words[2 + usize::from(textured)];
        let (w, h) = match (op >> 3) & 3 {
            0 => ((size & 1023) as i32, ((size >> 16) & 511) as i32),
            1 => (1, 1),
            2 => (8, 8),
            _ => (16, 16),
        };
        let point = self.drawing.vertex(words[1], words[0], words[2]);
        let (x0, y0) = (signed(point.x as u32), signed(point.y as u32));
        let [left, top, right, bottom] = self.drawing.bounds();
        let start = left.max(x0);
        let end = right.min(x0 + w);
        if end <= start {
            return;
        }
        let du = if self.drawing.mode & 0x1000 != 0 {
            -1
        } else {
            1
        };
        let dv = if self.drawing.mode & 0x2000 != 0 {
            -1
        } else {
            1
        };
        let area = || [x0, y0, x0 + w, y0 + h];
        self.enhance(area, |target| {
            let step = |d: i32| i64::from(d) << 12;
            let origin = Vertex {
                x: x0,
                y: y0,
                attr: point.attr,
            };
            let mut slopes = [[0; 2]; 5];
            slopes[3][0] = step(du);
            slopes[4][1] = step(dv);
            target.rectangle(op, origin, [w, h], slopes)
        });
        let paint = Paint::new(&self.drawing, op);
        for y in top.max(y0)..bottom.min(y0 + h) {
            if self.skip_row(y as u32) {
                continue;
            }
            self.credit -= end - start;
            if op & 2 != 0 || self.drawing.mask & 2 != 0 {
                self.credit -= (end + 1) / 2 - start / 2;
            }
            let mut attr = point.attr;
            attr[3] += (start - x0) * du;
            attr[4] += (y - y0) * dv;
            let mut span = Span::new(attr);
            span.dx[3] = (du as u32) << 12;
            self.span(op, paint, y, start..end, span);
        }
    }

    pub(super) fn line(&mut self, op: u8, words: &[u32]) {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::GpuLineSegments, 1);
        self.credit -= 16;
        let (mut a, pos) = match self.pending {
            Pending::Polyline(_, last) => (last, 0),
            _ => (self.drawing.vertex(words[1], words[0], 0), 2),
        };
        let shaded = op & 16 != 0;
        let mut b = self
            .drawing
            .vertex(words[pos + usize::from(shaded)], words[pos], 0);
        if !shaded {
            b.attr = a.attr;
        }
        if op & 8 != 0 {
            self.pending = Pending::Polyline(op, b);
        }
        if a.x > b.x {
            std::mem::swap(&mut a, &mut b);
        }
        let dx = b.x - a.x;
        let dy = b.y - a.y;
        if dx >= 1024 || dy.abs() >= 512 {
            return;
        }
        let len = dx.max(dy.abs());
        self.credit -= 2 * len;
        let [left, top, right, bottom] = self.drawing.bounds();
        let step_x = step(dx, len.max(1));
        let step_y = step(dy, len.max(1));
        let paint = Paint::new(&self.drawing, op);
        let slopes: [i32; 3] =
            std::array::from_fn(|c| ((b.attr[c] - a.attr[c]) << 12) / len.max(1));
        let point = |i: i32| {
            let x = a.x + (((1_i64 << 31) - 1024 + step_x * i64::from(i)) >> 32) as i32;
            let bias = 1024 * i64::from(dy < 0);
            let y = a.y + (((1_i64 << 31) - bias + step_y * i64::from(i)) >> 32) as i32;
            [x & 2047, y & 2047]
        };
        if self.enhanced.is_some() {
            self.enhance_line(op, a.attr, slopes, (0..=len).map(point));
        }
        for i in 0..=len {
            let [x, y] = point(i);
            if x < left || x >= right || y < top || y >= bottom || self.skip_row(y as u32) {
                continue;
            }
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::GpuRasterPixels, 1);
            let rgb = std::array::from_fn(|c| a.attr[c] + ((2048 + slopes[c] * i) >> 12));
            paint.line_pixel(&mut self.vram[y as usize * 1024 + x as usize], x, y, rgb);
        }
    }

    // Scaled lines keep the console's thickness and staircase. Each straight
    // run of pixels is a rectangle whose color steps along its long side.
    fn enhance_line(
        &mut self,
        op: u8,
        color: [i32; 5],
        slopes: [i32; 3],
        points: impl Iterator<Item = [i32; 2]>,
    ) {
        let mut run: Option<Run> = None;
        for (i, point) in (0..).zip(points) {
            if run.as_mut().is_some_and(|run| run.extend(point)) {
                continue;
            }
            if let Some(run) = run.replace(Run::new(i, point)) {
                self.enhance(
                    || run.area(),
                    |target| run.resolve(target, op, color, slopes),
                );
            }
        }
        if let Some(run) = run {
            self.enhance(
                || run.area(),
                |target| run.resolve(target, op, color, slopes),
            );
        }
    }

    pub(super) fn polygon(&mut self, op: u8, words: &[u32]) {
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::GpuTriangles, 1);
        let textured = op & 4 != 0;
        let shaded = op & 16 != 0;
        let mut vertices = [Vertex::default(); 3];
        let second = if let Pending::Quad(_, previous) = self.pending {
            vertices[..2].copy_from_slice(&previous);
            self.pending = Pending::Command;
            true
        } else {
            false
        };
        self.credit -= if second { 46 } else { 82 };
        self.credit -= match (shaded, textured) {
            (true, true) => 450,
            (true, false) => 288,
            (false, true) => 180,
            _ => 0,
        };
        if textured && !second {
            let page = words[4 + usize::from(shaded)] >> 16;
            self.drawing
                .set_mode((self.drawing.mode & 0x3600) | (page & 0x9ff));
            self.palette(words[2] >> 16);
        }
        // The first word supplies both the opcode and the first color. A
        // flat quad's continuation has no color word at all.
        let mut pos = 0;
        let first = if second { 2 } else { 0 };
        let mut positions = [0; 3];
        for i in first..3 {
            let has_color = i == 0 || shaded;
            let rgb = words[pos];
            pos += usize::from(has_color);
            let mut point = self.drawing.vertex(words[pos], rgb, words[pos + 1]);
            positions[i] = pos;
            if !has_color {
                point.attr[..3].copy_from_slice(&vertices[0].attr[..3]);
            }
            vertices[i] = point;
            pos += 1 + usize::from(textured);
        }
        if !second && op & 8 != 0 {
            self.pending = Pending::Quad(op, [vertices[1], vertices[2]]);
        }
        let precise = self.precise_corners(positions, second);
        if second {
            self.enhance_held();
        }
        self.triangle(op, vertices, precise);
    }

    // Unrounded positions on screen, given each packed one's place in the
    // command.
    fn precise_corners(&mut self, words: [usize; 3], second: bool) -> [Option<Precise>; 3] {
        let Some(e) = &mut self.enhanced else {
            return [None; 3];
        };
        let [x, y] = [0, 11].map(|bit| f64::from(signed(self.drawing.offset >> bit)));
        e.vertices.triangle(words, second).map(|vertex| {
            vertex.map(|v| Precise {
                x: v.x + x,
                y: v.y + y,
                z: v.z,
            })
        })
    }

    // Hold a quad's first half if its texture could follow depth, because that
    // takes all four corners. The console draws its own half meanwhile. That
    // shows if the quad's texture is itself, or if the display gets to where
    // it is being drawn: the enhanced half is then late, as on a slower GPU.
    fn enhance_triangle(&mut self, op: u8, corners: [Corner; 3]) {
        let first = matches!(self.pending, Pending::Quad(..));
        let mut held = None;
        self.enhance(
            || triangle_area(corners.map(|c| c.vertex)),
            |target| {
                if first && op & 4 != 0 && target.perspective {
                    let skip = target.skip;
                    held = Some(Held { op, corners, skip });
                    return None;
                }
                target.triangle(op, corners)
            },
        );
        if let Some(e) = &mut self.enhanced {
            e.held = held;
        }
    }

    /// Draw the first half of a quad once its last corner is known, or if
    /// that will never arrive.
    pub(super) fn enhance_held(&mut self) {
        let held = self.enhanced.as_mut().and_then(|e| e.held.take());
        if let Some(Held { op, corners, skip }) = held {
            self.enhance(
                || triangle_area(corners.map(|c| c.vertex)),
                |target| Target { skip, ..*target }.triangle(op, corners),
            );
        }
    }

    fn triangle(&mut self, op: u8, mut v: [Vertex; 3], precise: [Option<Precise>; 3]) {
        let core = leftmost(v);
        let corners = v;
        v.sort_by_key(|p| p.y);
        let [a, b, c] = v;
        if c.y - a.y >= 512 || a.x.max(b.x).max(c.x) - core.x >= 1024 {
            return;
        }
        self.enhance_triangle(
            op,
            std::array::from_fn(|i| Corner {
                vertex: corners[i],
                precise: precise[i],
            }),
        );
        let area = (b.x - a.x) * (c.y - a.y) - (c.x - a.x) * (b.y - a.y);
        if area == 0 {
            return;
        }
        let paint = Paint::new(&self.drawing, op);
        // Quantize each derivative separately, then seed at the leftmost vertex.
        let mut origin = Span::new(core.attr);
        let mut dy = [0; 5];
        for (i, step_y) in dy.iter_mut().enumerate() {
            // Raw textures ignore RGB; untextured polygons ignore UV.
            if (i < 3 && op & 5 == 5) || (i >= 3 && op & 4 == 0) {
                continue;
            }
            let db = b.attr[i] - a.attr[i];
            let dc = c.attr[i] - a.attr[i];
            if db == 0 && dc == 0 {
                continue;
            }
            let slope = |n| ((i64::from(n) << 12) / i64::from(area)) as u32;
            origin.dx[i] = slope(db * (c.y - a.y) - dc * (b.y - a.y));
            *step_y = slope(dc * (b.x - a.x) - db * (c.x - a.x));
        }
        let [left, top, right, bottom] = self.drawing.bounds();
        let long = edge(a, c);
        let upper = edge(a, b);
        let lower = edge(b, c);
        let mut halves = [(a.y, b.y), (b.y, c.y)];
        if core.y != a.y {
            halves.reverse();
        }
        for (raw_y, y) in halves
            .into_iter()
            .flat_map(|(lo, hi)| triangle_rows(lo, hi, core.y, top, bottom))
        {
            if y < top || y >= bottom {
                self.credit -= 2;
                continue;
            }
            if self.skip_row(y as u32) {
                continue;
            }
            let base = long(raw_y);
            let side = if raw_y < b.y {
                upper(raw_y)
            } else {
                lower(raw_y)
            };
            let raw_x = base.min(side);
            let x0 = signed(raw_x as u32);
            let start = x0.max(left);
            let end = (x0 + (base - side).abs()).min(right);
            let width = end - start;
            if width <= 0 {
                continue;
            }
            self.credit -= if op & 0x14 != 0 {
                width * 2
            } else if op & 2 != 0 || self.drawing.mask & 2 != 0 {
                width + (width + 1) / 2
            } else {
                width
            };
            let x_offset = (raw_x + start - x0 - core.x) as u32;
            let y_offset = (raw_y - core.y) as u32;
            let attr = std::array::from_fn(|i| {
                origin.attr[i]
                    .wrapping_add(origin.dx[i].wrapping_mul(x_offset))
                    .wrapping_add(dy[i].wrapping_mul(y_offset))
            });
            self.span(
                op,
                paint,
                y,
                start..end,
                Span {
                    attr,
                    dx: origin.dx,
                },
            );
        }
    }
}

/// Consecutive line pixels along one axis.
#[derive(Clone, Copy)]
struct Run {
    first: i32,
    start: [i32; 2],
    // Unit step, or zero for a single pixel.
    step: [i32; 2],
    len: i32,
}

impl Run {
    fn new(first: i32, start: [i32; 2]) -> Self {
        Self {
            first,
            start,
            step: [0; 2],
            len: 1,
        }
    }

    fn extend(&mut self, [x, y]: [i32; 2]) -> bool {
        let step = if self.len == 1 {
            [x - self.start[0], y - self.start[1]]
        } else {
            self.step
        };
        // X never decreases along a line.
        if !matches!(step, [1, 0] | [0, 1 | -1])
            || [x, y] != [0, 1].map(|i| self.start[i] + step[i] * self.len)
        {
            return false;
        }
        self.step = step;
        self.len += 1;
        true
    }

    /// Left, top, right, bottom.
    fn area(&self) -> [i32; 4] {
        let [x, y] = self.start;
        let [dx, dy] = self.step.map(|d| d * (self.len - 1));
        [x, y + dy.min(0), x + dx + 1, y + dy.max(0) + 1]
    }

    fn resolve(
        self,
        target: &Target<'_>,
        op: u8,
        color: [i32; 5],
        slopes: [i32; 3],
    ) -> Option<Prim> {
        let last = self.len - 1;
        let [dx, dy] = self.step;
        let [x, y, right, bottom] = self.area();
        // An upward run starts at its last pixel.
        let first = self.first + if dy < 0 { last } else { 0 };
        let origin = Vertex { x, y, attr: [0; 5] };
        let mut steps = [[0; 2]; 5];
        for (step, slope) in steps.iter_mut().zip(slopes) {
            *step = [dx, dy].map(|d| i64::from(d * slope));
        }
        let mut prim = target.rectangle(op, origin, [right - x, bottom - y], steps)?;
        for i in 0..3 {
            let value = (color[i] << 12) + slopes[i] * first;
            prim.attr[i].base = prim.attr[i].base.wrapping_add((value as u32) << 12);
        }
        Some(prim)
    }
}

// Each half scans away from the core vertex. Beetle stops that half at
// the far clip edge, even if a later row would wrap in signed 11-bit Y.
fn triangle_rows(
    lo: i32,
    hi: i32,
    core: i32,
    top: i32,
    bottom: i32,
) -> impl Iterator<Item = (i32, i32)> {
    let upward = hi <= core;
    (0..hi - lo)
        .map(move |i| {
            let raw = if upward { hi - 1 - i } else { lo + i };
            (raw, signed(raw as u32))
        })
        .take_while(move |&(_, y)| if upward { y >= top } else { y < bottom })
}

// 32.32 edge steps round away from zero. The bias keeps integer endpoints
// on the left of a span and excludes the right and bottom edges.
fn step(delta: i32, length: i32) -> i64 {
    ((i64::from(delta) << 32) + i64::from(delta.signum() * (length - 1))) / i64::from(length)
}

fn edge(a: Vertex, b: Vertex) -> impl Fn(i32) -> i32 {
    // A horizontal edge has no rows and will never be sampled.
    let slope = step(b.x - a.x, (b.y - a.y).max(1));
    move |y| {
        let dx = slope * i64::from(y - a.y);
        a.x + (((1_i64 << 32) - 2048 + dx) >> 32) as i32
    }
}

impl State for Vertex {
    const SIZE: usize = 2 * i32::SIZE + 5;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.x)?;
        w.write(&self.y)?;
        w.bytes(&self.attr.map(|v| v as u8))
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let offset = r.position();
        let x = r.read()?;
        let y = r.read()?;
        // Each coordinate includes the signed 11-bit drawing offset.
        if !(-2048..=2046).contains(&x) || !(-2048..=2046).contains(&y) {
            return Err(Error::new(offset, Kind::Invariant("invalid GPU vertex")));
        }
        Ok(Self {
            x,
            y,
            attr: r.read::<[u8; 5]>()?.map(i32::from),
        })
    }
}

impl State for Drawing {
    const SIZE: usize = 7 * u32::SIZE + bool::SIZE + 256 * (5 * u16::SIZE + u32::SIZE);

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.mode)?;
        w.write(&self.mask)?;
        w.write(&self.window)?;
        w.write(&self.clip)?;
        w.write(&self.offset)?;
        w.write(&self.allow_disable)?;
        // Like Beetle's CLUT_Cache and TexCache_Data, these are hardware
        // latches: cached texels may differ from VRAM and hits affect timing.
        w.write(&self.palette_key)?;
        w.write(&self.palette)?;
        w.write(&self.tags)?;
        w.write(&self.texture)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let offset = r.position();
        let d = Self {
            mode: r.read()?,
            mask: r.read()?,
            window: r.read()?,
            clip: r.read()?,
            offset: r.read()?,
            allow_disable: r.read()?,
            palette_key: r.read()?,
            palette: r.read()?,
            tags: r.read()?,
            texture: r.read()?,
        };
        if d.mode > 0x3fff
            || d.mask > 3
            || d.window > 0xfffff
            || d.clip.iter().any(|&v| v > 0xfffff)
            || d.offset > 0x3fffff
            || (d.palette_key != u32::MAX && d.palette_key & !0x17fff != 0)
        {
            return Err(Error::new(
                offset,
                Kind::Invariant("invalid GPU drawing registers"),
            ));
        }
        for (slot, &tag) in d.tags.iter().enumerate() {
            if tag != u32::MAX
                && (tag & !0x7fffc != 0 || Self::texture_slot(d.depth(), tag) != slot)
            {
                return Err(Error::new(
                    offset,
                    Kind::Invariant("invalid GPU texture tag"),
                ));
            }
        }
        Ok(d)
    }
}
