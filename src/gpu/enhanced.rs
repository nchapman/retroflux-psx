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
#[cfg(feature = "hardware")]
mod hardware;
pub(super) mod prim;
mod software;
#[cfg(test)]
mod tests;
mod vertices;

use super::display::{MAX_ROWS, STRIDE};
use prim::Prim;
use software::Software;
pub(super) use software::Source;
use std::ops::Range;
pub(super) use vertices::Vertices;

/// Left, top, width, height in native pixels, without wrapping.
type Rect = [i32; 4];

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
    Software(Box<Software>),
    #[cfg(feature = "hardware")]
    Hardware(Box<hardware::Hardware>),
}

impl Surface {
    fn new(shift: u32, hardware: bool) -> Self {
        #[cfg(feature = "hardware")]
        if hardware {
            match hardware::Hardware::new(shift) {
                Ok(renderer) => return Self::Hardware(Box::new(renderer)),
                Err(e) => eprintln!("PSX: drawing in software, without the GPU: {e}"),
            }
        }
        let shift = if hardware {
            shift.min(MAX_SOFTWARE_SHIFT)
        } else {
            shift
        };
        Self::Software(Box::new(Software::new(shift)))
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

pub(super) struct Enhanced {
    pub geometry: Geometry,
    pub deinterlace: bool,
    pub vertices: Vertices,
    surface: Surface,
    // Lines of both fields to read when the frame is complete.
    deferred: Vec<Line>,
    // Mirrors of the display's woven surface and its last presentation.
    woven: Vec<u32>,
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
        let surface = Surface::new(settings.shift, settings.hardware);
        // May be less than requested.
        let shift = surface.shift();
        Self {
            geometry: settings.geometry,
            deinterlace: settings.deinterlace,
            vertices: Vertices::new(settings.geometry, 0),
            surface,
            deferred: Vec::new(),
            woven: vec![0; (STRIDE * MAX_ROWS) << (2 * shift)],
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
        self.surface = Surface::Software(Box::new(Software::new(shift)));
    }

    /// The console is about to change native pixels, or has.
    pub fn touch(&mut self, rect: Rect) {
        match &mut self.surface {
            Surface::Software(_) => _ = rect,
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
        for rect in unwrap(rect) {
            match &mut self.surface {
                Surface::Software(s) => s.seed(vram, rect),
                #[cfg(feature = "hardware")]
                Surface::Hardware(h) => h.seed(vram, rect),
            }
        }
    }

    /// Adopt one native row of a rectangle that is still being uploaded.
    pub fn seed_row(&mut self, vram: &[u16], [x, y, w, h]: Rect, row: i32) {
        if (row - y) & 511 < h {
            self.seed(vram, [x, row, w, 1]);
        }
    }

    /// Start over from the native machine, which sharpens as it redraws.
    pub fn restore(&mut self, vram: &[u16], woven: &[u32], published: (&[u32], usize)) {
        #[cfg(feature = "hardware")]
        if let Surface::Hardware(h) = &mut self.surface {
            h.discard();
        }
        self.deferred.clear();
        self.seed(vram, [0, 0, 1024, 512]);
        let shift = self.shift();
        self.woven.clear();
        magnify(woven, STRIDE, shift, &mut self.woven);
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
    pub fn show_deferred(&mut self, vram: &[u16], upload: Option<Rect>) {
        if self.deferred.is_empty() {
            return;
        }
        if let Some(rect) = upload {
            self.seed(vram, rect);
        }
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
        let shift = self.shift();
        let stride = STRIDE << shift;
        let visible = line.visible.start << shift..line.visible.end << shift;
        #[cfg(feature = "hardware")]
        if let Surface::Hardware(h) = &mut self.surface {
            match line.source {
                LineSource::Vram { x, y } => {
                    h.scan(line.y, line.visible.clone(), [x, y], &mut self.woven);
                }
                _ => h.supersede(line.y),
            }
        }
        for sub in 0..1 << shift {
            let row = &mut self.woven[((line.y << shift) + sub) * stride..][..line.width << shift];
            row[..visible.start].fill(0);
            row[visible.end..].fill(0);
            let row = &mut row[visible.clone()];
            match line.source {
                LineSource::Blank => row.fill(0),
                LineSource::Vram { x, y } => {
                    // A GPU delivers the line by the next presentation.
                    #[cfg_attr(
                        not(feature = "hardware"),
                        expect(irrefutable_let_patterns, reason = "the only surface")
                    )]
                    let Surface::Software(surface) = &self.surface else {
                        continue;
                    };
                    let source = surface.row((y << shift) + sub);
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

    /// Mirror the columns that the display clears at the top of a field.
    pub fn clear(&mut self, rows: usize, columns: usize) {
        let shift = self.shift();
        let stride = STRIDE << shift;
        for row in self.woven.chunks_exact_mut(stride).take(rows << shift) {
            row[..columns << shift].fill(0);
        }
        #[cfg(feature = "hardware")]
        if let Surface::Hardware(h) = &mut self.surface {
            h.clear(rows, columns);
        }
    }

    pub fn publish(&mut self, x: usize, width: usize, height: usize) {
        let shift = self.shift();
        let stride = STRIDE << shift;
        self.vertices.next_frame();
        #[cfg(feature = "hardware")]
        if let Surface::Hardware(h) = &mut self.surface {
            h.collect(&mut self.woven);
        }
        self.published_width = width << shift;
        self.published.clear();
        for row in self.woven.chunks_exact(stride).take(height << shift) {
            self.published
                .extend_from_slice(&row[x << shift..(x + width) << shift]);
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

    #[cfg(feature = "hardware")]
    pub fn pixels(&mut self) -> Vec<u16> {
        match &mut self.surface {
            Surface::Software(s) => s.pixels.clone(),
            #[cfg(feature = "hardware")]
            Surface::Hardware(h) => h.pixels(),
        }
    }

    pub fn pixel(&self, x: usize, y: usize) -> u16 {
        self.software().row(y)[x]
    }

    fn software(&self) -> &Software {
        match &self.surface {
            Surface::Software(s) => s,
            #[cfg(feature = "hardware")]
            Surface::Hardware(_) => panic!("read all pixels at once"),
        }
    }
}

#[cfg(test)]
impl Clone for Enhanced {
    fn clone(&self) -> Self {
        panic!("a GPU cannot be copied, and only stock tests copy the console's")
    }
}
