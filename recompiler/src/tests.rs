//! What every host has to get right, with a guest that has no instructions of
//! its own. Random programs run once as plain arithmetic and once generated.

use crate::{Access, Builder, Clock, CodeMap, Compiler, Int, Layout, Machine, Region, Sym, Width};
use retroflux_cpu::Word;

const RAM: u32 = 1 << 16;
const SLOTS: usize = 40;
// Region 1 starts here, and nothing at all is at `DEVICE`.
const SCRATCH: u32 = 0x1f80_0000;
const DEVICE: u32 = 0x4000_0000;

struct Board {
    registers: Vec<u32>,
    ram: Vec<u8>,
    scratch: Vec<u8>,
    map: CodeMap,
    seen: Vec<(u64, u32, u32, u32)>,
}

impl Board {
    fn new(r: &mut Random) -> Self {
        Self {
            registers: (0..SLOTS).map(|_| r.value()).collect(),
            ram: (0..RAM).map(|_| r.next() as u8).collect(),
            scratch: (0..1024).map(|_| r.next() as u8).collect(),
            map: CodeMap::new(RAM as usize),
            seen: Vec::new(),
        }
    }

    fn at(&mut self, address: u32, width: u32) -> Option<&mut [u8]> {
        let offset = (address & !(width - 1)) as usize;
        if address & 0x7f80_0000 == 0 {
            Some(&mut self.ram[offset & (RAM as usize - 1)..][..width as usize])
        } else if address & 0x7fff_fc00 == SCRATCH {
            Some(&mut self.scratch[offset & 1023..][..width as usize])
        } else {
            None
        }
    }

    // At `now`, as seen by the guest.
    fn read(&mut self, now: u64, address: u32, width: u32) -> u32 {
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
        self.write(clock.now(), address, width, value);
    }
    fn call(&mut self, clock: &mut Clock<'_>, id: u32, arg: u32) -> u32 {
        self.answer(clock.now(), id, arg)
    }
}

fn layout() -> Layout {
    Layout {
        slots: SLOTS,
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
                size: 1024,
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
}

/// Where a program's effects go: into a block, or straight to the board.
trait Stage<I: Int> {
    fn get(&mut self, slot: usize) -> I;
    fn set(&mut self, slot: usize, value: I);
    fn load(&mut self, address: I, width: Width, signed: bool, region: Option<u8>, at: u32) -> I;
    fn store(&mut self, address: I, value: I, width: Width, region: Option<u8>, at: u32);
    fn call(&mut self, id: u32, arg: I, at: u32) -> I;
    /// Returns true if nothing after this counts.
    fn leave_if(&mut self, flag: I::Flag, target: u32, cost: u32, last: (usize, I)) -> bool;
    fn leave(&mut self, target: I, cost: u32);
}

struct Recording<'b>(&'b Builder);

fn access(width: Width, region: Option<u8>, clock: u32) -> Access {
    Access {
        width,
        region,
        clock,
        note: 0xa5,
    }
}

impl<'b> Stage<Sym<'b>> for Recording<'b> {
    fn get(&mut self, slot: usize) -> Sym<'b> {
        self.0.get(slot)
    }
    fn set(&mut self, slot: usize, value: Sym<'b>) {
        self.0.set(slot, value);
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
    fn call(&mut self, id: u32, arg: Sym<'b>, at: u32) -> Sym<'b> {
        self.0.call(id, arg, at)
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
    board: &'a mut Board,
    left: Option<(u32, u32)>,
}

impl Stage<u32> for Direct<'_> {
    fn get(&mut self, slot: usize) -> u32 {
        self.board.registers[slot]
    }
    fn set(&mut self, slot: usize, value: u32) {
        self.board.registers[slot] = value;
    }
    fn load(&mut self, address: u32, width: Width, signed: bool, _: Option<u8>, at: u32) -> u32 {
        let value = self.board.read(at.into(), address, width.bytes());
        match (width, signed) {
            (Width::Byte, true) => value as i8 as u32,
            (Width::Byte, false) => value & 0xff,
            (Width::Half, true) => value as i16 as u32,
            (Width::Half, false) => value & 0xffff,
            (Width::Word, _) => value,
        }
    }
    fn store(&mut self, address: u32, value: u32, width: Width, _: Option<u8>, at: u32) {
        self.board.write(at.into(), address, width.bytes(), value);
    }
    fn call(&mut self, id: u32, arg: u32, at: u32) -> u32 {
        self.board.answer(at.into(), id, arg)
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

// Both runs draw the same numbers, so they do the same things.
fn program<I: Int>(r: &mut Random, stage: &mut impl Stage<I>) {
    let mut values = vec![stage.get(0)];
    let length = 1 + r.below(80);
    for at in 1..=length {
        let (a, b) = (pick(r, &values), pick(r, &values));
        let slot = r.below(SLOTS as u32) as usize;
        let width = [Width::Byte, Width::Half, Width::Word][r.below(3) as usize];
        // Where it is, and where it is expected. They can differ.
        let place = [0, 0, 0x8000_0000, SCRATCH, DEVICE][r.below(5) as usize];
        let region = [Some(0), Some(0), Some(1), None][r.below(4) as usize];
        let offset = a & I::constant(0x3ff & !(width.bytes() - 1));
        let address = if r.below(6) == 0 {
            I::constant(place + r.below(256) * 4)
        } else {
            offset.wrapping_add(I::constant(place))
        };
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
                if stage.leave_if(flag, 0x1000 + at * 4, at, (slot, b)) {
                    return;
                }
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
    stage.leave(target, length + 1);
}

fn compiler() -> Option<Compiler> {
    let made = Compiler::new(layout());
    assert_eq!(made.is_some(), cfg!(generates));
    made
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
        let mut direct = Direct {
            board: &mut expected,
            left: None,
        };
        program(&mut r.clone(), &mut direct);
        let (pc, cost) = direct.left.unwrap();
        compiler.clear(&mut actual.map);
        let mut listing = String::new();
        let left = compiler
            .run(&mut actual, 0x100, 0, 1, |_, builder| {
                program(&mut r, &mut Recording(builder));
                listing = format!("round {round}\n{builder:?}");
            })
            .unwrap();
        assert_eq!((left.pc, left.now), (pc, cost.into()), "{listing}");
        assert_eq!(actual.registers, expected.registers, "{listing}");
        assert_eq!(actual.seen, expected.seen, "{listing}");
        assert!(actual.ram == expected.ram, "{listing}");
        assert!(actual.scratch == expected.scratch, "{listing}");
    }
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
