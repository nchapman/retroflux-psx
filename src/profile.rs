//! Optional per-thread work counts, separate from console state.

use std::cell::Cell;

thread_local! {
    static COUNTS: Cell<[u64; 3]> = const { Cell::new([0; 3]) };
}

pub(crate) fn record(cycles: u64, samples: usize) {
    COUNTS.with(|counts| {
        let [frames, cpu, audio] = counts.get();
        counts.set([frames + 1, cpu + cycles, audio + samples as u64]);
    });
}

/// Drain the current thread's completed frame, CPU clock and stereo sample counts.
pub fn take() -> [(&'static str, u64); 3] {
    let [frames, cycles, samples] = COUNTS.replace([0; 3]);
    [
        ("video.frames", frames),
        ("cpu.cycles", cycles),
        ("audio.samples", samples),
    ]
}
