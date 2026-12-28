use super::*;
use std::collections::BTreeMap;

const BIOS: u32 = 0x1fc0_0000;
const RESET: u32 = 0xbfc0_0000;
const BIU: u32 = 0xfffe_0130;

#[derive(Clone, Default)]
struct Memory {
    bytes: BTreeMap<u32, u8>,
    reads: Vec<(u32, u32)>,
    synchronized: Option<u64>,
    writes: Vec<(u32, u32, u32)>,
}

impl Memory {
    fn put(&mut self, address: u32, words: &[u32]) {
        for (offset, byte) in words.iter().flat_map(|word| word.to_le_bytes()).enumerate() {
            self.bytes.insert(address + offset as u32, byte);
        }
    }

    fn bios(words: &[u32]) -> Self {
        let mut bus = Self::default();
        bus.put(BIOS, words);
        bus
    }
}

impl BatchBus for Memory {
    fn accessed(&self) -> bool {
        self.synchronized.is_some()
    }
}

impl Bus for Memory {
    fn synchronize(&mut self, cycle: u64) {
        self.synchronized = Some(cycle);
    }

    fn read(&mut self, address: u32, width: u32) -> u32 {
        self.reads.push((address, width));
        let mut result = 0;
        for n in 0..width {
            result |= u32::from(*self.bytes.get(&(address + n)).unwrap_or(&0)) << (8 * n);
        }
        result
    }
    fn write(&mut self, address: u32, width: u32, value: u32) {
        self.writes.push((address, width, value));
        for n in 0..width {
            self.bytes.insert(address + n, (value >> (8 * n)) as u8);
        }
    }
}

fn run(cpu: &mut Cpu, bus: &mut Memory, n: usize) {
    for _ in 0..n {
        cpu.step(bus);
    }
}

#[test]
fn power_and_delayed_cop0_read() {
    let mut cpu = Cpu::default();
    let mut bus = Memory::bios(&[0x4001_7800, 0x2422_0001, 0x2423_0001]);
    assert_eq!((cpu.pc(), cpu.cycles(), cpu.cop0(SR)), (RESET, 0, 0x600000));
    run(&mut cpu, &mut bus, 3);
    assert_eq!((cpu.reg(1), cpu.reg(2), cpu.reg(3)), (2, 1, 3));
    assert_eq!((cpu.pc(), cpu.cycles()), (RESET + 12, 15));
    assert_eq!(bus.reads, [(BIOS, 4), (BIOS + 4, 4), (BIOS + 8, 4)]);
}

#[test]
fn integer_ops_wrap_and_preserve_zero() {
    let mut cpu = Cpu::default();
    let mut bus = Memory::bios(&[
        0x2401_ffff, // addiu r1,zero,-1
        0x2422_0001, // addiu r2,r1,1
        0x0021_0021, // addu zero,r1,r1
        0x2823_0000, // slti r3,r1,0
        0x2c24_ffff, // sltiu r4,r1,-1
        0x0023_2804, // sllv r5,r3,r1
        0x0005_37c3, // sra r6,r5,31
        0x30c7_abcd, // andi r7,r6,0xabcd
    ]);
    run(&mut cpu, &mut bus, 8);
    assert_eq!(
        &cpu.registers.gpr[..8],
        &[0, u32::MAX, 0, 1, 0, 0x8000_0000, u32::MAX, 0xabcd]
    );
}

#[test]
fn loads_latch_operands_and_successive_loads_cancel_writeback() {
    let mut cpu = Cpu::default();
    let mut bus = Memory::bios(&[
        0x8c01_0000,
        0x8c01_0004,
        0xac01_0008,
        0xac01_000c,
        0x8c01_0000,
        0x2401_0007,
    ]);
    bus.put(0, &[123, 456]);
    run(&mut cpu, &mut bus, 2);
    assert_eq!(cpu.cycles(), 12 + 10);
    assert_eq!(cpu.reg(1), 0);
    run(&mut cpu, &mut bus, 4);
    assert_eq!(bus.writes, [(8, 4, 0), (12, 4, 456)]);
    assert_eq!(cpu.reg(1), 7);
}

#[test]
fn partial_words_forward_both_orders_without_read_modify_write() {
    for pair in [[0x8801_0004, 0x9801_0001], [0x9801_0001, 0x8801_0004]] {
        let mut cpu = Cpu::default();
        let mut bus = Memory::bios(&[pair[0], pair[1], 0, 0xa801_000c, 0xb801_0009]);
        bus.put(0, &[0x4433_2211, 0x8877_6655]);
        run(&mut cpu, &mut bus, 5);
        assert_eq!(cpu.reg(1), 0x5544_3322);
        assert_eq!(bus.writes, [(12, 1, 0x55), (9, 3, 0x443322)]);
        assert!(bus.reads.contains(&(1, 3)));
        assert!(bus.reads.contains(&(4, 1)));
        assert_eq!(bus.reads.len(), 7);
    }
}

#[test]
fn signed_loads_and_segment_aliases() {
    let mut cpu = Cpu::default();
    let mut bus = Memory::bios(&[
        0x3c01_8000,
        0x8022_0001,
        0x9423_0000,
        0x8424_0000,
        0x9025_0001,
        0x3c01_a000,
        0xa425_0002,
    ]);
    bus.put(0, &[0x80ff]);
    run(&mut cpu, &mut bus, 7);
    assert_eq!(
        &cpu.registers.gpr[2..6],
        &[0xffff_ff80, 0x80ff, 0xffff_80ff, 0x80]
    );
    assert_eq!(bus.writes, [(2, 2, 0x80)]);
}

#[test]
fn branch_slot_fault_records_taken_and_untaken_target() {
    for (branch, taken, target) in [(0x1000_0004, true, 20), (0x1400_0004, false, 8)] {
        let mut cpu = Cpu::default();
        let mut bus = Memory::bios(&[branch, 0xac01_0001]);
        run(&mut cpu, &mut bus, 2);
        assert_eq!(cpu.pc(), RESET + 0x180);
        assert_eq!(cpu.cop0(14), RESET);
        assert_eq!(cpu.cop0(6), RESET + target);
        assert_eq!(cpu.cop0(8), 1);
        assert_eq!(cpu.cop0(CAUSE), 0xb000_0014 | (u32::from(taken) << 30));
        assert!(bus.writes.is_empty());
    }
}

#[test]
fn jalr_uses_old_target_and_faults_only_after_the_slot() {
    let mut cpu = Cpu::default();
    let mut bus = Memory::bios(&[0x2401_0003, 0x0020_0809, 0x2422_0004]);
    run(&mut cpu, &mut bus, 3);
    assert_eq!(
        (cpu.pc(), cpu.reg(1), cpu.reg(2)),
        (3, RESET + 12, RESET + 16)
    );
    cpu.step(&mut bus);
    assert_eq!((cpu.cop0(8), cpu.cop0(14), cpu.cop0(CAUSE)), (3, 3, 16));
    assert_eq!(bus.reads.len(), 3);
}

#[test]
fn misaligned_target_preempts_irq_without_retiring_the_slot_load() {
    let mut cpu = Cpu::default();
    cpu.cop0[SR] |= 0x401;
    cpu.registers.gpr[1] = 3;
    let mut bus = Memory::bios(&[0x0020_0008, 0x8c02_0000]); // jr r1; lw r2,0(zero)
    bus.put(0, &[42]);
    bus.put(BIOS + 0x180, &[0x2443_0001, 0x2444_0001]);
    run(&mut cpu, &mut bus, 2);
    cpu.set_irq(true);
    cpu.step(&mut bus);
    assert_eq!(bus.reads, [(BIOS, 4), (BIOS + 4, 4), (0, 4)]);
    assert_eq!((cpu.pc(), cpu.cycles(), cpu.reg(2)), (RESET + 0x180, 17, 0));
    assert_eq!((cpu.cop0(14), cpu.cop0(8), cpu.cop0(CAUSE)), (3, 3, 0x410));
    // No instruction issued at the bad target. The handler still sees a load delay.
    run(&mut cpu, &mut bus, 2);
    assert_eq!((cpu.reg(2), cpu.reg(3), cpu.reg(4)), (42, 1, 43));
}

#[test]
fn jump_in_slot_uses_queued_pc_for_region_link_and_fault_context() {
    let mut cpu = Cpu::default();
    cpu.registers.gpr[1] = 0x8000_0100;
    let mut bus = Memory::bios(&[0x0020_0008, 0x0c00_0020]); // jr r1; jal 0x80
    bus.put(0x100, &[0x0000_000c]); // syscall in the JAL slot
    run(&mut cpu, &mut bus, 2);
    assert_eq!((cpu.pc(), cpu.reg(31)), (0x8000_0100, 0x8000_0104));
    cpu.step(&mut bus);
    assert_eq!(bus.reads, [(BIOS, 4), (BIOS + 4, 4), (0x100, 4)]);
    assert_eq!((cpu.cop0(14), cpu.cop0(6)), (0x8000_00fc, 0x8000_0080));
    assert_eq!((cpu.cop0(CAUSE), cpu.cycles()), (0xc000_0020, 15));
}

#[test]
fn dma_refetch_holds_the_slot_until_irq_dispatch() {
    let mut cpu = Cpu::default();
    cpu.cop0[SR] |= 0x401;
    let mut bus = Memory::bios(&[0x1000_0004, 0x2401_0007]);
    cpu.step(&mut bus);
    cpu.set_irq(true);
    cpu.halt_fetch(&mut bus, 2);
    assert_eq!((cpu.pc(), cpu.cycles()), (RESET + 4, 10));
    cpu.step(&mut bus);
    assert_eq!(bus.reads, [(BIOS, 4), (BIOS + 4, 4), (BIOS + 4, 4)]);
    assert_eq!((cpu.reg(1), cpu.cycles()), (0, 15));
    assert_eq!((cpu.cop0(14), cpu.cop0(6)), (RESET, RESET + 20));
    assert_eq!(cpu.cop0(CAUSE), 0xd000_0400);
}

#[test]
fn irq_pushes_status_commits_prior_load_and_rfe_restores_mode() {
    let mut cpu = Cpu::default();
    let mut bus = Memory::bios(&[0x2401_0401, 0x4081_6000, 0x8c02_0004, 0x2403_0007]);
    bus.put(4, &[99]);
    bus.put(0x80, &[0x4200_0010]);
    run(&mut cpu, &mut bus, 3);
    cpu.set_irq(true);
    cpu.step(&mut bus);
    assert_eq!((cpu.pc(), cpu.reg(2), cpu.reg(3)), (0x8000_0080, 99, 0));
    assert_eq!(
        (cpu.cop0(14), cpu.cop0(SR), cpu.cop0(CAUSE)),
        (RESET + 12, 0x404, 0x1000_0400)
    );
    cpu.set_irq(false);
    cpu.step(&mut bus);
    assert_eq!(cpu.cop0(SR), 0x401);
    assert_eq!(cpu.cop0(CAUSE), 0x1000_0000);
}

#[test]
fn cop0_write_masks_and_read_only_registers() {
    let mut cpu = Cpu::default();
    let mut bus = Memory::bios(&[
        0x2401_ffff,
        0x4081_3800,
        0x4081_6800,
        0x4081_7800,
        0x4081_6000,
    ]);
    cpu.set_irq(true);
    run(&mut cpu, &mut bus, 5);
    assert_eq!(
        (cpu.cop0(7), cpu.cop0(13), cpu.cop0(15), cpu.cop0(12)),
        (0xff80_003f, 0x700, 2, 0xf27f_ff3f)
    );
}

#[test]
fn traps_do_not_write_back() {
    for (word, code) in [
        (0x2021_0001, 12),
        (0x0021_0820, 12),
        (0x0000_000c, 8),
        (0x0000_000d, 9),
        (0x4001_0000, 10),
        (0x4801_0000, 11),
        (0x8c01_0002, 4),
        (0xffff_ffff, 10),
    ] {
        let mut cpu = Cpu::default();
        cpu.registers.gpr[1] = 0x7fff_ffff;
        cpu.step(&mut Memory::bios(&[word]));
        assert_eq!(cpu.cop0(CAUSE) >> 2 & 31, code, "{word:08x}");
        assert_eq!(cpu.reg(1), 0x7fff_ffff);
        assert_eq!(cpu.pc(), RESET + 0x180);
    }
}

#[test]
fn multiply_uses_first_operand_and_mflo_waits_for_result() {
    for (a, signed, latency) in [
        (2047, true, 7),
        (2048, true, 10),
        (1 << 20, true, 14),
        (u32::MAX, true, 7),
        (u32::MAX, false, 14),
    ] {
        let mut cpu = Cpu::default();
        cpu.registers.gpr[1] = a;
        cpu.registers.gpr[2] = 3;
        let mut bus = Memory::bios(&[0x0022_0018 | u32::from(!signed), 0x0000_1812, 0x0000_2010]);
        run(&mut cpu, &mut bus, 2);
        assert_eq!(cpu.cycles(), 5 + latency);
        cpu.step(&mut bus);
        assert_eq!(cpu.reg(3), a.wrapping_mul(3));
        assert_eq!(
            cpu.reg(4),
            if a != u32::MAX {
                0
            } else if signed {
                u32::MAX
            } else {
                2
            }
        );
    }
}

#[test]
fn divide_edge_cases_and_dma_stalls() {
    for (a, b, signed, q, r) in [
        (0x8000_0000, u32::MAX, true, 0x8000_0000, 0),
        (u32::MAX, 0, true, 1, u32::MAX),
        (7, 0, true, u32::MAX, 7),
        (u32::MAX, 0, false, u32::MAX, u32::MAX),
        (11, 3, false, 3, 2),
    ] {
        let mut cpu = Cpu::default();
        cpu.registers.gpr[1] = a;
        cpu.registers.gpr[2] = b;
        let mut bus = Memory::bios(&[0x0022_001a | u32::from(!signed), 0x0000_1812, 0x0000_2010]);
        cpu.step(&mut bus);
        cpu.stall(10);
        run(&mut cpu, &mut bus, 2);
        assert_eq!((cpu.reg(3), cpu.reg(4), cpu.cycles()), (q, r, 47));
    }
}

#[test]
fn register_reads_dispatch_before_the_wait_unless_the_device_catches_up() {
    for (op, address, cost, dispatch) in [
        (0x8c22_0000, 0x1f80_10a8, 1, 7), // DMA
        (0x8c22_0000, 0x1f80_1070, 1, 7), // IRQ
        (0x9022_0000, 0x1f80_1800, 6, 7), // CD status
        (0x9422_0000, 0x1f80_1800, 12, 7),
        (0x8c22_0000, 0x1f80_1800, 24, 7),
        (0x8c22_0000, 0x1f80_1824, 1, 7),   // MDEC
        (0x9422_0000, 0x1f80_1dae, 16, 23), // SPU
        (0x8c22_0000, 0x1f80_1c00, 36, 43),
        (0x9422_0000, 0x1f80_1044, 1, 8), // serial
    ] {
        for steal in [0, 200] {
            let mut cpu = Cpu::default();
            let mut bus = Memory::bios(&[op]);
            cpu.set_dma_cycle_steal(steal);
            cpu.registers.gpr[1] = address;
            cpu.step(&mut bus);
            let dma = u64::from(steal);
            assert_eq!(bus.synchronized, Some(dispatch + dma), "{address:#x}");
            assert_eq!(cpu.cycles(), 9 + dma + cost, "{address:#x}");
        }
    }
}

#[test]
fn stock_read_costs_exclude_scratchpad_from_dma_and_waits() {
    for (address, extra) in [
        (0, 7),
        (0x1f80_0000, 0),
        (0x1f80_1070, 5),
        (0x1f80_1800, 28),
        (0x1f80_1c00, 40),
        (BIOS, 4),
    ] {
        let mut cpu = Cpu::default();
        cpu.set_dma_cycle_steal(300);
        cpu.registers.gpr[1] = address;
        cpu.step(&mut Memory::bios(&[0x8c22_0000]));
        assert_eq!(cpu.cycles(), 5 + extra + if extra > 0 { 200 } else { 0 });
    }
}

fn cached(target: u32, control: u32) -> (Cpu, Memory) {
    let mut cpu = Cpu::default();
    let mut bus = Memory::bios(&[0xac22_0000, 0x0060_0008, 0]);
    cpu.registers.gpr[1] = BIU;
    cpu.registers.gpr[2] = control;
    cpu.registers.gpr[3] = target;
    run(&mut cpu, &mut bus, 3);
    assert_eq!(cpu.pc(), target);
    assert_eq!(cpu.cycles(), 15);
    assert!(bus.writes.is_empty());
    (cpu, bus)
}

#[test]
fn dispatch_matches_single_issue_for_every_primary_and_special_selector() {
    use retroflux_state::{State, encode};
    let mut expected = vec![0; Cpu::SIZE];
    let mut actual = expected.clone();
    for op in 0..64 {
        for word in [0x0085_31c0 | op, (op << 26) | 0x0085_31e1] {
            let (mut cpu, mut bus) = cached(0, 0x800);
            cpu.registers.gpr[4] = 0x200;
            cpu.registers.gpr[5] = 7;
            bus.put(0, &[word]);
            let mut single = cpu.clone();
            let mut control = bus.clone();
            single.step(&mut control);
            cpu.run_chunk(&mut bus, cpu.cycles() + 1);
            encode(&single, &mut expected).unwrap();
            encode(&cpu, &mut actual).unwrap();
            assert!(actual == expected, "instruction {word:08x}");
            assert_eq!(bus.reads, control.reads);
            assert_eq!(bus.writes, control.writes);
        }
    }
}

#[test]
fn dispatch_respects_cached_deadlines_including_zero_cycle_successors() {
    use retroflux_state::{State, encode};
    let (mut cpu, mut bus) = cached(0, 0x800);
    // Load, independent arithmetic, backward branch and its delay slot.
    bus.put(0, &[0x8c06_0200, 0x2484_0001, 0x1000_fffd, 0x0086_2821]);
    bus.put(0x200, &[123]);
    for ticks in 1..=120 {
        let mut single = cpu.clone();
        let mut control = bus.clone();
        let deadline = cpu.cycles() + ticks;
        while single.cycles() < deadline {
            single.step(&mut control);
        }
        while cpu.cycles() < deadline {
            cpu.run_chunk(&mut bus, deadline);
        }
        let mut expected = vec![0; Cpu::SIZE];
        let mut actual = expected.clone();
        encode(&single, &mut expected).unwrap();
        encode(&cpu, &mut actual).unwrap();
        assert!(actual == expected, "deadline {deadline}");
        assert_eq!(bus.reads, control.reads);
    }
}

#[test]
fn dispatch_matches_single_issue_around_misaligned_jumps_and_a_disabled_cache() {
    use retroflux_state::{State, encode};
    // Entering a line at its second word leaves the first invalid, which the
    // cache marks with bit 1 of its address: the jump's target.
    let jump = [0x0800_0005, 0, 0, 0, 0, 0x0060_0008, 0x2484_0001, 0];
    // SW to the cache control, then instructions that are still in the line.
    let disable = [0xac20_0000, 0x2484_0001, 0x2484_0001, 0x2484_0001];
    // The fault itself takes no time, so run into its handler.
    for (program, steps) in [(&jump[..], 6), (&disable[..], 4)] {
        let (mut cpu, mut bus) = cached(0, 0x800);
        cpu.registers.gpr[3] = 0x12;
        bus.put(0, program);
        let mut single = cpu.clone();
        let mut control = bus.clone();
        run(&mut single, &mut control, steps);
        let end = single.cycles();
        while cpu.cycles() < end {
            cpu.run_chunk(&mut bus, end);
        }
        let mut expected = vec![0; Cpu::SIZE];
        let mut actual = expected.clone();
        encode(&single, &mut expected).unwrap();
        encode(&cpu, &mut actual).unwrap();
        assert!(actual == expected, "{program:x?}");
        assert_eq!(bus.reads, control.reads);
    }
}

#[test]
fn dispatch_stops_at_mmio_and_arbitrates_after_enabling_or_deferring_irq() {
    for (word, status) in [
        (0x8ca2_0000, 0),           // LW from interrupt controller
        (0xaca2_0000, 0),           // SW to interrupt controller
        (0x4084_6000, 0),           // MTC0 SR enables pending IRQ
        (0x4802_0800, CU2 | 0x401), // MFC2 defers IRQ for one issue
    ] {
        let (mut cpu, mut bus) = cached(0, 0x800);
        cpu.registers.gpr[4] = 0x401;
        cpu.registers.gpr[5] = 0x1f80_1070;
        cpu.cop0[SR] |= status;
        cpu.set_irq(true);
        bus.put(0, &[word, 0x2406_0001]);
        cpu.run_chunk(&mut bus, 1000);
        assert_eq!(cpu.pc(), 4);
        assert_eq!(bus.accessed(), word >> 26 >= 0x20);
        if !bus.accessed() {
            cpu.run_chunk(&mut bus, 1000);
            assert_eq!(cpu.cop0(14), 4);
            assert_eq!(cpu.reg(6), 0);
        }
    }
}

#[cfg(feature = "profile")]
#[test]
fn profile_separates_fetch_dispatch_and_preemption() {
    use crate::profile::{Counter, take};
    let (mut cpu, mut bus) = cached(8, 0x800);
    bus.put(8, &[0x8ca2_0000, 0xaca2_0000]); // lw; sw
    cpu.registers.gpr[5] = 0x1f80_1070;
    let _ = take();
    cpu.halt_fetch(&mut bus, 10);
    run(&mut cpu, &mut bus, 2);
    cpu.cop0[SR] |= 0x401;
    cpu.set_irq(true);
    cpu.step(&mut bus);
    cpu.pc |= 1;
    cpu.step(&mut bus);
    let counts = take();
    let count = |counter: Counter| counts[counter as usize].1;
    assert_eq!(count(Counter::CpuHaltFetches), 1);
    assert_eq!(count(Counter::CpuCacheMisses), 2);
    assert_eq!(count(Counter::CpuCacheFillWords), 6);
    assert_eq!(count(Counter::CpuCacheHits), 2);
    assert_eq!(count(Counter::CpuSteps), 4);
    assert_eq!(count(Counter::CpuInstructions), 2);
    assert_eq!(count(Counter::CpuInterrupts), 1);
    assert_eq!(count(Counter::CpuExceptions), 2);
    assert_eq!(count(Counter::CpuMmioReads), 1);
    assert_eq!(count(Counter::CpuMmioWrites), 1);
}

#[cfg(feature = "profile")]
#[test]
fn profile_counts_the_probe_once_and_only_skipped_turns_as_folded() {
    use crate::profile::{Counter, take};
    let (mut cpu, mut bus) = cached(0, 0x800);
    bus.put(0, &[0x8c02_0200, 0, 0x1444_fffd, 0]);
    bus.put(0x200, &[1]);
    run(&mut cpu, &mut bus, 9);
    let start = cpu.cycles();
    let mut single = cpu.clone();
    run(&mut single, &mut bus, 4);
    let period = single.cycles() - start;
    let _ = take();
    cpu.fold_poll(&mut bus, start + 20 * period);
    let counts = take();
    let count = |counter: Counter| counts[counter as usize].1;
    assert_eq!(count(Counter::CpuPollProbes), 1);
    assert_eq!(count(Counter::CpuPollTurns), 1);
    assert_eq!(count(Counter::CpuInstructions), 4);
    assert_eq!(count(Counter::CpuCacheHits), 4);
    assert_eq!(count(Counter::CpuDataReads), 1);
    // The twentieth turn reaches the deadline and is left for single issue.
    assert_eq!(count(Counter::CpuFoldedTurns), 18);
    assert_eq!(count(Counter::CpuFoldedInstructions), 18 * 4);
    assert_eq!(count(Counter::CpuFoldedCycles), 18 * period);
}

// Compare against single issue at every possible position around the loop,
// including a zero-cost successor and the turn on which a branch changes.
fn check_poll(program: &[u32], initial: u32, stop: u32, folds: bool) {
    use retroflux_state::{State, encode};
    let (mut cpu, mut bus) = cached(0, 0x800);
    cpu.registers.gpr[4] = stop;
    bus.put(0, program);
    bus.put(0x200, &[initial]);
    run(&mut cpu, &mut bus, 2 * program.len() + 1);
    assert_eq!(cpu.pc(), 4);
    let mut skipped = false;
    for ticks in (60..180).chain([256, 500, 768]) {
        let deadline = cpu.cycles() + ticks;
        let trial = |fold: bool| {
            let mut core = cpu.clone();
            let mut ram = bus.clone();
            if fold {
                core.fold_poll(&mut ram, deadline);
            }
            while core.cycles() < deadline {
                core.step(&mut ram);
            }
            let mut state = vec![0; Cpu::SIZE];
            encode(&core, &mut state).unwrap();
            (state, ram)
        };
        let (single, control) = trial(false);
        let (batch, fast) = trial(true);
        assert!(single == batch, "pipeline diverged at {ticks}");
        assert_eq!(control.bytes, fast.bytes, "RAM at {ticks}");
        if cfg!(feature = "diagnostics") {
            assert_eq!(control.writes, fast.writes);
        }
        skipped |= fast.reads.len() < control.reads.len();
    }
    assert_eq!(skipped, folds);
}

#[test]
fn status_poll_skips_reads_only_while_the_register_is_stable() {
    for (load, gpu_status, folds) in [
        (0x8d09_1814, true, true),
        (0x8d09_1814, false, false), // draw credit may change the idle bit
        (0x8d09_10a8, false, true),
        (0x9509_1044, false, true),
        (0x8d09_1074, false, true),
        (0x8d09_1040, false, false), // consuming serial DATA
    ] {
        let (mut cpu, mut bus) = cached(0, 0x800);
        cpu.registers.gpr[8] = 0x1f80_0000;
        bus.put(0, &[load, 0, 0x1000_fffd, 0]);
        run(&mut cpu, &mut bus, 9);
        assert_eq!(cpu.pc(), 4);
        bus.reads.clear();
        bus.synchronized = None;
        let deadline = cpu.cycles() + 768;
        let window = PollWindow {
            scanlines: false,
            gpu_status,
            cd_bank: 0,
            loose: false,
        };
        let reads = |batch: bool| {
            let mut core = cpu.clone();
            let mut ram = bus.clone();
            if batch {
                core.seek_poll(&mut ram, deadline, window);
                assert!(core.cycles() < deadline);
            }
            while core.cycles() < deadline {
                core.step(&mut ram);
            }
            ram.reads.len()
        };
        assert_eq!(
            reads(true) < reads(false),
            folds,
            "load={load:x} stable={gpu_status}"
        );
    }
}

#[test]
fn cached_ram_poll_stops_before_deadlines_and_rejects_device_reads() {
    let mut program = [0x8c02_0200, 0, 0x1444_fffd, 0];
    check_poll(&program, 1, 0, true);
    // A non-idempotent computation must never be folded.
    program[1] = 0x24a5_0001;
    check_poll(&program, 1, 0, false);
    let (mut cpu, mut bus) = cached(0, 0x800);
    cpu.registers.gpr[5] = 0x1f80_1000;
    bus.put(0, &[0x8ca2_0100, 0, 0x1000_fffd, 0]);
    run(&mut cpu, &mut bus, 9);
    bus.synchronized = None;
    let deadline = cpu.cycles() + 768;
    cpu.fold_poll(&mut bus, deadline);
    assert!(bus.synchronized.is_none());
    assert_eq!(cpu.pc(), 0);
}

#[test]
fn read_only_polls_preserve_signed_and_unsigned_ram_lanes() {
    // LB/LBU at the last byte; LH/LHU at the high half of the same word.
    for load in [0x8002_0203, 0x9002_0203, 0x8402_0202, 0x9402_0202] {
        check_poll(&[load, 0, 0x1444_fffd, 0], 0x8001_0000, 0, true);
    }
}

#[test]
fn counter_poll_cannot_fold_a_narrow_alias_of_the_changing_word() {
    // Increment, then read the low byte through the same register before
    // comparing. After wrap, the branch observes zero, not the full count.
    let program = [
        0x8c02_0200,
        0,
        0x2442_0001,
        0xac02_0200,
        0x9002_0200,
        0,
        0x1044_0004,
        0,
        0x3c02_0000,
        0x1000_fff6,
        0,
    ];
    check_poll(&program, 248, 0, false);
}

#[test]
fn post_update_poll_stops_before_zero_and_preserves_both_old_copies() {
    // Read an independent word, load the counter twice, branch on the
    // original value and store the updated value in the delay slot.
    let mut program = [
        0x8c06_0204,
        0,
        0x8c02_0200,
        0x8c03_0200,
        0,
        0x2465_ffff,
        0x1440_fff9,
        0xac05_0200,
    ];
    check_poll(&program, 10, 0, !cfg!(feature = "diagnostics"));
    program[5] = 0x2465_0001;
    check_poll(&program, u32::MAX - 9, 0, !cfg!(feature = "diagnostics"));
    // The extra read must not leak the evolving value through another register.
    program[0] = 0x8c06_0200;
    check_poll(&program, u32::MAX - 9, 0, false);

    // A separate read is fine, but copying a carried register is not.
    let escape = [
        0x8c06_0204,
        0,
        0x2447_0000,
        0x8c02_0200,
        0x8c03_0200,
        0,
        0x2465_ffff,
        0x1440_fff8,
        0xac05_0200,
    ];
    check_poll(&escape, 10, 0, false);
}

#[cfg(not(feature = "diagnostics"))]
#[test]
fn post_update_head_commits_first_reload_and_keeps_second_pending() {
    let (mut cpu, mut bus) = cached(0, 0x800);
    let program = [
        0x8c02_0200,
        0x8c03_0200,
        0,
        0x2465_ffff,
        0x1440_fffb,
        0xac05_0200,
    ];
    bus.put(0, &program);
    bus.put(0x200, &[100]);
    run(&mut cpu, &mut bus, 2 * program.len() + 2);
    let mut single = cpu.clone();
    let mut ram = bus.clone();
    let deadline = cpu.cycles() + 500;
    cpu.fold_poll(&mut bus, deadline);
    assert_eq!(cpu.pc(), 8);
    assert!(cpu.cycles() < deadline);
    let mut turns = 0;
    while single.cycles() < cpu.cycles() {
        run(&mut single, &mut ram, program.len());
        turns += 1;
    }
    assert!(turns > 1);
    assert_eq!(single.cycles(), cpu.cycles());
    assert_eq!(single.registers.gpr, cpu.registers.gpr);
    assert!(single.load == cpu.load);
    assert_eq!(ram.bytes, bus.bytes);
    let stored = bus.read(0x200, 4);
    assert_eq!(cpu.reg(2), stored);
    assert_eq!(cpu.reg(3), stored + 1);
    assert_eq!(cpu.reg(5), stored);
    assert_eq!(cpu.load.unwrap().value, stored);
}

#[test]
fn cached_counter_stops_at_equality_across_signed_and_unsigned_wrap() {
    // Increment a RAM counter; exit on equality, otherwise clear r2 and loop.
    let mut program = [
        0x8c02_0200,
        0,
        0x2442_0001,
        0xac02_0200,
        0x1044_0004,
        0,
        0x3c02_0000,
        0x1000_fff8,
        0,
    ];
    check_poll(&program, u32::MAX - 5, 4, !cfg!(feature = "diagnostics"));
    program[2] = 0x2442_ffff;
    check_poll(
        &program,
        0x8000_0004,
        0x7fff_fffa,
        !cfg!(feature = "diagnostics"),
    );
    // A register other than the counter would carry its value out.
    program[6] = 0x0040_2821;
    check_poll(&program, 200, 0, false);
}

#[test]
fn mirrored_ram_line_fills_match_word_reads_including_stale_slots() {
    use retroflux_state::{State, encode};
    struct Lines(crate::bus::Memory);
    impl Bus for Lines {
        fn ram_line(&mut self, address: u32) -> Option<[u32; 4]> {
            Some(self.0.ram_line(address))
        }
        fn read(&mut self, _: u32, _: u32) -> u32 {
            panic!("expected a line fill")
        }
        fn write(&mut self, _: u32, _: u32, _: u32) {
            unreachable!()
        }
    }

    let mut lines = Lines(crate::bus::Memory::with_program(&[]));
    let mut actual = vec![0; Cpu::SIZE];
    let mut expected = actual.clone();
    for offset in [0, 4, 8, 12] {
        let (mut cpu, mut bus) = cached(0, 0x800);
        bus.put(0, &[1, 2, 3, 4]);
        cpu.fetch(&mut bus);
        // Conflict at the same cache index through the fourth RAM mirror.
        cpu.pc = 0x8060_1000 + offset;
        let data = [0x1234_5678, 0x8765_4321, 0xabab_cdcd, 0x7654_3210];
        bus.put(0x60_1000, &data);
        for (i, word) in data.into_iter().enumerate() {
            lines.0.write(0x1000 + i as u32 * 4, 4, word);
        }
        let mut scalar = cpu.clone();
        assert_eq!(cpu.fetch(&mut lines), scalar.fetch(&mut bus));
        encode(&cpu, &mut actual).unwrap();
        encode(&scalar, &mut expected).unwrap();
        assert!(actual == expected, "offset {offset}");
    }
}

#[test]
fn cache_fills_only_tail_and_keeps_stale_code_until_invalidated() {
    let (mut cpu, mut bus) = cached(0x8000_0008, 0x804);
    bus.put(0, &[0, 0, 0x1000_ffff, 0x2484_0001]);
    run(&mut cpu, &mut bus, 2);
    assert_eq!(&bus.reads[3..], &[(8, 4), (12, 4)]);
    assert_eq!(cpu.cycles(), 22);
    bus.put(12, &[0x2484_0004]);
    run(&mut cpu, &mut bus, 2);
    assert_eq!((cpu.reg(4), cpu.cycles()), (2, 24));
    assert_eq!(bus.reads.len(), 5);
    // Use an uncached alias to execute the isolated tag store.
    cpu.pc = 0xa000_0100;
    cpu.next = 0x8000_0008;
    cpu.cop0[SR] |= 0x10000;
    bus.put(0x100, &[0xac60_0000]);
    run(&mut cpu, &mut bus, 3);
    assert!(bus.writes.is_empty());
    assert_eq!((cpu.reg(4), cpu.cycles()), (6, 36));
}

#[test]
fn cached_dma_hold_skips_to_deadline_without_committing_load() {
    let (mut cpu, mut bus) = cached(0, 0x800);
    bus.put(0, &[0x8c04_0010, 0x2485_0001, 0x2486_0001, 0]);
    bus.put(16, &[123]);
    cpu.step(&mut bus);
    assert_eq!(cpu.cycles(), 30);
    cpu.halt_fetch(&mut bus, 11);
    assert_eq!((cpu.pc(), cpu.cycles(), cpu.reg(4)), (4, 41, 0));
    run(&mut cpu, &mut bus, 2);
    assert_eq!((cpu.reg(4), cpu.reg(5), cpu.reg(6)), (123, 1, 124));
    assert_eq!(cpu.cycles(), 42);
    assert_eq!(&bus.reads[3..], &[(0, 4), (4, 4), (8, 4), (12, 4), (16, 4)]);
}

#[test]
fn cached_load_overlaps_until_register_dependency() {
    let (mut cpu, mut bus) = cached(0, 0x800);
    bus.put(0, &[0x8c04_0010, 0, 0x2485_0001, 0]);
    bus.put(16, &[123]);
    cpu.step(&mut bus);
    assert_eq!(cpu.cycles(), 30);
    cpu.step(&mut bus);
    assert_eq!(cpu.cycles(), 31);
    cpu.step(&mut bus);
    assert_eq!((cpu.reg(5), cpu.cycles()), (124, 31));
    cpu.step(&mut bus);
    assert_eq!(cpu.cycles(), 32);
}

#[test]
fn empty_load_slot_redirects_cached_read_overlap() {
    // LW, delay slot, two independent instructions. The first independent
    // instruction absorbs a cycle, then the dummy writeback selects r4|2 or r6|2.
    for (lw, expected) in [(0x8c04_0010, 32), (0x8c06_0010, 31)] {
        let (mut cpu, mut bus) = cached(0, 0x800);
        bus.put(0, &[lw, 0, 0, 0]);
        run(&mut cpu, &mut bus, 3);
        assert_eq!(cpu.cycles(), 31);
        cpu.step(&mut bus);
        assert_eq!(cpu.cycles(), expected);
    }
}

#[test]
fn biu_masks_control_and_isolation_redirects_to_scratchpad() {
    let (mut cpu, mut bus) = cached(0xa000_0000, 0xcc0);
    bus.put(0, &[0x8c24_0000, 0, 0xac02_0440]);
    run(&mut cpu, &mut bus, 2);
    assert_eq!(cpu.reg(4), 0x880);
    cpu.cop0[SR] |= 0x10000;
    cpu.step(&mut bus);
    assert_eq!(bus.writes, [(0x1f80_0040, 4, 0xcc0)]);
}

const CU2: u32 = 1 << 30;

#[test]
fn cop2_transfers_latch_sources_and_replace_pending_loads() {
    let mut cpu = Cpu::default();
    cpu.cop0[SR] |= CU2;
    cpu.registers.gpr[1] = 0x1234_8001;
    let mut bus = Memory::bios(&[
        0x8c01_0000, // lw r1,0(zero)
        0x4881_0800, // mtc2 r1,VZ0 uses old r1
        0x48c1_2000, // ctc2 r1,RT33 uses new r1
        0x4802_0800, // mfc2 r2,VZ0
        0x2443_0001, // delay slot reads old r2
        0x8c02_0000, // canceled by cfc2
        0x4842_2000, // cfc2 r2,RT33
        0x2444_0001,
    ]);
    bus.put(0, &[0xabcd_4567]);
    run(&mut cpu, &mut bus, 7);
    assert_eq!((cpu.reg(2), cpu.reg(3)), (0xffff_8001, 1));
    cpu.step(&mut bus);
    assert_eq!((cpu.reg(2), cpu.reg(4)), (0x4567, 0xffff_8002));
}

#[test]
fn cop2_commands_serialize_and_cached_reads_absorb_the_wait() {
    // Unlike a memory read, MFC2 leaves the dummy selector bit set. Only
    // r6 still selects its own wait after the delay slot commits the load.
    for (mfc2, expected) in [(0x4804_c000, 32), (0x4806_c000, 31)] {
        let (mut cpu, mut bus) = cached(0, 0x800);
        cpu.cop0[SR] |= CU2;
        bus.put(0, &[0x4a00_0006, mfc2, 0, 0]); // NCLIP, mfc2 rt,MAC0
        cpu.step(&mut bus);
        assert_eq!(cpu.cycles(), 23);
        run(&mut cpu, &mut bus, 3);
        assert_eq!(cpu.cycles(), expected);
    }

    let mut cpu = Cpu::default();
    cpu.cop0[SR] |= CU2;
    let mut bus = Memory::bios(&[0x4a00_0006, 0x4a00_0006, 0x48c1_0000]);
    run(&mut cpu, &mut bus, 3);
    assert_eq!(cpu.cycles(), 5 + 7 + 7);
}

#[test]
fn cop2_memory_waits_before_bus_access_and_uses_data_register_views() {
    let mut cpu = Cpu::default();
    cpu.cop0[SR] |= CU2;
    cpu.registers.gpr[1] = 0x8000_0004;
    let mut bus = Memory::bios(&[
        0x4a00_0006, // NCLIP
        0xc829_fffc, // lwc2 IR1,-4(r1)
        0x4a00_0028, // SQR
        0x4a00_0006, // NCLIP
        0xe839_0000, // swc2 MAC1,0(r1)
    ]);
    bus.put(0, &[0xabcd_fffd]);
    run(&mut cpu, &mut bus, 2);
    assert_eq!(cpu.cycles(), 5 + 7 + 2 + 3 + 1);
    run(&mut cpu, &mut bus, 2);
    let mut checkpoint = cpu.clone();
    cpu.step(&mut bus);
    assert_eq!(cpu.cycles(), 18 + 5 + 5 + 7);
    checkpoint.stall(10);
    checkpoint.step(&mut bus);
    assert_eq!(checkpoint.cycles(), 28 + 10 + 5);
    assert_eq!(bus.writes, [(4, 4, 9), (4, 4, 9)]);
}

#[test]
fn cop2_faults_precede_interlocks_and_bus_access() {
    for (word, enabled, code) in [
        (0x4801_0000, false, 11),
        (0xc801_0003, false, 11),
        (0xe801_0003, false, 11),
        (0xc801_0003, true, 4),
        (0xe801_0003, true, 5),
    ] {
        let mut cpu = Cpu::default();
        cpu.cop0[SR] |= CU2;
        let mut bus = Memory::bios(&[0x4a00_0030, 0x8c01_0000, word]);
        bus.put(0, &[123]);
        run(&mut cpu, &mut bus, 2);
        if !enabled {
            cpu.cop0[SR] &= !CU2;
        }
        cpu.step(&mut bus);
        assert_eq!(cpu.cop0(CAUSE), 0x2000_0000 | (code << 2));
        assert_eq!(cpu.cop0(8), if enabled { 3 } else { 0 });
        assert_eq!((cpu.reg(1), cpu.cycles()), (123, 22));
        assert_eq!(bus.reads.len(), 4);
        assert!(bus.writes.is_empty());
    }
}

#[test]
fn cop2_slot_defers_irq_then_interrupt_commits_transfer_at_target() {
    let mut cpu = Cpu::default();
    cpu.cop0[SR] |= CU2 | 0x401;
    cpu.registers.gpr[1] = 42;
    let mut bus = Memory::bios(&[
        0x4881_0800, // mtc2 r1,VZ0
        0x1000_0002, // beq zero,zero,+2
        0x4802_0800, // mfc2 r2,VZ0
        0,
        0x8c02_0000, // preempted: must not cancel the pending MFC2
    ]);
    run(&mut cpu, &mut bus, 2);
    cpu.set_irq(true);
    cpu.step(&mut bus);
    assert_eq!((cpu.pc(), cpu.reg(2), cpu.cycles()), (RESET + 16, 0, 15));
    cpu.step(&mut bus);
    assert_eq!((cpu.cop0(14), cpu.cop0(CAUSE)), (RESET + 16, 0x3000_0400));
    assert_eq!((cpu.reg(2), cpu.cycles()), (42, 20));
    assert_eq!(
        bus.reads,
        [(BIOS, 4), (BIOS + 4, 4), (BIOS + 8, 4), (BIOS + 16, 4)]
    );
}

#[test]
fn cop2_branch_and_unknown_subop_bypass_busy_gte_and_defer_irq() {
    let mut cpu = Cpu::default();
    cpu.cop0[SR] |= CU2 | 0x401;
    let mut bus = Memory::bios(&[
        0x4a00_0030, // RTPT
        0x4900_0002, // bc2f taken
        0x4820_0000, // unassigned COP2 in delay slot
        0,
        0xc801_0000, // LWC2 does not defer the interrupt
    ]);
    cpu.set_irq(true);
    run(&mut cpu, &mut bus, 3);
    assert_eq!((cpu.pc(), cpu.cycles()), (RESET + 16, 15));
    cpu.step(&mut bus);
    assert_eq!(cpu.cop0(CAUSE), 0x2000_0400);
    assert_eq!((cpu.cop0(14), cpu.cycles()), (RESET + 16, 20));
    assert_eq!(bus.reads.len(), 4);
}
