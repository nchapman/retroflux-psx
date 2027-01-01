//! Everything the GPU makes of pixels: VRAM, the texels and palette latched
//! from it, and the picture scanned out. The console never waits to see any of
//! it, except in downloads, so [`super::worker`] can fill it in elsewhere.
//!
//! What a draw costs depends on which cache lines it fetches, but not on what
//! they hold. [`Keys`] alone therefore times the operations that [`Canvas`]
//! carries out, by way of the same code.
use super::draw::{Drawing, Line, Rectangle, Scratch, Span, Style, Triangle};
use super::enhanced::{self, Enhanced, Line as Shown, LineSource, Source};
use super::transfer::{Cursor, address, dimensions, position};
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};
use std::ops::Range;

/// A change to the canvas.
pub(super) enum Op {
    Palette(Clut),
    /// Texture fetches start over.
    ForgetTexture,
    /// So do palettes.
    Forget,
    Reset,
    Triangle(Triangle),
    Rectangle(Rectangle),
    Line(Line),
    Copy(Copy),
    Fill(Fill),
    Upload(Cursor, Mask, Range<usize>),
    Row(Row),
    /// Blank the first columns of the first rows of the picture.
    Clear(usize, usize),
    Publish(Crop),
    /// Nothing comes after a quad's first half, or nothing that is drawn. Its
    /// corners' unrounded positions are all known, or not.
    Held(bool),
    /// The console gives up on its command or upload.
    Abort,
    /// Games start on the next frame.
    Vblank,
}

impl Op {
    /// Only account for the cost.
    pub fn time(&self, keys: &mut Keys) {
        match self {
            Self::Palette(clut) => {
                keys.latch(*clut);
            }
            Self::ForgetTexture => keys.forget_texture(),
            Self::Forget => keys.forget(),
            Self::Reset => *keys = Keys::default(),
            Self::Triangle(t) => t.draw(keys),
            Self::Rectangle(r) => r.draw(keys),
            // The console prices these by their size.
            Self::Line(_)
            | Self::Copy(_)
            | Self::Fill(_)
            | Self::Upload(..)
            | Self::Row(_)
            | Self::Clear(..)
            | Self::Publish(_)
            | Self::Held(_)
            | Self::Abort
            | Self::Vblank => {}
        }
    }

    /// Roughly the cost, from the size alone.
    pub fn estimate(&self) -> i32 {
        match self {
            Self::Triangle(t) => t.estimate(),
            Self::Rectangle(r) => r.estimate(),
            // Only asked for when it changes, so it has to be read.
            Self::Palette(clut) => clut.count as i32,
            _ => 0,
        }
    }

    /// Uploads index `words`.
    #[inline]
    pub fn run(&self, canvas: &mut Canvas, words: &[u32]) {
        match self {
            Self::Palette(clut) => canvas.palette(*clut),
            Self::ForgetTexture => canvas.cache.keys.forget_texture(),
            Self::Forget => canvas.cache.keys.forget(),
            Self::Reset => canvas.cache = Cache::default(),
            Self::Triangle(t) => {
                canvas.enhance(|e, source| t.enhance(e, source));
                if canvas.loose {
                    t.draw_loosely(canvas);
                } else {
                    t.draw(canvas);
                }
            }
            Self::Rectangle(r) => {
                canvas.enhance(|e, source| r.enhance(e, source));
                if canvas.loose {
                    r.draw_loosely(canvas);
                } else {
                    r.draw(canvas);
                }
            }
            Self::Line(line) => {
                canvas.enhance(|e, source| line.enhance(e, source));
                line.draw(&mut canvas.vram);
            }
            Self::Copy(copy) => canvas.copy(copy),
            Self::Fill(fill) => canvas.fill(fill),
            Self::Upload(cursor, mask, range) => {
                canvas.upload(*cursor, *mask, &words[range.clone()]);
            }
            Self::Row(row) => canvas.show(row),
            Self::Clear(rows, columns) => {
                let (rows_of, _) = canvas.pixels.as_chunks_mut::<STRIDE>();
                for row in rows_of.iter_mut().take(*rows) {
                    row[..*columns].fill(0);
                }
                canvas.enhance(|e, _| e.clear(*rows, *columns));
            }
            Self::Publish(crop) => {
                canvas.enhance(|e, _| e.publish(crop.x, crop.width, crop.height));
                canvas.publish(crop);
            }
            Self::Held(whole) => {
                canvas.enhance(|e, source| Triangle::enhance_held(e, source, *whole));
            }
            Self::Abort => canvas.enhance(|e, source| {
                e.adopt(source.vram);
                Triangle::enhance_held(e, source, true);
            }),
            Self::Vblank => canvas.enhance(|e, source| e.show_deferred(source.vram)),
        }
    }
}

/// The canvas while it is at hand. [`super::worker`] may have it instead.
#[cfg_attr(test, derive(Clone))]
pub(super) struct Lendable(pub Option<Box<Canvas>>);

impl From<Canvas> for Lendable {
    fn from(canvas: Canvas) -> Self {
        Self(Some(Box::new(canvas)))
    }
}

impl std::ops::Deref for Lendable {
    type Target = Canvas;

    fn deref(&self) -> &Canvas {
        self.0.as_ref().expect("the canvas is away")
    }
}

impl std::ops::DerefMut for Lendable {
    fn deref_mut(&mut self) -> &mut Canvas {
        self.0.as_mut().expect("the canvas is away")
    }
}

/// Draws spans, or pretends to.
pub(super) trait Pen {
    fn charge(&mut self, clocks: i32);
    fn span(&mut self, style: &Style, y: i32, xs: Range<i32>, span: Span);
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Clut {
    key: u32,
    count: usize,
}

impl Clut {
    /// None if this texture format has no palette.
    pub fn new(clut: u32, drawing: &Drawing) -> Option<Self> {
        let depth = drawing.depth();
        (depth != 2).then_some(Self {
            key: (clut & 0x7fff) | (depth << 16),
            count: Self::entries(depth),
        })
    }

    fn entries(depth: u32) -> usize {
        if depth == 0 { 16 } else { 256 }
    }
}

/// How a transfer treats the mask bits.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct Mask {
    pub force: u16,
    pub check: u16,
}

impl Mask {
    pub fn new(drawing: &Drawing) -> Self {
        Self {
            force: (drawing.mask as u16 & 1) << 15,
            check: (drawing.mask as u16 & 2) << 14,
        }
    }
}

pub(super) struct Copy {
    pub src: u32,
    pub dst: u32,
    pub size: u32,
    pub mask: Mask,
}

pub(super) struct Fill {
    pub rgb: u32,
    pub origin: u32,
    pub width: usize,
    pub rows: u32,
    pub skip: Option<u32>,
}

/// A line of the display, and where it comes from in VRAM.
pub(super) struct Row {
    pub line: Shown,
    pub x: usize,
    pub y: usize,
    pub interlaced: bool,
    /// The same line of the other field, if that has rows of its own.
    pub other: Option<usize>,
}

#[derive(Clone, Copy)]
pub(super) struct Crop {
    pub x: usize,
    pub width: usize,
    pub height: usize,
}

/// Which palette and cache lines are latched.
#[derive(Clone, PartialEq)]
pub(super) struct Keys {
    palette: u32,
    tags: [u32; 256],
    /// Not yet paid.
    pub cost: i32,
}

impl Default for Keys {
    fn default() -> Self {
        Self {
            palette: u32::MAX,
            tags: [u32::MAX; 256],
            cost: 0,
        }
    }
}

impl Keys {
    pub(super) fn forget_texture(&mut self) {
        self.tags.fill(u32::MAX);
    }

    fn forget(&mut self) {
        self.forget_texture();
        self.palette = u32::MAX;
    }

    pub(super) fn latched(&self) -> Option<Clut> {
        (self.palette != u32::MAX).then_some(Clut {
            key: self.palette,
            count: Clut::entries(self.palette >> 16),
        })
    }

    /// Whether the palette has to be read.
    fn latch(&mut self, clut: Clut) -> bool {
        let new = self.palette != clut.key;
        if new {
            self.palette = clut.key;
            self.cost += clut.count as i32;
            #[cfg(feature = "profile")]
            crate::profile::add(
                crate::profile::Counter::GpuPaletteEntries,
                clut.count as u64,
            );
        }
        new
    }

    /// The line's place in the cache, and whether it has to be read.
    #[inline(always)]
    pub fn fetch<const DEPTH: u32>(&mut self, tag: u32) -> (usize, bool) {
        let slot = texture_slot(DEPTH, tag);
        let miss = self.tags[slot] != tag;
        if miss {
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::GpuTextureMisses, 1);
            self.cost += 4;
            self.tags[slot] = tag;
        }
        (slot, miss)
    }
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

// Like Beetle's CLUT_Cache and TexCache_Data, these are hardware latches:
// cached texels may differ from VRAM and hits affect timing.
#[cfg_attr(test, derive(Clone))]
pub(super) struct Cache {
    pub keys: Keys,
    pub palette: [u16; 256],
    // Four VRAM words, low word first, matching the state's byte order.
    pub texture: [u64; 256],
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            keys: Keys::default(),
            palette: [0; 256],
            texture: [0; 256],
        }
    }
}

impl Cache {
    pub const SIZE: usize = u32::SIZE + 256 * (5 * u16::SIZE + u32::SIZE);

    pub fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.keys.palette)?;
        w.write(&self.palette)?;
        w.write(&self.keys.tags)?;
        w.write(&self.texture)
    }

    pub fn decode(r: &mut Reader<'_>, drawing: &Drawing) -> Result<Self> {
        let offset = r.position();
        let palette_key = r.read()?;
        let palette = r.read()?;
        let tags: [u32; 256] = r.read()?;
        let texture = r.read()?;
        if palette_key != u32::MAX && palette_key & !0x17fff != 0 {
            return Err(Error::new(
                offset,
                Kind::Invariant("invalid GPU palette key"),
            ));
        }
        for (slot, &tag) in tags.iter().enumerate() {
            if tag != u32::MAX
                && (tag & !0x7fffc != 0 || texture_slot(drawing.depth(), tag) != slot)
            {
                return Err(Error::new(
                    offset,
                    Kind::Invariant("invalid GPU texture tag"),
                ));
            }
        }
        Ok(Self {
            keys: Keys {
                palette: palette_key,
                tags,
                cost: 0,
            },
            palette,
            texture,
        })
    }
}

// 2800 clocks at the fastest pixel rate, two fields of 240 lines.
pub(super) const STRIDE: usize = 700;
pub(super) const MAX_ROWS: usize = 480;

#[cfg_attr(test, derive(Clone))]
pub(super) struct Canvas {
    pub vram: Box<[u16]>,
    pub cache: Cache,
    /// The frontend's woven surface.
    pub pixels: Vec<u32>,
    /// The last complete picture, unless it can stay among the pixels.
    published: Vec<u32>,
    in_place: Option<Crop>,
    /// Another picture, drawn from the same operations.
    pub enhanced: Option<Box<Enhanced>>,
    /// Read texels straight from VRAM, not through the latches.
    pub loose: bool,
    /// For drawing loosely.
    pub scratch: Scratch,
}

impl Default for Canvas {
    fn default() -> Self {
        Self {
            vram: vec![0; 1024 * 512].into_boxed_slice(),
            cache: Cache::default(),
            pixels: vec![0; STRIDE * MAX_ROWS],
            published: Vec::new(),
            in_place: None,
            enhanced: None,
            loose: false,
            scratch: Scratch::default(),
        }
    }
}

impl Canvas {
    pub fn resume(vram: Box<[u16]>, cache: Cache, pixels: Vec<u32>, published: Vec<u32>) -> Self {
        Self {
            vram,
            cache,
            pixels,
            published,
            in_place: None,
            enhanced: None,
            loose: false,
            scratch: Scratch::default(),
        }
    }

    #[inline]
    fn enhance(&mut self, run: impl FnOnce(&mut Enhanced, Source<'_>)) {
        if let Some(enhanced) = &mut self.enhanced {
            let source = Source {
                vram: &self.vram,
                palette: &self.cache.palette,
            };
            run(enhanced, source);
        }
    }

    fn palette(&mut self, clut: Clut) {
        if !self.cache.keys.latch(clut) {
            return;
        }
        let base = (clut.key as usize & 0x7fff) * 16;
        for (i, value) in self.cache.palette[..clut.count].iter_mut().enumerate() {
            *value = self.vram[(base & !1023) | ((base + i) & 1023)];
        }
    }

    /// Whether the mask lets the pixel change.
    #[inline]
    pub fn store(&mut self, mask: Mask, index: usize, value: u16) -> bool {
        let open = self.vram[index] & mask.check == 0;
        if open {
            self.vram[index] = value | mask.force;
        }
        open
    }

    pub fn upload(&mut self, mut cursor: Cursor, mask: Mask, words: &[u32]) {
        for word in words {
            for pixel in [*word as u16, (word >> 16) as u16] {
                #[cfg(feature = "profile")]
                crate::profile::add(crate::profile::Counter::GpuUploadPixels, 1);
                let position = cursor.position();
                if self.store(mask, cursor.next(), pixel)
                    && let Some(e) = &mut self.enhanced
                {
                    e.wrote(position);
                }
                if cursor.finished() {
                    // Otherwise once it is aborted or about to be displayed.
                    self.enhance(|e, source| e.adopt(source.vram));
                    return;
                }
            }
        }
    }

    fn copy(&mut self, copy: &Copy) {
        let (width, height) = dimensions(copy.size);
        // Overlap sees writes from previous bursts, but not within a burst.
        let mut burst = [0; 128];
        for y in 0..height {
            for x in (0..width).step_by(128) {
                let pixels = &mut burst[..(width - x).min(128) as usize];
                for (i, pixel) in pixels.iter_mut().enumerate() {
                    *pixel = self.vram[address(copy.src, x + i as u32, y)];
                }
                for (i, &pixel) in pixels.iter().enumerate() {
                    self.store(copy.mask, address(copy.dst, x + i as u32, y), pixel);
                }
            }
        }
        self.enhance(|e, source| {
            let copy = enhanced::Copy {
                from: position(copy.src),
                to: position(copy.dst),
                size: [width as i32, height as i32],
                force: copy.mask.force,
                check: copy.mask.check,
            };
            e.copy(copy, source.vram);
        });
    }

    fn fill(&mut self, fill: &Fill) {
        self.enhance(|e, source| {
            let [x, y] = position(fill.origin & !15);
            let rect = [x, y, fill.width as i32, fill.rows as i32];
            let skip = fill.skip.filter(|_| !e.settings.deinterlace);
            e.fill(fill.rgb, rect, skip, source);
        });
        let value = ((fill.rgb >> 3) & 31) | ((fill.rgb >> 6) & 0x3e0) | ((fill.rgb >> 9) & 0x7c00);
        for y in 0..fill.rows {
            let y = (fill.origin >> 16) + y;
            if fill.skip == Some(y & 1) {
                continue;
            }
            // Fill bypasses both mask bits, draw offset and clipping.
            let left = (fill.origin & 1008) as usize;
            let row = &mut self.vram[address(0, 0, y)..][..1024];
            let right = (left + fill.width).min(1024);
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::GpuFillPixels, fill.width as u64);
            row[left..right].fill(value as u16);
            row[..left + fill.width - right].fill(value as u16);
        }
    }

    fn show(&mut self, row: &Row) {
        self.show_native(row);
        let Some(e) = &mut self.enhanced else {
            return;
        };
        let line = &row.line;
        let native = &self.pixels[line.y * STRIDE..][..line.width];
        if let LineSource::Vram { y, .. } = line.source {
            e.adopt_row(&self.vram, y);
        }
        if e.settings.deinterlace && row.interlaced {
            e.scan_pair(line.clone(), row.other, native);
        } else {
            e.scan(line, native);
        }
    }

    fn show_native(&mut self, Row { line, x, y, .. }: &Row) {
        let dest = &mut self.pixels[line.y * STRIDE..][..line.width];
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::GpuScanoutPixels, dest.len() as u64);
        dest[..line.visible.start].fill(0);
        dest[line.visible.end..].fill(0);
        let dest = &mut dest[line.visible.clone()];
        let row = &self.vram[y * 1024..][..1024];
        match line.source {
            LineSource::Blank => {}
            LineSource::Video => {
                #[cfg(feature = "profile")]
                crate::profile::add(
                    crate::profile::Counter::GpuScanout24Pixels,
                    dest.len() as u64,
                );
                let byte = |i: usize| u32::from((row[(i / 2) & 1023] >> (8 * (i & 1))) & 255);
                for (i, pixel) in dest.iter_mut().enumerate() {
                    let i = 2 * x + 3 * i;
                    *pixel = (byte(i) << 16) | (byte(i + 1) << 8) | byte(i + 2);
                }
            }
            LineSource::Vram { .. } => {
                #[cfg(feature = "profile")]
                crate::profile::add(
                    crate::profile::Counter::GpuScanout15Pixels,
                    dest.len() as u64,
                );
                // A visible row is shorter than VRAM's stride. Split at its
                // only possible wrap so both RGB555 spans can vectorize.
                let tail = &row[*x..];
                let (first, wrapped) = dest.split_at_mut(tail.len().min(dest.len()));
                for (out, input) in [(first, tail), (wrapped, row)] {
                    for (pixel, &word) in out.iter_mut().zip(input) {
                        let p = u32::from(word);
                        *pixel = ((p & 31) << 19) | ((p & 0x3e0) << 6) | ((p & 0x7c00) >> 7);
                    }
                }
            }
        }
    }

    /// The last complete picture, and pixels from one row to the next.
    /// `width` is the picture's.
    pub fn published(&self, width: usize) -> (&[u32], usize) {
        match &self.in_place {
            Some(crop) if crop.height != 0 => (&self.pixels[crop.x..], STRIDE),
            _ => (&self.published, width),
        }
    }

    fn publish(&mut self, crop: &Crop) {
        // A frame ends here, so nothing draws over it before it is shown.
        // An enhanced picture starts from a copy.
        self.in_place = (self.loose && self.enhanced.is_none()).then_some(*crop);
        if self.in_place.is_some() {
            return;
        }
        self.published.clear();
        for row in self.pixels.as_chunks::<STRIDE>().0.iter().take(crop.height) {
            self.published
                .extend_from_slice(&row[crop.x..crop.x + crop.width]);
        }
        #[cfg(feature = "profile")]
        crate::profile::add(
            crate::profile::Counter::GpuPublishedPixels,
            self.published.len() as u64,
        );
    }
}
