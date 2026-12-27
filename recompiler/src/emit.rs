//! One forward pass from operations to instructions, for every host.
//!
//! Every value lives in one register from its definition to its last use, or
//! on the stack if they run out. The rare way through an operation (a missed
//! region, an exit) goes after the block, so that the usual way falls through.

use crate::compiler::{INTERPRET, LAST_CLOCK, describe};
use crate::host::Asm;
use crate::ir::{Access, Arg, Bin, Block, Cond, Leave, Line, Op, Retry};
use crate::{FloatMode, FloatOp, Layout, Region, Width};
use std::ops::Range;

/// A host register, numbered as the host does. Those for floating point
/// follow from 32.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct R(pub u8);

impl R {
    pub(crate) fn is_float(self) -> bool {
        self.0 >= 32
    }
}

/// Where an instruction finds a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Operand {
    Reg(R),
    Imm(u32),
}

/// Where an exit finds a value.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Place {
    Known(u32),
    Held(R),
    /// Index of a word on the stack.
    Spilled(u32),
}

/// A branch to bind later.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Label(pub u32);

/// What generated code calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Function {
    Load,
    Store,
    Call,
    Divide { signed: bool },
    MulAdd { flush: bool },
}

/// A branch to patch once its target, a guest address, is compiled.
pub(crate) type Site = (u32, u32);

/// The instructions of one host. Positions are in bytes from the start of the
/// code memory. An instruction can write a register that it also reads.
///
/// Operations may use [`Self::SCRATCH`] freely, except where noted. Nothing
/// but `compare`, `spend` and what follows them depends on flags.
///
/// Those that copy, load or store whole words take both kinds of register, and
/// `float` takes the kind that the operation says. The others are for general
/// ones.
pub(crate) trait Assembler: Sized {
    /// Free between operations. The first takes the result of a call, and the
    /// others its arguments after the runtime.
    const SCRATCH: [R; 4];
    /// Values live here. Calls destroy these.
    const VOLATILE: &'static [R];
    /// Values live here too. Calls keep these.
    const PRESERVED: &'static [R];
    /// For floating point. Calls destroy these. At least eight, for one
    /// operation can read as many.
    const FLOATS: &'static [R];
    /// Words on the stack.
    const STACK: u32;
    /// Whether [`Self::bin`] can divide. Otherwise [`Function::Divide`] does.
    const DIVIDES: bool;
    /// Whether [`Self::float`] can round `a * b + c` to the nearest.
    const FUSES: bool;
    /// Bytes of a [`Site`].
    const SITE: u32;

    /// Writes to `buffer`, which is empty, and gives it back in the end.
    fn new(origin: u32, buffer: Vec<u8>) -> Self;
    fn here(&self) -> u32;
    fn finish(self) -> Vec<u8>;

    /// The way in and out of generated code. Returns where to leave.
    fn trampoline(&mut self) -> u32;
    /// What to write at which position to make a site jump to `to`.
    fn link(site: u32, to: u32) -> (u32, [u8; 4]);

    fn set(&mut self, d: R, n: u32);
    fn copy(&mut self, d: R, from: R);
    fn read_stack(&mut self, d: R, word: u32);
    fn write_stack(&mut self, word: u32, from: R);
    /// Guest registers.
    fn read_slot(&mut self, d: R, slot: u16);
    fn write_slot(&mut self, slot: u16, value: Operand);
    /// Can use the second and third scratch register.
    fn write_slots(&mut self, writes: &[(u8, Place)]) {
        for &(slot, place) in writes {
            let value = match place {
                Place::Known(n) => Operand::Imm(n),
                Place::Held(r) => Operand::Reg(r),
                Place::Spilled(word) => {
                    self.read_stack(Self::SCRATCH[1], word);
                    Operand::Reg(Self::SCRATCH[1])
                }
            };
            self.write_slot(slot.into(), value);
        }
    }

    fn bin(&mut self, bin: Bin, d: R, a: Operand, b: Operand);
    /// 1 or 0.
    fn test(&mut self, cond: Cond, d: R, a: Operand, b: Operand);
    fn select(&mut self, cond: Cond, d: R, compare: [Operand; 2], choose: [Operand; 2]);
    fn branch_if(&mut self, cond: Cond, a: Operand, b: Operand) -> Label;
    /// Copy the low bytes and fill the rest.
    fn extend(&mut self, d: R, from: R, width: Width, signed: bool);

    /// Expects the host to be in this mode.
    fn float(&mut self, op: FloatOp, mode: FloatMode, d: R, args: &[Operand]);
    /// The sum of products in double precision. Needs the mode too.
    fn dot(&mut self, d: R, terms: &[[Operand; 2]]);
    /// Branch if the host is not in a mode, by [`FloatMode::number`].
    fn expect_mode(&mut self, number: u32) -> Label;
    fn enter_mode(&mut self, number: u32);

    /// Branch if `address` is outside the region or has any of the bits `low`.
    /// Otherwise leave the offset within it in the second scratch register.
    fn enter_region(&mut self, region: &Region, address: R, width: Width, low: u32) -> Label;
    /// Branch if a register has any of these bits, below 16.
    fn branch_if_any(&mut self, r: R, bits: u32) -> Label;
    /// Branch if the offset in the second scratch register is close to code.
    /// Keeps the first, second and fourth.
    fn avoid_code(&mut self) -> Label;
    /// At the offset in the second scratch register.
    fn load(&mut self, d: R, region: usize, width: Width, signed: bool);
    /// As `load`.
    fn store(&mut self, value: Operand, region: usize, width: Width);

    /// Keeps the clock where a [`crate::Clock`] finds it. [`Function::Store`]
    /// answers as [`CodeMap::changed`] does.
    fn call(&mut self, function: Function);

    fn bind(&mut self, label: Label);
    fn jump(&mut self, to: u32);
    /// Take from the budget. Branch if that ends it. Keeps every register.
    fn spend(&mut self, cycles: u32) -> Label;
    /// Take from the budget, or give back. Keeps every register.
    fn charge(&mut self, cycles: i32);
    /// Jump to the block for the guest address in the first scratch register.
    /// Branch if it is not in the table, and keep that register.
    fn jump_to_target(&mut self) -> Label;
}

const VOLATILE: &[R] = Asm::VOLATILE;
const PRESERVED: &[R] = Asm::PRESERVED;
const FLOATS: &[R] = Asm::FLOATS;
const RESULT: R = Asm::SCRATCH[0];
const ARGS: [R; 3] = [Asm::SCRATCH[1], Asm::SCRATCH[2], Asm::SCRATCH[3]];
// The stack holds volatile registers during calls, then spilled values.
const SPILLS: u32 = (VOLATILE.len() + FLOATS.len()) as u32;

// Every branch within a block reaches this far, in bytes. ARM64 has the
// shortest.
const LONGEST: u32 = 1 << 20;

struct Exit {
    at: Label,
    leave: u32,
    target: Place,
    // Where these are in the list of all exits.
    writes: Range<usize>,
}

struct Miss {
    at: [Option<Label>; 2],
    back: u32,
    access: Access,
    address: Place,
    kind: MissKind,
    live: Set,
    // Where to go if the core has to do it, and what to write back.
    retry: Option<(Retry, Range<usize>)>,
    // What the code after `back` expects, by number.
    mode: Option<u32>,
}

/// Leaves the usual way to change how the host computes.
struct Switch {
    at: Label,
    back: u32,
    mode: u32,
}

/// A line that the guest's instruction cache did not hold.
struct Absent {
    at: Label,
    back: u32,
    slot: u16,
    holds: u32,
    cycles: u8,
}

/// Which registers an operation needs a value in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    General,
    Float,
    Any,
}

/// Small numbers, such as those of registers. Collecting them for every
/// operation must not allocate.
#[derive(Clone, Copy, Default)]
struct Set(u64);

impl Set {
    fn insert(&mut self, n: usize) {
        self.0 |= 1 << n;
    }

    fn contains(self, n: usize) -> bool {
        self.0 & 1 << n != 0
    }

    fn iter(self) -> impl Iterator<Item = usize> {
        (0..64).filter(move |&n| self.contains(n))
    }
}

// The host as Rust expects it.
const USUAL: u32 = 0;

/// A register that calls destroy, and the word on the stack that keeps it.
fn volatile(n: usize) -> R {
    VOLATILE
        .get(n)
        .copied()
        .unwrap_or_else(|| FLOATS[n - VOLATILE.len()])
}

enum MissKind {
    Load { d: R, signed: bool },
    Store { value: Place },
}

/// The result of an operation.
#[derive(Clone, Copy, Default)]
struct Value {
    // Index of the last operation to read it, or 0 for none.
    last: u32,
    // Better kept where calls preserve it, because one interrupts it.
    crosses: bool,
    // Starts in a register for floating point.
    float: bool,
    held: Option<R>,
    spilled: Option<u32>,
}

/// Memory to use again for the next block.
#[derive(Default)]
pub(crate) struct Buffers {
    /// The code of the block.
    pub code: Vec<u8>,
    /// Its branches to others.
    pub sites: Vec<Site>,
    values: Vec<Value>,
    // How many calls there are before each operation.
    calls: Vec<u32>,
    free_spills: Vec<u32>,
    exits: Vec<Exit>,
    writes: Vec<(u8, Place)>,
    misses: Vec<Miss>,
    switches: Vec<Switch>,
    absent: Vec<Absent>,
}

impl Buffers {
    fn clear(&mut self) {
        self.code.clear();
        self.sites.clear();
        self.values.clear();
        self.calls.clear();
        self.free_spills.clear();
        self.exits.clear();
        self.writes.clear();
        self.misses.clear();
        self.switches.clear();
        self.absent.clear();
    }
}

struct Emit<'a> {
    a: Asm,
    block: &'a Block,
    layout: &'a Layout,
    b: &'a mut Buffers,
    owner: [Option<u32>; 64],
    spills: u32,
    // The mode that the host is in, by number, if we know.
    mode: Option<u32>,
    first_site: u32,
    leave: u32,
}

/// `origin` is where the block will be placed, `leave` returns to Rust.
/// `None` if it needs more stack than we have, or longer branches.
pub(crate) fn block(
    block: &Block,
    layout: &Layout,
    first_site: u32,
    origin: u32,
    leave: u32,
    buffers: &mut Buffers,
) -> Option<()> {
    buffers.clear();
    lifetimes(block, buffers);
    floats(block, &mut buffers.values);
    let mut e = Emit {
        a: Asm::new(origin, std::mem::take(&mut buffers.code)),
        block,
        layout,
        b: buffers,
        owner: [None; 64],
        spills: 0,
        mode: None,
        first_site,
        leave,
    };
    for i in 0..block.ops.len() as u32 {
        e.op(i)?;
    }
    let writes = std::mem::take(&mut e.b.writes);
    let exits = std::mem::take(&mut e.b.exits);
    for exit in &exits {
        e.a.bind(exit.at);
        e.exit(exit.leave, exit.target, &writes[exit.writes.clone()]);
    }
    let misses = std::mem::take(&mut e.b.misses);
    for miss in &misses {
        e.miss(miss, &writes);
    }
    (e.b.writes, e.b.exits, e.b.misses) = (writes, exits, misses);
    let switches = std::mem::take(&mut e.b.switches);
    for switch in &switches {
        e.a.bind(switch.at);
        e.a.enter_mode(switch.mode);
        e.a.jump(switch.back);
    }
    e.b.switches = switches;
    let absent = std::mem::take(&mut e.b.absent);
    for line in &absent {
        e.a.bind(line.at);
        e.a.write_slot(line.slot, Operand::Imm(line.holds));
        e.a.charge(line.cycles.into());
        e.a.jump(line.back);
    }
    e.b.absent = absent;
    let length = e.a.here() - origin;
    e.b.code = e.a.finish();
    (length <= LONGEST).then_some(())
}

fn lifetimes(block: &Block, buffers: &mut Buffers) {
    let count = block.ops.len();
    let Buffers { values, calls, .. } = buffers;
    values.resize(count, Value::default());
    for (i, op) in block.ops.iter().enumerate().rev() {
        if op.is_pure() && values[i].last == 0 {
            continue;
        }
        let mut read = |arg: Arg| {
            if let Arg::Val(id) = arg {
                let last = &mut values[id as usize].last;
                *last = (*last).max(i as u32);
            }
        };
        op.args().into_iter().flatten().for_each(&mut read);
        if let Some(leave) = op.leave() {
            let leave = &block.leaves[leave as usize];
            read(leave.target);
            block
                .writes(leave)
                .iter()
                .for_each(|&(_, value)| read(value));
        }
        if let Op::Dot(_, terms) = op {
            block.dots[*terms as usize]
                .iter()
                .flatten()
                .for_each(|&arg| read(arg));
        }
    }
    calls.push(0);
    for (i, op) in block.ops.iter().enumerate() {
        calls.push(calls[i] + u32::from(calls_out(op)));
    }
    for (i, value) in values.iter_mut().enumerate() {
        let last = value.last as usize;
        value.crosses = last > i && calls[last] > calls[i + 1];
    }
}

fn fuses_in_rust(op: FloatOp, mode: FloatMode) -> bool {
    op == FloatOp::MulAdd && !mode.toward_zero && !Asm::FUSES
}

// Results that are numbers, and whole words on their way to become operands.
fn floats(block: &Block, values: &mut [Value]) {
    let want = |values: &mut [Value], arg: Arg| {
        if let Arg::Val(id) = arg {
            values[id as usize].float |= match block.ops[id as usize] {
                Op::Get(_) => true,
                Op::Load(access, ..) => access.width == Width::Word,
                _ => false,
            };
        }
    };
    for (i, op) in block.ops.iter().enumerate() {
        match op {
            Op::Float(op, _, args) => {
                values[i].float = op.makes_float();
                if op.takes_float() {
                    for &arg in &args[..op.operands()] {
                        want(values, arg);
                    }
                }
            }
            Op::Dot(_, terms) => {
                values[i].float = true;
                for &arg in block.dots[*terms as usize].iter().flatten() {
                    want(values, arg);
                }
            }
            _ => {}
        }
    }
}

fn calls_out(op: &Op) -> bool {
    match op {
        Op::Call { .. } => true,
        Op::Float(op, mode, _) => fuses_in_rust(*op, *mode),
        Op::Bin(Bin::DivSigned | Bin::DivUnsigned, ..) => !Asm::DIVIDES,
        Op::Load(access, ..) | Op::Store(access, ..) => access.region.is_none(),
        _ => false,
    }
}

impl Emit<'_> {
    // --- Registers ---

    fn alloc(&mut self, id: u32, pinned: Set) -> Option<R> {
        self.alloc_as(id, self.b.values[id as usize].float, pinned)
    }

    fn alloc_as(&mut self, id: u32, float: bool, pinned: Set) -> Option<R> {
        let (first, second): (&[R], &[R]) = if float {
            (FLOATS, &[])
        } else if self.b.values[id as usize].crosses {
            (PRESERVED, VOLATILE)
        } else {
            (VOLATILE, PRESERVED)
        };
        let free = first
            .iter()
            .chain(second)
            .copied()
            .find(|r| self.owner[usize::from(r.0)].is_none());
        let register = match free {
            Some(r) => r,
            None => self.evict(float, pinned)?,
        };
        self.owner[usize::from(register.0)] = Some(id);
        self.b.values[id as usize].held = Some(register);
        Some(register)
    }

    // Give up the register whose value lasts longest.
    fn evict(&mut self, float: bool, pinned: Set) -> Option<R> {
        let (register, id) = VOLATILE
            .iter()
            .chain(PRESERVED)
            .chain(FLOATS)
            .filter(|r| r.is_float() == float && !pinned.contains(r.0.into()))
            .filter_map(|&r| self.owner[usize::from(r.0)].map(|id| (r, id)))
            .max_by_key(|&(_, id)| self.b.values[id as usize].last)?;
        if self.b.values[id as usize].spilled.is_none() {
            let word = self.b.free_spills.pop().or_else(|| {
                let word = SPILLS + self.spills;
                self.spills += 1;
                (word < Asm::STACK).then_some(word)
            })?;
            self.b.values[id as usize].spilled = Some(word);
            self.a.write_stack(word, register);
        }
        self.owner[usize::from(register.0)] = None;
        self.b.values[id as usize].held = None;
        Some(register)
    }

    fn read(&mut self, arg: Arg, pinned: &mut Set) -> Option<Operand> {
        self.read_as(arg, Kind::General, pinned)
    }

    // Bring an operand back from the stack if it went there, and move it to
    // the other kind of register if it has to be there.
    fn read_as(&mut self, arg: Arg, kind: Kind, pinned: &mut Set) -> Option<Operand> {
        let id = match arg {
            Arg::Imm(n) => return Some(Operand::Imm(n)),
            Arg::Val(id) => id,
        };
        let register = match self.b.values[id as usize].held {
            Some(from) if kind == Kind::Any || from.is_float() == (kind == Kind::Float) => from,
            Some(from) => {
                let register = self.alloc_as(id, kind == Kind::Float, *pinned)?;
                self.a.copy(register, from);
                self.owner[usize::from(from.0)] = None;
                register
            }
            None => {
                let word = self.b.values[id as usize].spilled?;
                let register = self.alloc_as(id, kind == Kind::Float, *pinned)?;
                self.a.read_stack(register, word);
                register
            }
        };
        pinned.insert(register.0.into());
        Some(Operand::Reg(register))
    }

    fn place(&self, arg: Arg) -> Option<Place> {
        Some(match arg {
            Arg::Imm(n) => Place::Known(n),
            Arg::Val(id) => match self.b.values[id as usize].held {
                Some(register) => Place::Held(register),
                None => Place::Spilled(self.b.values[id as usize].spilled?),
            },
        })
    }

    fn fetch(&mut self, d: R, place: Place) {
        match place {
            Place::Known(n) => self.a.set(d, n),
            Place::Held(register) => self.a.copy(d, register),
            Place::Spilled(word) => self.a.read_stack(d, word),
        }
    }

    // Free what operation `i` was the last to read.
    fn release(&mut self, i: u32) {
        let block = self.block;
        let op = block.ops[i as usize];
        for arg in op.args().into_iter().flatten() {
            self.release_arg(i, arg);
        }
        if let Op::Dot(_, terms) = op {
            for &arg in block.dots[terms as usize].iter().flatten() {
                self.release_arg(i, arg);
            }
        }
    }

    fn release_leave(&mut self, i: u32, leave: u32) {
        let block = self.block;
        let leave = &block.leaves[leave as usize];
        self.release_arg(i, leave.target);
        for &(_, value) in block.writes(leave) {
            self.release_arg(i, value);
        }
    }

    fn release_arg(&mut self, i: u32, arg: Arg) {
        if let Arg::Val(id) = arg
            && self.b.values[id as usize].last == i
        {
            if let Some(register) = self.b.values[id as usize].held.take() {
                self.owner[usize::from(register.0)] = None;
            }
            self.b
                .free_spills
                .extend(self.b.values[id as usize].spilled.take());
        }
    }

    // Volatile registers that a call at `i` must not lose, by their word on
    // the stack. With `retry`, that includes what `i` is the last to need.
    fn live(&self, i: u32, except: Option<R>, retry: bool) -> Set {
        let lost = |r: &R| {
            Some(*r) != except
                && self.owner[usize::from(r.0)]
                    .is_some_and(|id| self.b.values[id as usize].last + u32::from(retry) > i)
        };
        let mut live = Set::default();
        for n in (0..SPILLS as usize).filter(|&n| lost(&volatile(n))) {
            live.insert(n);
        }
        live
    }

    // --- Operations ---

    fn op(&mut self, i: u32) -> Option<()> {
        let op = self.block.ops[i as usize];
        if op.is_pure() && self.b.values[i as usize].last == 0 {
            return Some(());
        }
        if let Op::Load(access, ..) | Op::Store(access, ..) = op
            && access.clock > LAST_CLOCK
        {
            return None;
        }
        let mut pins = Set::default();
        match op {
            Op::Get(slot) => {
                let d = self.alloc(i, Set::default())?;
                self.a.read_slot(d, slot.into());
            }
            Op::Put(slot, value) => {
                let value = self.read_as(value, Kind::Any, &mut pins)?;
                self.a.write_slot(slot.into(), value);
                self.release(i);
            }
            Op::Fetch(fetch) => self.fetch_line(fetch),
            Op::Bin(Bin::DivSigned | Bin::DivUnsigned, a, b) if !Asm::DIVIDES => {
                let signed = matches!(op, Op::Bin(Bin::DivSigned, ..));
                let args = [self.place(a)?, self.place(b)?];
                self.call(i, Function::Divide { signed }, &args)?;
                self.result(i, None)?;
            }
            Op::Bin(bin, a, b) => {
                let a = self.read(a, &mut pins)?;
                let b = self.read(b, &mut pins)?;
                self.release(i);
                let d = self.alloc(i, pins)?;
                self.a.bin(bin, d, a, b);
            }
            Op::Test(cond, a, b) => {
                let a = self.read(a, &mut pins)?;
                let b = self.read(b, &mut pins)?;
                self.release(i);
                let d = self.alloc(i, pins)?;
                self.a.test(cond, d, a, b);
            }
            Op::Select(cond, a, b, yes, no) => {
                let compare = [self.read(a, &mut pins)?, self.read(b, &mut pins)?];
                let choose = [self.read(yes, &mut pins)?, self.read(no, &mut pins)?];
                self.release(i);
                let d = self.alloc(i, pins)?;
                self.a.select(cond, d, compare, choose);
            }
            Op::Float(op, mode, args) => self.float(i, op, mode, &args[..op.operands()])?,
            Op::Dot(mode, terms) => self.dot(i, mode, terms)?,
            Op::Load(access, address, signed) => self.load(i, access, address, signed)?,
            Op::Store(access, address, value) => self.store(i, access, address, value)?,
            Op::Call { id, arg, clock } => {
                let args = [Place::Known(id), Place::Known(clock), self.place(arg)?];
                self.call(i, Function::Call, &args)?;
                self.result(i, None)?;
            }
            Op::ExitIf(cond, a, b, leave) => {
                let a = self.read(a, &mut pins)?;
                let b = self.read(b, &mut pins)?;
                let at = self.a.branch_if(cond, a, b);
                let (target, writes) = self.places(leave)?;
                self.b.exits.push(Exit {
                    at,
                    leave,
                    target,
                    writes,
                });
                self.release(i);
                self.release_leave(i, leave);
            }
            Op::Exit(leave) => {
                let (target, writes) = self.places(leave)?;
                let all = std::mem::take(&mut self.b.writes);
                self.exit(leave, target, &all[writes]);
                self.b.writes = all;
            }
        }
        Some(())
    }

    fn fetch_line(&mut self, fetch: Line) {
        let Line {
            line,
            tag,
            word,
            cycles,
        } = fetch;
        let slot = self.layout.slots as u16 + line;
        let held = ARGS[2];
        self.a.read_slot(held, slot);
        let held = Operand::Reg(held);
        let at = if word == 0 {
            self.a.branch_if(Cond::Ne, held, Operand::Imm(tag))
        } else {
            // Any of the words up to this one can be the first that is there.
            let first = Operand::Imm(tag.wrapping_neg());
            self.a.bin(Bin::Add, ARGS[2], held, first);
            let beyond = Operand::Imm(u32::from(word) + 1);
            self.a.branch_if(Cond::GeUnsigned, held, beyond)
        };
        self.b.absent.push(Absent {
            at,
            back: self.a.here(),
            slot,
            holds: tag + u32::from(word),
            cycles,
        });
    }

    // --- Floating point ---

    fn float(&mut self, i: u32, op: FloatOp, mode: FloatMode, args: &[Arg]) -> Option<()> {
        if fuses_in_rust(op, mode) {
            let args = args
                .iter()
                .map(|&arg| self.place(arg))
                .collect::<Option<Vec<_>>>()?;
            self.call(i, Function::MulAdd { flush: mode.flush }, &args)?;
            return self.result(i, None);
        }
        if op.has_mode() {
            self.switch(mode.number());
        }
        let kind = if op.takes_float() {
            Kind::Float
        } else {
            Kind::General
        };
        let mut pins = Set::default();
        let args = args
            .iter()
            .map(|&arg| self.read_as(arg, kind, &mut pins))
            .collect::<Option<Vec<_>>>()?;
        self.release(i);
        let d = self.alloc(i, pins)?;
        self.a.float(op, mode, d, &args);
        Some(())
    }

    fn dot(&mut self, i: u32, mode: FloatMode, terms: u32) -> Option<()> {
        self.switch(mode.number());
        let block = self.block;
        let mut pins = Set::default();
        let terms = block.dots[terms as usize]
            .iter()
            .map(|&[a, b]| {
                let a = self.read_as(a, Kind::Float, &mut pins)?;
                Some([a, self.read_as(b, Kind::Float, &mut pins)?])
            })
            .collect::<Option<Vec<_>>>()?;
        self.release(i);
        let d = self.alloc(i, pins)?;
        self.a.dot(d, &terms);
        Some(())
    }

    // The mode stays until something needs another, or calls Rust.
    fn switch(&mut self, mode: u32) {
        match self.mode.replace(mode) {
            Some(now) if now == mode => {}
            Some(_) => self.a.enter_mode(mode),
            None => {
                let at = self.a.expect_mode(mode);
                let back = self.a.here();
                self.b.switches.push(Switch { at, back, mode });
            }
        }
    }

    // --- Memory ---

    // The region an access should hit, unless a known address says otherwise.
    fn expected(&self, access: Access, address: Arg) -> Option<(usize, Region)> {
        let index = usize::from(access.region?);
        let region = *self.layout.regions.get(index)?;
        match address {
            Arg::Imm(n) if !region.contains(n) => None,
            _ => Some((index, region)),
        }
    }

    // Leave the offset within the region in the second scratch register.
    fn offset(&mut self, region: &Region, address: Operand, access: &Access) -> Option<Label> {
        let width = access.width;
        match address {
            Operand::Imm(n) => {
                let mask = (region.size - 1) & !(width.bytes() - 1);
                self.a.set(ARGS[0], n & mask);
                None
            }
            Operand::Reg(address) => {
                Some(
                    self.a
                        .enter_region(region, address, width, unwanted(access)),
                )
            }
        }
    }

    // What to do if the core has to repeat an access.
    fn retry(&mut self, access: &Access) -> Option<Option<(Retry, Range<usize>)>> {
        Some(match access.retry {
            Some(retry) => Some((retry, self.places(retry.leave)?.1)),
            None => None,
        })
    }

    fn release_retry(&mut self, i: u32, access: &Access) {
        if let Some(retry) = access.retry {
            self.release_leave(i, retry.leave);
        }
    }

    fn charge(&mut self, access: &Access, region: usize) {
        if let Some(cycles) = access.extra.map(|extra| extra[region]).filter(|&n| n != 0) {
            self.a.charge(cycles.into());
        }
    }

    fn load(&mut self, i: u32, access: Access, address: Arg, signed: bool) -> Option<()> {
        let Some((index, region)) = self.expected(access, address) else {
            let args = [self.place(address)?, Place::Known(describe(&access))];
            self.call(i, Function::Load, &args)?;
            self.release_retry(i, &access);
            return self.result(i, Some((access.width, signed)));
        };
        let mut pins = Set::default();
        let address = self.read(address, &mut pins)?;
        let retry = self.retry(&access)?;
        self.release(i);
        let unused = self.b.values[i as usize].last == 0;
        let d = if unused { RESULT } else { self.alloc(i, pins)? };
        let miss = self.offset(&region, address, &access);
        self.a.load(d, index, access.width, signed);
        self.charge(&access, index);
        if let Some(miss) = miss {
            self.b.misses.push(Miss {
                at: [Some(miss), None],
                back: self.a.here(),
                access,
                address: settled(address),
                kind: MissKind::Load { d, signed },
                live: self.live(i, Some(d), false),
                retry,
                mode: self.mode,
            });
        }
        // Not before the result has a register, which can move others to
        // the stack.
        self.release_retry(i, &access);
        Some(())
    }

    fn store(&mut self, i: u32, access: Access, address: Arg, value: Arg) -> Option<()> {
        let Some((index, region)) = self.expected(access, address) else {
            let about = Place::Known(describe(&access));
            let args = [self.place(address)?, about, self.place(value)?];
            self.call(i, Function::Store, &args)?;
            self.release_retry(i, &access);
            return Some(());
        };
        let mut pins = Set::default();
        let address = self.read(address, &mut pins)?;
        let value = self.read_as(value, Kind::Any, &mut pins)?;
        let retry = self.retry(&access)?;
        let outside = self.offset(&region, address, &access);
        let at = [outside, region.holds_code.then(|| self.a.avoid_code())];
        self.a.store(value, index, access.width);
        self.charge(&access, index);
        if at.iter().any(Option::is_some) {
            self.b.misses.push(Miss {
                at,
                back: self.a.here(),
                access,
                address: settled(address),
                kind: MissKind::Store {
                    value: settled(value),
                },
                live: self.live(i, None, retry.is_some()),
                retry,
                mode: self.mode,
            });
        }
        self.release(i);
        self.release_retry(i, &access);
        Some(())
    }

    fn miss(&mut self, miss: &Miss, writes: &[(u8, Place)]) {
        for at in miss.at.into_iter().flatten() {
            self.a.bind(at);
        }
        let missed_again = self.try_other_region(miss);
        for at in missed_again.into_iter().flatten() {
            self.a.bind(at);
        }
        let again = |e: &mut Self| {
            if let Some((retry, range)) = &miss.retry {
                let target = e.block.leaves[retry.leave as usize].target;
                let target = e.place(target).expect("a known address");
                e.exit(retry.leave, target, &writes[range.clone()]);
            }
        };
        let rounds = miss.retry.as_ref().is_some_and(|(retry, _)| retry.rounds);
        if rounds && matches!(miss.kind, MissKind::Load { .. }) {
            return again(self);
        }
        let mut retries = Vec::new();
        if let (low @ 1.., Place::Held(address)) = (unwanted(&miss.access), miss.address) {
            retries.push(self.a.branch_if_any(address, low));
        }
        self.save(miss.live);
        self.fetch(ARGS[0], miss.address);
        self.a.set(ARGS[1], describe(&miss.access));
        match miss.kind {
            MissKind::Load { d, signed } => {
                self.a.call(Function::Load);
                self.a.extend(d, RESULT, miss.access.width, signed);
            }
            MissKind::Store { value } => {
                self.fetch(ARGS[2], value);
                self.a.call(Function::Store);
            }
        }
        self.restore(miss.live);
        if let (MissKind::Store { .. }, Some(_)) = (&miss.kind, &miss.retry) {
            // The answer says which word of code changed.
            let block = self.block;
            for &(start, end) in &block.sources {
                let first = Operand::Imm((start + 1).wrapping_neg());
                self.a.bin(Bin::Add, ARGS[2], Operand::Reg(RESULT), first);
                let size = Operand::Imm(end - start);
                retries.push(
                    self.a
                        .branch_if(Cond::LtUnsigned, Operand::Reg(ARGS[2]), size),
                );
            }
        }
        if let Some(mode) = miss.mode.filter(|&mode| mode != USUAL) {
            self.a.enter_mode(mode);
        }
        self.a.jump(miss.back);
        if !retries.is_empty() {
            for at in retries {
                self.a.bind(at);
            }
            again(self);
        }
    }

    // Returns the branches for when that was no use either.
    fn try_other_region(&mut self, miss: &Miss) -> [Option<Label>; 2] {
        let access = &miss.access;
        let other = access.region.map(|index| usize::from(index ^ 1));
        let (Some(_), Some(index), Place::Held(address)) = (access.extra, other, miss.address)
        else {
            return [None; 2];
        };
        let Some(region) = self.layout.regions.get(index).copied() else {
            return [None; 2];
        };
        let outside = self
            .a
            .enter_region(&region, address, access.width, unwanted(access));
        let mut at = [Some(outside), None];
        match miss.kind {
            MissKind::Load { d, signed } => self.a.load(d, index, access.width, signed),
            MissKind::Store { value } => {
                if region.holds_code {
                    at[1] = Some(self.a.avoid_code());
                }
                let value = match value {
                    Place::Known(n) => Operand::Imm(n),
                    Place::Held(r) => Operand::Reg(r),
                    Place::Spilled(_) => unreachable!("settled values stay in registers"),
                };
                self.a.store(value, index, access.width);
            }
        }
        self.charge(access, index);
        self.a.jump(miss.back);
        at
    }

    // --- Calls ---

    fn save(&mut self, live: Set) {
        for n in live.iter() {
            self.a.write_stack(n as u32, volatile(n));
        }
    }

    fn restore(&mut self, live: Set) {
        for n in live.iter() {
            self.a.read_stack(volatile(n), n as u32);
        }
    }

    // Leaves the answer in `RESULT`.
    fn call(&mut self, i: u32, function: Function, args: &[Place]) -> Option<()> {
        let live = self.live(i, None, false);
        self.save(live);
        for (d, &place) in ARGS.into_iter().zip(args) {
            self.fetch(d, place);
        }
        self.a.call(function);
        if !matches!(function, Function::Divide { .. }) {
            self.mode = Some(USUAL);
        }
        self.restore(live);
        self.release(i);
        Some(())
    }

    fn result(&mut self, i: u32, width: Option<(Width, bool)>) -> Option<()> {
        if self.b.values[i as usize].last != 0 {
            let d = self.alloc(i, Set::default())?;
            let (width, signed) = width.unwrap_or((Width::Word, false));
            self.a.extend(d, RESULT, width, signed);
        }
        Some(())
    }

    // --- Leaving ---

    // Where to go, and what to write back, as a range of `Buffers::writes`.
    fn places(&mut self, leave: u32) -> Option<(Place, Range<usize>)> {
        let block = self.block;
        let leave = &block.leaves[leave as usize];
        let start = self.b.writes.len();
        for &(slot, value) in block.writes(leave) {
            let place = self.place(value)?;
            self.b.writes.push((slot, place));
        }
        Some((self.place(leave.target)?, start..self.b.writes.len()))
    }

    // Leaves with the guest address in `RESULT` and the site, or a reason for
    // having none, in the first argument.
    fn exit(&mut self, leave: u32, target: Place, writes: &[(u8, Place)]) {
        let Leave {
            cost, interpret, ..
        } = self.block.leaves[leave as usize];
        self.a.write_slots(writes);
        let known = matches!(target, Place::Known(_));
        if !known {
            self.fetch(RESULT, target);
        }
        let out = self.a.spend(cost);
        let site = if interpret {
            INTERPRET
        } else if let Place::Known(pc) = target {
            // Goes on to the next instruction until it is linked.
            let site = self.a.here();
            self.a.jump(site + Asm::SITE);
            self.b.sites.push((site, pc));
            self.first_site + self.b.sites.len() as u32
        } else {
            let missing = self.a.jump_to_target();
            self.a.bind(missing);
            0
        };
        self.a.bind(out);
        if known {
            self.fetch(RESULT, target);
        }
        self.a.set(ARGS[0], site);
        self.a.jump(self.leave);
    }
}

// Bits that the address must not have for generated code to do the access.
fn unwanted(access: &Access) -> u32 {
    match access.retry {
        Some(Retry { rounds: false, .. }) => access.width.bytes() - 1,
        _ => 0,
    }
}

// Where a value stays that cannot move before the end of the operation.
fn settled(operand: Operand) -> Place {
    match operand {
        Operand::Imm(n) => Place::Known(n),
        Operand::Reg(r) => Place::Held(r),
    }
}
