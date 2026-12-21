//! Short native replay probe. Prepare once from a trusted frozen recording;
//! subsequent invocations restore the same state before timing the window.
mod common;

use native_retroflux_psx::Core;
use retroflux_recording::{Replay, content_id};
use retroflux_sdk::{Button, CoreError, Step};
use retroflux_test_host::{AudioCount, LatestAv, TestHost, VideoCount};
use std::{env, fs, path::PathBuf, time::Instant};

type Host = TestHost<Core, VideoCount, AudioCount, LatestAv>;

fn play(
    host: &mut Host,
    inputs: &mut Replay,
    frames: usize,
) -> Result<std::time::Duration, CoreError> {
    for _ in 0..frames {
        let [lo, hi, ..] = inputs.read_frame()?;
        let pad = u16::from_le_bytes([lo, hi]);
        host.input.push(
            Button::ALL
                .into_iter()
                .map(Button::control)
                .filter(|c| pad & (1 << c.id) != 0)
                .map(|c| ((0, c), 1))
                .collect(),
        );
    }
    let start = Instant::now();
    if host.run_frames(frames)? != Step::Continue {
        return Err("shutdown during replay".into());
    }
    Ok(start.elapsed())
}

fn main() -> Result<(), CoreError> {
    let path = PathBuf::from(env::var_os("PSX_RECORDING").ok_or("set PSX_RECORDING")?);
    let cache = PathBuf::from(env::var_os("PSX_CHECKPOINTS").ok_or("set PSX_CHECKPOINTS")?);
    let skip: usize = env::var("PSX_SKIP")?.parse()?;
    let frames = common::FRAMES;
    let mut inputs = Replay::open(&path)?;
    inputs.check_controllers(true)?;
    if skip
        .checked_add(frames)
        .is_none_or(|end| end as u64 > inputs.remaining_frames())
    {
        return Err("requested window exceeds recording".into());
    }
    let key = blake3::hash(&fs::read(&path)?);
    let file = cache.join(format!("{key}-{skip}.window"));
    let mut host = common::counting_host()?;
    if file.try_exists()? {
        for _ in 0..skip {
            inputs.read_frame()?;
        }
    } else {
        let disc = fs::File::open(env::var_os("PSX_CHD").ok_or("set PSX_CHD")?)?;
        inputs.check_content(content_id(Some(disc))?)?;
        if skip != 0 {
            play(&mut host, &mut inputs, skip)?;
        }
        fs::create_dir_all(cache)?;
        let mut snapshot = host.save_ram()?;
        snapshot.extend(host.capture_state()?);
        fs::write(&file, snapshot)?;
    }
    // Host-owned memory cards are deliberately not part of machine state.
    let snapshot = fs::read(&file)?;
    let (card, state) = snapshot
        .split_at_checked(host.save_ram()?.len())
        .ok_or("truncated window")?;
    host.restore_save_ram(card)?;
    host.restore_state(state)?;
    #[cfg(feature = "profile")]
    native_retroflux_psx::profile::take(); // Exclude checkpoint creation and restore.
    let elapsed = play(&mut host, &mut inputs, frames)?;
    #[cfg(feature = "profile")]
    for (name, count) in native_retroflux_psx::profile::take() {
        eprintln!("{name} {count}");
    }
    let mut digest = blake3::Hasher::new();
    digest
        .update(&host.capture_state()?)
        .update(&host.save_ram()?);
    println!("{} {} {}", frames, elapsed.as_nanos(), digest.finalize());
    Ok(())
}
