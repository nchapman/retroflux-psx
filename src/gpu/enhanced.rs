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
#[allow(unsafe_code, reason = "calls the OpenGL ES driver")]
pub(crate) mod gles;
#[cfg(feature = "hardware")]
pub(crate) mod hardware;
mod lanes;
#[cfg(feature = "hardware")]
mod pages;
#[cfg(feature = "hardware")]
mod passes;
pub(super) mod prim;
#[cfg(feature = "hardware")]
mod scene;
mod software;
#[cfg(test)]
mod tests;
mod vertices;
#[cfg(feature = "hardware")]
#[allow(unsafe_code, reason = "calls the Vulkan driver")]
pub(crate) mod vulkan;

use super::display::{MAX_ROWS, STRIDE};
use super::draw::Triangle;
use lanes::Lanes;
use prim::Prim;
#[cfg(feature = "hardware")]
use retroflux_sdk::{Generation, GraphicsError};
use std::borrow::Cow;
use std::ops::Range;
use std::sync::{Mutex, MutexGuard};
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
    /// The player chose a larger scale than software may draw at.
    pub limited: bool,
    pub geometry: Geometry,
    /// Draw on the frontend's GPU once it lends one.
    pub hardware: bool,
    /// Show interlaced frames whole, instead of weaving two fields.
    pub deinterlace: bool,
}

impl Settings {
    /// Whether the picture can differ from the console's own.
    pub fn enhances(self) -> bool {
        self.shift != 0 || self.geometry != Geometry::Console
    }

    /// What software draws at. Settings for a GPU can ask for more than it
    /// should try, or than the GPU can show.
    fn software_shift(self, largest: u32) -> u32 {
        if self.hardware {
            self.shift.min(largest)
        } else {
            self.shift
        }
    }
}

/// More would take too much memory and time without a GPU.
pub(crate) const MAX_SOFTWARE_SHIFT: u32 = 2;

/// Scaled VRAM and whoever draws it.
enum Surface {
    Software(Box<Lanes>),
    #[cfg(feature = "hardware")]
    Hardware(Box<scene::Scene>),
}

impl Surface {
    fn software(shift: u32) -> Self {
        Self::Software(Box::new(Lanes::new(shift, lanes::default_threads())))
    }

    fn shift(&self) -> u32 {
        match self {
            Self::Software(s) => s.shift,
            #[cfg(feature = "hardware")]
            Self::Hardware(h) => h.shift,
        }
    }
}

/// A complete picture for the frontend.
#[derive(Clone, Copy)]
pub(crate) enum Picture<'a> {
    /// XRGB8888, width, height, and pixels from one row to the next.
    Pixels(&'a [u32], usize, usize, usize),
    /// On the GPU that draws it.
    #[cfg(feature = "hardware")]
    Hardware(Shot),
}

/// The same rows with nothing between them.
pub(crate) fn pack(pixels: &[u32], [width, height]: [usize; 2], stride: usize) -> Cow<'_, [u32]> {
    if stride == width || pixels.is_empty() {
        return pixels.into();
    }
    let rows = pixels.chunks(stride).take(height);
    rows.flat_map(|row| &row[..width]).copied().collect()
}

/// The part of a GPU's display surface that a picture shows, in its pixels.
#[cfg(feature = "hardware")]
#[derive(Clone, Copy)]
pub(crate) struct Shot {
    pub x: usize,
    pub width: usize,
    pub height: usize,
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
struct Woven {
    shift: u32,
    rows: Vec<Mutex<Vec<u32>>>,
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

    /// Display a line. `vram` has the scaled rows that it shows, if any.
    /// `native` has the line's own pixels.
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

/// What the console's side knows of the enhanced picture.
#[cfg_attr(test, derive(Clone))]
pub(super) struct Enhancement {
    pub settings: Settings,
    pub vertices: Vertices,
}

/// The picture. It stays with the console's canvas, see worker.rs.
pub(super) struct Enhanced {
    pub settings: Settings,
    /// The first half of a quad whose last corner decides how to draw both.
    pub held: Option<Triangle>,
    surface: Surface,
    // Who was last asked to draw the picture, even if it could not.
    #[cfg(feature = "hardware")]
    renderer: Option<Generation>,
    // What an upload has written since the surface last adopted it.
    written: Vec<Rect>,
    // Lines of both fields to read when the frame is complete.
    deferred: Vec<Line>,
    // The last presentation, unless it is on the GPU.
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
        Self {
            settings,
            held: None,
            surface: Surface::software(settings.software_shift(MAX_SOFTWARE_SHIFT)),
            #[cfg(feature = "hardware")]
            renderer: None,
            written: Vec::new(),
            deferred: Vec::new(),
            published: Vec::new(),
            published_width: 0,
        }
    }

    pub fn shift(&self) -> u32 {
        self.surface.shift()
    }

    /// Whether a GPU draws the picture.
    pub fn hardware(&self) -> bool {
        !matches!(self.surface, Surface::Software(_))
    }

    #[cfg(feature = "hardware")]
    pub fn renderer(&self) -> Option<Generation> {
        self.renderer
    }

    /// Draw on this renderer from now on, at the scale it offers. Without one,
    /// draw in software, at no more than `largest`. Returns whether to follow this with [`Self::restore`].
    #[cfg(feature = "hardware")]
    pub fn attach(
        &mut self,
        renderer: &dyn hardware::Drawer,
        shift: Option<u32>,
        largest: u32,
    ) -> bool {
        self.renderer = Some(renderer.id());
        let software = self.settings.software_shift(largest);
        if let Some(shift) = shift {
            self.surface = Surface::Hardware(Box::new(scene::Scene::new(shift)));
            // Free what software has published.
            self.published = Vec::new();
        } else if self.hardware() || self.shift() != software {
            self.surface = Surface::software(software);
        } else {
            // The picture is still here, in full detail.
            return false;
        }
        true
    }

    /// Hand the renderer what the picture needs. Returns whether it had room.
    #[cfg(feature = "hardware")]
    pub fn submit(&mut self, renderer: &mut dyn hardware::Drawer) -> Result<bool, GraphicsError> {
        match &mut self.surface {
            Surface::Software(_) => Ok(true),
            Surface::Hardware(h) => renderer.submit(h),
        }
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

    /// Start over from the native machine, which sharpens as it redraws. The
    /// published picture has a width, and starts at column x of the woven one.
    pub fn restore(
        &mut self,
        vram: &[u16],
        woven: &[u32],
        (published, x, width): (&[u32], usize, usize),
    ) {
        #[cfg(not(feature = "hardware"))]
        let _ = x;
        #[cfg(feature = "hardware")]
        match &mut self.surface {
            Surface::Hardware(h) => h.discard(),
            Surface::Software(_) => (),
        }
        self.held = None;
        self.written.clear();
        self.deferred.clear();
        self.seed(vram, [0, 0, 1024, 512]);
        let rows = woven.as_chunks::<STRIDE>().0.iter().enumerate();
        match &mut self.surface {
            Surface::Software(s) => {
                s.finish();
                for (y, row) in rows {
                    let mut out = s.woven().row(y);
                    out.clear();
                    magnify(row, STRIDE, s.shift, &mut out);
                }
                self.published.clear();
                magnify(published, width, s.shift, &mut self.published);
                self.published_width = width << s.shift;
            }
            #[cfg(feature = "hardware")]
            Surface::Hardware(h) => {
                for (y, row) in rows {
                    let line = Line {
                        y,
                        width: STRIDE,
                        visible: 0..STRIDE,
                        source: LineSource::Video,
                    };
                    h.show(&line, row);
                }
                h.publish(x, width, published.len() / width.max(1));
            }
        }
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
            Surface::Hardware(h) => h.show(line, native),
        }
    }

    /// Mirror the columns that the display clears at the top of a field.
    pub fn clear(&mut self, rows: usize, columns: usize) {
        match &mut self.surface {
            Surface::Software(s) => s.clear(rows, columns),
            #[cfg(feature = "hardware")]
            Surface::Hardware(h) => h.clear(rows, columns),
        }
    }

    pub fn publish(&mut self, x: usize, width: usize, height: usize) {
        match &mut self.surface {
            Surface::Software(s) => {
                s.finish();
                let shift = s.shift;
                self.published_width = width << shift;
                self.published.clear();
                for y in 0..height {
                    for row in s.woven().row(y).chunks_exact(STRIDE << shift) {
                        self.published
                            .extend_from_slice(&row[x << shift..(x + width) << shift]);
                    }
                }
            }
            #[cfg(feature = "hardware")]
            Surface::Hardware(h) => h.publish(x, width, height),
        }
    }

    /// Last presented picture. There is none on a GPU before the first.
    pub fn picture(&self) -> Option<Picture<'_>> {
        match &self.surface {
            Surface::Software(_) => {
                let height = self.published.len() / self.published_width.max(1);
                Some(Picture::Pixels(
                    &self.published,
                    self.published_width,
                    height,
                    self.published_width,
                ))
            }
            #[cfg(feature = "hardware")]
            Surface::Hardware(h) => h.picture().map(Picture::Hardware),
        }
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
    /// Let the renderer have work that no picture needs so far.
    #[cfg(feature = "hardware")]
    pub fn complete(&mut self) {
        match &mut self.surface {
            Surface::Hardware(h) => h.complete(),
            Surface::Software(_) => (),
        }
    }

    /// Everything drawn so far.
    pub fn pixels(&mut self) -> Vec<u16> {
        match &mut self.surface {
            Surface::Software(s) => s.pixels(),
            #[cfg(feature = "hardware")]
            Surface::Hardware(_) => panic!("ask the renderer"),
        }
    }

    pub fn pixel(&mut self, x: usize, y: usize) -> u16 {
        let shift = self.shift();
        let sub = y & ((1 << shift) - 1);
        match &mut self.surface {
            Surface::Software(s) => {
                s.finish();
                s.native_row(y >> shift)[((sub * 1024) << shift) + x]
            }
            #[cfg(feature = "hardware")]
            Surface::Hardware(_) => panic!("ask the renderer"),
        }
    }

    /// Draw on this many threads, or on the caller's.
    pub fn set_threads(&mut self, threads: usize) {
        let shift = self.shift();
        self.surface = Surface::Software(Box::new(Lanes::new(shift, threads)));
    }
}

#[cfg(test)]
impl Clone for Enhanced {
    fn clone(&self) -> Self {
        panic!("a GPU cannot be copied, and only stock tests copy the console's")
    }
}
