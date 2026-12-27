// SPDX-License-Identifier: GPL-2.0-or-later
//! Rebind arithmetic expressions, not instructions. Only the CPU can issue.
use super::super::alu::{add, addu, sub, subu};
use super::arithmetic::OPERANDS;
use retroflux_cpu::Word;
use retroflux_cpu::{operand_cases, record::Expr};

#[test]
fn recorded_arithmetic_rebinds_live_values() {
    let a = || Expr::<u32, usize>::Input(1);
    let b = || Expr::<u32, usize>::Input(2);
    let (sum, add_overflow) = add(a(), b());
    let (diff, sub_overflow) = sub(a(), b());
    let unsigned_sum = addu(a(), b());
    let unsigned_diff = subu(a(), b());
    let shifted = b().wrapping_shl(31);
    let wrapped = b().wrapping_shl(32);
    for (lhs, rhs, ()) in operand_cases(OPERANDS, [()]) {
        let input = |i: usize| [0, lhs as u32, rhs as u32][i];
        let wide_sum = i64::from(lhs) + i64::from(rhs);
        let wide_diff = i64::from(lhs) - i64::from(rhs);
        assert_eq!(
            (sum.eval(input), add_overflow.eval(input)),
            (wide_sum as u32, i32::try_from(wide_sum).is_err()),
            "ADD lhs={lhs} rhs={rhs} (result, overflow)"
        );
        assert_eq!(
            (diff.eval(input), sub_overflow.eval(input)),
            (wide_diff as u32, i32::try_from(wide_diff).is_err()),
            "SUB lhs={lhs} rhs={rhs} (result, overflow)"
        );
        assert_eq!(
            unsigned_sum.eval(input),
            wide_sum as u32,
            "ADDU lhs={lhs} rhs={rhs}"
        );
        assert_eq!(
            unsigned_diff.eval(input),
            wide_diff as u32,
            "SUBU lhs={lhs} rhs={rhs}"
        );
        assert_eq!(shifted.eval(input), (rhs as u32) << 31, "SLL 31 rhs={rhs}");
        assert_eq!(wrapped.eval(input), rhs as u32, "SLLV 32 rhs={rhs}");
    }
}
