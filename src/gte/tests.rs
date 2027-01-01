use super::Gte;
use crate::gte::UNSQUEEZED;

const SF: u32 = 1 << 19;
const LM: u32 = 1 << 10;

fn identity(gte: &mut Gte, base: usize) {
    for i in [0, 2, 4] {
        gte.write_control(base + i, 4096);
    }
}

#[test]
fn transfer_widths_and_flag_summary() {
    let mut g = Gte::default();
    for r in 0..32 {
        assert_eq!(g.read_data(r), 0);
        assert_eq!(g.read_control(r), 0);
        g.write_control(r, 0x1234_8001);
        let expected = match r {
            4 | 12 | 20 | 26 | 27 | 29 | 30 => 0xffff_8001,
            31 => 0x9234_8000,
            _ => 0x1234_8001,
        };
        assert_eq!(g.read_control(r), expected);
    }
    for r in 0..28 {
        g.write_data(r, 0x1234_8001);
        let expected = match r {
            1 | 3 | 5 | 8..=11 => 0xffff_8001,
            7 | 16..=19 => 0x8001,
            _ => 0x1234_8001,
        };
        assert_eq!(g.read_data(r), expected);
    }
    g.write_control(31, 0x8078_1fff);
    assert_eq!(g.read_control(31), 0x0078_1000);
    assert_eq!(g.execute(2), 0);
    assert_eq!(g.read_control(31), 0);
}

#[test]
fn packed_ir_and_sign_count_ports() {
    let mut g = Gte::default();
    g.write_data(28, 0xffff_0c41);
    g.write_data(29, 0);
    assert_eq!([9, 10, 11].map(|r| g.read_data(r)), [128, 256, 384]);
    assert_eq!(g.read_data(29), 0xc41);
    g.write_data(9, u32::MAX);
    g.write_data(10, 4096);
    assert_eq!(g.read_data(28), 0xfe0);
    for (value, count) in [(0, 32), (u32::MAX, 32), (0xff01_2345, 8), (1, 31)] {
        g.write_data(30, value);
        g.write_data(31, 1);
        assert_eq!(g.read_data(30), value);
        assert_eq!(g.read_data(31), count);
    }
}

#[test]
fn screen_fifo_push_mirror_and_signed_area() {
    let mut g = Gte::default();
    for point in [0, 0x0003_0000, 1] {
        g.write_data(15, point);
    }
    g.write_data(14, 2);
    assert_eq!(g.read_data(15), 2);
    assert_eq!(g.execute(6), 7);
    assert_eq!(g.read_data(24), (-6i32) as u32);
}

#[test]
fn projected_fifo_depth_and_final_vertex_cue() {
    let mut g = Gte::default();
    identity(&mut g, 0);
    g.write_control(26, 19);
    g.write_control(27, 1);
    g.write_data(19, 40);
    for (i, z) in [19, 38, 14].into_iter().enumerate() {
        g.write_data(2 * i, 0xfffe_0002);
        g.write_data(2 * i + 1, z);
    }
    assert_eq!(g.execute(SF | 0x30), 22);
    assert_eq!([16, 17, 18, 19].map(|r| g.read_data(r)), [40, 19, 38, 14]);
    assert_eq!(
        [12, 13, 14].map(|r| g.read_data(r)),
        [0xfffe_0002, 0xffff_0001, 0xfffd_0002]
    );
    // The hardware reciprocal for 19/14 differs from rounded integer division.
    assert_eq!(g.read_data(24), 88941);
    assert_eq!(g.read_data(8), 21);
    assert_eq!(g.read_control(31), 0);
}

#[test]
fn projection_flags_use_fixed_shift_and_unsigned_h() {
    let mut g = Gte::default();
    g.write_control(7, 16384);
    g.write_control(26, 32768);
    assert_eq!(g.execute(0), 14);
    assert_eq!(g.read_data(11), 32767);
    assert_eq!(g.read_data(19), 16384);
    assert_eq!(g.read_control(31), 0x8002_0000);
}

#[test]
fn mvmva_far_color_drops_first_term_but_keeps_flags() {
    let mut g = Gte::default();
    identity(&mut g, 0);
    g.write_control(21, i32::MAX as u32);
    g.write_data(0, 0xfffe_0001);
    g.write_data(1, 3);
    assert_eq!(g.execute(SF | LM | (2 << 13) | 0x12), 7);
    assert_eq!([25, 26, 27].map(|r| g.read_data(r)), [0, (-2i32) as u32, 3]);
    assert_eq!([9, 10, 11].map(|r| g.read_data(r)), [0, 0, 3]);
    assert_eq!(g.read_control(31), 0xc180_0000);
}

#[test]
fn average_clamps_before_mac0_wrap() {
    let mut g = Gte::default();
    for r in 16..20 {
        g.write_data(r, 0x8000);
    }
    g.write_control(30, 0x8000);
    assert_eq!(g.execute(0x2e), 4);
    assert_eq!(g.read_data(24), 0);
    assert_eq!(g.read_data(7), 0);
    assert_eq!(g.read_control(31), 0x8004_8000);
}

#[test]
fn triple_lighting_then_fifo_interpolation() {
    let mut g = Gte::default();
    identity(&mut g, 8);
    identity(&mut g, 16);
    g.write_data(6, 0xab80_8080);
    g.write_data(0, 4096);
    g.write_data(2, 4096 << 16);
    g.write_data(5, 4096);
    assert_eq!(g.execute(SF | 0x3f), 38);
    assert_eq!(
        [20, 21, 22].map(|r| g.read_data(r)),
        [0xab00_0080, 0xab00_8000, 0xab80_0000]
    );
    let original = g;
    g.write_data(8, 2048);
    g.write_data(6, 0x1200_0000);
    assert_eq!(g.execute(SF | LM | 0x2a), 16);
    assert_eq!(
        [20, 21, 22].map(|r| g.read_data(r)),
        [0x1200_0040, 0x1200_4000, 0x1240_0000]
    );
    assert_eq!(original.read_data(22), 0xab80_0000);
}

#[test]
fn gpl_checks_positive_endpoint_and_color_saturation() {
    let mut g = Gte::default();
    g.write_data(25, i32::MAX as u32);
    g.write_data(8, 1);
    g.write_data(9, 4095);
    assert_eq!(g.execute(SF | 0x3e), 4);
    assert_eq!(g.read_data(25), i32::MAX as u32);
    assert_eq!(g.read_data(22), 255);
    assert_eq!(g.read_control(31), 0xc120_0000);
}

#[test]
fn issue_delays_include_aliases_and_unassigned_functions() {
    let mut delays = [0; 64];
    for (op, delay) in [
        (0, 14),
        (1, 14),
        (6, 7),
        (0xc, 5),
        (0x10, 7),
        (0x11, 7),
        (0x12, 7),
        (0x13, 18),
        (0x14, 12),
        (0x16, 43),
        (0x1a, 7),
        (0x1b, 16),
        (0x1c, 10),
        (0x1e, 13),
        (0x20, 29),
        (0x28, 4),
        (0x29, 7),
        (0x2a, 16),
        (0x2d, 4),
        (0x2e, 4),
        (0x30, 22),
        (0x3d, 4),
        (0x3e, 4),
        (0x3f, 38),
    ] {
        delays[op] = delay;
    }
    for (op, expected) in delays.into_iter().enumerate() {
        assert_eq!(
            Gte::default().execute(0x4a00_0000 | op as u32),
            expected,
            "function {op:#x}"
        );
    }
}

#[cfg(feature = "profile")]
#[test]
fn profile_counts_projected_vertices_not_just_commands() {
    use crate::profile::{Counter, take};

    let _ = take();
    let mut g = Gte::default();
    let _ = g.execute(0x01);
    let _ = g.execute(0x30);
    let _ = g.execute(0x06);
    let counts = take();
    assert_eq!(counts[Counter::GteCommands as usize].1, 3);
    assert_eq!(counts[Counter::GteProjectedVertices as usize].1, 4);
}

#[test]
fn precise_projection_agrees_with_the_console_before_rounding() {
    let mut seed = 0x1357_u32;
    let mut random = |range: i32| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        ((seed >> 8) as i32).rem_euclid(2 * range) - range
    };
    let mut fractions = 0;
    for _ in 0..2000 {
        let mut g = Gte::default();
        for i in 0..5 {
            g.write_control(
                i,
                (random(3000) as u32) << 16 | (random(3000) as u32 & 0xffff),
            );
        }
        for (register, value) in [
            (5, random(500)),
            (6, random(500)),
            (7, 6000 + random(1000)),
            (24, 160 << 16),
            (25, 120 << 16),
            (26, 320),
        ] {
            g.write_control(register, value as u32);
        }
        for i in 0..3 {
            let [x, y] = [random(1000), random(1000)].map(|v| v as u32);
            g.write_data(i * 2, (x & 0xffff) | (y << 16));
            g.write_data(i * 2 + 1, random(1000) as u32);
        }
        let (vertices, count) = g.precise(0x30 | SF, UNSQUEEZED);
        assert_eq!(count, 3);
        let _ = g.execute(0x30 | SF);
        for (i, v) in vertices.into_iter().enumerate() {
            let packed = g.read_data(12 + i);
            for (exact, native) in [(v.x, packed as i16), (v.y, (packed >> 16) as i16)] {
                let rounded = exact - f64::from(native);
                assert!((-0.2..1.2).contains(&rounded), "{exact} is not {native}");
                fractions += i32::from((0.1..0.9).contains(&rounded));
            }
            assert!((v.z - f64::from(g.read_data(17 + i))).abs() <= 1.);
        }
    }
    assert!(fractions > 8000);
}

#[test]
fn only_shifted_projections_have_precise_vertices_but_all_push_the_fifo() {
    let mut g = Gte::default();
    for (word, count) in [
        (1 | SF, 1),
        (0x30 | SF, 3),
        (1, 1),
        (0x30, 3),
        (0x06 | SF, 0),
    ] {
        let (vertices, pushed) = g.precise(word, UNSQUEEZED);
        assert_eq!(pushed, count, "{word:x}");
        if word & SF == 0 {
            assert_eq!(vertices, [Default::default(); 3], "{word:x}");
        }
    }
    // Without depth or a projection plane, nothing usable comes out.
    let ([vertex, ..], _) = g.precise(1 | SF, UNSQUEEZED);
    let _ = g.execute(1 | SF);
    let packed = g.read_data(14);
    assert_eq!(
        crate::precision::Tag::new(packed, vertex).vertex(packed),
        None
    );
}

#[test]
fn vertices_near_the_camera_keep_their_precise_position() {
    use crate::precision::Tag;
    let mut seed = 99_u32;
    let mut random = |range: i32| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        ((seed >> 8) as i32).rem_euclid(2 * range) - range
    };
    for i in 0..20_000 {
        let mut g = Gte::default();
        identity(&mut g, 0);
        // A slight rotation leaves fractions for the console to drop.
        g.write_control(0, 4090 | (200 << 16));
        g.write_control(26, 320);
        let [x, y] = [random(160), random(160)].map(|v| v as u32);
        g.write_data(0, (x & 0xffff) | (y << 16));
        g.write_data(1, (245 + random(75)) as u32);
        let word = 1 | SF | if i % 2 == 0 { LM } else { 0 };
        let ([vertex, ..], _) = g.precise(word, UNSQUEEZED);
        let _ = g.execute(word);
        let packed = g.read_data(14);
        assert!(
            Tag::new(packed, vertex).vertex(packed).is_some(),
            "{vertex:?} {packed:x}"
        );
        assert!(i % 2 != 0 || (vertex.x >= 0. && vertex.y >= 0.));
    }
}

#[test]
fn a_squeezed_projection_moves_only_x_towards_the_middle() {
    let mut plain = Gte::default();
    for (reg, value) in [
        (0, 4096),
        (2, 4096),
        (4, 4096),
        (24, 160 << 16),
        (25, 120 << 16),
    ] {
        plain.write_control(reg, value);
    }
    plain.write_control(26, 200);
    plain.write_data(0, 80 << 16 | (-100_i16 as u16 as u32));
    plain.write_data(1, 200);
    let mut wide = plain;
    let (exact, _) = wide.precise(SF, 49152);
    assert_eq!(plain.execute(SF), wide.execute_squeezed(SF, 49152));
    let screen = |gte: &Gte| {
        let xy = gte.read_data(14);
        (i32::from(xy as i16), xy >> 16)
    };
    assert_eq!(screen(&plain), (60, 200));
    assert_eq!(screen(&wide), (85, 200));
    assert!((exact[0].x - 85.).abs() < 0.01 && (exact[0].y - 200.).abs() < 0.01);
    for reg in (0..32).filter(|reg| !matches!(reg, 14 | 15)) {
        assert_eq!(plain.read_data(reg), wide.read_data(reg), "{reg}");
    }
}
