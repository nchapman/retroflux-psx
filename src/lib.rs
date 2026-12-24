//! Native SDK adapter for the NTSC-U PlayStation.
#![forbid(unsafe_code)]

pub mod bus;
pub mod cd;
mod controller;
pub mod cpu;
mod disc_menu;
pub mod dma;
pub mod frontio;
pub mod gpu;
pub mod gte;
pub mod mdec;
pub mod media;
pub mod precision;
#[cfg(feature = "profile")]
pub mod profile;
pub mod spu;
pub mod system;
pub mod timers;

/// SPU and CD arithmetic already applies each stage's fixed-point shifts.
#[inline]
fn saturate_pcm(value: i32) -> i16 {
    retroflux_dsp::floor_pcm::<0>(value)
}

/// Earliest device countdown. Map disabled counters (zero) to the largest
/// value before taking the minimum; overflow on restoration means all are off.
#[inline]
fn earliest_countdown(a: u32, b: u32, c: u32) -> Option<u32> {
    a.wrapping_sub(1)
        .min(b.wrapping_sub(1))
        .min(c.wrapping_sub(1))
        .checked_add(1)
}

use bus::BIOS_NAME;
use controller::TOGGLE_OPTIONS;
use retroflux_sdk::{
    AvInfo, Button, Content, CoreError, CoreInfo, CoreOption, Emulator, Firmware,
    FirmwareRequirement, FrameContext, Geometry, InputDescriptor, Joypad, PathContent, Step,
};
use system::System;

// Beetle PSX input.c (see NOTICE-Beetle): descriptor order is the active-high
// serial pad bitmap. Port two is optional for playtesting.
const fn button(button: Button, description: &'static str) -> InputDescriptor {
    InputDescriptor {
        port: 0,
        control: button.control(),
        description,
    }
}

const PAD: [InputDescriptor; 16] = [
    button(Button::Select, "Select"),
    button(Button::L3, "L3"),
    button(Button::R3, "R3"),
    button(Button::Start, "Start"),
    button(Button::Up, "Up"),
    button(Button::Right, "Right"),
    button(Button::Down, "Down"),
    button(Button::Left, "Left"),
    button(Button::L2, "L2"),
    button(Button::R2, "R2"),
    button(Button::L, "L1"),
    button(Button::R, "R1"),
    button(Button::X, "Triangle"),
    button(Button::A, "Circle"),
    button(Button::B, "Cross"),
    button(Button::Y, "Square"),
];

// Enumerate both physical sockets so a frontend can explicitly disconnect P2.
const PORTS: [InputDescriptor; 40] = {
    let mut ports = [PAD[0]; 40];
    let mut i = 0;
    while i < ports.len() {
        let control = i % 20;
        ports[i] = if control < PAD.len() {
            PAD[control]
        } else {
            controller::STICKS[control - PAD.len()]
        };
        ports[i].port = (i / 20) as u32;
        i += 1;
    }
    ports
};

fn buttons(pad: Joypad) -> u16 {
    let mut bits = 0;
    for (bit, input) in PAD.iter().enumerate() {
        if pad.0 & (1 << input.control.id) != 0 {
            bits |= 1 << bit;
        }
    }
    bits
}

// rhi/rhi_intf.c: the corrected aspect starts as float, then rounds back
// to float after each double-precision scale. Smart crop only shortens 240p.
fn mode(width: u32, height: u32, clocks: u32, interlaced: bool) -> AvInfo {
    let horizontal = (f64::from(4.0_f32 / 3.0) * (f64::from(clocks) / 2800.0)) as f32;
    let aspect = f64::from(horizontal) * (240.0 / f64::from(height.min(240)));
    AvInfo {
        geometry: Geometry {
            width,
            height,
            aspect_ratio: Some(aspect as f32),
        },
        // Beetle starts in NTSC interlaced timing, not 60000/1001.
        frames_per_second: if interlaced { 59.940 } else { 59.826 },
        sample_rate_hz: 44_100.0,
    }
}

/// One mounted set and console, shared by the native SDK and libretro export.
pub struct Core {
    system: System,
    av: AvInfo,
    disc_menu: disc_menu::Menu,
}

impl Core {
    /// Returns the mounted set identity used by snapshots and suitable for
    /// keying host saves. Keep different card layouts separate. An M3U binds
    /// every image in playlist order, independent of which disc is inserted.
    /// A single image keeps its original identity.
    ///
    /// For CUE media this covers the sheet and every referenced sibling BIN.
    /// The SDK recording ID covers only the selected file; use it for recordings
    /// rather than substituting this disc identity.
    pub fn disc_id(&self) -> [u8; 32] {
        self.system.disc_id()
    }

    /// Number of images available without reloading the console.
    pub fn disc_count(&self) -> usize {
        self.system.disc_count()
    }

    fn present(&mut self, frame: &mut FrameContext<'_>, interlaced: bool) -> Result<(), CoreError> {
        frame.copy_save_ram_from(self.system.card())?;
        let (_, _, native_height) = self.system.frame();
        let (pixels, width, height) = self.system.enhanced_frame();
        let (clocks, _) = self.system.display_timing();
        let mut next = mode(
            width.try_into()?,
            native_height.try_into()?,
            clocks,
            interlaced,
        );
        next.geometry.height = height.try_into()?;
        if next != self.av {
            if !frame.configure(next) {
                return Err("host rejected PlayStation display mode".into());
            }
            self.av = next;
        }
        frame.present_xrgb8888(pixels, next.geometry.width, next.geometry.height, width)
    }
}

const PAD1: &str = "retroflux_psx_pad1";
const PAD2: &str = "retroflux_psx_pad2";
const CARD2: &str = "retroflux_psx_card2";
const RESOLUTION: &str = "retroflux_psx_internal_resolution";
const GEOMETRY: &str = "retroflux_psx_geometry_correction";
const DEINTERLACING: &str = "retroflux_psx_deinterlacing";
#[cfg(feature = "hardware")]
const RENDERER: &str = "retroflux_psx_renderer";
const DISC: &str = "retroflux_psx_disc";

fn socket2(options: &[(&str, &str)]) -> frontio::Socket2 {
    frontio::Socket2 {
        pad: options.contains(&(PAD2, "enabled")) || options.contains(&(PAD2, "dualshock")),
        card: options.contains(&(CARD2, "enabled")),
    }
}

fn enhancements(options: &[(&str, &str)]) -> gpu::Settings {
    let chosen = |key: &str, values: &[&str]| {
        values
            .iter()
            .position(|value| options.contains(&(key, value)))
    };
    #[cfg(feature = "hardware")]
    let hardware = options.contains(&(RENDERER, "hardware"));
    #[cfg(not(feature = "hardware"))]
    let hardware = false;
    let mut shift = chosen(RESOLUTION, &["2x", "4x", "8x"]).map_or(0, |i| i as u32 + 1);
    if !hardware && shift > gpu::MAX_SOFTWARE_SHIFT {
        eprintln!("PSX: drawing at 4x, because 8x needs the hardware renderer");
        shift = gpu::MAX_SOFTWARE_SHIFT;
    }
    gpu::Settings {
        shift,
        geometry: match chosen(GEOMETRY, &["vertices", "textures"]) {
            Some(0) => gpu::Geometry::Precise,
            Some(_) => gpu::Geometry::Perspective,
            None => gpu::Geometry::Console,
        },
        hardware,
        deinterlace: options.contains(&(DEINTERLACING, "enabled")),
    }
}

impl Emulator for Core {
    const OPTIONS: &'static [CoreOption] = &[
        CoreOption {
            key: PAD1,
            description: "Controller 1 (reload required)",
            default: "digital",
            values: &["digital", "dualshock"],
        },
        CoreOption {
            key: PAD2,
            description: "Controller 2 (enabled = digital, reload required)",
            default: "disabled",
            values: &["disabled", "enabled", "dualshock"],
        },
        CoreOption {
            key: CARD2,
            description: "Memory card 2 (use separate 256 KiB save, reload required)",
            default: "disabled",
            values: &["disabled", "enabled"],
        },
        TOGGLE_OPTIONS[0],
        TOGGLE_OPTIONS[1],
        TOGGLE_OPTIONS[2],
        CoreOption {
            key: RESOLUTION,
            description: "Internal resolution (more demanding, reload required)",
            default: "1x",
            values: if cfg!(feature = "hardware") {
                &["1x", "2x", "4x", "8x"]
            } else {
                &["1x", "2x", "4x"]
            },
        },
        #[cfg(feature = "hardware")]
        CoreOption {
            key: RENDERER,
            description: "Renderer of enhanced pictures (reload required)",
            default: "software",
            values: &["software", "hardware"],
        },
        CoreOption {
            key: GEOMETRY,
            description: "Geometry correction (textures includes vertices, reload required)",
            default: "disabled",
            values: &["disabled", "vertices", "textures"],
        },
        CoreOption {
            key: DEINTERLACING,
            description: "Deinterlace enhanced pictures (reload required)",
            default: "enabled",
            values: &["enabled", "disabled"],
        },
        CoreOption {
            key: DISC,
            description: "Disc command (open tray before changing)",
            default: "1",
            values: &[
                "1", "open", "2", "3", "4", "5", "6", "7", "8", "empty", "status",
            ],
        },
    ];
    const STARTUP_ONLY_OPTIONS: &'static [&'static str] = &[
        PAD1,
        PAD2,
        CARD2,
        RESOLUTION,
        #[cfg(feature = "hardware")]
        RENDERER,
        GEOMETRY,
        DEINTERLACING,
        TOGGLE_OPTIONS[0].key,
        TOGGLE_OPTIONS[1].key,
        TOGGLE_OPTIONS[2].key,
    ];
    const ATOMIC_RESTORE: bool = true;
    const INFO: CoreInfo = CoreInfo {
        name: env!("CARGO_PKG_NAME"),
        version: env!("CARGO_PKG_VERSION"),
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        extensions: &["chd", "cue", "bin", "m3u"],
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        extensions: &["chd", "bin"],
        supports_no_content: false,
    };
    const NEED_FULLPATH: bool = true;
    const FIRMWARE: &'static [FirmwareRequirement] = &[FirmwareRequirement {
        name: BIOS_NAME,
        size: 512 * 1024,
        required: true,
    }];
    const FIRMWARE_BLAKE3: &'static [(&'static str, [u8; 32])] = &[(
        BIOS_NAME,
        [
            0x94, 0xa8, 0x0b, 0x1c, 0xd8, 0x5a, 0xee, 0x38, 0xcf, 0xbe, 0xa0, 0x69, 0xf5, 0x59,
            0x1c, 0xbf, 0x65, 0xb0, 0x93, 0x74, 0xc0, 0x07, 0x5d, 0x35, 0xdb, 0xc4, 0x95, 0x80,
            0xc0, 0x1a, 0x18, 0x05,
        ],
    )];
    const INPUT_DESCRIPTORS: &'static [InputDescriptor] = &PORTS;
    const SAVE_RAM_BYTES: usize = frontio::CARD_SIZE;
    const STATE_BYTES: usize = System::STATE_BYTES;

    fn serialize(&self, bytes: &mut [u8]) -> Result<(), CoreError> {
        Ok(self.system.serialize(bytes)?)
    }

    fn unserialize(&mut self, bytes: &[u8]) -> Result<(), CoreError> {
        // The SDK keeps its negotiated mode until the next frame callback.
        // The restored GPU, not the discarded future, supplies that frame's mode.
        self.system.unserialize(bytes)?;
        self.disc_menu.restored(&self.system);
        Ok(())
    }

    fn load(_: Content<'_>) -> Result<Self, CoreError> {
        Err("select a full-path .chd, .cue or .m3u (macOS/Linux) or single-track .bin and supply scph5501.bin (US, 512 KiB) in the system directory".into())
    }

    fn load_path(
        content: PathContent,
        options: &[(&str, &str)],
        firmware: Firmware<'_>,
    ) -> Result<Self, CoreError> {
        let bios = firmware
            .get(BIOS_NAME)
            .ok_or("place scph5501.bin (US, 512 KiB) in the system directory")?;
        let discs =
            media::open_set(content).map_err(|e| format!("cannot mount PlayStation disc: {e}"))?;
        let mut system = System::load_configured(BIOS_NAME, bios, discs, socket2(options))?;
        let setting = options
            .iter()
            .find(|(key, _)| *key == DISC)
            .map_or("1", |(_, v)| *v);
        let disc_menu = disc_menu::Menu::boot(&mut system, setting)?;
        system
            .controllers()
            .configure_dualshock([PAD1, PAD2].map(|key| options.contains(&(key, "dualshock"))));
        controller::configure_toggle(system.controllers(), options);
        system.enhance(enhancements(options));
        Ok(Self {
            system,
            av: mode(320, 240, 2560, true),
            disc_menu,
        })
    }

    fn set_option(&mut self, key: &str, value: &str) -> Result<(), CoreError> {
        if key != DISC {
            return Err("unknown or startup-only PlayStation option".into());
        }
        self.disc_menu.select(&mut self.system, value)
    }

    fn av_info(&self) -> AvInfo {
        self.av
    }

    fn video_scale(&self) -> u32 {
        self.system.video_scale()
    }

    fn system_ram(&self) -> &[u8] {
        self.system.ram()
    }

    fn save_ram_bytes(&self) -> usize {
        self.system.card().len()
    }

    fn init_save_ram(&self, bytes: &mut [u8]) {
        bytes.copy_from_slice(self.system.card());
    }

    fn run_frame(&mut self, frame: &mut FrameContext<'_>) -> Result<Step, CoreError> {
        if let Some(message) = self.disc_menu.notice.take() {
            frame.message(&message, 180);
        }
        // The frontend may restore or edit its stable battery buffer between calls.
        frame.copy_save_ram_into(self.system.card_mut())?;
        #[cfg(feature = "profile")]
        let start = self.system.cpu().cycles();
        // Beetle applies the previous frame's timing at retro_run entry,
        // but the crop window follows this frame's display writes.
        let (_, interlaced) = self.system.display_timing();
        let pads = controller::sample(self.system.controllers(), frame);
        // Beetle publishes the previous input buffer before latching the
        // controllers and running the CPU (libretro.c: retro_run).
        controller::feedback(&self.system, frame);
        self.system.run_pads(pads)?;
        // Consume the completed batch even if the host rejects the display.
        let video = self.present(frame, interlaced);
        #[cfg(feature = "profile")]
        let cycles = self.system.cpu().cycles() - start;
        self.system.drain_audio(|pairs| {
            video?;
            frame.write_audio_pairs(pairs)?;
            #[cfg(feature = "profile")]
            profile::record(cycles, pairs.len());
            Ok(Step::Continue)
        })
    }

    fn reset(&mut self) {
        self.system.reset();
    }
}

#[cfg(feature = "diagnostics")]
impl retroflux_sdk::ObservedEmulator<retroflux_trace::watch::Watch> for Core {
    fn run_observed(
        &mut self,
        frame: &mut FrameContext<'_>,
        watch: &mut retroflux_trace::watch::Watch,
    ) -> Result<Step, CoreError> {
        let target = watch.target();
        if target.region != "system" || target.offset >= self.system.ram().len() as u64 {
            return Err("expected a physical system RAM byte".into());
        }
        watch.begin_frame();
        *self.system.watch() = Some(*watch);
        let result = self.run_frame(frame);
        *watch = self.system.watch().take().ok_or("missing system watch")?;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eightfold_resolution_needs_the_hardware_renderer() {
        let shift = |options: &[(&str, &str)]| enhancements(options).shift;
        assert_eq!(shift(&[(RESOLUTION, "4x")]), 2);
        assert_eq!(shift(&[(RESOLUTION, "8x")]), 2);
        #[cfg(feature = "hardware")]
        assert_eq!(shift(&[(RESOLUTION, "8x"), (RENDERER, "hardware")]), 3);
    }

    #[test]
    fn countdown_ignores_disabled_sources_without_losing_the_longest_delay() {
        for a in [0, 1, 7, u32::MAX] {
            for b in [0, 1, 7, u32::MAX] {
                for c in [0, 1, 7, u32::MAX] {
                    let expected = [a, b, c].into_iter().filter(|&n| n != 0).min();
                    assert_eq!(super::earliest_countdown(a, b, c), expected);
                }
            }
        }
    }

    #[test]
    fn pad_bits_follow_serial_order() {
        for (id, bit) in [14, 15, 0, 3, 4, 6, 7, 5, 13, 12, 10, 11, 8, 9, 1, 2]
            .into_iter()
            .enumerate()
        {
            assert_eq!(buttons(Joypad(1 << id)), 1 << bit);
        }
        assert_eq!(buttons(Joypad(0x0009)), 0x4008);
    }

    #[test]
    fn corrected_aspect_uses_clocks_not_rounded_pixels_or_timing() {
        let mut gpu = gpu::Gpu::default();
        gpu.write(0x1f80_1814, 0x0600_0000 | (3169 << 12) | 608);
        assert_eq!(gpu.crop_clocks(), 2561);
        let av = mode(320, 240, gpu.crop_clocks(), false);
        assert_eq!(av.frames_per_second, 59.826);
        assert_ne!(
            av.geometry.aspect_ratio,
            mode(320, 240, 2560, true).geometry.aspect_ratio
        );
        let boot = mode(640, 236, 2560, true);
        assert_eq!(boot.geometry.aspect_ratio, Some(1.2397095));
        assert_eq!(boot.frames_per_second, 59.940);
    }

    #[test]
    fn smart_crop_corrects_short_progressive_windows_not_woven_fields() {
        let base = mode(320, 240, 2560, true).geometry.aspect_ratio.unwrap();
        assert_eq!(base.to_bits(), 0x3f9c_09c1);
        assert_eq!(mode(640, 472, 2560, true).geometry.aspect_ratio, Some(base));
        assert_eq!(
            mode(320, 224, 2560, false).geometry.aspect_ratio,
            Some((f64::from(base) * (240.0 / 224.0)) as f32)
        );
    }
}
