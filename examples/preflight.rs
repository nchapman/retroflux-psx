//! Diagnose a frontend load without running a frame or reading any saves.
use native_retroflux_psx::{Core, bus::BIOS_NAME};
use retroflux_sdk::{CoreError, Emulator, Load};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::ExitCode;

fn check(disc: &Path, system: &Path) -> Result<(), CoreError> {
    let bios = system.join(BIOS_NAME);
    let hint =
        "place the unmodified US BIOS scph5501.bin (512 KiB) directly in the system directory";
    let metadata = bios
        .symlink_metadata()
        .map_err(|e| format!("{hint}: {e}"))?;
    if !metadata.is_file()
        || !fs::read_dir(system)?.any(|entry| entry.is_ok_and(|e| e.file_name() == BIOS_NAME))
    {
        return Err(format!("{hint}; use the exact lowercase filename and no symlink").into());
    }
    let size = Core::FIRMWARE[0].size as u64;
    if metadata.len() != size {
        return Err(format!("{hint}; expected {size} bytes, got {}", metadata.len()).into());
    }
    let mut bytes = Vec::new();
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    let file = options
        .open(bios)
        .map_err(|e| format!("cannot open {BIOS_NAME}: {e}"))?;
    if !file.metadata()?.is_file() {
        return Err(hint.into());
    }
    file.take(size + 1).read_to_end(&mut bytes)?;
    if Some(*blake3::hash(&bytes).as_bytes()) != Core::FIRMWARE[0].blake3 {
        return Err(format!("{BIOS_NAME}: BLAKE3 mismatch; {hint}").into());
    }
    let disc = std::path::absolute(disc)?;
    Load::path(&disc)
        .firmware(&[(BIOS_NAME, &bytes)])
        .build::<Core>()
        .map_err(|e| {
            format!(
                "{e}. Select a readable {} file (choose the CUE for multiple tracks)",
                Core::INFO.extensions.join("/")
            )
        })?;
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [disc, system] = args.as_slice() else {
        eprintln!("usage: preflight DISC SYSTEM_DIRECTORY");
        return ExitCode::FAILURE;
    };
    match check(Path::new(disc), Path::new(system)) {
        Ok(()) => {
            println!("BIOS and disc loaded; no frames executed");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("PlayStation load failed: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_firmware_preflight_names_the_fix_before_disc_access() {
        let dir = tempfile::tempdir().unwrap();
        let system = dir.path();
        let disc = system.join("missing.cue");
        let error = || check(&disc, system).unwrap_err().to_string();
        assert!(error().contains(BIOS_NAME));
        fs::write(system.join(BIOS_NAME), [0; 32]).unwrap();
        assert!(error().contains("expected 524288 bytes, got 32"));
        fs::write(system.join(BIOS_NAME), vec![0; 524288]).unwrap();
        assert!(error().contains("BLAKE3 mismatch"));
    }
}
