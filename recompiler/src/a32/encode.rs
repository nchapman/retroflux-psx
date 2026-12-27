//! Encodings of the instructions we use, from the Arm architecture manual.
//! All of them exist on every ARMv7-A processor.

use crate::emit::Label;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct G(pub u32);

/// A register for single precision. Each two of them make one for double.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct S(pub u32);

/// A register for double precision, one of the first eight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct D(pub u32);

impl D {
    /// The first of its two parts.
    pub(super) fn half(self) -> S {
        S(self.0 * 2)
    }
}

/// Operations in single precision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(super) enum Fp {
    Move = 0x0eb0_0a40,
    Abs = 0x0eb0_0ac0,
    Neg = 0x0eb1_0a40,
    Sqrt = 0x0eb1_0ac0,
    FromInt = 0x0eb8_0ac0,
    ToInt = 0x0ebd_0ac0,
    Mul = 0x0e20_0a00,
    Add = 0x0e30_0a00,
    Sub = 0x0e30_0a40,
    Div = 0x0e80_0a00,
}

impl S {
    // Its number is split, and in another place for each operand.
    fn to(self) -> u32 {
        (self.0 & 1) << 22 | (self.0 >> 1) << 12
    }
    fn first(self) -> u32 {
        (self.0 & 1) << 7 | (self.0 >> 1) << 16
    }
    fn last(self) -> u32 {
        (self.0 & 1) << 5 | self.0 >> 1
    }
}

pub(super) const FAR: G = G(12);
pub(super) const SP: G = G(13);

/// Conditions, in place for an instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(super) enum Cc {
    Eq = 0,
    Ne = 1 << 28,
    Hs = 2 << 28,
    Lo = 3 << 28,
    Mi = 4 << 28,
    Ge = 10 << 28,
    Lt = 11 << 28,
    Le = 13 << 28,
    Always = 14 << 28,
}

impl Cc {
    pub(super) fn inverted(self) -> Self {
        match self {
            Self::Eq => Self::Ne,
            Self::Ne => Self::Eq,
            Self::Hs => Self::Lo,
            Self::Lo => Self::Hs,
            Self::Ge => Self::Lt,
            Self::Lt => Self::Ge,
            Self::Mi | Self::Le | Self::Always => unreachable!("never inverted"),
        }
    }
}

/// Data processing. Comparisons only set flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(super) enum Dp {
    And = 0,
    Eor = 1 << 21,
    Sub = 2 << 21,
    SubFlags = 2 << 21 | 1 << 20,
    Rsb = 3 << 21,
    Add = 4 << 21,
    Tst = 8 << 21 | 1 << 20,
    Cmp = 10 << 21 | 1 << 20,
    Cmn = 11 << 21 | 1 << 20,
    Orr = 12 << 21,
    Mov = 13 << 21,
    Bic = 14 << 21,
    Mvn = 15 << 21,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(super) enum Shift {
    Left = 0,
    Right = 1 << 5,
    Arithmetic = 2 << 5,
}

/// Eight bits rotated right by an even amount.
fn rotated(n: u32) -> Option<u32> {
    (0..16)
        .find(|by| n.rotate_left(by * 2) < 256)
        .map(|by| by << 8 | n.rotate_left(by * 2))
}

const ALWAYS: u32 = Cc::Always as u32;

pub(super) struct Encoder(Vec<u8>);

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

    /// `d = n op m`
    pub(super) fn dp(&mut self, op: Dp, d: G, n: G, m: G) {
        self.put(ALWAYS | op as u32 | n.0 << 16 | d.0 << 12 | m.0);
    }
    /// `d = n op imm` in one instruction, if there is one.
    pub(super) fn dp_imm(&mut self, op: Dp, d: G, n: G, imm: u32) -> bool {
        let Some(bits) = rotated(imm) else {
            return false;
        };
        self.put(ALWAYS | 1 << 25 | op as u32 | n.0 << 16 | d.0 << 12 | bits);
        true
    }
    pub(super) fn mov(&mut self, d: G, m: G) {
        if d != m {
            self.dp(Dp::Mov, d, G(0), m);
        }
    }
    pub(super) fn mov_if(&mut self, cc: Cc, d: G, m: G) {
        self.put(cc as u32 | Dp::Mov as u32 | d.0 << 12 | m.0);
    }
    /// Keeps the flags.
    pub(super) fn imm(&mut self, d: G, n: u32) {
        if self.dp_imm(Dp::Mov, d, G(0), n) || self.dp_imm(Dp::Mvn, d, G(0), !n) {
            return;
        }
        let wide = |half: u32| (half >> 12) << 16 | d.0 << 12 | half & 0xfff;
        self.put(ALWAYS | 0x0300_0000 | wide(n & 0xffff));
        if n >> 16 != 0 {
            self.put(ALWAYS | 0x0340_0000 | wide(n >> 16));
        }
    }
    /// 1 if the condition holds, or else 0.
    pub(super) fn flag(&mut self, cc: Cc, d: G) {
        self.imm(d, 0);
        self.put(cc as u32 | 1 << 25 | Dp::Mov as u32 | d.0 << 12 | 1);
    }

    pub(super) fn shift(&mut self, op: Shift, d: G, n: G, by: G) {
        self.put(ALWAYS | Dp::Mov as u32 | d.0 << 12 | by.0 << 8 | op as u32 | 1 << 4 | n.0);
    }
    pub(super) fn shift_imm(&mut self, op: Shift, d: G, n: G, by: u32) {
        // Zero would mean 32, except to the left.
        let op = if by == 0 { Shift::Left } else { op };
        self.put(ALWAYS | Dp::Mov as u32 | d.0 << 12 | by << 7 | op as u32 | n.0);
    }
    pub(super) fn add_shifted(&mut self, d: G, n: G, m: G, by: u32) {
        self.put(ALWAYS | Dp::Add as u32 | n.0 << 16 | d.0 << 12 | by << 7 | m.0);
    }
    pub(super) fn mul(&mut self, d: G, n: G, m: G) {
        self.put(ALWAYS | 0x90 | d.0 << 16 | m.0 << 8 | n.0);
    }
    /// The high half of a product. Loses the low half in `low`.
    pub(super) fn mul_high(&mut self, d: G, low: G, n: G, m: G, signed: bool) {
        let op = if signed { 0x00c0_0090 } else { 0x0080_0090 };
        self.put(ALWAYS | op | d.0 << 16 | low.0 << 12 | m.0 << 8 | n.0);
    }
    pub(super) fn field(&mut self, d: G, n: G, low: u32, width: u32) {
        self.put(ALWAYS | 0x07e0_0050 | (width - 1) << 16 | d.0 << 12 | low << 7 | n.0);
    }
    pub(super) fn extend(&mut self, d: G, n: G, bytes: u32, signed: bool) {
        let op = match (bytes, signed) {
            (1, false) => 0x06ef_0070,
            (1, true) => 0x06af_0070,
            (_, false) => 0x06ff_0070,
            (_, true) => 0x06bf_0070,
        };
        self.put(ALWAYS | op | d.0 << 12 | n.0);
    }

    pub(super) fn ldr(&mut self, d: G, base: G, offset: u32) {
        debug_assert!(offset < 4096);
        self.put(ALWAYS | 0x0590_0000 | base.0 << 16 | d.0 << 12 | offset);
    }
    pub(super) fn str(&mut self, d: G, base: G, offset: u32) {
        debug_assert!(offset < 4096);
        self.put(ALWAYS | 0x0580_0000 | base.0 << 16 | d.0 << 12 | offset);
    }
    pub(super) fn load_at(&mut self, d: G, base: G, index: G, bytes: u32, signed: bool) {
        let op = match (bytes, signed) {
            (1, false) => 0x07d0_0000,
            (1, true) => 0x0190_00d0,
            (2, false) => 0x0190_00b0,
            (2, true) => 0x0190_00f0,
            _ => 0x0790_0000,
        };
        self.put(ALWAYS | op | base.0 << 16 | d.0 << 12 | index.0);
    }
    pub(super) fn store_at(&mut self, from: G, base: G, index: G, bytes: u32) {
        let op = match bytes {
            1 => 0x07c0_0000,
            2 => 0x0180_00b0,
            _ => 0x0780_0000,
        };
        self.put(ALWAYS | op | base.0 << 16 | from.0 << 12 | index.0);
    }

    pub(super) fn fp(&mut self, op: Fp, d: S, m: S) {
        self.put(ALWAYS | op as u32 | d.to() | m.last());
    }
    pub(super) fn fp2(&mut self, op: Fp, d: S, n: S, m: S) {
        self.put(ALWAYS | op as u32 | d.to() | n.first() | m.last());
    }
    /// `Mi` if less, and neither that nor `Eq` for a NaN.
    pub(super) fn fp_compare(&mut self, n: S, m: S) {
        self.put(ALWAYS | 0x0eb4_0a40 | n.to() | m.last());
        self.put(ALWAYS | 0x0ef1_fa10);
    }
    pub(super) fn widen(&mut self, d: D, m: S) {
        self.put(ALWAYS | 0x0eb7_0ac0 | d.0 << 12 | m.last());
    }
    pub(super) fn narrow(&mut self, d: S, m: D) {
        self.put(ALWAYS | 0x0eb7_0bc0 | d.to() | m.0);
    }
    /// `d = d * m`
    pub(super) fn mul_wide(&mut self, d: D, m: D) {
        self.put(ALWAYS | 0x0e20_0b00 | d.0 << 16 | d.0 << 12 | m.0);
    }
    /// `d = d + m`
    pub(super) fn add_wide(&mut self, d: D, m: D) {
        self.put(ALWAYS | 0x0e30_0b00 | d.0 << 16 | d.0 << 12 | m.0);
    }
    /// Copy the bits to a register for floating point.
    pub(super) fn number(&mut self, d: S, n: G) {
        self.put(ALWAYS | 0x0e00_0a10 | d.first() | n.0 << 12);
    }
    /// Copy them back.
    pub(super) fn bits(&mut self, d: G, n: S) {
        self.put(ALWAYS | 0x0e10_0a10 | n.first() | d.0 << 12);
    }
    pub(super) fn ldr_float(&mut self, d: S, base: G, offset: u32) {
        debug_assert!(offset.is_multiple_of(4) && offset < 1024);
        self.put(ALWAYS | 0x0d90_0a00 | base.0 << 16 | d.to() | offset / 4);
    }
    pub(super) fn str_float(&mut self, d: S, base: G, offset: u32) {
        debug_assert!(offset.is_multiple_of(4) && offset < 1024);
        self.put(ALWAYS | 0x0d80_0a00 | base.0 << 16 | d.to() | offset / 4);
    }
    /// Set FPSCR.
    pub(super) fn set_control(&mut self, from: G) {
        self.put(ALWAYS | 0x0ee1_0a10 | from.0 << 12);
    }

    /// By a set of register numbers, as bits.
    pub(super) fn push(&mut self, registers: u32) {
        self.put(ALWAYS | 0x092d_0000 | registers);
    }
    pub(super) fn pop(&mut self, registers: u32) {
        self.put(ALWAYS | 0x08bd_0000 | registers);
    }
    pub(super) fn bx(&mut self, to: G) {
        self.put(ALWAYS | 0x012f_ff10 | to.0);
    }
    /// The callee can be Thumb code.
    pub(super) fn blx(&mut self, to: G) {
        self.put(ALWAYS | 0x012f_ff30 | to.0);
    }

    // The program counter reads two instructions ahead.
    pub(super) fn branch(from: u32, to: u32) -> u32 {
        ALWAYS | 0x0a00_0000 | to.wrapping_sub(from + 2) & 0x00ff_ffff
    }
    pub(super) fn jump(&mut self, from: u32, to: u32) {
        self.put(Self::branch(from, to));
    }
    pub(super) fn branch_if(&mut self, cc: Cc) -> Label {
        self.put(cc as u32 | 0x0a00_0000);
        Label(self.len() - 1)
    }
    /// Point an earlier branch here.
    pub(super) fn bind(&mut self, label: Label) {
        let distance = self.len().wrapping_sub(label.0 + 2);
        let word = &mut self.0.as_chunks_mut::<4>().0[label.0 as usize];
        *word = (u32::from_le_bytes(*word) | distance & 0x00ff_ffff).to_le_bytes();
    }
}
