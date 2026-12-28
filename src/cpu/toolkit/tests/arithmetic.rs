// SPDX-License-Identifier: GPL-2.0-or-later
use super::{CAUSE, Cpu, effects::pending, step};
use retroflux_cpu::operand_cases;

pub(super) const OPERANDS: [i32; 8] = [i32::MIN, -32768, -1, 0, 1, 3, 32767, i32::MAX];

#[test]
fn signed_traps_and_wrapping_results_agree_with_wide_arithmetic() {
    for (lhs, rhs, load) in operand_cases(OPERANDS, [None, Some(pending(3))]) {
        let sum = i64::from(lhs) + i64::from(rhs);
        let diff = i64::from(lhs) - i64::from(rhs);
        let mut cpu = Cpu {
            load,
            ..Cpu::default()
        };
        cpu.registers.gpr[1] = lhs as u32;
        cpu.registers.gpr[2] = rhs as u32;
        cpu.registers.gpr[3] = 0xdead_beef;
        for (word, wide, trapping) in [
            (0x0022_1820, sum, true),
            (0x0022_1821, sum, false),
            (0x0022_1822, diff, true),
            (0x0022_1823, diff, false),
            (0x2023_0000 | rhs as u16 as u32, sum, true),
            (0x2423_0000 | rhs as u16 as u32, sum, false),
        ] {
            if word >> 26 != 0 && i16::try_from(rhs).is_err() {
                continue;
            }
            let result = step(cpu.clone(), word);
            let trap = trapping && i32::try_from(wide).is_err();
            let prior = if load.is_some() {
                0xfeed_face
            } else {
                0xdead_beef
            };
            let expected = if trap { prior } else { wide as u32 };
            assert_eq!(
                (
                    result.reg(3),
                    result.cop0(CAUSE),
                    result.cycles(),
                    result.load.is_some()
                ),
                (expected, if trap { 48 } else { 0 }, 5, false),
                "{word:08x} lhs={lhs} rhs={rhs} pending={} (r3, Cause, cycles, load)",
                load.is_some()
            );
        }
    }
}

#[test]
fn comparisons_sign_extend_before_choosing_signed_or_unsigned_order() {
    for (lhs, signed, unsigned) in [
        (0x0000_8000, 0, 1),
        (0x8000_0000, 1, 1),
        (0xffff_7fff, 1, 1),
        (0xffff_8000, 0, 0),
        (0xffff_ffff, 0, 0),
    ] {
        let mut cpu = Cpu::default();
        cpu.registers.gpr[1] = lhs;
        cpu.registers.gpr[2] = 0xffff_8000;
        for (word, expected) in [
            (0x0022_182a, signed),
            (0x0022_182b, unsigned),
            (0x2823_8000, signed),
            (0x2c23_8000, unsigned),
        ] {
            assert_eq!(step(cpu.clone(), word).reg(3), expected, "{word:08x}");
        }
    }
}

#[test]
fn shifts_use_five_bits_and_only_arithmetic_right_extends_the_sign() {
    for (count, left, logical, arithmetic) in [
        (32, 0x8000_0001, 0x8000_0001, 0x8000_0001),
        (33, 2, 0x4000_0000, 0xc000_0000),
        (u32::MAX, 0x8000_0000, 1, u32::MAX),
    ] {
        for (function, expected) in [(0, left), (2, logical), (3, arithmetic)] {
            let fixed = 0x0022_1800 | ((count & 31) << 6) | function;
            let variable = 0x0022_1884 | function; // ignored shamt = 2
            for word in [fixed, variable] {
                let mut cpu = Cpu::default();
                cpu.registers.gpr[1] = count;
                cpu.registers.gpr[2] = 0x8000_0001;
                cpu.overlap[1] = 3;
                let cpu = step(cpu, word);
                assert_eq!(cpu.reg(3), expected, "{word:08x}");
                assert_eq!(cpu.overlap[1], if word == fixed { 3 } else { 0 });
            }
        }
    }
}

#[test]
fn hilo_uses_latched_sources_and_forwards_only_one_cycle_early() {
    // MULT, MULTU, DIV, DIVU. Signed latency counts redundant sign bits,
    // so -2048 has a shorter wait than -2049, not the same as +2048.
    for (function, lhs, rhs, hi, lo, latency) in [
        (0x18, -2048, 3, u32::MAX, 0xffff_e800, 7),
        (0x18, -2049, 3, u32::MAX, 0xffff_e7fd, 10),
        (0x18, -1048576, -2, 0, 0x0020_0000, 10),
        (0x18, -1048577, -2, 0, 0x0020_0002, 14),
        (0x18, i32::MIN, i32::MIN, 0x4000_0000, 0, 14),
        (0x19, -1, -1, 0xffff_fffe, 1, 14),
        (0x1a, -11, 3, 0xffff_fffe, 0xffff_fffd, 37),
        (0x1a, 11, -3, 2, 0xffff_fffd, 37),
        (0x1b, -1, 2, 1, 0x7fff_ffff, 37),
    ] {
        let mut cpu = Cpu {
            load: Some(pending(1)),
            ..Cpu::default()
        };
        cpu.registers.gpr[1] = lhs as u32;
        cpu.registers.gpr[2] = rhs as u32;
        let cpu = step(cpu, 0x0022_0000 | function);
        assert_eq!(cpu.reg(1), 0xfeed_face);
        assert_eq!(cpu.cycles(), 5);
        assert_eq!(cpu.muldiv_done, 5 + latency);
        for (word, expected) in [(0x1810, hi), (0x1812, lo)] {
            for remaining in [1, 2] {
                let mut before = cpu.clone();
                // The uncached MFHI/MFLO fetch and issue cost five cycles.
                before.stall((latency - 5 - remaining) as u32);
                let after = step(before, word);
                assert_eq!(after.reg(3), expected, "function={function:x}");
                let ready = 5 + latency - u64::from(remaining == 1);
                assert_eq!((after.cycles(), after.muldiv_done), (ready, ready));
            }
        }
    }
}
