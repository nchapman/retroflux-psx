//! Fills in the canvas on a thread of its own.
//!
//! The canvas is lent for the length of a frame. Meanwhile the console times
//! each operation, records it and goes on. It gets the canvas back for the
//! frontend at the end of the frame, or as soon as a program reads VRAM.
use super::canvas::{Canvas, Keys, Lendable, Mask, Op};
use super::transfer::Cursor;
use retroflux_worker::{Mode, Worker as Helper};

// Hand over work after this many operations or pixels. Waking the thread costs
// more than drawing small batches.
const MAX_OPS: usize = 256;
const MAX_AREA: usize = 1 << 14;

#[derive(Default)]
struct Batch {
    ops: Vec<Op>,
    /// Pixels to upload.
    words: Vec<u32>,
}

enum Job {
    /// Give the helper a canvas with Some, ask for it back with None.
    Swap(Option<Box<Canvas>>),
    Draw(Batch),
}

fn drawing() -> impl FnMut(&mut Job) {
    let mut canvas = None;
    move |job| match job {
        Job::Swap(other) => std::mem::swap(&mut canvas, other),
        Job::Draw(batch) => {
            let canvas = canvas.as_mut().expect("drawing needs the canvas");
            for op in &batch.ops {
                op.run(canvas, &batch.words);
            }
            batch.ops.clear();
            batch.words.clear();
        }
    }
}

/// The console's side of the handover.
#[derive(Default)]
pub(super) struct Worker {
    helper: Option<Helper<Job>>,
    /// What the canvas will have latched, while it is away.
    keys: Option<Box<Keys>>,
    batch: Batch,
    spare: Vec<Batch>,
    area: usize,
}

impl Worker {
    pub fn away(&self) -> bool {
        self.keys.is_some()
    }

    /// Have a thread even where there is no core to spare.
    #[cfg(test)]
    pub fn insist(&mut self) {
        let helper = Helper::new("psx-gpu", Mode::Thread, drawing());
        assert!(helper.threaded());
        self.helper = Some(helper);
    }

    /// Without a thread, draw directly rather than timing every operation twice.
    pub fn lend(&mut self, canvas: &mut Lendable) {
        let helper = self.helper.get_or_insert_with(|| {
            // Profiles count work where it is done.
            let mode = if cfg!(feature = "profile") {
                Mode::Inline
            } else {
                Mode::Auto
            };
            Helper::new("psx-gpu", mode, drawing())
        });
        if helper.threaded()
            && let Some(lent) = canvas.0.take()
        {
            self.keys = Some(Box::new(lent.cache.keys.clone()));
            // A failed thread is reported when the canvas is due, not before.
            let _ = helper.submit(Job::Swap(Some(lent)));
        }
    }

    /// Wait for the canvas, with everything drawn. Never let host completion
    /// decide when the console can see VRAM.
    pub fn retrieve(&mut self, to: &mut Lendable) {
        if self.keys.take().is_none() {
            return;
        }
        self.dispatch();
        let helper = self
            .helper
            .as_mut()
            .expect("only a thread borrows the canvas");
        helper
            .submit(Job::Swap(None))
            .expect("the GPU's thread failed");
        helper
            .rest(|job| match job {
                Job::Swap(Some(canvas)) => to.0 = Some(canvas),
                Job::Swap(None) => {}
                Job::Draw(batch) => self.spare.push(batch),
            })
            .expect("the GPU's thread failed");
        // The console has paid already.
        to.cache.keys.cost = 0;
    }

    /// Record an operation and return its cost, if the canvas is away.
    /// An estimate replaces working it out.
    pub fn record(&mut self, op: Op, area: i32, estimate: Option<i32>) -> i32 {
        let cost = estimate.unwrap_or_else(|| {
            let keys = self.keys.as_mut().expect("the canvas is away");
            op.time(keys);
            std::mem::take(&mut keys.cost)
        });
        self.push(op, area.max(cost) as usize);
        cost
    }

    /// Record more words of an upload. A long one spans several batches.
    ///
    /// Every upload starts with an [`Op::ForgetTexture`], so an operation that
    /// is still the last one belongs to this upload.
    pub fn upload(&mut self, cursor: Cursor, mask: Mask, more: &[u32]) {
        let start = self.batch.words.len();
        self.batch.words.extend_from_slice(more);
        let end = self.batch.words.len();
        if let Some(Op::Upload(_, _, words)) = self.batch.ops.last_mut() {
            words.end = end;
            self.count(2 * more.len());
        } else {
            self.push(Op::Upload(cursor, mask, start..end), 2 * more.len());
        }
    }

    fn push(&mut self, op: Op, area: usize) {
        self.batch.ops.push(op);
        self.count(area);
    }

    fn count(&mut self, area: usize) {
        self.area += area;
        if self.area >= MAX_AREA || self.batch.ops.len() >= MAX_OPS {
            self.dispatch();
        }
    }

    fn dispatch(&mut self) {
        self.area = 0;
        if self.batch.ops.is_empty() {
            return;
        }
        let next = self.spare.pop().unwrap_or_default();
        let batch = std::mem::replace(&mut self.batch, next);
        let helper = self
            .helper
            .as_mut()
            .expect("only a thread borrows the canvas");
        let _ = helper.submit(Job::Draw(batch));
    }
}

// A copy of the GPU gets a thread of its own once it needs one.
#[cfg(test)]
impl Clone for Worker {
    fn clone(&self) -> Self {
        assert!(!self.away(), "the canvas is away");
        Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::Gpu;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    const TIMEOUT: Duration = Duration::from_secs(10);

    #[test]
    fn drawing_speed_does_not_change_credit_status_or_download() {
        fn run(mode: Mode, early: bool) -> (i32, u32, u32) {
            let mut gpu = Gpu::default();
            let (resume, pause) = channel();
            let (done, completed) = channel();
            let mut gate = Some(pause);
            let mut draw = drawing();
            let helper = Helper::new("psx-gpu", mode, move |job| {
                if matches!(job, Job::Draw(_))
                    && let Some(gate) = gate.take()
                {
                    gate.recv_timeout(TIMEOUT).unwrap();
                    draw(job);
                    done.send(()).unwrap();
                } else {
                    draw(job);
                }
            });
            let threaded = helper.threaded();
            gpu.worker.helper = Some(helper);
            gpu.lend();
            assert_eq!(gpu.worker.away(), threaded);
            // A full batch. Observe the console before or after it has drawn.
            gpu.fill(0xff, 0, 0x0080_0080);
            gpu.worker.dispatch();
            if threaded && early {
                resume.send(()).unwrap();
                completed.recv_timeout(TIMEOUT).unwrap();
            }
            gpu.transfer(0xc0, 0, 0x0001_0002);
            let timing = (gpu.credit, gpu.status());
            if threaded && !early {
                resume.send(()).unwrap();
            }
            let pixels = gpu.read_data();
            assert_eq!(pixels, 0x001f_001f);
            assert!(!gpu.worker.away());
            (timing.0, timing.1, pixels)
        }
        let inline = run(Mode::Inline, false);
        assert_eq!(run(Mode::Thread, true), inline);
        assert_eq!(run(Mode::Thread, false), inline);
    }

    #[test]
    #[should_panic(expected = "the GPU's thread failed")]
    fn failed_draw_is_reported_when_the_canvas_is_due() {
        let mut gpu = Gpu::default();
        gpu.worker.insist();
        gpu.lend();
        // An invalid clear reaches the worker, not the timing pass.
        gpu.perform(Op::Clear(1, usize::MAX), MAX_AREA as i32);
        gpu.settle();
    }

    #[test]
    fn closing_with_the_canvas_away_finishes_queued_draws() {
        let mut gpu = Gpu::default();
        let (entered, waiting) = channel();
        let (resume, pause) = channel();
        let (finished, done) = channel();
        let mut draw = drawing();
        let helper = Helper::new("psx-gpu", Mode::Thread, move |job| {
            if matches!(job, Job::Swap(_)) {
                entered.send(()).unwrap();
                pause.recv_timeout(TIMEOUT).unwrap();
            }
            draw(job);
            if matches!(job, Job::Draw(_)) {
                finished.send(()).unwrap();
            }
        });
        if !helper.threaded() {
            return; // No background thread to close on this host.
        }
        gpu.worker.helper = Some(helper);
        gpu.lend();
        waiting.recv_timeout(TIMEOUT).unwrap();
        gpu.fill(0xff, 0, 0x0080_0080);
        gpu.worker.dispatch();
        let closer = std::thread::spawn(move || {
            drop(gpu);
            done.try_recv().unwrap();
        });
        resume.send(()).unwrap();
        closer.join().unwrap();
    }
}
