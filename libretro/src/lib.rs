//! The only provider of libretro symbols in this library.

use retroflux_libretro_export::{VideoGeometry, export_core};

// Beetle PSX libretro_options.h: nominal geometry is independent of scanout.
export_core!(
    native_core::Core,
    Xrgb8888,
    geometry = VideoGeometry::bounded(700, 576)
        .with_base_width(320)
        .with_base_height(240)
);

#[cfg(test)]
mod parity;
