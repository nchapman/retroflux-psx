//! Compares the GPU renderer with the software one.
use super::*;
use crate::gpu::enhanced::gles::foreign;
use crate::gpu::{Drawer, Gles, MAX_SOFTWARE_SHIFT};
use crate::{DISPLAY, with_drawer};
use retroflux_graphics::gles::GlesContext;
use retroflux_libretro::{HardwareApi, OffscreenVideo};
use retroflux_sdk::host::{VideoFrame, VideoSink};
use retroflux_sdk::{
    Api, AvInfo, Content, CoreError, CoreInfo, Emulator, FrameContext, LoadConfig, LoadContent,
    PixelFormat, Step, Video,
};
use retroflux_test_host::{AudioCount, LatestAv, TestHost};
use std::cell::{Cell, RefCell};

type Visit = Box<dyn FnOnce(&mut FrameContext<'_>) -> Result<(), CoreError>>;

thread_local! {
    static VISIT: RefCell<Option<Visit>> = const { RefCell::new(None) };
    static MODE: Cell<Option<AvInfo>> = const { Cell::new(None) };
}

/// Lends the frame to a test, since only a session can open a device.
struct Visitor;

impl Emulator for Visitor {
    const INFO: CoreInfo = CoreInfo {
        name: "visitor",
        version: "0",
        extensions: &[],
        supports_no_content: true,
    };
    const VIDEO: Video = DISPLAY.video();
    const SAVE_RAM_BYTES: usize = <crate::Core as Emulator>::SAVE_RAM_BYTES;

    fn load(_: LoadContent<'_>, _: LoadConfig<'_>) -> Result<Self, CoreError> {
        Ok(Self)
    }
    fn av_info(&self) -> AvInfo {
        MODE.get().unwrap_or(size(320, 240))
    }
    fn reset(&mut self) -> Result<(), CoreError> {
        Ok(())
    }
    fn run_frame(&mut self, frame: &mut FrameContext<'_>) -> Result<Step, CoreError> {
        VISIT.take().unwrap()(frame)?;
        Ok(Step::Continue)
    }
}

fn size(width: usize, height: usize) -> AvInfo {
    let [width, height] = [width, height].map(|v| v as u32);
    crate::mode(width, height, 2560, true, None)
}

/// The last frame, as [`presented`] has it.
#[derive(Clone, Default)]
struct Screen(Vec<u32>, usize, usize);

impl VideoSink for Screen {
    fn submit_frame(&mut self, frame: VideoFrame<'_>) {
        let [width, height] = [frame.width, frame.height].map(|v| v as usize);
        assert_eq!(frame.format, PixelFormat::Xrgb8888);
        assert_eq!(
            [frame.pitch, frame.data.len()],
            [4 * width, 4 * width * height]
        );
        let pixels = frame.data.as_chunks().0.iter();
        let pixels = pixels.map(|&pixel| u32::from_ne_bytes(pixel) & 0xff_ffff);
        *self = Self(pixels.collect(), width, height);
    }
}

/// The API to test, from PSX_GPU.
fn api() -> HardwareApi {
    match std::env::var("PSX_GPU").as_deref() {
        Err(_) | Ok("vulkan") => HardwareApi::Vulkan,
        #[cfg(target_os = "linux")]
        Ok("gles") => HardwareApi::OffscreenGles,
        Ok(other) => panic!("cannot test on {other}"),
    }
}

struct Rig(TestHost<Visitor, OffscreenVideo<Screen>, AudioCount, LatestAv>);

impl Rig {
    fn new() -> Self {
        let video = OffscreenVideo::with_api(Screen::default(), api());
        let host = TestHost::load_streaming(Content::None, video, AudioCount::default());
        Self(host.unwrap())
    }

    /// Run a frame that does this with the console and the renderer.
    fn visit<T: 'static>(
        &mut self,
        gpu: &mut Gpu,
        visit: impl FnOnce(&mut FrameContext<'_>, &mut Gpu) -> Result<T, CoreError> + 'static,
    ) -> T {
        let state = std::rc::Rc::new(Cell::new(Some(std::mem::take(gpu))));
        let result = std::rc::Rc::new(Cell::new(None));
        let (inner, output) = (state.clone(), result.clone());
        VISIT.set(Some(Box::new(move |frame| {
            let mut gpu = inner.take().unwrap();
            output.set(Some(visit(frame, &mut gpu)?));
            inner.set(Some(gpu));
            Ok(())
        })));
        self.0.run_frames(1).unwrap();
        let vulkan = matches!(self.0.video.backend(), Some(Api::Vulkan(_)));
        assert_eq!(vulkan, api() == HardwareApi::Vulkan);
        assert!(self.0.video.backend().is_some());
        *gpu = state.take().unwrap();
        result.take().unwrap()
    }

    fn draw(&mut self, gpu: &mut Gpu) {
        self.visit(gpu, |frame, gpu| draw(frame, gpu, |_| ()));
    }

    /// All of scaled VRAM.
    fn surface(&mut self, gpu: &mut Gpu) -> Vec<u16> {
        // It may be new to this renderer.
        self.draw(gpu);
        gpu.canvas.enhanced.as_mut().unwrap().complete();
        self.visit(gpu, |frame, gpu| {
            draw(frame, gpu, |renderer| renderer.surface())
        })
    }

    /// The presented picture as the frontend gets it.
    fn frame(&mut self, gpu: &mut Gpu) -> (Vec<u32>, usize, usize) {
        self.visit(gpu, |frame, gpu| {
            draw(frame, gpu, |_| ())?;
            let (width, height) = match gpu.picture() {
                Picture::Pixels(_, width, height, _) => (width, height),
                Picture::Hardware(shot) => (shot.width, shot.height),
            };
            MODE.set(Some(size(width, height)));
            assert!(frame.configure(size(width, height)));
            frame.render(&DISPLAY, gpu)
        });
        let Screen(pixels, width, height) = self.0.video.inner().clone();
        (pixels, width, height)
    }

    fn pair(&mut self, shift: u32, geometry: Geometry) -> [Gpu; 2] {
        [false, true].map(|hardware| self.console(shift, geometry, hardware))
    }

    fn console(&mut self, shift: u32, geometry: Geometry, hardware: bool) -> Gpu {
        self.with(Settings {
            shift,
            limited: false,
            geometry,
            hardware,
            deinterlace: true,
        })
    }

    fn with(&mut self, settings: Settings) -> Gpu {
        let mut gpu = Gpu::default();
        gpu.enhance_picture(settings);
        if settings.hardware {
            assert!(!gpu.has_hardware());
            self.draw(&mut gpu);
            assert!(gpu.has_hardware() && !gpu.reduced());
        }
        gpu
    }

    /// The largest scale that this GPU draws at.
    fn largest(&mut self) -> u32 {
        let mut gpu = Gpu::default();
        gpu.enhance_picture(Settings {
            shift: 3,
            hardware: true,
            ..Settings::default()
        });
        self.draw(&mut gpu);
        assert!(gpu.has_hardware());
        gpu.canvas.enhanced.as_ref().unwrap().shift()
    }

    fn assert_same_surface(&mut self, gpus: &mut [Gpu; 2], context: &str) {
        self.compare_surfaces(gpus, TOLERANCE, context);
    }

    /// For what every GPU should do alike, such as copies.
    fn assert_exact_surface(&mut self, gpus: &mut [Gpu; 2], context: &str) {
        self.compare_surfaces(gpus, EXACT, context);
    }

    fn compare_surfaces(
        &mut self,
        [software, hardware]: &mut [Gpu; 2],
        most: Shares,
        context: &str,
    ) {
        let a = software.canvas.enhanced.as_mut().unwrap().pixels();
        let b = self.surface(hardware);
        let width = 1024 << software.canvas.enhanced.as_ref().unwrap().shift();
        assert_alike(&a, &b, width, vram_channels, most, context);
    }

    fn assert_same_frame(&mut self, [software, hardware]: &mut [Gpu; 2], context: &str) {
        let (a, w, h) = presented(software);
        let (b, width, height) = self.frame(hardware);
        assert_eq!([w, h], [width, height], "{context}");
        assert_alike(&a, &b, w, display_channels, TOLERANCE, context);
    }

    /// Draw a frame, and check that it has the console's own pixels.
    fn play(&mut self, r: &mut Random, gpu: &mut Gpu, shift: u32) {
        // Another thread draws, as in a game.
        gpu.worker.insist();
        gpu.lend();
        assert!(gpu.worker.away());
        for _ in 0..20 {
            random_command(r, gpu);
        }
        present(gpu);
        gpu.settle();
        let frame = self.frame(gpu);
        assert_eq!(gpu.canvas.enhanced.as_ref().unwrap().shift(), shift);
        assert_shows_native(gpu, &frame, shift);
    }
}

/// Percentages of pixels: those that differ, those that do by more than a step
/// of the console's 5-bit channels, and those with another mask.
type Shares = [f64; 3];

const EXACT: Shares = [0.; 3];

/// How far a renderer may be from software. GPUs round colors and pick texels
/// at the edges of triangles in their own ways. Textures here are noise, where
/// the texel next door has nothing in common.
const TOLERANCE: Shares = [30., 6., 1.5];

/// For averages of flat colors, of which this share may be a step off. It is
/// up to GPUs whether they round or cut off what 5 bits cannot hold, and
/// nothing that is added in advance suits both.
fn averages(share: f64) -> Shares {
    [share, 0., 0.]
}

fn vram_channels(pixel: u16) -> [i32; 4] {
    [0, 5, 10, 15].map(|bit| i32::from(pixel >> bit & 31))
}

fn display_channels(pixel: u32) -> [i32; 4] {
    [16, 8, 0, 24].map(|bit| (pixel >> bit & 255) as i32 / 8)
}

/// Compare pictures by their 5-bit channels, the last being the mask.
fn assert_alike<T: Copy>(
    software: &[T],
    hardware: &[T],
    width: usize,
    channels: impl Fn(T) -> [i32; 4],
    most: Shares,
    context: &str,
) {
    assert_eq!(software.len(), hardware.len(), "{context}");
    let mut counts = [0; 3];
    let mut first = None;
    for (i, (&a, &b)) in software.iter().zip(hardware).enumerate() {
        let (a, b) = (channels(a), channels(b));
        let step = (0..3).map(|c| (a[c] - b[c]).abs()).max().unwrap();
        let differs = [a != b, step > 1, a[3] != b[3]];
        for (count, differs) in counts.iter_mut().zip(differs) {
            *count += usize::from(differs);
        }
        if first.is_none() && a != b {
            first = Some((i % width, i / width, a, b));
        }
    }
    let shares = counts.map(|n| 100. * n as f64 / software.len() as f64);
    if shares != EXACT {
        eprintln!("DIFF {context}: {shares:.3?}");
    }
    assert!(
        shares.iter().zip(most).all(|(&share, most)| share <= most),
        "{context}: {shares:.3?}% differ, first x, y, software, hardware: {first:?}"
    );
}

/// Check that a scaled frame has the console's own pixels.
fn assert_shows_native(
    gpu: &Gpu,
    &(ref pixels, width, height): &(Vec<u32>, usize, usize),
    shift: u32,
) {
    let (native, w, h) = gpu.frame();
    assert_eq!((width, height), (w << shift, h << shift));
    let shown = native_pixels(pixels, width, shift);
    let context = "native frame";
    assert_alike(&native, &shown, w, display_channels, TOLERANCE, context);
}

fn assert_has_native(gpu: &Gpu, surface: &[u16], context: &str) {
    let shift = gpu.canvas.enhanced.as_ref().unwrap().shift();
    let kept = native_pixels(surface, 1024 << shift, shift);
    let native = &gpu.canvas.vram[..];
    assert_alike(native, &kept, 1024, vram_channels, TOLERANCE, context);
}

/// The first scaled pixel of every native one.
fn native_pixels<T: Copy>(scaled: &[T], width: usize, shift: u32) -> Vec<T> {
    let rows = scaled.chunks_exact(width).step_by(1 << shift);
    rows.flat_map(|row| row.iter().step_by(1 << shift).copied())
        .collect()
}

/// Have the renderer catch up, then do something with it.
fn draw<T>(
    frame: &mut FrameContext<'_>,
    gpu: &mut Gpu,
    visit: impl FnOnce(&mut dyn Drawer) -> T,
) -> Result<T, CoreError> {
    frame.with_renderer(&DISPLAY, |mut access| {
        with_drawer(&mut access, |renderer| {
            gpu.draw_on(renderer)?;
            Ok(visit(renderer))
        })?
    })
}

/// Let the renderer believe that images cannot be larger.
fn limit(rig: &mut Rig, bytes: u64) {
    rig.visit(&mut Gpu::default(), move |frame, gpu| {
        draw(frame, gpu, |renderer| {
            renderer.limits_mut().image_bytes = bytes
        })
    });
}

// Overwrite textures, including those that earlier draws still need.
fn random_transfer(r: &mut Random, gpu: &mut Gpu) {
    let [x, y] = [r.below(1024), r.below(512)];
    let size = (1 + r.below(70)) | ((1 + r.below(40)) << 16);
    if r.below(2) == 0 {
        let from = r.below(1024) | (r.below(512) << 16);
        return send(gpu, &[0x8000_0000, from, x | (y << 16), size]);
    }
    send(gpu, &[0xa000_0000, x | (y << 16), size]);
    for _ in 0..((size & 0xffff) * (size >> 16)).div_ceil(2) {
        let word = r.next();
        send(gpu, &[word]);
    }
}

// Unrounded positions for the triangles of random commands to find.
fn random_projection(r: &mut Random, gpu: &mut Gpu) {
    let base = point(r);
    // Transparent or not, and a quad or not.
    let op = 0x34 | (r.next() & 0xa);
    let corners = if op & 8 != 0 { 4 } else { 3 };
    send(gpu, &[op << 24 | (r.next() & 0xff_ffff)]);
    for i in 0..corners {
        // The GTE keeps every vertex within signed 11 bits.
        let [x, y] = [base, base >> 16].map(|v| f64::from((v << 21) as i32 >> 21));
        let [dx, dy] = [0; 2].map(|_: i32| f64::from(r.below(60_000)) / 256.);
        // Without depth, the vertex is unknown.
        let depth = r.below(3000) * u32::from(r.below(8) != 0);
        let [x, y] = [x + dx, y + dy].map(|v| v.min(1023.));
        send_vertex(gpu, x, y, f64::from(depth));
        // The second corner's attribute selects a texture page.
        let page = (0x010a + r.below(3)) << 16;
        let uv = (r.next() & 0xffff) | if i == 1 { page } else { 0x7a00_0000 };
        send(gpu, &[uv]);
        if i + 1 < corners {
            send(gpu, &[r.next() & 0xff_ffff]);
        }
    }
}

fn run(gpus: &mut [Gpu; 2], seed: u32, mut commands: impl FnMut(&mut Random, &mut Gpu)) {
    for gpu in gpus {
        commands(&mut Random(seed), gpu);
    }
}

#[test]
#[ignore = "requires a GPU"]
fn both_renderers_draw_the_same_pixels() {
    let mut rig = Rig::new();
    for shift in 1..=rig.largest() {
        for seed in 1..=6 {
            let mut gpus = rig.pair(shift, Geometry::Perspective);
            run(&mut gpus, seed, fill_noise);
            // Compare early to keep a failure small, then at length.
            for (round, count) in [1, 5, 40, 400].into_iter().enumerate() {
                run(&mut gpus, seed * 100 + round as u32, |r, gpu| {
                    for _ in 0..count {
                        random_command(r, gpu);
                        match r.below(8) {
                            0 => random_transfer(r, gpu),
                            1..4 => random_projection(r, gpu),
                            _ => (),
                        }
                    }
                });
                let context = format!("{}x, seed {seed}, round {round}", 1 << shift);
                rig.assert_same_surface(&mut gpus, &context);
            }
        }
    }
}

#[test]
#[ignore = "requires a GPU"]
fn draws_into_textures_show_in_later_draws() {
    let mut rig = Rig::new();
    for seed in 1..=20 {
        let mut gpus = rig.pair(1, Geometry::Perspective);
        run(&mut gpus, seed, fill_noise);
        run(&mut gpus, seed * 100, |r, gpu| {
            for _ in 0..200 {
                random_command_within(r, gpu, 880);
                random_projection(r, gpu);
            }
        });
        rig.assert_same_surface(&mut gpus, &format!("seed {seed}"));
    }
}

#[test]
#[ignore = "requires a GPU"]
fn both_renderers_fill_the_whole_surface() {
    let mut rig = Rig::new();
    for shift in 1..=rig.largest() {
        let mut gpus = rig.pair(shift, Geometry::Console);
        run(&mut gpus, 9, |r, gpu| {
            fill_noise(r, gpu);
            send(gpu, &[0xe400_0000 | 1023 | (511 << 10), 0xe100_0000]);
            // More layers than one batch holds.
            for i in 0..12 {
                send(gpu, &[0x6210_2030 * (1 + (i & 1)), 0, 0x01ff_03ff]);
            }
            send(gpu, &[0x8000_0000, 0x0007_0009, 0x0101_0203, 0]);
        });
        rig.compare_surfaces(&mut gpus, averages(75.), "layers and a copy of everything");
    }
}

#[test]
#[ignore = "requires a GPU"]
fn both_renderers_blend_every_two_levels_alike() {
    let mut rig = Rig::new();
    // Other channels get other pairs.
    let color = |level: u32| [level, 31 - level, level ^ 21];
    for mode in 0..4 {
        let mut gpus = rig.pair(1, Geometry::Console);
        run(&mut gpus, 1, |_, gpu| {
            send(gpu, &[0xe400_0000 | 1023 | (511 << 10)]);
            // 15-bit textures from the right half.
            send(gpu, &[0xe100_0000 | 2 << 7 | mode << 5 | 8]);
            // A column of 8 texels for each level. Every other one is
            // transparent in the first rows, and all are in the others.
            send(gpu, &[0xa000_0000, 512, 0x0010_0100]);
            for i in 0..16 * 128 {
                let [r, g, b] = color(i % 128 / 4);
                let texel = r | g << 5 | b << 10;
                let opaque = u32::from(i / 128 >= 8) << 15;
                send(gpu, &[(texel | opaque) | (texel | 0x8000) << 16]);
            }
            for i in 0..3 * 1024 {
                let (above, below) = (i / 32 % 32, i % 32);
                let [x, y] = [i / 2048, i / 1024 % 2].map(|half| half * 256);
                let at = (x + below * 8) | ((y + above * 8) << 16);
                let [paint, blend] = [below, above].map(|level| {
                    let [r, g, b] = color(level).map(|c| c * 8);
                    r | g << 8 | b << 16
                });
                send(gpu, &[0x6000_0000 | paint, at, 0x0008_0008]);
                match i / 1024 {
                    0 => send(gpu, &[0x6200_0000 | blend, at, 0x0008_0008]),
                    kind => {
                        let texel = (above * 8) | ((kind - 1) << 11);
                        send(gpu, &[0x6700_0000, at, texel, 0x0008_0008]);
                    }
                }
            }
        });
        let most = if mode == 0 { averages(10.) } else { EXACT };
        rig.compare_surfaces(&mut gpus, most, &format!("mode {mode}"));
    }
}

/// Averages use alpha as a weight, which must not pass for a mask.
#[test]
#[ignore = "requires a GPU"]
fn an_average_leaves_a_mask_that_later_draws_can_check() {
    let mut rig = Rig::new();
    let mut gpus = rig.pair(1, Geometry::Console);
    run(&mut gpus, 1, |_, gpu| {
        let size = 64 | (64 << 16);
        send(gpu, &[0xe400_0000 | 1023 | (511 << 10), 0xe100_0000]);
        send(gpu, &[0x60ff_ffff, 0, size]);
        // Average over that, with the mask set on the right.
        send(gpu, &[0x6200_0000, 0, 32 | (64 << 16)]);
        send(gpu, &[0xe600_0001, 0x6200_0000, 32, 32 | (64 << 16)]);
        // Draw where there is no mask, and without averages.
        send(gpu, &[0xe600_0002, 0x6000_00ff, 0, 64 | (32 << 16)]);
    });
    rig.compare_surfaces(&mut gpus, averages(1.), "masks of averages");
}

#[test]
#[ignore = "requires a GPU"]
fn both_renderers_leave_out_transparent_texels() {
    let mut rig = Rig::new();
    for shift in 1..=2 {
        let mut gpus = rig.pair(shift, Geometry::Console);
        run(&mut gpus, 3, |r, gpu| {
            send(gpu, &[0xe400_0000 | 511 | (511 << 10)]);
            // Palettes with and without a transparent color.
            for (y, first) in [(256, 0), (257, 1)] {
                send(gpu, &[0xa000_0000, 512 | (y << 16), 0x0001_0100]);
                send(gpu, &[r.next() & 0xffff_0000 | 0x0001_0000 | first]);
                (1..128).for_each(|_| send(gpu, &[r.next() | 0x0001_0001]));
            }
            for _ in 0..300 {
                // Change part of the texture, to have holes or not.
                let (x, y) = (r.below(8) * 16, r.below(8) * 16);
                let holes = r.below(2) == 0;
                send(gpu, &[0xa000_0000, (512 + x) | (y << 16), 0x0010_0010]);
                for _ in 0..128 {
                    let kept = if holes { r.next() } else { !0 };
                    let texels = r.next() | 0x1111_1111;
                    send(gpu, &[texels & ((kept & 0x0001_0001) * 0xffff)]);
                }
                // Any depth, and sometimes a window.
                let mode = 0xe100_0000 | (r.below(3) << 7) | 8;
                let window = if r.below(3) == 0 { r.below(1 << 20) } else { 0 };
                send(gpu, &[mode, 0xe200_0000 | window]);
                // Draw any part of it, and flat rectangles in between.
                for _ in 0..4 {
                    let at = r.below(300) | (r.below(300) << 16);
                    let texel = r.next() & 0xffff | (32 | (256 + r.below(2)) << 6) << 16;
                    let most = [8, 32, 128][r.below(3) as usize];
                    let size = (1 + r.below(most)) | ((1 + r.below(most)) << 16);
                    send(gpu, &[0x6500_0000, at, texel, size]);
                    if r.below(3) == 0 {
                        send(gpu, &[0x6000_0000 | r.below(1 << 24), at + 5, size]);
                    }
                }
            }
        });
        rig.assert_exact_surface(&mut gpus, "holes");
    }
}

#[test]
#[ignore = "requires a GPU"]
fn both_renderers_light_every_texel_alike() {
    let mut rig = Rig::new();
    let mut gpus = rig.pair(1, Geometry::Console);
    run(&mut gpus, 1, |_, gpu| {
        send(gpu, &[0xe400_0000 | 1023 | (511 << 10)]);
        // A 15-bit texture of all levels, from the right half.
        send(gpu, &[0xe100_0000 | (2 << 7) | 8]);
        send(gpu, &[0xa000_0000, 512, 0x0001_0020]);
        let texel = |level: u32| 0x8000 | level | (31 - level) << 5 | (level ^ 21) << 10;
        for i in 0..16 {
            send(gpu, &[texel(2 * i) | texel(2 * i + 1) << 16]);
        }
        for light in 0..256 {
            let color = light | (255 - light) << 8 | (light ^ 85) << 16;
            send(gpu, &[0x6400_0000 | color, light << 16, 0, 0x0001_0020]);
        }
    });
    rig.assert_exact_surface(&mut gpus, "every light");
}

#[test]
#[ignore = "requires a GPU"]
fn both_renderers_make_the_largest_copies() {
    let mut rig = Rig::new();
    for shift in 1..=rig.largest() {
        let mut gpus = rig.pair(shift, Geometry::Console);
        run(&mut gpus, 9, |r, gpu| {
            fill_noise(r, gpu);
            // More rows than one batch holds, from one half to the other.
            for i in 0..5 {
                send(
                    gpu,
                    &[
                        0x8000_0000,
                        0x0007_0009 + i,
                        0x0107_0000 + 16 * i,
                        0x0100_0010,
                    ],
                );
            }
            for i in 0..3 {
                send(
                    gpu,
                    &[0x8000_0000, 0x0007_0009 + i, 0x0107_0203, 0x0100_0000],
                );
            }
        });
        rig.assert_exact_surface(&mut gpus, "copies of one half");
        run(&mut gpus, 10, |_, gpu| {
            // Everything onto itself, which only sets the mask.
            send(
                gpu,
                &[0xe600_0001, 0x8000_0000, 0x0007_0009, 0x0007_0009, 0],
            );
        });
        rig.assert_exact_surface(&mut gpus, "a copy of everything");
    }
}

#[test]
#[ignore = "requires a GPU"]
fn both_renderers_leave_out_the_rows_of_the_field_on_screen() {
    let mut rig = Rig::new();
    for shift in 1..=rig.largest() {
        let mut gpus = [false, true].map(|hardware| {
            rig.with(Settings {
                shift,
                hardware,
                geometry: Geometry::Perspective,
                ..Settings::default()
            })
        });
        run(&mut gpus, 8, |r, gpu| {
            fill_noise(r, gpu);
            gpu.write(GP1, 0x0300_0000);
            gpu.write(GP1, 0x0800_0027);
        });
        for field in 0..4 {
            let context = format!("{}x, field {field}", 1 << shift);
            run(&mut gpus, 80 + field, |r, gpu| {
                for _ in 0..60 {
                    random_command(r, gpu);
                    random_projection(r, gpu);
                }
                present(gpu);
            });
            rig.assert_same_frame(&mut gpus, &context);
            rig.assert_same_surface(&mut gpus, &context);
        }
    }
}

#[test]
#[ignore = "requires a GPU"]
fn both_renderers_present_the_same_frames() {
    let mut rig = Rig::new();
    for shift in 1..=rig.largest() {
        // 320x240, 640x480i, 368x240 and 24-bit video.
        for mode in [1, 0x27, 0x40, 0x11] {
            let mut gpus = rig.pair(shift, Geometry::Console);
            run(&mut gpus, mode + 1, fill_noise);
            for frame in 0..6 {
                run(&mut gpus, 50 + frame, |r, gpu| {
                    gpu.write(GP1, 0x0300_0000);
                    gpu.write(GP1, 0x0800_0000 | mode);
                    gpu.write(GP1, 0x0500_0000 | (frame * 200) | ((frame * 100) << 10));
                    for _ in 0..20 {
                        random_command(r, gpu);
                        // Draw to lines before and after they are shown.
                        send(gpu, &[0x0100_0000]);
                        gpu.advance(20_000);
                    }
                    present(gpu);
                });
                let context = format!("{}x, mode {mode:x}, frame {frame}", 1 << shift);
                rig.assert_same_frame(&mut gpus, &context);
            }
            rig.assert_same_surface(&mut gpus, "after presenting");
        }
    }
}

#[test]
#[ignore = "requires a GPU"]
fn restore_discards_work_in_progress() {
    let mut rig = Rig::new();
    let mut gpus = rig.pair(1, Geometry::Console);
    run(&mut gpus, 3, fill_noise);
    let saved = bytes(&gpus[0]);
    run(&mut gpus, 4, |r, gpu| {
        present(gpu);
        for _ in 0..50 {
            random_command(r, gpu);
        }
        gpu.advance(100_000);
        gpu.adopt(decode(&saved).unwrap());
    });
    rig.assert_same_surface(&mut gpus, "restored");
    run(&mut gpus, 5, |_, gpu| present(gpu));
    rig.assert_same_frame(&mut gpus, "restored");
}

#[test]
#[ignore = "requires a GPU"]
fn a_new_gpu_takes_over_in_the_middle_of_a_game() {
    for shift in [1, Rig::new().largest()] {
        let mut rig = Rig::new();
        let mut gpu = rig.console(shift, Geometry::Console, true);
        let mut r = Random(9);
        fill_noise(&mut r, &mut gpu);
        gpu.write(GP1, 0x0300_0000);
        rig.play(&mut r, &mut gpu, shift);
        for _ in 0..2 {
            // The last picture is shown again before the next one.
            rig = Rig::new();
            let frame = rig.frame(&mut gpu);
            assert_shows_native(&gpu, &frame, shift);
            let surface = rig.surface(&mut gpu);
            assert_has_native(&gpu, &surface, "handed over");
            rig.play(&mut r, &mut gpu, shift);
        }
    }
}

#[test]
#[ignore = "requires a GPU"]
fn a_gpu_that_cannot_draw_shows_what_software_draws() {
    // Software goes no further than 4x.
    for (wanted, shift) in [(1, 1), (3, 2)] {
        let mut rig = Rig::new();
        limit(&mut rig, 1 << 20);
        let mut gpu = Gpu::default();
        gpu.enhance_picture(Settings {
            shift: wanted,
            hardware: true,
            ..Settings::default()
        });
        let mut r = Random(8);
        fill_noise(&mut r, &mut gpu);
        gpu.write(GP1, 0x0300_0000);
        for _ in 0..3 {
            rig.play(&mut r, &mut gpu, shift);
            assert!(!gpu.has_hardware());
            assert_contains_native(&mut gpu, "software");
        }
    }
}

#[test]
#[ignore = "requires a GPU"]
fn software_draws_no_larger_than_the_gpu_can_show() {
    for wanted in [1, 2, 3] {
        let mut rig = Rig::new();
        rig.visit(&mut Gpu::default(), |frame, gpu| {
            draw(frame, gpu, |renderer| {
                renderer.limits_mut().image_size = 2048
            })?;
            draw(frame, gpu, |renderer| {
                renderer.limits_mut().image_bytes = 1 << 20
            })
        });
        let mut gpu = Gpu::default();
        gpu.enhance_picture(Settings {
            shift: wanted,
            hardware: true,
            ..Settings::default()
        });
        gpu.write(GP1, 0x0300_0000);
        rig.play(&mut Random(8), &mut gpu, 1);
        assert!(!gpu.has_hardware());
        assert_eq!(gpu.reduced(), wanted > 1);
    }
}

#[test]
#[ignore = "requires a GPU"]
fn a_better_gpu_takes_over_from_software() {
    let mut rig = Rig::new();
    limit(&mut rig, 1 << 20);
    let mut gpu = Gpu::default();
    gpu.enhance_picture(Settings {
        shift: 3,
        hardware: true,
        ..Settings::default()
    });
    gpu.write(GP1, 0x0300_0000);
    let mut r = Random(8);
    rig.play(&mut r, &mut gpu, 2);
    rig = Rig::new();
    let largest = rig.largest();
    rig.play(&mut r, &mut gpu, largest);
    assert!(gpu.has_hardware());
}

#[test]
#[ignore = "requires a GPU"]
fn running_out_of_memory_later_lowers_the_scale_and_keeps_the_picture() {
    for (wanted, shift, hardware) in [(3, 2, true), (2, 2, false)] {
        let mut rig = Rig::new();
        if wanted > rig.largest() {
            eprintln!("skipped: this GPU cannot draw at {}x", 1 << wanted);
            continue;
        }
        let mut gpu = rig.console(wanted, Geometry::Console, true);
        let mut r = Random(4);
        fill_noise(&mut r, &mut gpu);
        gpu.write(GP1, 0x0300_0000);
        rig.play(&mut r, &mut gpu, wanted);
        rig.visit(&mut gpu, |frame, gpu| {
            draw(frame, gpu, |renderer| renderer.use_up_memory())
        });
        // This needs more room for uploads than any frame so far.
        for _ in 0..40 {
            fill_noise(&mut r, &mut gpu);
            present(&mut gpu);
        }
        rig.play(&mut r, &mut gpu, shift);
        assert_eq!(gpu.has_hardware(), hardware);
        rig.play(&mut r, &mut gpu, shift);
    }
}

#[test]
#[ignore = "requires a GPU"]
fn updates_of_native_pixels_stay_in_order_without_draws_between() {
    let mut rig = Rig::new();
    let mut gpus = rig.pair(1, Geometry::Console);
    run(&mut gpus, 5, |r, gpu| {
        gpu.write(GP1, 0x0300_0000);
        // A drawing area of one corner.
        send(
            gpu,
            &[0xe300_0000, 0xe400_0000 | 7 | (7 << 10), 0xe500_0000],
        );
        let mut fill = |gpu: &mut Gpu| {
            send(gpu, &[0x6000_0000 | r.below(1 << 24), 0, 8 | (8 << 16)]);
        };
        // This reads what was filled. Its bounds touch the area, but it does not.
        let miss = |gpu: &mut Gpu| {
            send(
                gpu,
                &[0x24ff_ffff, 100 << 16, 0, 100, 0, 100 | (100 << 16), 0],
            );
        };
        for _ in 0..4 {
            fill(gpu);
            present(gpu);
            // Only an update, then one that comes with a draw.
            miss(gpu);
            present(gpu);
            fill(gpu);
            miss(gpu);
            present(gpu);
        }
        send(gpu, &[0xe400_0000 | 1023 | (511 << 10)]);
        send(gpu, &[0x65ff_ffff, 100 | (100 << 16), 0, 64 | (32 << 16)]);
        present(gpu);
    });
    rig.assert_same_frame(&mut gpus, "after updates");
    rig.assert_same_surface(&mut gpus, "after updates");
}

/// Through the adapter that a frontend uses, not only this console.
#[test]
#[ignore = "requires a GPU"]
fn the_core_shows_every_display_mode_from_the_gpu() {
    let mut rig = Rig::new();
    let mut core = crate::system::adapter_tests::mounted();
    core.system.enhance(Settings {
        shift: 1,
        hardware: true,
        ..Settings::default()
    });
    let core = std::rc::Rc::new(RefCell::new(core));
    let mut sizes = std::collections::BTreeSet::new();
    // 256 to 640 columns, then interlaced.
    for mode in [0, 1, 2, 3, 0x27] {
        core.borrow_mut()
            .system
            .gpu_mut()
            .write(GP1, 0x0800_0000 | mode);
        core.borrow_mut().system.gpu_mut().write(GP1, 0x0300_0000);
        fill_noise(&mut Random(mode + 1), core.borrow_mut().system.gpu_mut());
        for _ in 0..3 {
            let shared = core.clone();
            rig.visit(&mut Gpu::default(), move |frame, _| {
                let mut core = shared.borrow_mut();
                core.run_frame(frame)?;
                MODE.set(Some(core.av_info()));
                Ok(())
            });
            let core = core.borrow();
            let Screen(pixels, width, height) = rig.0.video.inner().clone();
            assert!(core.system.gpu().has_hardware());
            assert_shows_native(core.system.gpu(), &(pixels, width, height), 1);
            sizes.insert(width);
        }
    }
    assert_eq!(sizes.len(), 4);
    assert_eq!(rig.0.video.readbacks(), 15);
}

#[test]
#[ignore = "requires a GPU"]
fn a_player_hears_in_the_same_frame_that_the_gpu_ran_out_of_memory() {
    let mut rig = Rig::new();
    let mut core = crate::system::adapter_tests::mounted();
    core.system.enhance(Settings {
        shift: 1,
        hardware: true,
        ..Settings::default()
    });
    let core = std::rc::Rc::new(RefCell::new(core));
    let shared = core.clone();
    rig.visit(&mut Gpu::default(), move |frame, _| {
        let mut core = shared.borrow_mut();
        core.run_frame(frame)?;
        MODE.set(Some(core.av_info()));
        assert_eq!(core.told, None);
        Ok(())
    });
    let shared = core.clone();
    rig.visit(&mut Gpu::default(), move |frame, _| {
        let mut core = shared.borrow_mut();
        draw(frame, core.system.gpu_mut(), |renderer| {
            renderer.use_up_memory();
        })?;
        // More than there is room for, after the frame's first submission.
        for _ in 0..40 {
            fill_noise(&mut Random(4), core.system.gpu_mut());
        }
        core.present(frame, true)?;
        MODE.set(Some(core.av_info()));
        Ok(())
    });
    assert!(!core.borrow().system.gpu().has_hardware());
    assert!(core.borrow().told.is_some());
}

#[test]
#[ignore = "requires a GPU"]
fn a_small_gpu_draws_at_a_lower_scale() {
    let mut rig = Rig::new();
    limit(&mut rig, 1 << 26);
    let mut gpu = Gpu::default();
    gpu.enhance_picture(Settings {
        shift: 3,
        hardware: true,
        ..Settings::default()
    });
    gpu.write(GP1, 0x0300_0000);
    rig.play(&mut Random(7), &mut gpu, 2);
    assert!(gpu.has_hardware() && gpu.reduced());
}

#[test]
#[ignore = "requires a GPU"]
fn many_frames_share_the_renderer_in_turn() {
    let mut rig = Rig::new();
    let mut gpus = rig.pair(2, Geometry::Perspective);
    run(&mut gpus, 11, fill_noise);
    run(&mut gpus, 12, |_, gpu| gpu.write(GP1, 0x0300_0000));
    for frame in 0..30 {
        run(&mut gpus, 100 + frame, |r, gpu| {
            // From nothing to more than one submission.
            for _ in 0..(frame % 6) * 60 {
                random_command(r, gpu);
                if r.below(4) == 0 {
                    random_transfer(r, gpu);
                }
            }
            present(gpu);
        });
        // Submit without showing, as a frontend that skips frames.
        if frame % 3 == 0 {
            rig.draw(&mut gpus[1]);
        } else {
            rig.assert_same_frame(&mut gpus, &format!("frame {frame}"));
        }
    }
    rig.assert_same_surface(&mut gpus, "after all frames");
}

/// The frontend's own drawing shares the context with ours.
#[test]
#[ignore = "requires a GPU"]
fn opengl_state_of_the_frontend_neither_disturbs_us_nor_changes() {
    if api() == HardwareApi::Vulkan {
        eprintln!("skipped: this needs PSX_GPU=gles");
        return;
    }
    fn visit<T: 'static>(
        rig: &mut Rig,
        gpu: &mut Gpu,
        visit: impl FnOnce(&mut Gpu, &mut Gles, &GlesContext) -> T + 'static,
    ) -> T {
        rig.visit(gpu, |frame, gpu| {
            let result = frame.with_renderer(&DISPLAY, |mut access| {
                let (renderer, context) = access.get::<GlesContext, Gles>().unwrap();
                Ok(visit(gpu, renderer, context))
            })?;
            frame.render(&DISPLAY, gpu)?;
            Ok(result)
        })
    }
    let mut rig = Rig::new();
    for hardware in [false, true] {
        let mut gpu = rig.console(1, Geometry::Console, hardware);
        let mut r = Random(6);
        fill_noise(&mut r, &mut gpu);
        gpu.write(GP1, 0x0300_0000);
        rig.play(&mut r, &mut gpu, 1);
        for _ in 0..20 {
            random_command(&mut r, &mut gpu);
        }
        present(&mut gpu);
        let before = visit(&mut rig, &mut gpu, |gpu, renderer, context| {
            let gl = context.gl();
            foreign::upset(gl);
            let before = foreign::state(gl);
            gpu.draw_on(&mut (renderer, context)).unwrap();
            assert_eq!(before, foreign::state(gl), "after drawing");
            before
        });
        // That has also shown a picture.
        let Screen(pixels, width, height) = rig.0.video.inner().clone();
        assert_shows_native(&gpu, &(pixels, width, height), 1);
        let after = visit(&mut rig, &mut gpu, |_, _, context| {
            foreign::state(context.gl())
        });
        assert_eq!(before, after, "after showing");
        rig = Rig::new();
    }
}

/// A backdrop, a scene of 600 textured triangles and some smoke, at 320x240.
fn typical_frame(r: &mut Random, gpu: &mut Gpu) {
    send(gpu, &[0xe300_0000, 0xe400_0000 | 319 | (239 << 10)]);
    send(
        gpu,
        &[0xe500_0000, 0xe100_060a, 0x0200_0000, 0, 0x00f0_0140],
    );
    for x in [0, 160] {
        send(gpu, &[0x6500_0000, x, 0x7a00_0000, 160 | (240 << 16)]);
    }
    for _ in 0..600 {
        let [x, y] = [r.below(290), r.below(210)];
        send(gpu, &[0x3400_0000 | (r.next() & 0xff_ffff)]);
        for i in 0..3 {
            let corner = (x + r.below(30)) | ((y + r.below(30)) << 16);
            let uv = (r.next() & 0x3f3f) | [0x7a00_0000, 0x010a_0000, 0][i];
            send(gpu, &[corner, uv]);
            if i < 2 {
                send(gpu, &[r.next() & 0xff_ffff]);
            }
        }
    }
    for _ in 0..40 {
        let at = r.below(256) | (r.below(176) << 16);
        send(gpu, &[0x6680_8080, at, 0x7a00_0000, 64 | (64 << 16)]);
    }
}

/// For devices without games at hand. Run it alone, with `--nocapture`. This
/// is the time to draw a frame, without that to show it. Software also has to
/// copy its picture to the GPU then.
#[test]
#[ignore = "measures time on a GPU"]
fn time_typical_frames() {
    const FRAMES: u32 = 60;
    let mut rig = Rig::new();
    let about = rig.visit(&mut Gpu::default(), |frame, gpu| {
        draw(frame, gpu, |renderer| renderer.describe())
    });
    eprintln!("{about}");
    let wait = |rig: &mut Rig, gpu: &mut Gpu| {
        rig.visit(gpu, |frame, gpu| {
            draw(frame, gpu, |renderer| renderer.finish())
        });
    };
    let mut time = |shift, hardware| {
        let mut gpu = Gpu::default();
        gpu.enhance_picture(Settings {
            shift,
            hardware,
            ..Settings::default()
        });
        let mut r = Random(1);
        fill_noise(&mut r, &mut gpu);
        gpu.write(GP1, 0x0300_0000);
        gpu.write(GP1, 0x0800_0001);
        // Shaders and buffers are ready after some frames.
        let mut start = std::time::Instant::now();
        for frame in 0..FRAMES + 10 {
            if frame == 10 {
                if hardware {
                    wait(&mut rig, &mut gpu);
                }
                start = std::time::Instant::now();
            }
            typical_frame(&mut r, &mut gpu);
            present(&mut gpu);
            if hardware {
                rig.draw(&mut gpu);
            }
        }
        if hardware {
            wait(&mut rig, &mut gpu);
        }
        let shown = 1 << gpu.canvas.enhanced.as_ref().map_or(0, |e| e.shift());
        (
            start.elapsed().as_secs_f64() * 1000. / f64::from(FRAMES),
            shown,
            gpu.has_hardware(),
        )
    };
    let (console, ..) = time(0, false);
    eprintln!("console alone: {console:.2} ms per frame");
    for shift in 1..=3 {
        for hardware in [false, true] {
            if !hardware && shift > MAX_SOFTWARE_SHIFT {
                continue;
            }
            let (total, scale, used) = time(shift, hardware);
            let who = if used { "GPU" } else { "software" };
            eprintln!("{scale}x {who}: {:.2} ms more", total - console);
        }
    }
}
