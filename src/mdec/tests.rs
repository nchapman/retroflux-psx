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
