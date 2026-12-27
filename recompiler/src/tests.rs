//! What every host has to get right, with a guest that has no instructions of
//! its own. Random programs run once as plain arithmetic and once generated.

use crate::{
    Access, Builder, Clock, CodeMap, Compiler, FloatMode, FloatOp, Int, Layout, Machine, Region,
    Sym, Width,
};
use retroflux_cpu::Word;

const RAM: u32 = 1 << 16;
const SLOTS: usize = 100;
const LINES: usize = 4;
// Region 1 starts here, and nothing at all is at `DEVICE`.
const SCRATCH: u32 = 0x1f80_0000;
const DEVICE: u32 = 0x4000_0000;
// Repeats within the addresses of its region.
const SCRATCH_SIZE: u32 = 64;
// Marks a call that uses registers. Which ones follow in the low bytes.
const USES: u32 = 1 << 16;

struct Board {
    registers: Vec<u32>,
    ram: Vec<u8>,
    scratch: Vec<u8>,
    map: CodeMap,
    seen: Vec<(u64, u32, u32, u32)>,
}

// Generated code can leave the host's own arithmetic in another state.
fn assert_usual_arithmetic() {
    use std::hint::black_box;
    assert_eq!((black_box(2f32) / black_box(3.)).to_bits(), 0x3f2a_aaab);
    assert_eq!(
        (black_box(f32::MIN_POSITIVE) / black_box(2.)).to_bits(),
        1 << 22
    );
}

impl Board {
    fn new(r: &mut Random) -> Self {
        Self {
            registers: (0..SLOTS + LINES)
                .map(|i| if i < SLOTS { r.value() } else { r.below(32) })
                .collect(),
            ram: (0..RAM).map(|_| r.next() as u8).collect(),
            scratch: (0..SCRATCH_SIZE).map(|_| r.next() as u8).collect(),
            map: CodeMap::new(RAM as usize),
            seen: Vec::new(),
        }
    }

    fn at(&mut self, address: u32, width: u32) -> Option<&mut [u8]> {
        let offset = (address & !(width - 1)) as usize;
        if address & 0x7f80_0000 == 0 {
            Some(&mut self.ram[offset & (RAM as usize - 1)..][..width as usize])
        } else if address & 0x7fff_fc00 == SCRATCH {
            Some(&mut self.scratch[offset & (SCRATCH_SIZE as usize - 1)..][..width as usize])
        } else {
            None
        }
    }

    // At `now`, as seen by the guest.
    fn read(&mut self, now: u64, address: u32, width: u32) -> u32 {
        assert_usual_arithmetic();
        if let Some(memory) = self.at(address, width) {
            let mut bytes = [0; 4];
            bytes[..width as usize].copy_from_slice(memory);
            return u32::from_le_bytes(bytes);
        }
        let value = address.wrapping_mul(0x9e37_79b9) ^ self.seen.len() as u32;
        self.seen.push((now, address, width, 0));
        value
    }

    fn write(&mut self, now: u64, address: u32, width: u32, value: u32) {
        assert_usual_arithmetic();
        if let Some(memory) = self.at(address, width) {
            memory.copy_from_slice(&value.to_le_bytes()[..width as usize]);
            if address & 0x7f80_0000 == 0 {
                self.map.wrote(address & (RAM - 1));
            }
        } else {
            let value = value & (u32::MAX >> (32 - width * 8));
            self.seen.push((now, address, width, value));
        }
    }

    fn answer(&mut self, now: u64, id: u32, arg: u32) -> u32 {
        assert_usual_arithmetic();
        let mut arg = arg;
        if id & USES != 0 {
            let (read, changed) = ((id >> 8 & 0xff) as usize, (id & 0xff) as usize);
            arg ^= self.registers[read];
            // A core may find that it has nothing to change after all.
            if arg & 1 != 0 {
                self.registers[changed] = arg.wrapping_mul(3);
            }
        }
        self.seen.push((now, id, 0, arg));
        arg.rotate_left(id) ^ 0x5555_5555
    }
}

impl Machine for Board {
    fn registers(&mut self) -> &mut [u32] {
        &mut self.registers
    }
    fn region(&mut self, index: usize) -> &mut [u8] {
        [&mut self.ram, &mut self.scratch][index]
    }
    fn code_map(&mut self) -> &mut CodeMap {
        &mut self.map
    }
    fn load(&mut self, clock: &mut Clock<'_>, address: u32, width: u32, note: u8) -> u32 {
        assert_eq!(note, 0xa5);
        self.read(clock.now(), address, width)
    }
    fn store(&mut self, clock: &mut Clock<'_>, address: u32, width: u32, value: u32) {
        // Only stores that ignore the low bits get here with any.
        self.write(clock.now(), address & !(width - 1), width, value);
    }
    fn call(&mut self, clock: &mut Clock<'_>, id: u32, arg: u32) -> u32 {
        self.answer(clock.now(), id, arg)
    }
}

fn layout() -> Layout {
    Layout {
        slots: SLOTS,
        lines: LINES,
        regions: vec![
            Region {
                mask: 0x7f80_0000,
                value: 0,
                size: RAM,
                holds_code: true,
            },
            Region {
                mask: 0x7fff_fc00,
                value: SCRATCH,
                size: SCRATCH_SIZE,
                holds_code: false,
            },
        ],
    }
}

#[derive(Clone)]
struct Random(u64);

impl Random {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as u32
    }
    fn below(&mut self, n: u32) -> u32 {
        self.next() % n
    }
    // Often one that finds mistakes.
    fn value(&mut self) -> u32 {
        const ODD: [u32; 13] = [
            0,
            1,
            2,
            31,
            32,
            0xff,
            0x7fff,
            0x8000,
            0xffff_8000,
            0x7fff_ffff,
            0x8000_0000,
            0xffff_fffe,
            u32::MAX,
        ];
        let any = self.next();
        ODD.get(any as usize >> 8 & 31).copied().unwrap_or(any)
    }
    // Mostly numbers close enough to each other to matter.
    fn float(&mut self) -> u32 {
        const ODD: [u32; 16] = [
            0,
            1,
            0x007f_ffff,
            0x0080_0000,
            0x0080_0001,
            0x3f7f_ffff,
            0x3f80_0000,
            0x4eff_ffff,
            0x4f00_0000,
            0x7f7f_ffff,
            0x7f80_0000,
            0x7f80_0001,
            0x7fc0_0000,
            0x7fff_ffff,
            0x0c00_0000,
            0x3400_0000,
        ];
        let any = self.next();
        let near = match any >> 28 {
            0..=7 => 0x3f80_0000 + ((any & 0x0fff_ffff) >> 3) - (8 << 20),
            8..=10 => 0x0080_0000 + (any & 0x03ff_ffff),
            _ => ODD[any as usize & 15],
        };
        near | self.next() & 1 << 31
    }
}

/// Where a program's effects go: into a block, or straight to the board.
trait Stage<I: Int> {
    fn get(&mut self, slot: usize) -> I;
    fn set(&mut self, slot: usize, value: I);
    fn float(&mut self, op: FloatOp, mode: FloatMode, args: [I; 3]) -> I;
    fn dot(&mut self, mode: FloatMode, terms: &[[I; 2]]) -> I;
    fn load(&mut self, address: I, width: Width, signed: bool, region: Option<u8>, at: u32) -> I;
    fn store(&mut self, address: I, value: I, width: Width, region: Option<u8>, at: u32);
    fn call(&mut self, id: u32, arg: I, at: u32) -> I;
    fn call_with(&mut self, id: u32, arg: I, at: u32, reads: usize, changes: usize) -> I;
    /// As the two above, but `None` if it has to be repeated.
    fn try_load(
        &mut self,
        address: I,
        width: Width,
        region: u8,
        at: u32,
        or: Again<I>,
    ) -> Option<I>;
    fn try_store(
        &mut self,
        address: I,
        value: I,
        width: Width,
        region: u8,
        at: u32,
        or: Again<I>,
    ) -> Option<()>;
    fn fetch(&mut self, line: usize, tag: u32, word: u8, cycles: u8);
    /// Returns true if nothing after this counts.
    fn leave_if(&mut self, flag: I::Flag, target: u32, cost: u32, last: (usize, I)) -> bool;
    fn leave(&mut self, target: I, cost: u32);
}

struct Recording<'b>(&'b Builder);

fn access(width: Width, region: Option<u8>, clock: u32) -> Access {
    Access {
        width,
        region,
        // Try both ways to miss.
        extra: (clock & 1 == 0).then_some([0; 2]),
        clock,
        note: 0xa5,
        retry: None,
    }
}

// Where to go if an access has to be repeated.
#[derive(Clone, Copy)]
struct Again<I> {
    rounds: bool,
    target: u32,
    last: (usize, I),
}

impl<'b> Recording<'b> {
    // As a core has to, decide here what is known already.
    fn repeating(
        &self,
        address: Sym<'b>,
        width: Width,
        region: u8,
        at: u32,
        (or, loads): (Again<Sym<'b>>, bool),
    ) -> Option<Access> {
        let known = address.known();
        let home = |n| (0..2).find(|&i| layout().regions[i as usize].contains(n));
        if known.is_some_and(|n| {
            !or.rounds && n & (width.bytes() - 1) != 0 || or.rounds && loads && home(n).is_none()
        }) {
            self.0.interpret(or.target, at, Some(or.last));
            return None;
        }
        Some(Access {
            extra: Some([0; 2]),
            retry: Some(self.0.retry(or.rounds, or.target, at, Some(or.last))),
            ..access(width, known.map_or(Some(region), home), at)
        })
    }
}

impl<'b> Stage<Sym<'b>> for Recording<'b> {
    fn get(&mut self, slot: usize) -> Sym<'b> {
        self.0.get(slot)
    }
    fn set(&mut self, slot: usize, value: Sym<'b>) {
        self.0.set(slot, value);
    }
    fn float(&mut self, op: FloatOp, mode: FloatMode, args: [Sym<'b>; 3]) -> Sym<'b> {
        self.0.float(op, mode, args)
    }
    fn dot(&mut self, mode: FloatMode, terms: &[[Sym<'b>; 2]]) -> Sym<'b> {
        self.0.dot(mode, terms)
    }
    fn load(
        &mut self,
        address: Sym<'b>,
        width: Width,
        signed: bool,
        region: Option<u8>,
        at: u32,
    ) -> Sym<'b> {
        self.0.load(address, signed, access(width, region, at))
    }
    fn store(
        &mut self,
        address: Sym<'b>,
        value: Sym<'b>,
        width: Width,
        region: Option<u8>,
        at: u32,
    ) {
        self.0.store(address, value, access(width, region, at));
    }
    fn try_load(
        &mut self,
        address: Sym<'b>,
        width: Width,
        region: u8,
        at: u32,
        or: Again<Sym<'b>>,
    ) -> Option<Sym<'b>> {
        let access = self.repeating(address, width, region, at, (or, true))?;
        Some(self.0.load(address, false, access))
    }
    fn try_store(
        &mut self,
        address: Sym<'b>,
        value: Sym<'b>,
        width: Width,
        region: u8,
        at: u32,
        or: Again<Sym<'b>>,
    ) -> Option<()> {
        let access = self.repeating(address, width, region, at, (or, false))?;
        self.0.store(address, value, access);
        Some(())
    }
    fn call(&mut self, id: u32, arg: Sym<'b>, at: u32) -> Sym<'b> {
        self.0.call(id, arg, at)
    }
    fn fetch(&mut self, line: usize, tag: u32, word: u8, cycles: u8) {
        let fetch = self.0.fetch(line, tag, word, cycles - 1);
        self.0.delay(fetch, 1);
    }
    fn call_with(
        &mut self,
        id: u32,
        arg: Sym<'b>,
        at: u32,
        reads: usize,
        changes: usize,
    ) -> Sym<'b> {
        self.0.call_with(id, arg, at, &[reads], &[changes])
    }
    fn leave_if(
        &mut self,
        flag: crate::Flag<'b>,
        target: u32,
        cost: u32,
        last: (usize, Sym<'b>),
    ) -> bool {
        self.0.exit_if(flag, target, cost, Some(last));
        self.0.is_closed()
    }
    fn leave(&mut self, target: Sym<'b>, cost: u32) {
        self.0.exit(target, cost, None);
    }
}

struct Direct<'a> {
    // The cycle at which the block starts, plus what fetches took.
    start: u64,
    board: &'a mut Board,
    left: Option<(u32, u32)>,
}

// Where the blocks that repeat accesses pretend to come from.
const SOURCE: std::ops::Range<u32> = 0x100..0x180;

impl Direct<'_> {
    fn repeat(&mut self, at: u32, or: Again<u32>) {
        self.leave_if(true, or.target, at, or.last);
    }
}

impl Stage<u32> for Direct<'_> {
    fn get(&mut self, slot: usize) -> u32 {
        self.board.registers[slot]
    }
    fn set(&mut self, slot: usize, value: u32) {
        self.board.registers[slot] = value;
    }
    fn float(&mut self, op: FloatOp, mode: FloatMode, args: [u32; 3]) -> u32 {
        mode.apply(op, args)
    }
    fn dot(&mut self, mode: FloatMode, terms: &[[u32; 2]]) -> u32 {
        mode.dot(terms)
    }
    fn load(&mut self, address: u32, width: Width, signed: bool, _: Option<u8>, at: u32) -> u32 {
        let value = self
            .board
            .read(self.start + u64::from(at), address, width.bytes());
        match (width, signed) {
            (Width::Byte, true) => value as i8 as u32,
            (Width::Byte, false) => value & 0xff,
            (Width::Half, true) => value as i16 as u32,
            (Width::Half, false) => value & 0xffff,
            (Width::Word, _) => value,
        }
    }
    fn store(&mut self, address: u32, value: u32, width: Width, _: Option<u8>, at: u32) {
        self.board
            .write(self.start + u64::from(at), address, width.bytes(), value);
    }
    fn try_load(
        &mut self,
        address: u32,
        width: Width,
        _: u8,
        at: u32,
        or: Again<u32>,
    ) -> Option<u32> {
        let rounded = address & !(width.bytes() - 1);
        let refused = if or.rounds {
            self.board.at(rounded, width.bytes()).is_none()
        } else {
            rounded != address
        };
        if refused {
            self.repeat(at, or);
            return None;
        }
        Some(self.load(rounded, width, false, None, at))
    }
    fn try_store(
        &mut self,
        address: u32,
        value: u32,
        width: Width,
        _: u8,
        at: u32,
        or: Again<u32>,
    ) -> Option<()> {
        let rounded = address & !(width.bytes() - 1);
        if !or.rounds && rounded != address {
            self.repeat(at, or);
            return None;
        }
        let before = self.board.map.hits();
        self.store(rounded, value, width, None, at);
        if self.board.map.changed(before) != 0 {
            self.repeat(at, or);
            return None;
        }
        Some(())
    }
    fn call(&mut self, id: u32, arg: u32, at: u32) -> u32 {
        self.board.answer(self.start + u64::from(at), id, arg)
    }
    fn fetch(&mut self, line: usize, tag: u32, word: u8, cycles: u8) {
        let holds = &mut self.board.registers[SLOTS + line];
        if !(tag..=tag + u32::from(word)).contains(holds) {
            *holds = tag + u32::from(word);
            self.start += u64::from(cycles);
        }
    }
    fn call_with(&mut self, id: u32, arg: u32, at: u32, _: usize, _: usize) -> u32 {
        self.board.answer(self.start + u64::from(at), id, arg)
    }
    fn leave_if(&mut self, flag: bool, target: u32, cost: u32, last: (usize, u32)) -> bool {
        if flag {
            self.board.registers[last.0] = last.1;
            self.left = Some((target, cost));
        }
        flag
    }
    fn leave(&mut self, target: u32, cost: u32) {
        self.left = Some((target, cost));
    }
}

fn arithmetic<I: Int>(r: &mut Random, a: I, b: I, values: &mut Vec<I>) {
    let signed = r.below(2) == 0;
    match r.below(20) {
        0 => values.push(a.wrapping_add(b)),
        1 => values.push(a.wrapping_sub(b)),
        2 => values.push(a & b),
        3 => values.push(a | b),
        4 => values.push(a ^ b),
        5 => values.push(a.shl(b)),
        6 => values.push(a.shr(b)),
        7 => values.push(a.sar(b)),
        8 => values.push(Int::not(a)),
        9 => values.push(I::from_flag(a.equals(b))),
        10 => values.push(I::from_flag(a.less_signed(b))),
        11 => values.push(I::from_flag(a.less_unsigned(b))),
        12..=14 => {
            let (x, y) = (pick(r, values), pick(r, values));
            let flag = match r.below(3) {
                0 => a.equals(b),
                1 => a.less_signed(b),
                _ => !a.less_unsigned(b),
            };
            values.push(I::select(flag, x, y));
        }
        15 | 16 => {
            let (low, high) = a.multiply(b, signed);
            values.extend([low, high]);
        }
        _ => {
            let (quotient, remainder) = a.divide(b, signed);
            values.extend([quotient, remainder]);
        }
    }
}

fn pick<I: Int>(r: &mut Random, values: &[I]) -> I {
    if r.below(5) == 0 {
        return I::constant(r.value());
    }
    // Mostly recent ones, but enough old ones to run out of registers.
    let reach = if r.below(3) == 0 { 40 } else { 6 };
    let back = r.below(reach) as usize % values.len();
    values[values.len() - 1 - back]
}

const FLOAT_OPS: [FloatOp; 12] = [
    FloatOp::Add,
    FloatOp::Sub,
    FloatOp::Mul,
    FloatOp::Div,
    FloatOp::MulAdd,
    FloatOp::Sqrt,
    FloatOp::Neg,
    FloatOp::Abs,
    FloatOp::FromInt,
    FloatOp::ToInt,
    FloatOp::Equal,
    FloatOp::Less,
];

fn float_mode(r: &mut Random) -> FloatMode {
    FloatMode {
        toward_zero: r.below(2) == 0,
        flush: r.below(2) == 0,
    }
}

// Both runs draw the same numbers, so they do the same things.
/// Every way out leads to `next`, or if there is none to somewhere arbitrary.
fn program<I: Int>(r: &mut Random, stage: &mut impl Stage<I>, next: Option<u32>) {
    let mut values = vec![stage.get(0)];
    let length = 1 + r.below(80);
    let mode = float_mode(r);
    let floats = [0, 0, 6][r.below(3) as usize];
    for at in 1..=length {
        let (a, b) = (pick(r, &values), pick(r, &values));
        let slot = r.below(SLOTS as u32) as usize;
        let width = [Width::Byte, Width::Half, Width::Word][r.below(3) as usize];
        // Where it is, and where it is expected. They can differ.
        let place = [0, 0, 0x8000_0000, SCRATCH, DEVICE][r.below(5) as usize];
        let region = [Some(0), Some(0), Some(1), None][r.below(4) as usize];
        let offset = a & I::constant(0x3ff & !(width.bytes() - 1));
        let known = r.below(6) == 0;
        let address = if known {
            I::constant(place + r.below(256) * 4)
        } else {
            offset.wrapping_add(I::constant(place))
        };
        if r.below(8) < floats {
            let mode = if r.below(8) == 0 { float_mode(r) } else { mode };
            let args = [a, b, pick(r, &values)].map(|arg| match r.below(4) {
                0 => I::constant(r.float()),
                _ => arg,
            });
            if r.below(8) == 0 {
                let [x, y, z] = args;
                let terms = [[x, y], [y, z], [z, z], [x, pick(r, &values)]];
                let count = 1 + r.below(4) as usize;
                values.push(stage.dot(mode, &terms[..count]));
                continue;
            }
            values.push(stage.float(FLOAT_OPS[r.below(12) as usize], mode, args));
            continue;
        }
        // Leaving early would lead out of a circle.
        if let (None, Some(region), 0, false) = (next, region, r.below(6), known) {
            let or = Again {
                rounds: r.below(2) == 0,
                target: 0x2000 + at * 4,
                last: (slot, b),
            };
            // Not often misaligned, or few programs would get far.
            let low = if r.below(4) == 0 { 3 } else { 0 };
            let address = address.wrapping_add(a & I::constant(low));
            let done = if r.below(2) == 0 {
                stage
                    .try_load(address, width, region, at, or)
                    .map(|value| values.push(value))
            } else {
                stage.try_store(address, b, width, region, at, or)
            };
            if done.is_none() {
                return;
            }
            continue;
        }
        if r.below(12) == 0 {
            let tag = 4 * [0, 1, 2, 0x1000_0000][r.below(4) as usize];
            stage.fetch(
                r.below(4) as usize,
                tag,
                r.below(4) as u8,
                1 + r.below(9) as u8,
            );
        }
        match r.below(16) {
            0..=2 => values.push(stage.get(slot)),
            3..=5 => stage.set(slot, a),
            6 | 7 => {
                let signed = r.below(2) == 0;
                values.push(stage.load(address, width, signed, region, at));
            }
            8 | 9 => stage.store(address, b, width, region, at),
            10 => values.push(stage.call(at % 32, a, at)),
            11 if r.below(4) == 0 => {
                let flag = if r.below(2) == 0 {
                    a.less_signed(b)
                } else {
                    a.equals(b)
                };
                if stage.leave_if(flag, next.unwrap_or(0x1000 + at * 4), at, (slot, b)) {
                    return;
                }
            }
            12 => {
                let reads = r.below(SLOTS as u32);
                let id = USES | reads << 8 | slot as u32;
                values.push(stage.call_with(id, a, at, reads as usize, slot));
            }
            _ => arithmetic(r, a, b, &mut values),
        }
    }
    // Keep many values in use until here, more than any host has registers.
    if r.below(2) == 0 {
        for (slot, &value) in values.iter().enumerate().take(SLOTS) {
            stage.set(slot, value);
        }
    }
    let target = pick(r, &values) & I::constant(!3);
    stage.leave(next.map_or(target, I::constant), length + 1);
}

#[test]
fn an_access_can_try_the_other_region_first() {
    for (region, address, moved) in [(0, SCRATCH + 8, 1), (1, 0x208, 0)] {
        let Some(mut compiler) = compiler() else {
            return;
        };
        let mut board = Board::new(&mut Random(1));
        board.registers[1] = address;
        board.registers[2] = 0x1234_5678;
        let left = compiler.run(&mut board, 0x100, 0, 1, |_, builder| {
            let access = |cycles| Access {
                width: Width::Word,
                region: Some(region),
                extra: Some(cycles),
                clock: 0,
                // The board would object to this.
                note: 0,
                retry: None,
            };
            let mut cycles = [40; 2];
            cycles[moved] = -3;
            builder.store(builder.get(1), builder.get(2), access(cycles));
            cycles[moved] = 4;
            let loaded = builder.load(builder.get(1), false, access(cycles));
            builder.charge(loaded, moved, 1);
            builder.set(3, loaded);
            builder.exit(Sym::Imm(0x300), 10, None);
        });
        assert_eq!(left.unwrap().now, 10 - 3 + 5);
        assert_eq!(board.registers[3], 0x1234_5678);
        let memory = [&board.ram[0x208..0x20c], &board.scratch[8..12]][moved];
        assert_eq!(memory, 0x1234_5678u32.to_le_bytes());
    }
}

#[test]
fn a_write_to_compiled_code_in_the_other_region_discards_it() {
    let Some(mut compiler) = compiler() else {
        return;
    };
    let mut board = Board::new(&mut Random(1));
    board.registers[1] = 0x200;
    compiler.run(&mut board, 0x200, 0, 1, |_, builder| {
        builder.source(0x200, 0x204);
        builder.exit(Sym::Imm(0x300), 1, None);
    });
    compiler.run(&mut board, 0x100, 0, 1, |_, builder| {
        let scratch = access(Width::Word, Some(1), 0);
        builder.store(builder.get(1), Sym::Imm(0), scratch);
        builder.exit(Sym::Imm(0x300), 1, None);
    });
    assert!(board.map.is_stale());
}

fn compiler() -> Option<Compiler> {
    let made = Compiler::new(layout());
    assert_eq!(made.is_some(), cfg!(generates));
    made
}

/// Count to 100 in blocks that link to each other.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn exercise(code: crate::memory::Code) {
    let mut compiler = Compiler::within(code, layout());
    let mut board = Board::new(&mut Random(1));
    board.registers[1] = 0;
    let (mut pc, mut now) = (0x100, 0);
    while pc != 0x300 {
        let left = compiler.run(&mut board, pc, now, now + 10, |_, builder| {
            let count = builder.get(1).wrapping_add(Sym::Imm(1));
            builder.set(1, count);
            builder.exit_if(count.equals(Sym::Imm(100)), 0x300, 1, None);
            builder.exit(Sym::Imm(pc ^ 0x300), 1, None);
        });
        let left = left.expect("there is code");
        (pc, now) = (left.pc, left.now);
    }
    assert_eq!((board.registers[1], now), (100, 100));
}

#[test]
fn generated_code_computes_what_the_operations_say() {
    let Some(mut compiler) = compiler() else {
        return;
    };
    for round in 1..=6000u64 {
        let mut r = Random(round.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut expected = Board::new(&mut r.clone());
        let mut actual = Board::new(&mut r);
        expected.map.mark(SOURCE.start, SOURCE.end);
        let mut direct = Direct {
            start: 0,
            board: &mut expected,
            left: None,
        };
        program(&mut r.clone(), &mut direct, None);
        let (pc, cost) = direct.left.unwrap();
        let now = direct.start + u64::from(cost);
        compiler.clear(&mut actual.map);
        let mut listing = String::new();
        let left = compiler
            .run(&mut actual, 0x100, 0, 1, |_, builder| {
                builder.source(SOURCE.start, SOURCE.end);
                program(&mut r, &mut Recording(builder), None);
                listing = format!("round {round}\n{builder:?}");
            })
            .unwrap();
        assert_eq!((left.pc, left.now), (pc, now), "{listing}");
        assert_eq!(actual.registers, expected.registers, "{listing}");
        assert_eq!(actual.seen, expected.seen, "{listing}");
        assert!(actual.ram == expected.ram, "{listing}");
        assert!(actual.scratch == expected.scratch, "{listing}");
    }
}

#[test]
fn blocks_that_go_to_each_other_compute_the_same() {
    const BLOCKS: u64 = 3;
    let Some(mut compiler) = compiler() else {
        return;
    };
    for round in 1..=2000u64 {
        let seed = round.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut expected = Board::new(&mut Random(seed));
        let mut actual = Board::new(&mut Random(seed));
        // Each block has its own program, and leads to the next in a circle.
        let block = |n: u64| {
            let next = 0x100 + 4 * ((n + 1) % BLOCKS) as u32;
            (Random(seed ^ ((n + 1) << 40 | 1)), Some(next))
        };
        let mut end = 0;
        for n in 0..8 * BLOCKS {
            let mut direct = Direct {
                start: end,
                board: &mut expected,
                left: None,
            };
            let (mut r, next) = block(n % BLOCKS);
            program(&mut r, &mut direct, next);
            end = direct.start + u64::from(direct.left.unwrap().1);
        }

        compiler.clear(&mut actual.map);
        let (mut pc, mut now) = (0x100, 0);
        while now < end {
            let left = compiler.run(&mut actual, pc, now, end, |_, builder| {
                let (mut r, next) = block(u64::from(pc - 0x100) / 4);
                program(&mut r, &mut Recording(builder), next);
            });
            assert_usual_arithmetic();
            let left = left.unwrap();
            (pc, now) = (left.pc, left.now);
        }

        assert_eq!((pc, now), (0x100, end), "round {round}");
        assert_eq!(actual.registers, expected.registers, "round {round}");
        assert_eq!(actual.seen, expected.seen, "round {round}");
        assert!(actual.ram == expected.ram, "round {round}");
        assert!(actual.scratch == expected.scratch, "round {round}");
    }
}

#[test]
fn hosts_agree_about_floating_point() {
    let Some(mut compiler) = compiler() else {
        return;
    };
    let mut r = Random(7);
    let mut board = Board::new(&mut r);
    let mut pc = 0;
    for op in FLOAT_OPS {
        for mode in 0..4 {
            let mode = FloatMode {
                toward_zero: mode & 1 != 0,
                flush: mode & 2 != 0,
            };
            pc += 4;
            for _ in 0..20_000 {
                let args = [r.float(), r.float(), r.float()];
                board.registers[..3].copy_from_slice(&args);
                compiler.run(&mut board, pc, 0, 1, |_, builder| {
                    let args = [0, 1, 2].map(|slot| builder.get(slot));
                    builder.set(3, builder.float(op, mode, args));
                    builder.exit(Sym::Imm(0), 1, None);
                });
                let (actual, expected) = (board.registers[3], mode.apply(op, args));
                assert_eq!(actual, expected, "{op:?} {mode:?} {args:08x?}");
            }
        }
    }
    for mode in [
        FloatMode::default(),
        FloatMode {
            toward_zero: true,
            flush: true,
        },
    ] {
        pc += 4;
        for _ in 0..50_000 {
            let args: [u32; 8] = std::array::from_fn(|_| r.float());
            board.registers[..8].copy_from_slice(&args);
            compiler.run(&mut board, pc, 0, 1, |_, builder| {
                let terms = [0, 2, 4, 6].map(|i| [builder.get(i), builder.get(i + 1)]);
                builder.set(8, builder.dot(mode, &terms));
                builder.exit(Sym::Imm(0), 1, None);
            });
            let expected = mode.dot(args.as_chunks().0);
            assert_eq!(board.registers[8], expected, "{mode:?} {args:08x?}");
        }
    }
    assert_usual_arithmetic();
}

// Counts slot 1 down to zero from block 0x100, adding to slot 2 in block 0x200.
fn two_blocks(pc: u32, builder: &Builder, through_register: bool) {
    let one = Sym::Imm(1);
    builder.source(pc, pc + 4);
    match pc {
        0x100 => {
            let left = builder.get(1);
            builder.exit_if(left.equals(Sym::Imm(0)), 0x300, 1, None);
            builder.set(1, left.wrapping_sub(one));
            let next = if through_register {
                builder.get(3)
            } else {
                Sym::Imm(0x200)
            };
            builder.exit(next, 1, None);
        }
        0x200 => {
            builder.set(2, builder.get(2).wrapping_add(one));
            builder.exit(Sym::Imm(0x100), 1, None);
        }
        _ => {}
    }
}

fn count(compiler: &mut Compiler, board: &mut Board, through_register: bool) {
    let (mut pc, mut now) = (0x100, 0);
    while let Some(left) = compiler.run(board, pc, now, 1 << 20, |_, builder| {
        two_blocks(pc, builder, through_register);
    }) {
        (pc, now) = (left.pc, left.now);
    }
    assert_eq!(pc, 0x300);
}

#[test]
fn blocks_go_straight_to_each_other() {
    let Some(mut compiler) = compiler() else {
        return;
    };
    for through_register in [false, true] {
        let mut board = Board::new(&mut Random(1));
        board.registers[1..4].copy_from_slice(&[10_000, 0, 0x200]);
        compiler.clear(&mut board.map);
        let before = compiler.stats().runs;
        count(&mut compiler, &mut board, through_register);
        assert_eq!(board.registers[1..3], [0, 10_000]);
        assert!(compiler.stats().runs - before < 10);
    }
}

#[test]
fn a_changed_block_is_made_again_wherever_it_was_reached_from() {
    let Some(mut compiler) = compiler() else {
        return;
    };
    for through_register in [false, true] {
        let mut board = Board::new(&mut Random(1));
        board.registers[1..4].copy_from_slice(&[100, 0, 0x200]);
        compiler.clear(&mut board.map);
        count(&mut compiler, &mut board, through_register);
        let blocks = compiler.stats().blocks;
        board.write(0, 0x204, 4, 0); // Beside it: nothing changes.
        board.registers[1] = 100;
        count(&mut compiler, &mut board, through_register);
        assert_eq!(compiler.stats().blocks, blocks);
        board.write(0, 0x200, 4, 0);
        board.registers[1] = 100;
        count(&mut compiler, &mut board, through_register);
        assert_eq!(compiler.stats().blocks, blocks + 1);
        assert_eq!(board.registers[2], 300);
    }
}

#[test]
fn generated_code_notices_that_it_overwrites_generated_code() {
    let Some(mut compiler) = compiler() else {
        return;
    };
    let mut board = Board::new(&mut Random(1));
    board.registers[1] = 0x204;
    let write = |compiler: &mut Compiler, board: &mut Board| {
        // Goes round until the time is up, unless its write matters.
        compiler.run(board, 0x100, 0, 1000, |_, builder| {
            builder.source(0x100, 0x104);
            let ram = access(Width::Word, Some(0), 0);
            builder.store(builder.get(1), Sym::Imm(0), ram);
            builder.exit(Sym::Imm(0x100), 1, None);
        })
    };
    let block = |_: &mut Board, builder: &Builder| {
        builder.source(0x200, 0x204);
        builder.exit(Sym::Imm(0x100), 1, None);
    };
    write(&mut compiler, &mut board);
    compiler.run(&mut board, 0x200, 0, 1, block);
    // Beside the block, on the same page.
    assert_eq!(write(&mut compiler, &mut board).unwrap().now, 1000);
    assert!(!board.map.is_stale());
    board.registers[1] = 0x200;
    assert_eq!(write(&mut compiler, &mut board).unwrap().now, 1);
    assert!(board.map.is_stale());
    compiler.run(&mut board, 0x200, 0, 1, block);
    assert_eq!(compiler.stats().discarded, 1);
    assert_eq!(compiler.stats().blocks, 3);
}

#[test]
fn a_block_ends_when_the_time_is_up() {
    let Some(mut compiler) = compiler() else {
        return;
    };
    let mut board = Board::new(&mut Random(1));
    let left = compiler
        .run(&mut board, 0x100, 1000, 1500, |_, builder| {
            builder.exit(Sym::Imm(0x100), 7, None);
        })
        .unwrap();
    assert_eq!(left.pc, 0x100);
    // The first run has to come back to be linked to itself.
    assert_eq!(left.now, 1007);
    let left = compiler
        .run(&mut board, 0x100, 1007, 1500, |_, _| unreachable!())
        .unwrap();
    assert!((1500..1507).contains(&left.now), "{}", left.now);
}

#[test]
fn a_computed_address_that_was_never_run_comes_back() {
    let Some(mut compiler) = compiler() else {
        return;
    };
    // Odd ones look the most like an entry that is not in use.
    for target in (0..64).chain([u32::MAX, u32::MAX - 3]) {
        let mut board = Board::new(&mut Random(1));
        board.registers[1] = target;
        compiler.clear(&mut board.map);
        let left = compiler.run(&mut board, 0x100, 0, 1000, |_, builder| {
            builder.exit(builder.get(1), 1, None);
        });
        assert_eq!(left.map(|left| (left.pc, left.now)), Some((target, 1)));
    }
}

#[test]
fn a_long_block_takes_as_long_as_it_says() {
    let Some(mut compiler) = compiler() else {
        return;
    };
    let mut board = Board::new(&mut Random(1));
    for (pc, cost) in [(0x100, 4095), (0x104, 4096), (0x108, 1_000_001)] {
        let left = compiler.run(&mut board, pc, 0, 1, |_, builder| {
            builder.exit(Sym::Imm(0x200), cost, None);
        });
        assert_eq!(left.unwrap().now, cost.into());
    }
}

#[test]
fn a_block_beyond_what_branches_reach_is_refused() {
    let Some(mut compiler) = compiler() else {
        return;
    };
    let mut board = Board::new(&mut Random(1));
    board.registers[1] = DEVICE;
    let left = compiler.run(&mut board, 0x100, 0, 1, |_, builder| {
        for at in 0..60_000 {
            let ram = access(Width::Word, Some(0), at);
            let value = builder.load(builder.get(1), false, ram);
            builder.set(2, value);
        }
        builder.exit(Sym::Imm(0x200), 1, None);
    });
    assert_eq!(left, None);
    // The rest still works.
    let left = compiler.run(&mut board, 0x200, 0, 1, |_, builder| {
        builder.exit(Sym::Imm(0x300), 1, None);
    });
    assert_eq!(left.unwrap().pc, 0x300);
}

#[test]
fn addresses_that_we_decline_do_not_pile_up() {
    let Some(mut compiler) = compiler() else {
        return;
    };
    let mut board = Board::new(&mut Random(1));
    let before = compiler.stats().emptied;
    for _ in 0..200_000 {
        let left = compiler.run(&mut board, 0x100, 0, 1, |_, builder| {
            builder.source(0x100, 0x104);
        });
        assert_eq!(left, None);
        board.write(0, 0x100, 4, 0);
    }
    assert!(compiler.stats().emptied > before);
}

#[test]
fn an_estimate_follows_registers_from_the_start_of_the_block() {
    let builder = Builder::new(SLOTS);
    let entry = [0x1000, 7];
    let index = builder.get(1).shl(Sym::Imm(2));
    let address = builder.get(0).wrapping_add(index);
    assert_eq!(builder.estimate(address, &entry), Some(0x101c));
    builder.set(0, address);
    let next = builder.get(0).wrapping_add(Sym::Imm(4));
    assert_eq!(builder.estimate(next, &entry), Some(0x1020));

    let loaded = builder.load(address, false, access(Width::Word, None, 0));
    assert_eq!(builder.estimate(loaded, &entry), None);
    let mark = builder.mark();
    builder.call_with(0, Sym::Imm(0), 0, &[], &[1]);
    assert_eq!(builder.estimate(builder.get(1), &entry), None);
    builder.rewind(mark);
    assert_eq!(builder.estimate(index, &entry), Some(28));
}

#[test]
fn marks_can_be_gone_back_to_one_after_another() {
    let builder = Builder::new(SLOTS);
    let entry = [0x1000, 7];
    let estimate = |slot| builder.estimate(builder.get(slot), &entry);
    let start = builder.mark();
    builder.set(0, Sym::Imm(1));
    builder.set(1, builder.get(1).wrapping_add(Sym::Imm(1)));
    let changed = builder.mark();
    builder.set(0, Sym::Imm(2));
    builder.set(0, Sym::Imm(3));
    builder.call_with(0, Sym::Imm(0), 0, &[0], &[1]);
    assert_eq!((estimate(0), estimate(1)), (Some(3), None));

    builder.rewind(changed);
    assert_eq!((estimate(0), estimate(1)), (Some(1), Some(8)));
    builder.set(0, Sym::Imm(4));
    builder.rewind(start);
    assert!(builder.is_untouched(0) && builder.is_untouched(1));
    assert_eq!((estimate(0), estimate(1)), (Some(0x1000), Some(7)));
}

#[test]
#[cfg(generates)]
#[should_panic(expected = "without an exit")]
fn a_block_has_to_end() {
    let mut board = Board::new(&mut Random(1));
    compiler().unwrap().run(&mut board, 0x100, 0, 1, |_, b| {
        b.call(0, Sym::Imm(0), 0);
    });
}

#[test]
#[cfg(generates)]
#[should_panic(expected = "without an exit")]
fn a_block_has_to_end_even_if_a_branch_may_leave_it() {
    let mut board = Board::new(&mut Random(1));
    compiler().unwrap().run(&mut board, 0x100, 0, 1, |_, b| {
        b.exit_if(b.get(1).is_zero(), 0x1234, 1, None);
    });
}

#[test]
#[should_panic(expected = "no slot 100")]
fn an_exit_cannot_write_beyond_the_registers() {
    Builder::new(SLOTS).exit(Sym::Imm(0), 1, Some((SLOTS, Sym::Imm(1))));
}

// Changes the code at 0x200 during one of the calls that it gets, as a
// transfer that a device starts could.
struct Changing {
    board: Board,
    calls: u32,
}

impl Changing {
    fn called(&mut self) -> u32 {
        self.calls += 1;
        if self.calls == 11 {
            self.board.write(0, 0x200, 4, 1);
        }
        0
    }
}

impl Machine for Changing {
    fn registers(&mut self) -> &mut [u32] {
        self.board.registers()
    }
    fn region(&mut self, index: usize) -> &mut [u8] {
        self.board.region(index)
    }
    fn code_map(&mut self) -> &mut CodeMap {
        self.board.code_map()
    }
    fn load(&mut self, _: &mut Clock<'_>, _: u32, _: u32, _: u8) -> u32 {
        self.called()
    }
    fn store(&mut self, _: &mut Clock<'_>, _: u32, _: u32, _: u32) {
        self.called();
    }
    fn call(&mut self, _: &mut Clock<'_>, _: u32, _: u32) -> u32 {
        self.called()
    }
}

#[test]
fn code_that_changes_during_any_call_does_not_run_again() {
    for how in ["load", "store", "call"] {
        let Some(mut compiler) = compiler() else {
            return;
        };
        let mut machine = Changing {
            board: Board::new(&mut Random(1)),
            calls: 0,
        };
        machine.board.write(0, 0x200, 4, 0);
        machine.board.registers[2] = 0;
        let (mut pc, mut now) = (0x100, 0);
        while now < 1000 {
            let left = compiler
                .run(&mut machine, pc, now, 1000, |machine, b| {
                    b.source(pc, pc + 4);
                    if pc == 0x200 {
                        // The word in memory is what to add.
                        let n = machine.board.read(0, pc, 4);
                        b.set(2, b.get(2).wrapping_add(Sym::Imm(n)));
                        return b.exit(Sym::Imm(0x100), 1, None);
                    }
                    let access = access(Width::Word, None, 0);
                    match how {
                        "load" => drop(b.load(Sym::Imm(DEVICE), false, access)),
                        "store" => b.store(Sym::Imm(DEVICE), Sym::Imm(0), access),
                        _ => drop(b.call(0, Sym::Imm(0), 0)),
                    }
                    b.exit(Sym::Imm(0x200), 1, None);
                })
                .unwrap();
            (pc, now) = (left.pc, left.now);
        }
        // Ten turns of 500 came before the change.
        assert_eq!(machine.board.registers[2], 490, "{how}");
    }
}

// Gives up its RAM during a call, but keeps it, so that nothing dangles.
struct Moving {
    board: Board,
    old: Vec<Vec<u8>>,
}

impl Machine for Moving {
    fn registers(&mut self) -> &mut [u32] {
        self.board.registers()
    }
    fn region(&mut self, index: usize) -> &mut [u8] {
        self.board.region(index)
    }
    fn code_map(&mut self) -> &mut CodeMap {
        self.board.code_map()
    }
    fn load(&mut self, _: &mut Clock<'_>, _: u32, _: u32, _: u8) -> u32 {
        0
    }
    fn store(&mut self, _: &mut Clock<'_>, _: u32, _: u32, _: u32) {}
    fn call(&mut self, _: &mut Clock<'_>, _: u32, _: u32) -> u32 {
        let new = self.board.ram.clone();
        self.old.push(std::mem::replace(&mut self.board.ram, new));
        0
    }
}

// The panic ends the process, so this runs in one of its own.
#[test]
fn a_machine_cannot_replace_its_memory_during_a_call() {
    const CHILD: &str = "RECOMPILER_TEST_REPLACES_MEMORY";
    if std::env::var_os(CHILD).is_some() {
        let mut machine = Moving {
            board: Board::new(&mut Random(1)),
            old: Vec::new(),
        };
        compiler().unwrap().run(&mut machine, 0x100, 0, 1, |_, b| {
            b.call(0, Sym::Imm(0), 0);
            b.store(Sym::Imm(16), Sym::Imm(1), access(Width::Word, Some(0), 0));
            b.exit(Sym::Imm(0), 1, None);
        });
        return;
    }
    if compiler().is_none() {
        return;
    }
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::a_machine_cannot_replace_its_memory_during_a_call",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(!child.status.success());
    let said = String::from_utf8_lossy(&child.stderr);
    assert!(said.contains("replaced its memory"), "{said}");
}
