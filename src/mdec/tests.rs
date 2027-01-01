use super::Mdec;

const DATA: u32 = 0x1f80_1820;
const STATUS: u32 = DATA + 4;
const RESET_DMA: u32 = 0xe000_0000;

#[test]
fn command_start_and_block_requests_observe_fifo_limits() {
    let mut m = Mdec::default();
    assert_eq!(m.read(STATUS), 0x8000_0000);
    assert!(m.is_blocked());
    m.write(STATUS, RESET_DMA);
    m.write(DATA, 0x4000_0001);
    assert!(!m.is_blocked());
    assert_eq!(m.read(STATUS), 0xb000_0000);
    for _ in 0..32 {
        m.dma_write(0);
    }
    m.write(DATA, 0xdead_beef); // full: must not become the next command
    assert_eq!(m.read(STATUS), 0xe000_0000);
    m.advance(1);
    assert_eq!(m.read(STATUS), 0x8000_ffff);
    m.write(DATA, 0x4000_0000);
    m.advance(1);
    assert_eq!(m.read(STATUS), 0xb000_000f);
    assert!(m.is_blocked());
    m.write(STATUS, 0);
    assert!(!m.dma_can_write());
    m.write(STATUS, RESET_DMA);
    assert_eq!(m.read(STATUS), 0x8000_0000);
    assert_eq!(m.dma_read(), (0, 0));
}

#[test]
fn decode_waits_for_positive_credit_and_retains_partial_output() {
    let mut m = Mdec::default();
    m.write(STATUS, RESET_DMA);
    m.write(DATA, 0x3000_0003);
    for _ in 0..3 {
        m.dma_write(0xfe00_0000);
    }
    m.advance(1536);
    assert_eq!(m.read(STATUS), 0xa400_0001); // idle credit capped at 128
    for _ in 0..11 {
        m.advance(128);
    }
    assert_eq!(m.read(STATUS), 0xa400_ffff);
    assert_eq!(m.read(DATA), 0);
    m.advance(1);
    assert!(m.dma_can_read());
    assert!(m.is_blocked());
    assert_eq!(m.read(DATA), 0x8080_8080);
    assert!(!m.is_blocked());
    assert!(!m.dma_can_read());
    m.advance(0);
    assert!(m.dma_can_read());
    let mut branch = m.clone();
    for i in 0..47 {
        assert_eq!(m.dma_read(), (0x8080_8080, i / 6 * 6));
        assert_eq!(branch.dma_read().0, 0x8080_8080);
    }
    assert_eq!(m, branch);
    assert_eq!(m.read(STATUS), 0x8400_ffff);
}

#[test]
fn zero_count_wraps_and_padding_does_not_finish_a_block() {
    let mut m = Mdec::default();
    m.write(STATUS, RESET_DMA);
    m.write(DATA, 0x2000_0000);
    m.advance(1);
    assert_eq!(m.read(STATUS), 0xa000_ffff);
    m.dma_write(0xfe00_fe00);
    assert_eq!(m.read(STATUS), 0xb000_fffe);
    assert!(m.is_blocked());
    m.dma_write(0xfe00_0000);
    m.advance(512);
    assert_eq!(m.read(DATA), 0x8888_8888);
    assert!(!m.dma_can_read());
}

fn load_tables(m: &mut Mdec) {
    for command in [0x4000_0001, 0x6000_0000] {
        m.write(DATA, command);
        m.advance(128);
        for i in 1..=32 {
            m.dma_write(0x7589_210fu32.wrapping_mul(i));
        }
    }
}

#[test]
fn table_upload_transform_packing_and_scatter_match_beetle() {
    // Whole-stream word digests from the pinned mdec.c, including signed
    // variants and the 15-bit output's optional high bit.
    let mut m = Mdec::default();
    load_tables(&mut m);
    for (mode, expected) in [
        (0, 0xb707_7d05),
        (2, 0x25f3_6615),
        (4, 0x2e46_1c67),
        (6, 0x35e9_b367),
        (8, 0x16c9_b229),
        (10, 0xc9af_3129),
        (12, 0xb2c6_0625),
        (13, 0x160f_0625),
        (14, 0x71cc_e905),
        (15, 0xef69_e905),
    ] {
        m.write(STATUS, RESET_DMA); // tables must survive soft reset
        m.write(DATA, 0x2000_000c | mode << 25);
        m.advance(128);
        for i in 0..6 {
            m.dma_write(0x0bf8_1007 + i * 2);
            m.dma_write(0xfe00_0004 + i);
        }
        let mut digest = 0u32;
        let mut count = 0i32;
        for _ in 0..28 {
            m.advance(128);
            while m.read(STATUS) >> 31 == 0 {
                let (word, offset) = m.dma_read();
                let width = [0, 0, 6, 4][mode as usize / 4];
                if width != 0 {
                    let row = count / width % 16;
                    let delta = if row < 8 { row } else { row - 15 };
                    assert_eq!(offset, (delta * width) as u32);
                } else {
                    assert_eq!(offset, 0);
                }
                digest = digest.wrapping_mul(16_777_619) ^ word;
                count += 1;
            }
        }
        assert_eq!(count, [48, 96, 192, 128][mode as usize / 4]);
        assert_eq!(digest, expected, "mode {mode}");
    }
}

#[test]
fn a_run_of_words_reads_the_same_as_one_at_a_time() {
    let mut single = Mdec::default();
    load_tables(&mut single);
    let mut runs = 0;
    for mode in [0, 4, 8, 12] {
        single.write(STATUS, RESET_DMA);
        single.write(DATA, 0x2000_0030 | mode << 25);
        single.advance(128);
        let mut run = single.clone();
        for i in 0..400u32 {
            if i % 3 != 0 && single.input.len() < 8 {
                for m in [&mut single, &mut run] {
                    m.dma_write(0x0bf8_1007 + i * 2);
                    m.dma_write(0xfe00_0004 + i % 64);
                }
            }
            for m in [&mut single, &mut run] {
                m.advance(i * 37 % 129);
            }
            if i % 5 == 0 {
                assert_eq!(single.read(DATA), run.read(DATA));
            }
            let mut words = [(0, 0); 32];
            let moved = run.dma_read_run(&mut words[..(i * 7 % 33) as usize]);
            for &word in &words[..moved] {
                assert_eq!(single.dma_read(), word);
            }
            assert!(single == run, "mode {mode}, step {i}");
            runs += usize::from(moved > 1);
        }
    }
    assert!(runs > 50, "only {runs} runs");
}

fn snapshot(m: &Mdec) -> Vec<u8> {
    use retroflux_state::State;
    let mut bytes = vec![0xff; Mdec::SIZE];
    retroflux_state::encode(m, &mut bytes).unwrap();
    bytes
}

fn restored(m: &Mdec) -> Mdec {
    let branch = retroflux_state::decode(&snapshot(m)).unwrap();
    assert_eq!(m, &branch);
    branch
}

#[test]
fn state_resumes_table_upload_and_partial_coefficients() {
    let mut m = Mdec::default();
    m.write(STATUS, RESET_DMA);
    m.write(DATA, 0x6000_0000);
    for i in 0..19 {
        m.dma_write(i * 0x123456);
    }
    let mut branch = restored(&m); // queued input before Start has credit
    for device in [&mut m, &mut branch] {
        device.advance(128);
    }
    assert_eq!(m, branch);
    branch = restored(&m);
    for device in [&mut m, &mut branch] {
        for i in 19..32 {
            device.dma_write(i * 0x123456);
        }
        device.write(DATA, 0x2800_0002);
        device.dma_write(0x0bf8_1007);
    }
    assert_eq!(m, branch);
    branch = restored(&m);
    for device in [&mut m, &mut branch] {
        device.dma_write(0xfe00_0004);
        for _ in 0..5 {
            device.advance(128);
        }
    }
    assert_eq!(m, branch);
    for _ in 0..16 {
        assert_eq!(m.dma_read(), branch.dma_read());
    }
    assert_eq!(restored(&m), branch);
}

#[test]
fn state_resumes_transform_debt_and_blocked_rgb24_drain() {
    let mut m = Mdec::default();
    load_tables(&mut m);
    m.write(DATA, 0x3000_0004);
    for i in 0..4 {
        m.dma_write(0xfe00_1007 + i);
    }
    let mut branch = restored(&m);
    for _ in 0..12 {
        m.advance(128);
        branch.advance(128);
    }
    assert_eq!(m, branch);
    assert!(m.is_blocked());
    for _ in 0..7 {
        m.dma_read();
    }
    m.read(DATA); // CPU read makes space without advancing the scatter cursor
    branch = restored(&m);
    for _ in 0..10 {
        m.advance(128);
        branch.advance(128);
        while m.read(STATUS) >> 31 == 0 {
            assert_eq!(m.dma_read(), branch.dma_read());
        }
    }
    assert_eq!(m, branch);
    assert_eq!(snapshot(&m), snapshot(&branch));
}

#[test]
fn state_rejects_invalid_phase_queues_clocks_and_table_progress() {
    let mut m = Mdec::default();
    m.write(DATA, 0x4000_0000);
    m.advance(1);
    m.dma_write(0x1234_5678);
    let bytes = snapshot(&m);
    let decoder = 19 + 3 + (32 + 32 + 48) * 4;
    for (offset, value) in [
        (8, 5),
        (9, 129),
        (17, 31),
        (19, 33),
        (20, 1),
        (decoder, 32),       // upload cursor cannot fit the remaining words
        (decoder + 130, 16), // IDCT matrix outside signed 13-bit range
        (decoder + 257, 64), // scale
        (decoder + 386, 64), // coefficient position
        (decoder + 387, 6),  // block
    ] {
        let mut bad = bytes.clone();
        bad[offset] = value;
        assert!(
            retroflux_state::decode::<Mdec>(&bad).is_err(),
            "offset {offset}"
        );
    }
}

#[cfg(feature = "profile")]
#[test]
fn profile_counts_padding_as_input_but_not_as_a_transform() {
    use crate::profile::{Counter, take};

    let _ = take();
    let mut m = Mdec::default();
    m.write(DATA, 0x2000_0002);
    m.advance(1);
    m.dma_write(0xfe00_fe00);
    m.dma_write(0xfe00_0000);
    m.advance(512);
    let counts = take();
    assert_eq!(counts[Counter::MdecCommands as usize].1, 1);
    assert_eq!(counts[Counter::MdecDecodeWords as usize].1, 2);
    assert_eq!(counts[Counter::MdecIdctBlocks as usize].1, 1);
}
