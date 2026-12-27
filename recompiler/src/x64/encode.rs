//! Encodings of the instructions we use, from the Intel manual.

use crate::emit::Label;

/// A register, of 32 bits unless the instruction says otherwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct E(pub u8);

/// A register for floating point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct F(pub u8);

/// Operations on those, by prefix and number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub(super) enum Fp {
    // Of all lanes, to avoid waiting for what the others hold.
    Move = 0x28,
    /// Sets flags. `P` if either is a NaN.
    Compare = 0x2e,
    And = 0x54,
    Xor = 0x57,
    Sqrt = 0xf351,
    Add = 0xf358,
    Mul = 0xf359,
    Sub = 0xf35c,
    Div = 0xf35e,
    /// To double precision.
    Widen = 0xf35a,
    /// From double precision.
    Narrow = 0xf25a,
    AddWide = 0xf258,
    MulWide = 0xf259,
}

pub(super) const AX: E = E(0);
pub(super) const CX: E = E(1);
pub(super) const DX: E = E(2);
pub(super) const BX: E = E(3);
pub(super) const SP: E = E(4);
pub(super) const BP: E = E(5);
pub(super) const SI: E = E(6);
pub(super) const DI: E = E(7);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Cc {
    B = 2,
    Ae = 3,
    E = 4,
    Ne = 5,
    P = 10,
    Np = 11,
    L = 12,
    Ge = 13,
    Le = 14,
}

/// Two-operand arithmetic, by the number that its immediate forms use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Alu {
    Add = 0,
    Or = 1,
    And = 4,
    Sub = 5,
    Xor = 6,
    Cmp = 7,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Shift {
    Left = 4,
    Right = 5,
    Arithmetic = 7,
}

/// One-operand arithmetic on AX, and DX for its high half.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Unary {
    Neg = 3,
    Mul = 4,
    MulSigned = 5,
    Div = 6,
    DivSigned = 7,
}

/// Whether an instruction works on 64 bits.
const WIDE: bool = true;
const NARROW: bool = false;

pub(super) struct Encoder(Vec<u8>);

impl Encoder {
    pub(super) fn new(buffer: Vec<u8>) -> Self {
        Self(buffer)
    }

    pub(super) fn finish(self) -> Vec<u8> {
        self.0
    }

    pub(super) fn len(&self) -> u32 {
        self.0.len() as u32
    }

    fn put(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    fn word(&mut self, n: u32) {
        self.put(&n.to_le_bytes());
    }

    // `byte` operands need a prefix to mean the low byte of SI or DI.
    fn prefix(&mut self, wide: bool, byte: bool, reg: E, index: E, base: E) {
        let high = |r: E, bit: u8| (r.0 >> 3) << bit;
        let rex = u8::from(wide) << 3 | high(reg, 2) | high(index, 1) | high(base, 0);
        if rex != 0 || byte {
            self.put(&[0x40 | rex]);
        }
    }

    fn rr(&mut self, wide: bool, byte: bool, op: &[u8], reg: E, rm: E) {
        self.prefix(wide, byte, reg, AX, rm);
        self.put(op);
        self.put(&[0xc0 | (reg.0 & 7) << 3 | rm.0 & 7]);
    }

    // [base + offset]
    fn rm(&mut self, wide: bool, op: &[u8], reg: E, base: E, offset: u32) {
        self.prefix(wide, false, reg, AX, base);
        self.put(op);
        let short = offset < 128;
        let mode = if short { 0x40 } else { 0x80 };
        self.put(&[mode | (reg.0 & 7) << 3 | base.0 & 7]);
        if base.0 & 7 == SP.0 {
            self.put(&[0x24]);
        }
        if short {
            self.put(&[offset as u8]);
        } else {
            self.word(offset);
        }
    }

    // [base + index]
    fn indexed(&mut self, byte: bool, op: &[u8], reg: E, base: E, index: E) {
        debug_assert!(base.0 & 7 != BP.0 && index != SP);
        self.prefix(NARROW, byte, reg, index, base);
        self.put(op);
        self.put(&[(reg.0 & 7) << 3 | 4, (index.0 & 7) << 3 | base.0 & 7]);
    }

    pub(super) fn mov(&mut self, d: E, from: E) {
        if d != from {
            self.rr(NARROW, false, &[0x89], from, d);
        }
    }
    pub(super) fn mov_wide(&mut self, d: E, from: E) {
        self.rr(WIDE, false, &[0x89], from, d);
    }
    /// Keeps the flags.
    pub(super) fn imm(&mut self, d: E, n: u32) {
        self.prefix(NARROW, false, AX, AX, d);
        self.put(&[0xb8 | d.0 & 7]);
        self.word(n);
    }

    pub(super) fn alu(&mut self, op: Alu, d: E, m: E) {
        self.rr(NARROW, false, &[(op as u8) << 3 | 1], m, d);
    }
    pub(super) fn alu_imm(&mut self, op: Alu, d: E, n: u32) {
        self.group(NARROW, op as u8, d, n);
    }
    pub(super) fn alu_imm_wide(&mut self, op: Alu, d: E, n: u32) {
        self.group(WIDE, op as u8, d, n);
    }
    fn group(&mut self, wide: bool, op: u8, d: E, n: u32) {
        if let Ok(short) = i8::try_from(n as i32) {
            self.rr(wide, false, &[0x83], E(op), d);
            self.put(&[short as u8]);
        } else {
            self.rr(wide, false, &[0x81], E(op), d);
            self.word(n);
        }
    }
    /// Arithmetic on [base + offset], with up to 32767.
    pub(super) fn alu_memory(&mut self, op: Alu, base: E, offset: u32, n: u32) {
        self.rm(NARROW, &[0x81], E(op as u8), base, offset);
        self.word(n);
    }
    /// `d = n + m`
    pub(super) fn lea(&mut self, d: E, n: E, m: E) {
        // A zero offset, because some registers cannot do without one.
        self.prefix(NARROW, false, d, m, n);
        self.put(&[0x8d, 0x44 | (d.0 & 7) << 3, (m.0 & 7) << 3 | n.0 & 7, 0]);
    }
    /// `d = n + offset`
    pub(super) fn lea_imm(&mut self, d: E, n: E, offset: u32) {
        self.prefix(NARROW, false, d, AX, n);
        self.put(&[0x8d]);
        let short = i8::try_from(offset as i32);
        let mode = if short.is_ok() { 0x40 } else { 0x80 };
        self.put(&[mode | (d.0 & 7) << 3 | n.0 & 7]);
        if n.0 & 7 == SP.0 {
            self.put(&[0x24]);
        }
        match short {
            Ok(short) => self.put(&[short as u8]),
            Err(_) => self.word(offset),
        }
    }
    pub(super) fn test(&mut self, n: E, m: E) {
        self.rr(NARROW, false, &[0x85], m, n);
    }
    pub(super) fn test_imm(&mut self, n: E, mask: u32) {
        self.rr(NARROW, false, &[0xf7], E(0), n);
        self.word(mask);
    }
    pub(super) fn shift(&mut self, op: Shift, d: E) {
        self.rr(NARROW, false, &[0xd3], E(op as u8), d);
    }
    pub(super) fn shift_imm(&mut self, op: Shift, d: E, by: u32) {
        self.rr(NARROW, false, &[0xc1], E(op as u8), d);
        self.put(&[by as u8]);
    }
    pub(super) fn imul(&mut self, d: E, m: E) {
        self.rr(NARROW, false, &[0x0f, 0xaf], d, m);
    }
    pub(super) fn unary(&mut self, op: Unary, m: E) {
        self.rr(NARROW, false, &[0xf7], E(op as u8), m);
    }
    /// Copy the sign of AX into all of DX.
    pub(super) fn cdq(&mut self) {
        self.put(&[0x99]);
    }

    pub(super) fn set(&mut self, cc: Cc, d: E) {
        self.rr(NARROW, true, &[0x0f, 0x90 | cc as u8], E(0), d);
        self.extend(d, d, 1, false);
    }
    pub(super) fn cmov(&mut self, cc: Cc, d: E, m: E) {
        self.rr(NARROW, false, &[0x0f, 0x40 | cc as u8], d, m);
    }
    pub(super) fn extend(&mut self, d: E, m: E, bytes: u32, signed: bool) {
        self.rr(NARROW, bytes == 1, &[0x0f, extension(bytes, signed)], d, m);
    }

    pub(super) fn load(&mut self, d: E, base: E, offset: u32) {
        self.rm(NARROW, &[0x8b], d, base, offset);
    }
    pub(super) fn store(&mut self, base: E, offset: u32, from: E) {
        self.rm(NARROW, &[0x89], from, base, offset);
    }
    pub(super) fn store_imm(&mut self, base: E, offset: u32, n: u32) {
        self.rm(NARROW, &[0xc7], E(0), base, offset);
        self.word(n);
    }
    pub(super) fn load_wide(&mut self, d: E, base: E, offset: u32) {
        self.rm(WIDE, &[0x8b], d, base, offset);
    }
    pub(super) fn load_at(&mut self, d: E, base: E, index: E, bytes: u32, signed: bool) {
        if bytes == 4 {
            self.indexed(false, &[0x8b], d, base, index);
        } else {
            self.indexed(false, &[0x0f, extension(bytes, signed)], d, base, index);
        }
    }
    pub(super) fn store_at(&mut self, from: E, base: E, index: E, bytes: u32) {
        match bytes {
            1 => self.indexed(true, &[0x88], from, base, index),
            2 => {
                self.put(&[0x66]);
                self.indexed(false, &[0x89], from, base, index);
            }
            _ => self.indexed(false, &[0x89], from, base, index),
        }
    }
    /// Compare the byte at [base + index] with zero.
    pub(super) fn is_zero_at(&mut self, base: E, index: E) {
        self.indexed(false, &[0x80], E(Alu::Cmp as u8), base, index);
        self.put(&[0]);
    }
    /// Turn an index into the address of its element, of 16 bytes.
    pub(super) fn element(&mut self, d: E, base: E) {
        self.rr(WIDE, false, &[0xc1], E(Shift::Left as u8), d);
        self.put(&[4]);
        self.rr(WIDE, false, &[0x01], base, d);
    }

    fn fp_prefix(&mut self, op: Fp) -> [u8; 2] {
        let [prefix, op] = (op as u16).to_be_bytes();
        if prefix != 0 {
            self.put(&[prefix]);
        }
        [0x0f, op]
    }
    /// `d = d op m`, or `d = op m`
    pub(super) fn fp(&mut self, op: Fp, d: F, m: F) {
        let op = self.fp_prefix(op);
        self.rr(NARROW, false, &op, E(d.0), E(m.0));
    }
    pub(super) fn fp_mov(&mut self, d: F, m: F) {
        if d != m {
            self.fp(Fp::Move, d, m);
        }
    }
    /// All ones if `d < m`, or if they are equal, or else zero.
    pub(super) fn fp_test(&mut self, d: F, m: F, less: bool) {
        self.put(&[0xf3]);
        self.rr(NARROW, false, &[0x0f, 0xc2], E(d.0), E(m.0));
        self.put(&[u8::from(less)]);
    }
    pub(super) fn convert_int(&mut self, d: F, m: E) {
        // It would wait for what the other lanes hold.
        self.fp(Fp::Xor, d, d);
        self.put(&[0xf3]);
        self.rr(NARROW, false, &[0x0f, 0x2a], E(d.0), m);
    }
    /// 1 << 31 for what is out of range.
    pub(super) fn chop_to_int(&mut self, d: E, m: F) {
        self.put(&[0xf3]);
        self.rr(NARROW, false, &[0x0f, 0x2c], d, E(m.0));
    }
    /// Copy the bits to a register for floating point.
    pub(super) fn number(&mut self, d: F, m: E) {
        self.put(&[0x66]);
        self.rr(NARROW, false, &[0x0f, 0x6e], E(d.0), m);
    }
    /// Copy them back.
    pub(super) fn bits(&mut self, d: E, m: F) {
        self.put(&[0x66]);
        self.rr(NARROW, false, &[0x0f, 0x7e], E(m.0), d);
    }
    pub(super) fn load_float(&mut self, d: F, base: E, offset: u32) {
        self.put(&[0xf3]);
        self.rm(NARROW, &[0x0f, 0x10], E(d.0), base, offset);
    }
    pub(super) fn store_float(&mut self, base: E, offset: u32, from: F) {
        self.put(&[0xf3]);
        self.rm(NARROW, &[0x0f, 0x11], E(from.0), base, offset);
    }
    pub(super) fn load_float_at(&mut self, d: F, base: E, index: E) {
        self.put(&[0xf3]);
        self.indexed(false, &[0x0f, 0x10], E(d.0), base, index);
    }
    pub(super) fn store_float_at(&mut self, from: F, base: E, index: E) {
        self.put(&[0xf3]);
        self.indexed(false, &[0x0f, 0x11], E(from.0), base, index);
    }
    /// Set MXCSR.
    pub(super) fn set_control(&mut self, base: E, offset: u32) {
        self.rm(NARROW, &[0x0f, 0xae], E(2), base, offset);
    }

    pub(super) fn push(&mut self, r: E) {
        self.prefix(NARROW, false, AX, AX, r);
        self.put(&[0x50 | r.0 & 7]);
    }
    pub(super) fn pop(&mut self, r: E) {
        self.prefix(NARROW, false, AX, AX, r);
        self.put(&[0x58 | r.0 & 7]);
    }
    pub(super) fn ret(&mut self) {
        self.put(&[0xc3]);
    }
    pub(super) fn call_at(&mut self, base: E, offset: u32) {
        self.rm(NARROW, &[0xff], E(2), base, offset);
    }
    pub(super) fn jump_at(&mut self, base: E, offset: u32) {
        self.rm(NARROW, &[0xff], E(4), base, offset);
    }
    pub(super) fn jump_to(&mut self, r: E) {
        self.rr(NARROW, false, &[0xff], E(4), r);
    }
    /// Jump by a distance from the end of this instruction, of 5 bytes.
    pub(super) fn jump_by(&mut self, distance: u32) {
        self.put(&[0xe9]);
        self.word(distance);
    }
    pub(super) fn branch(&mut self, cc: Cc) -> Label {
        self.put(&[0x0f, 0x80 | cc as u8]);
        self.word(0);
        Label(self.len())
    }
    pub(super) fn jump_ahead(&mut self) -> Label {
        self.jump_by(0);
        Label(self.len())
    }
    /// Point an earlier branch here. Its label is the end of the branch.
    pub(super) fn bind(&mut self, label: Label) {
        let distance = self.len() - label.0;
        let end = label.0 as usize;
        self.0[end - 4..end].copy_from_slice(&distance.to_le_bytes());
    }
}

fn extension(bytes: u32, signed: bool) -> u8 {
    0xb6 | u8::from(signed) << 3 | u8::from(bytes == 2)
}
