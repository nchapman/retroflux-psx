// SPDX-License-Identifier: GPL-2.0-or-later
use super::{CAUSE, Cpu, Probe, SR, effects::pending, step};

#[test]
fn reserved_primary_and_special_words_retire_the_load_then_trap() {
    // Independent holes from the two CPU_RunReal dispatch tables. COP0 has
    // its own reserved subencodings, checked separately below.
    for op in 0..64 {
        if op == 16 {
            continue;
        }
        for function in 0..64 {
            let reserved = if op == 0 {
                matches!(function, 1 | 5 | 10 | 11 | 14 | 15 | 20..=23 | 28..=31 | 40 | 41 | 44..=63)
            } else {
                matches!(op, 20..=31 | 39 | 44 | 45 | 47 | 52..=55 | 60..=63)
            };
            for fields in [0, 0x0022_0000, 0x0155_5540, 0x02aa_aa80, 0x03ff_ffc0] {
                let word = op << 26 | fields | function;
                let mut cpu = Cpu {
                    load: Some(pending(7)),
                    ..Cpu::default()
                };
                let mut bus = Probe::new(word);
                cpu.step(&mut bus);
                assert_eq!(cpu.cop0(CAUSE) >> 2 & 31 == 10, reserved, "{word:08x}");
                if reserved {
                    assert_eq!(cpu.reg(7), 0xfeed_face);
                    assert_eq!(cpu.pc(), 0xbfc0_0180);
                    assert_eq!(cpu.cycles(), 5);
                    assert_eq!(bus.events.len(), 1);
                }
            }
        }
    }
}

#[test]
fn immediate_rows_distinguish_sign_extension_from_logical_bits() {
    for (op, expected) in [
        (8, 0x7fff_8000),
        (9, 0x7fff_8000),
        (10, 0),
        (11, 1),
        (12, 0x8001),
        (13, 0x7fff_ffff),
        (14, 0x7fff_7ffe),
        (15, 0x8001_0000),
    ] {
        let mut cpu = Cpu::default();
        cpu.registers.gpr[1] = 0x7fff_ffff;
        let cpu = step(cpu, op << 26 | 0x0022_8001);
        assert_eq!(cpu.reg(2), expected, "op={op}");
    }
}

#[test]
fn special_alu_rows_use_old_sources_and_only_fixed_shifts_use_shamt() {
    // r1 = -3, r2 = 5, r3 = result; fixed shift 1, variable shift 29.
    for (function, expected) in [
        (0, 10),
        (2, 2),
        (3, 2),
        (4, 0xa000_0000),
        (6, 0),
        (7, 0),
        (32, 2),
        (33, 2),
        (34, 0xffff_fff8),
        (35, 0xffff_fff8),
        (36, 5),
        (37, 0xffff_fffd),
        (38, 0xffff_fff8),
        (39, 2),
        (42, 1),
        (43, 0),
    ] {
        let mut cpu = Cpu {
            load: Some(pending(2)),
            ..Cpu::default()
        };
        cpu.registers.gpr[1] = 0xffff_fffd;
        cpu.registers.gpr[2] = 5;
        let cpu = step(cpu, 0x0022_1840 | function);
        assert_eq!(cpu.reg(2), 0xfeed_face);
        assert_eq!(cpu.reg(3), expected, "function={function}");
    }
}

#[test]
fn regimm_aliases_branch_by_parity_but_only_two_write_link() {
    for rt in 0..32 {
        for value in [0, 1, 0x8000_0000, u32::MAX] {
            let mut cpu = Cpu {
                load: Some(pending(31)),
                ..Cpu::default()
            };
            cpu.registers.gpr[31] = value;
            let cpu = step(cpu, 0x07e0_8000 | rt << 16);
            let taken = if rt & 1 == 0 {
                value >= 0x8000_0000
            } else {
                value < 0x8000_0000
            };
            assert_eq!(cpu.delay_taken, Some(taken), "rt={rt}");
            assert_eq!(cpu.next, if taken { 0xbfbe_0004 } else { 0xbfc0_0008 });
            assert_eq!(
                cpu.reg(31),
                if matches!(rt, 16 | 17) {
                    0xbfc0_0008
                } else {
                    0xfeed_face
                }
            );
        }
    }
}

#[test]
fn cop0_register_holes_and_high_registers_do_not_cancel_loads() {
    for base in [0x4002_0000, 0x4082_0000] {
        for rd in 0..32 {
            let word = base | rd << 11;
            let cpu = step(
                Cpu {
                    load: Some(pending(2)),
                    ..Cpu::default()
                },
                word,
            );
            let reserved = matches!(rd, 0 | 1 | 2 | 4 | 10);
            let transfer = base == 0x4002_0000 && rd < 16 && !reserved;
            assert_eq!(cpu.cop0(CAUSE), if reserved { 40 } else { 0 }, "{word:08x}");
            assert_eq!(cpu.load.is_some(), transfer, "{word:08x}");
            assert_eq!(cpu.reg(2), if transfer { 0 } else { 0xfeed_face });
        }
    }
}

#[test]
fn cop0_commands_ignore_bit_five_and_reserved_tlb_ops_trap() {
    for sub in 16..32 {
        for function in 0..64 {
            let word = 0x4000_0000 | sub << 21 | function;
            let mut cpu = Cpu::default();
            cpu.cop0[SR] |= 0x34;
            let cpu = step(cpu, word);
            let reserved = matches!(function, 1 | 2 | 6 | 8 | 33 | 34 | 38 | 40);
            assert_eq!(cpu.cop0(CAUSE), if reserved { 40 } else { 0 }, "{word:08x}");
            if !reserved {
                assert_eq!(
                    cpu.cop0(SR) & 63,
                    if matches!(function, 16 | 48) {
                        0x3d
                    } else {
                        0x34
                    }
                );
            }
        }
    }
}

#[test]
fn other_coprocessors_read_but_never_write_the_bus() {
    for cop in [0, 1, 3] {
        for base in [0xc022_fffc, 0xe022_fffc] {
            let word = base | cop << 26;
            let disabled = step(Cpu::default(), word);
            assert_eq!(disabled.cop0(CAUSE), (cop << 28) | 44);
            let mut cpu = Cpu {
                load: Some(pending(1)),
                ..Cpu::default()
            };
            cpu.cop0[SR] |= 1 << (28 + cop);
            cpu.registers.gpr[1] = 0x8000_0044;
            let mut bus = Probe::new(word);
            cpu.step(&mut bus);
            let mut expected = vec![super::Event::Read(0x1fc0_0000, 4, word)];
            if base == 0xc022_fffc {
                expected.push(super::Event::Read(0x40, 4, 0xcafe_1234));
                assert_eq!(cpu.cycles(), 9);
            } else {
                assert_eq!(cpu.cycles(), 5);
            }
            assert_eq!(cpu.reg(1), 0xfeed_face);
            assert_eq!(cpu.cop0(CAUSE), 0);
            assert_eq!(bus.events, expected);
        }
    }
}

#[test]
fn coprocessor_branch_aliases_and_unassigned_transfers() {
    for cop in 0..4 {
        for sub in 0..16 {
            for rt in [0, 1, 30, 31] {
                let word = 0x4000_1800 | cop << 26 | sub << 21 | rt << 16;
                let mut cpu = Cpu::default();
                cpu.cop0[SR] |= 1 << (28 + cop);
                let cpu = step(cpu, word);
                let reserved = cop == 0 && matches!(sub, 2 | 6);
                assert_eq!(cpu.cop0(CAUSE), if reserved { 40 } else { 0 }, "{word:08x}");
                assert_eq!(
                    cpu.delay_taken,
                    matches!(sub, 8 | 12).then_some(rt & 1 == 0),
                    "{word:08x}"
                );
                let transfer = matches!((cop, sub), (0, 0) | (2, 0 | 2));
                assert_eq!(cpu.load.is_some(), transfer, "{word:08x}");
                if cop != 0 {
                    let disabled = step(Cpu::default(), word);
                    assert_eq!(disabled.cop0(CAUSE), (cop << 28) | 44, "{word:08x}");
                }
            }
        }
    }
}
