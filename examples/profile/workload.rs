//! Private path-backed workload assembled from the Lab-verified frozen lock.
use super::*;
use std::io::Read;

const MAX_FRAMES: u64 = 500_000;

pub(super) fn field<'a>(case: &'a serde_json::Value, key: &str) -> Result<&'a str, CoreError> {
    case[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing {key}").into())
}

pub(super) fn script(case: &serde_json::Value, disc: &Path) -> Result<Vec<Frame>, CoreError> {
    let mut replay = Replay::open(Path::new(field(case, "recording")?))?;
    replay.check_controllers(true)?;
    let n = replay.remaining_frames();
    if !(1..=MAX_FRAMES).contains(&n)
        || Some(n) != case["frames"].as_u64()
        || blake3::Hash::from(replay.checksum()).to_hex().as_str()
            != field(case, "recording_checksum")?
        || blake3::Hash::from(replay.content()).to_hex().as_str() != field(case, "content_id")?
    {
        return Err("recording differs from frozen lock".into());
    }
    replay.check_content(content_id(Some(fs::File::open(disc)?))?)?;
    (0..n).map(|_| Ok(Frame(replay.read_frame()?))).collect()
}

pub(super) fn selection(
    input: &mut impl BufRead,
    options: &Options,
) -> Result<serde_json::Value, CoreError> {
    let mut line = Vec::new();
    input.take(256 * 1024).read_until(b'\n', &mut line)?;
    if line.pop() != Some(b'\n') {
        return Err("expected one bounded workload line".into());
    }
    let data: serde_json::Value = serde_json::from_slice(&line)?;
    let cases = data["cases"].as_array().ok_or("expected cases")?;
    if data["project"] != env!("CARGO_PKG_NAME")
        || cases.is_empty()
        || (options.mode == "sample" && cases.len() != 1)
    {
        return Err("unexpected project or case selection".into());
    }
    let mut remaining = MAX_FRAMES;
    for case in cases {
        let n = case["frames"].as_u64().ok_or("missing frame count")?;
        remaining = remaining.checked_sub(n).ok_or("frame budget exceeded")?;
        options.window(n as usize)?;
    }
    Ok(data)
}
