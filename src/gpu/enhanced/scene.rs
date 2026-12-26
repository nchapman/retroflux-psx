//! Records resolved draws for a GPU that rasterizes triangles.
//!
//! gles.rs and vulkan.rs replay them, see passes.rs. Consecutive draws that
//! merge alike with what is below become one. A batch first shows lines of the
//! surface and keeps parts of it, then draws on top. It ends where a later
//! command needs scaled pixels that it would overwrite. Nothing here needs a
//! device or waits for one.
//!
//! GPUs interpolate and round in their own ways, so pixels may differ slightly
//! from software.rs. The console's own picture does not depend on them.
use super::cells::Cells;
use super::pages::{LAYERS, Pages, Uploads, WHITE};
use super::prim::{Prim, Texture};
use super::{Copy, Line, LineSource, MAX_ROWS, Rect, STRIDE, Shot, Source, unwrap};
use bytemuck::{Pod, Zeroable};
use std::ops::Range;

/// Batches to reuse the memory of.
const MAX_SPARE: usize = 8;
/// Vertices of a batch, which bounds how much there is to upload at once.
const MAX_VERTICES: usize = 1 << 17;
/// Decoded texels of a batch, unless a single draw needs more.
const MAX_TEXELS: usize = 1 << 22;
/// Work in a batch, see [`Draw::work`], but for its last draw. Drivers give up
/// on what takes too long, half a second for some, and leave it unfinished. A
/// Mali-G31 needs around 30 ms for a million of these.
const MAX_WORK: f32 = (1 << 23) as f32;
/// The work for a pixel that only replaces the one below, next to 1 for others.
const PLAIN_WORK: f32 = 1. / 3.;

/// Scaled pixels that are worth a draw of their own to small GPUs. Each costs
/// the CPU about as much as thousands of pixels do the GPU.
const MIN_SOLID: f32 = 8192.;

/// Samples lie on pixels' corners here but in their centers on GPUs. Some of
/// those disagree on who owns pixels right on an edge, so keep off them.
const CENTER: f32 = 0.5 - 1. / 64.;
/// Keeps texels off their edges, where rounding would decide.
const TEXEL: f32 = 1. / 64.;

/// How draws merge with the pixels below.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Merge {
    /// Replace them, except under transparent texels.
    Opaque,
    /// The same where nothing below has its mask set.
    Checked,
    /// Blend with transparent texels as the vertices say, and replace others.
    Mixed,
    /// Blend all, in this mode of the console.
    Blended(u32),
    /// The opaque texels of all, then the blended ones.
    Split(u32),
    /// Blend and check masks in the shader, with what the batch has kept.
    Careful,
    /// Pixels that the batch has kept.
    Kept,
    KeptChecked,
}

/// Which texels a draw shows. Many GPUs work out even pixels that later ones
/// hide where a shader might leave some alone.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Texels {
    /// Not those that are transparent.
    Visible,
    /// All, since none of them are transparent.
    Solid,
    /// All, even transparent ones.
    Every,
}

/// Bits of [`Vertex::style`].
pub(super) mod style {
    /// Scale of colors: 5 bits of texels by 8 of light, none, or light alone.
    pub const MODULATED: u32 = 0;
    pub const RAW: u32 = 1;
    pub const PLAIN: u32 = 2;
    /// Set the mask, whatever the texel's.
    pub const FORCE: u32 = 1 << 2;
    pub const BLEND: u32 = 1 << 4;
    pub const MODE: u32 = 5;
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub(super) struct Vertex {
    /// Scaled pixels and depth.
    pub at: [f32; 3],
    /// Texels, or scaled pixels of another image.
    pub uv: [f32; 2],
    pub color: [u8; 4],
    pub layer: u16,
    pub style: u16,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Draw {
    pub merge: Merge,
    pub dither: bool,
    pub texels: Texels,
    /// Parity of native rows to leave alone.
    pub skip: Option<u32>,
    /// Left, top, right, bottom of all that it may change.
    pub area: [i32; 4],
    clip: Option<[i32; 4]>,
    pub first: usize,
    pub count: usize,
    /// About how many scaled pixels it covers.
    pixels: f32,
}

#[cfg(test)]
impl Draw {
    pub fn merging(merge: Merge) -> Self {
        Self {
            merge,
            dither: false,
            texels: Texels::Visible,
            skip: None,
            area: [0, 0, 8, 8],
            clip: None,
            first: 0,
            count: 3,
            pixels: 32.,
        }
    }
}

/// Where displayed lines come from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum From {
    Surface,
    /// 24-bit pixels in rows of [`STRIDE`].
    Video,
}

#[derive(Default)]
pub(super) struct Batch {
    pub uploads: Uploads,
    pub vertices: Vec<Vertex>,
    /// Native areas of the surface that draws read.
    pub kept: Vec<Rect>,
    /// Vertices of displayed lines, those of the surface first.
    pub shows: [Vec<Vertex>; 2],
    pub video: Vec<u32>,
    pub draws: Vec<Draw>,
    work: f32,
    /// Native area of what draws write in even and odd rows. An interlaced
    /// display shows one parity while the console draws the other.
    writes: [Cells; 2],
    shown: Vec<bool>,
}

impl Batch {
    fn is_empty(&self) -> bool {
        self.vertices.is_empty() && self.shows.iter().all(Vec::is_empty)
    }

    fn clear(&mut self) {
        self.uploads.clear();
        self.vertices.clear();
        self.kept.clear();
        self.shows.iter_mut().for_each(Vec::clear);
        self.video.clear();
        self.draws.clear();
        self.work = 0.;
        self.writes = Default::default();
        self.shown.clear();
    }

    /// Have the last draw look for transparent texels, as the next one does, if
    /// it is too small to be worth another shader. It has none.
    fn fold(&mut self, next: &Draw) {
        let Some(last) = self.draws.last_mut() else {
            return;
        };
        let small = last.texels == Texels::Solid && last.pixels < MIN_SOLID;
        let alike = |draw: &Draw| (draw.merge, draw.dither, draw.skip);
        if !small || alike(last) != alike(next) {
            return;
        }
        last.texels = Texels::Visible;
        if let [.., before, last] = &mut self.draws[..]
            && before.join(last, &self.vertices)
        {
            self.draws.pop();
        }
    }

    /// Whether another draw should go to the next one.
    fn is_full(&self) -> bool {
        self.vertices.len() + 64 > MAX_VERTICES || self.work > MAX_WORK
    }

    fn overwrites(&self, rect: Rect) -> bool {
        let cells = Cells::new(rect);
        self.writes.iter().any(|w| w.overlaps(cells))
    }
}

pub(crate) struct Scene {
    pub(super) shift: u32,
    pages: Pages,
    batch: Batch,
    /// Earlier batches. The picture shows no more than the first `ready`.
    queue: Vec<Batch>,
    ready: usize,
    spare: Vec<Batch>,
    /// Counts batches, from 1.
    number: u64,
    /// Columns of each row of the picture that the display has cleared and
    /// that no line has covered since.
    cleared: [usize; MAX_ROWS],
    picture: Option<Shot>,
}

impl Scene {
    /// Record for a renderer that has nothing so far. The whole surface must
    /// be seeded and all of its picture shown next.
    pub fn new(shift: u32) -> Self {
        Self {
            shift,
            pages: Pages::new(),
            batch: Batch::default(),
            queue: Vec::new(),
            ready: 0,
            spare: Vec::new(),
            number: 1,
            cleared: [0; MAX_ROWS],
            picture: None,
        }
    }

    /// What the picture needs, in order. Draw it, then call [`Self::drawn`].
    pub(super) fn ready(&self) -> &[Batch] {
        &self.queue[..self.ready]
    }

    pub fn drawn(&mut self) {
        for mut batch in self.queue.drain(..std::mem::take(&mut self.ready)) {
            if self.spare.len() < MAX_SPARE {
                batch.clear();
                self.spare.push(batch);
            }
        }
    }

    #[cfg(test)]
    pub fn complete(&mut self) {
        self.flush();
        self.ready = self.queue.len();
    }

    /// Native pixels are about to change, or have.
    pub fn touch(&mut self, rect: Rect) {
        self.pages.touch(rect);
    }

    /// Forget all work in progress. The conditions of [`Self::new`] apply.
    pub fn discard(&mut self) {
        // Including which texels it would have uploaded.
        *self = Self::new(self.shift);
    }

    pub(in crate::gpu) fn draw(&mut self, prim: &Prim, source: Source<'_>) {
        let merge = merge(prim);
        if merge == Merge::Careful {
            let [x0, y0, x1, y1] = native(prim.bounds, self.shift);
            self.keep([x0, y0, x1 - x0, y1 - y0]);
        } else {
            self.reserve();
        }
        // Reserve room first: a page belongs to the batch that asked for it.
        let (layer, solid) = match &prim.texture {
            Some(texture) => self.page(texture, source),
            None => (WHITE, true),
        };
        // The two passes of a split leave texels to each other.
        let texels = if solid && !matches!(merge, Merge::Split(_)) {
            Texels::Solid
        } else {
            Texels::Visible
        };
        let mut style = match &prim.texture {
            Some(t) if t.raw => style::RAW,
            Some(_) => style::MODULATED,
            None => style::PLAIN,
        };
        if prim.paint.force != 0 {
            style |= style::FORCE;
        }
        if let Some(mode) = prim.paint.blend {
            style |= style::BLEND | mode << style::MODE;
        }
        let offset = texel_offsets(prim);
        let vertex = |at: [f32; 2], depth: f32, attr: [i32; 5]| Vertex {
            at: [at[0] + CENTER, at[1] + CENTER, depth],
            uv: [attr[3] as f32 + offset[0], attr[4] as f32 + offset[1]],
            color: [attr[0], attr[1], attr[2], 0].map(|c| c.clamp(0, 255) as u8),
            layer,
            style: style as u16,
        };
        if let Some(corners) = &prim.corners {
            let far = corners.iter().fold(0_f32, |far, c| far.max(c.depth));
            let corners = corners.map(|c| vertex(c.at, c.depth / far, c.attr));
            self.push(prim, merge, texels, &corners);
        } else {
            let shift = self.shift;
            // Attributes step once per native pixel from the first. Lines can
            // leave the range of colors only at their far end.
            let corner = |x: i32, y: i32| {
                let [nx, ny] = [x, y].map(|v| v >> shift);
                let attr = std::array::from_fn(|i| {
                    let a = &prim.attr[i];
                    let start = a.at(prim.bounds[0] >> shift, prim.bounds[1] >> shift) >> 24;
                    let step = |d: u32, n: i32| (i64::from(d as i32) * i64::from(n)) >> 24;
                    let [dx, dy] = [
                        nx - (prim.bounds[0] >> shift),
                        ny - (prim.bounds[1] >> shift),
                    ];
                    start as i32 + (step(a.dx, dx) + step(a.dy, dy)) as i32
                });
                vertex([x as f32, y as f32], 1., attr)
            };
            let quad = quad(prim.bounds, corner);
            self.push(prim, merge, texels, &quad);
        }
    }

    pub fn seed(&mut self, vram: &[u16], rect: Rect) {
        let [x, y, w, h] = rect;
        let palette = [0; 256];
        let source = Source {
            vram,
            palette: &palette,
        };
        // A page is 256 pixels wide and starts every 64.
        let mut left = x;
        while left < x + w {
            let right = (left - left % 64 + 256).min(x + w);
            let page = (left / 64).min(15);
            let mut top = y;
            while top < y + h {
                let bottom = (top - top % 256 + 256).min(y + h);
                let [u, v] = [left - 64 * page, top % 256];
                let texture = Texture {
                    mode: (page | (top / 256 * 16)) as u32 | 2 << 7,
                    window: 0,
                    raw: true,
                    perspective: None,
                    reach: [[u, u + right - left - 1], [v, v + bottom - top - 1]],
                };
                self.reserve();
                // Transparent ones too.
                let (layer, _) = self.page(&texture, source);
                let bounds = [left, top, right, bottom].map(|v| v << self.shift);
                let prim = Prim::area(bounds);
                let corner = |x: i32, y: i32| {
                    let texel = |at: i32, start: i32, first: i32| {
                        ((at >> self.shift) - start + first) as f32 + TEXEL
                    };
                    Vertex {
                        at: [x as f32 + CENTER, y as f32 + CENTER, 1.],
                        uv: [texel(x, left, u), texel(y, top, v)],
                        color: [0; 4],
                        layer,
                        style: style::RAW as u16,
                    }
                };
                let quad = quad(bounds, corner);
                self.push(&prim, Merge::Opaque, Texels::Every, &quad);
                top = bottom;
            }
            left = right;
        }
    }

    /// Source and destination may overlap, but the copy reads all of the
    /// source before it writes.
    pub(in crate::gpu) fn copy(&mut self, copy: Copy) {
        let [w, h] = copy.size;
        self.keep([copy.from[0], copy.from[1], w, h]);
        let merge = if copy.check != 0 {
            Merge::KeptChecked
        } else {
            Merge::Kept
        };
        let force = if copy.force != 0 { style::FORCE } else { 0 };
        // Each part lies within VRAM in both its source and destination.
        let number = self.number;
        for [fy, ty, h] in parts(copy.from[1], copy.to[1], h, 512) {
            for [fx, tx, w] in parts(copy.from[0], copy.to[0], w, 1024) {
                let shift = self.shift;
                let bounds = [tx, ty, tx + w, ty + h].map(|v| v << shift);
                let prim = Prim::area(bounds);
                let corner = |x: i32, y: i32| Vertex {
                    at: [x as f32 + CENTER, y as f32 + CENTER, 1.],
                    uv: [
                        (x + ((fx - tx) << shift)) as f32 + CENTER,
                        (y + ((fy - ty) << shift)) as f32 + CENTER,
                    ],
                    color: [0; 4],
                    layer: WHITE,
                    style: force as u16,
                };
                let quad = quad(bounds, corner);
                self.push(&prim, merge, Texels::Every, &quad);
            }
        }
        debug_assert_eq!(number, self.number, "what a batch keeps is its own");
    }

    /// Have the batch start with a copy of these native pixels.
    fn keep(&mut self, rect: Rect) {
        // Leave room for the draws that need it.
        if self.batch.overwrites(rect) || self.batch.is_full() {
            self.flush();
        }
        for rect in unwrap(rect) {
            if !self.batch.kept.contains(&rect) {
                self.batch.kept.push(rect);
            }
        }
    }

    fn page(&mut self, texture: &Texture, source: Source<'_>) -> (u16, bool) {
        if self.batch.uploads.pixels.len() > MAX_TEXELS && self.batch.kept.is_empty() {
            self.flush();
        }
        let uploads = &mut self.batch.uploads;
        if let Some(found) = self.pages.find(texture, source, self.number, uploads) {
            return found;
        }
        // Another batch can use all layers again, but must keep the same.
        let kept = self.batch.kept.clone();
        self.flush();
        self.batch.kept.extend(kept);
        let uploads = &mut self.batch.uploads;
        let found = self.pages.find(texture, source, self.number, uploads);
        found.expect("a new batch has all layers to itself")
    }

    /// Make room for a draw that needs nothing that the batch has kept.
    fn reserve(&mut self) {
        if self.batch.is_full() {
            self.flush();
        }
    }

    fn push(&mut self, prim: &Prim, merge: Merge, texels: Texels, vertices: &[Vertex]) {
        let first = self.batch.vertices.len();
        self.batch.vertices.extend_from_slice(vertices);
        let next = Draw {
            merge,
            dither: prim.paint.dither,
            texels,
            skip: prim.skip,
            area: prim.bounds,
            clip: prim.clip,
            first,
            count: vertices.len(),
            pixels: vertices.as_chunks().0.iter().map(size).sum(),
        };
        self.batch.work += next.work();
        if texels == Texels::Visible {
            self.batch.fold(&next);
        }
        let previous = self.batch.draws.last_mut();
        if !previous.is_some_and(|draw| draw.join(&next, &self.batch.vertices)) {
            self.batch.draws.push(next);
        }
        let [x0, y0, x1, y1] = native(prim.bounds, self.shift);
        let written = Cells::new([x0, y0, x1 - x0, y1 - y0]);
        for (parity, writes) in (0..).zip(&mut self.batch.writes) {
            if prim.skip != Some(parity) {
                writes.insert(written);
            }
        }
    }

    /// Display a line from the surface as it is now.
    pub(in crate::gpu) fn show(&mut self, line: &Line, pixels: &[u32]) {
        self.blank(line.y, line.width);
        let visible = line.visible.clone();
        if let LineSource::Vram { x, y } = line.source
            && !visible.is_empty()
        {
            let area = [x as i32, y as i32, visible.len() as i32, 1];
            if Cells::new(area).overlaps(self.batch.writes[y & 1]) {
                self.flush();
            }
        }
        self.reserve_row(line.y);
        let row = line.y;
        match line.source {
            LineSource::Vram { x, y } if !visible.is_empty() => {
                self.push_line(row, 0..visible.start, None);
                // The line continues in column 0 past VRAM's last.
                let split = visible.end.min(visible.start + 1024 - x);
                self.push_line(row, visible.start..split, Some((From::Surface, [x, y])));
                self.push_line(row, split..visible.end, Some((From::Surface, [0, y])));
                self.push_line(row, visible.end..line.width, None);
            }
            LineSource::Video if !visible.is_empty() => {
                let at = self.batch.video.len();
                self.batch.video.resize(at + STRIDE, 0);
                self.batch.video[at..][..visible.end].copy_from_slice(&pixels[..visible.end]);
                self.batch.video[at..][..visible.start].fill(0);
                let from = Some((From::Video, [0, at / STRIDE]));
                self.push_line(row, 0..visible.end, from);
                self.push_line(row, visible.end..line.width, None);
            }
            _ => self.push_line(row, 0..line.width, None),
        }
    }

    /// The display clears these columns, but its next line may cover them.
    pub fn clear(&mut self, rows: usize, columns: usize) {
        for cleared in &mut self.cleared[..rows] {
            *cleared = columns.max(*cleared);
        }
    }

    /// Carry out what the display has cleared in a row, unless it is covered.
    fn blank(&mut self, y: usize, covered: usize) {
        let width = std::mem::take(&mut self.cleared[y]);
        if width > covered {
            self.reserve_row(y);
            self.push_line(y, 0..width, None);
        }
    }

    /// Lines of a batch may be drawn in any order.
    fn reserve_row(&mut self, y: usize) {
        self.batch.shown.resize(MAX_ROWS, false);
        if self.batch.shown[y] {
            self.flush();
            self.batch.shown.resize(MAX_ROWS, false);
        }
        self.batch.shown[y] = true;
    }

    /// Show pixels from a position, or black.
    fn push_line(&mut self, row: usize, columns: Range<usize>, from: Option<(From, [usize; 2])>) {
        if columns.is_empty() {
            return;
        }
        let shift = self.shift;
        let (list, [x, y], scale, style) = match from {
            Some((From::Surface, at)) => (0, at, 1 << shift, 1),
            // Video has only native pixels.
            Some((From::Video, at)) => (1, at, 1, 1),
            None => (0, [0; 2], 0, 0),
        };
        let corner = |right: usize, bottom: usize| Vertex {
            at: [
                (columns.start + right * columns.len()) as f32,
                (row + bottom) as f32,
                1.,
            ]
            .map(|v| v * (1 << shift) as f32),
            uv: [
                ((x + right * columns.len()) * scale) as f32,
                ((y + bottom) * scale) as f32,
            ],
            color: [0; 4],
            layer: 0,
            style,
        };
        let corners = [(0, 0), (1, 0), (0, 1), (1, 1)].map(|(r, b)| corner(r, b));
        let vertices = &mut self.batch.shows[list];
        // Extend the rectangle of the lines above.
        if let Some(above) = vertices.last_chunk_mut::<6>()
            && above[5].style == style
            && above[2].at[..2] == corners[0].at[..2]
            && above[5].at[..2] == corners[1].at[..2]
            && above[2].uv == corners[0].uv
            && above[5].uv == corners[1].uv
        {
            (above[2], above[4], above[5]) = (corners[2], corners[2], corners[3]);
            return;
        }
        let [a, b, c, d] = corners;
        vertices.extend([a, b, c, b, c, d]);
    }

    /// Hand this part of the picture to the frontend.
    pub fn publish(&mut self, x: usize, width: usize, height: usize) {
        for y in 0..height {
            self.blank(y, 0);
        }
        self.flush();
        self.ready = self.queue.len();
        self.picture = (width != 0 && height != 0).then(|| {
            let [x, width, height] = [x, width, height].map(|v| v << self.shift);
            Shot { x, width, height }
        });
    }

    pub fn picture(&self) -> Option<Shot> {
        self.picture
    }

    fn flush(&mut self) {
        // Uploads can come without draws, and count as done from here on.
        if self.batch.is_empty() && self.batch.uploads.list.is_empty() {
            return self.batch.clear();
        }
        let next = self.spare.pop().unwrap_or_default();
        self.queue.push(std::mem::replace(&mut self.batch, next));
        self.number += 1;
    }
}

impl Draw {
    /// Left, top, right, bottom of what it can change at most.
    pub fn visible(&self) -> [i32; 4] {
        let [a, b, c, d] = self.area;
        let [e, f, g, h] = self.clip.unwrap_or(self.area);
        [a.max(e), b.max(f), c.min(g), d.min(h)]
    }

    /// About how long it takes a small GPU, in pixels of the slower kinds.
    fn work(&self) -> f32 {
        let [x0, y0, x1, y1] = self.visible();
        let most = (x1 - x0).max(0) as f32 * (y1 - y0).max(0) as f32;
        let plain = self.merge == Merge::Opaque && self.texels != Texels::Visible;
        self.pixels.min(most) * if plain { PLAIN_WORK } else { 1. }
    }

    /// Take on another that directly follows, if one draw can do both.
    fn join(&mut self, next: &Self, vertices: &[Vertex]) -> bool {
        let alike = |draw: &Self| (draw.merge, draw.dither, draw.texels, draw.skip);
        if alike(self) != alike(next) {
            return false;
        }
        let clip = match (self.clip, next.clip) {
            (a, b) if a == b => a,
            (Some(clip), None) if within(next.area, clip) => Some(clip),
            (None, Some(clip)) if within(self.area, clip) => Some(clip),
            _ => return false,
        };
        // These change pixels in an order of their own, or read them.
        let ordered = matches!(
            self.merge,
            Merge::Split(_) | Merge::Careful | Merge::Kept | Merge::KeptChecked
        );
        if ordered && overlaps(self.area, next.area) && !halves(&vertices[self.first..]) {
            return false;
        }
        let ([a, b, c, d], [e, f, g, h]) = (self.area, next.area);
        self.area = [a.min(e), b.min(f), c.max(g), d.max(h)];
        self.clip = clip;
        self.count += next.count;
        self.pixels += next.pixels;
        true
    }
}

fn within(inner: [i32; 4], outer: [i32; 4]) -> bool {
    inner[0] >= outer[0] && inner[1] >= outer[1] && inner[2] <= outer[2] && inner[3] <= outer[3]
}

fn overlaps(a: [i32; 4], b: [i32; 4]) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

/// Whether these are just the two halves of a quad, which never overlap.
fn halves(vertices: &[Vertex]) -> bool {
    let [a, b, c, d, e, f] = vertices else {
        return false;
    };
    let same = |a: &Vertex, b: &Vertex| a.at == b.at;
    // The other corners must be on different sides of the shared edge.
    let side = |p: &Vertex| {
        (c.at[0] - b.at[0]) * (p.at[1] - b.at[1]) - (c.at[1] - b.at[1]) * (p.at[0] - b.at[0])
    };
    same(b, d) && same(c, e) && side(a) * side(f) < 0.
}

/// The area of a triangle.
fn size([a, b, c]: &[Vertex; 3]) -> f32 {
    let [[ax, ay, _], [bx, by, _], [cx, cy, _]] = [a.at, b.at, c.at];
    ((bx - ax) * (cy - ay) - (by - ay) * (cx - ax)).abs() / 2.
}

/// Two triangles for a rectangle's left, top, right, bottom.
fn quad([x0, y0, x1, y1]: [i32; 4], corner: impl Fn(i32, i32) -> Vertex) -> [Vertex; 6] {
    let [a, b, c, d] = [
        corner(x0, y0),
        corner(x1, y0),
        corner(x0, y1),
        corner(x1, y1),
    ];
    [a, b, c, b, c, d]
}

fn native([x0, y0, x1, y1]: [i32; 4], shift: u32) -> [i32; 4] {
    let up = |v: i32| ((v - 1) >> shift) + 1;
    [x0 >> shift, y0 >> shift, up(x1), up(y1)]
}

/// Split a range where it wraps, in its source or its destination.
fn parts(from: i32, to: i32, length: i32, size: i32) -> impl Iterator<Item = [i32; 3]> {
    let mut done = 0;
    std::iter::from_fn(move || {
        let [from, to] = [from, to].map(|v| (v + done) & (size - 1));
        let part = (length - done).min(size - from.max(to));
        done += part;
        (part > 0).then_some([from, to, part])
    })
}

fn merge(prim: &Prim) -> Merge {
    let paint = &prim.paint;
    let Some(mode) = paint.blend else {
        return if paint.check != 0 {
            Merge::Checked
        } else {
            Merge::Opaque
        };
    };
    if paint.check != 0 {
        Merge::Careful
    } else if prim.texture.is_none() {
        Merge::Blended(mode)
    } else if mode == 2 || paint.force != 0 {
        Merge::Split(mode)
    } else {
        Merge::Mixed
    }
}

/// What to add to texel coordinates so that rounding down gives the console's.
fn texel_offsets(prim: &Prim) -> [f32; 2] {
    let linear = prim
        .texture
        .as_ref()
        .is_some_and(|t| t.perspective.is_none());
    if !(prim.native_uv && linear) {
        return [0.5 + TEXEL; 2];
    }
    // All scaled pixels of a native one share its texel.
    [3, 4].map(|i| {
        let a = &prim.attr[i];
        match (a.dx as i32).signum() + (a.dy as i32).signum() {
            1 => TEXEL,
            -1 => 1. - TEXEL,
            _ => 0.5,
        }
    })
}

// Vertices name layers with 16 bits.
const _: () = assert!(LAYERS <= 1 << 16);

#[cfg(test)]
mod tests {
    use super::*;

    /// How many vertices each draw has after squares of these sizes.
    fn draws(squares: &[(Texels, i32)]) -> Vec<(Texels, usize)> {
        let mut scene = Scene::new(1);
        for &(texels, side) in squares {
            let bounds = [0, 0, side, side];
            let corner = |x: i32, y: i32| Vertex {
                at: [x as f32, y as f32, 1.],
                ..Vertex::zeroed()
            };
            let quad = quad(bounds, corner);
            scene.push(&Prim::area(bounds), Merge::Opaque, texels, &quad);
        }
        let draws = &scene.batch.draws;
        let mut next = 0;
        for draw in draws {
            assert_eq!(draw.first, next);
            next += draw.count;
        }
        draws.iter().map(|d| (d.texels, d.count)).collect()
    }

    #[test]
    fn work_after_a_picture_waits_for_the_next() {
        let native = vec![1; 1024 * 512];
        let mut scene = Scene::new(1);
        scene.seed(&native, [0, 0, 16, 16]);
        scene.publish(3, 320, 240);
        let shot = scene.picture().unwrap();
        assert_eq!([shot.x, shot.width, shot.height], [6, 640, 480]);
        let ready = scene.ready().len();
        for _ in 0..3 {
            scene.seed(&native, [0, 0, 1024, 512]);
            scene.flush();
        }
        assert_eq!(scene.ready().len(), ready);
        scene.drawn();
        assert!(scene.ready().is_empty());
        scene.publish(3, 320, 240);
        assert_eq!(scene.ready().len(), 3);
        scene.discard();
        assert!(scene.ready().is_empty() && scene.picture().is_none());
    }

    /// How many draws of this size are in each batch.
    fn batches(merge: Merge, clip: Option<[i32; 4]>) -> Vec<usize> {
        let mut scene = Scene::new(3);
        let bounds = [0, 0, 2048, 2048];
        let prim = Prim {
            clip,
            ..Prim::area(bounds)
        };
        let quad = quad(bounds, |x, y| Vertex {
            at: [x as f32, y as f32, 1.],
            ..Vertex::zeroed()
        });
        for _ in 0..7 {
            scene.reserve();
            scene.push(&prim, merge, Texels::Solid, &quad);
        }
        scene.complete();
        let vertices = scene.ready().iter().map(|batch| batch.vertices.len());
        vertices.map(|count| count / quad.len()).collect()
    }

    #[test]
    fn a_batch_has_a_limited_amount_of_work() {
        // Two reach the limit, and the third is the last to join them.
        assert_eq!(batches(Merge::Blended(0), None), [3, 3, 1]);
        // Neither simple pixels nor those that cannot show take as long.
        assert_eq!(batches(Merge::Opaque, None), [7]);
        assert_eq!(batches(Merge::Blended(0), Some([0, 0, 64, 64])), [7]);
    }

    #[test]
    fn interlaced_draws_write_one_parity_of_rows() {
        let mut scene = Scene::new(0);
        let prim = Prim {
            skip: Some(1),
            ..Prim::area([0, 0, 64, 32])
        };
        scene.push(&prim, Merge::Opaque, Texels::Every, &[]);
        let written = Cells::new([0, 0, 64, 32]);
        assert!(scene.batch.writes == [written, Cells::default()]);
    }

    #[test]
    fn small_solid_draws_join_those_around_them_that_are_not() {
        use Texels::{Every, Solid, Visible};
        assert_eq!(
            draws(&[(Visible, 8), (Solid, 8), (Solid, 8), (Visible, 8)]),
            [(Visible, 24)]
        );
        assert_eq!(draws(&[(Solid, 8), (Visible, 8)]), [(Visible, 12)]);
        // Many small ones are worth a draw together, as is a large one.
        let mut many = vec![(Solid, 64); 3];
        many.push((Visible, 8));
        assert_eq!(draws(&many), [(Solid, 18), (Visible, 6)]);
        assert_eq!(
            draws(&[(Visible, 8), (Solid, 100), (Visible, 8)]),
            [(Visible, 6), (Solid, 6), (Visible, 6)]
        );
        // These would lose their transparent texels.
        assert_eq!(
            draws(&[(Every, 8), (Visible, 8)]),
            [(Every, 6), (Visible, 6)]
        );
    }
}
