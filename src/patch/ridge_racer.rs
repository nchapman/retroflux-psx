// SPDX-License-Identifier: GPL-2.0-or-later
//! Ridge Racer. Code and addresses are those of Beetle PSX
//! `patch_manager/rr` at the revision in NOTICE-Beetle. Its source is in
//! `patches/ridge-racer`.

use super::{Data, Feature, Game, Patch, Word};

/// The game loads every file with one routine. Read the sectors that it wants
/// in one go, and tell it that none are left to wait for. It still runs the
/// game of Galaxian that is there to pass the time, for as long as the drive
/// would take, or until Start.
const FAST_IO: Patch = Patch {
    feature: Feature::FastIo,
    settles: false,
    words: &[
        Word::call(0x8003_2910, 0x8004_a7c8, CODE),      // CdRead
        Word::call(0x8003_292c, 0x8004_a7a8, CODE + 8),  // CdReadSync
        Word::call(0x8003_2cf0, 0x8002_cabc, CODE + 16), // ticks of Galaxian
    ],
    data: &[Data {
        at: 0x8084_0000,
        words: 8,
    }],
    code_at: CODE,
    code: &READ_FILES,
};

pub(super) const USA: Game = Game {
    serials: &["SCUS-94300"],
    patches: &[FAST_IO],
};

const CODE: u32 = 0x8084_0020;

#[rustfmt::skip]
const READ_FILES: [u32; 132] = [
    0x0821_0010, 0x0000_0000, 0x0821_0021, 0x0000_0000, 0x0821_007d, 0x0000_0000, 0x0000_0000,
    0x0000_0000, 0x27bd_ffe0, 0xafbf_0010, 0xafa4_0014, 0xafa5_0018, 0x0c21_0034, 0x0220_3025,
    0x8fbf_0010, 0x8fa4_0014, 0x8fa5_0018, 0x1440_0005, 0x27bd_0020, 0x3c08_8005, 0x2508_a7c8,
    0x0100_0008, 0x2406_0080, 0x03e0_0008, 0x2402_0001, 0x27bd_ffe0, 0xafbf_0010, 0xafa4_0014,
    0x0c21_0073, 0xafa5_0018, 0x8fbf_0010, 0x8fa4_0014, 0x8fa5_0018, 0x1440_0005, 0x27bd_0020,
    0x3c08_8005, 0x2508_a7a8, 0x0100_0008, 0x0000_0000, 0x03e0_0008, 0x0000_1025, 0x0000_0000,
    0x0000_0000, 0x0000_0000, 0x3c03_1f80, 0x8c62_2078, 0x0000_0000, 0x1040_0003, 0x0000_0000,
    0x1480_0003, 0x0000_0000, 0x03e0_0008, 0x0000_1025, 0x90c7_0001, 0x90c9_0000, 0x0007_4102,
    0x0008_1080, 0x0048_1021, 0x30e7_000f, 0x0002_1040, 0x0047_1021, 0x2c48_003c, 0x90c7_0002,
    0x1100_fff3, 0x0007_4102, 0x0008_3080, 0x00c8_3021, 0x30e7_000f, 0x0006_3040, 0x00c7_3021,
    0x2cc7_004b, 0x10e0_ffeb, 0x0009_3902, 0x0007_4080, 0x0107_4021, 0x0008_4040, 0x3129_000f,
    0x0109_4021, 0x0008_3900, 0x00e8_3823, 0x0007_3880, 0x00e2_1021, 0x0002_3880, 0x00e2_3821,
    0x0007_1100, 0x0047_1023, 0x0046_3021, 0x2cc2_0096, 0x1440_ffda, 0x0004_22c0, 0x3c02_8084,
    0x2442_0000, 0x24c6_ff6a, 0xac46_0010, 0xac44_0014, 0x3c04_8084, 0x2484_0010, 0xac45_0018,
    0xac40_001c, 0xac64_2078, 0x8c43_001c, 0x0000_0000, 0x1060_ffcc, 0x2403_0001, 0xac43_0004,
    0x03e0_0008, 0x2402_0001, 0x3c03_8084, 0x2463_0000, 0x8c62_0004, 0x0000_0000, 0x1040_0003,
    0x0000_0000, 0xac60_0004, 0x2402_0001, 0x03e0_0008, 0x0000_0000, 0x3c02_8017, 0x8c42_6920,
    0x3c03_1f80, 0x8c42_0000, 0x8c63_2078, 0x0000_0000, 0x1060_0003, 0x2c43_0352, 0x1460_0003,
    0x0000_0000, 0x03e0_0008, 0x0000_0000, 0x03e0_0008, 0x0000_1025, 0x0000_0000,
];
