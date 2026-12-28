use native_retroflux_psx::Core;
use retroflux_sdk::{CoreError, NativeSession};
use retroflux_test_host::{AudioCount, LatestAv, TestHost, VideoCount};
use std::path::PathBuf;

pub const FRAMES: usize = 120;

pub fn load() -> Result<NativeSession<Core>, CoreError> {
    if std::env::args_os().len() != 1 {
        return Err("expected no arguments; set PSX_CHD and PSX_BIOS".into());
    }
    let path = PathBuf::from(std::env::var_os("PSX_CHD").ok_or("set PSX_CHD to a US disc image")?)
        .canonicalize()?;
    let firmware =
        PathBuf::from(std::env::var_os("PSX_BIOS").ok_or("set PSX_BIOS to scph5501.bin")?);
    let name = firmware
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("invalid firmware filename")?;
    let bios = std::fs::read(&firmware)?;
    // Digests only agree between revisions with exact timing.
    let options = [("retroflux_psx_cpu", "interpreter")];
    NativeSession::load_path(&path, &options, &[(name, &bios)])
}

pub fn counting_host() -> Result<TestHost<Core, VideoCount, AudioCount, LatestAv>, CoreError> {
    Ok(TestHost::from_session(
        load()?,
        VideoCount::default(),
        AudioCount::default(),
        LatestAv::default(),
    ))
}
