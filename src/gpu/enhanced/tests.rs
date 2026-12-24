use super::super::Gpu;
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
    gpu.enhance_resolution(shift);
    gpu
}

fn scaled(gpu: &Gpu, x: usize, y: usize) -> u16 {
    gpu.enhanced.as_ref().unwrap().surface.row(y)[x]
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

// Draw only left of the texture pages: within one draw, the console's
// texture cache can hold texels that the draw has already overwritten.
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
    send(&mut gpu, &[0x8000_0000, 64, 65, 8 | (8 << 16)]);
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
