//! GP0 rectangle transfers. Each axis wraps independently at the VRAM boundary.
use super::canvas::{self, Mask, Op};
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
    pub fn position(&self) -> [i32; 2] {
        let [x, y] = position(self.origin);
        [x + self.x as i32, y + self.y as i32]
    }

    pub fn finished(&self) -> bool {
        self.rows == 0
    }

    pub fn next(&mut self) -> usize {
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

    /// Go past up to `count` words of an upload, whose last one may hold a pixel
    /// too many. Returns how many there were.
    fn skip_words(&mut self, count: usize) -> usize {
        let left = self.rows * self.width - self.x;
        let words = (left.div_ceil(2) as usize).min(count);
        let done = self.x + left.min(2 * words as u32);
        self.x = done % self.width;
        self.y += done / self.width;
        self.rows -= done / self.width;
        words
    }
}

pub(super) fn position(word: u32) -> [i32; 2] {
    [(word & 1023) as i32, (word >> 16 & 511) as i32]
}

pub(super) fn address(origin: u32, x: u32, y: u32) -> usize {
    ((((origin >> 16) + y) & 511) * 1024 + (((origin & 1023) + x) & 1023)) as usize
}

pub(super) fn dimensions(size: u32) -> (u32, u32) {
    (
        (size.wrapping_sub(1) & 1023) + 1,
        ((size >> 16).wrapping_sub(1) & 511) + 1,
    )
}

impl Gpu {
    pub(super) fn transfer(&mut self, op: u8, origin: u32, size: u32) {
        self.perform(Op::ForgetTexture, 0);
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

    /// Returns how many of the words belonged to the upload.
    pub(super) fn upload(&mut self, mut cursor: Cursor, words: &[u32]) -> usize {
        let from = cursor;
        let count = cursor.skip_words(words.len());
        let words = &words[..count];
        let mask = Mask::new(&self.drawing);
        if self.worker.away() {
            self.worker.upload(from, mask, words);
        } else {
            self.canvas.upload(from, mask, words);
        }
        self.pending = if cursor.finished() {
            Pending::Command
        } else {
            Pending::Upload(cursor)
        };
        count
    }

    pub(super) fn read_data(&mut self) -> u32 {
        let Pending::Download(mut cursor) = self.pending else {
            return self.data;
        };
        #[cfg(feature = "profile")]
        crate::profile::add(crate::profile::Counter::GpuDownloadPixels, 2);
        self.settle();
        let lo = self.canvas.vram[cursor.next()];
        let hi = self.canvas.vram[cursor.next()];
        self.latch = u32::from(lo) | (u32::from(hi) << 16);
        self.pending = if cursor.rows == 0 {
            Pending::Command
        } else {
            Pending::Download(cursor)
        };
        self.latch
    }

    pub(super) fn copy(&mut self, src: u32, dst: u32, size: u32) {
        self.perform(Op::ForgetTexture, 0);
        let (width, height) = dimensions(size);
        #[cfg(feature = "profile")]
        crate::profile::add(
            crate::profile::Counter::GpuCopyPixels,
            u64::from(width * height),
        );
        self.credit -= (2 * width * height) as i32;
        let mask = Mask::new(&self.drawing);
        let copy = canvas::Copy {
            src,
            dst,
            size,
            mask,
        };
        self.perform(Op::Copy(copy), (width * height) as i32);
    }

    pub(super) fn fill(&mut self, rgb: u32, origin: u32, size: u32) {
        let width = (size & 1023).next_multiple_of(16);
        self.credit -= 46;
        let rows = (size >> 16) & 511;
        for y in 0..rows {
            if !self.skip_row((origin >> 16) + y) {
                self.credit -= 9 + (width >> 3) as i32;
            }
        }
        let fill = canvas::Fill {
            rgb,
            origin,
            width: width as usize,
            rows,
            skip: self.skipped_rows(),
        };
        self.perform(Op::Fill(fill), (width * rows) as i32);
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
