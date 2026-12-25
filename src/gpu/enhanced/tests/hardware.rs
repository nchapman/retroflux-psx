//! Compares the GPU renderer with the software one.
use super::*;
use crate::DISPLAY;
use crate::gpu::Vulkan;
use retroflux_core::graphics::Api;
use retroflux_core::{VideoFrame, VideoSink};
use retroflux_graphics::vulkan::VkContext;
use retroflux_libretro::{HardwareApi, OffscreenVideo};
use retroflux_sdk::{
    AvInfo, Content, CoreError, CoreInfo, Emulator, FrameContext, PixelFormat, Step, Video,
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

    fn load(_: Content<'_>) -> Result<Self, CoreError> {
        Ok(Self)
    }
    fn av_info(&self) -> AvInfo {
        MODE.get().unwrap_or(size(320, 240))
    }
    fn reset(&mut self) {}
    fn run_frame(&mut self, frame: &mut FrameContext<'_>) -> Result<Step, CoreError> {
        VISIT.take().unwrap()(frame)?;
        Ok(Step::Continue)
    }
}

fn size(width: usize, height: usize) -> AvInfo {
    let [width, height] = [width, height].map(|v| v as u32);
    crate::mode(width, height, 2560, true)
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

struct Rig(TestHost<Visitor, OffscreenVideo<Screen>, AudioCount, LatestAv>);

impl Rig {
    fn new() -> Self {
        let video = OffscreenVideo::with_api(Screen::default(), HardwareApi::Vulkan);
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
        assert!(matches!(self.0.video.backend(), Some(Api::Vulkan(_))));
        *gpu = state.take().unwrap();
        result.take().unwrap()
    }

    fn draw(&mut self, gpu: &mut Gpu) {
        self.visit(gpu, |frame, gpu| draw(frame, gpu, |_, _| ()));
    }

    /// All of scaled VRAM.
    fn surface(&mut self, gpu: &mut Gpu) -> Vec<u16> {
        // It may be new to this renderer.
        self.draw(gpu);
        gpu.enhanced.as_mut().unwrap().complete();
        self.visit(gpu, |frame, gpu| {
            draw(frame, gpu, |renderer, context| renderer.surface(context))
        })
    }

    /// The presented picture as the frontend gets it.
    fn frame(&mut self, gpu: &mut Gpu) -> (Vec<u32>, usize, usize) {
        self.visit(gpu, |frame, gpu| {
            draw(frame, gpu, |_, _| ())?;
            let (width, height) = match gpu.picture() {
                Picture::Pixels(_, width, height) => (width, height),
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
        let mut gpu = Gpu::default();
        gpu.enhance_picture(Settings {
            shift,
            limited: false,
            geometry,
            hardware,
            deinterlace: true,
        });
        if hardware {
            assert!(!gpu.has_hardware());
            self.draw(&mut gpu);
            assert!(gpu.has_hardware() && !gpu.reduced());
        }
        gpu
    }

    fn assert_same_surface(&mut self, [software, hardware]: &mut [Gpu; 2], context: &str) {
        let a = software.enhanced.as_mut().unwrap().pixels();
        let b = self.surface(hardware);
        let width = 1024 << software.enhanced.as_ref().unwrap().shift();
        let differs = a.iter().zip(&b).position(|(a, b)| a != b);
        let at = differs.map(|i| (i % width, i / width, a[i], b[i]));
        assert_eq!(at, None, "{context}: x, y, software, hardware");
        assert_eq!(a.len(), b.len());
    }

    fn assert_same_frame(&mut self, [software, hardware]: &mut [Gpu; 2], context: &str) {
        let (a, w, h) = presented(software);
        let (b, width, height) = self.frame(hardware);
        assert_eq!([w, h], [width, height], "{context}");
        let differs = a.iter().zip(&b).position(|(a, b)| a != b);
        assert_eq!(differs.map(|i| (i % w, i / w)), None, "{context}");
    }

    /// Draw a frame, and check that it has the console's own pixels.
    fn play(&mut self, r: &mut Random, gpu: &mut Gpu, shift: u32) {
        for _ in 0..20 {
            random_command(r, gpu);
        }
        present(gpu);
        let frame = self.frame(gpu);
        assert_eq!(gpu.enhanced.as_ref().unwrap().shift(), shift);
        assert_contains_native_frame(gpu, &frame, shift);
    }
}

/// Have the renderer catch up, then do something with it.
fn draw<T>(
    frame: &mut FrameContext<'_>,
    gpu: &mut Gpu,
    visit: impl FnOnce(&mut Vulkan, &VkContext) -> T,
) -> Result<T, CoreError> {
    frame.with_renderer(&DISPLAY, |mut access| {
        let (renderer, context) = access.get::<VkContext, Vulkan>().unwrap();
        gpu.draw_on(renderer, context)?;
        Ok(visit(renderer, context))
    })
}

/// Let the renderer believe that storage buffers cannot be larger.
fn limit(rig: &mut Rig, bytes: u32) {
    rig.visit(&mut Gpu::default(), move |frame, gpu| {
        draw(frame, gpu, |renderer, _| renderer.limit_buffers(bytes))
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
#[ignore = "requires a Vulkan GPU"]
fn both_renderers_draw_the_same_pixels() {
    let mut rig = Rig::new();
    for shift in 1..=3 {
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
#[ignore = "requires a Vulkan GPU"]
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
#[ignore = "requires a Vulkan GPU"]
fn both_renderers_fill_the_whole_surface() {
    let mut rig = Rig::new();
    for shift in 1..=3 {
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
        rig.assert_same_surface(&mut gpus, "layers and a copy of everything");
    }
}

#[test]
#[ignore = "requires a Vulkan GPU"]
fn both_renderers_make_the_largest_copies() {
    let mut rig = Rig::new();
    for shift in 1..=3 {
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
        rig.assert_same_surface(&mut gpus, "copies of one half");
        run(&mut gpus, 10, |_, gpu| {
            // Everything onto itself, which only sets the mask.
            send(
                gpu,
                &[0xe600_0001, 0x8000_0000, 0x0007_0009, 0x0007_0009, 0],
            );
        });
        rig.assert_same_surface(&mut gpus, "a copy of everything");
    }
}

#[test]
#[ignore = "requires a Vulkan GPU"]
fn both_renderers_present_the_same_frames() {
    let mut rig = Rig::new();
    for shift in 1..=3 {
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
#[ignore = "requires a Vulkan GPU"]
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
#[ignore = "requires a Vulkan GPU"]
fn a_new_gpu_takes_over_in_the_middle_of_a_game() {
    for shift in [1, 3] {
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
            assert_contains_native_frame(&gpu, &frame, shift);
            let surface = rig.surface(&mut gpu);
            assert_surface_contains_native(&gpu, &surface, "handed over");
            rig.play(&mut r, &mut gpu, shift);
        }
    }
}

#[test]
#[ignore = "requires a Vulkan GPU"]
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
        // It may do better on the next one.
        rig = Rig::new();
        rig.play(&mut r, &mut gpu, wanted);
        assert!(gpu.has_hardware());
    }
}

#[test]
#[ignore = "requires a Vulkan GPU"]
fn running_out_of_memory_later_lowers_the_scale_and_keeps_the_picture() {
    for (wanted, shift, hardware) in [(3, 2, true), (2, 2, false)] {
        let mut rig = Rig::new();
        let mut gpu = rig.console(wanted, Geometry::Console, true);
        let mut r = Random(4);
        fill_noise(&mut r, &mut gpu);
        gpu.write(GP1, 0x0300_0000);
        rig.play(&mut r, &mut gpu, wanted);
        rig.visit(&mut gpu, |frame, gpu| {
            draw(frame, gpu, |renderer, _| renderer.use_up_memory())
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
#[ignore = "requires a Vulkan GPU"]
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
#[ignore = "requires a Vulkan GPU"]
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
            assert_contains_native_frame(core.system.gpu(), &(pixels, width, height), 1);
            sizes.insert(width);
        }
    }
    assert_eq!(sizes.len(), 4);
    assert_eq!(rig.0.video.readbacks(), 15);
}

#[test]
#[ignore = "requires a Vulkan GPU"]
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
        draw(frame, core.system.gpu_mut(), |renderer, _| {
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
#[ignore = "requires a Vulkan GPU"]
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
#[ignore = "requires a Vulkan GPU"]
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
