use super::super::Gpu;
use super::{Geometry, Settings};
use crate::precision::{Precise, Tag};
use retroflux_state::{State, decode, encode};

const GP0: u32 = 0x1f80_1810;
const GP1: u32 = 0x1f80_1814;

struct Random(u32);

impl Random {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0
    }
    fn below(&mut self, n: u32) -> u32 {
        (self.next() >> 8) % n
    }
}

fn send(gpu: &mut Gpu, words: &[u32]) {
    for &word in words {
        gpu.credit = 256;
        gpu.write(GP0, word);
    }
}

fn enhanced(shift: u32) -> Gpu {
    let mut gpu = Gpu::default();
    gpu.enhance_picture(Settings {
        shift,
        ..Settings::default()
    });
    gpu
}

fn scaled(gpu: &Gpu, x: usize, y: usize) -> u16 {
    gpu.scaled(x, y)
}

/// The console's picture survives as the top-left subpixel of every pixel.
fn assert_contains_native(gpu: &Gpu, context: &str) {
    let shift = gpu.enhanced.as_ref().unwrap().shift();
    let surface = &gpu.enhanced.as_ref().unwrap().surface;
    for (y, native) in gpu.vram.as_chunks::<1024>().0.iter().enumerate() {
        let row = surface.row(y << shift).iter().step_by(1 << shift);
        let differs = row.zip(native).position(|(a, b)| a != b);
        assert_eq!(differs, None, "{context}: first column of row {y}");
    }
}

fn point(r: &mut Random) -> u32 {
    // Mostly on screen, sometimes near the signed 11-bit wrap.
    let (x, y) = match r.below(8) {
        0 => (r.next(), r.next()),
        n if n < 4 => (r.below(200) + 100, r.below(200) + 40),
        _ => (r.below(700).wrapping_sub(30), r.below(560).wrapping_sub(20)),
    };
    (x & 0xffff) | (y << 16)
}

// Draw only left of the texture pages and invalidate the texture cache, which
// otherwise holds texels that a draw has already overwritten.
fn random_command(r: &mut Random, gpu: &mut Gpu) {
    let page = 10 + r.below(3) + 16 * r.below(2);
    let mode = page | (r.below(4) << 5) | (r.below(3) << 7);
    let clut = 0x7800 | (40 + r.below(10));
    let color = r.next() & 0xff_ffff;
    send(
        gpu,
        &[
            0x0100_0000,
            0xe100_0000 | mode | (r.below(2) << 9) | (r.below(4) << 12),
            0xe200_0000
                | if r.below(3) == 0 {
                    r.next() & 0xf_ffff
                } else {
                    0
                },
            0xe300_0000 | r.below(64) | (r.below(64) << 10),
            0xe400_0000 | (500 + r.below(140)) | ((300 + r.below(212)) << 10),
            0xe500_0000 | r.below(64) | (r.below(64) << 11),
            0xe600_0000 | r.below(4),
        ],
    );
    let op = match r.below(16) {
        0..=8 => 0x20 | r.below(32),
        9..=11 => 0x60 | r.below(32),
        12 | 13 => 0x40 | (r.below(32) & !8),
        14 => 0x02,
        _ => 0x80,
    };
    let mut words = vec![(op << 24) | color];
    match op {
        0x20..=0x3f => {
            for i in 0..3 + (op >> 3 & 1) {
                if i != 0 && op & 16 != 0 {
                    words.push(r.next());
                }
                words.push(point(r));
                if op & 4 != 0 {
                    let attribute = [clut, mode][usize::from(i == 1)];
                    words.push((r.next() & 0xffff) | (attribute << 16));
                }
            }
        }
        0x40..=0x5f => {
            words.push(point(r));
            if op & 16 != 0 {
                words.push(r.next());
            }
            words.push(point(r));
        }
        0x60..=0x7f => {
            words.push(point(r));
            if op & 4 != 0 {
                words.push((r.next() & 0xffff) | (clut << 16));
            }
            if op & 0x18 == 0 {
                words.push(r.below(200) | (r.below(200) << 16));
            }
        }
        2 => words.extend([r.next(), r.below(300) | (r.below(200) << 16)]),
        _ => words.extend([r.next(), r.next(), r.below(300) | (r.below(200) << 16)]),
    }
    send(gpu, &words);
}

fn fill_noise(r: &mut Random, gpu: &mut Gpu) {
    for pixel in &mut gpu.vram {
        let noise = r.next();
        *pixel = if noise >> 30 == 0 { 0 } else { noise as u16 };
    }
    gpu.rebuild_enhanced();
}

#[test]
fn every_scale_contains_the_native_picture_exactly() {
    for shift in 1..=3 {
        let mut r = Random(0x9e37_79b9 + shift);
        let mut gpu = enhanced(shift);
        fill_noise(&mut r, &mut gpu);
        for round in 0..6 {
            // Half the rounds draw only the hidden field.
            gpu.write(GP1, 0x0800_0000 | (0x24 * (round & 1)));
            for _ in 0..40 {
                random_command(&mut r, &mut gpu);
            }
            assert_contains_native(&gpu, &format!("scale {}, round {round}", 1 << shift));
        }
    }
}

#[test]
fn enhancement_never_changes_the_console() {
    let mut r = Random(7);
    let mut stock = Gpu::default();
    let mut other = enhanced(1);
    fill_noise(&mut Random(3), &mut stock);
    fill_noise(&mut Random(3), &mut other);
    for _ in 0..200 {
        let seed = r.next();
        random_command(&mut Random(seed), &mut stock);
        random_command(&mut Random(seed), &mut other);
        assert_eq!(stock.credit, other.credit);
    }
    assert!(bytes(&stock) == bytes(&other));
}

fn bytes(gpu: &Gpu) -> Vec<u8> {
    let mut bytes = vec![0; Gpu::SIZE];
    encode(gpu, &mut bytes).unwrap();
    bytes
}

#[test]
fn diagonal_edges_gain_subpixels() {
    let mut gpu = enhanced(2);
    send(&mut gpu, &[0xe400_0000 | 1023 | (511 << 10)]);
    send(&mut gpu, &[0x20ff_ffff, 0, 8, 8 << 16]);
    let width = |y: usize| (0..64).filter(|&x| scaled(&gpu, x, y) != 0).count();
    assert_eq!(
        (0..32).map(width).collect::<Vec<_>>(),
        (0..32).map(|y| 32 - y).collect::<Vec<_>>()
    );
}

#[test]
fn unscaled_sprites_keep_whole_texels_however_they_are_drawn() {
    // The same 16x16 image as a rectangle, a quad and a mirrored quad.
    let quads: [[u32; 4]; 3] = [
        [0, 16, 16 << 8, 16 | 16 << 8],
        [16, 0, 16 | 16 << 8, 16 << 8],
        [16 << 8, 16 | 16 << 8, 0, 16],
    ];
    for uv in quads {
        let mut gpu = enhanced(2);
        send(&mut gpu, &[0xe400_0000 | 1023 | (511 << 10)]);
        send(&mut gpu, &[0xa000_0000, 640, 17 | (17 << 16)]);
        for i in 0..(17 * 17_u32).div_ceil(2) {
            send(&mut gpu, &[(2 * i + 1) | ((2 * i + 2) << 16)]);
        }
        let page = 10 | (2 << 7);
        send(
            &mut gpu,
            &[
                0x2d00_0000,
                0,
                uv[0],
                16,
                uv[1] | (page << 16),
                16 << 16,
                uv[2],
                16 | (16 << 16),
                uv[3],
            ],
        );
        for y in 0..64 {
            for x in 0..64 {
                let native = gpu.vram[(y / 4) * 1024 + x / 4];
                assert_ne!(native, 0);
                assert_eq!(scaled(&gpu, x, y), native, "({x}, {y})");
            }
        }
    }
}

/// Every pixel's block repeats its native pixel.
fn assert_replicates_native(gpu: &Gpu, context: &str) {
    let shift = gpu.enhanced.as_ref().unwrap().shift();
    for y in 0..512 << shift {
        for x in 0..1024 << shift {
            let native = gpu.vram[(y >> shift) * 1024 + (x >> shift)];
            assert_eq!(scaled(gpu, x, y), native, "{context}: ({x}, {y})");
        }
    }
}

#[test]
fn fills_rectangles_and_lines_keep_the_shape_of_native_pixels() {
    let mut gpu = enhanced(1);
    fill_noise(&mut Random(5), &mut gpu);
    send(
        &mut gpu,
        &[0xe400_0000 | 1023 | (511 << 10), 0xe100_0200 | 10],
    );
    send(&mut gpu, &[0x0212_3456, 0x1f8_03f0, 0x0010_0020]);
    send(&mut gpu, &[0x62aa_3311, 0x0014_0015, 0x0009_000b]);
    send(
        &mut gpu,
        &[0x6480_8080, 0x0020_0040, 0x7800_1020, 0x0013_0017],
    );
    // Shaded and dithered, in every direction, including upward and steep.
    for end in [
        0x0064_00c8,
        0x0020_00c8,
        0x0064_0068,
        0x0010_0064,
        0x0064_0010,
    ] {
        send(&mut gpu, &[0x5000_00ff, 0x0064_0064, 0x00ff_8000, end]);
        send(&mut gpu, &[0x5220_ff00, end, 0x00ff_0040, 0x0064_0064]);
    }
    assert_replicates_native(&gpu, "axis-aligned draws");
}

#[test]
fn scaled_pixels_match_the_reviewed_reference() {
    // Update these only for an intended change to what is drawn.
    for (shift, expected) in [(1, "d655c9291d6d1116"), (2, "adfaa45501adc570")] {
        let mut r = Random(77);
        let mut gpu = enhanced(shift);
        fill_noise(&mut r, &mut gpu);
        for _ in 0..200 {
            random_command(&mut r, &mut gpu);
        }
        let mut hash = blake3::Hasher::new();
        for y in 0..512 << shift {
            let row = gpu.enhanced.as_ref().unwrap().surface.row(y);
            let bytes: Vec<_> = row.iter().flat_map(|p| p.to_le_bytes()).collect();
            hash.update(&bytes);
        }
        assert_eq!(&hash.finalize().to_hex()[..16], expected);
    }
}

#[test]
fn overwritten_textures_are_sampled_fresh() {
    let mut gpu = enhanced(1);
    send(&mut gpu, &[0xe400_0000 | 1023 | (511 << 10), 0xe100_010a]);
    let sprite = [0x7d00_0000, 0, 0];
    send(&mut gpu, &[0x0200_00ff, 640, 0x0010_0010]);
    send(&mut gpu, &sprite);
    send(&mut gpu, &[0x0200_ff00, 640, 0x0010_0010]);
    send(&mut gpu, &sprite);
    assert_eq!((gpu.vram[0], scaled(&gpu, 0, 0)), (0x001f, 0x03e0));
    // Once the program invalidates the cache, both agree.
    send(&mut gpu, &[0x0100_0000]);
    send(&mut gpu, &sprite);
    assert_eq!((gpu.vram[0], scaled(&gpu, 0, 0)), (0x03e0, 0x03e0));
}

#[test]
fn copies_carry_detail_unless_they_overlap_themselves() {
    let mut gpu = enhanced(1);
    send(&mut gpu, &[0xe400_0000 | 1023 | (511 << 10)]);
    send(&mut gpu, &[0x20ff_ffff, 64, 72, 64 | (8 << 16)]);
    send(
        &mut gpu,
        &[0x8000_0000, 64, 1020 | (508 << 16), 8 | (8 << 16)],
    );
    for y in 0..16 {
        for x in 0..16 {
            let copy = scaled(&gpu, (2040 + x) & 2047, (1016 + y) & 1023);
            assert_eq!(copy, scaled(&gpu, 128 + x, y));
        }
    }
    // Reading ahead of the writes, up or left, cannot lose detail either.
    let before = scaled(&gpu, 128, 1);
    assert_ne!(scaled(&gpu, 143, 0), scaled(&gpu, 143, 1));
    send(&mut gpu, &[0x8000_0000, 64, 63, 8 | (8 << 16)]);
    assert_eq!(scaled(&gpu, 126, 1), before);
    assert_ne!(scaled(&gpu, 141, 0), scaled(&gpu, 141, 1));
    send(&mut gpu, &[0x8000_0000, 63, 64, 8 | (8 << 16)]);
    assert_contains_native(&gpu, "overlap");
}

fn present(gpu: &mut Gpu) {
    let count = gpu.frame_count();
    while gpu.frame_count() == count {
        gpu.advance(gpu.cycles_until_event());
    }
}

fn assert_frame_contains_native(gpu: &Gpu, shift: u32) {
    let (native, w, h) = gpu.frame();
    let (pixels, width, height) = gpu.enhanced_frame();
    assert_eq!((width, height), (w << shift, h << shift));
    assert_eq!(pixels.len(), width * height);
    for y in 0..h {
        for x in 0..w {
            assert_eq!(
                pixels[(y << shift) * width + (x << shift)],
                native[y * w + x],
                "({x}, {y})"
            );
        }
    }
}

#[test]
fn scanout_follows_every_display_mode() {
    let mut r = Random(99);
    let mut gpu = enhanced(1);
    fill_noise(&mut r, &mut gpu);
    gpu.write(GP1, 0x0300_0000);
    for mode in [0, 1, 2, 3, 0x40, 0x10, 0x24, 0x27, 0x34, 8, 0x24] {
        gpu.write(GP1, 0x0800_0000 | mode);
        gpu.write(GP1, 0x0500_0000 | r.below(1024) | (r.below(512) << 10));
        for vertical in [16 | (256 << 10), 16 | (255 << 10), 24 | (258 << 10)] {
            gpu.write(GP1, 0x0700_0000 | vertical);
            for horizontal in [0x260 | (0xc60 << 12), 0x400 | (0x900 << 12)] {
                gpu.write(GP1, 0x0600_0000 | horizontal);
                random_command(&mut r, &mut gpu);
                present(&mut gpu);
                assert_frame_contains_native(&gpu, 1);
            }
        }
    }
    gpu.write(GP1, 0x0300_0001);
    present(&mut gpu);
    assert_frame_contains_native(&gpu, 1);
}

#[test]
fn unfinished_uploads_are_displayed_and_survive_an_abort() {
    let mut gpu = enhanced(1);
    gpu.write(GP1, 0x0300_0000);
    send(&mut gpu, &[0xa000_0000, 0, 320 | (240 << 16)]);
    for _ in 0..320 * 60 {
        send(&mut gpu, &[0x7fff_7fff]);
    }
    present(&mut gpu);
    assert_frame_contains_native(&gpu, 1);
    gpu.write(GP1, 0x0100_0000);
    assert_contains_native(&gpu, "abort");
}

#[test]
fn restore_and_reset_rebuild_the_picture_from_the_console() {
    let mut r = Random(1234);
    let mut gpu = enhanced(1);
    gpu.write(GP1, 0x0300_0000);
    fill_noise(&mut r, &mut gpu);
    present(&mut gpu);
    let saved = bytes(&gpu);
    let frame = gpu.frame().0.to_vec();
    for _ in 0..20 {
        random_command(&mut r, &mut gpu);
    }
    present(&mut gpu);
    gpu.adopt(decode(&saved).unwrap());
    assert!(bytes(&gpu) == saved);
    assert!(gpu.frame().0 == frame);
    assert_contains_native(&gpu, "restored");
    assert_frame_contains_native(&gpu, 1);
    present(&mut gpu);
    assert_frame_contains_native(&gpu, 1);
    gpu.reset();
    assert_contains_native(&gpu, "reset");
    assert_frame_contains_native(&gpu, 1);
}

fn corrected(shift: u32, geometry: Geometry) -> Gpu {
    let mut gpu = Gpu::default();
    gpu.enhance_picture(Settings { shift, geometry });
    send(&mut gpu, &[0xe400_0000 | 1023 | (511 << 10)]);
    gpu
}

/// Send a position that the GTE rounded down.
fn send_vertex(gpu: &mut Gpu, x: f64, y: f64, z: f64) {
    let word = (x.floor() as i32 as u32 & 0xffff) | ((y.floor() as i32 as u32) << 16);
    gpu.tag(Tag::new(word, Precise { x, y, z }));
    send(gpu, &[word]);
}

#[test]
fn precise_corners_move_edges_by_subpixels() {
    let mut gpu = corrected(2, Geometry::Precise);
    // Offsets move the unrounded position too.
    send(&mut gpu, &[0xe500_0000 | 100 | (50 << 11), 0x20ff_ffff]);
    for (x, y) in [(10.5, 10.25), (40.5, 10.25), (10.5, 40.25)] {
        send_vertex(&mut gpu, x, y, 100.);
    }
    let left = 4 * 110 + 2;
    let top = 4 * 60 + 1;
    assert_eq!(scaled(&gpu, left, top), 0x7fff);
    assert_eq!(scaled(&gpu, left - 1, top), 0);
    assert_eq!(scaled(&gpu, left, top - 1), 0);
    assert_eq!(gpu.vram[60 * 1024 + 110], 0x7fff);
}

#[test]
fn both_halves_of_a_quad_share_their_precise_edge() {
    let mut gpu = corrected(2, Geometry::Precise);
    send(&mut gpu, &[0x28ff_ffff]);
    for (x, y) in [(10.5, 10.5), (90.75, 10.5), (10.5, 90.25), (90.75, 90.25)] {
        send_vertex(&mut gpu, x, y, 100.);
    }
    for y in 42..361 {
        for x in 42..363 {
            assert_eq!(scaled(&gpu, x, y), 0x7fff, "({x}, {y})");
        }
    }
    assert_eq!([scaled(&gpu, 41, 100), scaled(&gpu, 363, 100)], [0; 2]);
}

/// Texel halfway along the top of a triangle whose right corner is 4 times
/// as far away as the others. Texels hold their own column.
fn halfway(geometry: Geometry, far: f64) -> u16 {
    let mut gpu = corrected(1, geometry);
    for (i, texel) in gpu.vram.iter_mut().enumerate() {
        *texel = (i % 1024).saturating_sub(640) as u16;
    }
    send(&mut gpu, &[0x2580_8080]);
    send_vertex(&mut gpu, 0., 0., 100.);
    send(&mut gpu, &[0]);
    send_vertex(&mut gpu, 128., 0., far);
    send(&mut gpu, &[0x010a_0000 | 128]);
    send_vertex(&mut gpu, 0., 128., 100.);
    send(&mut gpu, &[0]);
    scaled(&gpu, 128, 0)
}

#[test]
fn textures_follow_depth_only_when_asked() {
    assert_eq!(halfway(Geometry::Precise, 400.), 64);
    // (0 / 100 + 128 / 400) / (1 / 100 + 1 / 400) = 25.6
    assert_eq!(halfway(Geometry::Perspective, 400.), 26);
    assert_eq!(halfway(Geometry::Perspective, 100.), 64);
}

#[test]
fn restored_commands_do_not_inherit_precise_corners() {
    let mut saved = Gpu::default();
    send(
        &mut saved,
        &[0xe400_0000 | 1023 | (511 << 10), 0x20ff_ffff, 0x000a_000a],
    );
    let mut gpu = corrected(1, Geometry::Precise);
    send(&mut gpu, &[0x20ff_ffff]);
    send_vertex(&mut gpu, 10.5, 10.5, 100.);
    send_vertex(&mut gpu, 50.5, 10.5, 100.);
    gpu.adopt(decode(&bytes(&saved)).unwrap());
    // What a placeholder for an unknown word must not be mistaken for.
    gpu.project(Tag::new(
        0,
        Precise {
            x: 0.5,
            y: 0.5,
            z: 100.,
        },
    ));
    send(&mut gpu, &[0x000a_0032, 0x0032_000a]);
    assert_contains_native(&gpu, "restored command");
    assert_eq!(scaled(&gpu, 20, 20), 0x7fff);
}

#[test]
fn a_restored_quad_finishes_with_the_corners_of_its_first_half() {
    let mut saved = Gpu::default();
    let first = [0x28ff_ffff, 0x000a_000a, 0x000a_0032, 0x0032_000a];
    send(&mut saved, &[0xe400_0000 | 1023 | (511 << 10)]);
    send(&mut saved, &first);
    let mut gpu = corrected(1, Geometry::Precise);
    gpu.adopt(decode(&bytes(&saved)).unwrap());
    gpu.project(Tag::new(
        0,
        Precise {
            x: 0.5,
            y: 0.5,
            z: 100.,
        },
    ));
    send(&mut gpu, &[0x0032_0032]);
    assert_contains_native(&gpu, "restored quad");
    assert_eq!(scaled(&gpu, 80, 80), 0x7fff);
}

#[test]
fn any_precise_corners_leave_the_console_alone() {
    let mut r = Random(4242);
    let mut stock = Gpu::default();
    let mut gpu = corrected(2, Geometry::Perspective);
    send(&mut stock, &[0xe400_0000 | 1023 | (511 << 10)]);
    fill_noise(&mut r, &mut gpu);
    stock.vram = gpu.vram.clone();
    for _ in 0..1500 {
        let op = 0x20 | r.below(32);
        let quad = usize::from(op & 8 != 0);
        let mut words = vec![(op << 24) | (r.next() & 0xff_ffff)];
        for i in 0..3 + quad {
            if i > 0 && op & 16 != 0 {
                words.push(r.next() & 0xff_ffff);
            }
            let packed = point(&mut r);
            let mut near =
                |word: u32| f64::from(word as i16) + f64::from(r.below(1024)) / 256. - 2.;
            let vertex = Precise {
                x: near(packed),
                y: near(packed >> 16),
                z: 0.,
            };
            let z = f64::from(1 + (r.next() >> r.below(24).max(16)));
            let tag = Tag::new(packed, Precise { z, ..vertex });
            if r.below(4) != 0 {
                gpu.project(tag);
            }
            words.push(packed);
            if op & 4 != 0 {
                words.push(r.next() & 0x7fff_ffff);
            }
        }
        for word in words {
            // Recovery by position finds the projections.
            send(&mut gpu, &[word]);
            send(&mut stock, &[word]);
        }
        gpu.enhanced.as_mut().unwrap().vertices.next_frame();
    }
    assert!(gpu.vram == stock.vram);
    assert!(bytes(&gpu) == bytes(&stock));
}
