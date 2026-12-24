//! Resolved draws for the enhanced picture, independent of who rasterizes them.
//!
//! Everything a pixel needs is integer arithmetic on 32-bit lanes relative to
//! a [`TILE`], so every renderer of a [`Prim`] produces the same bits.
//! With native vertices, the top-left subpixel of each native pixel evaluates
//! exactly the stock rasterizer's coverage, color and texel.
use super::super::draw::{Drawing, Paint, Vertex, leftmost};
use crate::precision::Precise;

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

    /// Columns of row `y` inside this half plane.
    fn clip(self, y: i32, [start, end]: [i32; 2]) -> [i32; 2] {
        let c = self.at(0, y);
        let a = i64::from(self.a);
        let bound = |v: i64| v.clamp(i64::from(start), i64::from(end)) as i32;
        match a.signum() {
            1 => [bound(-c.div_euclid(a)), end],
            -1 => [start, bound(c.div_euclid(-a) + 1)],
            _ if c < 0 => [start, start],
            _ => [start, end],
        }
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
    pub drawing: &'a Drawing,
    pub skip: Option<u32>,
    pub shift: u32,
    /// Correct textures for depth where it is known.
    pub perspective: bool,
}

impl Target<'_> {
    fn clip(&self, [x0, y0, x1, y1]: [i32; 4]) -> Option<[i32; 4]> {
        let [left, top, right, bottom] = self.drawing.bounds().map(|v| v << self.shift);
        let bounds = [x0.max(left), y0.max(top), x1.min(right), y1.min(bottom)];
        (bounds[0] < bounds[2] && bounds[1] < bounds[3]).then_some(bounds)
    }

    fn texture(&self, op: u8, perspective: Option<Perspective>) -> Option<Texture> {
        (op & 4 != 0).then_some(Texture {
            mode: self.drawing.mode,
            window: self.drawing.window,
            raw: op & 1 != 0,
            perspective,
        })
    }

    /// An unrotated rectangle whose attributes step once per native pixel.
    pub fn rectangle(
        &self,
        op: u8,
        origin: Vertex,
        size: [i32; 2],
        slopes: [[i64; 2]; 5],
    ) -> Option<Prim> {
        let Vertex { x, y, attr } = origin;
        let bounds = [x, y, x + size[0], y + size[1]].map(|v| v << self.shift);
        Some(Prim {
            bounds: self.clip(bounds)?,
            edges: Default::default(),
            paint: Paint::new(self.drawing, op),
            skip: self.skip,
            attr: std::array::from_fn(|i| Attribute::native(attr[i], slopes[i], [x, y], 0)),
            native_color: true,
            native_uv: true,
            // Bit 2 of a line's opcode does not select a texture.
            texture: if op >= 0x60 {
                self.texture(op, None)
            } else {
                None
            },
        })
    }

    pub fn triangle(&self, op: u8, corners: [Corner; 3]) -> Option<Prim> {
        // Positions wrap at signed 11 bits. The size limits leave at most
        // one of the two images of a triangle on screen.
        let native = corners.map(|c| c.vertex);
        let wrap = |axis: fn(&Vertex) -> i32| {
            2048 * i32::from(native.iter().map(axis).min().unwrap_or(0) < -1024)
        };
        let image = [wrap(|v| v.x), wrap(|v| v.y)];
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
        let precise = corners.iter().any(|c| c.precise.is_some());
        let mut attr = if precise {
            precise_attributes(points, area, native)
        } else {
            native_attributes(native, image, self.shift)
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
        Some(Prim {
            bounds,
            edges: edges(points, area),
            paint: Paint::new(self.drawing, op),
            skip: self.skip,
            attr,
            native_color: false,
            native_uv,
            texture: self.texture(
                op,
                if self.perspective {
                    perspective(points, area, corners)
                } else {
                    None
                },
            ),
        })
    }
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
fn native_attributes(v: [Vertex; 3], image: [i32; 2], shift: u32) -> [Attribute; 5] {
    let core = leftmost(v);
    let [a, b, c] = v;
    let area = i64::from((b.x - a.x) * (c.y - a.y) - (c.x - a.x) * (b.y - a.y));
    let origin = [core.x + image[0], core.y + image[1]];
    std::array::from_fn(|i| {
        let db = b.attr[i] - a.attr[i];
        let dc = c.attr[i] - a.attr[i];
        let slope = |n: i32| (i64::from(n) << 12) / area;
        let slopes = [
            slope(db * (c.y - a.y) - dc * (b.y - a.y)),
            slope(dc * (b.x - a.x) - db * (c.x - a.x)),
        ];
        Attribute::native(core.attr[i], slopes, origin, shift)
    })
}

// Gradient per scaled pixel of values at three subpixel positions.
fn gradient(p: [[i64; 2]; 3], area: i64, values: [i64; 3], bits: u32) -> [i128; 2] {
    let [a, b, c] = p;
    let [db, dc] = [values[1] - values[0], values[2] - values[0]].map(i128::from);
    let slope = |n: i128| ((n * i128::from(SUB)) << bits) / i128::from(area);
    let d = |v: i64| i128::from(v);
    [
        slope(db * d(c[1] - a[1]) - dc * d(b[1] - a[1])),
        slope(dc * d(b[0] - a[0]) - db * d(c[0] - a[0])),
    ]
}

fn precise_attributes(p: [[i64; 2]; 3], area: i64, v: [Vertex; 3]) -> [Attribute; 5] {
    std::array::from_fn(|i| {
        let values = v.map(|v| i64::from(v.attr[i]));
        let [dx, dy] = gradient(p, area, values, 24);
        let offset = (dx * i128::from(p[0][0]) + dy * i128::from(p[0][1])) >> 8;
        Attribute {
            base: ((i128::from(values[0]) << 24) + (1 << 23) - offset) as u32,
            dx: dx as u32,
            dy: dy as u32,
        }
    })
}

fn perspective(p: [[i64; 2]; 3], area: i64, corners: [Corner; 3]) -> Option<Perspective> {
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
        let [dx, dy] = gradient(p, area, values, PLANE_BITS);
        let offset = (dx * i128::from(p[0][0]) + dy * i128::from(p[0][1])) >> 8;
        Plane {
            c: ((i128::from(values[0]) << PLANE_BITS) - offset) as i64,
            dx: dx as i64,
            dy: dy as i64,
        }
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
        }
    }

    /// Covered columns of a scaled row, empty when start >= end.
    pub fn span(&self, y: i32) -> [i32; 2] {
        let mut span = [self.bounds[0], self.bounds[2]];
        for edge in &self.edges {
            span = edge.clip(y, span);
        }
        span
    }
}
