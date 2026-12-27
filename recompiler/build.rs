//! Names the hosts that we can generate code for, in one place.

use std::env::var;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rustc-check-cfg=cfg(generates)");
    let arch = var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let os = var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target = var("TARGET").unwrap_or_default();
    let is_v7 = target.starts_with("armv7") || target.starts_with("thumbv7");
    // iOS does not let applications generate code.
    let generates = match arch.as_str() {
        "aarch64" => matches!(os.as_str(), "linux" | "android" | "macos"),
        "x86_64" => matches!(os.as_str(), "linux" | "android" | "macos" | "windows"),
        // We need instructions that came with version 7.
        "arm" => is_v7 && matches!(os.as_str(), "linux" | "android"),
        _ => false,
    };
    if generates {
        println!("cargo::rustc-cfg=generates");
    }
}
