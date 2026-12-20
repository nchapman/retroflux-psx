//! Scanout on an NTSC console, with Beetle's smart overscan crop and weave.
use super::Gpu;

const CLOCK_RATIO: u32 = 103_896;
const DIVISORS: [u32; 4] = [10, 8, 5, 4];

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
            DIVISORS[(self.mode & 3) as usize]
        }
    }

    fn vertical_window(&self) -> (u32, u32) {
        let [start, end] = self.vertical;
        match end.checked_sub(start) {
            Some(height @ 1..=240) => (start, height),
            _ => (16, 240),
        }
    }

    fn crop(&self) -> (u32, usize) {
        let [left, right] = self.horizontal;
        let width = right.saturating_sub(left).clamp(2560, 2800);
        let start = if width == 2560 {
            608
        } else if left < 938 {
            608.min(3288 - width)
        } else {
            left.min(728)
        };
        let div = self.divisor();
        let remaining = 2800 / div - (start / div - 488 / div);
        (
            start,
            ((width.min(3288 - start) + div / 2) / div).min(remaining) as usize,
        )
    }
}

#[derive(Clone)]
pub(super) struct Scan {
    remaining: u32,
    fraction: u32,
    grid: u32,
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
            crop_start: 608,
            width: 0,
            height: 0,
            pixels: Vec::new(),
            published: Vec::new(),
            published_width: 0,
        }
    }
}

impl Gpu {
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
        let s = &self.scan;
        let boundary = ((s.remaining << 16) - s.fraction).div_ceil(CLOCK_RATIO);
        u64::from(boundary.min(s.grid))
    }

    /// Run drawing and scanout for `cycles` elapsed CPU clocks.
    pub fn advance(&mut self, mut cycles: u64) {
        while cycles != 0 {
            let step = cycles.min(self.cycles_until_event()) as u32;
            cycles -= u64::from(step);
            self.credit = (self.credit + 2 * step as i32).min(256);
            let s = &mut self.scan;
            let ticks = s.fraction + step * CLOCK_RATIO;
            s.fraction = ticks & 0xffff;
            s.grid -= step;
            let clocks = ticks >> 16;
            // Timer 0 uses the two low mode bits even in 368-dot mode.
            let divisor = DIVISORS[(self.display.mode & 3) as usize];
            s.dot_phase += clocks;
            s.dots = s.dots.wrapping_add(u64::from(s.dot_phase / divisor));
            s.dot_phase %= divisor;
            if s.grid == 0 || clocks >= s.remaining {
                s.grid = 128;
                self.issue();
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
            if interlace && lines == 239 {
                s.height = 472;
            }
            (s.crop_start, s.width) = d.crop();
            if pal {
                s.width = 384;
            }
            s.pixels.resize(s.width * s.height, 0);
            if !interlace || pal {
                s.pixels.fill(0);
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
        if s.started && (s.line == 256 || (entering && s.line >= 232)) {
            s.published.clone_from(&s.pixels);
            s.published_width = s.width;
            s.count = s.count.wrapping_add(1);
            s.started = false;
        } else if s.started && !pal {
            self.scan_row();
        }
    }

    fn scan_row(&mut self) {
        let d = &self.display;
        let s = &mut self.scan;
        let (start, lines) = d.vertical_window();
        if !(start..start + lines).contains(&s.line) {
            return;
        }
        if s.line == start {
            (s.crop_start, s.width) = d.crop();
            s.pixels.resize(s.width * s.height, 0);
        }
        let y = (((s.line - start) as usize) << s.interlace as usize) + usize::from(s.field);
        if y >= s.height {
            return;
        }
        let dest = &mut s.pixels[y * s.width..(y + 1) * s.width];
        dest.fill(0);
        if d.off || s.vblank {
            return;
        }
        let [left, right] = d.horizontal;
        let div = d.divisor();
        let (from, to) = if left < 938 {
            (s.crop_start, s.crop_start + right.saturating_sub(left))
        } else {
            (left, right.saturating_sub(1))
        };
        let first = (from / div).saturating_sub(s.crop_start / div) as usize;
        let end = (to / div).saturating_sub(s.crop_start / div) as usize;
        let row = &self.vram[s.read_y as usize * 1024..][..1024];
        let byte = |i: usize| u32::from((row[(i / 2) & 1023] >> (8 * (i & 1))) & 255);
        for (x, pixel) in dest.iter_mut().take(end).skip(first).enumerate() {
            *pixel = if d.mode & 16 != 0 {
                let i = 2 * d.x as usize + 3 * x;
                (byte(i) << 16) | (byte(i + 1) << 8) | byte(i + 2)
            } else {
                let p = u32::from(row[(d.x as usize + x) & 1023]);
                ((p & 31) << 19) | ((p & 0x3e0) << 6) | ((p & 0x7c00) >> 7)
            };
        }
    }

    pub(super) fn skip_row(&self, y: u32) -> bool {
        self.display.mode & 0x24 == 0x24
            && self.drawing.mode & 0x400 == 0
            && (y & 1) == ((self.display.y + u32::from(self.scan.read_field)) & 1)
    }
}
