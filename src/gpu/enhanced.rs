//! Optional picture at higher internal resolution, drawn beside the console's.
//!
//! The stock rasterizer stays the only source of VRAM, timing, readbacks and
//! save states. This module receives the same resolved draws, never answers
//! the guest, and rebuilds itself from native VRAM after a restore. Until the
//! game redraws, a restored picture therefore has only native detail.
//!
//! Textures sample native VRAM as it is when a draw starts. The console's
//! texture cache can hold older texels if a program overwrites a texture
//! without GP0(01); which ones depends on the order of native pixels, so
//! there is no equivalent for scaled ones.
//!
//! In 480i the console draws only the rows of the field that is not on screen.
//! Deinterlacing draws every row here and reads the picture once per frame.
//!
//! Policies for scaling 2D, dithering and deinterlacing follow Beetle PSX
//! 0e58788 (gpu_polygon.c, gpu_uv_phase.h, gpu.c, gpu_common.h, gpu_update.h),
//! GPL-2.0-or-later; see NOTICE-Beetle.
mod cells;
#[cfg(feature = "hardware")]
mod hardware;
mod lanes;
pub(super) mod prim;
mod software;
#[cfg(test)]
mod tests;
mod vertices;

use super::display::{MAX_ROWS, STRIDE};
use lanes::Lanes;
use prim::{Corner, Prim};
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard};
pub(super) use vertices::Vertices;

/// Left, top, width, height in native pixels, without wrapping.
type Rect = [i32; 4];

/// What textures read: native VRAM before the draw and the latched palette.
#[derive(Clone, Copy)]
pub(super) struct Source<'a> {
    pub vram: &'a [u16],
    pub palette: &'a [u16; 256],
}

/// GP0(80) between rectangles that may wrap around VRAM.
#[derive(Clone, Copy)]
pub(super) struct Copy {
    pub from: [i32; 2],
    pub to: [i32; 2],
    pub size: [i32; 2],
    pub force: u16,
    pub check: u16,
}

impl Copy {
    // The console reads ahead only a burst of 128 pixels at a time, in scan
    // order. That shows if the destination overlaps the source ahead of it.
    fn feeds_back(&self) -> bool {
        let offset = |axis: usize, size: i32| (self.to[axis] - self.from[axis]) & (size - 1);
        let (dx, dy) = (offset(0, 1024), offset(1, 512));
        let [w, h] = self.size;
        if dy == 0 {
            dx != 0 && dx < w && w > 128
        } else {
            dy < h && (dx < w || 1024 - dx < w)
        }
    }
}

/// Where the enhanced picture places polygon corners.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum Geometry {
    /// On the whole native pixels the console rounds them to.
    #[default]
    Console,
    /// Where the GTE projected them.
    Precise,
    /// Also interpolate textures by depth, not across the screen.
    Perspective,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Settings {
    /// Draw at `1 << shift` times the native resolution.
    pub shift: u32,
    pub geometry: Geometry,
    /// Draw on a GPU if there is one.
    pub hardware: bool,
    /// Show interlaced frames whole, instead of weaving two fields.
    pub deinterlace: bool,
}

impl Settings {
    /// Whether the picture can differ from the console's own.
    pub fn enhances(self) -> bool {
        self.shift != 0 || self.geometry != Geometry::Console
    }
}

/// More would take too much memory and time without a GPU.
pub(crate) const MAX_SOFTWARE_SHIFT: u32 = 2;

/// Scaled VRAM and whoever draws it.
enum Surface {
    Software(Box<Lanes>),
    #[cfg(feature = "hardware")]
    Hardware(Box<hardware::Hardware>),
}

impl Surface {
    /// Also returns where it shows lines.
    fn new(shift: u32, hardware: bool) -> (Self, Woven) {
        #[cfg(feature = "hardware")]
        if hardware {
            match hardware::Hardware::new(shift) {
                Ok(renderer) => {
                    return (Self::Hardware(Box::new(renderer)), Woven::new(shift));
                }
                Err(e) => eprintln!("PSX: drawing in software, without the GPU: {e}"),
            }
        }
        let shift = if hardware {
            shift.min(MAX_SOFTWARE_SHIFT)
        } else {
            shift
        };
        let woven = Woven::new(shift);
        let lanes = Lanes::new(shift, &woven, lanes::default_threads());
        (Self::Software(Box::new(lanes)), woven)
    }

    fn shift(&self) -> u32 {
        match self {
            Self::Software(s) => s.shift,
            #[cfg(feature = "hardware")]
            Self::Hardware(h) => h.shift,
        }
    }
}

/// How the console scanned out one line.
#[derive(Clone)]
pub(super) struct Line {
    /// Row of the woven surface.
    pub y: usize,
    /// Dots written, including blanked borders.
    pub width: usize,
    pub visible: Range<usize>,
    pub source: LineSource,
}

#[derive(Clone, Copy)]
pub(super) enum LineSource {
    Blank,
    /// 15-bit pixels starting at this VRAM position.
    Vram {
        x: usize,
        y: usize,
    },
    /// 24-bit video, which only exists at native resolution.
    Video,
}

/// Rows of the display's surface, which keeps what a field does not replace.
/// Whoever draws can also write them.
#[derive(Clone)]
struct Woven {
    shift: u32,
    rows: Arc<[Mutex<Vec<u32>>]>,
}

impl Woven {
    fn new(shift: u32) -> Self {
        let row = || Mutex::new(vec![0; STRIDE << (2 * shift)]);
        Self {
            shift,
            rows: std::iter::repeat_with(row).take(MAX_ROWS).collect(),
        }
    }

    /// Scaled rows of a native one.
    fn row(&self, y: usize) -> MutexGuard<'_, Vec<u32>> {
        self.rows[y].lock().unwrap()
    }

    fn clear(&self, rows: usize, columns: usize) {
        for y in 0..rows {
            for row in self.row(y).chunks_exact_mut(STRIDE << self.shift) {
                row[..columns << self.shift].fill(0);
            }
        }
    }

    /// Display a line. `vram` has the scaled rows that it shows, if they are
    /// at hand. `native` has the line's own pixels.
    fn show(&self, line: &Line, vram: Option<&[u16]>, native: &[u32]) {
        let shift = self.shift;
        let visible = line.visible.start << shift..line.visible.end << shift;
        let mut rows = self.row(line.y);
        for (sub, row) in rows.chunks_exact_mut(STRIDE << shift).enumerate() {
            let row = &mut row[..line.width << shift];
            row[..visible.start].fill(0);
            row[visible.end..].fill(0);
            let row = &mut row[visible.clone()];
            match line.source {
                LineSource::Blank => row.fill(0),
                LineSource::Vram { x, .. } => {
                    let Some(vram) = vram else { continue };
                    let source = &vram[(sub << shift) * 1024..][..1024 << shift];
                    let tail = &source[x << shift..];
                    let (first, wrapped) = row.split_at_mut(tail.len().min(row.len()));
                    for (out, input) in [(first, tail), (wrapped, source)] {
                        for (pixel, &word) in out.iter_mut().zip(input) {
                            *pixel = rgb888(word);
                        }
                    }
                }
                LineSource::Video => {
                    let native = &native[line.visible.clone()];
                    for (block, &pixel) in row.chunks_exact_mut(1 << shift).zip(native) {
                        block.fill(pixel);
                    }
                }
            }
        }
    }
}

/// The first half of a quad whose last corner decides how to draw both.
pub(super) struct Held {
    pub op: u8,
    pub corners: [Corner; 3],
    pub skip: Option<u32>,
}

pub(super) struct Enhanced {
    pub geometry: Geometry,
    pub deinterlace: bool,
    pub vertices: Vertices,
    pub held: Option<Held>,
    surface: Surface,
    // What an upload has written since the surface last adopted it.
    written: Vec<Rect>,
    // Lines of both fields to read when the frame is complete.
    deferred: Vec<Line>,
    // Mirrors of the display's woven surface and its last presentation.
    woven: Woven,
    published: Vec<u32>,
    published_width: usize,
}

fn rgb888(pixel: u16) -> u32 {
    let p = u32::from(pixel);
    ((p & 31) << 19) | ((p & 0x3e0) << 6) | ((p & 0x7c00) >> 7)
}

// Split a rectangle where it crosses the right or bottom edge of VRAM.
fn unwrap([x, y, w, h]: Rect) -> impl Iterator<Item = Rect> {
    let (x, y) = (x & 1023, y & 511);
    let columns = [(x, w.min(1024 - x)), (0, x + w - 1024)];
    let rows = [(y, h.min(512 - y)), (0, y + h - 512)];
    rows.into_iter()
        .flat_map(move |(y, h)| columns.map(|(x, w)| [x, y, w, h]))
        .filter(|&[_, _, w, h]| w > 0 && h > 0)
}

impl Enhanced {
    pub fn new(settings: Settings) -> Self {
        let (surface, woven) = Surface::new(settings.shift, settings.hardware);
        Self {
            geometry: settings.geometry,
            deinterlace: settings.deinterlace,
            vertices: Vertices::new(0),
            held: None,
            surface,
            written: Vec::new(),
            deferred: Vec::new(),
            woven,
            published: Vec::new(),
            published_width: 0,
        }
    }

    pub fn shift(&self) -> u32 {
        self.surface.shift()
    }

    /// Whether a GPU draws the picture.
    #[cfg(all(test, feature = "hardware"))]
    pub fn hardware(&self) -> bool {
        !matches!(self.surface, Surface::Software(_))
    }

    /// Why the GPU has failed. Nothing it has drawn since can be trusted.
    pub fn failure(&self) -> Option<&str> {
        match &self.surface {
            Surface::Software(_) => None,
            #[cfg(feature = "hardware")]
            Surface::Hardware(h) => h.failure(),
        }
    }

    /// Continue without the GPU. Follow this with [`Self::restore`].
    pub fn give_up_hardware(&mut self) {
        let reason = self.failure().unwrap_or("unknown error");
        eprintln!("PSX: continuing in software, because the GPU failed: {reason}");
        let shift = self.shift().min(MAX_SOFTWARE_SHIFT);
        self.woven = Woven::new(shift);
        self.surface = Surface::Software(Box::new(Lanes::new(
            shift,
            &self.woven,
            lanes::default_threads(),
        )));
    }

    /// The console is about to change native pixels, or has.
    pub fn touch(&mut self, rect: Rect) {
        match &mut self.surface {
            Surface::Software(s) => s.touch(rect),
            #[cfg(feature = "hardware")]
            Surface::Hardware(h) => h.touch(rect),
        }
    }

    pub fn draw(&mut self, prim: &Prim, source: Source<'_>) {
        match &mut self.surface {
            Surface::Software(s) => s.draw(prim, source),
            #[cfg(feature = "hardware")]
            Surface::Hardware(h) => h.draw(prim, source),
        }
    }

    pub fn fill(&mut self, rgb: u32, rect: Rect, skip: Option<u32>, source: Source<'_>) {
        for rect in unwrap(rect) {
            self.draw(&Prim::fill(rgb, rect, skip, self.shift()), source);
        }
        self.touch(rect);
    }

    /// Follow a completed native copy.
    pub fn copy(&mut self, copy: Copy, vram: &[u16]) {
        let [x, y] = copy.to;
        let [w, h] = copy.size;
        if copy.feeds_back() {
            return self.seed(vram, [x, y, w, h]);
        }
        self.touch([x, y, w, h]);
        match &mut self.surface {
            Surface::Software(s) => s.copy(copy),
            #[cfg(feature = "hardware")]
            Surface::Hardware(h) => h.copy(copy),
        }
    }

    /// Adopt native pixels that have no scaled counterpart.
    pub fn seed(&mut self, vram: &[u16], rect: Rect) {
        self.touch(rect);
        self.magnify(vram, rect);
    }

    fn magnify(&mut self, vram: &[u16], rect: Rect) {
        for rect in unwrap(rect) {
            match &mut self.surface {
                Surface::Software(s) => s.seed(vram, rect),
                #[cfg(feature = "hardware")]
                Surface::Hardware(h) => h.seed(vram, rect),
            }
        }
    }

    /// An upload changed one pixel. Positions can be past VRAM's edges.
    pub fn wrote(&mut self, [x, y]: [i32; 2]) {
        if let Some([left, top, w, 1]) = self.written.last_mut()
            && *top == y
            && *left + *w == x
        {
            *w += 1;
        } else {
            self.join_rows();
            self.written.push([x, y, 1, 1]);
        }
    }

    // Uploads without a mask end up as one or two rectangles.
    fn join_rows(&mut self) {
        if let [.., [x, y, w, h], last] = &mut self.written[..]
            && *last == [*x, *y + *h, *w, 1]
        {
            *h += 1;
            self.written.pop();
        }
    }

    /// Adopt what an upload has written so far.
    pub fn adopt(&mut self, vram: &[u16]) {
        self.join_rows();
        let written = std::mem::take(&mut self.written);
        // First, since they can share a cell that must be read just once.
        for &rect in &written {
            self.touch(rect);
        }
        for &rect in &written {
            self.magnify(vram, rect);
        }
    }

    /// Adopt an unfinished upload if it has written to a row that is about to
    /// be displayed.
    pub fn adopt_row(&mut self, vram: &[u16], row: usize) {
        let shown = |&[_, y, _, h]: &Rect| (row as i32 - y) & 511 < h;
        if self.written.iter().any(shown) {
            self.adopt(vram);
        }
    }

    /// Start over from the native machine, which sharpens as it redraws.
    pub fn restore(&mut self, vram: &[u16], woven: &[u32], published: (&[u32], usize)) {
        #[cfg(feature = "hardware")]
        if let Surface::Hardware(h) = &mut self.surface {
            h.discard();
        }
        self.held = None;
        self.written.clear();
        self.deferred.clear();
        self.seed(vram, [0, 0, 1024, 512]);
        self.finish();
        let shift = self.shift();
        for (y, row) in woven.as_chunks::<STRIDE>().0.iter().enumerate() {
            let mut rows = self.woven.row(y);
            rows.clear();
            magnify(row, STRIDE, shift, &mut rows);
        }
        let (pixels, width) = published;
        self.published.clear();
        magnify(pixels, width, shift, &mut self.published);
        self.published_width = width << shift;
    }

    /// Show a line of one field together with its neighbor of the other field.
    ///
    /// `other_row` is the neighbor's VRAM row if the fields have their own rows.
    /// While the console displays one field, a game draws the next. Without
    /// skipped rows that changes both, so wait until the frame is complete.
    pub fn scan_pair(&mut self, line: Line, other_row: Option<usize>, native: &[u32]) {
        let mut other = line.clone();
        other.y ^= 1;
        match (&mut other.source, other_row) {
            (LineSource::Vram { y, .. }, Some(row)) => {
                *y = row;
                self.deferred.extend([line, other]);
            }
            // Only this field's row has been converted.
            (LineSource::Video, Some(_)) => self.scan(&line, native),
            _ => {
                self.scan(&line, native);
                self.scan(&other, native);
            }
        }
    }

    /// Show the lines that waited for the frame to be complete. An unfinished
    /// upload has only changed VRAM so far.
    pub fn show_deferred(&mut self, vram: &[u16]) {
        if self.deferred.is_empty() {
            return;
        }
        self.adopt(vram);
        for line in std::mem::take(&mut self.deferred) {
            self.show(&line, &[]);
        }
    }

    /// Show a line as it is now.
    pub fn scan(&mut self, line: &Line, native: &[u32]) {
        self.deferred.retain(|l| l.y != line.y);
        self.show(line, native);
    }

    fn show(&mut self, line: &Line, native: &[u32]) {
        match &mut self.surface {
            Surface::Software(s) => s.show(line, native),
            #[cfg(feature = "hardware")]
            Surface::Hardware(h) => {
                match line.source {
                    LineSource::Vram { x, y } => {
                        h.scan(line.y, line.visible.clone(), [x, y], &self.woven);
                    }
                    _ => h.supersede(line.y),
                }
                // The GPU delivers the line by the next presentation.
                self.woven.show(line, None, native);
            }
        }
    }

    /// Mirror the columns that the display clears at the top of a field.
    pub fn clear(&mut self, rows: usize, columns: usize) {
        match &mut self.surface {
            Surface::Software(s) => s.clear(rows, columns),
            #[cfg(feature = "hardware")]
            Surface::Hardware(h) => {
                self.woven.clear(rows, columns);
                h.clear(rows, columns);
            }
        }
    }

    /// Wait until the woven rows are up to date.
    fn finish(&mut self) {
        match &mut self.surface {
            Surface::Software(s) => s.finish(),
            #[cfg(feature = "hardware")]
            Surface::Hardware(h) => h.collect(&self.woven),
        }
    }

    pub fn publish(&mut self, x: usize, width: usize, height: usize) {
        self.finish();
        let shift = self.shift();
        self.published_width = width << shift;
        self.published.clear();
        for y in 0..height {
            for row in self.woven.row(y).chunks_exact(STRIDE << shift) {
                self.published
                    .extend_from_slice(&row[x << shift..(x + width) << shift]);
            }
        }
    }

    /// Last presented picture and its width.
    pub fn frame(&self) -> (&[u32], usize) {
        (&self.published, self.published_width)
    }
}

fn magnify(pixels: &[u32], width: usize, shift: u32, out: &mut Vec<u32>) {
    for row in pixels.chunks_exact(width.max(1)) {
        let start = out.len();
        out.extend(
            row.iter()
                .flat_map(|&pixel| std::iter::repeat_n(pixel, 1 << shift)),
        );
        for _ in 1..1 << shift {
            out.extend_from_within(start..start + (width << shift));
        }
    }
}

#[cfg(test)]
impl Enhanced {
    #[cfg(feature = "hardware")]
    pub fn lose_hardware(&mut self) {
        if let Surface::Hardware(h) = &mut self.surface {
            h.lose_device();
        }
    }

    /// Everything drawn so far.
    pub fn pixels(&mut self) -> Vec<u16> {
        match &mut self.surface {
            Surface::Software(s) => s.pixels(),
            #[cfg(feature = "hardware")]
            Surface::Hardware(h) => h.pixels(),
        }
    }

    pub fn pixel(&mut self, x: usize, y: usize) -> u16 {
        self.finish();
        let shift = self.shift();
        let sub = y & ((1 << shift) - 1);
        match &self.surface {
            Surface::Software(s) => s.native_row(y >> shift)[((sub * 1024) << shift) + x],
            #[cfg(feature = "hardware")]
            Surface::Hardware(_) => panic!("read all pixels at once"),
        }
    }

    /// Draw on this many threads, or on the caller's.
    pub fn set_threads(&mut self, threads: usize) {
        let shift = self.shift();
        self.surface = Surface::Software(Box::new(Lanes::new(shift, &self.woven, threads)));
    }
}

#[cfg(test)]
impl Clone for Enhanced {
    fn clone(&self) -> Self {
        panic!("a GPU cannot be copied, and only stock tests copy the console's")
    }
}
