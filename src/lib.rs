//! Native SDK adapter for the NTSC-U PlayStation.
#![cfg_attr(
    not(any(feature = "hardware", target_arch = "aarch64")),
    forbid(unsafe_code)
)]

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
mod patch;
pub mod precision;
#[cfg(feature = "profile")]
pub mod profile;
pub mod spu;
pub mod system;
pub mod timers;
mod widescreen;
#[cfg(feature = "timing-controls")]
use system::timing;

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
#[cfg(feature = "hardware")]
use retroflux_graphics::{gles::GlesContext, vulkan::VkContext};
use retroflux_sdk::{
    AvInfo, Button, CoreError, CoreInfo, CoreOption, DiscControl, DiscDrive, Emulator,
    FirmwareRequirement, FrameContext, Geometry, InputDescriptor, Joypad, JoypadPort, LoadConfig,
    LoadContent, PixelFormat, Step, Video,
};
#[cfg(feature = "hardware")]
use retroflux_sdk::{Output, RendererAccess, Renderers};
use system::System;
use widescreen::Widescreen;

// Beetle PSX input.c (see NOTICE-Beetle): descriptor order is the active-high
// serial pad bitmap. Port two is optional for playtesting.
const PAD: [InputDescriptor; 16] = [
    InputDescriptor::button(0, Button::Select, "Select"),
    InputDescriptor::button(0, Button::L3, "L3"),
    InputDescriptor::button(0, Button::R3, "R3"),
    InputDescriptor::button(0, Button::Start, "Start"),
    InputDescriptor::button(0, Button::Up, "Up"),
    InputDescriptor::button(0, Button::Right, "Right"),
    InputDescriptor::button(0, Button::Down, "Down"),
    InputDescriptor::button(0, Button::Left, "Left"),
    InputDescriptor::button(0, Button::L2, "L2"),
    InputDescriptor::button(0, Button::R2, "R2"),
    InputDescriptor::button(0, Button::L, "L1"),
    InputDescriptor::button(0, Button::R, "R1"),
    InputDescriptor::button(0, Button::X, "Triangle"),
    InputDescriptor::button(0, Button::A, "Circle"),
    InputDescriptor::button(0, Button::B, "Cross"),
    InputDescriptor::button(0, Button::Y, "Square"),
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
fn mode(width: u32, height: u32, clocks: u32, interlaced: bool, wide: Option<f32>) -> AvInfo {
    let horizontal = (f64::from(4.0_f32 / 3.0) * (f64::from(clocks) / 2800.0)) as f32;
    let aspect = f64::from(horizontal) * (240.0 / f64::from(height.min(240)));
    AvInfo {
        geometry: Geometry {
            width,
            height,
            // As in Beetle, a wider shape is that of the picture as it is.
            aspect_ratio: Some(wide.unwrap_or(aspect as f32)),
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
    /// What to tell a player who wants the recompiler and cannot have it.
    cpu_notice: Option<&'static str>,
    /// What the player knows of a picture that is less than they chose.
    told: Option<&'static str>,
}

impl Core {
    /// Returns the mounted set identity used by snapshots and suitable for
    /// keying host saves. Keep different card layouts separate. An M3U binds
    /// every image in playlist order, independent of which disc is inserted.
    /// A single image keeps its own identity.
    ///
    /// This covers the size and samples of a large image, not all of it. For CUE
    /// media it covers the sheet and every referenced sibling BIN in that way.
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
        self.draw(frame)?;
        if self.configure(frame, interlaced)? {
            // The host may have replaced its GPU, and that may draw at
            // another scale.
            self.draw(frame)?;
            self.configure(frame, interlaced)?;
        }
        #[cfg(feature = "hardware")]
        if frame.output() == Output::Hardware {
            return frame.render(&DISPLAY, self.system.gpu());
        }
        match self.system.picture() {
            gpu::Picture::Pixels(pixels, width, height, stride) => {
                frame.present_xrgb8888(pixels, width.try_into()?, height.try_into()?, stride)
            }
            #[cfg(feature = "hardware")]
            gpu::Picture::Hardware(_) => Err("the picture is on a GPU that is gone".into()),
        }
    }

    /// Hand the host's GPU, if we use one, everything up to this picture. Tell
    /// the player if it turns out to be unable to.
    fn draw(&mut self, frame: &mut FrameContext<'_>) -> Result<(), CoreError> {
        #[cfg(feature = "hardware")]
        if frame.output() == Output::Hardware {
            frame.with_renderer(&DISPLAY, |mut access| {
                let gpu = self.system.gpu_mut();
                with_drawer(&mut access, |renderer| gpu.draw_on(renderer))?
            })?;
        }
        if let Some(notice) = self.gpu_notice() {
            frame.message(notice, 300);
        }
        if let Some(notice) = self.cpu_notice.take() {
            frame.message(notice, 300);
        }
        Ok(())
    }

    /// Announce the picture's size and rate. Returns whether they are new.
    fn configure(
        &mut self,
        frame: &mut FrameContext<'_>,
        interlaced: bool,
    ) -> Result<bool, CoreError> {
        let native_height = self.system.gpu().frame_height();
        let (width, height) = match self.system.picture() {
            gpu::Picture::Pixels(_, width, height, _) => (width, height),
            #[cfg(feature = "hardware")]
            gpu::Picture::Hardware(shot) => (shot.width, shot.height),
        };
        let (clocks, _) = self.system.display_timing();
        let mut next = mode(
            width.try_into()?,
            native_height.try_into()?,
            clocks,
            interlaced,
            self.system.wide_aspect(),
        );
        next.geometry.height = height.try_into()?;
        if next == self.av {
            return Ok(false);
        }
        if !frame.configure(next) {
            return Err("host rejected PlayStation display mode".into());
        }
        self.av = next;
        Ok(true)
    }

    /// What to tell a player, once, whose choices have not worked out: the
    /// frontend has no GPU for us, it cannot do this, or software cannot.
    fn gpu_notice(&mut self) -> Option<&'static str> {
        let gpu = self.system.gpu();
        let notice = if !gpu.wants_hardware() {
            gpu.reduced()
                .then_some("8x needs the GPU: drawing at 4x in software")
        } else if !gpu.has_hardware() {
            Some("No usable GPU: drawing in software, up to 4x")
        } else if gpu.reduced() {
            Some("This GPU cannot draw at 8x: drawing at 4x")
        } else {
            None
        };
        let news = notice.filter(|_| notice != self.told);
        self.told = notice;
        news
    }
}

/// Returns what to tell a player who wants the recompiler and cannot have it.
fn choose_cpu(system: &mut System, options: &[(&str, &str)]) -> Option<&'static str> {
    let wanted = options.contains(&(CPU, "recompiler"));
    // The option says already that geometry correction is without it.
    let missing = system.recompile(wanted) != wanted && !system.follows_vertices();
    missing.then_some("This device does not allow the recompiler: running slower without it")
}

/// Lend the frontend's renderer, whichever API it uses.
#[cfg(feature = "hardware")]
fn with_drawer<T>(
    access: &mut RendererAccess<'_, gpu::Gpu>,
    visit: impl FnOnce(&mut dyn gpu::Drawer) -> T,
) -> Result<T, CoreError> {
    if let Some(mut vulkan) = access.get::<VkContext, gpu::Vulkan>() {
        Ok(visit(&mut vulkan))
    } else if let Some(mut gles) = access.get::<GlesContext, gpu::Gles>() {
        Ok(visit(&mut gles))
    } else {
        Err("expected the PlayStation's renderer".into())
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
const CPU: &str = "retroflux_psx_cpu";
const DISC: &str = "retroflux_psx_disc";
const FAST_IO: &str = "retroflux_psx_fast_io";
const DRAW_DISTANCE: &str = "retroflux_psx_draw_distance";

fn socket2(options: &[(&str, &str)]) -> frontio::Socket2 {
    frontio::Socket2 {
        pad: options.contains(&(PAD2, "enabled")) || options.contains(&(PAD2, "dualshock")),
        card: options.contains(&(CARD2, "enabled")),
    }
}

fn features(options: &[(&str, &str)]) -> Vec<patch::Feature> {
    let features = [
        (FAST_IO, patch::Feature::FastIo),
        (DRAW_DISTANCE, patch::Feature::DrawDistance),
    ];
    features
        .into_iter()
        .filter(|(key, _)| options.contains(&(key, "enabled")))
        .map(|(_, feature)| feature)
        .collect()
}

fn enhancements(options: &[(&str, &str)]) -> gpu::Settings {
    let chosen = |key: &str, values: &[&str]| {
        values
            .iter()
            .position(|value| options.contains(&(key, value)))
    };
    #[cfg(feature = "hardware")]
    let hardware = options.contains(&(RENDERER, "auto"));
    #[cfg(not(feature = "hardware"))]
    let hardware = false;
    let shift = chosen(RESOLUTION, &["2x", "4x", "8x"]).map_or(0, |i| i as u32 + 1);
    let limited = !hardware && shift > gpu::MAX_SOFTWARE_SHIFT;
    gpu::Settings {
        shift: if limited {
            gpu::MAX_SOFTWARE_SHIFT
        } else {
            shift
        },
        limited,
        geometry: match chosen(GEOMETRY, &["vertices", "textures"]) {
            Some(0) => gpu::Geometry::Precise,
            Some(_) => gpu::Geometry::Perspective,
            None => gpu::Geometry::Console,
        },
        hardware,
        deinterlace: options.contains(&(DEINTERLACING, "enabled")),
    }
}

// The SDK ranks these by what the frontend prefers. This order breaks ties.
#[cfg(feature = "hardware")]
const DISPLAY: Renderers<gpu::Gpu> = Renderers::new()
    .with::<GlesContext, gpu::Gles>()
    .with::<VkContext, gpu::Vulkan>()
    .or_pixels(PixelFormat::Xrgb8888);

impl Emulator for Core {
    #[cfg(not(feature = "hardware"))]
    const VIDEO: Video = Video::software(PixelFormat::Xrgb8888);
    #[cfg(feature = "hardware")]
    const VIDEO: Video = DISPLAY.video();
    const OPTIONS: &'static [CoreOption] = &[
        CoreOption::new(
            PAD1,
            "Controller 1 (reload required)",
            "digital",
            &["digital", "dualshock"],
        )
        .labels(&["Digital", "DualShock"])
        .startup_only(),
        CoreOption::new(
            PAD2,
            "Controller 2 (enabled = digital, reload required)",
            "disabled",
            &["disabled", "enabled", "dualshock"],
        )
        .labels(&["Disabled", "Digital", "DualShock"])
        .startup_only(),
        CoreOption::new(
            CARD2,
            "Memory card 2 (use separate 256 KiB save, reload required)",
            "disabled",
            &["disabled", "enabled"],
        )
        .labels(&["Disabled", "Enabled"])
        .startup_only(),
        TOGGLE_OPTIONS[0],
        TOGGLE_OPTIONS[1],
        TOGGLE_OPTIONS[2],
        CoreOption::new(
            RESOLUTION,
            "Internal resolution (more demanding, reload required)",
            "1x",
            if cfg!(feature = "hardware") {
                &["1x", "2x", "4x", "8x"]
            } else {
                &["1x", "2x", "4x"]
            },
        )
        .startup_only(),
        #[cfg(feature = "hardware")]
        CoreOption::new(
            RENDERER,
            "Renderer of enhanced pictures (auto = GPU if usable, reload required)",
            "auto",
            &["auto", "software"],
        )
        .labels(&["Automatic", "Software"])
        .startup_only(),
        CoreOption::new(
            GEOMETRY,
            "Geometry correction (textures includes vertices, needs the slower interpreter, reload required)",
            "disabled",
            &["disabled", "vertices", "textures"],
        )
        .labels(&["Disabled", "Vertices", "Vertices and textures"])
        .startup_only(),
        CoreOption::new(
            DEINTERLACING,
            "Deinterlace enhanced pictures (reload required)",
            "enabled",
            &["enabled", "disabled"],
        )
        .labels(&["Enabled", "Disabled"])
        .startup_only(),
        CoreOption::new(
            CPU,
            "CPU (interpreter = exact timing, much slower, reload required)",
            "recompiler",
            &["recompiler", "interpreter"],
        )
        .labels(&["Recompiler", "Interpreter"])
        .startup_only(),
        CoreOption::new(
            FAST_IO,
            "Fast loading in supported games (reload required)",
            "enabled",
            &["enabled", "disabled"],
        )
        .labels(&["Enabled", "Disabled"])
        .startup_only(),
        CoreOption::new(
            DRAW_DISTANCE,
            "Longer draw distance in supported games (reload required)",
            "disabled",
            &["disabled", "enabled"],
        )
        .labels(&["Disabled", "Enabled"])
        .startup_only(),
        widescreen::OPTIONS[0],
        widescreen::OPTIONS[1],
        #[cfg(feature = "timing-controls")]
        timing::ISSUE,
        #[cfg(feature = "timing-controls")]
        timing::DRAW,
        CoreOption::new(
            DISC,
            "Disc command (open tray before changing)",
            "1",
            &[
                "1", "open", "2", "3", "4", "5", "6", "7", "8", "empty", "status",
            ],
        )
        .labels(&[
            "Disc 1",
            "Open tray",
            "Disc 2",
            "Disc 3",
            "Disc 4",
            "Disc 5",
            "Disc 6",
            "Disc 7",
            "Disc 8",
            "Close empty",
            "Show status",
        ]),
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
    const DISC_CONTROL: DiscControl = DiscControl::Fixed;
    const FIRMWARE: &'static [FirmwareRequirement] =
        &[FirmwareRequirement::required(BIOS_NAME, bus::BIOS_LEN).blake3(bus::BIOS_DIGEST)];
    const INPUT_DESCRIPTORS: &'static [InputDescriptor] = &PORTS;
    // The options choose what kind of pad each one is.
    const JOYPAD_PORTS: &'static [JoypadPort] = &[JoypadPort::Pad("PlayStation Controller"); 2];
    const SAVE_RAM_BYTES: usize = frontio::CARD_SIZE;
    const STATE_BYTES: usize = System::STATE_BYTES;

    fn state_bytes(&self) -> usize {
        self.system.state_bytes()
    }

    fn disc_drive(&mut self) -> Option<&mut dyn DiscDrive> {
        Some(self)
    }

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

    fn load(content: LoadContent<'_>, config: LoadConfig<'_>) -> Result<Self, CoreError> {
        let LoadContent::Path(content) = content else {
            return Err("select a full-path .chd, .cue or .m3u (macOS/Linux) or single-track .bin and supply scph5501.bin (US, 512 KiB) in the system directory".into());
        };
        let options = config.options();
        let bios = config
            .firmware(BIOS_NAME)
            .ok_or("place scph5501.bin (US, 512 KiB) in the system directory")?;
        let discs =
            media::open_set(content).map_err(|e| format!("cannot mount PlayStation disc: {e}"))?;
        let mut system = System::load_configured(BIOS_NAME, bios, discs, socket2(options))?;
        let setting = config.option(DISC).ok_or("missing disc command")?;
        let disc_menu = disc_menu::Menu::boot(&mut system, setting)?;
        system.widen(Widescreen::chosen(options));
        system.patch_game(features(options));
        system
            .controllers()
            .configure_dualshock([PAD1, PAD2].map(|key| options.contains(&(key, "dualshock"))));
        controller::configure_toggle(system.controllers(), options);
        system.enhance(enhancements(options));
        #[cfg(feature = "timing-controls")]
        system.configure_timing(options)?;
        let cpu_notice = choose_cpu(&mut system, options);
        let av = mode(320, 240, 2560, true, system.wide_aspect());
        Ok(Self {
            system,
            av,
            disc_menu,
            cpu_notice,
            told: None,
        })
    }

    fn wants_hardware(&self) -> bool {
        self.system.gpu().wants_hardware()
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
        // Before the console draws, so that it draws at the GPU's scale.
        self.draw(frame)?;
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
        let card_changes = self.system.card_changes();
        self.system.run_pads(pads)?;
        // Otherwise the frontend's copy is still the same.
        if self.system.card_changes() != card_changes {
            frame.copy_save_ram_from(self.system.card())?;
        }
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

    fn reset(&mut self) -> Result<(), CoreError> {
        self.system.reset();
        Ok(())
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
    #[cfg(feature = "hardware")]
    use retroflux_sdk::Api;

    #[test]
    fn a_player_who_chose_eightfold_resolution_in_software_hears_that_it_is_less() {
        let mut core = system::adapter_tests::mounted();
        core.system.enhance(enhancements(&[(RESOLUTION, "4x")]));
        assert_eq!(core.gpu_notice(), None);
        core.system.enhance(enhancements(&[(RESOLUTION, "8x")]));
        assert_eq!(core.system.video_scale(), 4);
        assert!(core.gpu_notice().unwrap().contains("4x"));
    }

    #[cfg(feature = "hardware")]
    #[test]
    fn only_enhanced_pictures_ask_for_the_gpu_and_software_never_does() {
        let default = Core::OPTIONS.iter().find(|o| o.key == RENDERER).unwrap();
        let asks = |renderer, key, value| {
            let mut gpu = gpu::Gpu::default();
            gpu.enhance_picture(enhancements(&[(RENDERER, renderer), (key, value)]));
            gpu.wants_hardware()
        };
        assert!(!asks(default.default, RESOLUTION, "1x"));
        for (key, value) in [(RESOLUTION, "2x"), (GEOMETRY, "vertices")] {
            assert!(asks(default.default, key, value));
            assert!(!asks("software", key, value));
        }
    }

    /// A frontend may name no driver, or a version of OpenGL ES that we don't
    /// ask for. Then our order decides, and Vulkan could be a slow software
    /// driver on a system with OpenGL ES.
    #[cfg(feature = "hardware")]
    #[test]
    fn opengl_es_comes_before_vulkan_when_the_frontend_leaves_it_open() {
        let apis: Vec<_> = Core::VIDEO.apis().collect();
        assert!(matches!(apis[..], [Api::Gles(_), Api::Vulkan(_)]));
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
        let av = mode(320, 240, gpu.crop_clocks(), false, None);
        assert_eq!(av.frames_per_second, 59.826);
        assert_ne!(
            av.geometry.aspect_ratio,
            mode(320, 240, 2560, true, None).geometry.aspect_ratio
        );
        let boot = mode(640, 236, 2560, true, None);
        assert_eq!(boot.geometry.aspect_ratio, Some(1.2397095));
        assert_eq!(boot.frames_per_second, 59.940);
    }

    #[test]
    fn smart_crop_corrects_short_progressive_windows_not_woven_fields() {
        let base = mode(320, 240, 2560, true, None)
            .geometry
            .aspect_ratio
            .unwrap();
        assert_eq!(base.to_bits(), 0x3f9c_09c1);
        assert_eq!(
            mode(640, 472, 2560, true, None).geometry.aspect_ratio,
            Some(base)
        );
        assert_eq!(
            mode(320, 224, 2560, false, None).geometry.aspect_ratio,
            Some((f64::from(base) * (240.0 / 224.0)) as f32)
        );
    }
}
