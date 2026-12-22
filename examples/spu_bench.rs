//! ROM-free SPU timing. One window is 735 stereo pairs, not a video frame.
//! No CPU, disc access, host conversion or device playback is included.

use native_retroflux_psx::spu::{CYCLES_PER_SAMPLE, Spu};
use std::time::Instant;

const WINDOWS: usize = 600;
const PAIRS: usize = 735;
// Captured with the same synthetic CD input on pre-DSP port 06c9791.
const EXPECTED: &str = "4e0dc350e25f45483b7b3b0f869772fb2ff90f164e415d2a1dd037253612074c";

#[test]
fn cd_windows_match_the_pre_dsp_digest() {
    main();
}

fn windows(mut submit: impl FnMut(&mut Spu, Instant)) {
    let mut spu = Spu::default();
    // Set master and asymmetric CD gains, unmute and route CD to dry mix.
    for (offset, value) in [
        (0x180, 0x3fff),
        (0x182, 0x3fff),
        (0x1b0, 0x6000),
        (0x1b2, 0x7000),
        (0x1aa, 0xc001),
    ] {
        spu.write(0x1f80_1c00 + offset, value);
    }
    let mut level = 1_i16;
    for _ in 0..WINDOWS {
        let start = Instant::now();
        spu.advance_with_cd(PAIRS as u32 * CYCLES_PER_SAMPLE, || {
            level = level.wrapping_add(673);
            [level, level.rotate_left(5)]
        });
        submit(&mut spu, start);
    }
}

fn main() {
    let mut times = Vec::with_capacity(WINDOWS);
    windows(|spu, start| {
        spu.drain_batch(|pairs| {
            std::hint::black_box(pairs);
        });
        times.push(start.elapsed().as_nanos());
    });
    // Verify the same workload separately so hashing isn't timed as submission.
    let mut hash = blake3::Hasher::new();
    windows(|spu, _| {
        spu.drain_batch(|pairs| {
            assert_eq!(pairs.len(), PAIRS);
            for sample in pairs.iter().flatten() {
                hash.update(&sample.to_le_bytes());
            }
        });
    });
    times.sort_unstable();
    let elapsed_ns: u128 = times.iter().sum();
    let digest = hash.finalize().to_string();
    assert_eq!(digest, EXPECTED);
    println!(
        "{}",
        serde_json::json!({
            "name": "spu/cd", "frames": WINDOWS, "elapsed_ns": elapsed_ns, "digest": digest,
            "p95_ns": times[WINDOWS * 95 / 100 - 1], "slowest_ns": times[WINDOWS - 1]
        })
    );
}
