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

#[test]
fn video_scale_follows_the_resolution_through_reset_and_restore() {
    assert_eq!(Gpu::default().video_scale(), 1);
    for (shift, scale) in [(0, 1), (1, 2), (2, 4)] {
        let mut gpu = Gpu::default();
        gpu.enhance_picture(Settings {
            shift,
            geometry: Geometry::Perspective,
            ..Settings::default()
        });
        assert_eq!(gpu.video_scale(), scale);
        gpu.write(GP1, 0);
        assert_eq!(gpu.video_scale(), scale);
        gpu.adopt(Gpu::default());
        assert_eq!(gpu.video_scale(), scale);
    }
}

fn scaled(gpu: &mut Gpu, x: usize, y: usize) -> u16 {
    gpu.scaled(x, y)
}

/// The console's picture survives as the top-left subpixel of every pixel.
fn assert_contains_native(gpu: &mut Gpu, context: &str) {
    let shift = gpu.enhanced.as_ref().unwrap().shift();
    let surface = gpu.enhanced.as_mut().unwrap().pixels();
    for (y, native) in gpu.vram.as_chunks::<1024>().0.iter().enumerate() {
        let row = &surface[y << (10 + 2 * shift)..][..1024 << shift];
        let row = row.iter().step_by(1 << shift);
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
    random_command_within(r, gpu, 500);
}

// `right` is the least right edge of the drawing area, of 640 at most if
// draws are to leave textures alone.
fn random_command_within(r: &mut Random, gpu: &mut Gpu, right: u32) {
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
            0xe400_0000 | (right + r.below(140)) | ((300 + r.below(212)) << 10),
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
            assert_contains_native(&mut gpu, &format!("scale {}, round {round}", 1 << shift));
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
    let width = |y: usize| (0..64).filter(|&x| scaled(&mut gpu, x, y) != 0).count();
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
    // The GTE can also have put the corners exactly on these pixels.
    let ways = [Geometry::Console, Geometry::Precise, Geometry::Perspective];
    for (uv, geometry) in quads.into_iter().flat_map(|uv| ways.map(|way| (uv, way))) {
        let mut gpu = corrected(2, geometry);
        send(&mut gpu, &[0xe400_0000 | 1023 | (511 << 10)]);
        send(&mut gpu, &[0xa000_0000, 640, 17 | (17 << 16)]);
        for i in 0..(17 * 17_u32).div_ceil(2) {
            send(&mut gpu, &[(2 * i + 1) | ((2 * i + 2) << 16)]);
        }
        let page = 10 | (2 << 7);
        send(&mut gpu, &[0x2d00_0000]);
        for (i, uv) in uv.into_iter().enumerate() {
            let [x, y] = [i & 1, i >> 1].map(|v| 16. * v as f64);
            send_vertex(&mut gpu, x, y, 500.);
            send(&mut gpu, &[uv | if i == 1 { page << 16 } else { 0 }]);
        }
        for y in 0..64 {
            for x in 0..64 {
                let native = gpu.vram[(y / 4) * 1024 + x / 4];
                assert_ne!(native, 0);
                assert_eq!(scaled(&mut gpu, x, y), native, "({x}, {y})");
            }
        }
    }
}

/// Every pixel's block repeats its native pixel.
fn assert_replicates_native(gpu: &mut Gpu, context: &str) {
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
    assert_replicates_native(&mut gpu, "axis-aligned draws");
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
        for pixel in gpu.enhanced.as_mut().unwrap().pixels() {
            hash.update(&pixel.to_le_bytes());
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
    assert_eq!((gpu.vram[0], scaled(&mut gpu, 0, 0)), (0x001f, 0x03e0));
    // Once the program invalidates the cache, both agree.
    send(&mut gpu, &[0x0100_0000]);
    send(&mut gpu, &sprite);
    assert_eq!((gpu.vram[0], scaled(&mut gpu, 0, 0)), (0x03e0, 0x03e0));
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
            let copy = scaled(&mut gpu, (2040 + x) & 2047, (1016 + y) & 1023);
            assert_eq!(copy, scaled(&mut gpu, 128 + x, y));
        }
    }
    // Reading ahead of the writes, up or left, cannot lose detail either.
    let before = scaled(&mut gpu, 128, 1);
    assert_ne!(scaled(&mut gpu, 143, 0), scaled(&mut gpu, 143, 1));
    send(&mut gpu, &[0x8000_0000, 64, 63, 8 | (8 << 16)]);
    assert_eq!(scaled(&mut gpu, 126, 1), before);
    assert_ne!(scaled(&mut gpu, 141, 0), scaled(&mut gpu, 141, 1));
    send(&mut gpu, &[0x8000_0000, 63, 64, 8 | (8 << 16)]);
    assert_contains_native(&mut gpu, "overlap");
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

fn upload(r: &mut Random, gpu: &mut Gpu, pixels: u32) {
    let (x, y) = (r.below(1024), r.below(512));
    send(gpu, &[0xa000_0000, x | (y << 16), 32 | (pixels / 32) << 16]);
    (0..pixels / 2).for_each(|_| send(gpu, &[r.next()]));
}

#[test]
fn any_number_of_threads_draws_the_same_picture() {
    let picture = |threads: usize| {
        let mut gpu = Gpu::default();
        gpu.enhance_picture(Settings {
            shift: 1,
            geometry: Geometry::Perspective,
            deinterlace: true,
            ..Settings::default()
        });
        gpu.enhanced.as_mut().unwrap().set_threads(threads);
        let mut r = Random(2024);
        fill_noise(&mut r, &mut gpu);
        let mut frames = blake3::Hasher::new();
        for mode in [1, 0x27, 0x11, 0x21, 0x27, 0x40] {
            gpu.write(GP1, 0x0300_0000);
            gpu.write(GP1, 0x0800_0000 | mode);
            for _ in 0..3 {
                gpu.write(GP1, 0x0500_0000 | r.below(1024) | (r.below(512) << 10));
                for i in 0..40 {
                    // Overlapping copies, draws into textures and uploads.
                    random_command_within(&mut r, &mut gpu, 1023);
                    if i % 4 == 0 {
                        upload(&mut r, &mut gpu, 32 * 32);
                    }
                    gpu.advance(u64::from(r.below(8000)));
                }
                // Show one that is not finished, and then finish it.
                let sent = r.below(64 * 200);
                send(
                    &mut gpu,
                    &[0xa000_0000, r.below(512 << 16), 200 << 16 | 128],
                );
                (0..sent).for_each(|_| send(&mut gpu, &[r.next()]));
                present(&mut gpu);
                (sent..64 * 200).for_each(|_| send(&mut gpu, &[r.next()]));
                let (pixels, width, height) = gpu.enhanced_frame();
                assert_eq!(pixels.len(), width * height);
                for pixel in pixels {
                    frames.update(&pixel.to_le_bytes());
                }
            }
        }
        (gpu.enhanced.as_mut().unwrap().pixels(), frames.finalize())
    };
    let expected = picture(0);
    for threads in [1, 2, 3, 8] {
        assert!(picture(threads) == expected, "{threads} threads");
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

const CYCLES_PER_LINE: u64 = 2146;

// A bar moves on every field, as in a 60 fps game that only draws the rows
// of the next field. Returns whether any presented picture mixes positions.
fn combs(deinterlace: bool, upload: bool, lines_before_drawing: u64) -> bool {
    let mut gpu = Gpu::default();
    gpu.enhance_picture(Settings {
        shift: 1,
        deinterlace,
        ..Settings::default()
    });
    gpu.write(GP1, 0x0300_0000);
    gpu.write(GP1, 0x0800_0027);
    send(&mut gpu, &[0xe300_0000, 0xe400_0000 | (479 << 10) | 639]);
    present(&mut gpu);
    let mut combed = false;
    for field in 0..6 {
        let left = 64 + 32 * field;
        gpu.advance(lines_before_drawing * CYCLES_PER_LINE);
        send(&mut gpu, &[0x0200_0000, 0, (480 << 16) | 640]);
        send(&mut gpu, &[0x60ff_ffff, left, (480 << 16) | 32]);
        if upload {
            // All but the last word of white rows in both fields.
            send(&mut gpu, &[0xa000_0000, 0, (480 << 16) | 16]);
            send(&mut gpu, &[0x7fff_7fff; 16 * 480 / 2 - 1]);
        }
        present(&mut gpu);
        gpu.write(GP1, 0x0100_0000);
        let (pixels, width, _) = gpu.enhanced_frame();
        let rows: Vec<_> = pixels.chunks_exact(width).skip(8).take(900).collect();
        // Weaving shows a drawn row when its field is next on screen.
        let shown = pixels.iter().any(|&pixel| pixel != 0);
        assert!(shown || !deinterlace, "field {field}");
        assert_eq!(rows[0][16] != 0, upload, "upload in field {field}");
        combed |= rows.iter().any(|row| row != &rows[0]);
    }
    combed
}

#[test]
fn deinterlaced_pictures_show_one_moment() {
    assert!(combs(false, false, 0), "the console weaves two fields");
    assert!(!combs(true, false, 0));
    assert!(!combs(true, true, 0), "during an upload");
    assert!(!combs(true, false, 130), "drawing while lines are shown");
}

#[test]
fn deinterlaced_pictures_are_complete_at_vertical_blank() {
    let mut gpu = Gpu::default();
    gpu.enhance_picture(Settings {
        shift: 1,
        deinterlace: true,
        ..Settings::default()
    });
    gpu.write(GP1, 0x0300_0000);
    gpu.write(GP1, 0x0800_0027);
    // The display ends long before the picture is presented.
    gpu.write(GP1, 0x0700_0000 | 40 | (200 << 10));
    present(&mut gpu);
    send(&mut gpu, &[0x02ff_ffff, 0, (480 << 16) | 640]);
    // From line 256 past line 200 of the next field.
    gpu.advance((263 - 256 + 220) * CYCLES_PER_LINE);
    send(&mut gpu, &[0x0200_0000, 0, (480 << 16) | 640]);
    present(&mut gpu);
    let (pixels, width, height) = gpu.enhanced_frame();
    assert_eq!(height, 640);
    assert!(pixels.chunks_exact(width).all(|row| row[width / 2] != 0));
}

#[test]
fn deinterlacing_doubles_rows_that_both_fields_share() {
    let mut gpu = Gpu::default();
    gpu.enhance_picture(Settings {
        shift: 1,
        deinterlace: true,
        ..Settings::default()
    });
    gpu.write(GP1, 0x0300_0000);
    gpu.write(GP1, 0x0800_0021);
    let mut r = Random(5);
    for _ in 0..4 {
        fill_noise(&mut r, &mut gpu);
        present(&mut gpu);
    }
    let (pixels, width, height) = gpu.enhanced_frame();
    assert_eq!(height, 960);
    for pair in pixels.chunks_exact(4 * width).take(200) {
        assert!(pair[..2 * width] == pair[2 * width..]);
    }
}

#[test]
fn deinterlacing_leaves_other_modes_and_the_console_alone() {
    let mut gpus = [false, true].map(|deinterlace| {
        let mut gpu = Gpu::default();
        gpu.enhance_picture(Settings {
            shift: 1,
            deinterlace,
            ..Settings::default()
        });
        fill_noise(&mut Random(77), &mut gpu);
        gpu.write(GP1, 0x0300_0000);
        gpu
    });
    for mode in [1, 0x27, 0x20, 0x40, 0x11, 0x27, 0x37] {
        for gpu in &mut gpus {
            let mut r = Random(mode + 1);
            gpu.write(GP1, 0x0800_0000 | mode);
            for _ in 0..10 {
                random_command(&mut r, gpu);
            }
            present(gpu);
            present(gpu);
        }
        assert!(bytes(&gpus[0]) == bytes(&gpus[1]), "state in mode {mode:x}");
        assert!(gpus[0].frame() == gpus[1].frame(), "frame in mode {mode:x}");
    }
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
    assert_contains_native(&mut gpu, "abort");
}

#[test]
fn uploads_only_replace_the_detail_of_pixels_they_write() {
    // A diagonal edge has detail that the console's pixels lack.
    let detailed = || {
        let mut gpu = corrected(1, Geometry::Console);
        send(&mut gpu, &[0x20ff_ffff, 0, 64, 64 << 16]);
        let before = gpu.enhanced.as_mut().unwrap().pixels();
        (gpu, before)
    };
    let changed = |gpu: &mut Gpu, before: &[u16]| -> Vec<[usize; 2]> {
        let after = gpu.enhanced.as_mut().unwrap().pixels();
        let differs = |&i: &usize| before[i] != after[i];
        (0..before.len())
            .filter(differs)
            .map(|i| [i % 2048 / 2, i / 2048 / 2])
            .collect()
    };
    let whole = [0xa000_0000, 0, 64 | (64 << 16)];

    let (mut gpu, before) = detailed();
    send(&mut gpu, &whole);
    gpu.write(GP1, 0x0100_0000);
    assert_eq!(changed(&mut gpu, &before), [[0; 2]; 0], "nothing arrived");

    // One and a half rows arrive.
    let (mut gpu, before) = detailed();
    send(&mut gpu, &whole);
    (0..48).for_each(|_| send(&mut gpu, &[0x001f_001f]));
    gpu.write(GP1, 0x0100_0000);
    let seen = changed(&mut gpu, &before);
    assert!(seen.contains(&[63, 0]) && seen.contains(&[31, 1]));
    assert!(seen.iter().all(|&[x, y]| y == 0 || y == 1 && x < 32));

    // Another state takes over before the rest arrives.
    let mut gpu = corrected(1, Geometry::Console);
    let saved = bytes(&gpu);
    send(&mut gpu, &whole);
    (0..64 * 16).for_each(|_| send(&mut gpu, &[0x001f_001f]));
    gpu.adopt(decode(&saved).unwrap());
    send(&mut gpu, &[0x20ff_ffff, 0, 64, 64 << 16]);
    let before = gpu.enhanced.as_mut().unwrap().pixels();
    gpu.write(GP1, 0x0100_0000);
    assert_eq!(changed(&mut gpu, &before), [[0; 2]; 0], "restored");

    // The mask protects the rows that it covers.
    let (mut gpu, _) = detailed();
    send(
        &mut gpu,
        &[0xe600_0001, 0xa000_0000, 10 << 16, 64 | (10 << 16)],
    );
    (0..320).for_each(|_| send(&mut gpu, &[0x7c00_7c00]));
    let before = gpu.enhanced.as_mut().unwrap().pixels();
    send(&mut gpu, &[0xe600_0002]);
    send(&mut gpu, &whole);
    (0..64 * 32).for_each(|_| send(&mut gpu, &[0x001f_001f]));
    let seen = changed(&mut gpu, &before);
    assert!(seen.contains(&[0, 9]) && seen.contains(&[0, 20]));
    assert!(seen.iter().all(|&[_, y]| !(10..20).contains(&y)));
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
    assert_contains_native(&mut gpu, "restored");
    assert_frame_contains_native(&gpu, 1);
    present(&mut gpu);
    assert_frame_contains_native(&gpu, 1);
    gpu.reset();
    assert_contains_native(&mut gpu, "reset");
    assert_frame_contains_native(&gpu, 1);
}

fn corrected(shift: u32, geometry: Geometry) -> Gpu {
    let mut gpu = Gpu::default();
    gpu.enhance_picture(Settings {
        shift,
        geometry,
        ..Settings::default()
    });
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
    assert_eq!(scaled(&mut gpu, left, top), 0x7fff);
    assert_eq!(scaled(&mut gpu, left - 1, top), 0);
    assert_eq!(scaled(&mut gpu, left, top - 1), 0);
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
            assert_eq!(scaled(&mut gpu, x, y), 0x7fff, "({x}, {y})");
        }
    }
    assert_eq!(
        [scaled(&mut gpu, 41, 100), scaled(&mut gpu, 363, 100)],
        [0; 2]
    );
}

/// Texel halfway along the top of a triangle whose right corner is 4 times
/// as far away as the others. Texels hold their own column.
fn halfway(geometry: Geometry, far: f64) -> u16 {
    let mut gpu = corrected(1, geometry);
    for (i, texel) in gpu.vram.iter_mut().enumerate() {
        *texel = (i % 1024).saturating_sub(640) as u16;
    }
    let enhanced = gpu.enhanced.as_mut().unwrap();
    enhanced.touch([0, 0, 1024, 512]);
    send(&mut gpu, &[0x2580_8080]);
    send_vertex(&mut gpu, 0., 0., 100.);
    send(&mut gpu, &[0]);
    send_vertex(&mut gpu, 128., 0., far);
    send(&mut gpu, &[0x010a_0000 | 128]);
    send_vertex(&mut gpu, 0., 128., 100.);
    send(&mut gpu, &[0]);
    scaled(&mut gpu, 128, 0)
}

#[test]
fn textures_follow_depth_only_when_asked() {
    assert_eq!(halfway(Geometry::Precise, 400.), 64);
    // (0 / 100 + 128 / 400) / (1 / 100 + 1 / 400) = 25.6
    assert_eq!(halfway(Geometry::Perspective, 400.), 26);
    assert_eq!(halfway(Geometry::Perspective, 100.), 64);
}

// A receding floor with a gradient for a texture, and one corner that has no
// depth.
fn floor(geometry: Geometry, unknown: Option<usize>, corners: usize) -> Gpu {
    let mut gpu = corrected(1, geometry);
    send(&mut gpu, &[0xa000_0000, 640, 256 | (1 << 16)]);
    for i in 0..128 {
        send(&mut gpu, &[(2 * i + 1) | ((2 * i + 2) << 16)]);
    }
    let page = 10 | (2 << 7);
    send(&mut gpu, &[0x2d00_0000]);
    for i in 0..corners {
        let (x, y) = ([80., 120., 10., 190.][i], [10., 10., 100., 100.][i]);
        let z = if i < 2 { 2000. } else { 400. };
        if unknown == Some(i) {
            send(&mut gpu, &[x as u32 | (y as u32) << 16]);
        } else {
            send_vertex(&mut gpu, x, y, z);
        }
        let u = if i & 1 == 0 { 0 } else { 255 };
        send(&mut gpu, &[u | if i == 1 { page << 16 } else { 0 }]);
    }
    gpu
}

fn surface(gpu: &mut Gpu) -> Vec<u16> {
    gpu.enhanced.as_mut().unwrap().pixels()
}

#[test]
fn both_halves_of_a_quad_map_their_texture_the_same_way() {
    let linear = |unknown| surface(&mut floor(Geometry::Precise, unknown, 4));
    let mut deep = floor(Geometry::Perspective, None, 4);
    assert!(surface(&mut deep) != linear(None));
    for unknown in 0..4 {
        let mut gpu = floor(Geometry::Perspective, Some(unknown), 4);
        assert!(surface(&mut gpu) == linear(Some(unknown)), "{unknown}");
    }
}

#[test]
fn half_a_quad_is_drawn_even_if_the_rest_never_arrives() {
    for abort in [0, 0x0100_0000] {
        let mut gpu = floor(Geometry::Perspective, None, 3);
        assert_eq!(scaled(&mut gpu, 160, 60), 0);
        gpu.write(0x1f80_1814, abort);
        assert_ne!(scaled(&mut gpu, 160, 60), 0);
    }
    // The console leaves out only the half that is too large.
    let mut gpu = floor(Geometry::Perspective, None, 3);
    send_vertex(&mut gpu, 10., 600., 400.);
    send(&mut gpu, &[255]);
    assert_ne!(scaled(&mut gpu, 160, 60), 0);
    // A restored console has drawn it already, without the detail.
    let mut gpu = floor(Geometry::Perspective, None, 3);
    gpu.adopt(decode(&bytes(&gpu)).unwrap());
    assert_replicates_native(&mut gpu, "restored half");
    gpu.write(0x1f80_1814, 0x0100_0000);
    assert_replicates_native(&mut gpu, "aborted half");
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
    send(&mut gpu, &[0x000a_0032, 0x0032_000a]);
    assert_contains_native(&mut gpu, "restored command");
    assert_eq!(scaled(&mut gpu, 20, 20), 0x7fff);
}

#[test]
fn a_restored_quad_finishes_with_the_corners_of_its_first_half() {
    let mut saved = Gpu::default();
    let first = [0x28ff_ffff, 0x000a_000a, 0x000a_0032, 0x0032_000a];
    send(&mut saved, &[0xe400_0000 | 1023 | (511 << 10)]);
    send(&mut saved, &first);
    let mut gpu = corrected(1, Geometry::Precise);
    gpu.adopt(decode(&bytes(&saved)).unwrap());
    send(&mut gpu, &[0x0032_0032]);
    assert_contains_native(&mut gpu, "restored quad");
    assert_eq!(scaled(&mut gpu, 80, 80), 0x7fff);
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
        let mut words = vec![((op << 24) | (r.next() & 0xff_ffff), Tag::default())];
        for i in 0..3 + quad {
            if i > 0 && op & 16 != 0 {
                words.push((r.next() & 0xff_ffff, Tag::default()));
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
            let known = r.below(4) != 0;
            words.push((packed, if known { tag } else { Tag::default() }));
            if op & 4 != 0 {
                words.push((r.next() & 0x7fff_ffff, Tag::default()));
            }
        }
        for (word, tag) in words {
            gpu.tag(tag);
            send(&mut gpu, &[word]);
            send(&mut stock, &[word]);
        }
    }
    assert!(gpu.vram == stock.vram);
    assert!(bytes(&gpu) == bytes(&stock));
}

/// Needs a physical GPU: `mise run test:hardware`.
#[cfg(feature = "hardware")]
mod hardware {
    use super::*;

    fn pair(shift: u32, geometry: Geometry) -> [Gpu; 2] {
        [false, true].map(|hardware| pair_member(shift, geometry, hardware))
    }

    fn pair_member(shift: u32, geometry: Geometry, hardware: bool) -> Gpu {
        let mut gpu = Gpu::default();
        gpu.enhance_picture(Settings {
            shift,
            geometry,
            hardware,
            deinterlace: true,
        });
        assert_eq!(gpu.hardware_rendering(), hardware);
        gpu
    }

    fn assert_same_surface([software, hardware]: &mut [Gpu; 2], context: &str) {
        assert!(hardware.hardware_rendering(), "{context}: fell back");
        let a = software.enhanced.as_mut().unwrap().pixels();
        let b = hardware.enhanced.as_mut().unwrap().pixels();
        let width = 1024 << software.enhanced.as_ref().unwrap().shift();
        let differs = a.iter().zip(&b).position(|(a, b)| a != b);
        let at = differs.map(|i| (i % width, i / width, a[i], b[i]));
        assert_eq!(at, None, "{context}: x, y, software, hardware");
    }

    fn assert_same_frame([software, hardware]: &[Gpu; 2], context: &str) {
        let (a, w, h) = software.enhanced_frame();
        let (b, width, height) = hardware.enhanced_frame();
        assert_eq!([w, h], [width, height], "{context}");
        let differs = a.iter().zip(b).position(|(a, b)| a != b);
        assert_eq!(differs.map(|i| (i % w, i / w)), None, "{context}");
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
    #[ignore = "requires a physical GPU"]
    fn both_renderers_draw_the_same_pixels() {
        for shift in 1..=3 {
            for seed in 1..=6 {
                let mut gpus = pair(shift, Geometry::Perspective);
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
                    assert_same_surface(&mut gpus, &context);
                }
            }
        }
    }

    #[test]
    #[ignore = "requires a physical GPU"]
    fn draws_into_textures_show_in_later_draws() {
        for seed in 1..=20 {
            let mut gpus = pair(1, Geometry::Perspective);
            run(&mut gpus, seed, fill_noise);
            run(&mut gpus, seed * 100, |r, gpu| {
                for _ in 0..200 {
                    random_command_within(r, gpu, 880);
                    random_projection(r, gpu);
                }
            });
            assert_same_surface(&mut gpus, &format!("seed {seed}"));
        }
    }

    #[test]
    #[ignore = "requires a physical GPU"]
    fn both_renderers_fill_the_whole_surface() {
        for shift in 1..=3 {
            let mut gpus = pair(shift, Geometry::Console);
            run(&mut gpus, 9, |r, gpu| {
                fill_noise(r, gpu);
                send(gpu, &[0xe400_0000 | 1023 | (511 << 10), 0xe100_0000]);
                // More layers than one batch holds.
                for i in 0..12 {
                    send(gpu, &[0x6210_2030 * (1 + (i & 1)), 0, 0x01ff_03ff]);
                }
                send(gpu, &[0x8000_0000, 0x0007_0009, 0x0101_0203, 0]);
            });
            assert_same_surface(&mut gpus, "layers and a copy of everything");
        }
    }

    #[test]
    #[ignore = "requires a physical GPU"]
    fn both_renderers_make_the_largest_copies() {
        for shift in 1..=3 {
            let mut gpus = pair(shift, Geometry::Console);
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
            assert_same_surface(&mut gpus, "copies of one half");
            run(&mut gpus, 10, |_, gpu| {
                // Everything onto itself, which only sets the mask.
                send(
                    gpu,
                    &[0xe600_0001, 0x8000_0000, 0x0007_0009, 0x0007_0009, 0],
                );
            });
            assert_same_surface(&mut gpus, "a copy of everything");
        }
    }

    #[test]
    #[ignore = "requires a physical GPU"]
    fn both_renderers_present_the_same_frames() {
        for shift in 1..=3 {
            // 320x240, 640x480i, 368x240 and 24-bit video.
            for mode in [1, 0x27, 0x40, 0x11] {
                let mut gpus = pair(shift, Geometry::Console);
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
                    assert_same_frame(&gpus, &context);
                }
                assert_same_surface(&mut gpus, "after presenting");
            }
        }
    }

    #[test]
    #[ignore = "requires a physical GPU"]
    fn restore_discards_work_in_progress() {
        let mut gpus = pair(1, Geometry::Console);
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
        assert_same_surface(&mut gpus, "restored");
        run(&mut gpus, 5, |_, gpu| present(gpu));
        assert_same_frame(&gpus, "restored");
    }

    #[test]
    #[ignore = "requires a physical GPU"]
    fn a_lost_gpu_hands_over_to_software() {
        // Software goes no further than 4x.
        for (shift, after) in [(1, 1), (3, 2)] {
            let mut gpu = pair_member(shift, Geometry::Console, true);
            let mut r = Random(8);
            fill_noise(&mut r, &mut gpu);
            // A loss shows when a picture is due, so turn the display on.
            gpu.write(GP1, 0x0300_0000);
            present(&mut gpu);
            assert!(gpu.hardware_rendering());
            gpu.enhanced.as_mut().unwrap().lose_hardware();
            random_command(&mut r, &mut gpu);
            present(&mut gpu);
            assert!(!gpu.hardware_rendering());
            assert_eq!(gpu.enhanced.as_ref().unwrap().shift(), after);
            assert_contains_native(&mut gpu, "handed over");
            assert_frame_contains_native(&gpu, after);
            random_command(&mut r, &mut gpu);
            present(&mut gpu);
            assert_contains_native(&mut gpu, "continued");
            assert_frame_contains_native(&gpu, after);
        }
    }
}
