//! Boot throughput (no pad input). Set PSX_CHD and PSX_BIOS before running.
mod common;

use native_retroflux_psx::Core;
use retroflux_sdk::CoreError;
use retroflux_test_host::bench::{self, Inputs};

fn main() -> Result<(), CoreError> {
    let inputs = Inputs::Synthetic {
        warmup: 0,
        frames: common::FRAMES,
    };
    common::with_load(|load| bench::run::<Core>("psx/boot", load, inputs))?.print()
}
