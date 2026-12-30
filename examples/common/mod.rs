use retroflux_sdk::{CoreError, Load};
use std::path::PathBuf;

pub const FRAMES: usize = 120;

pub fn with_load<T>(run: impl FnOnce(Load<'_>) -> Result<T, CoreError>) -> Result<T, CoreError> {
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
    run(Load::path(&path)
        .options(&options)
        .firmware(&[(name, &bios)]))
}
