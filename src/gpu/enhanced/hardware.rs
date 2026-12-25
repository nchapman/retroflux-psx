//! Records resolved draws for a GPU, which produces software.rs's exact pixels.
//!
//! Draws are sorted into tiles here, then vulkan.rs replays them with a compute
//! shader. A batch ends where a later command needs something that it would
//! overwrite: a texture whose native VRAM has changed, or scaled pixels that
//! are to be copied or displayed. Nothing here needs a device or waits for one.
use super::cells::{Cells, texture_cells};
use super::prim::{Prim, TILE};
use super::{Copy, Line, LineSource, MAX_ROWS, Rect, Shot, Source, unwrap};
use std::ops::Range;

const MAX_PRIMS: usize = 4096;
pub(super) const MAX_LINKS: usize = 1 << 17;
const MAX_PALETTE_WORDS: usize = 1 << 16;
// Native pixels that the copies of a batch keep, unless one needs more.
const MAX_SCRATCH: usize = 256 * 256;
// Batches to reuse the memory of.
const MAX_SPARE: usize = 64;
/// And how many bytes, which a few unusual frames could otherwise exhaust.
const MAX_SPARE_ROOM: usize = 16 << 20;
// Enough for the whole display.
const MAX_LINES: usize = 512;
const NONE: u32 = u32::MAX;

// Keep in step with hardware.wgsl.
mod kind {
    pub const SHADED: u32 = 0;
    pub const TEXTURED: u32 = 1;
    pub const SEED: u32 = 2;
    pub const COPY: u32 = 3;
}

/// Sources of displayed lines.
mod show {
    pub const BLANK: u32 = 0;
    pub const VRAM: u32 = 1;
    pub const VIDEO: u32 = 2;
}

mod flag {
    pub const RAW: u32 = 1 << 2;
    pub const SKIP: u32 = 1 << 3;
    pub const SKIP_ODD: u32 = 1 << 4;
    pub const NATIVE_COLOR: u32 = 1 << 5;
    pub const NATIVE_UV: u32 = 1 << 6;
    pub const BLEND: u32 = 1 << 7;
    pub const BLEND_MODE: u32 = 8;
    pub const DITHER: u32 = 1 << 10;
    pub const FORCE: u32 = 1 << 11;
    pub const CHECK: u32 = 1 << 12;
    pub const PERSPECTIVE: u32 = 1 << 13;
    pub const DEPTH: u32 = 14;
    /// Any of these keep some of what is below.
    pub const PARTIAL: u32 = SKIP | BLEND | CHECK;
}

/// Bounds, edges, flags, mode, window, palette, attributes, slopes, limits.
pub(super) type Record = [u32; 36];
pub(super) type Link = [u32; 8];
/// Source, its x and y or offset in the video, row of the picture, width,
/// visible columns, all in native pixels.
pub(super) type Shown = [u32; 8];

const EDGES: usize = 4;
const FLAGS: usize = 10;
const MODE: usize = 11;
const WINDOW: usize = 12;
const PALETTE: usize = 13;
const ATTR: usize = 14;
const SLOPES: usize = 29;
const LIMITS: usize = 35;

fn mask_flags(force: u16, check: u16) -> u32 {
    let mut flags = 0;
    if force != 0 {
        flags |= flag::FORCE;
    }
    if check != 0 {
        flags |= flag::CHECK;
    }
    flags
}

fn flags(prim: &Prim) -> u32 {
    let mut flags = mask_flags(prim.paint.force, prim.paint.check);
    if let Some(parity) = prim.skip {
        flags |= flag::SKIP | (parity * flag::SKIP_ODD);
    }
    if let Some(mode) = prim.paint.blend {
        flags |= flag::BLEND | (mode << flag::BLEND_MODE);
    }
    for (set, bit) in [
        (prim.native_color, flag::NATIVE_COLOR),
        (prim.native_uv, flag::NATIVE_UV),
        (prim.paint.dither, flag::DITHER),
    ] {
        if set {
            flags |= bit;
        }
    }
    let Some(t) = &prim.texture else {
        return flags | kind::SHADED;
    };
    if t.raw {
        flags |= flag::RAW;
    }
    if t.perspective.is_some() {
        flags |= flag::PERSPECTIVE;
    }
    flags | kind::TEXTURED | (t.depth() << flag::DEPTH)
}

fn encode(prim: &Prim, palette: u32) -> Record {
    let mut r = [0; 36];
    for (word, bound) in r.iter_mut().zip(prim.bounds) {
        *word = bound as u32;
    }
    for (pair, edge) in r[EDGES..FLAGS]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(prim.edges)
    {
        pair.copy_from_slice(&[edge.a as u32, edge.b as u32]);
    }
    r[FLAGS] = flags(prim);
    for (words, a) in r[ATTR..SLOPES]
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(prim.attr)
    {
        words.copy_from_slice(&[a.base, a.dx, a.dy]);
    }
    if let Some(t) = &prim.texture {
        r[MODE] = t.mode;
        r[WINDOW] = t.window;
        r[PALETTE] = palette;
        if let Some(p) = &t.perspective {
            for (pair, plane) in r[SLOPES..LIMITS]
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(p.planes)
            {
                pair.copy_from_slice(&plane.slopes().map(|v| v as u32));
            }
            let limits = [p.low[0], p.low[1], p.high[0], p.high[1]];
            r[LIMITS] = u32::from_le_bytes(limits.map(|v| v as u8));
        }
    }
    r
}

/// Copies and display of the surface as it is, then draws on top. The GPU can
/// do the work of each of these two steps in any order.
pub(super) struct Batch {
    pub prims: Vec<Record>,
    pub links: Vec<Link>,
    /// Tile number and first link.
    pub tiles: Vec<[u32; 2]>,
    /// Last link of each entry in `tiles`.
    tails: Vec<u32>,
    /// Entry in `tiles` of every tile of the surface. Only the batch that
    /// is being recorded has these.
    slots: Vec<u32>,
    pub palettes: Vec<u32>,
    palette: Range<usize>,
    /// Native VRAM that draws read, and native area of what they write in
    /// even and odd rows. An interlaced display shows one parity while the
    /// console draws the other.
    reads: Cells,
    writes: [Cells; 2],
    /// Lines that copies read: native x and y, scratch offset, scaled width.
    pub kept: Vec<[u32; 4]>,
    pub scratch: usize,
    /// Displayed lines, at most one for each row of the picture.
    pub lines: Vec<Shown>,
    shown: [bool; MAX_ROWS],
    /// 24-bit pixels that lines show.
    pub video: Vec<u32>,
    /// Native VRAM to update before drawing: which cells, where each band of
    /// them is in `native`, and that.
    updates: Cells,
    bands: [usize; 32],
    pub native: Vec<u16>,
}

impl Batch {
    fn new(slots: Vec<u32>) -> Self {
        Self {
            prims: Vec::new(),
            links: Vec::new(),
            tiles: Vec::new(),
            tails: Vec::new(),
            slots,
            palettes: Vec::new(),
            palette: 0..0,
            reads: Cells::default(),
            writes: Default::default(),
            kept: Vec::new(),
            scratch: 0,
            lines: Vec::new(),
            shown: [false; MAX_ROWS],
            video: Vec::new(),
            updates: Cells::default(),
            bands: [0; 32],
            native: Vec::new(),
        }
    }

    fn unused_slots(shift: u32) -> Vec<u32> {
        vec![NONE; ((1024 * 512) << (2 * shift)) / (TILE * TILE) as usize]
    }

    fn is_empty(&self) -> bool {
        self.prims.is_empty() && self.kept.is_empty() && self.lines.is_empty()
    }

    /// Bytes that it holds on to when cleared.
    fn room(&self) -> usize {
        fn size<T>(elements: &Vec<T>) -> usize {
            elements.capacity() * size_of::<T>()
        }
        size(&self.prims)
            + size(&self.links)
            + size(&self.tiles)
            + size(&self.tails)
            + size(&self.palettes)
            + size(&self.kept)
            + size(&self.lines)
            + size(&self.video)
            + size(&self.native)
    }

    fn clear(&mut self) {
        self.release_slots();
        self.tiles.clear();
        self.prims.clear();
        self.links.clear();
        self.tails.clear();
        self.palettes.clear();
        self.palette = 0..0;
        self.reads = Cells::default();
        self.writes = Default::default();
        self.kept.clear();
        self.scratch = 0;
        self.lines.clear();
        self.shown.fill(false);
        self.video.clear();
        self.updates = Cells::default();
        self.native.clear();
    }

    fn release_slots(&mut self) {
        if !self.slots.is_empty() {
            for &[tile, _] in &self.tiles {
                self.slots[tile as usize] = NONE;
            }
        }
    }

    /// Snapshot these cells of a band of native VRAM. Draws that are already
    /// in this batch must not read them, unless they have not changed.
    fn update(&mut self, band: usize, mask: u64, pixels: &[u16; BAND]) {
        if self.updates.0[band] == 0 {
            self.bands[band] = self.native.len();
            self.native.extend_from_slice(pixels);
        } else {
            let copy = &mut self.native[self.bands[band]..][..BAND];
            for run in runs(mask) {
                for row in 0..16 {
                    let at = row * 1024 + run.start..row * 1024 + run.end;
                    copy[at.clone()].copy_from_slice(&pixels[at]);
                }
            }
        }
        self.updates.0[band] |= mask;
    }

    /// Updates of native VRAM as offsets in `native` and VRAM, and lengths.
    /// They do not overlap.
    pub fn regions(&self) -> impl Iterator<Item = [usize; 3]> + '_ {
        let bands = self.updates.0.iter().zip(self.bands).enumerate();
        bands.flat_map(|(band, (&mask, from))| {
            let whole = (mask == u64::MAX).then_some([from, band * BAND, BAND]);
            let parts = runs(if whole.is_some() { 0 } else { mask }).flat_map(move |run| {
                (0..16).map(move |row| {
                    let at = row * 1024 + run.start;
                    [from + at, band * BAND + at, run.len()]
                })
            });
            whole.into_iter().chain(parts)
        })
    }

    /// Entry number of the first color.
    fn palette(&mut self, colors: &[u16]) -> u32 {
        let same = self.palettes[self.palette.clone()]
            .iter()
            .flat_map(|&word| [word as u16, (word >> 16) as u16]);
        if !same.eq(colors.iter().copied()) {
            let start = self.palettes.len();
            let words = colors.as_chunks::<2>().0.iter();
            self.palettes
                .extend(words.map(|&[a, b]| u32::from(a) | (u32::from(b) << 16)));
            self.palette = start..self.palettes.len();
        }
        self.palette.start as u32 * 2
    }

    /// Append to every tile that the primitive touches.
    fn push(&mut self, prim: &Prim, record: Record, shift: u32) {
        let number = self.prims.len() as u32;
        let [x0, y0, x1, y1] = prim.bounds;
        let columns = (1024 << shift) / TILE;
        let kind = record[FLAGS] & 3;
        let opaque = record[FLAGS] & flag::PARTIAL == 0 && kind != kind::TEXTURED;
        let planes = prim.texture.as_ref().and_then(|t| t.perspective.as_ref());
        for row in y0 / TILE..=(y1 - 1) / TILE {
            for column in x0 / TILE..=(x1 - 1) / TILE {
                let (x, y) = (column * TILE, row * TILE);
                let Some((edges, inside)) = tile_edges(prim, x, y) else {
                    continue;
                };
                let covered = inside && x0 <= x && y0 <= y && x1 >= x + TILE && y1 >= y + TILE;
                let planes = planes.map_or([0; 3], |p| p.planes.map(|p| p.at(x, y)));
                let [a, b, c] = edges.map(|e| e as u32);
                let [w, u, v] = planes.map(|p| p as u32);
                let link = [number, NONE, a, b, c, w, u, v];
                self.link((row * columns + column) as u32, link, covered && opaque);
            }
        }
        self.prims.push(record);
        let written = Cells::new([
            x0 >> shift,
            y0 >> shift,
            ((x1 - 1) >> shift) - (x0 >> shift) + 1,
            ((y1 - 1) >> shift) - (y0 >> shift) + 1,
        ]);
        for (parity, writes) in (0..).zip(&mut self.writes) {
            if prim.skip != Some(parity) {
                writes.insert(written);
            }
        }
    }

    fn link(&mut self, tile: u32, link: Link, hides_all: bool) {
        let new = self.links.len() as u32;
        self.links.push(link);
        let slot = &mut self.slots[tile as usize];
        if *slot == NONE {
            *slot = self.tiles.len() as u32;
            self.tiles.push([tile, new]);
            self.tails.push(new);
            return;
        }
        let entry = *slot as usize;
        if hides_all {
            self.tiles[entry][1] = new;
        } else {
            self.links[self.tails[entry] as usize][1] = new;
        }
        self.tails[entry] = new;
    }
}

/// Pixels in 16 rows of native VRAM.
const BAND: usize = 16 * 1024;

/// Columns of pixels that these cells of a band cover.
fn runs(mut mask: u64) -> impl Iterator<Item = Range<usize>> {
    std::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let start = mask.trailing_zeros();
        let length = (mask >> start).trailing_ones();
        mask &= !((u64::MAX >> (64 - length)) << start);
        Some(16 * start as usize..16 * (start + length) as usize)
    })
}

/// Edge functions at a tile's corner and whether the whole tile is inside,
/// or nothing if all of it is outside.
fn tile_edges(prim: &Prim, x: i32, y: i32) -> Option<([i32; 3], bool)> {
    // Within a tile, an edge changes by less than this.
    const FAR: i64 = 1 << 29;
    let mut inside = true;
    let mut values = [0; 3];
    for (value, edge) in values.iter_mut().zip(&prim.edges) {
        let corner = edge.at(x, y);
        let [a, b] = [edge.a, edge.b].map(|v| i64::from(v) * i64::from(TILE - 1));
        if corner + a.max(0) + b.max(0) < 0 {
            return None;
        }
        inside &= corner + a.min(0) + b.min(0) >= 0;
        *value = corner.clamp(-FAR, FAR) as i32;
    }
    Some((values, inside))
}

pub(super) struct Hardware {
    pub shift: u32,
    batch: Batch,
    /// Earlier batches. The picture shows no more than the first `ready`.
    queue: Vec<Batch>,
    ready: usize,
    spare: Vec<Batch>,
    /// Native VRAM that has changed since the GPU's copy of it.
    stale: Cells,
    /// Columns of each row of the picture that the display has cleared and
    /// that no line has covered since.
    cleared: [usize; MAX_ROWS],
    picture: Option<Shot>,
}

impl Hardware {
    /// Record for a renderer that has nothing so far. [`Self::discard`]'s
    /// conditions apply.
    pub fn new(shift: u32) -> Self {
        Self {
            shift,
            batch: Batch::new(Batch::unused_slots(shift)),
            queue: Vec::new(),
            ready: 0,
            spare: Vec::new(),
            stale: Cells::ALL,
            cleared: [0; MAX_ROWS],
            picture: None,
        }
    }

    /// What the picture needs, in order. Draw it, then call [`Self::drawn`].
    pub fn ready(&self) -> &[Batch] {
        &self.queue[..self.ready]
    }

    #[cfg(test)]
    pub fn complete(&mut self) {
        self.flush();
        self.ready = self.queue.len();
    }

    pub fn drawn(&mut self) {
        for mut batch in self.queue.drain(..std::mem::take(&mut self.ready)) {
            let room: usize = self.spare.iter().map(Batch::room).sum();
            if self.spare.len() < MAX_SPARE && room + batch.room() <= MAX_SPARE_ROOM {
                batch.clear();
                self.spare.push(batch);
            }
        }
    }

    /// Native pixels are about to change, or have.
    pub fn touch(&mut self, rect: Rect) {
        self.stale.insert(Cells::new(rect));
    }

    /// Forget all work in progress. The whole surface must be seeded and all
    /// of its picture shown next.
    pub fn discard(&mut self) {
        self.batch.clear();
        self.ready = self.queue.len();
        self.drawn();
        self.cleared.fill(0);
        self.picture = None;
        self.stale = Cells::ALL;
    }

    pub fn draw(&mut self, prim: &Prim, source: Source<'_>) {
        self.reserve(prim.bounds);
        let mut palette = 0;
        if let Some(t) = &prim.texture {
            self.read(source.vram, texture_cells(t));
            palette = match t.depth() {
                0 => self.batch.palette(&source.palette[..16]),
                1 => self.batch.palette(source.palette),
                _ => 0,
            };
        }
        self.push(prim, encode(prim, palette));
    }

    pub fn seed(&mut self, vram: &[u16], rect: Rect) {
        let [x, y, w, h] = rect;
        let bounds = [x, y, x + w, y + h].map(|v| v << self.shift);
        self.reserve(bounds);
        self.read(vram, Cells::new(rect));
        self.push_whole(bounds, kind::SEED, [0; 4]);
    }

    /// Source and destination may overlap, but the copy reads all of the
    /// source before it writes.
    pub fn copy(&mut self, copy: Copy) {
        let shift = self.shift;
        let [w, h] = copy.size;
        let area = (w as usize * h as usize) << (2 * shift);
        let source = [copy.from[0], copy.from[1], w, h];
        // The snapshot and the draws that use it must share a batch, which has
        // room for a copy of everything when half empty.
        let cells = Cells::new(source);
        if self.batch.writes.iter().any(|w| w.overlaps(cells))
            || self.batch.prims.len() + 4 > MAX_PRIMS
            || self.batch.links.len() > MAX_LINKS / 2
            || self.batch.kept.len() + h as usize > MAX_LINES
            || (self.batch.scratch != 0 && self.batch.scratch + area > MAX_SCRATCH << (2 * shift))
        {
            self.flush();
        }
        let base = self.batch.scratch;
        self.batch.scratch += area;
        let stride = (w as usize) << shift;
        let wrap = |axis: usize, v: i32| v & [1023, 511][axis];
        let [fx, fy] = [0, 1].map(|i| wrap(i, copy.from[i]));
        for row in 0..h {
            let to = base + ((row as usize) << shift) * stride;
            self.batch.kept.push([
                fx as u32,
                wrap(1, fy + row) as u32,
                to as u32,
                stride as u32,
            ]);
        }
        let flags = kind::COPY | mask_flags(copy.force, copy.check);
        let [tx, ty] = [0, 1].map(|i| wrap(i, copy.to[i]));
        for [x, y, pw, ph] in unwrap([copy.to[0], copy.to[1], w, h]) {
            let (dx, dy) = ((x - tx) & 1023, (y - ty) & 511);
            let start = base + ((dy as usize) << shift) * stride + ((dx as usize) << shift);
            let bounds = [x, y, x + pw, y + ph].map(|v| v << shift);
            let origin = [
                start as u32,
                bounds[0] as u32,
                bounds[1] as u32,
                stride as u32,
            ];
            self.push_whole(bounds, flags, origin);
        }
    }

    /// Display a line from the surface as it is now.
    pub fn show(&mut self, line: &Line, native: &[u32]) {
        self.blank(line.y, line.width);
        let mut visible = line.visible.clone();
        let (source, x, y) = match line.source {
            LineSource::Vram { x, y } if !visible.is_empty() => {
                let area = [x as i32, y as i32, visible.len() as i32, 1];
                if Cells::new(area).overlaps(self.batch.writes[y & 1]) {
                    self.flush();
                }
                (show::VRAM, x, y)
            }
            LineSource::Video => (show::VIDEO, 0, 0),
            _ => {
                visible = 0..0;
                (show::BLANK, 0, 0)
            }
        };
        let to = [line.y, line.width, visible.start, visible.end].map(|v| v as u32);
        self.reserve_row(line.y);
        let mut from = [x, y].map(|v| v as u32);
        if source == show::VIDEO {
            from[0] = self.batch.video.len() as u32;
            self.batch.video.extend_from_slice(&native[visible]);
        }
        self.push_line(source, from, to);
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
            self.push_line(show::BLANK, [0; 2], [y as u32, width as u32, 0, 0]);
        }
    }

    /// The lines of a batch are drawn at once.
    fn reserve_row(&mut self, y: usize) {
        if self.batch.shown[y] || self.batch.lines.len() == MAX_LINES {
            self.flush();
        }
        self.batch.shown[y] = true;
    }

    fn push_line(&mut self, source: u32, [x, y]: [u32; 2], [row, width, start, end]: [u32; 4]) {
        self.batch
            .lines
            .push([source, x, y, row, width, start, end, 0]);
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

    fn fits(&self, [x0, y0, x1, y1]: [i32; 4]) -> bool {
        let span = |a: i32, b: i32| ((b - 1) / TILE - a / TILE + 1) as usize;
        self.batch.prims.len() < MAX_PRIMS
            && self.batch.links.len() + span(x0, x1) * span(y0, y1) <= MAX_LINKS
            && self.batch.palettes.len() + 128 <= MAX_PALETTE_WORDS
    }

    fn reserve(&mut self, bounds: [i32; 4]) {
        if !self.fits(bounds) {
            self.flush();
        }
    }

    fn push(&mut self, prim: &Prim, record: Record) {
        self.batch.push(prim, record, self.shift);
    }

    fn push_whole(&mut self, bounds: [i32; 4], flags: u32, source: [u32; 4]) {
        let prim = Prim::area(bounds);
        let mut record = encode(&prim, 0);
        record[FLAGS] = flags;
        record[ATTR..][..4].copy_from_slice(&source);
        self.push(&prim, record);
    }

    // Textures and seeds sample native VRAM as it is now. Draws before this
    // one in the batch may need what an update would overwrite.
    fn read(&mut self, vram: &[u16], cells: Cells) {
        let needed = cells.and(self.stale);
        if needed != Cells::default() {
            if needed.overlaps(self.batch.reads) {
                self.flush();
            }
            for (band, &mask) in needed.0.iter().enumerate().filter(|(_, mask)| **mask != 0) {
                // One large update is cheaper than many small ones.
                let mask = if self.stale.0[band] & self.batch.reads.0[band] == 0 {
                    u64::MAX
                } else {
                    mask
                };
                self.batch.update(band, mask, &vram.as_chunks().0[band]);
                self.stale.0[band] &= !mask;
            }
        }
        self.batch.reads.insert(cells);
    }

    fn flush(&mut self) {
        if self.batch.is_empty() {
            return self.batch.clear();
        }
        self.batch.release_slots();
        let mut next = self.spare.pop().unwrap_or_else(|| Batch::new(Vec::new()));
        next.slots = std::mem::take(&mut self.batch.slots);
        self.queue.push(std::mem::replace(&mut self.batch, next));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_cover_wrapped_rectangles() {
        let cells = Cells::new([1020, 500, 10, 20]);
        assert_eq!(cells.0[31], 1 << 63 | 1);
        assert_eq!(cells.0[0], 1 << 63 | 1);
        assert!(cells.0[1..31].iter().all(|&row| row == 0));
        assert!(Cells::new([0, 0, 1024, 512]) == Cells::ALL);
        assert!(Cells::new([16, 16, 16, 16]).0[1] == 2);
        assert!(!Cells::new([0, 0, 16, 16]).overlaps(Cells::new([16, 0, 16, 16])));
    }

    fn links(batch: &Batch, tile: u32) -> Vec<u32> {
        let mut prims = Vec::new();
        let entry = batch.slots[tile as usize];
        if entry != NONE {
            let mut link = batch.tiles[entry as usize][1];
            while link != NONE {
                prims.push(batch.links[link as usize][0]);
                link = batch.links[link as usize][1];
            }
        }
        prims
    }

    #[test]
    fn tiles_keep_order_and_drop_what_an_opaque_primitive_hides() {
        let mut batch = Batch::new(Batch::unused_slots(0));
        let mut push = |bounds, flags| {
            let prim = Prim::area(bounds);
            let mut record = encode(&prim, 0);
            record[FLAGS] |= flags;
            batch.push(&prim, record, 0);
        };
        push([0, 0, 64, 32], 0);
        push([4, 4, 40, 20], 0);
        push([0, 0, 64, 32], flag::BLEND);
        push([32, 0, 96, 32], 0);
        assert_eq!(links(&batch, 0), [0, 1, 2]);
        assert_eq!(links(&batch, 1), [3]);
        assert_eq!(links(&batch, 2), [3]);
        assert!(links(&batch, 3).is_empty());
        assert!(batch.writes == [Cells::new([0, 0, 96, 32]); 2]);
    }

    #[test]
    fn interlaced_draws_write_one_parity_of_rows() {
        let mut batch = Batch::new(Batch::unused_slots(0));
        let prim = Prim {
            skip: Some(1),
            ..Prim::area([0, 0, 64, 32])
        };
        batch.push(&prim, encode(&prim, 0), 0);
        assert!(batch.writes == [Cells::new([0, 0, 64, 32]), Cells::default()]);
    }

    fn native(value: u16) -> Vec<u16> {
        vec![value; 1024 * 512]
    }

    /// Native VRAM after a batch's updates, from all zeros.
    fn updated(batch: &Batch) -> Vec<u16> {
        let mut vram = native(0);
        for [from, to, length] in batch.regions() {
            vram[to..to + length].copy_from_slice(&batch.native[from..][..length]);
        }
        vram
    }

    #[test]
    fn updates_do_not_overlap_and_the_last_one_counts() {
        let mut batch = Batch::new(Vec::new());
        let [one, two] = [1, 2].map(native);
        let band = |vram: &Vec<u16>| vram.as_chunks::<BAND>().0[3];
        batch.update(3, 0b1101, &band(&one));
        batch.update(3, 0b0100, &band(&two));
        assert_eq!(batch.regions().count(), 32);
        let vram = updated(&batch);
        let row = &vram[(3 * 16 + 15) * 1024..][..80];
        for (cell, value) in row.as_chunks::<16>().0.iter().zip([1, 0, 2, 1, 0]) {
            assert_eq!(cell, &[value; 16]);
        }
        batch.update(3, u64::MAX, &band(&two));
        assert_eq!(batch.regions().collect::<Vec<_>>(), [[0, 3 * BAND, BAND]]);
        assert!(updated(&batch)[3 * BAND..][..BAND].iter().all(|&p| p == 2));
    }

    #[test]
    fn a_draw_keeps_native_pixels_that_change_after_it() {
        let mut gpu = Hardware::new(0);
        let rect = [0, 0, 16, 16];
        gpu.seed(&native(1), rect);
        gpu.touch(rect);
        gpu.seed(&native(2), rect);
        gpu.publish(0, 1, 1);
        let [first, second] = gpu.ready() else {
            panic!("expected two batches");
        };
        assert_eq!(updated(first)[0], 1);
        assert_eq!(updated(second)[0], 2);
    }

    #[test]
    fn work_after_a_picture_waits_for_the_next() {
        let mut gpu = Hardware::new(1);
        gpu.seed(&native(1), [0, 0, 16, 16]);
        gpu.publish(3, 320, 240);
        let shot = gpu.picture().unwrap();
        assert_eq!([shot.x, shot.width, shot.height], [6, 640, 480]);
        let ready = gpu.ready().len();
        for _ in 0..3 {
            gpu.seed(&native(1), [0, 0, 1024, 512]);
            gpu.flush();
        }
        assert_eq!(gpu.ready().len(), ready);
        gpu.drawn();
        assert!(gpu.ready().is_empty());
        gpu.publish(3, 320, 240);
        assert_eq!(gpu.ready().len(), 3);
        gpu.discard();
        assert!(gpu.ready().is_empty() && gpu.picture().is_none());
    }

    #[test]
    fn a_cleared_batch_forgets_its_tiles() {
        let mut batch = Batch::new(Batch::unused_slots(0));
        let prim = Prim::area([0, 0, 64, 32]);
        batch.push(&prim, encode(&prim, 0), 0);
        batch.clear();
        assert!(batch.is_empty() && batch.slots.iter().all(|&slot| slot == NONE));
    }
}
