//! Operations that instruction descriptions need beyond [`Word`].

use retroflux_cpu::Word;

/// A 32-bit guest value, either known now or computed by generated code.
pub trait Int: Word<Bits = u32> + Copy {
    /// Shift left by the low five bits of `count`.
    fn shl(self, count: Self) -> Self;
    /// Shift right by the low five bits of `count`, filling with zeros.
    fn shr(self, count: Self) -> Self;
    /// Shift right by the low five bits of `count`, copying the sign.
    fn sar(self, count: Self) -> Self;
    /// Bitwise complement.
    fn not(self) -> Self;
    /// `self == rhs`
    fn equals(self, rhs: Self) -> Self::Flag;
    /// `self < rhs` as two's complement.
    fn less_signed(self, rhs: Self) -> Self::Flag;
    /// `self < rhs` without a sign.
    fn less_unsigned(self, rhs: Self) -> Self::Flag;
    /// One or zero.
    fn from_flag(flag: Self::Flag) -> Self;
    /// `yes` if the flag is set, or else `no`. Both are computed.
    fn select(flag: Self::Flag, yes: Self, no: Self) -> Self;
    /// Low and high halves of the product.
    fn multiply(self, rhs: Self, signed: bool) -> (Self, Self);
    /// Quotient and remainder. Dividing by zero gives zero and the dividend,
    /// and overflow gives the dividend and zero. Guests differ, so select
    /// their own answer afterwards.
    fn divide(self, rhs: Self, signed: bool) -> (Self, Self);
}

impl Int for u32 {
    #[inline(always)]
    fn shl(self, count: u32) -> u32 {
        self.wrapping_shl(count)
    }
    #[inline(always)]
    fn shr(self, count: u32) -> u32 {
        self.wrapping_shr(count)
    }
    #[inline(always)]
    fn sar(self, count: u32) -> u32 {
        (self as i32).wrapping_shr(count) as u32
    }
    #[inline(always)]
    fn not(self) -> u32 {
        !self
    }
    #[inline(always)]
    fn equals(self, rhs: u32) -> bool {
        self == rhs
    }
    #[inline(always)]
    fn less_signed(self, rhs: u32) -> bool {
        (self as i32) < rhs as i32
    }
    #[inline(always)]
    fn less_unsigned(self, rhs: u32) -> bool {
        self < rhs
    }
    #[inline(always)]
    fn from_flag(flag: bool) -> u32 {
        u32::from(flag)
    }
    #[inline(always)]
    fn select(flag: bool, yes: u32, no: u32) -> u32 {
        if flag { yes } else { no }
    }
    #[inline(always)]
    fn multiply(self, rhs: u32, signed: bool) -> (u32, u32) {
        let product = if signed {
            (i64::from(self as i32) * i64::from(rhs as i32)) as u64
        } else {
            u64::from(self) * u64::from(rhs)
        };
        (product as u32, (product >> 32) as u32)
    }
    #[inline(always)]
    fn divide(self, rhs: u32, signed: bool) -> (u32, u32) {
        if rhs == 0 {
            (0, self)
        } else if signed {
            let (a, b) = (self as i32, rhs as i32);
            (a.wrapping_div(b) as u32, a.wrapping_rem(b) as u32)
        } else {
            (self / rhs, self % rhs)
        }
    }
}
