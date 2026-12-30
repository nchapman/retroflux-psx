//! Per-frame boot counters. Set PSX_CHD and PSX_BIOS and run with --features profile.
#[cfg(feature = "profile")]
mod common;

#[cfg(feature = "profile")]
fn main() -> Result<(), retroflux_sdk::CoreError> {
    use native_retroflux_psx::{Core, profile};
    use retroflux_sdk::Step;
    use retroflux_test_host::TestHost;

    let mut host = common::with_load(|load| TestHost::<Core>::load_counting(load))?;
    profile::take();
    for frame in 1..=common::FRAMES {
        if host.run_frames(1)? != Step::Continue {
            return Err("shutdown during boot".into());
        }
        let counts = std::collections::BTreeMap::from(profile::take());
        println!(
            "{}",
            serde_json::json!({ "frame": frame, "counts": counts })
        );
    }
    Ok(())
}

#[cfg(not(feature = "profile"))]
fn main() -> Result<(), retroflux_sdk::CoreError> {
    Err("run with --features profile to collect boot counters".into())
}
