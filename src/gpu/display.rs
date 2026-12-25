//! Scanout on an NTSC console, with Beetle's smart overscan crop and weave.
use super::Gpu;
#[cfg(feature = "hardware")]
use super::enhanced::vulkan::Vulkan;
use super::enhanced::{Enhanced, Line, LineSource, Picture, Settings, Vertices};
#[cfg(feature = "hardware")]
use retroflux_graphics::vulkan::VkContext;
#[cfg(feature = "hardware")]
use retroflux_sdk::{Generation, GraphicsError};
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

const CLOCK_RATIO: u32 = 103_896;

const fn dot_ratio(divisor: u32) -> (u32, u32) {
    (divisor, (1_u32 << 16).div_ceil(divisor))
}

const DOT_RATIOS: [(u32, u32); 4] = [dot_ratio(10), dot_ratio(8), dot_ratio(5), dot_ratio(4)];

#[derive(Clone)]
pub(super) struct Display {
    pub mode: u32,
    pub off: bool,
    pub x: u32,
    pub y: u32,
    pub horizontal: [u32; 2],
    pub vertical: [u32; 2],
}

impl Default for Display {
    fn default() -> Self {
        Self {
            mode: 0,
            off: true,
            x: 0,
            y: 0,
            horizontal: [0x200, 0xc00],
            vertical: [16, 256],
        }
    }
}

impl Display {
    fn divisor(&self) -> u32 {
        if self.mode & 64 != 0 {
            7
        } else {
            DOT_RATIOS[(self.mode & 3) as usize].0
        }
    }

    fn vertical_window(&self) -> (u32, u32) {
        let [start, end] = self.vertical;
        match end.checked_sub(start) {
            Some(height @ 1..=240) => (start, height),
            _ => (16, 240),
        }
    }

    fn crop_window(&self) -> (u32, u32) {
        let [left, right] = self.horizontal;
        let width = right.saturating_sub(left).clamp(2560, 2800);
        let start = if width == 2560 {
            608
        } else if left < 938 {
            608.min(3288 - width)
        } else {
            left.min(728)
        };
        (start, width.min(3288 - start))
    }

    fn crop(&self) -> (u32, usize) {
        let (start, width) = self.crop_window();
        let div = self.divisor();
        let remaining = 2800 / div - (start / div - 488 / div);
        (start, ((width + div / 2) / div).min(remaining) as usize)
    }
}

#[derive(Clone)]
pub(super) struct Scan {
    remaining: u32,
    fraction: u32,
    grid: u32,
    draw_elapsed: u32,
    dots: u64,
    dot_phase: u32,
    hblank: bool,
    vblank: bool,
    phase: bool,
    pub field: bool,
    read_field: bool,
    lines: u32,
    line: u32,
    offset: u32,
    pub read_y: u32,
    started: bool,
    count: u64,
    interlace: bool,
    startup_updates: u8,
    timing_interlaced: bool,
    crop_start: u32,
    width: usize,
    height: usize,
    pixels: Vec<u32>,
    published: Vec<u32>,
    published_width: usize,
}

impl Default for Scan {
    fn default() -> Self {
        Self {
            remaining: 3212,
            fraction: 0,
            grid: 128,
            draw_elapsed: 0,
            dots: 0,
            dot_phase: 0,
            hblank: false,
            vblank: true,
            phase: false,
            field: false,
            read_field: false,
            lines: 263,
            line: 0,
            offset: 0,
            read_y: 0,
            started: false,
            count: 0,
            interlace: false,
            startup_updates: 0,
            timing_interlaced: true,
            crop_start: 608,
            width: 0,
            height: 0,
            pixels: vec![0; MAX_PIXELS],
            published: Vec::new(),
            published_width: 0,
        }
    }
}

impl Scan {
    #[inline]
    fn tick(&mut self, mode: u32, step: u32, ticks: u32) {
        self.draw_elapsed += step;
        self.grid -= step;
        self.fraction = ticks & 0xffff;
        // Timer 0 uses the two low mode bits even in 368-dot mode. At most
        // one scan interval gives 3213 clocks plus one overshoot and 9
        // carried. Q16 rounding adds < 3224/65536, less than the gap (1/10)
        // to the next integer, so the whole-dot count is exact.
        let (divisor, reciprocal) = DOT_RATIOS[(mode & 3) as usize];
        let total = self.dot_phase + (ticks >> 16);
        debug_assert!(total <= 3223);
        let dots = (total * reciprocal) >> 16;
        self.dot_phase = total - dots * divisor;
        self.dots = self.dots.wrapping_add(u64::from(dots));
    }

    fn crop_origin(&self) -> usize {
        // Supported dot divisors have disjoint cropped width ranges.
        if self.width == 0 || self.width == 384 && self.lines > 263 {
            return 0;
        }
        let div = 2800 / self.width as u32;
        (self.crop_start / div - 488 / div) as usize
    }
}

impl Gpu {
    pub(crate) fn reset(&mut self) {
        // PSX_Power clears GPU memory, not the frontend's software surface.
        let mut fresh = Self::default();
        std::mem::swap(&mut fresh.scan.pixels, &mut self.scan.pixels);
        self.adopt(fresh);
    }

    /// Draw an additional picture beside the console's.
    pub(crate) fn enhance_picture(&mut self, settings: Settings) {
        self.enhanced = settings
            .enhances()
            .then(|| Box::new(Enhanced::new(settings)));
        self.rebuild_enhanced();
    }

    /// Replace the console's state and rebuild the enhanced picture from it.
    pub(crate) fn adopt(&mut self, mut gpu: Self) {
        gpu.enhanced = self.enhanced.take();
        *self = gpu;
        self.rebuild_enhanced();
    }

    /// Whether the settings ask for a GPU, even if there is none so far.
    pub(crate) fn wants_hardware(&self) -> bool {
        self.enhanced.as_ref().is_some_and(|e| e.settings.hardware)
    }

    /// Whether a GPU draws the enhanced picture.
    pub(crate) fn has_hardware(&self) -> bool {
        self.enhanced.as_ref().is_some_and(|e| e.hardware())
    }

    /// Whether the picture is smaller than the player chose.
    pub(crate) fn reduced(&self) -> bool {
        let enhanced = self.enhanced.as_ref();
        enhanced.is_some_and(|e| e.settings.limited || e.shift() < e.settings.shift)
    }

    #[cfg(feature = "hardware")]
    pub(crate) fn renderer(&self) -> Option<Generation> {
        self.enhanced.as_ref()?.renderer()
    }

    /// Have this renderer draw what the enhanced picture needs. If it is new,
    /// it starts over from the console's state, or leaves drawing to software
    /// if the GPU cannot do it.
    #[cfg(feature = "hardware")]
    pub(crate) fn draw_on(
        &mut self,
        renderer: &mut Vulkan,
        context: &VkContext,
    ) -> std::result::Result<(), GraphicsError> {
        while let Some(e) = &mut self.enhanced {
            if e.renderer() != Some(renderer.id()) {
                let shift = renderer.open(context, e.settings.shift)?;
                if e.attach(renderer.id(), shift) {
                    self.rebuild_enhanced();
                }
            } else if e.submit(renderer, context)? {
                break;
            }
        }
        Ok(())
    }

    pub(super) fn rebuild_enhanced(&mut self) {
        if let Some(e) = &mut self.enhanced {
            let s = &self.scan;
            let published = (&s.published[..], s.crop_origin(), s.published_width);
            e.restore(&self.vram, &s.pixels, published);
            e.vertices = Vertices::new(self.fifo.len());
        }
    }

    /// Last complete enhanced picture, or [`Self::frame`] without one.
    pub(crate) fn picture(&self) -> Picture<'_> {
        let enhanced = self.enhanced.as_ref().and_then(|e| e.picture());
        enhanced.unwrap_or_else(|| {
            let (pixels, width, height) = self.frame();
            Picture::Pixels(pixels, width, height)
        })
    }

    // rhi_intf_set_display_mode suppresses timing changes for the first
    // twenty mode notifications (including GP1 reset and repeated writes).
    pub(super) fn update_display_timing(&mut self) {
        let height = self.frame().2;
        let s = &mut self.scan;
        if s.startup_updates < 20 {
            s.startup_updates += 1;
        } else {
            s.timing_interlaced = self.display.mode & 0x24 == 0x24 || height > 240;
        }
    }

    /// The rate for the next frontend call follows the last display notification.
    pub fn timing_interlaced(&self) -> bool {
        self.scan.timing_interlaced
    }

    /// Smart horizontal window in GPU clocks, before rounding to whole pixels.
    pub fn crop_clocks(&self) -> u32 {
        self.display.crop_window().1
    }

    /// Completed presentations, not VBlank IRQs. Beetle waits for line zero
    /// before presenting even on the first step after power-on.
    pub fn frame_count(&self) -> u64 {
        self.scan.count
    }

    /// Last complete picture as tightly packed XRGB8888, width, height.
    pub fn frame(&self) -> (&[u32], usize, usize) {
        let s = &self.scan;
        (
            &s.published,
            s.published_width,
            s.published.len() / s.published_width.max(1),
        )
    }

    /// IRQ0 level, initially asserted. Independent of the display enable bit.
    pub fn vblank(&self) -> bool {
        self.scan.vblank
    }
    /// Horizontal retrace level; clock timer 1 on rising edges.
    pub fn hblank(&self) -> bool {
        self.scan.hblank
    }
    /// Current scanline in the field, including blanking.
    pub fn scanline(&self) -> u32 {
        self.scan.line
    }
    /// Deliver differences to timer 0 before applying blanking edges.
    pub fn dot_clocks(&self) -> u64 {
        self.scan.dots
    }

    /// CPU cycles to next FIFO service or scan phase boundary. Advance no
    /// further than this when the machine needs every timer or IRQ edge.
    pub fn cycles_until_event(&self) -> u64 {
        u64::from(self.scan_deadline().min(self.scan.grid))
    }

    pub(crate) fn scan_deadline(&self) -> u32 {
        let s = &self.scan;
        ((s.remaining << 16) - s.fraction).div_ceil(CLOCK_RATIO)
    }

    pub(crate) fn elapsed_draw(&self) -> u32 {
        self.scan.draw_elapsed
    }

    // ForceEventUpdates schedules the next GPU event from the retired CPU
    // timestamp, which can be later than the scan edge that ended the frame.
    pub(crate) fn rephase_draw(&mut self) {
        self.scan.grid = 128;
    }

    // GPU_UpdatePassive pays drawing time without rephasing the scan event.
    pub(crate) fn service_draw(&mut self) {
        let elapsed = std::mem::take(&mut self.scan.draw_elapsed);
        if elapsed != 0 {
            self.credit = (self.credit + 2 * elapsed as i32).min(256);
            if !self.fifo.is_empty() {
                self.issue();
            }
        }
    }

    /// Run drawing and scanout for `cycles` elapsed CPU clocks.
    #[inline]
    pub fn advance(&mut self, cycles: u64) {
        if cycles == 0 {
            return;
        }
        // Up to the first draw service, compare scan phase in GPU clocks.
        // A coincident scan edge still goes through the event loop.
        let s = &mut self.scan;
        if cycles <= u64::from(s.grid) {
            let step = cycles as u32;
            let ticks = s.fraction + step * CLOCK_RATIO;
            if ticks >> 16 < s.remaining {
                s.tick(self.display.mode, step, ticks);
                s.remaining -= ticks >> 16;
                if s.grid == 0 {
                    s.grid = 128;
                    self.service_draw();
                }
                return;
            }
        }
        self.advance_events(cycles);
    }

    fn advance_events(&mut self, mut cycles: u64) {
        while cycles != 0 {
            // Skip only service points that cannot issue a command. Keep
            // the last one on the original grid, even for a partial scan.
            if cycles >= u64::from(self.scan.grid + 128) {
                let end =
                    cycles.min(u64::from(self.scan_deadline().min(self.quiet_clocks()))) as u32;
                self.scan.grid += end.saturating_sub(self.scan.grid) & !127;
            }
            let step = cycles.min(self.cycles_until_event()) as u32;
            cycles -= u64::from(step);
            let s = &mut self.scan;
            let ticks = s.fraction + step * CLOCK_RATIO;
            s.tick(self.display.mode, step, ticks);
            let clocks = ticks >> 16;
            if s.grid == 0 || clocks >= s.remaining {
                s.grid = 128;
                self.service_draw();
            }
            if clocks >= self.scan.remaining {
                let carry = clocks - self.scan.remaining;
                self.scan.hblank = !self.scan.hblank;
                if self.scan.hblank {
                    self.scan.remaining = 200;
                } else {
                    self.next_line();
                }
                self.scan.remaining -= carry;
            } else {
                self.scan.remaining -= clocks;
            }
        }
    }

    fn next_line(&mut self) {
        let d = &self.display;
        let s = &mut self.scan;
        let pal = d.mode & 8 != 0;
        let interlace = d.mode & 32 != 0;
        s.remaining = if pal { 3205 } else { 3212 + u32::from(s.phase) };
        s.phase = !s.phase;
        s.line = (s.line + 1) % s.lines;
        if s.line == s.lines - 1 {
            s.field = interlace && !s.field;
        }
        if s.line == 0 {
            s.started = true;
            s.interlace = interlace;
            s.field &= interlace;
            s.lines = match (pal, interlace) {
                (true, true) => 313 - u32::from(s.field),
                (true, false) => 314,
                _ => 263 - u32::from(s.field),
            };
            let (_, lines) = d.vertical_window();
            s.height = (lines as usize) << interlace as usize;
            (s.crop_start, s.width) = d.crop();
            if pal {
                s.width = 384;
            }
            // GPU_Update clears only the line-width sentinel columns. The
            // remainder, including rows outside the current mode, can reappear.
            for row in s
                .pixels
                .as_chunks_mut::<STRIDE>()
                .0
                .iter_mut()
                .take(s.height)
            {
                row[..if pal { 384 } else { 2 }].fill(0);
            }
            if let Some(e) = &mut self.enhanced {
                e.clear(s.height, if pal { 384 } else { 2 });
            }
        }
        let entering = s.line == d.vertical[1] && !s.vblank;
        let high = d.mode & 0x24 == 0x24;
        if entering {
            s.vblank = true;
            s.offset = 0;
            s.read_field = high && !s.field;
        }
        if s.line == d.vertical[0] {
            s.vblank = false;
        }
        let y = if high {
            2 * s.offset + u32::from(!s.vblank && s.read_field)
        } else {
            s.offset
        };
        s.read_y = (d.y + y) & 511;
        if !s.vblank {
            s.offset = (s.offset + 1) & 511;
        }
        // Beetle requests presentation at line 256 but still scans that line.
        // Later visible lines update the surface for the next presentation.
        if !pal
            && let Some(line) = Self::scan_row(s, d, &self.vram)
            && let Some(e) = &mut self.enhanced
        {
            let native = &s.pixels[line.y * STRIDE..][..line.width];
            if let LineSource::Vram { y, .. } = line.source {
                e.adopt_row(&self.vram, y);
            }
            if e.settings.deinterlace && s.interlace {
                let other_row = high.then_some(((d.y + (y ^ 1)) & 511) as usize);
                e.scan_pair(line, other_row, native);
            } else {
                e.scan(&line, native);
            }
        }
        let presents = s.started && (s.line == 256 || (entering && s.line >= 232));
        // Games start on the next frame at vertical blank.
        if (entering || presents)
            && let Some(e) = &mut self.enhanced
        {
            e.show_deferred(&self.vram);
        }
        if presents {
            // The software frontend trims the startup window at presentation,
            // testing the live range against the height latched at line zero.
            let height =
                if (s.timing_interlaced || s.interlace) && d.vertical[1] == d.vertical[0] + 239 {
                    match s.height {
                        239 => 236,
                        478 => 472,
                        h => h,
                    }
                } else {
                    s.height
                };
            // Hidden rows still belong to the weave buffer for the next field.
            s.published.clear();
            let x = s.crop_origin();
            for row in s.pixels.as_chunks::<STRIDE>().0.iter().take(height) {
                s.published.extend_from_slice(&row[x..x + s.width]);
            }
            #[cfg(feature = "profile")]
            crate::profile::add(
                crate::profile::Counter::GpuPublishedPixels,
                s.published.len() as u64,
            );
            s.published_width = s.width;
            if let Some(e) = &mut self.enhanced {
                e.publish(x, s.width, height);
            }
            s.count = s.count.wrapping_add(1);
            s.started = false;
        }
    }

    /// Scan a line into the woven surface and describe what it showed.
    fn scan_row(s: &mut Scan, d: &Display, vram: &[u16]) -> Option<Line> {
        let (start, lines) = d.vertical_window();
        if !(start..start + lines).contains(&s.line) {
            return None;
        }
        if s.started && s.line == start {
            (s.crop_start, s.width) = d.crop();
        }
        let y = (((s.line - start) as usize) << s.interlace as usize) + usize::from(s.field);
        if y >= s.height {
            return None;
        }
        // ScanoutRow writes the live mode's width, even when blanked.
        let div = d.divisor();
        let dest = &mut s.pixels[y * STRIDE..][..(2800 / div) as usize];
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::GpuScanoutPixels, dest.len() as u64);
        let mut line = Line {
            y,
            width: dest.len(),
            visible: 0..0,
            source: LineSource::Blank,
        };
        if d.off || s.vblank {
            dest.fill(0);
            return Some(line);
        }
        let [left, right] = d.horizontal;
        let (from, to) = if left < 938 {
            (s.crop_start, s.crop_start + right.saturating_sub(left))
        } else {
            (left, right.saturating_sub(1))
        };
        let first = from / div - 488 / div;
        let end = to.max(from) / div - 488 / div;
        let skip = (first as usize).min(dest.len());
        let count = (end as usize).min(dest.len());
        dest[..skip].fill(0);
        dest[count..].fill(0);
        line.visible = skip..count;
        let dest = &mut dest[skip..count];
        let row = &vram[s.read_y as usize * 1024..][..1024];
        if d.mode & 16 != 0 {
            line.source = LineSource::Video;
            #[cfg(feature = "profile")]
            crate::profile::add(
                crate::profile::Counter::GpuScanout24Pixels,
                dest.len() as u64,
            );
            let byte = |i: usize| u32::from((row[(i / 2) & 1023] >> (8 * (i & 1))) & 255);
            for (x, pixel) in dest.iter_mut().enumerate() {
                let i = 2 * d.x as usize + 3 * x;
                *pixel = (byte(i) << 16) | (byte(i + 1) << 8) | byte(i + 2);
            }
        } else {
            #[cfg(feature = "profile")]
            crate::profile::add(
                crate::profile::Counter::GpuScanout15Pixels,
                dest.len() as u64,
            );
            // A visible row is shorter than VRAM's stride. Split at its
            // only possible wrap so both RGB555 spans can vectorize.
            let x = d.x as usize & 1023;
            line.source = LineSource::Vram {
                x,
                y: s.read_y as usize,
            };
            let tail = &row[x..];
            let (first, wrapped) = dest.split_at_mut(tail.len().min(dest.len()));
            for (out, input) in [(first, tail), (wrapped, row)] {
                for (pixel, &word) in out.iter_mut().zip(input) {
                    let p = u32::from(word);
                    *pixel = ((p & 31) << 19) | ((p & 0x3e0) << 6) | ((p & 0x7c00) >> 7);
                }
            }
        }
        Some(line)
    }

    pub(super) fn skip_row(&self, y: u32) -> bool {
        self.display.mode & 0x24 == 0x24
            && self.drawing.mode & 0x400 == 0
            && (y & 1) == self.displayed_parity()
    }

    fn displayed_parity(&self) -> u32 {
        (self.display.y + u32::from(self.scan.read_field)) & 1
    }

    /// Row parity for which [`Self::skip_row`] holds, if any.
    pub(super) fn skipped_rows(&self) -> Option<u32> {
        let parity = self.displayed_parity();
        self.skip_row(parity).then_some(parity)
    }
}

impl State for Display {
    const SIZE: usize = 7 * u32::SIZE + bool::SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.mode)?;
        w.write(&self.off)?;
        w.write(&self.x)?;
        w.write(&self.y)?;
        w.write(&self.horizontal)?;
        w.write(&self.vertical)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let offset = r.position();
        let d = Self {
            mode: r.read()?,
            off: r.read()?,
            x: r.read()?,
            y: r.read()?,
            horizontal: r.read()?,
            vertical: r.read()?,
        };
        if d.mode > 255
            || d.x & !0x3fe != 0
            || d.y > 511
            || d.horizontal.iter().any(|&v| v > 4095)
            || d.vertical.iter().any(|&v| v > 1023)
        {
            return Err(Error::new(
                offset,
                Kind::Invariant("invalid GPU display registers"),
            ));
        }
        Ok(d)
    }
}

// 2800 clocks at the fastest pixel rate, two fields of 240 lines.
pub(super) const STRIDE: usize = 700;
pub(super) const MAX_ROWS: usize = 480;
const MAX_PIXELS: usize = STRIDE * MAX_ROWS;
const FRAME_SIZE: usize = 2 * u16::SIZE + MAX_PIXELS * 3;

fn write_frame(w: &mut Writer<'_>, width: usize, height: usize, pixels: &[u32]) -> Result<()> {
    w.write(&(width as u16))?;
    w.write(&(height as u16))?;
    for row in pixels.chunks(STRIDE) {
        let mut bytes = [0; 700 * 3];
        for (dst, pixel) in bytes.as_chunks_mut::<3>().0.iter_mut().zip(row) {
            dst.copy_from_slice(&pixel.to_le_bytes()[..3]);
        }
        w.bytes(&bytes[..row.len() * 3])?;
    }
    super::state::pad(w, (MAX_PIXELS - pixels.len()) * 3)
}

fn read_frame(r: &mut Reader<'_>, surface: bool) -> Result<(usize, usize, Vec<u32>)> {
    let offset = r.position();
    let width = usize::from(r.read::<u16>()?);
    let height = usize::from(r.read::<u16>()?);
    if (width, height) != (0, 0)
        && (!matches!(width, 256..=280 | 320..=350 | 365..=400 | 512..=560 | 640..=700)
            || !(1..=480).contains(&height)
            || (height > 240 && !height.is_multiple_of(2)))
    {
        return Err(Error::new(
            offset,
            Kind::Invariant("invalid GPU frame geometry"),
        ));
    }
    let len = if surface { MAX_PIXELS } else { width * height };
    let pixels = r
        .bytes(3 * len)?
        .as_chunks::<3>()
        .0
        .iter()
        .map(|p| u32::from_le_bytes([p[0], p[1], p[2], 0]))
        .collect();
    super::state::padding(r, (MAX_PIXELS - len) * 3)?;
    Ok((width, height, pixels))
}

impl State for Scan {
    const SIZE: usize = 10 * u32::SIZE + 2 * u64::SIZE + 8 * bool::SIZE + u8::SIZE + 2 * FRAME_SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.remaining)?;
        w.write(&self.fraction)?;
        w.write(&self.grid)?;
        w.write(&self.draw_elapsed)?;
        w.write(&self.dots)?;
        w.write(&self.dot_phase)?;
        w.write(&self.hblank)?;
        w.write(&self.vblank)?;
        w.write(&self.phase)?;
        w.write(&self.field)?;
        w.write(&self.read_field)?;
        w.write(&self.lines)?;
        w.write(&self.line)?;
        w.write(&self.offset)?;
        w.write(&self.read_y)?;
        w.write(&self.started)?;
        w.write(&self.count)?;
        w.write(&self.interlace)?;
        w.write(&self.crop_start)?;
        write_frame(w, self.width, self.height, &self.pixels)?;
        w.write(&self.startup_updates)?;
        w.write(&self.timing_interlaced)?;
        write_frame(
            w,
            self.published_width,
            self.published.len() / self.published_width.max(1),
            &self.published,
        )
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let offset = r.position();
        let mut s = Self {
            remaining: r.read()?,
            fraction: r.read()?,
            grid: r.read()?,
            draw_elapsed: r.read()?,
            dots: r.read()?,
            dot_phase: r.read()?,
            hblank: r.read()?,
            vblank: r.read()?,
            phase: r.read()?,
            field: r.read()?,
            read_field: r.read()?,
            lines: r.read()?,
            line: r.read()?,
            offset: r.read()?,
            read_y: r.read()?,
            started: r.read()?,
            count: r.read()?,
            interlace: r.read()?,
            crop_start: r.read()?,
            ..Self::default()
        };
        // GP1 mode may already describe a different field. Validate latched
        // timing and geometry independently of the current registers.
        if !(1..=if s.hblank { 200 } else { 3213 }).contains(&s.remaining)
            || s.fraction > 0xffff
            || !(1..=128).contains(&s.grid)
            || s.draw_elapsed > 128 - s.grid
            || s.dot_phase >= 10
            || !matches!(
                (s.lines, s.interlace),
                (263 | 314, false) | (262 | 263 | 312 | 313, true)
            )
            || s.line >= s.lines
            || s.offset > 511
            || s.read_y > 511
            || !(488..=728).contains(&s.crop_start)
        {
            return Err(Error::new(
                offset,
                Kind::Invariant("invalid GPU scan timing"),
            ));
        }
        (s.width, s.height, s.pixels) = read_frame(r, true)?;
        s.startup_updates = r.read()?;
        s.timing_interlaced = r.read()?;
        let published_height;
        (s.published_width, published_height, s.published) = read_frame(r, false)?;
        // Even between presentations and line zero, later scanlines can
        // change the working pixels independently of the published image.
        let x = s.crop_origin();
        if x + s.width > STRIDE
            || s.startup_updates > 20
            || (s.startup_updates < 20 && !s.timing_interlaced)
            || (s.started && (s.width == 0 || s.line >= 256))
            || (!s.started
                && (s.width != s.published_width
                    || (s.height != published_height
                        && !matches!((s.height, published_height), (239, 236) | (478, 472)))))
            || (s.count != 0 && s.published_width == 0)
            || (s.interlace && !s.height.is_multiple_of(2))
            || (!s.interlace && s.height > 240)
        {
            return Err(Error::new(
                offset,
                Kind::Invariant("inconsistent GPU scanout"),
            ));
        }
        Ok(s)
    }
}

#[cfg(test)]
mod tests {
    use super::Gpu;

    const GP1: u32 = 0x1f80_1814;

    fn present(gpu: &mut Gpu) {
        let previous = gpu.frame_count();
        while gpu.frame_count() == previous {
            gpu.advance(gpu.cycles_until_event());
        }
    }

    #[test]
    fn dot_dividers_preserve_phase_across_mode_changes_and_blank_edges() {
        let mut gpu = Gpu::default();
        let (mut cycles, mut clocks, mut dots, mut phase) = (0_u64, 0, 0, 0);
        for (mode, divisor) in [(0, 10), (3, 4), (0x41, 8), (0x42, 5)] {
            gpu.write(GP1, 0x0800_0000 | mode);
            for step in [0, 1, 127, 128, 129, 2_000, 5] {
                gpu.advance(step);
                cycles += step;
                let next = (cycles * 103_896) >> 16;
                phase += next - clocks;
                clocks = next;
                if step != 0 {
                    dots += phase / divisor;
                    phase %= divisor;
                }
                assert_eq!(gpu.dot_clocks(), dots);
                assert_eq!(u64::from(gpu.scan.dot_phase), phase);
            }
        }
    }

    #[test]
    fn timing_counts_resets_and_repeated_modes_and_survives_restore() {
        use retroflux_state::{State, decode, encode};

        let mut gpu = Gpu::default();
        gpu.write(GP1, 0);
        for _ in 0..19 {
            gpu.write(GP1, 0x0800_0000);
        }
        assert!(gpu.timing_interlaced());
        let mut bytes = vec![0; Gpu::SIZE];
        encode(&gpu, &mut bytes).unwrap();
        let mut restored: Gpu = decode(&bytes).unwrap();
        restored.write(GP1, 0x0800_0000);
        assert!(!restored.timing_interlaced());
        restored.write(GP1, 0x0700_0000 | (255 << 10) | 16);
        present(&mut restored);
        assert_eq!(restored.frame().2, 239);
        restored.write(GP1, 0x0800_0024);
        assert!(restored.timing_interlaced());
        present(&mut restored);
        assert_eq!(restored.frame().2, 472);
        restored.write(GP1, 0x0800_0000);
        // The previous software image is still woven.
        assert!(restored.timing_interlaced());
        present(&mut restored);
        restored.write(GP1, 0x0800_0000);
        assert!(!restored.timing_interlaced());
    }

    fn late_visible_window() -> Gpu {
        let mut gpu = Gpu::default();
        gpu.write(GP1, 0x0700_0000 | (258 << 10) | 24);
        gpu.write(GP1, 0x0300_0000);
        gpu.vram.fill(31);
        present(&mut gpu);
        gpu
    }

    #[test]
    fn presentation_includes_the_scanline_that_requested_it() {
        let gpu = late_visible_window();
        let (pixels, width, height) = gpu.frame();
        assert_eq!(height, 234);
        assert_eq!(pixels[232 * width], 0xf80000);
        assert_eq!(pixels[233 * width], 0);
    }

    #[test]
    fn post_presentation_scanout_survives_restore_for_the_next_picture() {
        use retroflux_state::{State, decode, encode};

        let mut gpu = late_visible_window();
        let width = gpu.frame().1;
        while gpu.scanline() != 257 {
            gpu.advance(gpu.cycles_until_event());
        }
        assert_eq!(gpu.frame().0[233 * width], 0);
        let mut bytes = vec![0; Gpu::SIZE];
        encode(&gpu, &mut bytes).unwrap();
        let mut restored: Gpu = decode(&bytes).unwrap();
        gpu.vram.fill(0x7c00);
        restored.vram.fill(0x7c00);
        present(&mut gpu);
        present(&mut restored);
        assert_eq!(gpu.frame(), restored.frame());
        assert_eq!(gpu.frame().0[233 * width], 0xf80000);
        assert_eq!(gpu.frame().0[232 * width], 0xf8);
    }

    #[test]
    fn reversed_horizontal_range_blanks_the_row() {
        let mut gpu = Gpu::default();
        gpu.write(GP1, 0x0600_0400);
        gpu.write(GP1, 0x0300_0000);
        gpu.vram.fill(31);
        present(&mut gpu);
        assert!(gpu.frame().0.iter().all(|&p| p == 0));
    }

    #[test]
    fn narrower_scanlines_overwrite_only_their_part_of_the_woven_surface() {
        let mut gpu = Gpu::default();
        gpu.write(GP1, 0x0800_0027);
        gpu.write(GP1, 0x0300_0000);
        gpu.vram.fill(31);
        present(&mut gpu);
        present(&mut gpu);
        while gpu.scanline() != 100 {
            gpu.advance(gpu.cycles_until_event());
        }
        let field = usize::from(gpu.scan.field);
        gpu.write(GP1, 0); // Reset disables output and selects 256-dot mode.
        while gpu.scanline() != 101 {
            gpu.advance(gpu.cycles_until_event());
        }
        gpu.vram.fill(0x7c00);
        gpu.write(GP1, 0x0300_0000);
        present(&mut gpu);
        let (pixels, w, h) = gpu.frame();
        assert_eq!((w, h), (640, 480));
        let rows = |line: usize| {
            let start = (2 * (line - 16) + field) * w;
            &pixels[start..start + w]
        };
        // The 640-dot crop starts at surface column 30. A narrow row
        // ends at column 280, with active pixels ending at column 268.
        assert!(rows(101)[..250].iter().all(|&p| p == 0));
        assert!(rows(101)[250..].iter().all(|&p| p == 0xf80000));
        assert!(rows(102)[..238].iter().all(|&p| p == 0xf8));
        assert!(rows(102)[238..250].iter().all(|&p| p == 0));
        assert!(rows(102)[250..].iter().all(|&p| p == 0xf80000));
    }

    #[test]
    fn cropping_does_not_discard_hidden_weave_rows() {
        let mut gpu = Gpu::default();
        gpu.write(GP1, 0x0700_0000 | (255 << 10) | 16);
        gpu.write(GP1, 0x0800_0024);
        gpu.write(GP1, 0x0300_0000);
        gpu.vram.fill(31);
        present(&mut gpu);
        present(&mut gpu);
        assert_eq!(gpu.frame().2, 472);
        while gpu.scanline() != 100 {
            gpu.advance(gpu.cycles_until_event());
        }
        gpu.write(GP1, 0x0700_0000 | (252 << 10) | 16);
        present(&mut gpu);
        let (pixels, w, h) = gpu.frame();
        assert_eq!(h, 478);
        assert!(pixels[w * 472..].iter().all(|&p| p == 0xf80000));
    }

    #[test]
    fn smart_crop_checks_the_programmed_range_at_presentation() {
        let mut gpu = Gpu::default();
        gpu.write(GP1, 0x0700_0000 | (255 << 10) | 16);
        present(&mut gpu);
        assert_eq!(gpu.frame().2, 236);
        while gpu.scanline() != 100 {
            gpu.advance(gpu.cycles_until_event());
        }
        gpu.write(GP1, 0x0700_0000 | (256 << 10) | 16);
        present(&mut gpu);
        assert_eq!(gpu.frame().2, 239);
    }
}
