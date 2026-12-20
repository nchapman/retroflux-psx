use super::{EVENT_CLOCKS, FIFO_WORDS, Mdec, Phase, VecDeque, decode::Decoder};
use retroflux_state::{Error, Kind, Reader, Result, State, Writer};

// A parameter word can finish at most one block: its second halfword
// could start another block, but cannot also finish it. RGB24 is largest.
const PIXEL_WORDS: usize = 64 * 3 / 4;

fn write_queue(w: &mut Writer<'_>, queue: &VecDeque<u32>, capacity: usize) -> Result<()> {
    if queue.len() > capacity {
        return Err(Error::new(
            w.position(),
            Kind::Invariant("MDEC queue overflow"),
        ));
    }
    w.write(&(queue.len() as u8))?;
    for word in queue {
        w.write(word)?;
    }
    w.bytes(&[0; PIXEL_WORDS * 4][..(capacity - queue.len()) * 4])
}

fn read_queue(r: &mut Reader<'_>, capacity: usize) -> Result<VecDeque<u32>> {
    let len = usize::from(r.read::<u8>()?);
    if len > capacity {
        return Err(Error::new(
            r.position() - 1,
            Kind::Invariant("MDEC queue overflow"),
        ));
    }
    let mut queue = VecDeque::with_capacity(len);
    for _ in 0..len {
        queue.push_back(r.read()?);
    }
    if r.bytes((capacity - len) * 4)?.iter().any(|&b| b != 0) {
        return Err(Error::new(
            r.position(),
            Kind::Invariant("MDEC queue padding"),
        ));
    }
    Ok(queue)
}

impl State for Mdec {
    const SIZE: usize = 2 * u32::SIZE
        + u8::SIZE
        + i64::SIZE
        + u16::SIZE
        + 3
        + (2 * FIFO_WORDS + PIXEL_WORDS) * u32::SIZE
        + Decoder::SIZE
        + 3;

    fn encode(&self, w: &mut Writer<'_>) -> Result<()> {
        w.write(&self.control)?;
        w.write(&self.command)?;
        w.write(&(self.phase as u8))?;
        w.write(&self.clocks)?;
        w.write(&self.remaining)?;
        write_queue(w, &self.input, FIFO_WORDS)?;
        write_queue(w, &self.output, FIFO_WORDS)?;
        write_queue(w, &self.pixels, PIXEL_WORDS)?;
        w.write(&self.decoder)?;
        w.write(&self.row)?;
        w.write(&self.row_left)?;
        w.write(&self.row_words)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let offset = r.position();
        let m = Self {
            control: r.read()?,
            command: r.read()?,
            phase: match r.read()? {
                0 => Phase::Idle,
                1 => Phase::Start,
                2 => Phase::Parameter,
                3 => Phase::Transform,
                4 => Phase::Drain,
                value => {
                    return Err(Error::new(
                        r.position() - 1,
                        Kind::Invalid {
                            field: "MDEC phase",
                            value,
                        },
                    ));
                }
            },
            clocks: r.read()?,
            remaining: r.read()?,
            input: read_queue(r, FIFO_WORDS)?,
            output: read_queue(r, FIFO_WORDS)?,
            pixels: read_queue(r, PIXEL_WORDS)?,
            decoder: r.read()?,
            row: r.read()?,
            row_left: r.read()?,
            row_words: r.read()?,
        };
        if !m.valid_state() {
            return Err(Error::new(
                offset,
                Kind::Invariant("invalid MDEC continuation"),
            ));
        }
        Ok(m)
    }
}

impl Mdec {
    fn valid_state(&self) -> bool {
        // Monochrome scatter has width zero and a wrapping byte countdown.
        if self.control >> 31 != 0
            || self.clocks > EVENT_CLOCKS
            || !matches!(self.row_words, 0 | 4 | 6)
            || (self.row_words != 0 && !(1..=self.row_words).contains(&self.row_left))
            || (!self.pixels.is_empty() && !matches!(self.phase, Phase::Transform | Phase::Drain))
        {
            return false;
        }
        match self.phase {
            Phase::Idle => self.clocks >= 0 && self.input.is_empty(),
            Phase::Start => (-1..=0).contains(&self.clocks),
            Phase::Parameter => {
                self.input.is_empty()
                    && self.clocks > 0
                    && match self.command >> 29 {
                        1 => self.valid_decode(),
                        2 | 3 => {
                            // No bounds check in the table upload hot path: prove that
                            // every remaining word, not just the next one, fits.
                            let words = if self.command >> 29 == 2 && self.command & 1 == 0 {
                                16
                            } else {
                                32
                            };
                            self.decoder.table_index + usize::from(self.remaining) + 1 == words
                        }
                        _ => false,
                    }
            }
            Phase::Transform => (-511..=0).contains(&self.clocks) && self.valid_decode(),
            Phase::Drain => self.clocks > 0 && !self.pixels.is_empty() && self.valid_decode(),
        }
    }

    fn valid_decode(&self) -> bool {
        let depth = (self.command >> 27 & 3) as usize;
        let words = [8, 16, 48, 32][depth];
        let count = self.command as u16;
        let before_word = self.phase == Phase::Parameter;
        self.command >> 29 == 1
            && self.row_words == [0, 0, 6, 4][depth]
            && (depth >= 2 || self.decoder.block == 2)
            && (count == 0
                || (before_word && self.remaining < count)
                || (!before_word && self.remaining.wrapping_add(1) < count))
            && self.pixels.len() <= words
            && (self.phase != Phase::Transform
                || self.pixels.is_empty()
                || self.pixels.len() == words)
    }
}
