//! Native-resolution drawing; all primitives and GP0 transfers share VRAM.
mod loose;
mod raster;

use super::canvas::{Canvas, Clut, Op, Pen};
use super::enhanced::{
    Enhanced, Geometry, Source,
    prim::{Corner, Prim, Target, triangle_area},
};
use super::{Gpu, Pending};
use crate::precision::Precise;
pub(super) use loose::Scratch;
#[cfg(feature = "hardware")]
pub(super) use raster::DITHER;
pub(super) use raster::{Paint, Span, color};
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

#[derive(Clone, Default)]
pub(super) struct Drawing {
    pub mode: u32,
    pub mask: u32,
    pub window: u32,
    pub clip: [u32; 2],
    pub offset: u32,
    pub allow_disable: bool,
}

fn texture_depth(mode: u32) -> u32 {
    ((mode >> 7) & 3).min(2)
}

fn signed(value: u32) -> i32 {
    ((value << 21) as i32) >> 21
}

impl Drawing {
    pub fn depth(&self) -> u32 {
        texture_depth(self.mode)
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
    /// Draw, now or on the other thread. `area` is roughly how many pixels
    /// change, if the cost does not tell.
    pub(super) fn perform(&mut self, op: Op, area: i32) {
        let estimate = self.loose.then(|| op.estimate());
        self.credit -= if self.worker.away() {
            self.worker.record(op, area, estimate)
        } else {
            op.run(&mut self.canvas, &[]);
            let cost = std::mem::take(&mut self.canvas.cache.keys.cost);
            estimate.unwrap_or(cost)
        };
    }

    pub(super) fn set_mode(&mut self, word: u32) {
        let d = &mut self.drawing;
        let mode = word & if d.allow_disable { 0x3fff } else { 0x37ff };
        let old = std::mem::replace(&mut d.mode, mode);
        if (mode ^ old) & 0x81f != 0 || (mode & 0x180 == 0) != (old & 0x180 == 0) {
            self.perform(Op::ForgetTexture, 0);
        }
    }

    fn palette(&mut self, clut: u32) {
        if let Some(clut) = Clut::new(clut, &self.drawing)
            && self.palette != Some(clut)
        {
            self.palette = Some(clut);
            self.perform(Op::Palette(clut), 0);
        }
    }

    fn style(&self, op: u8) -> Style {
        Style::new(&self.drawing, op, self.skipped_rows())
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
        let [left, _, right, _] = self.drawing.bounds();
        if right.min(x0 + w) <= left.max(x0) {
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
        let rectangle = Rectangle {
            style: self.style(op),
            corner: [x0, y0],
            size: [w, h],
            attr: point.attr,
            step: [du, dv],
        };
        self.perform(Op::Rectangle(rectangle), 0);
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
        let line = Line {
            style: self.style(op),
            a,
            b,
        };
        self.perform(Op::Line(line), len);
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
            self.set_mode((self.drawing.mode & 0x3600) | (page & 0x9ff));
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
        let half = match self.pending {
            _ if second => Half::Second,
            Pending::Quad(..) => Half::First,
            _ => Half::Neither,
        };
        self.triangle(op, vertices, positions, half);
    }

    /// `words` are the places of the positions in the command.
    fn triangle(&mut self, op: u8, v: [Vertex; 3], words: [usize; 3], half: Half) {
        let mut triangle = Triangle {
            style: self.style(op),
            corners: v,
            half,
            precise: None,
            whole: false,
        };
        if let Some(e) = &mut self.enhancement {
            // On screen, like the packed ones.
            let [x, y] = [0, 11].map(|bit| f64::from(signed(self.drawing.offset >> bit)));
            let vertices = e.vertices.triangle(words, half == Half::Second);
            let precise = vertices.map(|vertex| {
                vertex.map(|v| Precise {
                    x: v.x + x,
                    y: v.y + y,
                    z: v.z,
                })
            });
            triangle.precise = precise.iter().any(Option::is_some).then(|| precise.into());
            triangle.whole = e.vertices.whole;
        }
        let size = |p: [i32; 3]| p.iter().max().unwrap() - p.iter().min().unwrap();
        if size(v.map(|p| p.y)) < 512 && size(v.map(|p| p.x)) < 1024 {
            self.perform(Op::Triangle(triangle), 0);
        } else if half == Half::Second && self.enhancement.is_some() {
            self.perform(Op::Held(triangle.whole), 0);
        }
    }
}

/// The registers that a draw depends on.
#[derive(Clone, Copy)]
pub(super) struct Style {
    pub op: u8,
    pub mode: u32,
    pub window: u32,
    pub paint: Paint,
    /// Left, top, right, bottom.
    pub bounds: [i32; 4],
    /// Parity of the rows on display, if those are to be left alone.
    pub skip: Option<u32>,
}

impl Style {
    fn new(drawing: &Drawing, op: u8, skip: Option<u32>) -> Self {
        Self {
            op,
            mode: drawing.mode,
            window: drawing.window,
            paint: Paint::new(drawing, op),
            bounds: drawing.bounds(),
            skip,
        }
    }

    fn depth(&self) -> u32 {
        texture_depth(self.mode)
    }

    fn skips(&self, y: i32) -> bool {
        self.skip == Some(y as u32 & 1)
    }

    /// How many of the pixels in an area are drawn.
    fn drawn(&self, pixels: i32) -> i32 {
        if self.skip.is_some() {
            pixels / 2
        } else {
            pixels
        }
    }

    /// What this many pixels cost without their texture.
    fn fill(&self, pixels: i32) -> i32 {
        let blending = if self.reads_back() { pixels / 2 } else { 0 };
        pixels + blending
    }

    /// Whether pixels depend on what was there.
    fn reads_back(&self) -> bool {
        self.op & 2 != 0 || self.paint.check != 0
    }

    /// Issue the same draw to the enhanced picture. Call this before drawing
    /// natively, while VRAM still holds what the primitive's texels read.
    /// `area` contains every native pixel that may change, if it is on screen.
    fn enhance(
        &self,
        picture: &mut Enhanced,
        source: Source<'_>,
        area: [i32; 4],
        perspective: bool,
        resolve: impl FnOnce(&Target<'_>) -> Option<Prim>,
    ) {
        let target = Target {
            style: self,
            skip: self.skip.filter(|_| !picture.settings.deinterlace),
            shift: picture.shift(),
            perspective,
        };
        if let Some(prim) = resolve(&target) {
            picture.draw(&prim, source);
        }
        let [x0, y0, x1, y1] = area;
        let [left, top, right, bottom] = self.bounds;
        let (x0, y0) = (x0.max(left), y0.max(top));
        picture.touch([x0, y0, x1.min(right) - x0, y1.min(bottom) - y0]);
    }
}

pub(super) struct Rectangle {
    style: Style,
    corner: [i32; 2],
    size: [i32; 2],
    attr: [i32; 5],
    /// Of U along X, and V along Y.
    step: [i32; 2],
}

impl Rectangle {
    /// See [`loose`].
    pub fn draw_loosely(&self, canvas: &mut Canvas) {
        canvas.draw_loosely(&self.style, |pen| self.draw(pen));
    }

    pub fn draw(&self, pen: &mut impl Pen) {
        let [x0, y0] = self.corner;
        let [w, h] = self.size;
        let [du, dv] = self.step;
        let [left, top, right, bottom] = self.style.bounds;
        let start = left.max(x0);
        let end = right.min(x0 + w);
        for y in top.max(y0)..bottom.min(y0 + h) {
            if self.style.skips(y) {
                continue;
            }
            pen.charge(end - start);
            if self.style.reads_back() {
                pen.charge((end + 1) / 2 - start / 2);
            }
            let mut attr = self.attr;
            attr[3] += (start - x0) * du;
            attr[4] += (y - y0) * dv;
            let mut span = Span::new(attr);
            span.dx[3] = (du as u32) << 12;
            pen.span(&self.style, y, start..end, span);
        }
    }

    /// Roughly what [`Self::draw`] charges.
    pub fn estimate(&self) -> i32 {
        let ([x, y], [w, h]) = (self.corner, self.size);
        let [left, top, right, bottom] = self.style.bounds;
        let width = (right.min(x + w) - left.max(x)).max(0);
        let height = (bottom.min(y + h) - top.max(y)).max(0);
        let pixels = self.style.drawn(width * height);
        // A line takes four clocks and has 16, 8 or 4 texels, never stretched.
        let lines = if self.style.op & 4 != 0 {
            pixels >> (2 - self.style.depth())
        } else {
            0
        };
        self.style.fill(pixels) + lines
    }

    pub fn enhance(&self, picture: &mut Enhanced, source: Source<'_>) {
        let ([x, y], [w, h]) = (self.corner, self.size);
        let area = [x, y, x + w, y + h];
        self.style.enhance(picture, source, area, false, |target| {
            let [du, dv] = self.step.map(|d| i64::from(d) << 12);
            let attr = self.attr;
            let mut slopes = [[0; 2]; 5];
            slopes[3][0] = du;
            slopes[4][1] = dv;
            target.rectangle(Vertex { x, y, attr }, [w, h], slopes)
        });
    }
}

/// From left to right.
pub(super) struct Line {
    style: Style,
    a: Vertex,
    b: Vertex,
}

impl Line {
    fn len(&self) -> i32 {
        (self.b.x - self.a.x).max((self.b.y - self.a.y).abs())
    }

    fn slopes(&self) -> [i32; 3] {
        let len = self.len().max(1);
        std::array::from_fn(|c| ((self.b.attr[c] - self.a.attr[c]) << 12) / len)
    }

    fn points(&self) -> impl Iterator<Item = [i32; 2]> + use<> {
        let (a, len) = (self.a, self.len());
        let dy = self.b.y - a.y;
        let step_x = step(self.b.x - a.x, len.max(1));
        let step_y = step(dy, len.max(1));
        (0..=len).map(move |i| {
            let x = a.x + (((1_i64 << 31) - 1024 + step_x * i64::from(i)) >> 32) as i32;
            let bias = 1024 * i64::from(dy < 0);
            let y = a.y + (((1_i64 << 31) - bias + step_y * i64::from(i)) >> 32) as i32;
            [x & 2047, y & 2047]
        })
    }

    pub fn draw(&self, vram: &mut [u16]) {
        let [left, top, right, bottom] = self.style.bounds;
        let slopes = self.slopes();
        for (i, [x, y]) in (0..).zip(self.points()) {
            if x < left || x >= right || y < top || y >= bottom || self.style.skips(y) {
                continue;
            }
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::GpuRasterPixels, 1);
            let rgb = std::array::from_fn(|c| self.a.attr[c] + ((2048 + slopes[c] * i) >> 12));
            let pixel = &mut vram[y as usize * 1024 + x as usize];
            self.style.paint.line_pixel(pixel, x, y, rgb);
        }
    }

    // Scaled lines keep the console's thickness and staircase. Each straight
    // run of pixels is a rectangle whose color steps along its long side.
    pub fn enhance(&self, picture: &mut Enhanced, source: Source<'_>) {
        let slopes = self.slopes();
        let mut issue = |run: Run| {
            self.style
                .enhance(picture, source, run.area(), false, |target| {
                    run.resolve(target, self.a.attr, slopes)
                });
        };
        let mut run: Option<Run> = None;
        for (i, point) in (0..).zip(self.points()) {
            if run.as_mut().is_some_and(|run| run.extend(point)) {
                continue;
            }
            if let Some(run) = run.replace(Run::new(i, point)) {
                issue(run);
            }
        }
        if let Some(run) = run {
            issue(run);
        }
    }
}

/// Which part of a quad a triangle is.
#[derive(Clone, Copy, PartialEq)]
enum Half {
    Neither,
    First,
    Second,
}

#[derive(Clone)]
pub(super) struct Triangle {
    style: Style,
    corners: [Vertex; 3],
    half: Half,
    // Only for the enhanced picture: unrounded corners on screen, and whether
    // every one so far is known, also of the quad's other half.
    precise: Option<Box<[Option<Precise>; 3]>>,
    whole: bool,
}

impl Triangle {
    pub fn enhance(&self, picture: &mut Enhanced, source: Source<'_>) {
        if self.half == Half::Second {
            Self::enhance_held(picture, source, self.whole);
        }
        // Hold a quad's first half if its texture could follow depth, because
        // that takes all four corners. The console draws its own half
        // meanwhile. That shows if the quad's texture is itself, or if the
        // display gets to where it is being drawn: the enhanced half is then
        // late, as on a slower GPU.
        let perspective = self.perspective(picture, self.whole);
        let held = self.half == Half::First && self.style.op & 4 != 0 && perspective;
        self.issue(picture, source, perspective, held);
        if held {
            picture.held = Some(self.clone());
        }
    }

    /// Draw the first half of a quad once its last corner is known, or if
    /// that will never arrive.
    pub fn enhance_held(picture: &mut Enhanced, source: Source<'_>, whole: bool) {
        if let Some(held) = picture.held.take() {
            let perspective = held.perspective(picture, whole);
            held.issue(picture, source, perspective, false);
        }
    }

    /// Roughly what [`Self::draw`] charges, without walking the rows.
    pub fn estimate(&self) -> i32 {
        let doubled = i64::from(self.across(|p| p.x, |p| p.y).abs());
        if doubled == 0 {
            return 0;
        }
        let [x0, y0, x1, y1] = triangle_area(self.corners);
        let [left, top, right, bottom] = self.style.bounds;
        let width = (x1.min(right) - x0.max(left)).max(0);
        let height = (y1.min(bottom) - y0.max(top)).max(0);
        let (all, visible) = ((x1 - x0) * (y1 - y0), width * height);
        // The same share of the triangle is visible as of its bounds. That is
        // wrong for one, but evens out over a frame.
        let mut area = doubled / 2;
        if visible < all {
            area = area * i64::from(visible) / i64::from(all);
        }
        let pixels = self.style.drawn(area as i32);
        // Shading and textures cost the same whether they blend or not.
        let fill = if self.style.op & 0x14 != 0 {
            pixels * 2
        } else {
            self.style.fill(pixels)
        };
        fill + self.estimate_lines(pixels, doubled)
    }

    /// What the texture lines cost, given twice the area of the whole triangle.
    fn estimate_lines(&self, pixels: i32, doubled: i64) -> i32 {
        if self.style.op & 4 == 0 {
            return 0;
        }
        let depth = self.style.depth();
        // How often a step to the right reaches another line, and a step down.
        // Stretched textures stay on the same one for longer.
        let steps = |along: fn(&Vertex) -> i32| {
            let u = self.across(|p| p.attr[3], along).abs() >> (4 - depth);
            let v = self.across(|p| p.attr[4], along).abs();
            i64::from(u + v).min(doubled)
        };
        let fetched = i64::from(pixels) * steps(|p| p.y) / doubled * steps(|p| p.x) / doubled;
        // Shrunken textures reach a new line with every pixel, but other
        // shapes have often fetched it before.
        let most = if depth == 2 { pixels } else { pixels * 3 / 5 };
        (fetched as i32 * 4).min(most)
    }

    /// The cross product of two edges, by any two of what corners have.
    fn across(&self, x: fn(&Vertex) -> i32, y: fn(&Vertex) -> i32) -> i32 {
        let [a, b, c] = &self.corners;
        (x(b) - x(a)) * (y(c) - y(a)) - (x(c) - x(a)) * (y(b) - y(a))
    }

    // Mapping one half of a quad differently would tear its texture.
    fn perspective(&self, picture: &Enhanced, whole: bool) -> bool {
        picture.settings.geometry == Geometry::Perspective && whole
    }

    fn issue(&self, picture: &mut Enhanced, source: Source<'_>, perspective: bool, held: bool) {
        let area = triangle_area(self.corners);
        self.style
            .enhance(picture, source, area, perspective, |target| {
                let corners = std::array::from_fn(|i| Corner {
                    vertex: self.corners[i],
                    precise: self.precise.as_ref().and_then(|precise| precise[i]),
                });
                (!held).then(|| target.triangle(corners))?
            });
    }

    /// See [`loose`].
    pub fn draw_loosely(&self, canvas: &mut Canvas) {
        canvas.draw_loosely(&self.style, |pen| self.draw(pen));
    }

    pub fn draw(&self, pen: &mut impl Pen) {
        let op = self.style.op;
        let core = leftmost(self.corners);
        let mut v = self.corners;
        v.sort_by_key(|p| p.y);
        let [a, b, c] = v;
        let area = (b.x - a.x) * (c.y - a.y) - (c.x - a.x) * (b.y - a.y);
        if area == 0 {
            return;
        }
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
        let [left, top, right, bottom] = self.style.bounds;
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
                pen.charge(2);
                continue;
            }
            if self.style.skips(y) {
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
            pen.charge(if op & 0x14 != 0 {
                width * 2
            } else if self.style.reads_back() {
                width + (width + 1) / 2
            } else {
                width
            });
            let x_offset = (raw_x + start - x0 - core.x) as u32;
            let y_offset = (raw_y - core.y) as u32;
            let attr = std::array::from_fn(|i| {
                origin.attr[i]
                    .wrapping_add(origin.dx[i].wrapping_mul(x_offset))
                    .wrapping_add(dy[i].wrapping_mul(y_offset))
            });
            pen.span(
                &self.style,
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

    fn resolve(self, target: &Target<'_>, color: [i32; 5], slopes: [i32; 3]) -> Option<Prim> {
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
        let mut prim = target.rectangle(origin, [right - x, bottom - y], steps)?;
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
    const SIZE: usize = 6 * u32::SIZE + bool::SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.mode)?;
        w.write(&self.mask)?;
        w.write(&self.window)?;
        w.write(&self.clip)?;
        w.write(&self.offset)?;
        w.write(&self.allow_disable)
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
        };
        if d.mode > 0x3fff
            || d.mask > 3
            || d.window > 0xfffff
            || d.clip.iter().any(|&v| v > 0xfffff)
            || d.offset > 0x3fffff
        {
            return Err(Error::new(
                offset,
                Kind::Invariant("invalid GPU drawing registers"),
            ));
        }
        Ok(d)
    }
}
