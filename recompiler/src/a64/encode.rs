//! Encodings of the instructions we use, from the Arm architecture manual.

use crate::emit::Label;

/// A 32-bit register. 31 reads as zero, except in immediate additions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct W(pub u32);

/// A register for floating point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct S(pub u32);

/// Operations in single precision, and some in double.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(super) enum Fp {
    Move = 0x1e20_4000,
    Abs = 0x1e20_c000,
    Neg = 0x1e21_4000,
    Sqrt = 0x1e21_c000,
    Mul = 0x1e20_0800,
    Div = 0x1e20_1800,
    Add = 0x1e20_2800,
    Sub = 0x1e20_3800,
    /// To double precision.
    Widen = 0x1e22_c000,
    /// From double precision.
    Narrow = 0x1e62_4000,
    MulWide = 0x1e60_0800,
}

pub(super) const ZERO: W = W(31);
/// The stack pointer, where an instruction takes one.
pub(super) const SP: u32 = 31;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(super) enum Cc {
    Eq = 0,
    Ne = 1,
    Hs = 2,
    Lo = 3,
    Mi = 4,
    Ge = 10,
    Lt = 11,
    Le = 13,
}

impl Cc {
    fn inverted(self) -> u32 {
        self as u32 ^ 1
    }
}

pub(super) struct Encoder(Vec<u8>);

/// Encodes a run of ones, repeated and rotated, as `and` and friends take it.
pub(super) fn bitmask(n: u32) -> Option<u32> {
    if n == 0 || n == u32::MAX {
        return None;
    }
    let mut size = 32;
    while size > 2 {
        let half = size / 2;
        let mask = (1 << half) - 1;
        if n & mask != n >> half & mask {
            break;
        }
        size = half;
    }
    let within = u32::MAX >> (32 - size);
    let element = n & within;
    let ones = element.count_ones();
    // Rotating a run right moves its low end to the top.
    let at_bottom = element.trailing_ones();
    let gap = (element >> at_bottom).trailing_zeros();
    let rotation = if at_bottom == 0 {
        (element >> gap == u32::MAX >> (32 - ones)).then_some(size - gap)
    } else {
        (at_bottom == ones || gap == size - ones).then_some(ones - at_bottom)
    }?;
    let pattern = !(size * 2 - 1) & 0x3f | (ones - 1);
    Some(rotation << 16 | pattern << 10)
}

fn add_immediate(n: u32) -> Option<u32> {
    if n < 1 << 12 {
        Some(n << 10)
    } else if n & 0xfff == 0 && n < 1 << 24 {
        Some(1 << 22 | (n >> 12) << 10)
    } else {
        None
    }
}

impl Encoder {
    pub(super) fn new(buffer: Vec<u8>) -> Self {
        Self(buffer)
    }

    pub(super) fn finish(self) -> Vec<u8> {
        self.0
    }

    pub(super) fn len(&self) -> u32 {
        self.0.len() as u32 / 4
    }

    fn put(&mut self, word: u32) {
        self.0.extend_from_slice(&word.to_le_bytes());
    }

    fn rrr(&mut self, op: u32, d: W, n: W, m: W) {
        self.put(op | m.0 << 16 | n.0 << 5 | d.0);
    }

    pub(super) fn mov(&mut self, d: W, m: W) {
        if d != m {
            self.rrr(0x2a00_0000, d, ZERO, m);
        }
    }

    pub(super) fn imm(&mut self, d: W, n: u32) {
        let (low, high) = (n & 0xffff, n >> 16);
        if high == 0xffff {
            self.put(0x1280_0000 | (!low & 0xffff) << 5 | d.0);
        } else if low == 0 {
            self.put(0x52a0_0000 | high << 5 | d.0);
        } else if let (true, Some(bits)) = (high != 0, bitmask(n)) {
            self.put(0x3200_0000 | bits | 31 << 5 | d.0);
        } else {
            self.put(0x5280_0000 | low << 5 | d.0);
            if high != 0 {
                self.put(0x72a0_0000 | high << 5 | d.0);
            }
        }
    }

    pub(super) fn add(&mut self, d: W, n: W, m: W) {
        self.rrr(0x0b00_0000, d, n, m);
    }
    pub(super) fn sub(&mut self, d: W, n: W, m: W) {
        self.rrr(0x4b00_0000, d, n, m);
    }
    pub(super) fn and(&mut self, d: W, n: W, m: W) {
        self.rrr(0x0a00_0000, d, n, m);
    }
    pub(super) fn orr(&mut self, d: W, n: W, m: W) {
        self.rrr(0x2a00_0000, d, n, m);
    }
    pub(super) fn eor(&mut self, d: W, n: W, m: W) {
        self.rrr(0x4a00_0000, d, n, m);
    }
    pub(super) fn mvn(&mut self, d: W, m: W) {
        self.rrr(0x2a20_0000, d, ZERO, m);
    }
    pub(super) fn lsl(&mut self, d: W, n: W, m: W) {
        self.rrr(0x1ac0_2000, d, n, m);
    }
    pub(super) fn lsr(&mut self, d: W, n: W, m: W) {
        self.rrr(0x1ac0_2400, d, n, m);
    }
    pub(super) fn asr(&mut self, d: W, n: W, m: W) {
        self.rrr(0x1ac0_2800, d, n, m);
    }
    pub(super) fn mul(&mut self, d: W, n: W, m: W) {
        self.rrr(0x1b00_7c00, d, n, m);
    }
    pub(super) fn sdiv(&mut self, d: W, n: W, m: W) {
        self.rrr(0x1ac0_0c00, d, n, m);
    }
    pub(super) fn udiv(&mut self, d: W, n: W, m: W) {
        self.rrr(0x1ac0_0800, d, n, m);
    }
    /// The high half of a product.
    pub(super) fn mul_high(&mut self, d: W, n: W, m: W, signed: bool) {
        let op = if signed { 0x9b20_7c00 } else { 0x9ba0_7c00 };
        self.rrr(op, d, n, m);
        self.put(0xd360_fc00 | d.0 << 5 | d.0);
    }

    /// `n + imm` in one instruction, if there is one. `n` is not zero.
    pub(super) fn add_imm(&mut self, d: W, n: W, imm: u32) -> bool {
        let word = match (add_immediate(imm), add_immediate(imm.wrapping_neg())) {
            (Some(bits), _) => 0x1100_0000 | bits,
            (_, Some(bits)) => 0x5100_0000 | bits,
            _ => return false,
        };
        self.put(word | n.0 << 5 | d.0);
        true
    }
    fn logical(&mut self, op: u32, d: W, n: W, imm: u32) -> bool {
        let Some(bits) = bitmask(imm) else {
            return false;
        };
        self.put(op | bits | n.0 << 5 | d.0);
        true
    }
    pub(super) fn and_imm(&mut self, d: W, n: W, imm: u32) -> bool {
        self.logical(0x1200_0000, d, n, imm)
    }
    pub(super) fn orr_imm(&mut self, d: W, n: W, imm: u32) -> bool {
        self.logical(0x3200_0000, d, n, imm)
    }
    pub(super) fn eor_imm(&mut self, d: W, n: W, imm: u32) -> bool {
        self.logical(0x5200_0000, d, n, imm)
    }
    pub(super) fn tst_imm(&mut self, n: W, imm: u32) -> bool {
        self.logical(0x7200_0000, ZERO, n, imm)
    }
    pub(super) fn tst(&mut self, n: W, m: W) {
        self.rrr(0x6a00_0000, ZERO, n, m);
    }

    pub(super) fn lsl_imm(&mut self, d: W, n: W, by: u32) {
        self.put(0x5300_0000 | ((32 - by) & 31) << 16 | (31 - by) << 10 | n.0 << 5 | d.0);
    }
    pub(super) fn lsr_imm(&mut self, d: W, n: W, by: u32) {
        self.put(0x5300_7c00 | by << 16 | n.0 << 5 | d.0);
    }
    pub(super) fn asr_imm(&mut self, d: W, n: W, by: u32) {
        self.put(0x1300_7c00 | by << 16 | n.0 << 5 | d.0);
    }
    pub(super) fn field(&mut self, d: W, n: W, low: u32, width: u32) {
        self.put(0x5300_0000 | low << 16 | (low + width - 1) << 10 | n.0 << 5 | d.0);
    }
    /// Copy bit `bits - 1` upwards.
    pub(super) fn sign_extend(&mut self, d: W, n: W, bits: u32) {
        self.put(0x1300_0000 | (bits - 1) << 10 | n.0 << 5 | d.0);
    }

    pub(super) fn cmp(&mut self, n: W, m: W) {
        self.rrr(0x6b00_0000, ZERO, n, m);
    }
    /// Compare in one instruction, if there is one. `n` is not zero.
    pub(super) fn cmp_imm(&mut self, n: W, imm: u32) -> bool {
        let word = match (add_immediate(imm), add_immediate(imm.wrapping_neg())) {
            (Some(bits), _) => 0x7100_0000 | bits,
            (_, Some(bits)) => 0x3100_0000 | bits,
            _ => return false,
        };
        self.put(word | n.0 << 5 | 31);
        true
    }
    pub(super) fn subs(&mut self, d: W, n: W, m: W) {
        self.rrr(0x6b00_0000, d, n, m);
    }
    pub(super) fn subs_imm(&mut self, d: W, n: W, imm: u32) {
        debug_assert!(imm < 4096);
        self.put(0x7100_0000 | imm << 10 | n.0 << 5 | d.0);
    }
    pub(super) fn cset(&mut self, d: W, cc: Cc) {
        self.put(0x1a9f_07e0 | cc.inverted() << 12 | d.0);
    }
    pub(super) fn csel(&mut self, d: W, yes: W, no: W, cc: Cc) {
        self.rrr(0x1a80_0000 | (cc as u32) << 12, d, yes, no);
    }

    pub(super) fn ldr(&mut self, t: W, base: u32, offset: u32) {
        debug_assert!(offset.is_multiple_of(4) && offset < 4096 * 4);
        self.put(0xb940_0000 | (offset / 4) << 10 | base << 5 | t.0);
    }
    pub(super) fn str(&mut self, t: W, base: u32, offset: u32) {
        debug_assert!(offset.is_multiple_of(4) && offset < 4096 * 4);
        self.put(0xb900_0000 | (offset / 4) << 10 | base << 5 | t.0);
    }
    pub(super) fn stp(&mut self, t: W, u: W, base: u32, offset: u32) {
        debug_assert!(offset.is_multiple_of(4) && offset < 256);
        self.put(0x2900_0000 | (offset / 4) << 15 | u.0 << 10 | base << 5 | t.0);
    }
    pub(super) fn ldr_x(&mut self, t: u32, base: u32, offset: u32) {
        debug_assert!(offset.is_multiple_of(8) && offset < 4096 * 8);
        self.put(0xf940_0000 | (offset / 8) << 10 | base << 5 | t);
    }
    /// Read one of 256-byte pages' flags.
    pub(super) fn ldrb_at(&mut self, t: W, base: u32, index: W) {
        self.put(0x3860_6800 | index.0 << 16 | base << 5 | t.0);
    }
    pub(super) fn load_at(&mut self, t: W, base: u32, index: W, bytes: u32, signed: bool) {
        let op = match (bytes, signed) {
            (1, false) => 0x3860_6800,
            (1, true) => 0x38e0_6800,
            (2, false) => 0x7860_6800,
            (2, true) => 0x78e0_6800,
            _ => 0xb860_6800,
        };
        self.put(op | index.0 << 16 | base << 5 | t.0);
    }
    pub(super) fn store_at(&mut self, t: W, base: u32, index: W, bytes: u32) {
        let op = match bytes {
            1 => 0x3820_6800,
            2 => 0x7820_6800,
            _ => 0xb820_6800,
        };
        self.put(op | index.0 << 16 | base << 5 | t.0);
    }

    pub(super) fn fp(&mut self, op: Fp, d: S, n: S) {
        self.put(op as u32 | n.0 << 5 | d.0);
    }
    pub(super) fn fp2(&mut self, op: Fp, d: S, n: S, m: S) {
        self.put(op as u32 | m.0 << 16 | n.0 << 5 | d.0);
    }
    /// `d = n * m + a`
    pub(super) fn mul_add(&mut self, d: S, n: S, m: S, a: S) {
        self.put(0x1f00_0000 | m.0 << 16 | a.0 << 10 | n.0 << 5 | d.0);
    }
    /// As `mul_add`, in double precision.
    pub(super) fn mul_add_wide(&mut self, d: S, n: S, m: S, a: S) {
        self.put(0x1f40_0000 | m.0 << 16 | a.0 << 10 | n.0 << 5 | d.0);
    }
    /// `Mi` if less, and neither that nor `Eq` for a NaN.
    pub(super) fn fcmp(&mut self, n: S, m: S) {
        self.put(0x1e20_2000 | m.0 << 16 | n.0 << 5);
    }
    pub(super) fn convert_int(&mut self, d: S, n: W) {
        self.put(0x1e22_0000 | n.0 << 5 | d.0);
    }
    pub(super) fn chop_to_int(&mut self, d: W, n: S) {
        self.put(0x1e38_0000 | n.0 << 5 | d.0);
    }
    /// Copy the bits to a register for floating point.
    pub(super) fn number(&mut self, d: S, n: W) {
        self.put(0x1e27_0000 | n.0 << 5 | d.0);
    }
    /// Copy them back.
    pub(super) fn bits(&mut self, d: W, n: S) {
        self.put(0x1e26_0000 | n.0 << 5 | d.0);
    }
    pub(super) fn ldr_float(&mut self, t: S, base: u32, offset: u32) {
        debug_assert!(offset.is_multiple_of(4) && offset < 4096 * 4);
        self.put(0xbd40_0000 | (offset / 4) << 10 | base << 5 | t.0);
    }
    pub(super) fn str_float(&mut self, t: S, base: u32, offset: u32) {
        debug_assert!(offset.is_multiple_of(4) && offset < 4096 * 4);
        self.put(0xbd00_0000 | (offset / 4) << 10 | base << 5 | t.0);
    }
    pub(super) fn load_float_at(&mut self, t: S, base: u32, index: W) {
        self.put(0xbc60_6800 | index.0 << 16 | base << 5 | t.0);
    }
    pub(super) fn store_float_at(&mut self, t: S, base: u32, index: W) {
        self.put(0xbc20_6800 | index.0 << 16 | base << 5 | t.0);
    }
    /// Set FPCR.
    pub(super) fn set_control(&mut self, t: W) {
        self.put(0xd51b_4400 | t.0);
    }

    pub(super) fn mov_x(&mut self, d: u32, m: u32) {
        self.put(0xaa00_03e0 | m << 16 | d);
    }
    pub(super) fn add_x(&mut self, d: u32, n: u32, imm: u32) {
        self.put(0x9100_0000 | imm << 10 | n << 5 | d);
    }
    pub(super) fn sub_x(&mut self, d: u32, n: u32, imm: u32) {
        self.put(0xd100_0000 | imm << 10 | n << 5 | d);
    }
    pub(super) fn add_x_shifted(&mut self, d: u32, n: u32, m: u32, by: u32) {
        self.put(0x8b00_0000 | m << 16 | by << 10 | n << 5 | d);
    }
    pub(super) fn stp_x(&mut self, t: u32, u: u32, base: u32, offset: u32) {
        self.put(0xa900_0000 | (offset / 8) << 15 | u << 10 | base << 5 | t);
    }
    pub(super) fn ldp_x(&mut self, t: u32, u: u32, base: u32, offset: u32) {
        self.put(0xa940_0000 | (offset / 8) << 15 | u << 10 | base << 5 | t);
    }

    pub(super) fn br(&mut self, x: u32) {
        self.put(0xd61f_0000 | x << 5);
    }
    pub(super) fn blr(&mut self, x: u32) {
        self.put(0xd63f_0000 | x << 5);
    }
    pub(super) fn ret(&mut self) {
        self.put(0xd65f_03c0);
    }

    pub(super) fn branch(from: u32, to: u32) -> u32 {
        0x1400_0000 | to.wrapping_sub(from) & 0x03ff_ffff
    }
    /// Branch by a distance in instructions.
    pub(super) fn b_by(&mut self, distance: u32) {
        self.put(0x1400_0000 | distance & 0x03ff_ffff);
    }
    pub(super) fn b_cond(&mut self, cc: Cc) -> Label {
        self.put(0x5400_0000 | cc as u32);
        Label(self.len() - 1)
    }
    pub(super) fn cbz(&mut self, t: W) -> Label {
        self.put(0x3400_0000 | t.0);
        Label(self.len() - 1)
    }
    pub(super) fn cbnz(&mut self, t: W) -> Label {
        self.put(0x3500_0000 | t.0);
        Label(self.len() - 1)
    }
    /// Point an earlier branch here.
    pub(super) fn bind(&mut self, label: Label) {
        let distance = self.len() - label.0;
        let word = &mut self.0.as_chunks_mut::<4>().0[label.0 as usize];
        let branch = u32::from_le_bytes(*word);
        let distance = if branch >> 26 == 5 {
            distance & 0x03ff_ffff
        } else {
            (distance & 0x7_ffff) << 5
        };
        *word = (branch | distance).to_le_bytes();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // What the hardware does with an encoded mask.
    fn decode(bits: u32) -> u32 {
        let (rotation, pattern) = (bits >> 16 & 63, bits >> 10 & 63);
        let size = [32, 16, 8, 4, 2]
            .into_iter()
            .find(|&s| {
                s == 32 && pattern < 32
                    || s < 32 && !pattern & 0x3f & s != 0 && {
                        pattern | (s * 2 - 1) == 0x3f && pattern & s == 0
                    }
            })
            .unwrap();
        let ones = (pattern & (size - 1)) + 1;
        let run = (1u64 << ones) - 1;
        let element = (run >> rotation | run << (size - rotation)) & ((1u64 << size) - 1);
        (0..32 / size).fold(0, |n, i| n | (element as u32) << (i * size))
    }

    #[test]
    fn masks_encode_what_they_say() {
        let mut encoded = 0;
        for size in [2, 4, 8, 16, 32u32] {
            for ones in 1..size {
                for rotation in 0..size {
                    let run = (1u64 << ones) - 1;
                    let element = (run >> rotation | run << (size - rotation)) & ((1 << size) - 1);
                    let n = (0..32 / size).fold(0, |n, i| n | (element as u32) << (i * size));
                    let bits = bitmask(n).unwrap_or_else(|| panic!("{n:#x}"));
                    assert_eq!(decode(bits), n, "{n:#x} as {bits:#x}");
                    encoded += 1;
                }
            }
        }
        assert!(encoded > 1000);
        for n in [0, u32::MAX, 5, 0x1f80_0003, 0x1234_5678] {
            assert_eq!(bitmask(n), None, "{n:#x}");
        }
    }
}
