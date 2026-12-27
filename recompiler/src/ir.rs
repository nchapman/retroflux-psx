//! One block as a flat list of operations on numbered values.

use crate::{FloatMode, FloatOp, Int};
use retroflux_cpu::Word;
use std::cell::RefCell;
use std::fmt;
use std::ops::{BitAnd, BitOr, BitXor, Not};

/// A value that an operation reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Arg {
    Val(u32),
    Imm(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bin {
    Add,
    Sub,
    And,
    Or,
    Xor,
    Shl,
    Shr,
    Sar,
    Mul,
    MulHighSigned,
    MulHighUnsigned,
    DivSigned,
    DivUnsigned,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cond {
    Eq,
    Ne,
    LtSigned,
    GeSigned,
    LtUnsigned,
    GeUnsigned,
}

impl Bin {
    // Leaves out what addresses are not made with.
    fn apply(self, a: u32, b: u32) -> Option<u32> {
        Some(match self {
            Self::Add => a.wrapping_add(b),
            Self::Sub => a.wrapping_sub(b),
            Self::And => a & b,
            Self::Or => a | b,
            Self::Xor => a ^ b,
            Self::Shl => a.shl(b),
            Self::Shr => a.shr(b),
            Self::Sar => a.sar(b),
            Self::Mul => a.wrapping_mul(b),
            _ => return None,
        })
    }
}

impl Cond {
    fn negate(self) -> Self {
        match self {
            Self::Eq => Self::Ne,
            Self::Ne => Self::Eq,
            Self::LtSigned => Self::GeSigned,
            Self::GeSigned => Self::LtSigned,
            Self::LtUnsigned => Self::GeUnsigned,
            Self::GeUnsigned => Self::LtUnsigned,
        }
    }

    fn test(self, a: u32, b: u32) -> bool {
        match self {
            Self::Eq => a == b,
            Self::Ne => a != b,
            Self::LtSigned => (a as i32) < b as i32,
            Self::GeSigned => a as i32 >= b as i32,
            Self::LtUnsigned => a < b,
            Self::GeUnsigned => a >= b,
        }
    }
}

/// Bytes in a memory access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Width {
    /// One byte.
    Byte,
    /// Two bytes, at an even address.
    Half,
    /// Four bytes, at a multiple of four.
    Word,
}

impl Width {
    /// 1, 2 or 4.
    #[must_use]
    pub fn bytes(self) -> u32 {
        match self {
            Self::Byte => 1,
            Self::Half => 2,
            Self::Word => 4,
        }
    }
}

/// How to reach memory, and what the guest needs to know if that goes wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Access {
    /// Transfer size.
    pub width: Width,
    /// The [`crate::Region`] this is expected to hit. Anything else, and
    /// every access without an expectation, calls the [`crate::Machine`].
    pub region: Option<u8>,
    /// Try the other region too before that. Hitting either then takes so
    /// many more cycles, or fewer.
    pub extra: Option<[i8; 2]>,
    /// Cycles since the start of the block.
    pub clock: u32,
    /// Passed to the machine unchanged, up to 255.
    pub note: u8,
    /// Otherwise the low bits of an address are ignored, though a machine that
    /// is called gets them, and a store over the block that it is in shows only
    /// when the block runs again.
    pub retry: Option<Retry>,
}

/// Have the core interpret an access that generated code cannot do right. See
/// [`Builder::retry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retry {
    pub(crate) leave: u32,
    /// Whether any address will do. If not, one that is not a multiple of the
    /// width has to be tried again.
    pub(crate) rounds: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    Get(u8),
    // Write a guest register now, for a call that reads it.
    Put(u8, Arg),
    Bin(Bin, Arg, Arg),
    Test(Cond, Arg, Arg),
    Select(Cond, Arg, Arg, Arg, Arg),
    // The operation has as many operands as it needs.
    Float(FloatOp, FloatMode, [Arg; 3]),
    // Which of the lists of products to add.
    Dot(FloatMode, u32),
    Load(Access, Arg, bool),
    // The machine may be called for either.
    Store(Access, Arg, Arg),
    Call { id: u32, arg: Arg, clock: u32 },
    Fetch(Line),
    ExitIf(Cond, Arg, Arg, u32),
    Exit(u32),
}

impl Op {
    // See `Block::dots` and `Block::leaves` for the others.
    pub(crate) fn args(&self) -> [Option<Arg>; 4] {
        match *self {
            Self::Get(_) | Self::Exit(_) | Self::Dot(..) | Self::Fetch(_) => [None; 4],
            Self::Bin(_, a, b) | Self::Test(_, a, b) | Self::Store(_, a, b) => {
                [Some(a), Some(b), None, None]
            }
            Self::ExitIf(_, a, b, _) => [Some(a), Some(b), None, None],
            Self::Select(_, a, b, x, y) => [Some(a), Some(b), Some(x), Some(y)],
            Self::Float(op, _, args) => {
                let used = |i: usize| (i < op.operands()).then(|| args[i]);
                [used(0), used(1), used(2), None]
            }
            Self::Load(_, a, _) | Self::Call { arg: a, .. } | Self::Put(_, a) => {
                [Some(a), None, None, None]
            }
        }
    }

    /// Where it leaves the block, if it can.
    pub(crate) fn leave(&self) -> Option<u32> {
        match *self {
            Self::Exit(leave) | Self::ExitIf(.., leave) => Some(leave),
            Self::Load(access, ..) | Self::Store(access, ..) => {
                access.retry.map(|retry| retry.leave)
            }
            _ => None,
        }
    }

    /// Whether it can go when nothing uses its value.
    pub(crate) fn is_pure(&self) -> bool {
        matches!(
            self,
            Self::Get(_)
                | Self::Bin(..)
                | Self::Test(..)
                | Self::Select(..)
                | Self::Float(..)
                | Self::Dot(..)
        )
    }
}

/// See [`Builder::fetch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Line {
    pub line: u16,
    pub tag: u32,
    pub word: u8,
    pub cycles: u8,
}

/// Names one [`Builder::fetch`].
#[derive(Clone, Copy, Debug)]
pub struct Fetch(u32);

/// Leaving the block: registers to write back, then where to go.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Leave {
    pub target: Arg,
    pub cost: u32,
    /// The core has to interpret the instruction there.
    pub interpret: bool,
    // Where these are in the list for the whole block.
    writes: (u32, u32),
}

#[derive(Clone, Copy, Default)]
struct Slot {
    value: Option<Arg>,
    // Differs from what is in memory.
    dirty: bool,
    // Differs from what it was at the start of the block.
    changed: bool,
}

#[derive(Default)]
struct Inner {
    block: Block,
    slots: Vec<Slot>,
    // Lines of the instruction cache.
    lines: usize,
    // One bit for each slot that is dirty.
    dirty: u128,
    // What slots held before each change, to go back to a mark.
    undo: Vec<(u8, Slot)>,
    // Reads of registers after a call changed them.
    later: Vec<u32>,
}

impl Inner {
    fn change(&mut self, slot: usize, new: Slot) {
        let old = std::mem::replace(&mut self.slots[slot], new);
        self.undo.push((slot as u8, old));
        self.track(slot);
    }

    fn track(&mut self, slot: usize) {
        let dirty = u128::from(self.slots[slot].dirty);
        self.dirty = self.dirty & !(1 << slot) | dirty << slot;
    }
}

/// Records one block. Values borrow it, so use them only while it is open.
#[derive(Default)]
pub struct Builder(RefCell<Inner>);

impl fmt::Debug for Builder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.0.borrow();
        for (i, op) in inner.block.ops.iter().enumerate() {
            writeln!(f, "{i:4} {op:?}")?;
        }
        for (i, leave) in inner.block.leaves.iter().enumerate() {
            let writes = inner.block.writes(leave);
            writeln!(f, "exit {i} {leave:x?} {writes:x?}")?;
        }
        Ok(())
    }
}

/// A point to go back to with [`Builder::rewind`].
pub struct Mark {
    ops: usize,
    leaves: usize,
    writes: usize,
    undo: usize,
}

/// The finished block.
#[derive(Default)]
pub(crate) struct Block {
    pub ops: Vec<Op>,
    pub leaves: Vec<Leave>,
    writes: Vec<(u8, Arg)>,
    pub dots: Vec<Vec<[Arg; 2]>>,
    pub sources: Vec<(u32, u32)>,
}

impl Block {
    /// The registers to write back, and with what.
    pub fn writes(&self, leave: &Leave) -> &[(u8, Arg)] {
        let (start, end) = leave.writes;
        &self.writes[start as usize..end as usize]
    }
}

impl Builder {
    #[cfg(test)]
    pub(crate) fn new(slots: usize) -> Self {
        let mut builder = Self::default();
        builder.reset(slots, 0);
        builder
    }

    /// Start another block, in the memory of the last one.
    pub(crate) fn reset(&mut self, slots: usize, lines: usize) {
        let inner = self.0.get_mut();
        inner.lines = lines;
        let block = &mut inner.block;
        block.ops.clear();
        block.leaves.clear();
        block.writes.clear();
        block.dots.clear();
        block.sources.clear();
        inner.slots.clear();
        inner.slots.resize(slots, Slot::default());
        inner.dirty = 0;
        inner.undo.clear();
        inner.later.clear();
    }

    pub(crate) fn block(&mut self) -> &Block {
        &self.0.get_mut().block
    }

    fn push(&self, op: Op) -> Sym<'_> {
        let mut inner = self.0.borrow_mut();
        inner.block.ops.push(op);
        Sym::Val(self, inner.block.ops.len() as u32 - 1)
    }

    /// The guest register in `slot`, as of now.
    pub fn get(&self, slot: usize) -> Sym<'_> {
        let known = self.0.borrow().slots[slot].value;
        match known {
            Some(Arg::Imm(n)) => Sym::Imm(n),
            Some(Arg::Val(id)) => Sym::Val(self, id),
            None => {
                let value = self.push(Op::Get(slot as u8));
                let mut inner = self.0.borrow_mut();
                let id = inner.block.ops.len() as u32 - 1;
                let current = inner.slots[slot];
                inner.change(
                    slot,
                    Slot {
                        value: Some(value.arg()),
                        ..current
                    },
                );
                if current.changed {
                    inner.later.push(id);
                }
                value
            }
        }
    }

    /// Change a guest register. Reaches memory only when the block is left.
    pub fn set(&self, slot: usize, value: Sym<'_>) {
        let value = value.arg();
        let mut inner = self.0.borrow_mut();
        // Writing back the value it already had changes nothing.
        if inner.slots[slot].value != Some(value) {
            let new = Slot {
                value: Some(value),
                dirty: true,
                changed: true,
            };
            inner.change(slot, new);
        }
    }

    /// Whether `slot` still holds what it did when the block was entered.
    pub fn is_untouched(&self, slot: usize) -> bool {
        !self.0.borrow().slots[slot].changed
    }

    /// What `value` would be if every register held at the start of the block
    /// what `entry` says. A core can record a block for the registers it first
    /// meets, for example to guess which memory an address leads to.
    ///
    /// `None` if it depends on memory or a call, or takes long to find out.
    pub fn estimate(&self, value: Sym<'_>, entry: &[u32]) -> Option<u32> {
        fn find(inner: &Inner, arg: Arg, entry: &[u32], depth: u32) -> Option<u32> {
            let id = match arg {
                Arg::Imm(n) => return Some(n),
                Arg::Val(id) => id,
            };
            let deeper = |arg| find(inner, arg, entry, depth.checked_sub(1)?);
            match inner.block.ops[id as usize] {
                Op::Get(slot) if !inner.later.contains(&id) => {
                    entry.get(usize::from(slot)).copied()
                }
                Op::Bin(bin, a, b) => bin.apply(deeper(a)?, deeper(b)?),
                _ => None,
            }
        }
        find(&self.0.borrow(), value.arg(), entry, 6)
    }

    /// Compute in single precision what [`FloatMode::apply`] says, on bits.
    /// Unused operands can be anything.
    pub fn float<'b>(&'b self, op: FloatOp, mode: FloatMode, args: [Sym<'b>; 3]) -> Sym<'b> {
        let mut known = [0; 3];
        let all_known = (0..op.operands()).all(|i| args[i].known().map(|n| known[i] = n).is_some());
        if all_known {
            return Sym::Imm(mode.apply(op, known));
        }
        self.push(Op::Float(op, mode, args.map(Sym::arg)))
    }

    /// Compute the sum of up to four products, as [`FloatMode::dot`] says.
    ///
    /// # Panics
    /// If there are more, or none.
    pub fn dot<'b>(&'b self, mode: FloatMode, terms: &[[Sym<'b>; 2]]) -> Sym<'b> {
        assert!((1..=4).contains(&terms.len()));
        let terms = terms.iter().map(|term| term.map(Sym::arg)).collect();
        let mut inner = self.0.borrow_mut();
        inner.block.dots.push(terms);
        let index = inner.block.dots.len() as u32 - 1;
        drop(inner);
        self.push(Op::Dot(mode, index))
    }

    /// Where to go if the next access cannot be done right: the core has to
    /// interpret from `pc`, having spent `cost` cycles. Name the start of the
    /// instruction, before it changed anything. This happens
    ///
    /// - if the address is not a multiple of the width, unless `rounds`;
    /// - if `rounds` and a load misses every region, because then it is part of
    ///   something that the machine cannot be asked for;
    /// - after a store to the source of this very block. It will be repeated.
    ///
    /// None of that is checked for an address that is known already, unless it
    /// is in the region that the access names. Its alignment never is.
    pub fn retry(&self, rounds: bool, pc: u32, cost: u32, last: Option<(usize, Sym<'_>)>) -> Retry {
        let leave = self.leave(Sym::Imm(pc), cost, last);
        self.interpret_there();
        Retry { leave, rounds }
    }

    /// Change what an earlier [`Self::load`] takes if it hits this region.
    pub fn charge(&self, load: Sym<'_>, region: usize, cycles: i8) {
        if let Sym::Val(_, id) = load
            && let Op::Load(access, ..) = &mut self.0.borrow_mut().block.ops[id as usize]
            && let Some(extra) = &mut access.extra
        {
            extra[region] += cycles;
        }
    }

    /// Fetch `word` of a line of the guest's instruction cache, and the rest of
    /// the line after it. That takes `cycles` unless the cache has it.
    ///
    /// The core keeps one word for each line, after the registers. It holds
    /// the tag plus the first word that is there, so leave room between tags.
    /// Small ones compare the fastest.
    ///
    /// # Panics
    /// If the layout has no such line.
    pub fn fetch(&self, line: usize, tag: u32, word: u8, cycles: u8) -> Fetch {
        assert!(line < self.0.borrow().lines, "no line {line}");
        let line = line as u16;
        self.push(Op::Fetch(Line {
            line,
            tag,
            word,
            cycles,
        }));
        Fetch(self.0.borrow().block.ops.len() as u32 - 1)
    }

    /// Have an earlier [`Self::fetch`] take longer if the line is not there.
    pub fn delay(&self, fetch: Fetch, more: u8) {
        if let Op::Fetch(line) = &mut self.0.borrow_mut().block.ops[fetch.0 as usize] {
            line.cycles += more;
        }
    }

    /// Read memory, extending the result with its sign if `signed`.
    pub fn load<'b>(&'b self, address: Sym<'b>, signed: bool, access: Access) -> Sym<'b> {
        self.push(Op::Load(access, address.arg(), signed))
    }

    /// Write the low bytes of `value` to memory.
    pub fn store(&self, address: Sym<'_>, value: Sym<'_>, access: Access) {
        self.push(Op::Store(access, address.arg(), value.arg()));
    }

    /// Run [`crate::Machine::call`]. It must not use registers. If it has to,
    /// see [`Self::call_with`].
    pub fn call<'b>(&'b self, id: u32, arg: Sym<'b>, clock: u32) -> Sym<'b> {
        self.push(Op::Call {
            id,
            arg: arg.arg(),
            clock,
        })
    }

    /// As [`Self::call`], for one that reads and changes registers of the
    /// machine. Name every slot that it does either to, but only those: the
    /// others stay in host registers. It need not change all of `changes`.
    pub fn call_with<'b>(
        &'b self,
        id: u32,
        arg: Sym<'b>,
        clock: u32,
        reads: &[usize],
        changes: &[usize],
    ) -> Sym<'b> {
        for &slot in reads.iter().chain(changes) {
            let current = self.0.borrow().slots[slot];
            if let (true, Some(value)) = (current.dirty, current.value) {
                self.push(Op::Put(slot as u8, value));
                let clean = Slot {
                    dirty: false,
                    ..current
                };
                self.0.borrow_mut().change(slot, clean);
            }
        }
        let result = self.call(id, arg, clock);
        for &slot in changes {
            let unknown = Slot {
                value: None,
                dirty: false,
                changed: true,
            };
            self.0.borrow_mut().change(slot, unknown);
        }
        result
    }

    fn leave(&self, target: Sym<'_>, cost: u32, last: Option<(usize, Sym<'_>)>) -> u32 {
        let mut inner = self.0.borrow_mut();
        if let Some((slot, _)) = last {
            assert!(slot < inner.slots.len(), "no slot {slot}");
        }
        let Inner {
            block,
            slots,
            dirty,
            ..
        } = &mut *inner;
        let start = block.writes.len() as u32;
        let mut rest = *dirty;
        while rest != 0 {
            let slot = rest.trailing_zeros() as usize;
            rest &= rest - 1;
            let replaced = last.is_some_and(|(reg, _)| reg == slot);
            if let (false, Some(value)) = (replaced, slots[slot].value) {
                block.writes.push((slot as u8, value));
            }
        }
        if let Some((slot, value)) = last {
            block.writes.push((slot as u8, value.arg()));
        }
        block.leaves.push(Leave {
            target: target.arg(),
            cost: cost.max(1),
            interpret: false,
            writes: (start, block.writes.len() as u32),
        });
        block.leaves.len() as u32 - 1
    }

    /// Go to the guest address `target` if `flag` is set, having spent `cost`
    /// cycles. `last` is written on this path only.
    pub fn exit_if(&self, flag: Flag<'_>, target: u32, cost: u32, last: Option<(usize, Sym<'_>)>) {
        match flag {
            Flag::Known(false) => {}
            Flag::Known(true) => self.exit(Sym::Imm(target), cost, last),
            Flag::Test(cond, a, b) => {
                let leave = self.leave(Sym::Imm(target), cost, last);
                self.push(Op::ExitIf(cond, a.arg(), b.arg(), leave));
            }
        }
    }

    /// If `flag` is set, have the core interpret the instruction at `pc`.
    pub fn interpret_if(&self, flag: Flag<'_>, pc: u32, cost: u32) {
        self.exit_if(flag, pc, cost, None);
        if !matches!(flag, Flag::Known(false)) {
            self.interpret_there();
        }
    }

    /// End the block, and have the core interpret the instruction at `pc`.
    pub fn interpret(&self, pc: u32, cost: u32, last: Option<(usize, Sym<'_>)>) {
        self.exit(Sym::Imm(pc), cost, last);
        self.interpret_there();
    }

    fn interpret_there(&self) {
        if let Some(leave) = self.0.borrow_mut().block.leaves.last_mut() {
            leave.interpret = true;
        }
    }

    /// End the block and go on at the guest address `target`.
    pub fn exit(&self, target: Sym<'_>, cost: u32, last: Option<(usize, Sym<'_>)>) {
        let leave = self.leave(target, cost, last);
        self.push(Op::Exit(leave));
    }

    /// Whether the block has been left on every path.
    pub fn is_closed(&self) -> bool {
        matches!(self.0.borrow().block.ops.last(), Some(Op::Exit(_)))
    }

    /// The block depends on this memory, by offset into its [`crate::CodeMap`].
    /// Name whole words.
    pub fn source(&self, start: u32, end: u32) {
        let mut inner = self.0.borrow_mut();
        match inner.block.sources.last_mut() {
            // Guests with short instructions name each word more than once.
            Some(last) if last.0 <= start && end <= last.1 => {}
            Some(last) if last.1 == start => last.1 = end,
            _ => inner.block.sources.push((start, end)),
        }
    }

    /// Remember this point, in case what follows cannot be recorded. This is
    /// cheap enough to do before every instruction.
    pub fn mark(&self) -> Mark {
        let inner = self.0.borrow();
        Mark {
            ops: inner.block.ops.len(),
            leaves: inner.block.leaves.len(),
            writes: inner.block.writes.len(),
            undo: inner.undo.len(),
        }
    }

    /// Forget everything since `mark`, except for the memory it came from.
    /// Marks from after it are no longer any use.
    pub fn rewind(&self, mark: Mark) {
        let mut inner = self.0.borrow_mut();
        inner.block.ops.truncate(mark.ops);
        inner.block.leaves.truncate(mark.leaves);
        inner.block.writes.truncate(mark.writes);
        while inner.undo.len() > mark.undo {
            if let Some((slot, old)) = inner.undo.pop() {
                inner.slots[usize::from(slot)] = old;
                inner.track(slot.into());
            }
        }
        inner.later.retain(|&id| (id as usize) < mark.ops);
    }

    fn defined(&self, id: u32) -> Op {
        self.0.borrow().block.ops[id as usize]
    }

    fn bin<'b>(&'b self, op: Bin, a: Sym<'b>, b: Sym<'b>) -> Sym<'b> {
        // Constants on the right, so that one shape reaches the generator.
        let commutes = matches!(op, Bin::Add | Bin::And | Bin::Or | Bin::Xor | Bin::Mul);
        let (a, b) = match (a, b) {
            (Sym::Imm(_), Sym::Val(..)) if commutes => (b, a),
            _ => (a, b),
        };
        if let Sym::Imm(n) = b {
            match (op, n) {
                (Bin::Add | Bin::Sub | Bin::Or | Bin::Xor, 0) => return a,
                (Bin::Shl | Bin::Shr | Bin::Sar, n) if n & 31 == 0 => return a,
                (Bin::And, 0) => return b,
                (Bin::And, u32::MAX) => return a,
                _ => {}
            }
            // Offsets from one register often arrive in two steps.
            if let (Bin::Add, Sym::Val(_, id)) = (op, a)
                && let Op::Bin(Bin::Add, base, Arg::Imm(m)) = self.defined(id)
            {
                let sum = m.wrapping_add(n);
                if sum == 0 {
                    return self.sym(base);
                }
                return self.push(Op::Bin(Bin::Add, base, Arg::Imm(sum)));
            }
        }
        if let (Bin::Sub, Sym::Imm(n)) = (op, b) {
            return self.bin(Bin::Add, a, Sym::Imm(n.wrapping_neg()));
        }
        self.push(Op::Bin(op, a.arg(), b.arg()))
    }

    fn sym(&self, arg: Arg) -> Sym<'_> {
        match arg {
            Arg::Val(id) => Sym::Val(self, id),
            Arg::Imm(n) => Sym::Imm(n),
        }
    }

    fn test<'b>(&'b self, cond: Cond, a: Sym<'b>, b: Sym<'b>) -> Flag<'b> {
        // A guest without flags compares, then branches on the result.
        if let (Cond::Eq | Cond::Ne, Sym::Val(_, id), Sym::Imm(0)) = (cond, a, b)
            && let Op::Test(inner, x, y) = self.defined(id)
        {
            let inner = if cond == Cond::Eq {
                inner.negate()
            } else {
                inner
            };
            return Flag::Test(inner, self.sym(x), self.sym(y));
        }
        Flag::Test(cond, a, b)
    }
}

/// A 32-bit value that generated code will compute, or a known constant.
#[derive(Clone, Copy)]
pub enum Sym<'b> {
    /// Known while recording.
    Imm(u32),
    /// Computed by the numbered operation.
    #[doc(hidden)]
    Val(&'b Builder, u32),
}

impl<'b> Sym<'b> {
    fn arg(self) -> Arg {
        match self {
            Self::Imm(n) => Arg::Imm(n),
            Self::Val(_, id) => Arg::Val(id),
        }
    }

    /// The constant, if this is one.
    #[must_use]
    pub fn known(self) -> Option<u32> {
        match self {
            Self::Imm(n) => Some(n),
            Self::Val(..) => None,
        }
    }

    fn builder(self, other: Self) -> Option<&'b Builder> {
        match (self, other) {
            (Self::Val(b, _), _) | (_, Self::Val(b, _)) => Some(b),
            _ => None,
        }
    }

    fn bin(self, op: Bin, rhs: Self, now: impl FnOnce(u32, u32) -> u32) -> Self {
        match (self, rhs) {
            (Self::Imm(a), Self::Imm(b)) => Self::Imm(now(a, b)),
            (a, b) => match a.builder(b) {
                Some(builder) => builder.bin(op, a, b),
                None => unreachable!("one operand is computed"),
            },
        }
    }

    fn test(self, cond: Cond, rhs: Self) -> Flag<'b> {
        match (self, rhs) {
            (Self::Imm(a), Self::Imm(b)) => Flag::Known(cond.test(a, b)),
            (a, b) => match a.builder(b) {
                Some(builder) => builder.test(cond, a, b),
                None => unreachable!("one operand is computed"),
            },
        }
    }
}

/// A condition that generated code will test, or a known one.
#[derive(Clone, Copy)]
pub enum Flag<'b> {
    /// Known while recording.
    Known(bool),
    /// Decided by a comparison.
    #[doc(hidden)]
    #[allow(private_interfaces, reason = "only this crate makes or reads it")]
    Test(Cond, Sym<'b>, Sym<'b>),
}

impl From<bool> for Flag<'_> {
    fn from(bit: bool) -> Self {
        Self::Known(bit)
    }
}

impl Not for Flag<'_> {
    type Output = Self;

    fn not(self) -> Self {
        match self {
            Self::Known(bit) => Self::Known(!bit),
            Self::Test(cond, a, b) => Self::Test(cond.negate(), a, b),
        }
    }
}

impl BitAnd for Sym<'_> {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self {
        self.bin(Bin::And, rhs, |a, b| a & b)
    }
}

impl BitOr for Sym<'_> {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        self.bin(Bin::Or, rhs, |a, b| a | b)
    }
}

impl BitXor for Sym<'_> {
    type Output = Self;
    fn bitxor(self, rhs: Self) -> Self {
        self.bin(Bin::Xor, rhs, |a, b| a ^ b)
    }
}

impl<'b> Word for Sym<'b> {
    type Bits = u32;
    type Flag = Flag<'b>;

    fn constant(value: u32) -> Self {
        Self::Imm(value)
    }
    fn wrapping_add(self, rhs: Self) -> Self {
        self.bin(Bin::Add, rhs, u32::wrapping_add)
    }
    fn wrapping_sub(self, rhs: Self) -> Self {
        self.bin(Bin::Sub, rhs, u32::wrapping_sub)
    }
    fn wrapping_shl(self, count: u32) -> Self {
        self.shl(Self::Imm(count))
    }
    fn rotate_left(self, count: u32) -> Self {
        let count = count & 31;
        if count == 0 {
            return self;
        }
        self.shl(Self::Imm(count)) | self.shr(Self::Imm(32 - count))
    }
    fn is_zero(&self) -> Self::Flag {
        self.equals(Self::Imm(0))
    }
    fn high_bit(&self) -> Self::Flag {
        self.less_signed(Self::Imm(0))
    }
    fn carry_out(&self, rhs: &Self, mask: u32) -> Self::Flag {
        let mask = Self::Imm(mask);
        mask.wrapping_sub(*rhs & mask).less_unsigned(*self & mask)
    }
    fn add_with_carry(
        self,
        rhs: Self,
        carry: Self::Flag,
        mask: u32,
    ) -> (Self, Self::Flag, Self::Flag) {
        let carries = |a: Self, b: Self, mask: u32| {
            // Two additions, of which at most one carries.
            let first = a.carry_out(&b, mask);
            let second = a.wrapping_add(b).carry_out(&Self::from_flag(carry), mask);
            !(Self::from_flag(first) | Self::from_flag(second)).is_zero()
        };
        let value = self.wrapping_add(rhs).wrapping_add(Self::from_flag(carry));
        (
            value,
            carries(self, rhs, mask),
            carries(self, rhs, u32::MAX),
        )
    }
    fn sub_with_borrow(
        self,
        rhs: Self,
        borrow: Self::Flag,
        mask: u32,
    ) -> (Self, Self::Flag, Self::Flag) {
        let bit = Self::from_flag(borrow);
        let borrows = |mask: u32| {
            let (a, b) = (self & Self::Imm(mask), rhs & Self::Imm(mask));
            let first = Self::from_flag(a.less_unsigned(b));
            let second = Self::from_flag(a.wrapping_sub(b).less_unsigned(bit));
            !(first | second).is_zero()
        };
        (
            self.wrapping_sub(rhs).wrapping_sub(bit),
            borrows(mask),
            borrows(u32::MAX),
        )
    }
    fn overflowing_signed_add(self, rhs: Self) -> (Self, Self::Flag) {
        let sum = self.wrapping_add(rhs);
        (sum, ((self ^ sum) & (rhs ^ sum)).high_bit())
    }
    fn overflowing_signed_sub(self, rhs: Self) -> (Self, Self::Flag) {
        let diff = self.wrapping_sub(rhs);
        (diff, ((self ^ rhs) & (self ^ diff)).high_bit())
    }
}

impl<'b> Int for Sym<'b> {
    fn shl(self, count: Self) -> Self {
        self.bin(Bin::Shl, count, <u32 as Int>::shl)
    }
    fn shr(self, count: Self) -> Self {
        self.bin(Bin::Shr, count, <u32 as Int>::shr)
    }
    fn sar(self, count: Self) -> Self {
        self.bin(Bin::Sar, count, <u32 as Int>::sar)
    }
    fn not(self) -> Self {
        self ^ Self::Imm(u32::MAX)
    }
    fn equals(self, rhs: Self) -> Flag<'b> {
        self.test(Cond::Eq, rhs)
    }
    fn less_signed(self, rhs: Self) -> Flag<'b> {
        self.test(Cond::LtSigned, rhs)
    }
    fn less_unsigned(self, rhs: Self) -> Flag<'b> {
        self.test(Cond::LtUnsigned, rhs)
    }
    fn from_flag(flag: Flag<'b>) -> Self {
        match flag {
            Flag::Known(bit) => Self::Imm(u32::from(bit)),
            Flag::Test(cond, a, b) => match a.builder(b) {
                Some(builder) => builder.push(Op::Test(cond, a.arg(), b.arg())),
                None => unreachable!("a known test is folded"),
            },
        }
    }
    fn select(flag: Flag<'b>, yes: Self, no: Self) -> Self {
        match flag {
            Flag::Known(bit) => {
                if bit {
                    yes
                } else {
                    no
                }
            }
            Flag::Test(cond, a, b) => match a.builder(b) {
                Some(builder) => {
                    builder.push(Op::Select(cond, a.arg(), b.arg(), yes.arg(), no.arg()))
                }
                None => unreachable!("a known test is folded"),
            },
        }
    }
    fn multiply(self, rhs: Self, signed: bool) -> (Self, Self) {
        let high = if signed {
            Bin::MulHighSigned
        } else {
            Bin::MulHighUnsigned
        };
        (
            self.bin(Bin::Mul, rhs, u32::wrapping_mul),
            self.bin(high, rhs, |a, b| a.multiply(b, signed).1),
        )
    }
    fn divide(self, rhs: Self, signed: bool) -> (Self, Self) {
        let op = if signed {
            Bin::DivSigned
        } else {
            Bin::DivUnsigned
        };
        let quotient = self.bin(op, rhs, |a, b| a.divide(b, signed).0);
        let product = quotient.bin(Bin::Mul, rhs, u32::wrapping_mul);
        (quotient, self.wrapping_sub(product))
    }
}
