//! One forward pass from operations to instructions.
//!
//! Every value lives in one register from its definition to its last use, or
//! on the stack if they run out. The rare way through an operation (a missed
//! region, an exit) goes after the block, so that the usual way falls through.

use super::asm::{Asm, Cc, Label, SP, W, ZERO};
use super::memory::FRAME;
use crate::compiler::{INTERPRET, Runtime, TARGETS, Target, describe};
use crate::ir::{Access, Arg, Bin, Block, Cond, Leave, Op};
use crate::{CodeMap, Layout, Region, Width};
use std::mem::{offset_of, size_of};

// Registers with one job throughout. Calls preserve them all.
pub(super) const REGISTERS: u32 = 19;
pub(super) const REGIONS: [u32; 2] = [20, 24];
pub(super) const BUDGET: u32 = 21;
pub(super) const RUNTIME: u32 = 22;
pub(super) const PAGES: u32 = 23;

// w0 to w3 pass arguments and are free between operations, as is x16.
const T0: W = W(0);
const T1: W = W(1);
const T2: W = W(2);
const T3: W = W(3);
const FAR: u32 = 16;

// Values live in the rest. Calls destroy the first group.
const VOLATILE: std::ops::RangeInclusive<u32> = 4..=15;
const PRESERVED: std::ops::RangeInclusive<u32> = 25..=28;

// The stack holds volatile registers during calls, then spilled values.
const SPILLS: u32 = 16;
const MAX_SPILLS: u32 = FRAME / 4 - SPILLS;

/// A branch to patch once its target, a guest address, is compiled.
pub(super) type Site = (u32, u32);

/// Where an exit finds a value.
#[derive(Clone, Copy)]
enum Place {
    Known(u32),
    Held(W),
    Spilled(u32),
}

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
    // A load's destination, or a store's value.
    value: Place,
    signed: Option<bool>,
    live: Vec<u32>,
}

struct Emit<'a> {
    a: Asm,
    block: &'a Block,
    layout: &'a Layout,
    // Index of the last operation to read each value, or 0 for none.
    last: Vec<u32>,
    // Values that a call interrupts are better kept where it preserves them.
    crosses: Vec<bool>,
    held: Vec<Option<W>>,
    spilled: Vec<Option<u32>>,
    owner: [Option<u32>; 32],
    free_spills: Vec<u32>,
    spills: u32,
    exits: Vec<Exit>,
    misses: Vec<Miss>,
    sites: Vec<Site>,
    first_site: u32,
    origin: u32,
    leave: u32,
}

/// `origin` is where the block will be placed, `leave` returns to Rust.
/// `None` if it needs more stack than we have.
pub(super) fn block(
    block: &Block,
    layout: &Layout,
    first_site: u32,
    origin: u32,
    leave: u32,
) -> Option<(Vec<u32>, Vec<Site>)> {
    let (last, crosses) = lifetimes(block);
    let count = block.ops.len();
    let mut e = Emit {
        a: Asm::default(),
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
        origin,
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
    Some((e.a.finish(), e.sites))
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
        Op::Load(access, ..) | Op::Store(access, ..) => access.region.is_none(),
        _ => false,
    }
}

fn condition(cond: Cond) -> Cc {
    match cond {
        Cond::Eq => Cc::Eq,
        Cond::Ne => Cc::Ne,
        Cond::LtSigned => Cc::Lt,
        Cond::GeSigned => Cc::Ge,
        Cond::LtUnsigned => Cc::Lo,
        Cond::GeUnsigned => Cc::Hs,
    }
}

impl Emit<'_> {
    // --- Registers ---

    fn alloc(&mut self, id: u32, pinned: &[Option<W>]) -> Option<W> {
        let free = |owner: &[Option<u32>; 32], range: std::ops::RangeInclusive<u32>| {
            range.into_iter().find(|&r| owner[r as usize].is_none())
        };
        let found = if self.crosses[id as usize] {
            free(&self.owner, PRESERVED).or_else(|| free(&self.owner, VOLATILE))
        } else {
            free(&self.owner, VOLATILE).or_else(|| free(&self.owner, PRESERVED))
        };
        let register = match found {
            Some(r) => r,
            None => self.evict(pinned)?,
        };
        self.owner[register as usize] = Some(id);
        self.held[id as usize] = Some(W(register));
        Some(W(register))
    }

    // Give up the register whose value lasts longest.
    fn evict(&mut self, pinned: &[Option<W>]) -> Option<u32> {
        let (register, id) = VOLATILE
            .chain(PRESERVED)
            .filter(|&r| !pinned.contains(&Some(W(r))))
            .filter_map(|r| self.owner[r as usize].map(|id| (r, id)))
            .max_by_key(|&(_, id)| self.last[id as usize])?;
        if self.spilled[id as usize].is_none() {
            let slot = self.free_spills.pop().or_else(|| {
                self.spills += 1;
                (self.spills <= MAX_SPILLS).then(|| SPILLS + self.spills - 1)
            })?;
            self.spilled[id as usize] = Some(slot);
            self.a.str(W(register), SP, slot * 4);
        }
        self.owner[register as usize] = None;
        self.held[id as usize] = None;
        Some(register)
    }

    // The register holding an operand, loading a constant into `scratch`.
    fn read(&mut self, arg: Arg, scratch: W, pinned: &mut Vec<Option<W>>) -> Option<W> {
        let register = match arg {
            Arg::Imm(0) => return Some(ZERO),
            Arg::Imm(n) => {
                self.a.imm(scratch, n);
                return Some(scratch);
            }
            Arg::Val(id) => match self.held[id as usize] {
                Some(register) => register,
                None => {
                    let slot = self.spilled[id as usize]?;
                    let register = self.alloc(id, pinned)?;
                    self.a.ldr(register, SP, slot * 4);
                    register
                }
            },
        };
        pinned.push(Some(register));
        Some(register)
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

    fn fetch(&mut self, place: Place, to: W) {
        match place {
            Place::Known(n) => self.a.imm(to, n),
            Place::Held(register) => self.a.mov(to, register),
            Place::Spilled(slot) => self.a.ldr(to, SP, slot * 4),
        }
    }

    // Free what operation `i` was the last to read.
    fn release(&mut self, i: u32) {
        let args = self.block.ops[i as usize].args();
        for arg in args.into_iter().flatten() {
            if let Arg::Val(id) = arg
                && self.last[id as usize] == i
            {
                if let Some(register) = self.held[id as usize].take() {
                    self.owner[register.0 as usize] = None;
                }
                self.free_spills.extend(self.spilled[id as usize].take());
            }
        }
    }

    // Registers that a call at `i` must not lose.
    fn live(&self, i: u32, except: Option<W>) -> Vec<u32> {
        VOLATILE
            .filter(|&r| Some(W(r)) != except)
            .filter(|&r| self.owner[r as usize].is_some_and(|id| self.last[id as usize] > i))
            .collect()
    }

    // --- Operations ---

    fn op(&mut self, i: u32) -> Option<()> {
        let op = self.block.ops[i as usize];
        if op.is_pure() && self.last[i as usize] == 0 {
            return Some(());
        }
        let mut pins = Vec::with_capacity(4);
        match op {
            Op::Get(slot) => {
                let d = self.alloc(i, &[])?;
                self.a.ldr(d, REGISTERS, u32::from(slot) * 4);
            }
            Op::Bin(bin, a, b) => self.bin(i, bin, a, b)?,
            Op::Test(cond, a, b) => {
                self.compare(a, b, &mut pins)?;
                self.release(i);
                let d = self.alloc(i, &pins)?;
                self.a.cset(d, condition(cond));
            }
            Op::Select(cond, a, b, yes, no) => {
                // Bring everything in before setting the flags.
                let yes = self.read(yes, T2, &mut pins)?;
                let no = self.read(no, T3, &mut pins)?;
                self.compare(a, b, &mut pins)?;
                self.release(i);
                let d = self.alloc(i, &pins)?;
                self.a.csel(d, yes, no, condition(cond));
            }
            Op::Load(access, address, signed) => self.load(i, access, address, signed)?,
            Op::Store(access, address, value) => self.store(i, access, address, value)?,
            Op::Call { id, arg, clock } => {
                let arg = self.place(arg)?;
                let live = self.live(i, None);
                self.save(&live);
                self.fetch(arg, T3);
                self.a.imm(T1, id);
                self.a.imm(T2, clock);
                self.call(offset_of!(Runtime, call));
                self.release(i);
                self.result(i, None, &live)?;
            }
            Op::ExitIf(cond, a, b, leave) => {
                let (cond, zero) = match (cond, b) {
                    (Cond::Eq | Cond::Ne, Arg::Imm(0)) => (cond, true),
                    _ => (cond, false),
                };
                let at = if zero {
                    let a = self.read(a, T0, &mut pins)?;
                    if cond == Cond::Eq {
                        self.a.cbz(a)
                    } else {
                        self.a.cbnz(a)
                    }
                } else {
                    self.compare(a, b, &mut pins)?;
                    self.a.b_cond(condition(cond))
                };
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

    fn release_leave(&mut self, i: u32, leave: u32) {
        let block = self.block;
        let leave = &block.leaves[leave as usize];
        for value in leave
            .writes
            .iter()
            .map(|&(_, value)| value)
            .chain([leave.target])
        {
            if let Arg::Val(id) = value
                && self.last[id as usize] == i
            {
                if let Some(register) = self.held[id as usize].take() {
                    self.owner[register.0 as usize] = None;
                }
                self.free_spills.extend(self.spilled[id as usize].take());
            }
        }
    }

    fn compare(&mut self, a: Arg, b: Arg, pins: &mut Vec<Option<W>>) -> Option<()> {
        let a = self.read(a, T0, pins)?;
        if let Arg::Imm(n) = b
            && a != ZERO
            && self.a.cmp_imm(a, n)
        {
            return Some(());
        }
        let b = self.read(b, T1, pins)?;
        self.a.cmp(a, b);
        Some(())
    }

    fn bin(&mut self, i: u32, bin: Bin, a: Arg, b: Arg) -> Option<()> {
        let mut pins = Vec::with_capacity(2);
        let n = self.read(a, T0, &mut pins)?;
        if let (Arg::Imm(imm), true) = (b, n != ZERO) {
            // Reserve the destination first: it can move other values.
            self.release(i);
            let d = self.alloc(i, &pins)?;
            let done = match bin {
                Bin::Add => self.a.add_imm(d, n, imm),
                Bin::And => self.a.and_imm(d, n, imm),
                Bin::Or => self.a.orr_imm(d, n, imm),
                Bin::Xor if imm == u32::MAX => {
                    self.a.mvn(d, n);
                    true
                }
                Bin::Xor => self.a.eor_imm(d, n, imm),
                Bin::Shl => {
                    self.a.lsl_imm(d, n, imm & 31);
                    true
                }
                Bin::Shr => {
                    self.a.lsr_imm(d, n, imm & 31);
                    true
                }
                Bin::Sar => {
                    self.a.asr_imm(d, n, imm & 31);
                    true
                }
                _ => false,
            };
            if !done {
                self.a.imm(T1, imm);
                self.binary(bin, d, n, T1);
            }
            return Some(());
        }
        let m = self.read(b, T1, &mut pins)?;
        self.release(i);
        let d = self.alloc(i, &pins)?;
        self.binary(bin, d, n, m);
        Some(())
    }

    fn binary(&mut self, bin: Bin, d: W, n: W, m: W) {
        match bin {
            Bin::Add => self.a.add(d, n, m),
            Bin::Sub => self.a.sub(d, n, m),
            Bin::And => self.a.and(d, n, m),
            Bin::Or => self.a.orr(d, n, m),
            Bin::Xor => self.a.eor(d, n, m),
            Bin::Shl => self.a.lsl(d, n, m),
            Bin::Shr => self.a.lsr(d, n, m),
            Bin::Sar => self.a.asr(d, n, m),
            Bin::Mul => self.a.mul(d, n, m),
            Bin::MulHighSigned => self.a.mul_high(d, n, m, true),
            Bin::MulHighUnsigned => self.a.mul_high(d, n, m, false),
            Bin::DivSigned => self.a.sdiv(d, n, m),
            Bin::DivUnsigned => self.a.udiv(d, n, m),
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

    // Leave the offset within the region in T1.
    fn offset(&mut self, region: Region, address: Arg, reg: W, width: Width) -> Option<Label> {
        let mask = (region.size - 1) & !(width.bytes() - 1);
        if let Arg::Imm(n) = address {
            self.a.imm(T1, n & mask);
            return None;
        }
        if region.value == 0 {
            if !self.a.tst_imm(reg, region.mask) {
                self.a.imm(T1, region.mask);
                self.a.tst(reg, T1);
            }
        } else {
            if !self.a.and_imm(T1, reg, region.mask) {
                self.a.imm(T1, region.mask);
                self.a.and(T1, reg, T1);
            }
            if !self.a.cmp_imm(T1, region.value) {
                self.a.imm(T2, region.value);
                self.a.cmp(T1, T2);
            }
        }
        let miss = self.a.b_cond(Cc::Ne);
        if !self.a.and_imm(T1, reg, mask) {
            self.a.imm(T1, mask);
            self.a.and(T1, reg, T1);
        }
        Some(miss)
    }

    fn load(&mut self, i: u32, access: Access, address: Arg, signed: bool) -> Option<()> {
        let Some((index, region)) = self.expected(access, address) else {
            let address = self.place(address)?;
            let live = self.live(i, None);
            self.save(&live);
            self.fetch(address, T1);
            self.a.imm(T2, describe(&access));
            self.call(offset_of!(Runtime, load));
            self.release(i);
            return self.result(i, Some((access.width, signed)), &live);
        };
        let mut pins = Vec::with_capacity(1);
        // The offset needs no register for a known address.
        let reg = match address {
            Arg::Imm(_) => ZERO,
            Arg::Val(_) => self.read(address, T0, &mut pins)?,
        };
        let place = match address {
            Arg::Imm(n) => Place::Known(n),
            Arg::Val(_) => Place::Held(reg),
        };
        self.release(i);
        let unused = self.last[i as usize] == 0;
        let d = if unused { T3 } else { self.alloc(i, &pins)? };
        let miss = self.offset(region, address, reg, access.width);
        let bytes = access.width.bytes();
        self.a.load_at(d, REGIONS[index], T1, bytes, signed);
        if let Some(miss) = miss {
            let live = self.live(i, Some(d));
            self.misses.push(Miss {
                at: vec![miss],
                back: self.a.len(),
                access,
                address: place,
                value: Place::Held(d),
                signed: Some(signed),
                live,
            });
        }
        Some(())
    }

    fn store(&mut self, i: u32, access: Access, address: Arg, value: Arg) -> Option<()> {
        let Some((index, region)) = self.expected(access, address) else {
            let (address, value) = (self.place(address)?, self.place(value)?);
            let live = self.live(i, None);
            self.save(&live);
            self.fetch(address, T1);
            self.fetch(value, T3);
            self.a.imm(T2, describe(&access));
            self.call(offset_of!(Runtime, store));
            self.restore(&live);
            self.release(i);
            return Some(());
        };
        let mut pins = Vec::with_capacity(2);
        let reg = match address {
            Arg::Imm(_) => ZERO,
            Arg::Val(_) => self.read(address, T0, &mut pins)?,
        };
        let from = self.read(value, T3, &mut pins)?;
        let mut at: Vec<Label> = Vec::with_capacity(2);
        at.extend(self.offset(region, address, reg, access.width));
        if region.holds_code {
            self.a.lsr_imm(T2, T1, CodeMap::PAGE_SHIFT);
            self.a.ldrb_at(T2, PAGES, T2);
            at.push(self.a.cbnz(T2));
        }
        let bytes = access.width.bytes();
        self.a.store_at(from, REGIONS[index], T1, bytes);
        if !at.is_empty() {
            let place = |arg, reg| match arg {
                Arg::Imm(n) => Place::Known(n),
                Arg::Val(_) => Place::Held(reg),
            };
            self.misses.push(Miss {
                at,
                back: self.a.len(),
                access,
                address: place(address, reg),
                value: place(value, from),
                signed: None,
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
        self.fetch(miss.address, T1);
        if miss.signed.is_none() {
            self.fetch(miss.value, T3);
        }
        self.a.imm(T2, describe(&miss.access));
        self.call(if miss.signed.is_some() {
            offset_of!(Runtime, load)
        } else {
            offset_of!(Runtime, store)
        });
        if let (Some(signed), Place::Held(d)) = (miss.signed, miss.value) {
            self.extend(d, miss.access.width, signed);
        }
        self.restore(&miss.live);
        self.a.b_by(miss.back.wrapping_sub(self.a.len()));
    }

    // --- Calls ---

    fn save(&mut self, live: &[u32]) {
        for &r in live {
            self.a.str(W(r), SP, r * 4);
        }
    }

    fn restore(&mut self, live: &[u32]) {
        for &r in live {
            self.a.ldr(W(r), SP, r * 4);
        }
    }

    fn call(&mut self, function: usize) {
        let budget = offset_of!(Runtime, budget) as u32;
        self.a.str(W(BUDGET), RUNTIME, budget);
        self.a.mov_x(0, RUNTIME);
        self.a.ldr_x(FAR, RUNTIME, function as u32);
        self.a.blr(FAR);
        self.a.ldr(W(BUDGET), RUNTIME, budget);
    }

    fn extend(&mut self, d: W, width: Width, signed: bool) {
        if signed && width != Width::Word {
            self.a.sign_extend(d, T0, width.bytes() * 8);
        } else {
            self.a.mov(d, T0);
        }
    }

    // Take the answer of a call before restoring what it interrupted.
    fn result(&mut self, i: u32, width: Option<(Width, bool)>, live: &[u32]) -> Option<()> {
        if self.last[i as usize] == 0 {
            self.restore(live);
            return Some(());
        }
        self.restore(live);
        let d = self.alloc(i, &[])?;
        let (width, signed) = width.unwrap_or((Width::Word, false));
        self.extend(d, width, signed);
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

    fn write_back(&mut self, writes: &[(u8, Place)]) {
        let mut rest = writes;
        while let [(slot, value), tail @ ..] = rest {
            let first = self.settled(*value, T1);
            let offset = u32::from(*slot) * 4;
            if let [(next, second), after @ ..] = tail
                && *next == slot + 1
            {
                let second = self.settled(*second, T2);
                self.a.stp(first, second, REGISTERS, offset);
                rest = after;
            } else {
                self.a.str(first, REGISTERS, offset);
                rest = tail;
            }
        }
    }

    fn settled(&mut self, place: Place, scratch: W) -> W {
        match place {
            Place::Known(0) => ZERO,
            Place::Held(register) => register,
            _ => {
                self.fetch(place, scratch);
                scratch
            }
        }
    }

    fn exit(&mut self, leave: u32, target: Place, writes: &[(u8, Place)]) {
        let Leave {
            cost, interpret, ..
        } = self.block.leaves[leave as usize];
        let cost = cost.min(4095);
        self.write_back(writes);
        self.a.subs_imm(W(BUDGET), W(BUDGET), cost);
        if let (Place::Known(pc), true) = (target, interpret) {
            self.a.imm(T0, pc);
            self.a.imm(T1, INTERPRET);
        } else if let Place::Known(pc) = target {
            let out = self.a.b_cond(Cc::Le);
            // Goes on to the next instruction until it is linked.
            let site = self.first_site + self.sites.len() as u32;
            self.sites.push((self.origin + self.a.len(), pc));
            self.a.b_by(1);
            self.a.bind(out);
            self.a.imm(T0, pc);
            self.a.imm(T1, site + 1);
        } else {
            self.fetch(target, T0);
            let out = self.a.b_cond(Cc::Le);
            self.a.field(T1, T0, 2, TARGETS.ilog2());
            self.a
                .ldr_x(2, RUNTIME, offset_of!(Runtime, targets) as u32);
            self.a
                .add_x_shifted(2, 2, 1, (size_of::<Target>() as u32).ilog2());
            self.a.ldr(T3, 2, offset_of!(Target, pc) as u32);
            self.a.ldr_x(FAR, 2, offset_of!(Target, code) as u32);
            self.a.cmp(T3, T0);
            let missing = self.a.b_cond(Cc::Ne);
            self.a.br(FAR);
            self.a.bind(out);
            self.a.bind(missing);
            self.a.imm(T1, 0);
        }
        let from = self.origin + self.a.len();
        self.a.b_by(self.leave.wrapping_sub(from));
    }
}
