//! Native-resolution drawing; all primitives and GP0 transfers share VRAM.
use super::{Gpu, Pending};
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

#[derive(Clone, Copy, Default)]
pub(super) struct Vertex {
    x: i32,
    y: i32,
    // R, G, B, U, V before conversion to fixed point.
    attr: [i32; 5],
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
    palette: [u16; 256],
    tags: [u32; 256],
    texture: [[u16; 4]; 256],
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
            texture: [[0; 4]; 256],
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

    fn texture_slot(&self, tag: u32) -> usize {
        let x = tag & 1023;
        let y = tag >> 10;
        (if self.depth() == 0 {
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

    fn bounds(&self) -> [i32; 4] {
        let [a, b] = self.clip.map(|v| v as i32);
        [a & 1023, a >> 10, (b & 1023) + 1, ((b >> 10) + 1).min(512)]
    }
}

impl Gpu {
    fn palette(&mut self, clut: u32) {
        let d = &mut self.drawing;
        let key = (clut & 0x7fff) | (d.depth() << 16);
        if d.depth() == 2 || key == d.palette_key {
            return;
        }
        d.palette_key = key;
        let count = if d.depth() == 0 { 16 } else { 256 };
        self.credit -= count as i32;
        let base = (clut as usize * 16) & 0x7ffff;
        for (i, value) in d.palette[..count].iter_mut().enumerate() {
            *value = self.vram[(base & !1023) | ((base + i) & 1023)];
        }
    }

    fn texel(&mut self, u: i32, v: i32) -> u16 {
        let d = &mut self.drawing;
        let depth = d.depth();
        let window = |value: i32, bits: u32| {
            let mask = (bits & 31) << 3;
            (value as u32 & 255 & !mask) | ((bits >> 7) & mask)
        };
        let u = window(u, d.window);
        let v = window(v, d.window >> 5);
        let x = ((d.mode & 15) * 64 + (u >> (2 - depth))) & 1023;
        let y = (d.mode & 16) * 16 + v;
        let tag = y * 1024 + (x & !3);
        let slot = d.texture_slot(tag);
        if d.tags[slot] != tag {
            self.credit -= 4;
            d.tags[slot] = tag;
            d.texture[slot].copy_from_slice(&self.vram[tag as usize..][..4]);
        }
        let word = d.texture[slot][(x & 3) as usize];
        match depth {
            0 => d.palette[((word >> ((u & 3) * 4)) & 15) as usize],
            1 => d.palette[((word >> ((u & 1) * 8)) & 255) as usize],
            _ => word,
        }
    }

    fn plot(&mut self, op: u8, x: i32, y: i32, attr: [i32; 5]) {
        const DITHER: [[i32; 4]; 4] = [
            [-4, 0, -3, 1],
            [2, -2, 3, -1],
            [-3, 1, -4, 0],
            [3, -1, 2, -2],
        ];
        let line = (0x40..0x60).contains(&op);
        let textured = !line && op & 4 != 0;
        let tex = if textured {
            self.texel(attr[3], attr[4])
        } else {
            0x8000
        };
        if tex == 0 {
            return;
        }
        let index = y as usize * 1024 + x as usize;
        let mode = self.drawing.mode;
        let dither = if mode & 512 != 0 && (line || (op < 0x40 && op & 0x14 != 0)) {
            DITHER[y as usize & 3][x as usize & 3]
        } else {
            0
        };
        let mut pixel = if textured { tex & 0x8000 } else { 0 };
        for (i, &color) in attr[..3].iter().enumerate() {
            let shift = 5 * i;
            let channel = i32::from((tex >> shift) & 31);
            let mut fore = if textured && op & 1 != 0 {
                channel
            } else {
                let intensity = if textured {
                    (channel * color) >> 4
                } else {
                    color
                };
                ((intensity + dither) >> 3).clamp(0, 31)
            };
            if op & 2 != 0 && tex & 0x8000 != 0 {
                let back = i32::from((self.vram[index] >> shift) & 31);
                fore = match (mode >> 5) & 3 {
                    0 => (fore + back) / 2,
                    1 => (back + fore).min(31),
                    2 => (back - fore).max(0),
                    _ => (back + fore / 4).min(31),
                };
            }
            pixel |= (fore as u16) << shift;
        }
        self.store(index, pixel);
    }

    pub(super) fn rectangle(&mut self, op: u8, words: &[u32]) {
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
        for y in top.max(y0)..bottom.min(y0 + h) {
            if self.skip_row(y as u32) {
                continue;
            }
            self.credit -= end - start;
            if op & 2 != 0 || self.drawing.mask & 2 != 0 {
                self.credit -= (end + 1) / 2 - start / 2;
            }
            for x in start..end {
                let mut attr = point.attr;
                attr[3] += (x - x0) * du;
                attr[4] += (y - y0) * dv;
                self.plot(op, x, y, attr);
            }
        }
    }

    pub(super) fn line(&mut self, op: u8, words: &[u32]) {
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
        for i in 0..=len {
            let x = (a.x + (((1_i64 << 31) - 1024 + step_x * i64::from(i)) >> 32) as i32) & 2047;
            let y = (a.y
                + (((1_i64 << 31) - 1024 * i64::from(dy < 0) + step_y * i64::from(i)) >> 32)
                    as i32)
                & 2047;
            if x < left || x >= right || y < top || y >= bottom || self.skip_row(y as u32) {
                continue;
            }
            let attr = std::array::from_fn(|c| {
                let slope = ((b.attr[c] - a.attr[c]) << 12) / len.max(1);
                a.attr[c] + ((2048 + slope * i) >> 12)
            });
            self.plot(op, x, y, attr);
        }
    }

    pub(super) fn polygon(&mut self, op: u8, words: &[u32]) {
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
        for i in first..3 {
            let has_color = i == 0 || shaded;
            let rgb = words[pos];
            pos += usize::from(has_color);
            let mut point = self.drawing.vertex(words[pos], rgb, words[pos + 1]);
            if !has_color {
                point.attr[..3].copy_from_slice(&vertices[0].attr[..3]);
            }
            vertices[i] = point;
            pos += 1 + usize::from(textured);
        }
        if !second && op & 8 != 0 {
            self.pending = Pending::Quad(op, [vertices[1], vertices[2]]);
        }
        self.triangle(op, vertices);
    }

    fn triangle(&mut self, op: u8, mut v: [Vertex; 3]) {
        let [a, b, c] = v;
        let core = if b.x <= a.x {
            if c.x <= b.x { c } else { b }
        } else if c.x < a.x {
            c
        } else {
            a
        };
        v.sort_by_key(|p| p.y);
        let [a, b, c] = v;
        if c.y - a.y >= 512 || a.x.max(b.x).max(c.x) - core.x >= 1024 {
            return;
        }
        let area = (b.x - a.x) * (c.y - a.y) - (c.x - a.x) * (b.y - a.y);
        if area == 0 {
            return;
        }
        // Quantize each derivative separately, then seed at the leftmost vertex.
        let slopes: [(i64, i64); 5] = std::array::from_fn(|i| {
            let db = b.attr[i] - a.attr[i];
            let dc = c.attr[i] - a.attr[i];
            let slope = |n| (i64::from(n) << 12) / i64::from(area);
            (
                slope(db * (c.y - a.y) - dc * (b.y - a.y)),
                slope(dc * (b.x - a.x) - db * (c.x - a.x)),
            )
        });
        let [left, top, right, bottom] = self.drawing.bounds();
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
            let base = edge(a, c, raw_y);
            let side = if raw_y < b.y {
                edge(a, b, raw_y)
            } else {
                edge(b, c, raw_y)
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
            for x in start..end {
                let attr = std::array::from_fn(|i| {
                    let (dx, dy) = slopes[i];
                    let delta =
                        dx * i64::from(raw_x + x - x0 - core.x) + dy * i64::from(raw_y - core.y);
                    (core.attr[i] + ((2048 + delta) >> 12) as i32) & 255
                });
                self.plot(op, x, y, attr);
            }
        }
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

fn edge(a: Vertex, b: Vertex, y: i32) -> i32 {
    let dx = step(b.x - a.x, b.y - a.y) * i64::from(y - a.y);
    a.x + (((1_i64 << 32) - 2048 + dx) >> 32) as i32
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
            if tag != u32::MAX && (tag & !0x7fffc != 0 || d.texture_slot(tag) != slot) {
                return Err(Error::new(
                    offset,
                    Kind::Invariant("invalid GPU texture tag"),
                ));
            }
        }
        Ok(d)
    }
}
