//! Resolved draws for the enhanced picture, independent of who rasterizes them.
//!
//! Everything a pixel needs in software is integer arithmetic on 32-bit lanes
//! relative to a [`TILE`], so any CPU and number of threads produces the same
//! bits. The GPU takes the vertices instead; see scene.rs.
//! With native vertices, the top-left subpixel of each native pixel evaluates
//! exactly the stock rasterizer's coverage, color and texel.
use super::super::draw::{Paint, Style, Vertex, leftmost};
use crate::precision::Precise;
use std::ops::Range;

/// Edge of the square that anchors perspective interpolation, in subpixels.
pub(in crate::gpu) const TILE: i32 = 32;

// Vertex positions carry 8 fraction bits below a scaled pixel.
const SUB: i64 = 256;
// Perspective planes carry 8 fraction bits until they reach a tile's anchor.
const PLANE_BITS: u32 = 8;
// 1/Z of the nearest vertex. Twice its reciprocal weight times an 8-bit
// texel coordinate still fits a signed word.
const NEAREST: f64 = 4_194_304.;

/// Half plane `x * a + y * b + c >= 0` over scaled pixels.
#[derive(Clone, Copy, Default)]
pub(in crate::gpu) struct Edge {
    pub a: i32,
    pub b: i32,
    pub c: i64,
}

impl Edge {
    pub fn at(self, x: i32, y: i32) -> i64 {
        i64::from(self.a) * i64::from(x) + i64::from(self.b) * i64::from(y) + self.c
    }
}

/// Linear function whose value is only ever needed modulo 2^32.
#[derive(Clone, Copy, Default)]
pub(in crate::gpu) struct Plane {
    c: i64,
    dx: i64,
    dy: i64,
}

impl Plane {
    pub fn at(self, x: i32, y: i32) -> i32 {
        let value = self
            .c
            .wrapping_add(self.dx.wrapping_mul(i64::from(x)))
            .wrapping_add(self.dy.wrapping_mul(i64::from(y)));
        (value >> PLANE_BITS) as i32
    }

    pub fn slopes(self) -> [i32; 2] {
        [self.dx, self.dy].map(|v| (v >> PLANE_BITS) as i32)
    }
}

/// Screen-linear 2/Z, (2U+1)/Z and (2V+1)/Z. The quotient is the texel under
/// the console's half-texel rounding, confined to the vertices' own texels.
#[derive(Clone, Copy)]
pub(in crate::gpu) struct Perspective {
    pub planes: [Plane; 3],
    pub low: [i32; 2],
    pub high: [i32; 2],
}

#[derive(Clone, Copy)]
pub(in crate::gpu) struct Texture {
    /// GP0(E1) page and depth bits, GP0(E2) window bits.
    pub mode: u32,
    pub window: u32,
    pub raw: bool,
    pub perspective: Option<Perspective>,
    /// First and last U, then V, that any pixel can sample.
    pub reach: [[i32; 2]; 2],
}

impl Texture {
    pub fn depth(&self) -> u32 {
        ((self.mode >> 7) & 3).min(2)
    }
}

/// 8.24 fixed point: wrapping arithmetic keeps exactly the console's bits.
#[derive(Clone, Copy, Default)]
pub(in crate::gpu) struct Attribute {
    pub base: u32,
    pub dx: u32,
    pub dy: u32,
}

impl Attribute {
    #[inline]
    pub fn at(self, x: i32, y: i32) -> u32 {
        self.base
            .wrapping_add(self.dx.wrapping_mul(x as u32))
            .wrapping_add(self.dy.wrapping_mul(y as u32))
    }

    fn constant(value: u32) -> Self {
        Self {
            base: (value << 24) + (1 << 23),
            ..Self::default()
        }
    }

    // `slopes` hold 12 fraction bits per native pixel around `(x, y)`.
    fn native(value: i32, slopes: [i64; 2], [x, y]: [i32; 2], shift: u32) -> Self {
        let [dx, dy] = slopes.map(|s| ((s << 12) >> shift) as u32);
        let base = ((value as u32) << 24).wrapping_add(1 << 23);
        Self {
            base: base
                .wrapping_sub(dx.wrapping_mul((x << shift) as u32))
                .wrapping_sub(dy.wrapping_mul((y << shift) as u32)),
            dx,
            dy,
        }
    }
}

/// A triangle's corner for GPUs, which interpolate from there.
#[cfg(feature = "hardware")]
#[derive(Clone, Copy)]
pub(in crate::gpu) struct Point {
    /// Scaled pixels.
    pub at: [f32; 2],
    /// Relative to the others, or 1 without a depth to follow.
    pub depth: f32,
    /// R, G, B, U, V.
    pub attr: [i32; 5],
}

/// One ordered write to the scaled picture.
#[derive(Clone)]
pub(in crate::gpu) struct Prim {
    /// Clipped left, top, right, bottom in scaled pixels.
    pub bounds: [i32; 4],
    pub edges: [Edge; 3],
    pub paint: Paint,
    /// Parity of native rows that an interlaced draw leaves alone.
    pub skip: Option<u32>,
    /// R, G, B, U, V.
    pub attr: [Attribute; 5],
    /// Step color or UV once per native pixel instead of per scaled pixel.
    pub native_color: bool,
    pub native_uv: bool,
    pub texture: Option<Texture>,
    /// Corners of a triangle, or nothing for a rectangle.
    #[cfg(feature = "hardware")]
    pub corners: Option<[Point; 3]>,
    /// The drawing area if it cuts off a part of the triangle.
    #[cfg(feature = "hardware")]
    pub clip: Option<[i32; 4]>,
}

/// A vertex at its native position, with the position the GTE computed
/// before rounding if it is known to be the same vertex.
#[derive(Clone, Copy)]
pub(in crate::gpu) struct Corner {
    pub vertex: Vertex,
    /// Includes the drawing offset, so it is comparable to `vertex`.
    pub precise: Option<Precise>,
}

/// Registers that every kind of draw latches.
#[derive(Clone, Copy)]
pub(in crate::gpu) struct Target<'a> {
    pub style: &'a Style,
    pub skip: Option<u32>,
    pub shift: u32,
    /// Correct textures for depth where it is known.
    pub perspective: bool,
}

impl Target<'_> {
    fn clip(&self, [x0, y0, x1, y1]: [i32; 4]) -> Option<[i32; 4]> {
        let [left, top, right, bottom] = self.style.bounds.map(|v| v << self.shift);
        let bounds = [x0.max(left), y0.max(top), x1.min(right), y1.min(bottom)];
        (bounds[0] < bounds[2] && bounds[1] < bounds[3]).then_some(bounds)
    }

    fn texture(&self, perspective: Option<Perspective>, corners: [[i32; 2]; 2]) -> Option<Texture> {
        // Coordinates wrap at 8 bits, before the window rearranges them.
        let reach = corners.map(|[low, high]| {
            if low < 0 || high > 255 || self.style.window & 0xf_ffff != 0 {
                [0, 255]
            } else {
                [low, high]
            }
        });
        (self.style.op & 4 != 0).then_some(Texture {
            mode: self.style.mode,
            window: self.style.window,
            raw: self.style.op & 1 != 0,
            perspective,
            reach,
        })
    }

    /// An unrotated rectangle whose attributes step once per native pixel.
    pub fn rectangle(&self, origin: Vertex, size: [i32; 2], slopes: [[i64; 2]; 5]) -> Option<Prim> {
        let Vertex { x, y, attr } = origin;
        let bounds = [x, y, x + size[0], y + size[1]].map(|v| v << self.shift);
        Some(Prim {
            bounds: self.clip(bounds)?,
            edges: Default::default(),
            paint: self.style.paint,
            skip: self.skip,
            attr: std::array::from_fn(|i| Attribute::native(attr[i], slopes[i], [x, y], 0)),
            native_color: true,
            native_uv: true,
            // Bit 2 of a line's opcode does not select a texture.
            texture: if self.style.op >= 0x60 {
                let last = |axis: usize| (size[axis] - 1) * (slopes[3 + axis][axis] >> 12) as i32;
                let reach = [0, 1].map(|axis| {
                    let (a, b) = (attr[3 + axis], attr[3 + axis] + last(axis));
                    [a.min(b), a.max(b)]
                });
                self.texture(None, reach)
            } else {
                None
            },
            #[cfg(feature = "hardware")]
            corners: None,
            #[cfg(feature = "hardware")]
            clip: None,
        })
    }

    pub fn triangle(&self, corners: [Corner; 3]) -> Option<Prim> {
        let op = self.style.op;
        let native = corners.map(|c| c.vertex);
        let image = image(native);
        let points = corners.map(|c| {
            let [x, y] = image.map(i64::from);
            let one = SUB << self.shift;
            match c.precise {
                Some(p) => [
                    (p.x * one as f64).floor() as i64 + x * one,
                    (p.y * one as f64).floor() as i64 + y * one,
                ],
                None => [
                    (i64::from(c.vertex.x) + x) * one,
                    (i64::from(c.vertex.y) + y) * one,
                ],
            }
        });
        let area = cross(points[0], points[1], points[2]);
        if area == 0 {
            return None;
        }
        let axis = |i: usize| {
            let values = points.map(|p| p[i]);
            let pixel = |v: i64| (v + SUB - 1).div_euclid(SUB) as i32;
            let low = values.into_iter().min().unwrap_or(0);
            let high = values.into_iter().max().unwrap_or(0);
            [pixel(low), pixel(high)]
        };
        let ([x0, x1], [y0, y1]) = (axis(0), axis(1));
        let bounds = self.clip([x0, y0, x1, y1])?;
        let gradient = Gradient::new(points, area);
        let perspective = if self.perspective && op & 4 != 0 {
            perspective(&gradient, corners)
        } else {
            None
        };
        // Without a depth to follow, corners that are on whole pixels anyway
        // draw as the console's do. That keeps sprites sharp.
        let precise = corners.iter().any(|c| {
            let [x, y] = [c.vertex.x, c.vertex.y].map(f64::from);
            c.precise
                .is_some_and(|p| perspective.is_some() || p.x != x || p.y != y)
        });
        // Raw textures ignore RGB, and depth replaces linear UV.
        let first = if op & 5 == 5 { 3 } else { 0 };
        let uv = op & 4 != 0 && perspective.is_none();
        let used = first..if uv { 5 } else { 3 };
        let mut attr = if precise {
            precise_attributes(&gradient, native, used)
        } else {
            native_attributes(native, image, self.shift, used)
        };
        let mut native_uv = false;
        if !precise && op & 4 != 0 {
            // A sprite drawn as a quad maps one texel to one native pixel.
            // Sampling between those pixels would smear it by half a texel
            // and reach past its last column.
            let steps = [attr[3].dx, attr[3].dy, attr[4].dx, attr[4].dy]
                .map(|d| d.wrapping_shl(self.shift));
            native_uv = steps
                .into_iter()
                .all(|d| d == 0 || d == 1 << 24 || d == (1_u32 << 24).wrapping_neg());
            if native_uv {
                for a in &mut attr[3..] {
                    a.dx = a.dx.wrapping_shl(self.shift);
                    a.dy = a.dy.wrapping_shl(self.shift);
                }
            }
        }
        // Pixels that share a native pixel's texel can lie outside the
        // triangle by less than one on each axis.
        let margin = 2 * i32::from(native_uv);
        let reach = [3, 4].map(|i| {
            let texels = native.map(|v| v.attr[i]);
            let low = texels.into_iter().min().unwrap_or(0);
            let high = texels.into_iter().max().unwrap_or(255);
            [low - margin, high + margin]
        });
        Some(Prim {
            bounds,
            edges: edges(points, area),
            paint: self.style.paint,
            skip: self.skip,
            attr,
            native_color: false,
            native_uv,
            texture: self.texture(perspective, reach),
            #[cfg(feature = "hardware")]
            corners: Some(std::array::from_fn(|i| Point {
                at: points[i].map(|p| p as f32 / SUB as f32),
                depth: match (perspective, corners[i].precise) {
                    (Some(_), Some(p)) => p.z as f32,
                    _ => 1.,
                },
                attr: native[i].attr,
            })),
            #[cfg(feature = "hardware")]
            clip: (bounds != [x0, y0, x1, y1]).then(|| self.style.bounds.map(|v| v << self.shift)),
        })
    }
}

// Positions wrap at signed 11 bits. The size limits leave at most one of the
// two images of a triangle on screen, at this offset.
fn image(v: [Vertex; 3]) -> [i32; 2] {
    let wrap = |axis: [i32; 3]| 2048 * i32::from(axis.into_iter().any(|p| p < -1024));
    [wrap(v.map(|v| v.x)), wrap(v.map(|v| v.y))]
}

/// Left, top, right, bottom of the console's pixels, without clipping.
pub(in crate::gpu) fn triangle_area(v: [Vertex; 3]) -> [i32; 4] {
    let [x, y] = image(v);
    let (xs, ys) = (v.map(|v| v.x + x), v.map(|v| v.y + y));
    let low = |p: [i32; 3]| p[0].min(p[1]).min(p[2]);
    let high = |p: [i32; 3]| p[0].max(p[1]).max(p[2]) + 1;
    [low(xs), low(ys), high(xs), high(ys)]
}

fn cross(a: [i64; 2], b: [i64; 2], c: [i64; 2]) -> i64 {
    (b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1])
}

// Left and top edges own the pixels they pass through, like the console.
fn edges(points: [[i64; 2]; 3], area: i64) -> [Edge; 3] {
    std::array::from_fn(|i| {
        let (p, q) = (points[i], points[(i + 1) % 3]);
        let a = -(q[1] - p[1]) * area.signum();
        let b = (q[0] - p[0]) * area.signum();
        let inclusive = a > 0 || (a == 0 && b > 0);
        let c = -(a * p[0] + b * p[1]) - i64::from(!inclusive);
        Edge {
            a: a as i32,
            b: b as i32,
            c: c.div_euclid(SUB),
        }
    })
}

// The stock rasterizer's quantized slopes, seeded at its leftmost vertex.
// Every supported scale divides the 12 extra fraction bits exactly.
fn native_attributes(
    v: [Vertex; 3],
    image: [i32; 2],
    shift: u32,
    used: Range<usize>,
) -> [Attribute; 5] {
    let core = leftmost(v);
    let [a, b, c] = v;
    let area = i64::from((b.x - a.x) * (c.y - a.y) - (c.x - a.x) * (b.y - a.y));
    let origin = [core.x + image[0], core.y + image[1]];
    std::array::from_fn(|i| {
        let db = b.attr[i] - a.attr[i];
        let dc = c.attr[i] - a.attr[i];
        if !used.contains(&i) || (db == 0 && dc == 0) {
            return Attribute::constant(a.attr[i] as u32);
        }
        let slope = |n: i32| (i64::from(n) << 12) / area;
        let slopes = [
            slope(db * (c.y - a.y) - dc * (b.y - a.y)),
            slope(dc * (b.x - a.x) - db * (c.x - a.x)),
        ];
        Attribute::native(core.attr[i], slopes, origin, shift)
    })
}

/// Slopes across a triangle of values given at its corners.
struct Gradient {
    origin: [i64; 2],
    // Subpixel offsets of the other corners from the first, over the area.
    b: [f64; 2],
    c: [f64; 2],
}

impl Gradient {
    fn new([a, b, c]: [[i64; 2]; 3], area: i64) -> Self {
        // Basic IEEE operations round alike on every machine.
        let scale = SUB as f64 / area as f64;
        let offset = |p: [i64; 2]| [0, 1].map(|i| (p[i] - a[i]) as f64 * scale);
        Self {
            origin: a,
            b: offset(b),
            c: offset(c),
        }
    }

    /// Value in column and row 0, then its change per scaled pixel, all with
    /// extra fraction bits. The first is only valid modulo 2^56.
    fn plane(&self, [a, b, c]: [i64; 3], bits: u32) -> [i64; 3] {
        let one = (1_u64 << bits) as f64;
        let (db, dc) = ((b - a) as f64 * one, (c - a) as f64 * one);
        let dx = (db * self.c[1] - dc * self.b[1]) as i64;
        let dy = (dc * self.b[0] - db * self.c[0]) as i64;
        let [x, y] = self.origin;
        let offset = dx.wrapping_mul(x).wrapping_add(dy.wrapping_mul(y)) >> SUB.trailing_zeros();
        [(a << bits).wrapping_sub(offset), dx, dy]
    }
}

fn precise_attributes(g: &Gradient, v: [Vertex; 3], used: Range<usize>) -> [Attribute; 5] {
    std::array::from_fn(|i| {
        let values = v.map(|v| i64::from(v.attr[i]));
        if !used.contains(&i) || values == [values[0]; 3] {
            return Attribute::constant(values[0] as u32);
        }
        let [base, dx, dy] = g.plane(values, 24).map(|v| v as u32);
        Attribute {
            base: base.wrapping_add(1 << 23),
            dx,
            dy,
        }
    })
}

fn perspective(g: &Gradient, corners: [Corner; 3]) -> Option<Perspective> {
    let mut depth = [0.; 3];
    for (z, corner) in depth.iter_mut().zip(&corners) {
        *z = corner.precise.map(|p| p.z).filter(|&z| z > 0.)?;
    }
    let near = depth[0].min(depth[1]).min(depth[2]);
    if depth == [near; 3] {
        return None;
    }
    let weight = depth.map(|z| ((near / z * NEAREST) as i64).max(1));
    let plane = |values: [i64; 3]| {
        let [c, dx, dy] = g.plane(values, PLANE_BITS);
        Plane { c, dx, dy }
    };
    let texel = |axis: usize| corners.map(|c| c.vertex.attr[3 + axis]);
    let over_z = |axis: usize| {
        let t = texel(axis);
        plane(std::array::from_fn(|i| weight[i] * i64::from(2 * t[i] + 1)))
    };
    let limit = |pick: fn(i32, i32) -> i32| {
        [0, 1].map(|axis| {
            let [a, b, c] = texel(axis);
            pick(pick(a, b), c)
        })
    };
    Some(Perspective {
        planes: [plane(weight.map(|w| 2 * w)), over_z(0), over_z(1)],
        low: limit(i32::min),
        high: limit(i32::max),
    })
}

impl Prim {
    /// Every pixel of a rectangle in scaled pixels.
    #[cfg(feature = "hardware")]
    pub fn area(bounds: [i32; 4]) -> Self {
        Self {
            bounds,
            ..Self::fill(0, [0; 4], None, 0)
        }
    }

    /// Ignores the mask, texture and clip registers, like GP0(02).
    pub fn fill(rgb: u32, [x, y, w, h]: [i32; 4], skip: Option<u32>, shift: u32) -> Self {
        let [r, g, b, _] = rgb.to_le_bytes();
        Self {
            bounds: [x, y, x + w, y + h].map(|v| v << shift),
            edges: Default::default(),
            paint: Paint::default(),
            skip,
            attr: [r, g, b, 0, 0].map(|v| Attribute {
                base: u32::from(v) << 24,
                ..Attribute::default()
            }),
            native_color: true,
            native_uv: true,
            texture: None,
            #[cfg(feature = "hardware")]
            corners: None,
            #[cfg(feature = "hardware")]
            clip: None,
        }
    }

    /// The color, if it is the same everywhere.
    pub fn flat(&self) -> Option<[i32; 3]> {
        let rgb = &self.attr[..3];
        rgb.iter()
            .all(|a| a.dx == 0 && a.dy == 0)
            .then(|| std::array::from_fn(|i| (rgb[i].base >> 24) as i32))
    }

    /// Rows with their covered columns, which are empty when start >= end.
    pub fn rows(&self) -> impl Iterator<Item = (i32, [i32; 2])> {
        let [left, top, right, bottom] = self.bounds;
        let mut sides = self.edges.map(|edge| Side::new(edge, top));
        (top..bottom).map(move |y| {
            let mut span = [i64::from(left), i64::from(right)];
            for side in &mut sides {
                side.clip(&mut span);
                side.step();
            }
            (y, span.map(|x| x as i32))
        })
    }
}

/// Where an edge crosses successive rows, without a division for each.
struct Side {
    // Sign of the edge's horizontal coefficient and its magnitude.
    sign: i64,
    divisor: i64,
    // Edge function in column 0, divided by the coefficient. Both remainders
    // are in 0..divisor. A horizontal edge keeps the plain value.
    value: [i64; 2],
    step: [i64; 2],
}

impl Side {
    fn new(edge: Edge, y: i32) -> Self {
        let divisor = i64::from(edge.a.unsigned_abs()).max(1);
        let divide = |v: i64| [v.div_euclid(divisor), v.rem_euclid(divisor)];
        Self {
            sign: i64::from(edge.a.signum()),
            divisor,
            value: divide(edge.at(0, y)),
            step: divide(i64::from(edge.b)),
        }
    }

    #[inline]
    fn clip(&self, [start, end]: &mut [i64; 2]) {
        let quotient = self.value[0];
        match self.sign {
            1 => *start = (*start).max(-quotient).min(*end),
            -1 => *end = (*end).min(quotient + 1).max(*start),
            _ if quotient < 0 => *end = *start,
            _ => (),
        }
    }

    #[inline]
    fn step(&mut self) {
        self.value[0] += self.step[0];
        self.value[1] += self.step[1];
        if self.value[1] >= self.divisor {
            self.value[1] -= self.divisor;
            self.value[0] += 1;
        }
    }
}
