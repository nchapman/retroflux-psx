//! GP0 rectangle transfers. Each axis wraps independently at the VRAM boundary.
use super::enhanced::{Copy, Source};
use super::{Gpu, Pending};
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

#[derive(Clone, Copy)]
pub(super) struct Cursor {
    origin: u32,
    width: u32,
    x: u32,
    y: u32,
    rows: u32,
}

impl Cursor {
    /// Where the next pixel goes, which can be past VRAM's edges.
    fn position(&self) -> [i32; 2] {
        let [x, y] = position(self.origin);
        [x + self.x as i32, y + self.y as i32]
    }

    fn next(&mut self) -> usize {
        let index = address(self.origin, self.x, self.y);
        self.x += 1;
        // Odd GPUREADs fetch one more halfword to the right on the final row.
        if self.x == self.width {
            self.rows -= 1;
            if self.rows != 0 {
                self.y += 1;
                self.x = 0;
            }
        }
        index
    }
}

fn position(word: u32) -> [i32; 2] {
    [(word & 1023) as i32, (word >> 16 & 511) as i32]
}

fn address(origin: u32, x: u32, y: u32) -> usize {
    ((((origin >> 16) + y) & 511) * 1024 + (((origin & 1023) + x) & 1023)) as usize
}

fn dimensions(size: u32) -> (u32, u32) {
    (
        (size.wrapping_sub(1) & 1023) + 1,
        ((size >> 16).wrapping_sub(1) & 511) + 1,
    )
}

impl Gpu {
    pub(super) fn transfer(&mut self, op: u8, origin: u32, size: u32) {
        self.drawing.invalidate_texture();
        let (width, rows) = dimensions(size);
        let cursor = Cursor {
            origin,
            width,
            x: 0,
            y: 0,
            rows,
        };
        self.pending = if op < 0xc0 {
            Pending::Upload(cursor)
        } else if size & 0x03ff_0000 == 0 {
            // Unlike uploads, a read height of zero is not a full-height read.
            Pending::Command
        } else {
            Pending::Download(cursor)
        };
    }

    // The enhanced picture adopts what an upload wrote once it completes, is
    // aborted or is about to be displayed.
    pub(super) fn enhance_upload(&mut self) {
        if let Some(e) = &mut self.enhanced {
            e.adopt(&self.vram);
        }
    }

    /// Whether the mask lets the pixel change.
    pub(super) fn store(&mut self, index: usize, value: u16) -> bool {
        let open = self.drawing.mask & 2 == 0 || self.vram[index] & 0x8000 == 0;
        if open {
            self.vram[index] = value | ((self.drawing.mask as u16 & 1) << 15);
        }
        open
    }

    pub(super) fn upload(&mut self, mut cursor: Cursor, word: u32) {
        for pixel in [word as u16, (word >> 16) as u16] {
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::GpuUploadPixels, 1);
            let position = cursor.position();
            if self.store(cursor.next(), pixel)
                && let Some(e) = &mut self.enhanced
            {
                e.wrote(position);
            }
            if cursor.rows == 0 {
                self.enhance_upload();
                self.pending = Pending::Command;
                return;
            }
        }
        self.pending = Pending::Upload(cursor);
    }

    pub(super) fn read_data(&mut self) -> u32 {
        let Pending::Download(mut cursor) = self.pending else {
            return self.data;
        };
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::GpuDownloadPixels, 2);
        let lo = self.vram[cursor.next()];
        let hi = self.vram[cursor.next()];
        self.latch = u32::from(lo) | (u32::from(hi) << 16);
        self.pending = if cursor.rows == 0 {
            Pending::Command
        } else {
            Pending::Download(cursor)
        };
        self.latch
    }

    pub(super) fn copy(&mut self, src: u32, dst: u32, size: u32) {
        self.drawing.invalidate_texture();
        let (width, height) = dimensions(size);
        #[cfg(feature = "profile")]
        crate::profile::add(
            crate::profile::Counter::GpuCopyPixels,
            u64::from(width * height),
        );
        self.credit -= (2 * width * height) as i32;
        // Overlap sees writes from previous bursts, but not within a burst.
        let mut burst = [0; 128];
        for y in 0..height {
            for x in (0..width).step_by(128) {
                let pixels = &mut burst[..(width - x).min(128) as usize];
                for (i, pixel) in pixels.iter_mut().enumerate() {
                    *pixel = self.vram[address(src, x + i as u32, y)];
                }
                for (i, &pixel) in pixels.iter().enumerate() {
                    self.store(address(dst, x + i as u32, y), pixel);
                }
            }
        }
        if let Some(e) = &mut self.enhanced {
            let mask = self.drawing.mask as u16;
            let copy = Copy {
                from: position(src),
                to: position(dst),
                size: [width as i32, height as i32],
                force: (mask & 1) << 15,
                check: (mask & 2) << 14,
            };
            e.copy(copy, &self.vram);
        }
    }

    pub(super) fn fill(&mut self, rgb: u32, origin: u32, size: u32) {
        let value = ((rgb >> 3) & 31) | ((rgb >> 6) & 0x3e0) | ((rgb >> 9) & 0x7c00);
        let width = (size & 1023).next_multiple_of(16);
        let skip = self.skipped_rows();
        if let Some(e) = &mut self.enhanced {
            let [x, y] = position(origin & !15);
            let rect = [x, y, width as i32, (size >> 16 & 511) as i32];
            let source = Source {
                vram: &self.vram,
                palette: &self.drawing.palette,
            };
            let skip = skip.filter(|_| !e.settings.deinterlace);
            e.fill(rgb, rect, skip, source);
        }
        self.credit -= 46;
        for y in 0..((size >> 16) & 511) {
            if self.skip_row((origin >> 16) + y) {
                continue;
            }
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::GpuFillPixels, u64::from(width));
            self.credit -= 9 + (width >> 3) as i32;
            // Fill bypasses both mask bits, draw offset and clipping.
            let (left, width) = ((origin & 1008) as usize, width as usize);
            let row = &mut self.vram[address(0, 0, (origin >> 16) + y)..][..1024];
            let right = (left + width).min(1024);
            row[left..right].fill(value as u16);
            row[..left + width - right].fill(value as u16);
        }
    }
}

impl State for Cursor {
    const SIZE: usize = 5 * u32::SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&[self.origin, self.width, self.x, self.y, self.rows])
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let offset = r.position();
        let [origin, width, x, y, rows] = r.read::<[u32; 5]>()?;
        // The origin is a raw GP0 word. A checkpoint is always between
        // complete words, even if the previous word straddled two rows.
        if !(1..=1024).contains(&width)
            || x >= width
            || y >= 512
            || !(1..=512 - y).contains(&rows)
            || (y * width + x) & 1 != 0
        {
            return Err(Error::new(
                offset,
                Kind::Invariant("invalid GPU transfer cursor"),
            ));
        }
        Ok(Self {
            origin,
            width,
            x,
            y,
            rows,
        })
    }
}
