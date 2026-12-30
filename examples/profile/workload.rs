//! PSX boot policy for private Lab workload v2 exports.
use super::*;
use retroflux_test_host::workload::{CheckedContent, Limits, Route, read_checked};
use std::path::PathBuf;

const LIMITS: Limits = Limits {
    max_json: 256 * 1024 - 1,
    max_file: 1024 * 1024 * 1024, // PSX CHD container limit
    max_content: 0,               // path-backed discs only
    max_frames: 500_000,
};

pub(super) const BIOS: &str = "scph5501.bin";

pub(super) struct Boot {
    pub disc: PathBuf,
    pub bios: Vec<u8>,
    pub script: Vec<Frame>,
}

pub(super) fn load(case: &Route) -> Result<Boot, CoreError> {
    let (mut checked, script) =
        case.load_checked(|_, _, _| Err(io::Error::other("expected a standalone CHD")))?;
    let CheckedContent::Chd(disc) = checked.content else {
        return Err("expected a standalone CHD".into());
    };
    if !checked.single_pad || checked.firmware.len() != 1 {
        return Err("expected a single-pad replay with one BIOS".into());
    }
    // The host checks the pin; the core additionally requires the stock US digest.
    let bios = checked.firmware.remove(BIOS).ok_or("missing US BIOS")?;
    Ok(Boot { disc, bios, script })
}

pub(super) fn selection(
    input: &mut impl BufRead,
    options: &Options,
) -> Result<Vec<Route>, CoreError> {
    let line = worker::workload_line(input, LIMITS.max_json)?;
    let cases = read_checked(line.as_slice(), env!("CARGO_PKG_NAME"), LIMITS, |case| {
        // with_cpu applies this default unless the experiment overrides it.
        case.candidate_options == ["retroflux_psx_cpu=interpreter"]
    })?;
    if matches!(options.mode.as_str(), "sample" | "picture") && cases.len() != 1 {
        return Err("expected exactly one case".into());
    }
    for case in &cases {
        if !matches!(case.suite.as_str(), "ntsc" | "ntsc-wipeout")
            || case.group != "acceptance"
            || case.mode != "ntsc"
        {
            return Err("expected a stock NTSC acceptance suite".into());
        }
        options.window(case.frames.try_into()?)?;
    }
    Ok(cases)
}
