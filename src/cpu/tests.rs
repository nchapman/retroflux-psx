use super::*;
use std::collections::BTreeMap;

const BIOS: u32 = 0x1fc0_0000;
const RESET: u32 = 0xbfc0_0000;
const BIU: u32 = 0xfffe_0130;

#[derive(Default)]
struct Memory {
    bytes: BTreeMap<u32, u8>,
    reads: Vec<(u32, u32)>,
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

impl Bus for Memory {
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
        &cpu.gpr[..8],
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
    assert_eq!(&cpu.gpr[2..6], &[0xffff_ff80, 0x80ff, 0xffff_80ff, 0x80]);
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
        cpu.gpr[1] = 0x7fff_ffff;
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
        cpu.gpr[1] = a;
        cpu.gpr[2] = 3;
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
        cpu.gpr[1] = a;
        cpu.gpr[2] = b;
        let mut bus = Memory::bios(&[0x0022_001a | u32::from(!signed), 0x0000_1812, 0x0000_2010]);
        cpu.step(&mut bus);
        cpu.stall(10);
        run(&mut cpu, &mut bus, 2);
        assert_eq!((cpu.reg(3), cpu.reg(4), cpu.cycles()), (q, r, 47));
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
        cpu.gpr[1] = address;
        cpu.step(&mut Memory::bios(&[0x8c22_0000]));
        assert_eq!(cpu.cycles(), 5 + extra + if extra > 0 { 200 } else { 0 });
    }
}

fn cached(target: u32, control: u32) -> (Cpu, Memory) {
    let mut cpu = Cpu::default();
    let mut bus = Memory::bios(&[0xac22_0000, 0x0060_0008, 0]);
    cpu.gpr[1] = BIU;
    cpu.gpr[2] = control;
    cpu.gpr[3] = target;
    run(&mut cpu, &mut bus, 3);
    assert_eq!(cpu.pc(), target);
    assert_eq!(cpu.cycles(), 15);
    assert!(bus.writes.is_empty());
    (cpu, bus)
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
fn biu_masks_control_and_isolation_redirects_to_scratchpad() {
    let (mut cpu, mut bus) = cached(0xa000_0000, 0xcc0);
    bus.put(0, &[0x8c24_0000, 0, 0xac02_0440]);
    run(&mut cpu, &mut bus, 2);
    assert_eq!(cpu.reg(4), 0x880);
    cpu.cop0[SR] |= 0x10000;
    cpu.step(&mut bus);
    assert_eq!(bus.writes, [(0x1f80_0040, 4, 0xcc0)]);
}
