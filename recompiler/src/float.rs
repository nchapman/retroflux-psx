//! Single-precision operations on the bits of their operands.
//!
//! [`FloatMode::apply`] defines what generated code computes, on every host.

/// An operation on up to three operands, `a`, `b` and `c`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloatOp {
    /// `a + b`
    Add,
    /// `a - b`
    Sub,
    /// `a * b`
    Mul,
    /// `a / b`
    Div,
    /// `a * b + c`, rounded once.
    MulAdd,
    /// The square root of `a`.
    Sqrt,
    /// `a` with its sign bit inverted, whatever it is.
    Neg,
    /// `a` with its sign bit cleared, whatever it is.
    Abs,
    /// The number closest to a signed integer.
    FromInt,
    /// The signed integer from `a` towards zero. The closest one if none is
    /// large enough, and zero for a NaN. Guests differ, so select their own
    /// answer afterwards.
    ToInt,
    /// 1 if `a == b`, or else 0.
    Equal,
    /// 1 if `a < b`, or else 0.
    Less,
}

impl FloatOp {
    pub(crate) fn operands(self) -> usize {
        match self {
            Self::MulAdd => 3,
            Self::Add | Self::Sub | Self::Mul | Self::Div | Self::Equal | Self::Less => 2,
            Self::Sqrt | Self::Neg | Self::Abs | Self::FromInt | Self::ToInt => 1,
        }
    }

    pub(crate) fn takes_float(self) -> bool {
        self != Self::FromInt
    }

    pub(crate) fn makes_float(self) -> bool {
        !matches!(self, Self::ToInt | Self::Equal | Self::Less)
    }

    /// Whether the mode makes a difference.
    pub(crate) fn has_mode(self) -> bool {
        !matches!(self, Self::Neg | Self::Abs)
    }
}

/// How to treat what does not fit. Any NaN that arithmetic makes is
/// 0x7fc00000.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FloatMode {
    /// Round toward zero instead of to the nearest, or the even one of two.
    pub toward_zero: bool,
    /// Take denormal operands as zero, and make zero instead of a denormal
    /// result. If it rounds to the smallest normal number, hosts differ.
    pub flush: bool,
}

// Hosts flush results below this when rounding to the nearest. ARM decides
// before rounding, and x86 after it, with as many digits as a normal number.
const TINY: f64 = if cfg!(target_arch = "x86_64") {
    f32::MIN_POSITIVE as f64 * (1. - 1. / (1u32 << 25) as f64)
} else {
    f32::MIN_POSITIVE as f64
};

impl FloatMode {
    /// How many there are, with a number for the usual state of the host.
    pub(crate) const COUNT: usize = 5;

    /// From 1.
    pub(crate) fn number(self) -> u32 {
        1 + u32::from(self.toward_zero) + 2 * u32::from(self.flush)
    }

    /// What generated code computes for these operands. Unused ones can be
    /// anything.
    #[must_use]
    pub fn apply(self, op: FloatOp, [a, b, c]: [u32; 3]) -> u32 {
        let (x, y, z) = (self.operand(a), self.operand(b), self.operand(c));
        let result = match op {
            FloatOp::Neg => return a ^ 1 << 31,
            FloatOp::Abs => return a & !(1 << 31),
            FloatOp::Equal => return u32::from(x == y),
            FloatOp::Less => return u32::from(x < y),
            FloatOp::ToInt => return x as i32 as u32,
            FloatOp::FromInt => f64::from(a as i32),
            FloatOp::Add => self.sum(x, y),
            FloatOp::Sub => self.sum(x, -y),
            // Exact.
            FloatOp::Mul => x * y,
            // These two are never so close to a number of single precision
            // that double precision cannot tell.
            FloatOp::Div => x / y,
            FloatOp::Sqrt => x.sqrt(),
            FloatOp::MulAdd if self.toward_zero => sum_toward_zero(x * y, z),
            FloatOp::MulAdd => {
                let fused = (x as f32).mul_add(y as f32, z as f32);
                return self.finish(sum_toward_zero(x * y, z), fused);
            }
        };
        self.narrow(result)
    }

    fn narrow(self, value: f64) -> u32 {
        let mut rounded = value as f32;
        if self.toward_zero && f64::from(rounded).abs() > value.abs() {
            rounded = f32::from_bits(rounded.to_bits() - 1);
        }
        self.finish(value, rounded)
    }

    /// The sum of up to four products, from the first to the last. It is kept
    /// in double precision, and rounded there too.
    #[must_use]
    pub fn dot(self, terms: &[[u32; 2]]) -> u32 {
        let products = terms
            .iter()
            .map(|&[a, b]| self.operand(a) * self.operand(b));
        let sum = products.reduce(|sum, product| self.sum(sum, product));
        self.narrow(sum.unwrap_or(0.))
    }

    fn operand(self, bits: u32) -> f64 {
        let value = f32::from_bits(bits);
        if self.flush && value.is_subnormal() {
            return f64::from(0f32.copysign(value));
        }
        value.into()
    }

    fn sum(self, a: f64, b: f64) -> f64 {
        if self.toward_zero {
            sum_toward_zero(a, b)
        } else {
            a + b
        }
    }

    fn finish(self, exact: f64, rounded: f32) -> u32 {
        let least = if self.toward_zero {
            f32::MIN_POSITIVE.into()
        } else {
            TINY
        };
        if rounded.is_nan() {
            0x7fc0_0000
        } else if self.flush && exact.abs() < least {
            0f32.copysign(rounded).to_bits()
        } else {
            rounded.to_bits()
        }
    }
}

// For numbers far from the limits of double precision.
fn sum_toward_zero(a: f64, b: f64) -> f64 {
    let sum = a + b;
    // What rounding left out, exactly. It went too far if the signs differ.
    let part = sum - a;
    let error = (a - (sum - part)) + (b - part);
    if error != 0. && sum.is_finite() && (error < 0.) != (sum < 0.) {
        f64::from_bits(sum.to_bits() - 1)
    } else {
        sum
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEAREST: FloatMode = FloatMode {
        toward_zero: false,
        flush: false,
    };
    const CHOP: FloatMode = FloatMode {
        toward_zero: true,
        flush: true,
    };

    fn compute(mode: FloatMode, op: FloatOp, a: f32, b: f32, c: f32) -> f32 {
        f32::from_bits(mode.apply(op, [a, b, c].map(f32::to_bits)))
    }

    #[test]
    fn rounding_toward_zero_never_grows_a_result() {
        let below = |v: f32| f32::from_bits(v.to_bits() - 1);
        let cases = [
            (FloatOp::Div, 2., 3., 0., 2. / 3.),
            (FloatOp::Add, 1., -1e-30, 0., 1.),
            (FloatOp::Sub, -1., -1e-30, 0., -1.),
            (FloatOp::Mul, f32::MAX, 2., 0., f32::INFINITY),
            (FloatOp::MulAdd, 1., 1., -1e-30, 1.),
            (FloatOp::Sqrt, 5., 0., 0., 5f32.sqrt()),
        ];
        for (op, a, b, c, nearest) in cases {
            assert_eq!(compute(NEAREST, op, a, b, c), nearest, "{op:?}");
            assert_eq!(compute(CHOP, op, a, b, c), below(nearest), "{op:?}");
        }
        assert_eq!(
            CHOP.apply(FloatOp::FromInt, [i32::MAX as u32, 0, 0]),
            0x4eff_ffff
        );
        assert_eq!(
            NEAREST.apply(FloatOp::FromInt, [i32::MAX as u32, 0, 0]),
            0x4f00_0000
        );
    }

    #[test]
    fn denormal_numbers_become_zero_only_if_asked() {
        let tiny = f32::from_bits(1);
        assert_eq!(compute(NEAREST, FloatOp::Add, tiny, tiny, 0.).to_bits(), 2);
        assert_eq!(
            compute(CHOP, FloatOp::Add, -tiny, -tiny, 0.).to_bits(),
            1 << 31
        );
        let half = compute(CHOP, FloatOp::Mul, -f32::MIN_POSITIVE, 0.5, 0.);
        assert_eq!(half.to_bits(), 1 << 31);
        assert_eq!(CHOP.apply(FloatOp::Less, [0, 1, 0]), 0);
        assert_eq!(NEAREST.apply(FloatOp::Less, [0, 1, 0]), 1);
        // The sign operations look at nothing but the sign.
        assert_eq!(CHOP.apply(FloatOp::Neg, [1, 0, 0]), 1 << 31 | 1);
    }

    #[test]
    fn nothing_equals_a_nan_and_it_has_one_form() {
        let nan = 0xffff_ffff;
        assert_eq!(NEAREST.apply(FloatOp::Equal, [nan, nan, 0]), 0);
        assert_eq!(NEAREST.apply(FloatOp::Less, [nan, 0, 0]), 0);
        assert_eq!(NEAREST.apply(FloatOp::ToInt, [nan, 0, 0]), 0);
        assert_eq!(NEAREST.apply(FloatOp::Add, [nan, 0, 0]), 0x7fc0_0000);
        assert_eq!(
            compute(CHOP, FloatOp::Sqrt, -1., 0., 0.).to_bits(),
            0x7fc0_0000
        );
        assert_eq!(
            compute(NEAREST, FloatOp::ToInt, 1e20, 0., 0.).to_bits(),
            0x7fff_ffff
        );
    }
}
