//! Boot throughput (no pad input). Set PSX_CHD and PSX_BIOS before running.
//! SDK bench::run accepts only byte-backed content, so load both passes by path.
mod common;

use common::FRAMES;
use native_retroflux_psx::Core;
use retroflux_sdk::{CoreError, Step};
use retroflux_test_host::{TestHost, bench::Report};
use std::time::Instant;

fn main() -> Result<(), CoreError> {
    let mut host = common::counting_host()?;
    let mut times = Vec::with_capacity(FRAMES);
    for _ in 0..FRAMES {
        let start = Instant::now();
        let step = host.run_frames(1)?;
        times.push(start.elapsed().as_nanos());
        if step != Step::Continue {
            return Err("shutdown during boot".into());
        }
    }
    let (slowest, &slowest_ns) = times
        .iter()
        .enumerate()
        .max_by_key(|(_, t)| *t)
        .ok_or("empty trial")?;
    times.sort_unstable();
    let percentile = |p: usize| times[(FRAMES * p).div_ceil(100) - 1];
    Report {
        name: "psx/boot".into(),
        frames: FRAMES,
        elapsed_ns: times.iter().sum(),
        digest: verify()?,
        p50_ns: percentile(50),
        p95_ns: percentile(95),
        p99_ns: percentile(99),
        slowest_start: slowest + 1,
        slowest_ns,
    }
    .print()
}

fn verify() -> Result<String, CoreError> {
    let mut host = TestHost::<Core>::from_session(
        common::load()?,
        Default::default(),
        Default::default(),
        Default::default(),
    );
    let mut hash = blake3::Hasher::new();
    for _ in 0..FRAMES {
        let start = host.audio.samples().len();
        if host.run_frames(1)? != Step::Continue {
            return Err("shutdown during verification".into());
        }
        let mode = host.session().av_info();
        let video = host.video.last_frame().ok_or("no scanout")?;
        hash.update(&video.width.to_le_bytes())
            .update(&video.height.to_le_bytes());
        hash.update(&mode.geometry.aspect_ratio.unwrap_or_default().to_le_bytes());
        hash.update(&mode.frames_per_second.to_le_bytes())
            .update(&mode.sample_rate_hz.to_le_bytes());
        hash.update(video.data);
        let audio = &host.audio.samples()[start..];
        hash.update(&(audio.len() as u64).to_le_bytes());
        for sample in audio {
            hash.update(&sample.left.to_le_bytes())
                .update(&sample.right.to_le_bytes());
        }
    }
    hash.update(host.session().system_ram())
        .update(&host.save_ram()?);
    Ok(hash.finalize().to_hex().to_string())
}
