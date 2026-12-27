//! Fills in the canvas on a thread of its own.
//!
//! The canvas is lent for the length of a frame. Meanwhile the console times
//! each operation, records it and goes on. It gets the canvas back for the
//! frontend at the end of the frame, or as soon as a program reads VRAM.
use super::canvas::{Canvas, Keys, Lendable, Mask, Op};
use super::transfer::Cursor;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;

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
    Borrow(Box<Canvas>),
    Draw(Batch),
    Return,
}

struct Thread {
    jobs: Option<Sender<Job>>,
    /// The canvas, and batches for reuse. Closed if the thread panics.
    returns: Receiver<(Box<Canvas>, Vec<Batch>)>,
    handle: Option<JoinHandle<()>>,
}

impl Thread {
    fn spawn() -> Option<Self> {
        let (jobs, work) = channel();
        let (returner, returns) = channel();
        let run = move || {
            let mut canvas: Option<Box<Canvas>> = None;
            let mut spent = Vec::new();
            for job in work {
                match job {
                    Job::Borrow(lent) => canvas = Some(lent),
                    Job::Draw(mut batch) => {
                        let canvas = canvas.as_mut().expect("drawing needs the canvas");
                        for op in &batch.ops {
                            op.run(canvas, &batch.words);
                        }
                        batch.ops.clear();
                        batch.words.clear();
                        spent.push(batch);
                    }
                    Job::Return => {
                        let canvas = canvas.take().expect("only a lent canvas can return");
                        if returner.send((canvas, std::mem::take(&mut spent))).is_err() {
                            break;
                        }
                    }
                }
            }
        };
        let thread = std::thread::Builder::new().name("psx-gpu".into());
        let handle = thread.spawn(run).ok()?;
        Some(Self {
            jobs: Some(jobs),
            returns,
            handle: Some(handle),
        })
    }

    fn send(&self, job: Job) {
        // A thread that is gone shows when the canvas is due.
        let _ = self.jobs.as_ref().expect("open until dropped").send(job);
    }
}

// The library may be unloaded next, so its thread has to end first.
impl Drop for Thread {
    fn drop(&mut self) {
        self.jobs = None;
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Default)]
enum Helper {
    #[default]
    Unknown,
    /// There is no core to spare.
    None,
    Thread(Thread),
}

/// The console's side of the handover.
#[derive(Default)]
pub(super) struct Worker {
    helper: Helper,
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
        self.helper = Helper::Thread(Thread::spawn().unwrap());
    }

    /// Take the canvas, unless there is no thread for it.
    pub fn lend(&mut self, canvas: &mut Lendable) {
        if matches!(self.helper, Helper::Unknown) {
            // Profiles count work where it is done.
            let cores = std::thread::available_parallelism().map_or(1, usize::from);
            self.helper = match (cores > 1 && !cfg!(feature = "profile")).then(Thread::spawn) {
                Some(Some(thread)) => Helper::Thread(thread),
                _ => Helper::None,
            };
        }
        if let Helper::Thread(thread) = &self.helper
            && let Some(lent) = canvas.0.take()
        {
            self.keys = Some(Box::new(lent.cache.keys.clone()));
            thread.send(Job::Borrow(lent));
        }
    }

    /// Wait for the canvas, with everything drawn.
    pub fn retrieve(&mut self, to: &mut Lendable) {
        if self.keys.take().is_none() {
            return;
        }
        self.dispatch();
        let Helper::Thread(thread) = &self.helper else {
            unreachable!("only a thread borrows the canvas");
        };
        thread.send(Job::Return);
        let (mut canvas, spent) = thread.returns.recv().expect("the GPU's thread failed");
        self.spare.extend(spent);
        // The console has paid already.
        canvas.cache.keys.cost = 0;
        to.0 = Some(canvas);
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

    /// Record one more word of an upload. A long one spans several batches.
    ///
    /// Every upload starts with an [`Op::ForgetTexture`], so an operation that
    /// is still the last one belongs to this upload.
    pub fn upload(&mut self, cursor: Cursor, mask: Mask, word: u32) {
        self.batch.words.push(word);
        let end = self.batch.words.len();
        if let Some(Op::Upload(_, _, words)) = self.batch.ops.last_mut() {
            words.end = end;
            self.count(2);
        } else {
            self.push(Op::Upload(cursor, mask, end - 1..end), 2);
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
        if let Helper::Thread(thread) = &self.helper {
            thread.send(Job::Draw(batch));
        }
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
