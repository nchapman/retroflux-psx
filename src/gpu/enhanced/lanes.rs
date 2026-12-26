//! Spreads software.rs over threads.
//!
//! Draws are recorded in batches, which every lane replays in order for its
//! own rows of the surface. The canvas' thread, or the console if it has none,
//! goes on in the meantime and waits only for a finished frame. Lanes wait for each other where one needs what the
//! others have done: before their copy of native VRAM changes, around copies
//! within the surface, and before a line of the picture is shown again.
use super::cells::{Cells, texture_cells};
use super::prim::Prim;
use super::software::{Software, Texels};
use super::{Copy, Line, LineSource, Rect, Source, Woven};
use std::sync::atomic::{AtomicU16, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, RwLock, mpsc};
use std::thread::JoinHandle;

// More than this mostly wait for each other.
const MAX_LANES: usize = 4;
// Start work after this many operations or native pixels. Waking threads costs
// more than drawing small batches.
const MAX_OPS: usize = 1024;
const MAX_AREA: usize = 1 << 16;
// The caller waits rather than get further ahead, which bounds memory.
const MAX_QUEUED: usize = 16;

#[expect(
    clippy::large_enum_variant,
    reason = "nearly all are draws, and batches are reused"
)]
enum Op {
    /// The second field is where the palette starts.
    Draw(Prim, usize),
    Seed(Rect),
    Copy(Copy),
    /// The second field is where the pixels of 24-bit video start.
    Show(Line, usize),
    /// Blank the first columns of the first rows of the picture.
    Clear(usize, usize),
    /// Wait for the other lanes.
    Meet,
    #[cfg(test)]
    Fail(usize),
}

/// Part of the native VRAM that a batch reads and the lanes do not have yet.
struct Update {
    to: usize,
    from: usize,
    len: usize,
}

#[derive(Default)]
struct Batch {
    updates: Vec<Update>,
    native: Vec<u16>,
    palettes: Vec<[u16; 256]>,
    video: Vec<u32>,
    ops: Vec<Op>,
    /// Tell the console when done.
    report: bool,
}

impl Batch {
    fn clear(&mut self) {
        self.updates.clear();
        self.native.clear();
        self.palettes.clear();
        self.video.clear();
        self.ops.clear();
        self.report = false;
    }
}

/// A barrier that fails, instead of waiting forever, once a lane has panicked.
struct Gate {
    lanes: usize,
    state: Mutex<GateState>,
    opened: Condvar,
}

#[derive(Default)]
struct GateState {
    waiting: usize,
    openings: usize,
    broken: bool,
}

impl Gate {
    fn wait(&self) {
        let mut state = self.state.lock().unwrap();
        state.waiting += 1;
        if state.waiting == self.lanes {
            state.waiting = 0;
            state.openings += 1;
            self.opened.notify_all();
        } else {
            let before = state.openings;
            state = self
                .opened
                .wait_while(state, |s| s.openings == before && !s.broken)
                .unwrap();
        }
        let broken = state.broken;
        drop(state);
        assert!(!broken, "another lane has failed");
    }
}

struct Shared {
    /// Native VRAM as of the current batch.
    vram: Vec<AtomicU16>,
    surfaces: Vec<RwLock<Software>>,
    woven: Woven,
    gate: Gate,
}

struct Lane {
    index: usize,
    /// Pixels on their way from one place of the surface to another.
    copied: Vec<u16>,
    shared: Arc<Shared>,
}

impl Drop for Lane {
    fn drop(&mut self) {
        if std::thread::panicking()
            && let Ok(mut state) = self.shared.gate.state.lock()
        {
            state.broken = true;
            self.shared.gate.opened.notify_all();
        }
    }
}

impl Lane {
    fn run(&mut self, batch: &Batch) {
        let Shared {
            vram,
            surfaces,
            woven,
            gate,
        } = &*self.shared;
        if !batch.updates.is_empty() {
            gate.wait();
            if self.index == 0 {
                for u in &batch.updates {
                    let pixels = &batch.native[u.from..][..u.len];
                    for (to, &pixel) in vram[u.to..][..u.len].iter().zip(pixels) {
                        to.store(pixel, Relaxed);
                    }
                }
            }
            gate.wait();
        }
        let mut own = surfaces[self.index].write().unwrap();
        for op in &batch.ops {
            match op {
                Op::Draw(prim, palette) => {
                    const NONE: &[u16; 256] = &[0; 256];
                    let palette = batch.palettes.get(*palette).unwrap_or(NONE);
                    own.draw(prim, Texels { vram, palette });
                }
                Op::Seed(rect) => own.seed(vram, *rect),
                Op::Copy(copy) => {
                    drop(own);
                    gate.wait();
                    {
                        let all: Vec<_> = surfaces.iter().map(|s| s.read().unwrap()).collect();
                        let row = |y: usize| all[Software::owner(y, all.len())].native_row(y);
                        all[self.index].fetch(copy, row, &mut self.copied);
                    }
                    gate.wait();
                    own = surfaces[self.index].write().unwrap();
                    own.store(copy, &self.copied);
                }
                Op::Show(line, video) => {
                    let row = match line.source {
                        LineSource::Vram { y, .. } => y,
                        _ => line.y,
                    };
                    if own.owns(row) {
                        let source = matches!(line.source, LineSource::Vram { .. })
                            .then(|| own.native_row(row));
                        woven.show(line, source, &batch.video[*video..]);
                    }
                }
                Op::Clear(rows, columns) => {
                    if self.index == 0 {
                        woven.clear(*rows, *columns);
                    }
                }
                #[cfg(test)]
                Op::Fail(lane) => assert_ne!(self.index, *lane, "a test wants this to fail"),
                Op::Meet => {
                    drop(own);
                    gate.wait();
                    own = surfaces[self.index].write().unwrap();
                }
            }
        }
    }
}

enum Workers {
    /// Draw on the console's thread.
    Inline(Lane),
    Threads(Vec<Thread>),
}

struct Thread {
    batches: mpsc::SyncSender<Arc<Batch>>,
    /// Closed if the thread panics.
    reports: mpsc::Receiver<()>,
    handle: JoinHandle<()>,
}

// The library may be unloaded next, so its threads have to end first.
fn join(threads: impl Iterator<Item = Thread>) {
    // Close all channels before waiting, because lanes also wait for others.
    let handles: Vec<_> = threads.map(|thread| thread.handle).collect();
    for handle in handles {
        let _ = handle.join();
    }
}

pub(super) struct Lanes {
    pub shift: u32,
    shared: Arc<Shared>,
    workers: Workers,
    batch: Batch,
    /// Batches in flight or ready for reuse, oldest first.
    used: std::collections::VecDeque<Arc<Batch>>,
    area: usize,
    /// Nothing has been recorded since the lanes last finished.
    idle: bool,
    /// Native VRAM that has changed since the lanes' copy of it.
    stale: Cells,
    /// Native VRAM that the batch reads.
    reads: Cells,
    /// Rows of the picture written since all lanes last met.
    shown: [bool; super::MAX_ROWS],
}

/// Leave a core to the console and one to its canvas, whose thread issues the
/// work. Have one lane even where they share cores, since the canvas may stay
/// with the console, which would then do everything itself.
pub(super) fn default_threads() -> usize {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    match cores {
        1 => 0,
        _ => (cores - 2).clamp(1, MAX_LANES),
    }
}

impl Lanes {
    /// Without threads, or if there cannot be any, the caller does the work.
    pub fn new(shift: u32, threads: usize) -> Self {
        let mut shared = Self::shared(shift, threads.max(1));
        let threaded = if threads > 0 {
            Self::spawn(&shared)
        } else {
            None
        };
        let workers = threaded.unwrap_or_else(|| {
            shared = Self::shared(shift, 1);
            Workers::Inline(Lane {
                index: 0,
                copied: Vec::new(),
                shared: Arc::clone(&shared),
            })
        });
        Self {
            shift,
            shared,
            workers,
            batch: Batch::default(),
            used: Default::default(),
            area: 0,
            idle: true,
            stale: Cells::ALL,
            reads: Cells::default(),
            shown: [false; super::MAX_ROWS],
        }
    }

    fn shared(shift: u32, lanes: usize) -> Arc<Shared> {
        let surface = |lane| RwLock::new(Software::new(shift, lane, lanes));
        Arc::new(Shared {
            vram: std::iter::repeat_with(AtomicU16::default)
                .take(1024 * 512)
                .collect(),
            surfaces: (0..lanes).map(surface).collect(),
            woven: Woven::new(shift),
            gate: Gate {
                lanes,
                state: Mutex::default(),
                opened: Condvar::new(),
            },
        })
    }

    fn spawn(shared: &Arc<Shared>) -> Option<Workers> {
        let mut threads = Vec::new();
        for index in 0..shared.surfaces.len() {
            let (batches, work) = mpsc::sync_channel::<Arc<Batch>>(MAX_QUEUED);
            let (reporter, reports) = mpsc::channel();
            let mut lane = Lane {
                index,
                copied: Vec::new(),
                shared: Arc::clone(shared),
            };
            let run = move || {
                for batch in work {
                    lane.run(&batch);
                    let report = batch.report;
                    // Let the console reuse it.
                    drop(batch);
                    if report && reporter.send(()).is_err() {
                        break;
                    }
                }
            };
            let thread = std::thread::Builder::new().name(format!("psx-draw-{index}"));
            let Ok(handle) = thread.spawn(run) else {
                join(threads.into_iter());
                return None;
            };
            threads.push(Thread {
                batches,
                reports,
                handle,
            });
        }
        Some(Workers::Threads(threads))
    }

    /// The picture, which is complete after [`Self::finish`].
    pub fn woven(&self) -> &Woven {
        &self.shared.woven
    }

    /// Native pixels are about to change, or have.
    pub fn touch(&mut self, rect: Rect) {
        self.stale.insert(Cells::new(rect));
    }

    pub fn draw(&mut self, prim: &Prim, source: Source<'_>) {
        let mut palette = usize::MAX;
        if let Some(t) = &prim.texture {
            self.read(source.vram, texture_cells(t));
            let len = [16, 256, 0][t.depth() as usize];
            if len != 0 {
                let palettes = &mut self.batch.palettes;
                if palettes
                    .last()
                    .is_none_or(|last| last[..len] != source.palette[..len])
                {
                    palettes.push(*source.palette);
                }
                palette = palettes.len() - 1;
            }
        }
        let [x0, y0, x1, y1] = prim.bounds;
        self.push(Op::Draw(prim.clone(), palette), (x1 - x0) * (y1 - y0));
    }

    pub fn seed(&mut self, vram: &[u16], rect: Rect) {
        self.read(vram, Cells::new(rect));
        self.push(Op::Seed(rect), (rect[2] * rect[3]) << (2 * self.shift));
    }

    /// Source and destination may overlap, but the copy reads all of the
    /// source before it writes.
    pub fn copy(&mut self, copy: Copy) {
        let [w, h] = copy.size;
        self.push(Op::Copy(copy), (w * h) << (2 * self.shift));
        // Lanes meet twice during a copy.
        self.shown.fill(false);
    }

    /// Display a line from the surface as it is now.
    pub fn show(&mut self, line: &Line, native: &[u32]) {
        if self.shown[line.y] {
            self.meet();
        }
        self.shown[line.y] = true;
        let video = self.batch.video.len();
        if matches!(line.source, LineSource::Video) {
            self.batch.video.extend_from_slice(native);
        }
        let area = (line.width as i32) << (2 * self.shift);
        self.push(Op::Show(line.clone(), video), area);
    }

    pub fn clear(&mut self, rows: usize, columns: usize) {
        self.meet();
        self.shown[..rows].fill(true);
        self.push(Op::Clear(rows, columns), 0);
    }

    fn meet(&mut self) {
        self.shown.fill(false);
        self.push(Op::Meet, 0);
    }

    /// Wait for everything so far.
    pub fn finish(&mut self) {
        if self.idle {
            return;
        }
        self.idle = true;
        self.batch.report = true;
        self.dispatch();
        self.shown.fill(false);
        if let Workers::Threads(threads) = &self.workers {
            for thread in threads {
                let done = thread.reports.recv();
                done.expect("the software renderer failed");
            }
        }
    }

    fn push(&mut self, op: Op, area: i32) {
        self.batch.ops.push(op);
        self.idle = false;
        self.area += area as usize;
        if self.area >> (2 * self.shift) >= MAX_AREA || self.batch.ops.len() >= MAX_OPS {
            self.dispatch();
        }
    }

    // Textures and seeds sample native VRAM as it is now. Draws before this
    // one in the batch may need what an update would overwrite.
    fn read(&mut self, vram: &[u16], cells: Cells) {
        let needed = cells.and(self.stale);
        if needed != Cells::default() {
            if needed.overlaps(self.reads) {
                self.dispatch();
            }
            for (band, &mask) in needed.0.iter().enumerate() {
                self.stale.0[band] &= !mask;
                let mut rest = mask;
                while rest != 0 {
                    let first = rest.trailing_zeros();
                    let count = (rest >> first).trailing_ones();
                    rest &= !(u64::MAX >> (64 - count) << first);
                    for row in 0..16 {
                        let to = (band * 16 + row) * 1024 + first as usize * 16;
                        let len = count as usize * 16;
                        let from = self.batch.native.len();
                        self.batch.native.extend_from_slice(&vram[to..][..len]);
                        self.batch.updates.push(Update { to, from, len });
                    }
                }
            }
        }
        self.reads.insert(cells);
    }

    fn dispatch(&mut self) {
        self.area = 0;
        self.reads = Cells::default();
        match &mut self.workers {
            Workers::Inline(lane) => {
                lane.run(&self.batch);
                self.batch.clear();
            }
            Workers::Threads(threads) => {
                let mut next = Batch::default();
                if let Some(oldest) = self.used.front_mut()
                    && let Some(batch) = Arc::get_mut(oldest)
                {
                    batch.clear();
                    std::mem::swap(&mut next, batch);
                    self.used.pop_front();
                }
                let batch = Arc::new(std::mem::replace(&mut self.batch, next));
                for thread in threads {
                    // A lane that is gone shows when the frame is due.
                    let _ = thread.batches.send(Arc::clone(&batch));
                }
                self.used.push_back(batch);
                if self.used.len() > MAX_QUEUED {
                    self.used.pop_front();
                }
            }
        }
    }

    #[cfg(test)]
    pub fn pixels(&mut self) -> Vec<u16> {
        self.finish();
        (0..512).flat_map(|y| self.native_row(y)).collect()
    }

    /// Finish first.
    #[cfg(test)]
    pub fn native_row(&self, y: usize) -> Vec<u16> {
        let surfaces = &self.shared.surfaces;
        let owner = &surfaces[Software::owner(y, surfaces.len())];
        owner.read().unwrap().native_row(y).to_vec()
    }
}

impl Drop for Lanes {
    fn drop(&mut self) {
        if let Workers::Threads(threads) = &mut self.workers {
            join(threads.drain(..));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reports_failure(lane: usize, others_wait: bool) -> bool {
        let mut lanes = Lanes::new(1, 3);
        lanes.push(Op::Fail(lane), 0);
        if others_wait {
            lanes.meet();
        }
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| lanes.finish())).is_err()
    }

    #[test]
    fn the_console_notices_any_failed_lane() {
        for lane in 0..3 {
            assert!(reports_failure(lane, false), "lane {lane}");
        }
    }

    #[test]
    fn lanes_do_not_wait_for_a_failed_one() {
        for lane in 0..3 {
            assert!(reports_failure(lane, true), "lane {lane}");
        }
    }
}
