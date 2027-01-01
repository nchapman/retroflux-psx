//! Fixed-width continuation records. The enclosing machine versions the layout.
use super::canvas::Cache;
use super::{
    Canvas, Display, Drawing, Gpu, MAX_COST, MAX_SPEED_SHIFT, PACE, Pending, Scan, Vertex, Worker,
};
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

const FIFO_WORDS: usize = 16 + 3;
const VRAM_WORDS: usize = 1024 * 512;

pub(super) fn padding(r: &mut Reader<'_>, bytes: usize) -> Result<()> {
    let offset = r.position();
    if r.bytes(bytes)?.iter().any(|&v| v != 0) {
        return Err(Error::new(offset, Kind::Invariant("nonzero GPU padding")));
    }
    Ok(())
}

impl State for Pending {
    const SIZE: usize = 2 + 2 * Vertex::SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        let end = w.position() + Self::SIZE;
        match self {
            Self::Command => w.write(&0u8)?,
            Self::Upload(cursor) | Self::Download(cursor) => {
                w.write(&if matches!(self, Self::Upload(_)) {
                    1u8
                } else {
                    2
                })?;
                w.write(cursor)?;
            }
            Self::Quad(op, vertices) => {
                w.write(&3u8)?;
                w.write(op)?;
                w.write(vertices)?;
            }
            Self::Polyline(op, vertex) => {
                w.write(&4u8)?;
                w.write(op)?;
                w.write(vertex)?;
            }
        }
        w.zeros(end - w.position())
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let offset = r.position();
        let pending = match r.read::<u8>()? {
            0 => Self::Command,
            1 => Self::Upload(r.read()?),
            2 => Self::Download(r.read()?),
            3 => match r.read::<u8>()? {
                op @ (0x28..=0x2f | 0x38..=0x3f) => Self::Quad(op, r.read()?),
                _ => {
                    return Err(Error::new(
                        offset + 1,
                        Kind::Invariant("invalid quad opcode"),
                    ));
                }
            },
            4 => match r.read::<u8>()? {
                op @ (0x48..=0x4f | 0x58..=0x5f) => Self::Polyline(op, r.read()?),
                _ => {
                    return Err(Error::new(
                        offset + 1,
                        Kind::Invariant("invalid polyline opcode"),
                    ));
                }
            },
            value => {
                return Err(Error::new(
                    offset,
                    Kind::Invalid {
                        field: "GPU command",
                        value,
                    },
                ));
            }
        };
        padding(r, offset + Self::SIZE - r.position())?;
        Ok(pending)
    }
}

impl State for Gpu {
    const SIZE: usize = Pending::SIZE
        + 1
        + FIFO_WORDS * u32::SIZE
        + 5 * u32::SIZE
        + bool::SIZE
        + Drawing::SIZE
        + Cache::SIZE
        + Display::SIZE
        + Scan::SIZE
        + VRAM_WORDS * u16::SIZE;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.pending)?;
        w.write(&(self.fifo.len() as u8))?;
        for word in &self.fifo {
            w.write(word)?;
        }
        w.zeros((FIFO_WORDS - self.fifo.len()) * u32::SIZE)?;
        w.write(&self.free)?;
        w.write(&self.credit)?;
        w.write(&self.dma)?;
        w.write(&self.irq)?;
        w.write(&self.data)?;
        w.write(&self.latch)?;
        w.write(&self.drawing)?;
        self.canvas.cache.encode(w)?;
        w.write(&self.display)?;
        self.scan.encode(&self.canvas, w)?;
        for row in self.canvas.vram.as_chunks::<1024>().0 {
            w.bytes(row.map(u16::to_le_bytes).as_flattened())?;
        }
        Ok(())
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let pending = r.read()?;
        let offset = r.position();
        let len = usize::from(r.read::<u8>()?);
        if len > FIFO_WORDS || (len > 16 && !matches!(pending, Pending::Command)) {
            return Err(Error::new(
                offset,
                Kind::Invariant("invalid GPU FIFO length"),
            ));
        }
        let mut fifo = std::collections::VecDeque::with_capacity(FIFO_WORDS);
        for _ in 0..len {
            fifo.push_back(r.read()?);
        }
        padding(r, (FIFO_WORDS - len) * 4)?;
        if len > 16 && len > 16 + Self::threshold(fifo[0]) {
            return Err(Error::new(
                offset,
                Kind::Invariant("GPU FIFO exceeds command capacity"),
            ));
        }
        let offset = r.position();
        let free: u32 = r.read()?;
        if free >> len != 0 {
            return Err(Error::new(
                offset,
                Kind::Invariant("free GPU words beyond the FIFO"),
            ));
        }
        let offset = r.position();
        let credit = r.read()?;
        let dma = r.read()?;
        if !(-MAX_COST..=Gpu::most_credit(PACE << MAX_SPEED_SHIFT)).contains(&credit) || dma > 3 {
            return Err(Error::new(
                offset,
                Kind::Invariant("invalid GPU credit or DMA mode"),
            ));
        }
        let irq = r.read()?;
        let data = r.read()?;
        let latch = r.read()?;
        let drawing = r.read()?;
        let cache = Cache::decode(r, &drawing)?;
        let palette = cache.keys.latched();
        let display = r.read()?;
        let (scan, pixels, published) = Scan::decode(r)?;
        let vram = r
            .bytes(VRAM_WORDS * 2)?
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect();
        let canvas = Canvas::resume(vram, cache, pixels, published);
        Ok(Self {
            pending,
            fifo,
            free,
            credit,
            // The patches say before the next frame.
            pace: PACE,
            dma,
            irq,
            data,
            latch,
            drawing,
            display,
            scan,
            canvas: canvas.into(),
            worker: Worker::default(),
            enhancement: None,
            loose: false,
            #[cfg(feature = "timing-controls")]
            draw_cost: Default::default(),
            palette,
        })
    }
}
