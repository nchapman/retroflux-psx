use super::{Geometry, Gpu, Picture, Settings};
use crate::precision::{Precise, Tag};

#[test]
fn idle_status_observes_serviced_credit_not_elapsed_scan_clocks() {
    let mut gpu = Gpu {
        credit: -32,
        ..Default::default()
    };
    gpu.advance(32);
    assert_eq!(gpu.status() & (1 << 26), 0);
    gpu.advance(96);
    assert_ne!(gpu.status() & (1 << 26), 0);
}

#[test]
fn a_faster_gpu_is_done_sooner_and_saves_up_more() {
    for (shift, busy, saved) in [(0, 1000, 256), (3, 125, 2048)] {
        let mut gpu = Gpu {
            credit: -2000,
            ..Default::default()
        };
        gpu.speed_up(shift);
        assert_eq!(gpu.busy_clocks(), busy);
        for _ in 0..40 {
            gpu.advance(128);
        }
        assert_eq!((gpu.busy_clocks(), gpu.credit), (0, saved));
    }
}

#[test]
fn quiet_grid_preserves_draw_credit_and_dot_phase_through_the_first_issue() {
    for mode in 0..4 {
        let mut batch = Gpu {
            credit: -2047,
            ..Default::default()
        };
        batch.write(GP1, 0x0800_0000 | mode);
        batch.advance(29);
        send(&mut batch, &[0x1f00_0000]);
        assert_eq!(batch.quiet_clocks(), 1023 - 29);
        let mut single = batch.clone();
        for clocks in [1023 - 29, 1, 4000] {
            batch.advance(clocks);
            for _ in 0..clocks {
                single.advance(1);
            }
            assert!(snapshot(&batch) == snapshot(&single));
        }
        assert!(batch.irq_pending());
    }
}

const GP0: u32 = 0x1f80_1810;
const GP1: u32 = 0x1f80_1814;

fn send(gpu: &mut Gpu, words: &[u32]) {
    for &word in words {
        gpu.write(GP0, word);
    }
}

fn ready() -> Gpu {
    let mut gpu = Gpu::default();
    gpu.advance(128);
    gpu
}

#[test]
fn power_status_control_lanes_and_irq_acknowledge() {
    let mut gpu = Gpu::default();
    assert_eq!(gpu.read(GP1), 0x1480_2000);
    assert!(gpu.vblank());
    gpu.write(GP1, 0x0400_0003);
    gpu.write(GP1 + 3, 3);
    gpu.write(GP1, 0x0800_00ff);
    assert_eq!(gpu.read(GP1 + 2), 0x767f);
    gpu.write(GP0 + 3, 0x1f);
    assert!(gpu.irq_pending());
    assert_eq!(gpu.read(GP1) & 0x0500_0000, 0x0100_0000);
    gpu.write(GP1, 0x0100_0000);
    assert!(gpu.irq_pending());
    gpu.write(GP1, 0x0200_0000);
    assert!(!gpu.irq_pending());
    gpu.write(GP1, 0);
    assert_eq!(gpu.status(), 0x1480_2000);
}

#[test]
fn info_preserves_high_bits_and_unhandled_queries_preserve_data() {
    let mut gpu = ready();
    send(
        &mut gpu,
        &[0xe23a_bcde, 0xe300_0123, 0xe41f_ffff, 0xe53f_ffff],
    );
    for (query, expected) in [
        (5, 0x3fffff),
        (2, 0x3abcde),
        (3, 0x300123),
        (4, 0x3fffff),
        (7, 2),
        (9, 2),
    ] {
        gpu.write(GP1, 0x1000_0000 | query);
        assert_eq!(gpu.read(GP0), expected);
    }
    gpu.write(GP1, 0);
    assert_eq!(gpu.read(GP0), 2);
    gpu.write(GP1, 0x1000_0003);
    assert_eq!(gpu.read(GP0), 0);
}

#[test]
fn wrapping_upload_download_and_unpaired_halfwords() {
    let mut gpu = ready();
    // Odd width crosses the row boundary in the middle of a word.
    let origin = 0x01ff_03ff;
    send(
        &mut gpu,
        &[
            0xa000_0000,
            origin,
            0x20003,
            0x0002_0001,
            0x0004_0003,
            0x0006_0005,
        ],
    );
    assert_eq!(&gpu.canvas.vram[..2], &[5, 6]);
    assert_eq!(gpu.canvas.vram[1023], 4);
    send(
        &mut gpu,
        &[
            0xbf00_0000,
            origin,
            0x10001,
            0xeeee_7777,
            0xdf00_0000,
            origin,
            0x10001,
        ],
    );
    assert!(gpu.read_ready());
    assert_eq!(gpu.read(GP0), 0x0002_7777);
    assert!(!gpu.read_ready());
    send(&mut gpu, &[0xc000_0000, origin, 0x20003]);
    assert_eq!(gpu.read(GP0 + 2), 2);
    assert_eq!(gpu.read(GP0), 0x0004_0003);
    assert_eq!(gpu.read(GP0), 0x0006_0005);
    assert_eq!(gpu.read(GP0), 0);
}

#[test]
fn zero_size_read_quirk_and_abort_leave_completed_writes_intact() {
    let mut gpu = ready();
    send(&mut gpu, &[0xc000_0000, 0, 0]);
    assert!(!gpu.read_ready());
    send(&mut gpu, &[0xa000_0000, 0, 0, 0xffff_1234]);
    assert_eq!(gpu.status() & (1 << 26), 0);
    gpu.write(GP1, 0x0100_0000);
    send(&mut gpu, &[0xc000_0000, 0, 0x0200_0000]);
    assert_eq!(gpu.read(GP0), 0xffff_1234);
    assert!(gpu.read_ready());
    gpu.write(GP1, 0);
    assert!(!gpu.read_ready());
    assert_eq!(gpu.canvas.vram[0], 0x1234);
}

#[test]
fn masks_apply_to_upload_and_copy_but_not_fill() {
    let mut gpu = ready();
    send(
        &mut gpu,
        &[
            0xe600_0001,
            0xa000_0000,
            16,
            0x10001,
            7,
            0xe600_0003,
            0xa000_0000,
            16,
            0x10002,
            0x000a_000b,
            0x8000_0000,
            17,
            15,
            0x10002,
        ],
    );
    assert_eq!(&gpu.canvas.vram[15..18], &[0x800a, 0x8007, 0x800a]);
    send(&mut gpu, &[0x0200_00ff, 31, 0x10001]);
    assert_eq!(&gpu.canvas.vram[16..32], &[31; 16]);
    assert_eq!(gpu.canvas.vram[15], 0x800a);
    assert_eq!(gpu.canvas.vram[32], 0);
}

#[test]
fn fill_wraps_at_both_edges_of_vram() {
    let mut gpu = ready();
    // 48x2 pixels at (1008, 511).
    send(&mut gpu, &[0x0200_00ff, 511 << 16 | 1008, 2 << 16 | 48]);
    for (y, row) in gpu.canvas.vram.as_chunks::<1024>().0.iter().enumerate() {
        for (x, &pixel) in row.iter().enumerate() {
            let filled = [511, 0].contains(&y) && !(32..1008).contains(&x);
            assert_eq!(pixel, if filled { 31 } else { 0 }, "({x}, {y})");
        }
    }
    // The widest fill covers whole rows from any column.
    send(&mut gpu, &[0x0200_00ff, 5 << 16 | 512, 1 << 16 | 1023]);
    assert!(
        gpu.canvas.vram[5 * 1024..][..1024]
            .iter()
            .all(|&pixel| pixel == 31)
    );
    assert!(
        gpu.canvas.vram[6 * 1024..][..1024]
            .iter()
            .all(|&pixel| pixel == 0)
    );
}

#[test]
fn overlapping_copy_stages_128_pixels_at_a_time() {
    let mut gpu = ready();
    send(&mut gpu, &[0xa000_0000, 0, 0x10082]);
    for n in (0..130).step_by(2) {
        gpu.write(GP0, n | ((n + 1) << 16));
    }
    send(&mut gpu, &[0x9f00_0000, 0, 1, 0x10082]);
    assert_eq!(&gpu.canvas.vram[127..131], &[126, 127, 127, 129]);
    assert_eq!(gpu.status() & (1 << 26), 0);
    gpu.advance(128);
    assert_ne!(gpu.status() & (1 << 26), 0);
}

#[test]
fn readback_blocks_fifo_and_reset_discards_queued_irq() {
    let mut gpu = ready();
    send(&mut gpu, &[0xc000_0000, 0]);
    assert!(!gpu.dma_ready());
    gpu.write(GP0, 0x10002);
    assert!(gpu.dma_ready());
    send(&mut gpu, &[0x1f00_0000; 16]);
    assert!(!gpu.dma_ready());
    assert!(!gpu.can_write());
    gpu.advance(500);
    assert!(!gpu.irq_pending());
    let mut branch = gpu.clone();
    gpu.write(GP1, 0x0100_0000);
    gpu.advance(500);
    assert!(!gpu.irq_pending());
    branch.read(GP0);
    branch.advance(128);
    assert!(branch.irq_pending());
}

#[test]
fn quad_and_polyline_continuations_do_not_decode_coordinates_as_commands() {
    let mut gpu = ready();
    send(&mut gpu, &[0xe407_ffff, 0x2800_00ff, 0, 4, 0x40000]);
    assert!(!gpu.dma_ready());
    gpu.write(GP0, 0x40004);
    assert!(gpu.dma_ready());
    for y in 0..4 {
        assert_eq!(&gpu.canvas.vram[y * 1024..][..5], &[31, 31, 31, 31, 0]);
    }
    send(
        &mut gpu,
        &[0x4800_ff00, 0, 2, 0x1f02_0002, 0x5555_5555, 0x1f00_0000],
    );
    gpu.advance(512);
    assert_eq!(&gpu.canvas.vram[..4], &[992, 992, 992, 31]);
    assert!(gpu.irq_pending());
}

#[test]
fn sprite_texture_cache_and_masked_blending() {
    let mut gpu = ready();
    send(
        &mut gpu,
        &[
            0xe407_ffff,
            0xe100_0101,
            0xa000_0000,
            64,
            0x10002,
            0x8000_801f,
            0x6800_ff00,
            0,
            0x6f00_0000,
            0,
            0,
        ],
    );
    assert_eq!(gpu.canvas.vram[0], 0x8000 | 15 | (15 << 5));
    send(
        &mut gpu,
        &[
            0x68ff_0000,
            64,
            0x6d00_0000,
            1,
            0,
            0x0100_0000,
            0x6d00_0000,
            2,
            0,
        ],
    );
    assert_eq!(&gpu.canvas.vram[1..3], &[0x801f, 0x7c00]);
}

// The first two lines are both 3412 clocks, then the phase alternates.
fn at_line(n: u64) -> u64 {
    ((3412 * n + (n - 1) / 2) << 16).div_ceil(103_896)
}

#[test]
fn exact_blank_edges_field_parity_and_first_presentation() {
    let mut gpu = Gpu::default();
    let blank = (3212_u64 << 16).div_ceil(103_896);
    gpu.advance(blank - 1);
    assert!(!gpu.hblank());
    assert_eq!(gpu.cycles_until_event(), 1);
    gpu.advance(1);
    assert!(gpu.hblank());
    gpu.advance(at_line(16) - blank);
    assert!(!gpu.hblank());
    assert!(!gpu.vblank());
    gpu.advance(at_line(17) - at_line(16));
    assert_eq!(gpu.status() >> 31, 1);
    gpu.advance(at_line(256) - at_line(17));
    assert!(gpu.vblank());
    assert_eq!(gpu.frame_count(), 0);
    gpu.write(GP1, 0x0800_0025);
    gpu.advance(at_line(262) - at_line(256));
    assert_eq!(gpu.status() & (1 << 13), 0);
    gpu.advance(at_line(519) - at_line(262) - 1);
    assert_eq!(gpu.frame_count(), 0);
    gpu.advance(1);
    assert_eq!(gpu.frame_count(), 1);
    assert_eq!(gpu.frame().1, 320);
    assert_eq!(gpu.frame().2, 480);
    gpu.advance(at_line(525) - at_line(519));
    assert_eq!(gpu.scanline(), 0);
    assert_ne!(gpu.status() & (1 << 13), 0);
}

#[test]
fn rgb555_scanout_wraps_within_the_same_vram_row() {
    let mut gpu = ready();
    gpu.canvas.vram[1022] = 31;
    gpu.canvas.vram[1023] = 31 << 5;
    gpu.canvas.vram[0] = 31 << 10;
    gpu.write(GP1, 0x0300_0000);
    gpu.write(GP1, 0x0500_03ff);
    gpu.advance(at_line(519) - 128);
    assert_eq!(&gpu.frame().0[..3], &[0xf80000, 0x00f800, 0x0000f8]);
}

#[test]
fn scanout_preserves_previous_rows_and_wraps_24_bit_byte_stream() {
    let mut gpu = ready();
    send(
        &mut gpu,
        &[
            0xa000_0000,
            0,
            0x10002,
            0x7c00_001f,
            0xa000_0000,
            0x103fe,
            0x10004,
            0x4433_2211,
            0x8877_6655,
        ],
    );
    gpu.write(GP1, 0x0300_0000);
    gpu.advance(at_line(279) - 128);
    gpu.write(GP1, 0x0500_03ff);
    gpu.write(GP1, 0x0800_0010);
    gpu.advance(at_line(519) - at_line(279));
    let (pixels, w, h) = gpu.frame();
    assert_eq!((w, h), (256, 240));
    assert_eq!(&pixels[..2], &[0xf80000, 0x0000f8]);
    assert_eq!(&pixels[w..w + 2], &[0x112233, 0x445566]);
}

#[test]
fn batching_does_not_move_fifo_or_display_edges() {
    let mut gpu = Gpu::default();
    send(&mut gpu, &[0x0200_ff00, 0, 0x100_0100, 0x1f00_0000]);
    gpu.write(GP1, 0x0300_0000);
    let mut small = gpu.clone();
    let elapsed = at_line(520);
    gpu.advance(elapsed);
    for _ in 0..elapsed / 37 {
        small.advance(37);
    }
    small.advance(elapsed % 37);
    assert_eq!(gpu.frame(), small.frame());
    assert_eq!(gpu.frame().0[0], 0x00f800);
    assert_eq!(gpu.dot_clocks(), ((elapsed * 103_896) >> 16) / 10);
    assert_eq!(gpu.dot_clocks(), small.dot_clocks());
    assert_eq!(gpu.cycles_until_event(), small.cycles_until_event());
    assert_eq!(gpu.status(), small.status());
    assert!(gpu.irq_pending());
}

#[test]
fn drawing_mode_disable_gate_and_clipped_signed_offset() {
    let mut gpu = ready();
    gpu.write(GP0, 0xe100_0fff);
    assert_eq!(gpu.status() & 0x87ff, 0x7ff);
    gpu.write(GP1, 0x0900_0001);
    gpu.write(GP0, 0xe100_0800);
    assert_eq!(gpu.status() & 0x87ff, 0x8000);
    gpu.write(GP1, 0x0900_0000);
    // GP1(09) alone does not change the current draw mode.
    assert_ne!(gpu.status() & 0x8000, 0);
    send(
        &mut gpu,
        &[
            0xe100_0800,
            0xe300_0001,
            0xe400_0002,
            0xe500_07ff,
            0x60ff_ffff,
            0,
            0x0002_0005,
        ],
    );
    assert_eq!(gpu.status() & 0x8000, 0);
    assert_eq!(&gpu.canvas.vram[..4], &[0, 0x7fff, 0x7fff, 0]);
    assert_eq!(gpu.canvas.vram[1025], 0);
}

#[test]
fn indexed_texture_window_and_palette_cache_survive_image_upload() {
    let mut gpu = ready();
    // Page 1, replace U bit 3 with 1. The selected texel is the low
    // nibble at x=66; palette 8 starts at x=128.
    send(
        &mut gpu,
        &[
            0xe407_ffff,
            0xe100_0001,
            0xe200_0401,
            0xa000_0000,
            66,
            0x10001,
            1,
            0xa000_0000,
            129,
            0x10001,
            0x7c00,
            0x6d00_0000,
            0,
            0x80000,
            0xa000_0000,
            129,
            0x10001,
            0x1f,
            0x6d00_0000,
            1,
            0x80000,
            0x0100_0000,
            0x6d00_0000,
            2,
            0x80000,
        ],
    );
    assert_eq!(&gpu.canvas.vram[..3], &[0x7c00, 0x7c00, 0x1f]);
}

#[test]
fn shaded_textured_quad_carries_uv_and_color_across_fifo_stall() {
    let mut gpu = ready();
    send(
        &mut gpu,
        &[
            0xe407_ffff,
            0xa000_0000,
            64,
            0x20002,
            0x03e0_001f,
            0x7fff_7c00,
            0x3c80_8080,
            0,
            0,
            0x808080,
            2,
            0x0101_0002,
            0x808080,
            0x20000,
            0x200,
        ],
    );
    assert!(!gpu.dma_ready());
    assert_eq!(gpu.status() & 0x1ff, 0x101);
    send(&mut gpu, &[0x808080, 0x20002, 0x202]);
    assert!(!gpu.dma_ready());
    gpu.advance(1024);
    assert!(gpu.dma_ready());
    assert_eq!(&gpu.canvas.vram[..2], &[0x1f, 0x3e0]);
    assert_eq!(&gpu.canvas.vram[1024..1026], &[0x7c00, 0x7fff]);
}

#[test]
fn programmable_vblank_can_precede_presentation() {
    let mut gpu = Gpu::default();
    gpu.write(GP1, 0x0700_0000 | (192 << 10) | 12);
    gpu.advance(at_line(263 + 192));
    assert!(gpu.vblank());
    assert_eq!(gpu.frame_count(), 0);
    gpu.advance(at_line(519) - at_line(455));
    assert_eq!(gpu.frame_count(), 1);
    assert_eq!(gpu.frame().2, 180);
    gpu.write(GP1, 0x0700_0000 | (236 << 10) | 12);
    gpu.advance(at_line(526 + 236) - at_line(519));
    assert!(gpu.vblank());
    assert_eq!(gpu.frame_count(), 2);
    assert_eq!(gpu.frame().2, 224);
}

fn snapshot(gpu: &Gpu) -> Vec<u8> {
    use retroflux_state::State;
    let mut bytes = vec![0xff; Gpu::SIZE];
    retroflux_state::encode(gpu, &mut bytes).unwrap();
    bytes
}

fn restored(gpu: &Gpu) -> Gpu {
    retroflux_state::decode(&snapshot(gpu)).unwrap()
}

#[cfg(feature = "timing-controls")]
#[test]
fn scaled_draw_debt_saturates_at_the_snapshot_limit() {
    let mut machine = crate::system::adapter_tests::mounted().system;
    machine
        .configure_timing(&[
            (crate::CPU, "interpreter"),
            (crate::timing::DRAW.key, "130"),
        ])
        .unwrap();
    let mut gpu = machine.gpu().clone();
    // Model the worst-case primitive charge without depending on texture misses.
    gpu.credit = 1 - super::MAX_COST;
    gpu.scale_draw_charge(0);
    assert_eq!(gpu.credit, -super::MAX_COST);
    assert!(snapshot(&restored(&gpu)) == snapshot(&gpu));
}

#[test]
fn resume_wrapping_transfer_with_queued_commands_and_distinct_read_latches() {
    let mut gpu = ready();
    let origin = 0x01ff_03ff;
    gpu.write(GP1, 0x1000_0007);
    send(
        &mut gpu,
        &[0xa000_0000, origin, 0x20003, 0xaaaa_1111, 0xbbbb_2222],
    );
    let mut branch = restored(&gpu);
    for g in [&mut gpu, &mut branch] {
        send(g, &[0xcccc_3333, 0xc000_0000, origin, 0x20003, 0x1f00_0000]);
        assert_eq!(g.read(GP0), 0xaaaa_1111);
    }
    assert!(snapshot(&gpu) == snapshot(&branch));
    let mut branch = restored(&gpu);
    for g in [&mut gpu, &mut branch] {
        g.write(GP1, 0x1000_0002);
        assert_eq!(g.read(GP0), 0xbbbb_2222);
        assert_eq!(g.read(GP0), 0xcccc_3333);
        assert_eq!(g.read(GP0), 0xaaa0_0000);
        g.advance(128);
        assert!(g.irq_pending());
    }
    assert!(snapshot(&gpu) == snapshot(&branch));
}

#[test]
fn resume_partial_primitive_packets() {
    for (first, rest) in [
        (&[0x6800_00ff][..], &[1][..]),
        (&[0x2800_00ff, 0, 2, 0x20000], &[0x20002]),
        (&[0x5800_00ff, 0, 0xff00, 1, 0xff0000], &[3, 0x5000_5000]),
    ] {
        let mut gpu = ready();
        gpu.write(GP0, 0xe407_ffff);
        send(&mut gpu, first);
        let mut branch = restored(&gpu);
        for g in [&mut gpu, &mut branch] {
            send(g, rest);
            g.advance(512);
            assert!(g.canvas.vram[1] != 0);
        }
        assert!(snapshot(&gpu) == snapshot(&branch));
    }
}

#[test]
fn restore_retains_published_and_partially_scanned_frames_across_mode_change() {
    let mut gpu = Gpu::default();
    gpu.write(GP1, 0x0300_0000);
    gpu.canvas.vram[0] = 31;
    gpu.advance(at_line(519));
    gpu.write(GP1, 0x0800_0001);
    gpu.canvas.vram[0] = 0x7c00;
    gpu.advance(at_line(542) - at_line(519));
    gpu.canvas.vram[0] = 0;
    let mut branch = restored(&gpu);
    assert_eq!(gpu.frame(), branch.frame());
    for g in [&mut gpu, &mut branch] {
        assert_eq!(g.frame().0[0], 0xf80000);
        assert_eq!(g.frame().1, 256);
        g.advance(at_line(782) - at_line(542));
        assert_eq!(g.frame().0[0], 0xf8);
        assert_eq!(g.frame().1, 320);
    }
    assert!(snapshot(&gpu) == snapshot(&branch));
}

#[test]
fn reject_invalid_command_cursor_fifo_and_scan_state() {
    use retroflux_state::{State, decode};
    let mut gpu = ready();
    send(&mut gpu, &[0xa000_0000, 0, 0x20003, 0xaaaa_1111]);
    let mut bytes = snapshot(&gpu);
    let scan = Gpu::SIZE - 1024 * 512 * 2 - super::Scan::SIZE;
    for (offset, value) in [
        (0, 5),                            // unknown command
        (0, 3),                            // quad with invalid opcode
        (5, 0),                            // zero transfer width
        (9, 1),                            // cursor between halfwords
        (17, 0),                           // no remaining rows
        (super::Pending::SIZE, 17),        // upload FIFO overflow
        (scan + 8, 0),                     // zero service interval would hang advance()
        (scan + 12, 129),                  // more unserviced drawing clocks than elapsed
        (scan + 67, 1),                    // invalid working width
        (scan + super::Scan::SIZE - 1, 1), // unused frame data
    ] {
        let saved = bytes[offset];
        bytes[offset] = value;
        assert!(decode::<Gpu>(&bytes).is_err(), "accepted offset {offset}");
        bytes[offset] = saved;
    }
    assert!(decode::<Gpu>(&bytes).is_ok());
}

#[test]
fn restore_retains_texture_and_palette_hits_after_vram_changes() {
    let mut gpu = ready();
    gpu.canvas.vram[64] = 1;
    gpu.canvas.vram[129] = 0x7c00;
    send(
        &mut gpu,
        &[0xe407_ffff, 0xe100_0001, 0x6d00_0000, 0, 0x80000],
    );
    gpu.canvas.vram[64] = 0;
    gpu.canvas.vram[129] = 0;
    let mut branch = restored(&gpu);
    for g in [&mut gpu, &mut branch] {
        send(g, &[0x6d00_0000, 1, 0x80000]);
        assert_eq!(g.canvas.vram[1], 0x7c00);
    }
    assert!(snapshot(&gpu) == snapshot(&branch));
}

#[test]
fn a_loose_machine_leaves_no_old_texture_behind() {
    // The same texture sprite as above, whose texel changes in loose timing.
    let mut gpu = ready();
    gpu.canvas.vram[64] = 1;
    gpu.canvas.vram[129] = 0x7c00;
    gpu.canvas.vram[128] = 0x001f;
    let sprite = [0x6d00_0000, 0, 0x80000];
    send(&mut gpu, &[0xe407_ffff, 0xe100_0001]);
    send(&mut gpu, &sprite);
    let mut loose = Gpu::default();
    loose.set_loose(true);
    loose.adopt(restored(&gpu));
    loose.canvas.vram[64] = 0;
    let mut gpu = Gpu::default();
    gpu.adopt(restored(&loose));
    send(&mut gpu, &sprite);
    assert_eq!(gpu.canvas.vram[0], 0x001f);
}

#[test]
fn polygon_clipping_stops_each_half_before_wrapping_back_into_range() {
    // A +16 Y offset straddles the signed 11-bit wrap. The visible clip
    // ends at 511. Only rows approaching the clip cost two clocks each.
    for (points, rows) in [
        // From the middle vertex: scan down from 1022 (stop immediately),
        // then up through 1021 and 1020.
        ([(4, 1004), (0, 1006), (4, 1012)], 2),
        // From the bottom: the lower half stops at wrapped row -1021.
        // The upper half still starts afresh at row 1021.
        ([(4, 1004), (6, 1006), (0, 1012)], 2),
        // From the top: the second half starts after the wrap, so all
        // three of its rows approach the clip despite the first stopping.
        ([(0, 1004), (6, 1009), (4, 1012)], 3),
    ] {
        let mut gpu = ready();
        send(&mut gpu, &[0xe407_ffff, 0xe500_8000, 0x2000_00ff]);
        send(&mut gpu, &points.map(|(x, y)| x | (y << 16)));
        assert_eq!(gpu.credit, 256 - 2 - 82 - 2 * rows, "{points:?}");
    }
}

#[cfg(feature = "profile")]
mod work {
    use super::*;
    use crate::profile::{self, Counter, Counter::*};

    // Compare complete drains without depending on report labels or ordering.
    fn assert_counts(expected: impl IntoIterator<Item = (Counter, u64)>) {
        let actual = profile::take();
        for (counter, amount) in expected {
            profile::add(counter, amount);
        }
        assert_eq!(actual, profile::take());
    }

    #[test]
    fn continuations_count_as_primitives_but_not_new_commands() {
        let mut gpu = ready();
        profile::take();
        send(&mut gpu, &[0xe407_ffff, 0x2800_00ff, 0, 4]);
        assert_counts([(GpuGp0Commands, 1)]);
        send(
            &mut gpu,
            &[0x40000, 0x40004, 0x4800_ff00, 0, 2, 0x20002, 0x5555_5555],
        );
        gpu.advance(512);
        assert_counts([
            (GpuGp0Commands, 2),
            (GpuTriangles, 2),
            (GpuLineSegments, 2),
            (GpuRasterPixels, 16 + 3 + 3),
            (GpuDrawWrites, 16 + 3 + 3),
        ]);
    }

    #[test]
    fn clipped_sprite_counts_transparent_and_masked_samples_but_only_actual_blends() {
        let mut gpu = ready();
        gpu.canvas.vram[64..68].copy_from_slice(&[0, 31, 0x801f, 0x801f]);
        gpu.canvas.vram[3] = 0x8000;
        send(&mut gpu, &[0xe400_0003, 0xe100_0101, 0xe600_0002]);
        profile::take();
        send(&mut gpu, &[0x6680_8080, 0, 0, 0x10005]);
        assert_counts([
            (GpuGp0Commands, 1),
            (GpuRectangles, 1),
            (GpuRasterPixels, 4),
            (GpuTextureSamples, 4),
            (GpuTextureSpans, 1),
            (GpuShortTextureSpans, 1),
            (GpuShortSamples, 4),
            (GpuTextureMisses, 1),
            (GpuModulatedPixels, 3),
            (GpuBlendedPixels, 1),
            (GpuDrawWrites, 2),
        ]);
    }

    #[test]
    fn repeated_raw_sprites_reuse_palette_and_texture_line() {
        let mut gpu = ready();
        gpu.canvas.vram[16] = 31;
        profile::take();
        for _ in 0..2 {
            send(&mut gpu, &[0x6d00_0000, 0, 0x10000]);
        }
        assert_counts([
            (GpuGp0Commands, 2),
            (GpuRectangles, 2),
            (GpuRasterPixels, 2),
            (GpuTextureSamples, 2),
            (GpuTextureSpans, 2),
            (GpuShortTextureSpans, 2),
            (GpuShortSamples, 2),
            (GpuRawSamples, 2),
            (GpuTextureMisses, 1),
            (GpuPaletteEntries, 16),
            (GpuDrawWrites, 2),
        ]);
    }

    #[test]
    fn transfers_count_consumed_halfwords_and_aligned_fills() {
        let mut gpu = ready();
        profile::take();
        send(
            &mut gpu,
            &[0xa000_0000, 0, 0x10001, 1, 0xc000_0000, 0, 0x10001],
        );
        gpu.read(GP0);
        send(
            &mut gpu,
            &[0x8000_0000, 0, 4, 0x10003, 0x0200_0000, 0, 0x20001],
        );
        assert_counts([
            (GpuGp0Commands, 4),
            (GpuUploadPixels, 1),
            (GpuDownloadPixels, 2),
            (GpuCopyPixels, 3),
            (GpuFillPixels, 32),
        ]);
    }

    #[test]
    fn scanout_distinguishes_blanking_conversion_and_publication() {
        let mut gpu = ready();
        gpu.advance(at_line(278) - 128);
        profile::take();
        gpu.advance(at_line(279) - at_line(278));
        gpu.write(GP1, 0x0300_0000);
        gpu.advance(at_line(280) - at_line(279));
        gpu.write(GP1, 0x0800_0010);
        gpu.advance(at_line(519) - at_line(280));
        assert_counts([
            (GpuScanoutPixels, 280 * 240),
            (GpuScanout15Pixels, 256),
            (GpuScanout24Pixels, 256 * 238),
            (GpuPublishedPixels, 256 * 240),
        ]);
    }
}

struct Noise(u32);

impl Noise {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0
    }

    fn below(&mut self, limit: u32) -> u32 {
        (self.next() >> 8) % limit
    }

    /// The words of some GP0 command.
    fn command(&mut self) -> Vec<u32> {
        let op = match self.below(20) {
            // Leave room to draw between the corners.
            16 => return vec![0xe300_0000 | self.below(64) << 10 | self.below(64)],
            17 => {
                return vec![0xe400_0000 | (100 + self.below(412)) << 10 | (100 + self.below(924))];
            }
            18 => return vec![0xe500_0000 | self.below(64) << 11 | self.below(64)],
            19 => {
                let mut words = vec![0x4800_0000 | self.next() & 0x3ff_ffff];
                words.extend((0..2 + self.below(5)).map(|_| self.next() & 0x00ff_01ff));
                words.push(0x5555_5555);
                return words;
            }
            0 => 1,
            1 => 2,
            2 => 0x80,
            3 => 0xa0,
            4 => 0xe1,
            5 => 0xe2,
            6 => 0xe6,
            7 => 0x40 | self.below(32) & !8,
            8..=10 => 0x60 | self.below(32),
            _ => 0x20 | self.below(32),
        };
        // Vertices, so that draws land on each other and their textures.
        let point = |n: &mut Self| n.below(300) | n.below(300) << 16;
        // A few large ones, which wrap around and fill batches.
        let size = |n: &mut Self| {
            let limit = if n.below(24) == 0 { 500 } else { 40 };
            (1 + n.below(limit)) | (1 + n.below(limit)) << 16
        };
        let place = |n: &mut Self| if n.below(8) == 0 { n.next() } else { point(n) };
        let mut words = vec![op << 24 | self.next() & 0xff_ffff];
        match op {
            2 => words.extend([place(self), size(self)]),
            0x80 => words.extend([place(self), place(self), size(self)]),
            0xa0 => {
                let size = size(self);
                words.extend([place(self), size]);
                let pixels = (size & 0xffff) * (size >> 16);
                words.extend((0..pixels.div_ceil(2)).map(|_| self.next()));
            }
            0x20..=0x3f => {
                let (corners, shaded) = (3 + (op >> 3 & 1), op & 16 != 0);
                for i in 0..corners {
                    if shaded && i > 0 {
                        words.push(self.next());
                    }
                    words.push(point(self));
                    if op & 4 != 0 {
                        words.push(self.next());
                    }
                }
            }
            0x40..=0x5f => {
                words.push(point(self));
                if op & 16 != 0 {
                    words.push(self.next());
                }
                words.push(point(self));
            }
            0x60..=0x7f => {
                words.push(point(self));
                if op & 4 != 0 {
                    words.push(self.next());
                }
                if op & 0x18 == 0 {
                    words.push(size(self));
                }
            }
            0xe2 if self.below(2) == 0 => words[0] = 0xe200_0000,
            _ => {}
        }
        words
    }
}

/// Do the same with both, which should look the same to the console.
fn both(gpus: &mut [Gpu; 2], what: &str, mut run: impl FnMut(&mut Gpu) -> u32) {
    let [alone, helped] = gpus;
    assert_eq!(run(alone), run(helped), "{what}");
}

fn drain(gpu: &mut Gpu) {
    while !gpu.fifo.is_empty() && gpu.credit < 0 {
        gpu.advance(gpu.cycles_until_event());
    }
}

#[test]
fn drawing_on_another_thread_changes_neither_timing_nor_results() {
    use Geometry::{Console, Perspective};
    for (shift, geometry, deinterlace) in [
        (0, Console, false),
        (0, Perspective, true),
        (1, Perspective, false),
        (1, Console, true),
    ] {
        draw_on_another_thread(Settings {
            shift,
            geometry,
            deinterlace,
            ..Settings::default()
        });
    }
}

fn draw_on_another_thread(settings: Settings) {
    let mut noise = Noise(0x1234_5678);
    let mut gpus = [Gpu::default(), Gpu::default()];
    for gpu in &mut gpus {
        gpu.enhance_picture(settings);
    }
    gpus[1].worker.insist();
    let mut drawn = 0;
    for frame in 0..60 {
        if frame % 8 != 7 {
            gpus[1].lend();
            assert!(gpus[1].worker.away());
        }
        // Any width, in either system, interlaced and in either depth.
        let mode = 0x0800_0000 | noise.below(128);
        both(&mut gpus, "setup", |gpu| {
            for word in [0x0300_0000, mode, 0x06c0_0260] {
                gpu.write(GP1, word);
            }
            send(gpu, &[0xe300_0000, 0xe400_0000 | 511 << 10 | 1023]);
            gpu.status()
        });
        for _ in 0..60 {
            let words = noise.command();
            // Off the pixel grid, except for the odd corner.
            let nudges: Vec<_> = words.iter().map(|_| noise.below(256)).collect();
            both(&mut gpus, "command", |gpu| {
                for (&word, &nudge) in words.iter().zip(&nudges) {
                    drain(gpu);
                    let near = |half: u32| f64::from(half as i16) + f64::from(nudge) / 256.;
                    let vertex = Precise {
                        x: near(word),
                        y: near(word >> 16),
                        z: f64::from(nudge * 8),
                    };
                    gpu.tag(Tag::new(word, vertex));
                    gpu.write(GP0, word);
                }
                drain(gpu);
                gpu.credit as u32
            });
        }
        if frame % 5 == 4 {
            let from = noise.next();
            both(&mut gpus, "download", |gpu| {
                gpu.advance(100_000);
                send(gpu, &[0xc000_0000, from, 0x0003_0005]);
                (0..8).fold(0, |sum: u32, _| sum.rotate_left(5) ^ gpu.read(GP0))
            });
        }
        if frame % 7 == 6 {
            // Abort an upload, with or without the registers.
            both(&mut gpus, "reset", |gpu| {
                send(gpu, &[0xa000_0000, 0, 0x0010_0010, 0x1234_5678]);
                gpu.write(GP1, u32::from(frame % 2 == 0) << 24);
                gpu.status()
            });
        }
        if frame % 7 == 3 {
            // Give up on a textured quad after its first half, which waits
            // for the other one where its texture is to follow depth.
            both(&mut gpus, "abandoned quad", |gpu| {
                send(gpu, &[0xe300_0000, 0xe400_0000 | 511 << 10 | 1023]);
                gpu.write(GP0, 0x2c80_8080);
                for (at, depth) in [
                    (0x0010_0010, 500.),
                    (0x0010_0090, 900.),
                    (0x0090_0010, 700.),
                ] {
                    drain(gpu);
                    let [x, y] = [at & 0xffff, at >> 16].map(f64::from);
                    gpu.tag(Tag::new(at, Precise { x, y, z: depth }));
                    gpu.write(GP0, at);
                    gpu.write(GP0, at);
                }
                drain(gpu);
                gpu.status()
            });
            if settings.geometry == Geometry::Perspective {
                let held = &gpus[0].canvas.enhanced.as_ref().unwrap().held;
                assert!(held.is_some(), "frame {frame}");
            }
            both(&mut gpus, "abandon", |gpu| {
                gpu.write(GP1, 0x0100_0000);
                gpu.status()
            });
        }
        both(&mut gpus, "frame", |gpu| {
            gpu.advance(600_000);
            gpu.credit as u32
        });
        gpus[1].settle();
        let [alone, helped] = &gpus;
        assert!(snapshot(alone) == snapshot(helped), "frame {frame}");
        drawn += u32::from(alone.frame().0.iter().any(|&pixel| pixel != 0));
        let pictures = gpus.each_mut().map(|gpu| {
            let shown = match gpu.picture() {
                Picture::Pixels(shown, width, height, _) => (shown.to_vec(), width, height),
                #[cfg(feature = "hardware")]
                Picture::Hardware(_) => panic!("software draws here"),
            };
            (shown, gpu.canvas.enhanced.as_mut().map(|e| e.pixels()))
        });
        assert!(pictures[0] == pictures[1], "enhanced frame {frame}");
    }
    assert!(drawn > 10, "only {drawn} frames show anything");
}

#[test]
fn loose_commands_do_the_same_in_a_run_as_word_by_word() {
    let mut seed = 1u32;
    let mut random = move || {
        seed = seed.wrapping_mul(0x915f_77f5).wrapping_add(1);
        seed.rotate_left(16)
    };
    const OPS: [u32; 20] = [
        0x01, 0x02, 0x1f, 0x20, 0x26, 0x2c, 0x2e, 0x34, 0x38, 0x3c, 0x40, 0x48, 0x58, 0x60, 0x64,
        0x7c, 0x80, 0xa0, 0xe1, 0xe5,
    ];
    let mut single = Gpu::default();
    single.set_loose(true);
    let mut run = single.clone();
    for round in 0..300 {
        let words: Vec<u32> = (0..random() % 90)
            .map(|_| match random() % 8 {
                0 | 1 => OPS[random() as usize % OPS.len()] << 24 | random() & 0xff_ffff,
                2 => 0x5555_5555,
                // Small, so that uploads end.
                3 | 4 => random() & 0x000f_000f,
                _ => random() & 0x00ff_00ff,
            })
            .collect();
        send(&mut single, &words);
        run.write_loosely(&words);
        // A download holds up everything until it is read.
        for gpu in [&mut single, &mut run] {
            while gpu.read_ready() {
                gpu.read(GP0);
            }
            gpu.advance(100);
        }
        assert!(snapshot(&single) == snapshot(&run), "round {round}");
    }
}

#[test]
fn a_loose_state_loads_however_much_drawing_is_owed() {
    let mut gpu = Gpu::default();
    gpu.set_loose(true);
    // Copy all of VRAM, again and again.
    let copies = [0x8000_0000, 0, 0, 0].repeat(5);

    gpu.write_loosely(&copies);
    let at_once = snapshot(&gpu);
    for &word in &copies {
        gpu.write(0x1f80_1810, word);
    }

    for bytes in [at_once, snapshot(&gpu)] {
        assert!(retroflux_state::decode::<Gpu>(&bytes).is_ok());
    }
}

#[test]
fn a_loose_picture_is_the_same_without_a_copy() {
    let mut copied = Gpu::default();
    // 320 pixels, the lower half in another colour.
    send(&mut copied, &[0x0200_ff00, 0, 0x100_0200, 0x0200_00ff]);
    send(&mut copied, &[120 << 16, 0x100_0200]);
    copied.write(GP1, 0x0800_0001);
    copied.write(GP1, 0x0300_0000);
    let mut in_place = copied.clone();
    in_place.set_loose(true);
    for gpu in [&mut copied, &mut in_place] {
        gpu.advance(2 * at_line(263));
    }
    let (_, stride) = in_place.canvas.published(320);
    assert!(stride > 320);
    let (pixels, width, height) = in_place.frame();
    assert_eq!(pixels.len(), width * height);
    assert_eq!([pixels[0], pixels[pixels.len() - 1]], [0x00f800, 0xf80000]);
    assert_eq!(in_place.frame(), copied.frame());
    assert!(snapshot(&in_place) == snapshot(&copied));
}

#[test]
fn loose_drawing_takes_about_as_long_however_a_triangle_is_cut_or_textured() {
    const FULL: [i32; 4] = [0, 0, 256, 256];
    let point = |x: i32, y: i32| (y as u32) << 16 | (x as u32 & 0xffff);
    let cost = |loose: bool, triangle: &[u32], page: u32, clip: [i32; 4]| {
        let mut gpu = Gpu::default();
        gpu.set_loose(loose);
        let [left, top, right, bottom] = clip.map(|edge| edge as u32);
        let bounds = [
            0xe300_0000 | top << 10 | left,
            0xe400_0000 | (bottom - 1) << 10 | (right - 1),
        ];
        send(&mut gpu, &[0xe100_0400 | page << 7, bounds[0], bounds[1]]);
        gpu.credit = 0;
        send(&mut gpu, triangle);
        -gpu.credit
    };
    let check = |name: &str, triangles: &[&[u32]], page: u32, clip: [i32; 4]| {
        let [exact, loose] = [false, true].map(|loose| {
            triangles
                .iter()
                .map(|t| cost(loose, t, page, clip))
                .sum::<i32>()
        });
        assert!(
            exact.abs_diff(loose) < exact.unsigned_abs() / 6,
            "{name}: {loose}, not {exact}"
        );
    };
    let corners = [point(0, 0), point(256, 0), point(0, 256)];

    // Both halves of a square, since what one lacks the other has.
    let [a, b, c] = corners;
    let square: [&[u32]; 2] = [
        &[0x2000_00ff, a, b, c],
        &[0x2000_00ff, b, c, point(256, 256)],
    ];
    check("whole", &square, 0, FULL);
    check("left half", &square, 0, [0, 0, 128, 256]);
    check("a strip along the top", &square, 0, [0, 0, 256, 64]);
    check("a corner", &square, 0, [192, 192, 256, 256]);

    // The last texel along each side, in 4, 8 and 16 bits.
    for page in 0..3 {
        for size in [8, 64, 255] {
            let textured = [
                0x2400_0080,
                corners[0],
                0,
                corners[1],
                page << 23 | size,
                corners[2],
                size << 8,
            ];
            check(
                &format!("{size} texels in page {page}"),
                &[&textured],
                page,
                FULL,
            );
        }
    }
}

#[test]
fn loose_drawing_takes_about_as_long_over_many_random_shapes() {
    // Estimates may be wrong for one shape, but have to even out for each kind.
    let mut noise = Noise(0x2545_f491);
    let mut gpus: [Gpu; 3] = Default::default();
    gpus[1].set_loose(true);
    gpus[2].set_loose(true);
    gpus[2].worker.insist();
    gpus[2].lend();
    for op in 0x20..0x80 {
        // The rest of a quad or a longer line would have to wait until the
        // start is paid.
        if op & 8 != 0 && op < 0x60 {
            continue;
        }
        let textured = op & 4 != 0 && !(0x40..0x60).contains(&op);
        for depth in 0..if textured { 3 } else { 1 } {
            let mut totals = [0; 3];
            for _ in 0..400 {
                let size = 8 << noise.below(6);
                let scale = 1 + noise.below(3);
                let at = [noise.below(320), noise.below(240)];
                let point = |noise: &mut Noise| {
                    let [x, y] = at.map(|at| (at + noise.below(size)).wrapping_sub(size / 2));
                    (y & 0x7ff) << 16 | x & 0x7ff
                };
                let texel = |noise: &mut Noise| {
                    let mut along = || noise.below((size * scale / 2).min(256));
                    along() << 8 | along()
                };
                let mut words = vec![op << 24 | 0x80_8080];
                let corners = match op {
                    0x20..0x40 => 3,
                    0x40..0x60 => 2,
                    _ => 1,
                };
                for corner in 0..corners {
                    if corner > 0 && op & 16 != 0 {
                        words.push(noise.below(1 << 24));
                    }
                    words.push(point(&mut noise));
                    if textured {
                        // The page is to the right of what is drawn.
                        let page = if corner == 1 {
                            depth << 23 | 8 << 16
                        } else {
                            0
                        };
                        words.push(page | texel(&mut noise));
                    }
                }
                if op >= 0x60 && op & 0x18 == 0 {
                    words.push(noise.below(size) << 16 | noise.below(size));
                }
                for (gpu, total) in gpus.iter_mut().zip(&mut totals) {
                    for word in [0xe100_0408 | depth << 7, 0xe300_0000, 0xe403_bd3f] {
                        // Exact timing waits until the last command is paid.
                        gpu.credit = 0;
                        send(gpu, &[word]);
                    }
                    gpu.credit = 0;
                    send(gpu, &words);
                    *total -= gpu.credit;
                }
            }
            let [exact, loose, on_a_thread] = totals;
            assert!(
                exact.abs_diff(loose) < exact.unsigned_abs() / 6,
                "{op:02x} at depth {depth}: {loose}, not {exact}"
            );
            assert_eq!(on_a_thread, loose, "{op:02x} on a thread");
        }
    }
}

#[test]
fn loose_drawing_pays_for_each_new_palette() {
    // Tiny sprites in 4 and 8 bits, so that palettes are most of the cost.
    for (page, entries) in [(0, 16), (1, 256)] {
        let cost = |loose: bool, palettes: [u32; 4]| {
            let mut gpu = Gpu::default();
            gpu.set_loose(loose);
            send(
                &mut gpu,
                &[0xe100_0400 | page << 7, 0xe300_0000, 0xe407_ffff],
            );
            palettes.map(|palette| {
                gpu.credit = 0;
                send(&mut gpu, &[0x6d00_0000, 0, palette << 22]);
                -gpu.credit
            })
        };
        for loose in [false, true] {
            let [first, again, other, back] = cost(loose, [1, 1, 2, 1]);
            assert!(first >= again + entries, "{loose}: {first}, then {again}");
            assert_eq!([other, back], [again + entries; 2], "{loose}");
        }
    }
}

#[test]
#[ignore = "synthetic worker measurement"]
fn time_lent_frames() {
    let mut gpu = ready();
    gpu.worker.insist();
    let mut noise = Noise(0x1234_5678);
    let frames: Vec<Vec<_>> = (0..24)
        .map(|_| (0..60).map(|_| noise.command()).collect())
        .collect();
    for _ in 0..4 {
        let start = std::time::Instant::now();
        for commands in &frames {
            gpu.lend();
            send(&mut gpu, &[0xe300_0000, 0xe400_0000 | 511 << 10 | 1023]);
            for words in commands {
                for &word in words {
                    drain(&mut gpu);
                    gpu.write(GP0, word);
                }
            }
            drain(&mut gpu);
            gpu.advance(600_000);
            gpu.settle();
        }
        eprintln!(
            "{:.3} ms/frame",
            start.elapsed().as_secs_f64() * 1000. / 24.
        );
    }
}

#[test]
fn loose_drawing_costs_half_where_it_skips_every_other_row() {
    // Bounds, then a rectangle and triangles: plain, blended, textured, shaded.
    const SHAPES: [&[u32]; 5] = [
        &[0x6000_00ff, 0, 0x100_0100],
        &[0x6200_00ff, 0, 0x100_0100],
        &[0x2000_00ff, 0, 0x100, 0x100_0000],
        &[0x2400_00ff, 0, 0, 0x100, 0, 0x100_0000, 0],
        &[0x3000_00ff, 0, 0xff, 0x100, 0xff, 0x100_0000],
    ];
    for shape in SHAPES {
        let cost = |loose: bool, mode: u32| {
            let mut gpu = Gpu::default();
            gpu.set_loose(loose);
            gpu.write(GP1, 0x0800_0000 | mode);
            gpu.advance(128);
            send(&mut gpu, &[0xe300_0000, 0xe400_0000 | 511 << 10 | 1023]);
            gpu.credit = 0;
            send(&mut gpu, shape);
            -gpu.credit
        };
        for mode in [1, 0x24] {
            let (exact, loose) = (cost(false, mode), cost(true, mode));
            assert!(
                exact.abs_diff(loose) < exact.unsigned_abs() / 5,
                "{shape:x?} in mode {mode:x}: {loose}, not {exact}"
            );
        }
    }
}

#[test]
fn loose_palette_and_setup_charges_match_exact_per_command() {
    let mut noise = Noise(0x8ca1_340f);
    let mut gpus = [Gpu::default(), Gpu::default()];
    gpus[1].set_loose(true);
    let mut last = None;
    let mut palette = 0;
    for _ in 0..512 {
        if noise.below(2) == 0 {
            palette = noise.below(1 << 15);
        }
        let depth = noise.below(2);
        let entries = match last.replace((palette, depth)) {
            Some(key) if key == (palette, depth) => 0,
            _ if depth == 0 => 16,
            _ => 256,
        };
        for gpu in &mut gpus {
            gpu.credit = 0;
            send(gpu, &[0xe100_0400 | depth << 7]);
            gpu.credit = 0;
            // A 1x1 sprite beyond the default clip loads its palette but
            // fetches no texels. No pixel estimate can hide a missing charge.
            send(gpu, &[0x6d00_0000, 64, palette << 16]);
            assert_eq!(-gpu.credit, 2 + 16 + entries, "{palette} at depth {depth}");
        }
    }
}

#[test]
fn a_restored_loose_machine_does_not_pay_for_its_palette_again() {
    for depth in [0, 1] {
        let mut gpu = Gpu::default();
        gpu.set_loose(true);
        let sprite = [0x6d00_0000, 64, 3 << 16];
        send(&mut gpu, &[0xe100_0400 | depth << 7]);
        send(&mut gpu, &sprite);
        let mut branch = Gpu::default();
        branch.set_loose(true);
        branch.adopt(restored(&gpu));
        for g in [&mut gpu, &mut branch] {
            g.credit = 0;
            send(g, &sprite);
            assert_eq!(-g.credit, 2 + 16, "depth {depth}");
        }
    }
}

#[test]
fn what_a_patch_draws_takes_no_time_even_after_a_restore() {
    let tile = [0x6000_00ff, 0, 0x0010_0010];
    let mut free = ready();
    let before = free.credit;
    free.write_free(tile[0]);
    free = restored(&free);
    free.write_free(tile[1]);
    free.write_free(tile[2]);
    assert_eq!((free.credit, free.free), (before, 0));
    send(&mut free, &tile);
    assert!(free.credit < before);
    assert_eq!(free.canvas.vram[0], 0x1f);
}
