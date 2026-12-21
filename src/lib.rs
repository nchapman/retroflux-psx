//! Native SDK adapter for the NTSC-U PlayStation.
#![forbid(unsafe_code)]

pub mod bus;
pub mod cd;
mod controller;
pub mod cpu;
pub mod dma;
pub mod frontio;
pub mod gpu;
pub mod gte;
pub mod mdec;
pub mod media;
#[cfg(feature = "profile")]
pub mod profile;
pub mod spu;
pub mod system;
pub mod timers;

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
    // UI state only. Restoring a checkpoint changes the drive, not the menu.
    disc_setting: Option<u8>,
    disc_notice: Option<&'static str>,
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

    /// One-based image number, or `None` while the tray is open.
    pub fn inserted_disc(&self) -> Option<u8> {
        (!self.system.tray_open()).then(|| self.system.disc_number())
    }
}

const PAD1: &str = "retroflux_psx_pad1";
const PAD2: &str = "retroflux_psx_pad2";
const CARD2: &str = "retroflux_psx_card2";
const DISC: &str = "retroflux_psx_disc";

fn disc_setting(value: &str) -> Result<Option<u8>, CoreError> {
    match value {
        "open" => Ok(None),
        _ => match value.parse() {
            Ok(number @ 1..=8) => Ok(Some(number)),
            _ => Err("expected open or an M3U disc number from 1 to 8".into()),
        },
    }
}

fn socket2(options: &[(&str, &str)]) -> frontio::Socket2 {
    frontio::Socket2 {
        pad: options.contains(&(PAD2, "enabled")) || options.contains(&(PAD2, "dualshock")),
        card: options.contains(&(CARD2, "enabled")),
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
        CoreOption {
            key: DISC,
            description: "M3U disc (open tray before changing)",
            default: "1",
            values: &["1", "open", "2", "3", "4", "5", "6", "7", "8"],
        },
    ];
    const STARTUP_ONLY_OPTIONS: &'static [&'static str] = &[PAD1, PAD2, CARD2];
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
        self.disc_notice = None;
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
        let disc_setting = disc_setting(setting)?;
        let mut disc_notice = None;
        if let Some(number) = disc_setting {
            system.boot_disc(number);
            if system.disc_count() > 1 && system.disc_number() != number {
                disc_notice = Some("Disc not in this playlist. Starting with disc 1.");
            }
        } else if system.disc_count() > 1 {
            system.change_disc(None)?;
        }
        system
            .controllers()
            .configure_dualshock([PAD1, PAD2].map(|key| options.contains(&(key, "dualshock"))));
        Ok(Self {
            system,
            av: mode(320, 240, 2560, true),
            disc_setting,
            disc_notice,
        })
    }

    fn set_option(&mut self, key: &str, value: &str) -> Result<(), CoreError> {
        if key != DISC {
            return Err("unknown or startup-only PlayStation option".into());
        }
        let setting = disc_setting(value)?;
        // The export repeats all settings on unrelated menu updates. A stale
        // frontend value must not undo the tray restored by a save state.
        if setting != self.disc_setting {
            self.disc_setting = setting;
            // An out-of-range selection is recoverable. Returning an error from
            // a live option would terminate the SDK session and lose progress.
            self.disc_notice = self.system.change_disc(setting).err();
        }
        Ok(())
    }

    fn av_info(&self) -> AvInfo {
        self.av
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
        if let Some(message) = self.disc_notice.take() {
            frame.message(message, 180);
        }
        // The frontend may restore or edit its stable battery buffer between calls.
        frame.copy_save_ram_into(self.system.card_mut())?;
        #[cfg(feature = "profile")]
        let start = self.system.cpu().cycles();
        // Beetle applies the previous frame's timing at retro_run entry,
        // but the crop window follows this frame's display writes.
        let (_, interlaced) = self.system.display_timing();
        let pads = controller::sample(self.system.controllers(), frame);
        self.system.run_pads(pads)?;
        controller::feedback(self.system.controllers(), frame);
        frame.copy_save_ram_from(self.system.card())?;
        let (pixels, width, height) = self.system.frame();
        let (clocks, _) = self.system.display_timing();
        let next = mode(width.try_into()?, height.try_into()?, clocks, interlaced);
        if next != self.av {
            if !frame.configure(next) {
                return Err("host rejected PlayStation display mode".into());
            }
            self.av = next;
        }
        frame.present_xrgb8888(pixels, next.geometry.width, next.geometry.height, width)?;
        frame.write_audio_pairs(self.system.audio())?;
        #[cfg(feature = "profile")]
        profile::record(
            self.system.cpu().cycles() - start,
            self.system.audio().len(),
        );
        Ok(Step::Continue)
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
