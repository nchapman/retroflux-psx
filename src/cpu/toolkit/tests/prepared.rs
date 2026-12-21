// SPDX-License-Identifier: GPL-2.0-or-later
//! Rebind arithmetic expressions, not instructions. Only the CPU can issue.
use super::super::alu::{add, addu, sll, subu};
use retroflux_cpu::record::Expr;

#[test]
fn recorded_arithmetic_rebinds_live_values() {
    let a = || Expr::<u32, usize>::Input(1);
    let b = || Expr::<u32, usize>::Input(2);
    let (sum, overflow) = add(a(), b());
    let unsigned = addu(a(), b());
    let difference = subu(a(), b());
    let shifted = sll(b(), 31);
    let wrapped = sll(b(), 32);
    for lhs in [0, 1, u32::MAX, 0x8000_0000, 0x7fff_ffff] {
        for rhs in [0, 1, 3, u32::MAX] {
            let input = |i: usize| [0, lhs, rhs][i];
            let expected = (lhs as i32).overflowing_add(rhs as i32);
            assert_eq!(sum.eval(input), expected.0 as u32);
            assert_eq!(overflow.eval(input), expected.1);
            assert_eq!(unsigned.eval(input), lhs.wrapping_add(rhs));
            assert_eq!(difference.eval(input), lhs.wrapping_sub(rhs));
            assert_eq!(shifted.eval(input), rhs << 31);
            assert_eq!(wrapped.eval(input), rhs);
        }
    }
}
