//! GPU renderer for resolved draws. It produces software.rs's exact pixels.
//!
//! Draws are recorded and sorted into tiles here, then replayed by a compute
//! shader. A batch ends where a later command needs something that it would
//! overwrite: a texture whose native VRAM has changed, or scaled pixels that
//! are to be copied or displayed. The console never waits for any of this;
//! only the finished picture is read back, once per presented frame.
use super::prim::{Prim, TILE, Texture};
use super::{Copy, Rect, Source, unwrap};
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};
use wgpu::BufferUsages as Usage;

const MAX_PRIMS: usize = 4096;
const MAX_LINKS: usize = 1 << 17;
const MAX_PALETTE_WORDS: usize = 1 << 16;
// Give the GPU work while the console is still drawing.
const EAGER_LINKS: usize = 1 << 14;
// Both fields of the widest mode, plus lines after its presentation, so that
// a frame needs only one wait for the GPU.
const SCREEN_PIXELS: usize = 700 * 512;
const MAX_LINES: usize = 512;
const NONE: u32 = u32::MAX;
const TIMEOUT: Duration = Duration::from_secs(10);

/// 16x16 blocks of native VRAM, a bit per column in each row.
#[derive(Clone, Copy, Default, PartialEq)]
struct Cells([u64; 32]);

impl Cells {
    const ALL: Self = Self([u64::MAX; 32]);

    fn new(rect: Rect) -> Self {
        let mut cells = Self::default();
        for [x, y, w, h] in unwrap(rect) {
            let columns = (x + w - 1) / 16 - x / 16 + 1;
            let mask = (u64::MAX >> (64 - columns)) << (x / 16);
            for row in &mut cells.0[(y / 16) as usize..=((y + h - 1) / 16) as usize] {
                *row |= mask;
            }
        }
        cells
    }

    fn and(self, other: Self) -> Self {
        Self(std::array::from_fn(|i| self.0[i] & other.0[i]))
    }

    fn overlaps(self, other: Self) -> bool {
        self.and(other) != Self::default()
    }

    fn insert(&mut self, other: Self) {
        for (row, more) in self.0.iter_mut().zip(other.0) {
            *row |= more;
        }
    }
}

// Keep in step with hardware.wgsl.
mod kind {
    pub const SHADED: u32 = 0;
    pub const TEXTURED: u32 = 1;
    pub const SEED: u32 = 2;
    pub const COPY: u32 = 3;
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
type Record = [u32; 36];
type Link = [u32; 8];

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

// Every block of native VRAM that a texture can sample.
fn texture_cells(t: &Texture) -> Cells {
    let [[u0, u1], [v0, v1]] = t.reach;
    let words = 2 - t.depth();
    let (x0, x1) = (u0 >> words, u1 >> words);
    let page = [(t.mode & 15) as i32 * 64, (t.mode & 16) as i32 * 16];
    Cells::new([page[0] + x0, page[1] + v0, x1 - x0 + 1, v1 - v0 + 1])
}

/// Work for one submission: snapshots and scanout of the surface as it is,
/// then draws on top.
struct Batch {
    prims: Vec<Record>,
    links: Vec<Link>,
    /// Tile number and first link.
    tiles: Vec<[u32; 2]>,
    /// Last link of each entry in `tiles`.
    tails: Vec<u32>,
    /// Entry in `tiles` of every tile of the surface.
    slots: Vec<u32>,
    palettes: Vec<u32>,
    palette: Range<usize>,
    /// Native VRAM that draws read, and native area of what they write in
    /// even and odd rows. An interlaced display shows one parity while the
    /// console draws the other.
    reads: Cells,
    writes: [Cells; 2],
    /// Surface offset, scratch offset and length of rows that copies read.
    snapshots: Vec<[u64; 3]>,
    scratch: usize,
    lines: Vec<[u32; 4]>,
}

impl Batch {
    fn new(shift: u32) -> Self {
        Self {
            prims: Vec::new(),
            links: Vec::new(),
            tiles: Vec::new(),
            tails: Vec::new(),
            slots: vec![NONE; ((1024 * 512) << (2 * shift)) / (TILE * TILE) as usize],
            palettes: Vec::new(),
            palette: 0..0,
            reads: Cells::default(),
            writes: Default::default(),
            snapshots: Vec::new(),
            scratch: 0,
            lines: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.prims.is_empty() && self.snapshots.is_empty() && self.lines.is_empty()
    }

    fn clear(&mut self) {
        for [tile, _] in self.tiles.drain(..) {
            self.slots[tile as usize] = NONE;
        }
        self.prims.clear();
        self.links.clear();
        self.tails.clear();
        self.palettes.clear();
        self.palette = 0..0;
        self.reads = Cells::default();
        self.writes = Default::default();
        self.snapshots.clear();
        self.scratch = 0;
        self.lines.clear();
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

/// Part of the woven surface that the GPU has yet to deliver.
struct Pending {
    y: usize,
    columns: Range<usize>,
    offset: usize,
    /// Columns that the display has cleared since.
    cleared: usize,
}

pub(super) struct Hardware {
    pub shift: u32,
    gpu: Gpu,
    batch: Batch,
    /// Native VRAM that has changed since the GPU's copy of it.
    stale: Cells,
    pending: Vec<Pending>,
    screen: usize,
}

impl Hardware {
    pub fn new(shift: u32) -> Outcome<Self> {
        Ok(Self {
            shift,
            gpu: guard(|| Gpu::new(shift))?,
            batch: Batch::new(shift),
            stale: Cells::ALL,
            pending: Vec::new(),
            screen: 0,
        })
    }

    /// The first thing that went wrong. Every picture since is unusable.
    pub fn failure(&self) -> Option<&str> {
        self.gpu.failed.get().map(String::as_str)
    }

    /// Native pixels are about to change, or have.
    pub fn touch(&mut self, rect: Rect) {
        self.stale.insert(Cells::new(rect));
    }

    /// Forget all work in progress. The whole surface must be seeded next.
    pub fn discard(&mut self) {
        self.batch.clear();
        self.pending.clear();
        self.screen = 0;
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
            || self.batch.scratch + area > self.gpu.scratch_pixels()
        {
            self.flush();
            self.gpu.reserve_scratch(area);
        }
        let base = self.batch.scratch;
        self.batch.scratch += area;
        let stride = (w as usize) << shift;
        let wrap = |axis: usize, v: i32| v & [1023, 511][axis];
        let [fx, fy] = [0, 1].map(|i| wrap(i, copy.from[i]));
        for [x, y, pw, ph] in unwrap(source) {
            // Where this piece starts within the rectangle.
            let (dx, dy) = ((x - fx) & 1023, (y - fy) & 511);
            for row in 0..(ph as usize) << shift {
                let from =
                    ((((y as usize) << shift) + row) << (10 + shift)) + ((x as usize) << shift);
                let to =
                    base + (((dy as usize) << shift) + row) * stride + ((dx as usize) << shift);
                self.batch
                    .snapshots
                    .push([from, to, (pw as usize) << shift].map(|v| 4 * v as u64));
            }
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

    /// Display a line's visible columns from the surface as it is now.
    pub fn scan(
        &mut self,
        y: usize,
        columns: Range<usize>,
        [vx, vy]: [usize; 2],
        woven: &mut [u32],
    ) {
        let shift = self.shift;
        let width = columns.len() << shift;
        let area = width << shift;
        self.supersede(y);
        if area == 0 {
            return;
        }
        let source = [vx as i32, vy as i32, columns.len() as i32, 1];
        if self.screen + area > SCREEN_PIXELS << (2 * shift) {
            self.collect(woven);
        }
        if Cells::new(source).overlaps(self.batch.writes[vy & 1])
            || self.batch.lines.len() == MAX_LINES
        {
            self.flush();
        }
        self.batch
            .lines
            .push([vx, vy, self.screen, width].map(|v| v as u32));
        self.pending.push(Pending {
            y,
            columns: columns.start << shift..columns.end << shift,
            offset: self.screen,
            cleared: 0,
        });
        self.screen += area;
    }

    /// Something else now fills a line that may still be pending.
    pub fn supersede(&mut self, y: usize) {
        self.pending.retain(|p| p.y != y);
    }

    pub fn clear(&mut self, rows: usize, columns: usize) {
        for p in self.pending.iter_mut().filter(|p| p.y < rows) {
            p.cleared = p.cleared.max(columns << self.shift);
        }
    }

    /// Wait for all displayed lines and put them where they belong.
    pub fn collect(&mut self, woven: &mut [u32]) {
        self.flush();
        let words = std::mem::take(&mut self.screen);
        let shift = self.shift;
        let stride = super::STRIDE << shift;
        let pending = std::mem::take(&mut self.pending);
        if words == 0 || pending.is_empty() || self.failure().is_some() {
            return;
        }
        let gpu = &self.gpu;
        let result = guard(|| {
            gpu.read([&gpu.screen, &gpu.staging], words, |pixels| {
                for p in &pending {
                    let width = p.columns.len();
                    for sub in 0..1 << shift {
                        let row = &mut woven[((p.y << shift) + sub) * stride..][..stride];
                        row[p.columns.clone()]
                            .copy_from_slice(&pixels[p.offset + sub * width..][..width]);
                        row[..p.cleared].fill(0);
                    }
                }
            })
        });
        if let Err(e) = result {
            self.gpu.fail(e.to_string());
        }
    }

    fn fits(&self, [x0, y0, x1, y1]: [i32; 4]) -> bool {
        let span = |a: i32, b: i32| ((b - 1) / TILE - a / TILE + 1) as usize;
        self.batch.prims.len() < MAX_PRIMS
            && self.batch.links.len() + span(x0, x1) * span(y0, y1) <= MAX_LINKS
            && self.batch.palettes.len() + 128 <= MAX_PALETTE_WORDS
    }

    fn reserve(&mut self, bounds: [i32; 4]) {
        if self.batch.links.len() >= EAGER_LINKS || !self.fits(bounds) {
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
                let pixels = &vram[band * 16 * 1024..][..16 * 1024];
                if self.stale.0[band] & self.batch.reads.0[band] == 0 {
                    self.gpu.update_native(band * 16 * 1024, pixels);
                    self.stale.0[band] = 0;
                    continue;
                }
                for column in (0..64).filter(|c| mask & (1 << c) != 0) {
                    for row in 0..16 {
                        let at = row * 1024 + column * 16;
                        self.gpu
                            .update_native(band * 16 * 1024 + at, &pixels[at..at + 16]);
                    }
                }
                self.stale.0[band] &= !mask;
            }
        }
        self.batch.reads.insert(cells);
    }

    fn flush(&mut self) {
        if !self.batch.is_empty() && self.failure().is_none() {
            let (gpu, batch) = (&self.gpu, &self.batch);
            if let Err(e) = guard(|| gpu.submit(batch, self.shift)) {
                gpu.fail(e.to_string());
            }
        }
        self.batch.clear();
    }

    #[cfg(test)]
    pub fn pixels(&mut self) -> Vec<u16> {
        self.flush();
        let words = (1024 * 512) << (2 * self.shift);
        let mut out = Vec::new();
        let staging = staging(&self.gpu.device, words);
        self.gpu
            .read([&self.gpu.surface, &staging], words, |pixels| {
                out.extend(pixels.iter().map(|&p| p as u16));
            })
            .unwrap();
        out
    }

    /// Take the device away, as a driver reset would.
    #[cfg(test)]
    pub fn lose_device(&mut self) {
        self.gpu.device.destroy();
    }
}

type Outcome<T> = Result<T, Box<dyn std::error::Error>>;

/// Run GPU work. wgpu panics on some errors of the driver, such as a device
/// that is lost during a wait.
fn guard<T>(work: impl FnOnce() -> Outcome<T>) -> Outcome<T> {
    // The caller abandons whatever a panic leaves behind.
    catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|panic| {
        let text = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied());
        Err(text.unwrap_or("the graphics driver failed").into())
    })
}

/// Only what the renderer uses at this scale, because small GPUs offer less
/// than the defaults.
fn limits(shift: u32) -> wgpu::Limits {
    let surface = (4 * 1024 * 512) << (2 * shift);
    let links = MAX_LINKS * size_of::<Link>();
    let largest = surface.max(links) as u64;
    wgpu::Limits {
        max_storage_buffers_per_shader_stage: 7,
        max_storage_buffer_binding_size: largest,
        max_buffer_size: largest,
        ..wgpu::Limits::downlevel_defaults()
    }
}

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    draw: wgpu::ComputePipeline,
    scan: wgpu::ComputePipeline,
    surface: wgpu::Buffer,
    vram: wgpu::Buffer,
    prims: wgpu::Buffer,
    links: wgpu::Buffer,
    tiles: wgpu::Buffer,
    palettes: wgpu::Buffer,
    scratch: wgpu::Buffer,
    lines: wgpu::Buffer,
    screen: wgpu::Buffer,
    /// Where the CPU reads `screen`.
    staging: wgpu::Buffer,
    draw_group: wgpu::BindGroup,
    scan_groups: [wgpu::BindGroup; 2],
    /// The first error. Nothing after it can be trusted.
    failed: Arc<OnceLock<String>>,
}

fn storage(device: &wgpu::Device, words: usize, usage: Usage) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 4 * words as u64,
        usage: Usage::STORAGE | usage,
        mapped_at_creation: false,
    })
}

fn staging(device: &wgpu::Device, words: usize) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 4 * words as u64,
        usage: Usage::MAP_READ | Usage::COPY_DST,
        mapped_at_creation: false,
    })
}

fn bind(
    device: &wgpu::Device,
    pipeline: &wgpu::ComputePipeline,
    group: u32,
    buffers: &[&wgpu::Buffer],
) -> wgpu::BindGroup {
    let entries: Vec<_> = (0..)
        .zip(buffers)
        .map(|(binding, buffer)| wgpu::BindGroupEntry {
            binding,
            resource: buffer.as_entire_binding(),
        })
        .collect();
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(group),
        entries: &entries,
    })
}

fn pipeline(
    device: &wgpu::Device,
    module: &wgpu::ShaderModule,
    entry: &str,
    shift: u32,
) -> wgpu::ComputePipeline {
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(entry),
        layout: None,
        module,
        entry_point: Some(entry),
        compilation_options: wgpu::PipelineCompilationOptions {
            constants: &[("SHIFT", f64::from(shift))],
            ..Default::default()
        },
        cache: None,
    })
}

/// The queue waits for the GPU without a limit when it is dropped, and aborts
/// the process on some errors. Leak it if the GPU has failed.
impl Drop for Gpu {
    fn drop(&mut self) {
        if self.failed.get().is_some() {
            std::mem::forget((self.device.clone(), self.queue.clone()));
        }
    }
}

impl Gpu {
    fn new(shift: u32) -> Outcome<Self> {
        let instance = wgpu::Instance::default();
        let adapter = pollster::block_on(instance.request_adapter(&Default::default()))?;
        // A GPU that is emulated on the CPU is slower than software.rs.
        if !matches!(
            adapter.get_info().device_type,
            wgpu::DeviceType::IntegratedGpu | wgpu::DeviceType::DiscreteGpu
        ) {
            return Err("no physical GPU".into());
        }
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                required_limits: limits(shift),
                ..Default::default()
            }))?;
        // By default an error would panic. Mark the renderer as lost instead.
        let failed = Arc::new(OnceLock::new());
        let lost = Arc::clone(&failed);
        device.set_device_lost_callback(move |_, reason| {
            let _ = lost.set(reason);
        });
        let errors = Arc::clone(&failed);
        device.on_uncaptured_error(Arc::new(move |e| {
            let _ = errors.set(e.to_string());
        }));
        let module = device.create_shader_module(wgpu::include_wgsl!("hardware.wgsl"));
        let draw = pipeline(&device, &module, "draw", shift);
        let scan = pipeline(&device, &module, "scan", shift);

        let pixels = |native: usize| native << (2 * shift);
        let surface = storage(&device, pixels(1024 * 512), Usage::COPY_SRC);
        let vram = storage(&device, 1024 * 512 / 2, Usage::COPY_DST);
        let prims = storage(
            &device,
            MAX_PRIMS * size_of::<Record>() / 4,
            Usage::COPY_DST,
        );
        let links = storage(&device, MAX_LINKS * size_of::<Link>() / 4, Usage::COPY_DST);
        let tiles = storage(&device, pixels(1024), Usage::COPY_DST);
        let palettes = storage(&device, MAX_PALETTE_WORDS, Usage::COPY_DST);
        let scratch = storage(&device, pixels(128 * 128), Usage::COPY_DST);
        let lines = storage(&device, MAX_LINES * 4, Usage::COPY_DST);
        let screen = storage(&device, pixels(SCREEN_PIXELS), Usage::COPY_SRC);
        let staging = staging(&device, pixels(SCREEN_PIXELS));
        let inputs = [&surface, &vram, &prims, &links, &tiles, &palettes, &scratch];
        let draw_group = bind(&device, &draw, 0, &inputs);
        let scan_groups = [
            bind(&device, &scan, 0, &[&surface]),
            bind(&device, &scan, 1, &[&lines, &screen]),
        ];
        // Creation errors arrive no later than this.
        device.poll(wgpu::PollType::Poll)?;
        if let Some(error) = failed.get() {
            return Err(error.clone().into());
        }
        Ok(Self {
            device,
            queue,
            draw,
            scan,
            surface,
            vram,
            prims,
            links,
            tiles,
            palettes,
            scratch,
            lines,
            screen,
            staging,
            draw_group,
            scan_groups,
            failed,
        })
    }

    fn fail(&self, reason: String) {
        // Keep the first reason, which explains the others.
        let _ = self.failed.set(reason);
    }

    fn scratch_pixels(&self) -> usize {
        self.scratch.size() as usize / 4
    }

    fn reserve_scratch(&mut self, pixels: usize) {
        if pixels <= self.scratch_pixels() {
            return;
        }
        self.scratch = storage(&self.device, pixels.next_power_of_two(), Usage::COPY_DST);
        let inputs = [
            &self.surface,
            &self.vram,
            &self.prims,
            &self.links,
            &self.tiles,
            &self.palettes,
            &self.scratch,
        ];
        self.draw_group = bind(&self.device, &self.draw, 0, &inputs);
    }

    fn update_native(&self, start: usize, pixels: &[u16]) {
        self.queue
            .write_buffer(&self.vram, 2 * start as u64, bytemuck::cast_slice(pixels));
    }

    fn submit(&self, batch: &Batch, shift: u32) -> Outcome<()> {
        let mut commands = self.device.create_command_encoder(&Default::default());
        for &[from, to, bytes] in &batch.snapshots {
            commands.copy_buffer_to_buffer(&self.surface, from, &self.scratch, to, bytes);
        }
        let write = |buffer, bytes| self.queue.write_buffer(buffer, 0, bytes);
        let mut pass = commands.begin_compute_pass(&Default::default());
        if let Some(width) = batch.lines.iter().map(|line| line[3]).max() {
            write(&self.lines, bytemuck::cast_slice(&batch.lines));
            pass.set_pipeline(&self.scan);
            pass.set_bind_group(0, &self.scan_groups[0], &[]);
            pass.set_bind_group(1, &self.scan_groups[1], &[]);
            pass.dispatch_workgroups(width.div_ceil(64), (batch.lines.len() as u32) << shift, 1);
        }
        if !batch.tiles.is_empty() {
            write(&self.prims, bytemuck::cast_slice(&batch.prims));
            write(&self.links, bytemuck::cast_slice(&batch.links));
            write(&self.tiles, bytemuck::cast_slice(&batch.tiles));
            write(&self.palettes, bytemuck::cast_slice(&batch.palettes));
            pass.set_pipeline(&self.draw);
            pass.set_bind_group(0, &self.draw_group, &[]);
            pass.dispatch_workgroups(16, batch.tiles.len() as u32, 1);
        }
        drop(pass);
        self.queue.submit([commands.finish()]);
        Ok(())
    }

    /// Wait for the first `words` of a buffer to arrive in another.
    fn read(
        &self,
        [buffer, staging]: [&wgpu::Buffer; 2],
        words: usize,
        receive: impl FnOnce(&[u32]),
    ) -> Outcome<()> {
        let size = 4 * words as u64;
        let mut commands = self.device.create_command_encoder(&Default::default());
        commands.copy_buffer_to_buffer(buffer, 0, staging, 0, size);
        self.queue.submit([commands.finish()]);
        let (sender, mapped) = mpsc::channel();
        staging.map_async(wgpu::MapMode::Read, ..size, move |result| {
            let _ = sender.send(result);
        });
        let start = Instant::now();
        self.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(TIMEOUT),
        })?;
        // Another thread may still be delivering the callback.
        mapped.recv_timeout(TIMEOUT.saturating_sub(start.elapsed()))??;
        if let Some(error) = self.failed.get() {
            return Err(error.clone().into());
        }
        receive(bytemuck::cast_slice(&staging.get_mapped_range(..size)?));
        staging.unmap();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shader_is_valid_without_a_gpu() {
        use wgpu::naga::{front::wgsl, valid};
        let source = include_str!("hardware.wgsl");
        let module =
            wgsl::parse_str(source).unwrap_or_else(|e| panic!("{}", e.emit_to_string(source)));
        let mut validator =
            valid::Validator::new(valid::ValidationFlags::all(), valid::Capabilities::empty());
        if let Err(e) = validator.validate(&module) {
            panic!("{}", e.emit_to_string(source));
        }
    }

    #[test]
    fn a_panic_of_the_driver_becomes_an_error() {
        let error = guard::<()>(|| panic!("lost {}", 1)).unwrap_err();
        assert_eq!(error.to_string(), "lost 1");
        assert_eq!(guard(|| Ok(2)).unwrap(), 2);
    }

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
        let mut batch = Batch::new(0);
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
        let mut batch = Batch::new(0);
        let prim = Prim {
            skip: Some(1),
            ..Prim::area([0, 0, 64, 32])
        };
        batch.push(&prim, encode(&prim, 0), 0);
        assert!(batch.writes == [Cells::new([0, 0, 64, 32]), Cells::default()]);
    }

    #[test]
    fn a_cleared_batch_forgets_its_tiles() {
        let mut batch = Batch::new(0);
        let prim = Prim::area([0, 0, 64, 32]);
        batch.push(&prim, encode(&prim, 0), 0);
        batch.clear();
        assert!(batch.is_empty() && batch.slots.iter().all(|&slot| slot == NONE));
    }
}
