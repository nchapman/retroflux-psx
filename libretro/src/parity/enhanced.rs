//! Exercise a scaled picture through the real export on its owner thread.
use super::*;
use std::ffi::CStr;

// NUL-terminated so that both adapters read the same choices.
const CHOICES: [(&CStr, &CStr); 2] = [
    (c"retroflux_psx_internal_resolution", c"2x"),
    (c"retroflux_psx_geometry_correction", c"textures"),
];

pub(super) fn value(key: &CStr) -> Option<&'static CStr> {
    CHOICES.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

pub(super) fn options() -> Vec<(&'static str, &'static str)> {
    CHOICES
        .iter()
        .map(|(k, v)| (k.to_str().unwrap(), v.to_str().unwrap()))
        .collect()
}

thread_local! {
    pub(super) static ACTIVE: Cell<bool> = const { Cell::new(false) };
}

/// Both adapters agree on pictures beyond the stock bounds, also after a
/// restore, and leave them behind when the option is off again.
pub(super) fn check(path: &Path, bios: &[u8]) -> Result<(), CoreError> {
    struct Inactive;
    impl Drop for Inactive {
        fn drop(&mut self) {
            ACTIVE.set(false);
        }
    }
    let inactive = Inactive;
    ACTIVE.set(true);
    let mut host = load(path, bios)?;
    let mut frame = 1;
    let scaled = loop {
        let point = step(&mut host, frame)?;
        let (width, height, _) = point.output.raster;
        if width > 700 && height > 576 {
            break point;
        }
        frame += 1;
        assert!(frame <= 300, "the BIOS never exceeded the stock bounds");
    };
    let next = step(&mut host, frame + 1)?;
    host.restore_state(&scaled.export)?;
    PAD.set(scaled.pad);
    // SAFETY: the state buffer is owned and disjoint from the export.
    unsafe {
        assert!(retro_unserialize(
            scaled.native.as_ptr().cast(),
            scaled.native.len()
        ));
    }
    let again = step(&mut host, frame + 1)?;
    assert!(again.native == next.native);
    assert_eq!(again.output.raster, next.output.raster);
    assert!(again.output.audio == next.output.audio);
    // SAFETY: all snapshots and callback data have been copied.
    unsafe { retro_unload_game() };
    drop(inactive);

    let mut host = load(path, bios)?;
    capture(&mut host)?;
    // SAFETY: as above.
    unsafe { retro_unload_game() };
    Ok(())
}
