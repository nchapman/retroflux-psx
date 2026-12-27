//! One forward pass from operations to instructions, for every host.
//!
//! Every value lives in one register from its definition to its last use, or
//! on the stack if they run out. The rare way through an operation (a missed
//! region, an exit) goes after the block, so that the usual way falls through.

use crate::compiler::{INTERPRET, LAST_CLOCK, describe};
use crate::host::Asm;
use crate::ir::{Access, Arg, Bin, Block, Cond, Leave, Op};
use crate::{Layout, Region, Width};

/// A host register, numbered as the host does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct R(pub u8);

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
}

/// A branch to patch once its target, a guest address, is compiled.
pub(crate) type Site = (u32, u32);

/// The instructions of one host. Positions are in bytes from the start of the
/// code memory. An instruction can write a register that it also reads.
///
/// Operations may use [`Self::SCRATCH`] freely, except where noted. Nothing
/// but `compare`, `spend` and what follows them depends on flags.
pub(crate) trait Assembler: Sized {
    /// Free between operations. The first takes the result of a call, and the
    /// others its arguments after the runtime.
    const SCRATCH: [R; 4];
    /// Values live here. Calls destroy these.
    const VOLATILE: &'static [R];
    /// Values live here too. Calls keep these.
    const PRESERVED: &'static [R];
    /// Words on the stack.
    const STACK: u32;
    /// Whether [`Self::bin`] can divide. Otherwise [`Function::Divide`] does.
    const DIVIDES: bool;
    /// Bytes of a [`Site`].
    const SITE: u32;

    fn new(origin: u32) -> Self;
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
    fn read_slot(&mut self, d: R, slot: u8);
    fn write_slot(&mut self, slot: u8, value: Operand);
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
            self.write_slot(slot, value);
        }
    }

    fn bin(&mut self, bin: Bin, d: R, a: Operand, b: Operand);
    /// 1 or 0.
    fn test(&mut self, cond: Cond, d: R, a: Operand, b: Operand);
    fn select(&mut self, cond: Cond, d: R, compare: [Operand; 2], choose: [Operand; 2]);
    fn branch_if(&mut self, cond: Cond, a: Operand, b: Operand) -> Label;
    /// Copy the low bytes and fill the rest.
    fn extend(&mut self, d: R, from: R, width: Width, signed: bool);

    /// Branch if `address` is outside the region.
    /// Otherwise leave the offset within it in the second scratch register.
    fn enter_region(&mut self, region: &Region, address: R, width: Width) -> Label;
    /// Branch if the offset in the second scratch register is close to code.
    /// Keeps the first, second and fourth.
    fn avoid_code(&mut self) -> Label;
    /// At the offset in the second scratch register.
    fn load(&mut self, d: R, region: usize, width: Width, signed: bool);
    /// As `load`.
    fn store(&mut self, value: Operand, region: usize, width: Width);

    /// Keeps the clock where a [`crate::Clock`] finds it.
    fn call(&mut self, function: Function);

    fn bind(&mut self, label: Label);
    fn jump(&mut self, to: u32);
    /// Take from the budget. Branch if that ends it. Keeps every register.
    fn spend(&mut self, cycles: u32) -> Label;
    /// Jump to the block for the guest address in the first scratch register.
    /// Branch if it is not in the table, and keep that register.
    fn jump_to_target(&mut self) -> Label;
}

const VOLATILE: &[R] = Asm::VOLATILE;
const PRESERVED: &[R] = Asm::PRESERVED;
const RESULT: R = Asm::SCRATCH[0];
const ARGS: [R; 3] = [Asm::SCRATCH[1], Asm::SCRATCH[2], Asm::SCRATCH[3]];
// The stack holds volatile registers during calls, then spilled values.
const SPILLS: u32 = VOLATILE.len() as u32;

// Every branch within a block reaches this far, in bytes. ARM64 has the
// shortest.
const LONGEST: u32 = 1 << 20;

struct Exit {
    at: Label,
    leave: u32,
    target: Place,
    writes: Vec<(u8, Place)>,
}

struct Miss {
    at: Vec<Label>,
    back: u32,
    access: Access,
    address: Place,
    kind: MissKind,
    // Positions in `VOLATILE`.
    live: Vec<usize>,
}

enum MissKind {
    Load { d: R, signed: bool },
    Store { value: Place },
}

struct Emit<'a> {
    a: Asm,
    block: &'a Block,
    layout: &'a Layout,
    // Index of the last operation to read each value, or 0 for none.
    last: Vec<u32>,
    // Values that a call interrupts are better kept where it preserves them.
    crosses: Vec<bool>,
    held: Vec<Option<R>>,
    spilled: Vec<Option<u32>>,
    owner: [Option<u32>; 32],
    free_spills: Vec<u32>,
    spills: u32,
    exits: Vec<Exit>,
    misses: Vec<Miss>,
    sites: Vec<Site>,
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
) -> Option<(Vec<u8>, Vec<Site>)> {
    let (last, crosses) = lifetimes(block);
    let count = block.ops.len();
    let mut e = Emit {
        a: Asm::new(origin),
        block,
        layout,
        last,
        crosses,
        held: vec![None; count],
        spilled: vec![None; count],
        owner: [None; 32],
        free_spills: Vec::new(),
        spills: 0,
        exits: Vec::new(),
        misses: Vec::new(),
        sites: Vec::new(),
        first_site,
        leave,
    };
    for i in 0..count as u32 {
        e.op(i)?;
    }
    for exit in std::mem::take(&mut e.exits) {
        e.a.bind(exit.at);
        e.exit(exit.leave, exit.target, &exit.writes);
    }
    for miss in std::mem::take(&mut e.misses) {
        e.miss(&miss);
    }
    (e.a.here() - origin <= LONGEST).then(|| (e.a.finish(), e.sites))
}

fn lifetimes(block: &Block) -> (Vec<u32>, Vec<bool>) {
    let count = block.ops.len();
    let mut last = vec![0; count];
    let mut calls = vec![0u32; count + 1];
    for (i, op) in block.ops.iter().enumerate().rev() {
        if op.is_pure() && last[i] == 0 {
            continue;
        }
        let mut read = |arg: Arg| {
            if let Arg::Val(id) = arg {
                let last = &mut last[id as usize];
                *last = (*last).max(i as u32);
            }
        };
        op.args().into_iter().flatten().for_each(&mut read);
        if let Op::Exit(leave) | Op::ExitIf(.., leave) = op {
            let leave = &block.leaves[*leave as usize];
            read(leave.target);
            leave.writes.iter().for_each(|&(_, value)| read(value));
        }
    }
    for (i, op) in block.ops.iter().enumerate() {
        calls[i + 1] = calls[i] + u32::from(calls_out(op));
    }
    let crosses = (0..count)
        .map(|i| last[i] > i as u32 && calls[last[i] as usize] > calls[i + 1])
        .collect();
    (last, crosses)
}

fn calls_out(op: &Op) -> bool {
    match op {
        Op::Call { .. } => true,
        Op::Bin(Bin::DivSigned | Bin::DivUnsigned, ..) => !Asm::DIVIDES,
        Op::Load(access, ..) | Op::Store(access, ..) => access.region.is_none(),
        _ => false,
    }
}

impl Emit<'_> {
    // --- Registers ---

    fn alloc(&mut self, id: u32, pinned: &[R]) -> Option<R> {
        let (first, second) = if self.crosses[id as usize] {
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
            None => self.evict(pinned)?,
        };
        self.owner[usize::from(register.0)] = Some(id);
        self.held[id as usize] = Some(register);
        Some(register)
    }

    // Give up the register whose value lasts longest.
    fn evict(&mut self, pinned: &[R]) -> Option<R> {
        let (register, id) = VOLATILE
            .iter()
            .chain(PRESERVED)
            .filter(|r| !pinned.contains(r))
            .filter_map(|&r| self.owner[usize::from(r.0)].map(|id| (r, id)))
            .max_by_key(|&(_, id)| self.last[id as usize])?;
        if self.spilled[id as usize].is_none() {
            let word = self.free_spills.pop().or_else(|| {
                let word = SPILLS + self.spills;
                self.spills += 1;
                (word < Asm::STACK).then_some(word)
            })?;
            self.spilled[id as usize] = Some(word);
            self.a.write_stack(word, register);
        }
        self.owner[usize::from(register.0)] = None;
        self.held[id as usize] = None;
        Some(register)
    }

    // Bring an operand back from the stack if it went there.
    fn read(&mut self, arg: Arg, pinned: &mut Vec<R>) -> Option<Operand> {
        let id = match arg {
            Arg::Imm(n) => return Some(Operand::Imm(n)),
            Arg::Val(id) => id,
        };
        let register = match self.held[id as usize] {
            Some(register) => register,
            None => {
                let word = self.spilled[id as usize]?;
                let register = self.alloc(id, pinned)?;
                self.a.read_stack(register, word);
                register
            }
        };
        pinned.push(register);
        Some(Operand::Reg(register))
    }

    fn place(&self, arg: Arg) -> Option<Place> {
        Some(match arg {
            Arg::Imm(n) => Place::Known(n),
            Arg::Val(id) => match self.held[id as usize] {
                Some(register) => Place::Held(register),
                None => Place::Spilled(self.spilled[id as usize]?),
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
        let args = self.block.ops[i as usize].args();
        for arg in args.into_iter().flatten() {
            self.release_arg(i, arg);
        }
    }

    fn release_leave(&mut self, i: u32, leave: u32) {
        let block = self.block;
        let leave = &block.leaves[leave as usize];
        self.release_arg(i, leave.target);
        for &(_, value) in &leave.writes {
            self.release_arg(i, value);
        }
    }

    fn release_arg(&mut self, i: u32, arg: Arg) {
        if let Arg::Val(id) = arg
            && self.last[id as usize] == i
        {
            if let Some(register) = self.held[id as usize].take() {
                self.owner[usize::from(register.0)] = None;
            }
            self.free_spills.extend(self.spilled[id as usize].take());
        }
    }

    // Volatile registers that a call at `i` must not lose.
    fn live(&self, i: u32, except: Option<R>) -> Vec<usize> {
        let lost = |r: &R| {
            Some(*r) != except
                && self.owner[usize::from(r.0)].is_some_and(|id| self.last[id as usize] > i)
        };
        (0..VOLATILE.len())
            .filter(|&n| lost(&VOLATILE[n]))
            .collect()
    }

    // --- Operations ---

    fn op(&mut self, i: u32) -> Option<()> {
        let op = self.block.ops[i as usize];
        if op.is_pure() && self.last[i as usize] == 0 {
            return Some(());
        }
        if let Op::Load(access, ..) | Op::Store(access, ..) = op
            && access.clock > LAST_CLOCK
        {
            return None;
        }
        let mut pins = Vec::with_capacity(4);
        match op {
            Op::Get(slot) => {
                let d = self.alloc(i, &[])?;
                self.a.read_slot(d, slot);
            }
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
                let d = self.alloc(i, &pins)?;
                self.a.bin(bin, d, a, b);
            }
            Op::Test(cond, a, b) => {
                let a = self.read(a, &mut pins)?;
                let b = self.read(b, &mut pins)?;
                self.release(i);
                let d = self.alloc(i, &pins)?;
                self.a.test(cond, d, a, b);
            }
            Op::Select(cond, a, b, yes, no) => {
                let compare = [self.read(a, &mut pins)?, self.read(b, &mut pins)?];
                let choose = [self.read(yes, &mut pins)?, self.read(no, &mut pins)?];
                self.release(i);
                let d = self.alloc(i, &pins)?;
                self.a.select(cond, d, compare, choose);
            }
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
                self.exits.push(Exit {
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
                self.exit(leave, target, &writes);
            }
        }
        Some(())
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
    fn offset(&mut self, region: &Region, address: Operand, width: Width) -> Option<Label> {
        match address {
            Operand::Imm(n) => {
                let mask = (region.size - 1) & !(width.bytes() - 1);
                self.a.set(ARGS[0], n & mask);
                None
            }
            Operand::Reg(address) => Some(self.a.enter_region(region, address, width)),
        }
    }

    fn load(&mut self, i: u32, access: Access, address: Arg, signed: bool) -> Option<()> {
        let Some((index, region)) = self.expected(access, address) else {
            let args = [self.place(address)?, Place::Known(describe(&access))];
            self.call(i, Function::Load, &args)?;
            return self.result(i, Some((access.width, signed)));
        };
        let mut pins = Vec::with_capacity(1);
        let address = self.read(address, &mut pins)?;
        self.release(i);
        let unused = self.last[i as usize] == 0;
        let d = if unused {
            RESULT
        } else {
            self.alloc(i, &pins)?
        };
        let miss = self.offset(&region, address, access.width);
        self.a.load(d, index, access.width, signed);
        if let Some(miss) = miss {
            self.misses.push(Miss {
                at: vec![miss],
                back: self.a.here(),
                access,
                address: settled(address),
                kind: MissKind::Load { d, signed },
                live: self.live(i, Some(d)),
            });
        }
        Some(())
    }

    fn store(&mut self, i: u32, access: Access, address: Arg, value: Arg) -> Option<()> {
        let Some((index, region)) = self.expected(access, address) else {
            let about = Place::Known(describe(&access));
            let args = [self.place(address)?, about, self.place(value)?];
            return self.call(i, Function::Store, &args);
        };
        let mut pins = Vec::with_capacity(2);
        let address = self.read(address, &mut pins)?;
        let value = self.read(value, &mut pins)?;
        let mut at = Vec::with_capacity(2);
        at.extend(self.offset(&region, address, access.width));
        if region.holds_code {
            at.push(self.a.avoid_code());
        }
        self.a.store(value, index, access.width);
        if !at.is_empty() {
            self.misses.push(Miss {
                at,
                back: self.a.here(),
                access,
                address: settled(address),
                kind: MissKind::Store {
                    value: settled(value),
                },
                live: self.live(i, None),
            });
        }
        self.release(i);
        Some(())
    }

    fn miss(&mut self, miss: &Miss) {
        for &at in &miss.at {
            self.a.bind(at);
        }
        self.save(&miss.live);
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
        self.restore(&miss.live);
        self.a.jump(miss.back);
    }

    // --- Calls ---

    fn save(&mut self, live: &[usize]) {
        for &n in live {
            self.a.write_stack(n as u32, VOLATILE[n]);
        }
    }

    fn restore(&mut self, live: &[usize]) {
        for &n in live {
            self.a.read_stack(VOLATILE[n], n as u32);
        }
    }

    // Leaves the answer in `RESULT`.
    fn call(&mut self, i: u32, function: Function, args: &[Place]) -> Option<()> {
        let live = self.live(i, None);
        self.save(&live);
        for (d, &place) in ARGS.into_iter().zip(args) {
            self.fetch(d, place);
        }
        self.a.call(function);
        self.restore(&live);
        self.release(i);
        Some(())
    }

    fn result(&mut self, i: u32, width: Option<(Width, bool)>) -> Option<()> {
        if self.last[i as usize] != 0 {
            let d = self.alloc(i, &[])?;
            let (width, signed) = width.unwrap_or((Width::Word, false));
            self.a.extend(d, RESULT, width, signed);
        }
        Some(())
    }

    // --- Leaving ---

    fn places(&self, leave: u32) -> Option<(Place, Vec<(u8, Place)>)> {
        let Leave { target, writes, .. } = &self.block.leaves[leave as usize];
        let writes = writes
            .iter()
            .map(|&(slot, value)| Some((slot, self.place(value)?)))
            .collect::<Option<_>>()?;
        Some((self.place(*target)?, writes))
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
            self.sites.push((site, pc));
            self.first_site + self.sites.len() as u32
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

// Where a value stays that cannot move before the end of the operation.
fn settled(operand: Operand) -> Place {
    match operand {
        Operand::Imm(n) => Place::Known(n),
        Operand::Reg(r) => Place::Held(r),
    }
}
