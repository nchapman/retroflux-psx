//! Standalone R3000A throughput. A report frame is a fixed instruction window,
//! not a video frame. No firmware, media, device scheduler or recording.

use native_retroflux_psx::cpu::{Bus, Cpu};
use retroflux_sdk::CoreError;
use retroflux_test_host::bench::Report;
use std::time::Instant;

const NAME: &str = "psx/cpu/integer-load-branch";
const FRAMES: usize = 120;
const STEPS: usize = 4096 * 23;
const EXPECTED: &str = "03b15c58ae6a35f4dc89998430c8d7a7c2349ddbb0f935ebbe499f325d5ed47e";

// Enable the instruction cache via the BIU and enter RAM at address zero.
const RESET: [u32; 5] = [
    0x3c08_fffe, // lui   r8,0xfffe
    0x3409_0800, // ori   r9,r0,0x800
    0xad09_0130, // sw    r9,0x130(r8)
    0x0000_0008, // jr    r0
    0x0000_0000, // nop
];

// Each pair of iterations retires 11 + 12 instructions. The first addition
// sees the previous load; the XOR immediately after it sees the new value.
const PROGRAM: [u32; 12] = [
    0x8c01_0100, // lw    r1,0x100(r0)
    0x0041_1021, // addu  r2,r2,r1
    0x0041_1826, // xor   r3,r2,r1
    0x0003_2140, // sll   r4,r3,5
    0x0083_2021, // addu  r4,r4,r3
    0x30c5_0001, // andi  r5,r6,1
    0x10a0_0002, // beq   r5,r0,store
    0x24c6_0001, // addiu r6,r6,1      (delay slot)
    0x3884_5a5a, // xori  r4,r4,0x5a5a
    0xac04_0100, // store: sw r4,0x100(r0)
    0x0800_0000, // j     0
    0x00e4_3821, // addu  r7,r7,r4     (delay slot)
];

struct Memory {
    data: u32,
}

impl Bus for Memory {
    fn read(&mut self, address: u32, width: u32) -> u32 {
        assert_eq!(width, 4);
        assert_eq!(address & 3, 0);
        match address {
            0x100 => self.data,
            0x1fc0_0000.. => RESET[((address - 0x1fc0_0000) / 4) as usize],
            _ => PROGRAM[(address / 4) as usize],
        }
    }

    fn write(&mut self, address: u32, width: u32, value: u32) {
        assert_eq!((address, width), (0x100, 4));
        self.data = value;
    }
}

fn run(mut record: impl FnMut(u128)) -> String {
    let mut cpu = Cpu::default();
    let mut bus = Memory { data: 3 };
    let mut hash = blake3::Hasher::new();
    for _ in 0..RESET.len() + STEPS {
        cpu.step(&mut bus);
    }
    for _ in 0..FRAMES {
        let start = Instant::now();
        for _ in 0..STEPS {
            cpu.step(&mut bus);
        }
        record(start.elapsed().as_nanos());
        hash.update(&cpu.pc().to_le_bytes());
        hash.update(&cpu.cycles().to_le_bytes());
        for i in 0..32 {
            hash.update(&cpu.reg(i).to_le_bytes());
        }
        hash.update(&bus.data.to_le_bytes());
    }
    hash.finalize().to_hex().to_string()
}

fn main() -> Result<(), CoreError> {
    let mut times = Vec::with_capacity(FRAMES);
    let timed = run(|ns| times.push(ns));
    let digest = run(|_| {});
    if timed != EXPECTED || digest != EXPECTED {
        return Err(format!("{NAME}: expected {EXPECTED}, timed {timed}, replay {digest}").into());
    }
    let (slowest, &slowest_ns) = times
        .iter()
        .enumerate()
        .max_by_key(|(_, t)| *t)
        .ok_or("empty trial")?;
    times.sort_unstable();
    let percentile = |p: usize| times[(FRAMES * p).div_ceil(100) - 1];
    Report {
        name: NAME.into(),
        frames: FRAMES,
        elapsed_ns: times.iter().sum(),
        digest,
        p50_ns: percentile(50),
        p95_ns: percentile(95),
        p99_ns: percentile(99),
        slowest_start: slowest + 1,
        slowest_ns,
    }
    .print()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_trial_matches_pinned_digest() {
        let mut frames = 0;
        let digest = run(|_| frames += 1);
        assert_eq!(frames, FRAMES);
        assert_eq!(digest, EXPECTED);
    }

    #[test]
    fn delayed_operands_and_both_branch_paths_feed_the_next_iteration() {
        let mut cpu = Cpu::default();
        let mut bus = Memory { data: 3 };
        for _ in 0..RESET.len() + 11 {
            cpu.step(&mut bus);
        }
        assert_eq!((cpu.pc(), cpu.reg(2), cpu.reg(3)), (0, 0, 3));
        assert_eq!((cpu.reg(6), cpu.reg(7), bus.data), (1, 99, 99));
        for _ in 0..12 {
            cpu.step(&mut bus);
        }
        let next = (96 * 33) ^ 0x5a5a;
        assert_eq!((cpu.pc(), cpu.reg(2), cpu.reg(3)), (0, 3, 96));
        assert_eq!((cpu.reg(6), cpu.reg(7), bus.data), (2, 99 + next, next));
    }
}
