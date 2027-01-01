// SPDX-License-Identifier: GPL-2.0-or-later
//! Generated code against the interpreter, on the same programs.
use super::record::can_overflow;
use super::*;
use crate::cpu::{BatchBus, Bus, SLOTS};
use retroflux_recompiler::Patience;

const PROGRAM: u32 = 0x1_0000;
const DATA: u32 = 0x4_0000;
// Control of the DMA channel for the disc.
const TRANSFER: u32 = 0x1f80_10b8;

struct Board {
    ram: Vec<u8>,
    scratch: Vec<u8>,
    patches: Vec<u8>,
    map: CodeMap,
    // Device reads and writes, in order.
    device: Vec<(u32, u32, u32)>,
}

impl Board {
    fn new() -> Self {
        Self {
            ram: vec![0; 2 << 20],
            scratch: vec![0; 1024],
            patches: vec![0; PATCH_BYTES],
            map: CodeMap::new(2 << 20),
            device: Vec::new(),
        }
    }

    // With nothing compiled.
    fn copy(&self) -> Self {
        Self {
            ram: self.ram.clone(),
            scratch: self.scratch.clone(),
            patches: self.patches.clone(),
            device: self.device.clone(),
            ..Self::new()
        }
    }

    // Step over an instruction that traps, with its branch if it has one.
    fn place_handler(&mut self) {
        self.place(
            0x80,
            &[
                0x401f_6800, // mfc0 r31,cause
                0x401e_7000, // mfc0 r30,epc
                0x07e1_0002, // bgez r31,+2
                0x27de_0004, // addiu r30,r30,4
                0x27de_0004, // addiu r30,r30,4
                0x03c0_0008, // jr r30
                0x4200_0010, // rfe
            ],
        );
    }

    fn place(&mut self, at: u32, words: &[u32]) {
        for (i, word) in words.iter().enumerate() {
            self.write(at + i as u32 * 4, 4, *word);
        }
    }

    fn memory(&mut self, address: u32) -> Option<&mut [u8]> {
        match address {
            0..0x80_0000 => Some(&mut self.ram[address as usize & 0x1f_ffff..]),
            0x1f80_0000..0x1f80_0400 => Some(&mut self.scratch[address as usize & 1023..]),
            _ if is_patch(address) => Some(&mut self.patches[(address - PATCH_BASE) as usize..]),
            _ => None,
        }
    }
}

impl Bus for Board {
    fn read(&mut self, address: u32, width: u32) -> u32 {
        if let Some(memory) = self.memory(address) {
            return (0..width).fold(0, |n, i| n | u32::from(memory[i as usize]) << (8 * i));
        }
        let value = 0x8181_0000 | self.device.len() as u32;
        self.device.push((address, width, value));
        value
    }

    fn write(&mut self, address: u32, width: u32, value: u32) {
        if let Some(memory) = self.memory(address) {
            let width = width as usize;
            memory[..width].copy_from_slice(&value.to_le_bytes()[..width]);
            if address < 0x80_0000 {
                self.map.wrote(address & 0x1f_ffff);
            }
        } else {
            self.device.push((address, width, value));
            if address == TRANSFER {
                // As a disc would hand out its next words: addiu r9,r9,n.
                let word = 0x2529_0000 | self.device.len() as u32;
                self.write(PROGRAM + 0x18, 4, word);
            }
        }
    }
}

impl BatchBus for Board {
    fn accessed(&self) -> bool {
        false
    }
}

impl Compiled for Board {
    fn parts(&mut self) -> ([&mut [u8]; 3], Option<&mut CodeMap>) {
        let regions: [&mut [u8]; 3] = [&mut self.ram, &mut self.scratch, &mut self.patches];
        (regions, Some(&mut self.map))
    }

    fn now(&self) -> u64 {
        0
    }
}

// Uncached, so that both sides pay the same for every fetch.
fn cpu(registers: &[(usize, u32)]) -> Cpu {
    let mut cpu = Cpu {
        pc: 0xa000_0000 | PROGRAM,
        next: 0xa000_0004 | PROGRAM,
        ..Cpu::default()
    };
    cpu.cop0[SR] = COP2_ENABLE;
    for &(reg, value) in registers {
        cpu.registers.gpr[reg] = value;
    }
    cpu
}

struct Outcome {
    cycles: u64,
    board: Board,
    cpu: Cpu,
}

// The jump to itself that a program ends in.
fn end(program: &[u32], start: &Cpu) -> u32 {
    start.pc + (program.len() as u32 - 2) * 4
}

// Every program ends in a jump to itself.
fn interpret(program: &[u32], start: &Cpu) -> Outcome {
    let mut board = Board::new();
    board.place_handler();
    board.place(PROGRAM, program);
    let mut cpu = start.clone();
    let end = end(program, start);
    for _ in 0..20_000 {
        if cpu.pc == end && cpu.load.is_none() {
            break;
        }
        cpu.step(&mut board);
    }
    assert_eq!(cpu.pc, end, "the interpreter never finished");
    Outcome {
        cycles: cpu.cycles,
        board,
        cpu,
    }
}

fn recompile(program: &[u32], start: &Cpu) -> Option<Outcome> {
    let generated = run_blocks(program, start, eager()?);
    // Blocks that did not run often enough yet have to do exactly the same.
    let direct = run_blocks(program, start, patient(u32::MAX)?);
    assert_eq!(direct.cycles, generated.cycles, "{program:x?}");
    let registers = |outcome: &Outcome| outcome.cpu.registers;
    assert!(registers(&direct).gpr == registers(&generated).gpr);
    assert!(registers(&direct).lines == registers(&generated).lines);
    assert!(direct.board.ram == generated.board.ram);
    assert!(direct.board.scratch == generated.board.scratch);
    assert!(direct.board.patches == generated.board.patches);
    Some(generated)
}

/// Generates code for blocks that ran so many times.
fn patient(runs: u32) -> Option<Recompiler> {
    let mut recompiler = Recompiler::new(true)?;
    recompiler.compiler.set_patience(Patience {
        least: runs,
        most: runs,
        cycles: 1,
    });
    Some(recompiler)
}

fn eager() -> Option<Recompiler> {
    patient(0)
}

fn run_blocks(program: &[u32], start: &Cpu, mut recompiler: Recompiler) -> Outcome {
    let mut board = Board::new();
    board.place_handler();
    board.place(PROGRAM, program);
    let mut cpu = start.clone();
    let end = end(program, start);
    for _ in 0..20_000 {
        if cpu.pc == end && cpu.load.is_none() {
            break;
        }
        // One block, or whatever it links to within the same cycle.
        let deadline = cpu.cycles + 1;
        recompiler.run(&mut cpu, &mut board, deadline);
    }
    assert_eq!(cpu.pc, end, "the program never finished");
    Outcome {
        cycles: cpu.cycles,
        board,
        cpu,
    }
}

const LOOP: [u32; 2] = [0x1000_ffff, 0]; // b .; nop

fn compare(program: &[u32], start: &Cpu, name: &str) {
    let program: Vec<u32> = program.iter().copied().chain([0]).chain(LOOP).collect();
    let expected = interpret(&program, start);
    let Some(actual) = recompile(&program, start) else {
        return;
    };
    let listing = || {
        let words: Vec<String> = program.iter().map(|w| format!("{w:08x}")).collect();
        format!("{name}: {}", words.join(" "))
    };
    for reg in 0..SLOTS {
        assert_eq!(
            actual.cpu.registers.gpr[reg],
            expected.cpu.registers.gpr[reg],
            "register {reg} in {}",
            listing()
        );
    }
    assert!(
        actual.board.ram == expected.board.ram,
        "RAM in {}",
        listing()
    );
    assert!(
        actual.board.scratch == expected.board.scratch,
        "scratchpad in {}",
        listing()
    );
    assert!(
        actual.board.patches == expected.board.patches,
        "memory of patches in {}",
        listing()
    );
    assert_eq!(actual.board.device, expected.board.device, "{}", listing());
    for reg in 0..32 {
        assert_eq!(
            actual.cpu.registers.gte.read_data(reg),
            expected.cpu.registers.gte.read_data(reg),
            "geometry register {reg} in {}",
            listing()
        );
        assert_eq!(
            actual.cpu.registers.gte.read_control(reg),
            expected.cpu.registers.gte.read_control(reg),
            "geometry control register {reg} in {}",
            listing()
        );
    }
    for reg in [8, 12, 13, 14] {
        assert_eq!(
            actual.cpu.cop0[reg],
            expected.cpu.cop0[reg],
            "control register {reg} in {}",
            listing()
        );
    }
    let (a, b) = (actual.cycles, expected.cycles);
    // Overlap is lost between blocks. The length of a multiplication is a guess
    // unless its operand is known.
    // The trap handler is cached, which only the interpreter pays for.
    let slack = if actual.cpu.cop0[14] == 0 { 16 } else { 48 };
    assert!(
        a.abs_diff(b) <= slack + b / 4,
        "{a} cycles, not {b}, in {}",
        listing()
    );
}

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
    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len() as u32) as usize]
    }
}

// r26 points at RAM, r27 at the scratchpad, r28 at a device and r29 at the
// last word of RAM. Nothing else is used as a base, or changes them.
fn bases() -> [(usize, u32); 4] {
    [
        (26, 0x8000_0000 | DATA),
        (27, 0x1f80_0200),
        (28, 0x1f80_1c00),
        (29, 0x801f_fff0),
    ]
}

fn instruction(r: &mut Random) -> u32 {
    let (rs, rt, rd) = (r.below(12), r.below(12), r.below(12));
    let imm = r.pick(&[0, 1, 0x7fff, 0x8000, 0xffff, 0xfff0, r.0 as u32 & 0xffff]);
    let base = r.pick(&[26, 26, 26, 27, 27, 28, 29]);
    let i = |op: u32, rs: u32, rt: u32, imm: u32| op << 26 | rs << 21 | rt << 16 | imm;
    match r.below(12) {
        0..=2 => i(r.pick(&[8, 9, 10, 11, 12, 13, 14, 15]), rs, rt, imm),
        3..=5 => {
            let function = r.pick(&[4, 6, 7, 32, 33, 34, 35, 36, 37, 38, 39, 42, 43]);
            rs << 21 | rt << 16 | rd << 11 | function
        }
        6 => rt << 16 | rd << 11 | r.below(32) << 6 | r.pick(&[0, 2, 3]),
        7 => rs << 21 | rt << 16 | r.pick(&[24, 25, 26, 27]),
        8 => match r.below(2) {
            0 => rd << 11 | r.pick(&[16, 18]),
            _ => rs << 21 | r.pick(&[17, 19]),
        },
        9 => {
            let (op, step) = r.pick(&[
                (32, 1),
                (36, 1),
                (33, 2),
                (37, 2),
                (35, 4),
                (34, 1),
                (38, 1),
            ]);
            i(op, base, rt, r.below(16 / step) * step)
        }
        10 => {
            let (op, step) = r.pick(&[(40, 1), (41, 2), (43, 4), (42, 1), (46, 1)]);
            i(op, base, rt, r.below(16 / step) * step)
        }
        _ => {
            let register = r.below(32);
            match r.below(8) {
                0 => 0x4800_0000 | rt << 16 | register << 11, // mfc2
                1 => 0x4880_0000 | rt << 16 | register << 11, // mtc2
                4 => 0x4840_0000 | rt << 16 | register << 11, // cfc2
                5 => 0x48c0_0000 | rt << 16 | register << 11, // ctc2
                // A command, with any of its options.
                6 | 7 => 0x4a00_0000 | r.next() & 0x01ff_ffff,
                2 => i(50, 26, register, r.below(4) * 4), // lwc2
                _ => i(58, 26, register, r.below(4) * 4), // swc2
            }
        }
    }
}

#[test]
fn random_programs_agree() {
    let mut r = Random(0x1234_5678_9abc_def1);
    for round in 0..4000 {
        let mut start: Vec<(usize, u32)> = bases().into();
        for reg in 1..12 {
            let value = r.pick(&[0, 1, 2, 31, 0x7fff_ffff, 0x8000_0000, u32::MAX, r.0 as u32]);
            start.push((reg, value));
        }
        let length = 1 + r.below(100);
        let mut program: Vec<u32> = (0..length).map(|_| instruction(&mut r)).collect();
        // Forward branches, so that every program ends.
        let mut at = 0;
        while at + 2 < program.len() {
            if r.below(8) == 0 {
                let most = (program.len() - at - 1).min(12) as u32;
                let (rs, rt, offset) = (r.below(12), r.below(12), 1 + r.below(most));
                program[at] = match r.below(6) {
                    0 => 4 << 26 | rs << 21 | rt << 16 | offset,
                    1 => 5 << 26 | rs << 21 | rt << 16 | offset,
                    2 => 6 << 26 | rs << 21 | offset,
                    3 => 7 << 26 | rs << 21 | offset,
                    n => 1 << 26 | rs << 21 | (n - 4) << 16 | offset,
                };
                at += 1;
            }
            at += 1;
        }
        compare(&program, &cpu(&start), &format!("round {round}"));
    }
}

#[test]
fn loops_link_to_themselves() {
    let program = [
        0x2408_0064, // li r8,100
        0x0109_4821, // addu r9,r8,r9
        0xaf49_0000, // sw r9,0(r26)
        0x8f4a_0000, // lw r10,0(r26)
        0x2508_ffff, // addiu r8,r8,-1
        0x1500_fffb, // bne r8,r0,-5
        0x016a_5821, // addu r11,r11,r10
    ];
    compare(&program, &cpu(&bases()), "loop");
}

#[test]
fn calls_return_through_a_register() {
    let program = [
        0x0c00_0000 | (PROGRAM / 4 + 6), // jal
        0x2408_0001,                     // li r8,1
        0x0c00_0000 | (PROGRAM / 4 + 6), // jal
        0x2508_0004,                     // addiu r8,r8,4
        0x1000_0004,                     // b past the function
        0,
        0x03e0_0008, // jr ra
        0x2508_0010, // addiu r8,r8,16
        0,
    ];
    compare(&program, &cpu(&bases()), "calls");
}

#[test]
fn a_branch_target_sees_the_value_before_a_load_in_the_slot() {
    let program = [
        0x2408_0007, // li r8,7
        0x1000_0002, // b +2
        0x8f48_0000, // lw r8,0(r26)
        0,
        0x0100_4821, // move r9,r8
        0x0100_5021, // move r10,r8
    ];
    compare(&program, &cpu(&bases()), "slot load");
}

#[test]
fn overflow_traps_even_at_the_start_of_a_block() {
    // Exceptions go to RAM at 0x80, where only the interpreter's return counts.
    let program = [0x0128_4020, 0]; // add r8,r9,r8
    let mut start = cpu(&[(8, 1), (9, i32::MAX as u32)]);
    let mut board = Board::new();
    board.place(PROGRAM, &program);
    let Some(mut recompiler) = eager() else {
        return;
    };
    recompiler.run(&mut start, &mut board, 1);
    assert_eq!(start.cop0[13] >> 2 & 31, 12);
    assert_eq!(start.cop0[14], 0xa000_0000 | PROGRAM);
    assert_eq!(start.registers.gpr[8], 1);
}

#[test]
fn overwritten_code_runs_as_written() {
    let Some(mut recompiler) = eager() else {
        return;
    };
    // r9 += 1, until something else is written there.
    let program = [0x2529_0001, 0x1000_fffe, 0]; // addiu r9,r9,1; b -2; nop
    let mut board = Board::new();
    board.place(PROGRAM, &program);
    let mut cpu = cpu(&[]);
    recompiler.run(&mut cpu, &mut board, 1000);
    let before = cpu.registers.gpr[9];
    assert!(before > 10);
    assert_eq!(recompiler.stats().discarded, 0);
    board.write(PROGRAM, 4, 0x2529_0100); // addiu r9,r9,256
    let now = cpu.cycles;
    recompiler.run(&mut cpu, &mut board, now + 100);
    assert!(
        cpu.registers.gpr[9] >= before + 256,
        "{} after {before}",
        cpu.registers.gpr[9]
    );
    assert!(recompiler.stats().discarded > 0);
}

#[test]
fn code_can_overwrite_what_comes_next() {
    // Store a new instruction over the loop's own body from inside it.
    let program = [
        0x3c08_2529, // lui r8,0x2529
        0x3508_0100, // ori r8,r8,0x100 (addiu r9,r9,256)
        0x3c0a_8001, // lui r10,0x8001
        0x2529_0001, // addiu r9,r9,1   <- replaced
        0xad48_000c, // sw r8,12(r10)
        0x292b_0200, // slti r11,r9,512
        0x1560_fffc, // bne r11,r0,-4
        0,
    ];
    compare(&program, &cpu(&bases()), "self-modifying loop");
}

#[test]
fn code_can_overwrite_what_comes_later_in_the_same_block() {
    let program = [
        0x3c08_2529, // lui r8,0x2529
        0x3508_0100, // ori r8,r8,0x100 (addiu r9,r9,256)
        0x3c0a_8001, // lui r10,0x8001
        0xad48_0018, // sw r8,24(r10)
        0,
        0,
        0x2529_0001, // addiu r9,r9,1   <- replaced
    ];
    compare(&program, &cpu(&bases()), "overwrites ahead");

    // Through a mirror of RAM.
    let mut mirrored = program;
    mirrored[2] = 0x3c0a_8021;
    compare(&mirrored, &cpu(&bases()), "overwrites ahead in a mirror");

    // From the geometry unit.
    let mut geometry = program;
    geometry[3] = 0x4888_0000; // mtc2 r8,$0
    geometry[4] = 0xe940_0018; // swc2 $0,24(r10)
    compare(&geometry, &cpu(&bases()), "geometry overwrites ahead");

    // As far as a block reaches, with a branch in every other place.
    let mut far = program[..4].to_vec();
    far.extend([0x1400_0001, 0].repeat(45)); // bne r0,r0,+1; nop
    far[3] = 0xad48_0000 + far.len() as u32 * 4;
    far.push(program[6]);
    compare(&far, &cpu(&bases()), "overwrites far ahead");
}

#[test]
fn a_transfer_over_the_code_that_starts_it_happens_once() {
    let program = [
        0x3c08_1100, // lui r8,0x1100
        0x3c0a_1f80, // lui r10,0x1f80
        0xad48_10b8, // sw r8,0x10b8(r10)
        0,
        0,
        0,
        0x2529_0100, // addiu r9,r9,256 <- replaced
    ];
    compare(&program, &cpu(&bases()), "known address");
    // Where the recorder cannot tell the address.
    let mut computed = program;
    computed[1] = 0;
    let bases: Vec<_> = bases().into_iter().chain([(10, 0x1f80_0000)]).collect();
    compare(&computed, &cpu(&bases), "computed address");
}

#[test]
fn a_second_load_cancels_the_first_after_a_branch() {
    let program = [
        0x240a_0007, // li r10,7
        0x1000_0002, // b +2
        0x8f4a_0000, // lw r10,0(r26)
        0,
        0x834a_0007, // lb r10,7(r26)
        0x0140_4821, // move r9,r10
        0x0140_5821, // move r11,r10
    ];
    compare(&program, &cpu(&bases()), "cancelled load");
}

#[test]
fn a_load_that_adds_to_another_shows_neither_to_the_next_instruction() {
    let program = [
        0x9b49_000c, // lwr r9,12(r26)
        0x9b89_0008, // lwr r9,8(r28)
        0x0120_4021, // move r8,r9
        0x0120_5021, // move r10,r9
    ];
    let mut start = bases().to_vec();
    start.push((9, 2));
    compare(&program, &cpu(&start), "load that adds");
}

#[test]
fn a_long_run_of_loads_takes_its_time() {
    // The same register, then two in turn.
    let one = [0x8f48_0000; 1000];
    let two: Vec<u32> = (0..1000).map(|i| 0x8f48_0000 | (i & 1) << 16).collect();
    compare(&one, &cpu(&bases()), "loads to one register");
    compare(&two, &cpu(&bases()), "loads to two registers");
}

#[test]
fn only_the_segments_with_memory_reach_memory() {
    // The base is computed, so the block has to find out where it is.
    let program = [
        0x0349_4021, // addu r8,r26,r9
        0xad0a_0000, // sw r10,0(r8)
        0x8d0b_0000, // lw r11,0(r8)
        0x0369_4021, // addu r8,r27,r9
        0xad0a_0000, // sw r10,0(r8)
        0x8d0c_0000, // lw r12,0(r8)
        0x0389_4021, // addu r8,r28,r9
        0xad0a_0000, // sw r10,0(r8)
        0x8d0d_0000, // lw r13,0(r8)
    ];
    for segment in 0..8 {
        let mut start = bases().to_vec();
        start[0].1 = DATA;
        start[2].1 = PATCH_BASE + 0x8_0000;
        start.extend([(9, segment << 29), (10, 0x1234_5678)]);
        compare(&program, &cpu(&start), &format!("segment {segment}"));
    }
}

#[test]
fn an_instruction_that_changed_sees_a_load_in_the_slot_land_late() {
    let start = cpu(&[
        (1, 0x0060_2021),
        (3, 5),
        (25, 0xa000_0000 | PROGRAM),
        (26, 0x8000_0000 | DATA),
    ]);
    // A branch to the last word, and one past it that is not taken.
    for branch in [0x1000_0001, 0x1020_0002] {
        let program = [
            0xaf21_000c, // sw   r1,12(r25)     over the last word
            branch,
            0x8f43_0000, // lw   r3,0(r26)
            0x0000_0000, // becomes addu r4,r3,zero
        ];
        compare(&program, &start, "late load");
    }
}

// Whatever a loaded state brings has to go on as it did when it was saved.
#[test]
fn a_new_recompiler_goes_on_exactly_as_the_old_one() {
    let mut r = Random(0x0dd_ba11_cafe_f00d);
    for round in 0..400 {
        let mut start: Vec<(usize, u32)> = bases().into();
        start.push((24, 6));
        for reg in 1..12 {
            start.push((reg, r.next()));
        }
        // Each time around, other memory is behind every base.
        let length = 4 + r.below(40);
        let mut program: Vec<u32> = (0..length).map(|_| instruction(&mut r)).collect();
        for at in (0..program.len().saturating_sub(8)).step_by(7) {
            program[at] = r.pick(&[4, 5]) << 26 | r.below(12) << 21 | r.below(12) << 16 | 3;
        }
        program.extend([
            0,
            0x0340_c825, // move r25,r26
            0x0360_d025, // move r26,r27
            0x0380_d825, // move r27,r28
            0x0320_e025, // move r28,r25
            0x2718_ffff, // addiu r24,r24,-1
        ]);
        let back = 0xffff - program.len() as u32;
        program.extend([0x1700_0000 | back, 0]); // bne r24,r0,start
        program.extend(LOOP);

        let (mut old, mut new) = (Vec::new(), Vec::new());
        let Some(mut recompiler) = eager() else {
            return;
        };
        let mut board = Board::new();
        board.place_handler();
        board.place(PROGRAM, &program);
        let mut cpu = if round % 2 == 0 {
            cpu(&start)
        } else {
            cached(&start)
        };
        let stops: Vec<u64> = (0..60).map(|_| u64::from(1 + r.below(120))).collect();
        let saved_at = r.below(30) as usize;
        let mut saved = None;
        let go = |cpu: &mut Cpu, board: &mut Board, by: &mut Recompiler, stop, log: &mut Vec<_>| {
            let deadline = cpu.cycles + stop;
            by.run(cpu, board, deadline);
            log.push((cpu.cycles, cpu.pc, cpu.registers.gpr, board.device.len()));
        };
        for (i, &stop) in stops.iter().enumerate() {
            if i == saved_at {
                saved = Some((cpu.clone(), board.copy()));
                old.clear();
            }
            go(&mut cpu, &mut board, &mut recompiler, stop, &mut old);
        }
        let (mut cpu, mut board) = saved.expect("saved during the run");
        // A state holds the cache itself, not our notes on it.
        cpu.recall_cache(|address| {
            let at = address as usize & 0x1f_ffff;
            u32::from_le_bytes(board.ram[at..at + 4].try_into().expect("a word"))
        });
        cpu.registers.lines.fill(0);
        cpu.note_cache();
        let mut recompiler = patient(round as u32 % 4).expect("worked before");
        for &stop in &stops[saved_at..] {
            go(&mut cpu, &mut board, &mut recompiler, stop, &mut new);
        }
        let differs = old.iter().zip(&new).position(|(a, b)| a != b);
        assert!(
            differs.is_none(),
            "round {round}: step {differs:?} after loading, at cycle {} and {}",
            old[differs.unwrap_or(0)].0,
            new[differs.unwrap_or(0)].0,
        );
    }
}

// How often generated code stops depends on what was compiled before, which a
// loaded state does not know.
#[test]
fn stopping_between_blocks_takes_no_time() {
    let program = [
        0x1000_0001, // b    the next block
        0,
        0x1000_0001, // b    the next block
        0,
        0,
        0x4080_1800, // mtc0 r0,bpc         for the interpreter
        0,
        LOOP[0],
        LOOP[1],
    ];
    // Time that two loads may still hide, one of them canceled.
    let mut start = cached(&[]);
    start.overlap[0] = 3;
    start.overlap[5] = 3;
    start.active = 5;
    let Some(mut recompiler) = eager() else {
        return;
    };
    let mut board = Board::new();
    board.place(PROGRAM, &program);
    let end = end(&program, &start);
    let mut run = |stride: u64| {
        let mut cpu = start.clone();
        while cpu.pc != end {
            let deadline = cpu.cycles + stride;
            recompiler.run(&mut cpu, &mut board, deadline);
        }
        cpu.cycles
    };

    let stopping = run(1);
    // Long enough for all blocks, but not for the loop at the end.
    let going_on = run(stopping - start.cycles);

    assert_eq!(going_on, stopping);
}

#[test]
fn misaligned_accesses_trap() {
    let i = |op: u32, rs: u32, rt: u32, imm: u32| op << 26 | rs << 21 | rt << 16 | imm;
    for (op, offsets) in [
        (33, &[1][..]),   // lh
        (37, &[1, 3]),    // lhu
        (35, &[1, 2, 3]), // lw
        (41, &[1, 3]),    // sh
        (43, &[1, 2, 3]), // sw
        (50, &[2]),       // lwc2
        (58, &[1]),       // swc2
    ] {
        for &offset in offsets {
            for base in 26..29 {
                let access = i(op, base, 4, offset);
                let programs: [&[u32]; 5] = [
                    &[0x2484_0001, access, 0x2484_0001], // addiu r4,r4,1 around it
                    // In the slot of a branch that is taken, and one that is not.
                    &[0x2484_0001, 0x1000_0002, access, 0x2484_0010, 0x2484_0100],
                    &[0x2484_0001, 0x1400_0002, access, 0x2484_0010, 0x2484_0100],
                    // While something else loads.
                    &[0x8f45_0004, access, 0x00a4_3021],
                    // From an address that the block knows.
                    &[0x3c08_8004, i(op, 8, 4, offset), 0x2484_0001],
                ];
                for program in programs {
                    let mut start = bases().to_vec();
                    start.extend([(4, 0x1234_5678), (5, 99)]);
                    compare(
                        program,
                        &cpu(&start),
                        &format!("op {op} at {base}+{offset}"),
                    );
                }
            }
        }
    }
}

#[test]
fn half_a_word_reaches_a_device_as_half_a_word() {
    // The base is computed, so the block has to find out where it is.
    for op in [34, 38, 42, 46] {
        for offset in 0..4 {
            let access = op << 26 | 8 << 21 | 4 << 16 | offset;
            let program = [0x0380_4021, access, 0, 0x2484_0001]; // move r8,r28
            let mut start = bases().to_vec();
            start.push((4, 0x1234_5678));
            compare(&program, &cpu(&start), &format!("op {op} at {offset}"));
        }
    }
}

fn assert_takes_as_long(program: &[u32], name: &str) {
    assert_takes_as_long_from(program, &cpu(&bases()), name);
}

fn assert_takes_as_long_from(program: &[u32], start: &Cpu, name: &str) {
    // Go to the loop, or the block before it would run it once.
    let to_loop = [0, 0x1000_0001, 0];
    let program: Vec<u32> = program.iter().copied().chain(to_loop).chain(LOOP).collect();
    let expected = interpret(&program, start).cycles;
    let Some(actual) = recompile(&program, start) else {
        return;
    };
    let actual = actual.cycles;
    assert!(
        actual.abs_diff(expected) <= 2,
        "{name}: {actual} cycles, not {expected}"
    );
}

#[test]
fn a_geometry_command_is_waited_for_in_the_next_block() {
    const NCCT: u32 = 0x4a00_003f;
    for (name, access) in [
        ("mfc2", 0x4808_7000),
        ("cfc2", 0x4848_f800),
        ("mtc2", 0x4888_0000),
        ("swc2", 0xeb4e_0000),
        ("command", 0x4a00_0006),
    ] {
        assert_takes_as_long(&[NCCT, 0x1000_0001, 0, access, 0, 0x4808_7000], name);
    }
    // Also when the interpreter ran one of the two.
    let refused = 0x4080_1800; // mtc0 r0,bpc
    assert_takes_as_long(&[NCCT, refused, 0x4808_7000], "interpreter next");
}

#[test]
fn a_load_for_the_geometry_unit_waits_for_it_first() {
    assert_takes_as_long(&[0x4a00_003f, 0xcb40_0000, 0, 0], "lwc2");
}

#[test]
fn the_scratchpad_takes_as_long_wherever_its_address_came_from() {
    for base in [0x0360_4021, 0x3c08_1f80] {
        let program = [base, 0x8d09_0000, 0, 0x2529_0001, 0x2529_0001, 0x2529_0001];
        assert_takes_as_long(&program, "scratchpad");
    }
}

#[test]
fn the_memory_of_patches_is_reached_directly_and_takes_as_long() {
    let at = 0x8000_0000 | PATCH_BASE;
    // Known from the start, computed, and constant.
    for base in [0, 0x0380_4021, 0x3c08_8080] {
        let from = if base == 0 { 28 } else { 8 };
        let store = 0xac0a_0010 | from << 21; // sw r10,16(from)
        let load = 0x8c09_0010 | from << 21; // lw r9,16(from)
        let program = [base, store, load, 0, 0, 0, 0, 0, 0];
        let start = cpu(&[(28, at), (10, 0x1234_5678)]);
        compare(&program, &start, "patch memory");
        assert_takes_as_long_from(&program, &start, "patch memory");
    }
}

#[test]
fn uncached_ram_reads_the_same_and_takes_as_long() {
    for steal in [0, 7] {
        let mut start = cpu(&[(25, 0xa000_0000 | DATA), (26, 0x8000_0000 | DATA)]);
        start.set_dma_cycle_steal(steal);
        for (name, load) in [
            ("lb", 0x8328_0003),
            ("lbu", 0x9328_0003),
            ("lh", 0x8728_0002),
            ("lhu", 0x9728_0002),
            ("lw", 0x8f28_0000),
            ("lwl", 0x8b28_0001),
            ("lwr", 0x9b28_0002),
            ("lwc2", 0xcb28_0000),
        ] {
            let program = [
                0x3c0a_89ab, // lui r10,0x89ab
                0x354a_cdef, // ori r10,r10,0xcdef
                0xaf4a_0000, // sw r10,0(r26)
                load,
                0x2529_0001, // addiu r9,r9,1
                0x4809_4000, // mfc2 r9,r8
            ];
            compare(&program, &start, name);
            assert_takes_as_long_from(&program, &start, &format!("{name}, steal {steal}"));
        }
    }
}

// As `cpu`, but where fetches go through the instruction cache.
fn cached(registers: &[(usize, u32)]) -> Cpu {
    let mut cpu = cpu(registers);
    cpu.enable_cache();
    cpu.pc -= 0x2000_0000;
    cpu.next -= 0x2000_0000;
    cpu
}

fn assert_cached_takes_as_long(program: &[u32], name: &str) {
    assert_takes_as_long_from(program, &cached(&bases()), name);
}

#[test]
fn fetches_that_miss_the_cache_take_time() {
    let add = 0x2508_0001; // addiu r8,r8,1
    assert_cached_takes_as_long(&[add; 40], "straight");
    // The first word that is fetched is not the first of its line.
    for skipped in 0..4 {
        let mut program = vec![0x1000_0000 | (3 + skipped), 0];
        program.extend([add; 20]);
        assert_cached_takes_as_long(&program, "into a line");
    }
    // Ten times around, from the cache.
    let mut program = vec![0x2409_000a]; // li r9,10
    program.extend([add; 9]);
    program.extend([0x2529_ffff, 0x1520_fff5, 0]); // addiu r9,r9,-1; bne r9,r0,-11
    assert_cached_takes_as_long(&program, "loop");
}

#[test]
fn code_that_shares_a_line_of_the_cache_takes_turns() {
    let mut program = vec![0x2409_000a, 0]; // li r9,10
    // j to the line 4 KiB further, which jumps back.
    let far = PROGRAM / 4 + 1024;
    program.extend([0x0800_0000 | far, 0, 0x2529_ffff, 0x1520_fffc, 0]);
    program.extend([0x1000_0000 | (1026 - 8), 0]); // b past both
    program.resize(1024, 0);
    program.extend([0x0800_0000 | (PROGRAM / 4 + 4), 0]);
    assert_cached_takes_as_long(&program, "conflict");
}

#[test]
fn a_miss_ends_the_time_that_a_load_hides() {
    for at in 0..8 {
        let mut program = vec![0x2508_0001; 16];
        program[at] = 0x8f42_0000; // lw r2,0(r26), which can hide the most
        assert_cached_takes_as_long(&program, "load before a miss");
    }
}

#[test]
fn a_flushed_line_is_fetched_again() {
    let mut program = vec![0x240c_0003]; // li r12,3
    program.extend([0x2508_0001; 11]);
    let control = |bits: u32| [0x3409_0000 | bits, 0xad69_0130]; // li r9,bits; sw r9,0x130(r11)
    program.push(0x3c0b_fffe); // lui r11,0xfffe
    program.extend(control(0x804));
    program.extend([0x3c0a_4001, 0x408a_6000, 0, 0]); // isolate
    program.extend([0x3c0d_8001, 0xada0_0010, 0xada0_0020]); // sw r0 to two lines
    program.extend([0x3c0a_4000, 0x408a_6000, 0, 0]);
    program.extend(control(0x800));
    let back = 0xffff - program.len() as u32;
    program.extend([0x258c_ffff, 0x1580_0000 | back, 0]); // to the second instruction
    assert_cached_takes_as_long(&program, "flushed");
}

#[test]
fn misses_during_a_wait_do_not_make_it_longer() {
    let start = [&bases()[..], &[(10, 100), (9, 7)]].concat();
    for (first, last) in [(0x0149_001a, 0x0000_5812), (0x4a00_003f, 0x4808_7000)] {
        for between in 0..12 {
            // div, then mflo, and NCCT, then mfc2.
            let mut program = vec![first];
            program.extend(vec![0; between]);
            program.push(last);
            assert_takes_as_long_from(&program, &cached(&start), "wait over a miss");
        }
        // The block cannot know how long a load from each of these takes.
        for base in 26..29 {
            let load = 0x8c02_0000 | base << 21; // lw r2
            let program = [first, load, 0, 0, last];
            assert_takes_as_long_from(&program, &cpu(&start), "wait over a load");
        }
        // The second wait starts later because of the first.
        let both = [0x0149_001a, 0, 0, 0, 0x4a00_003f, 0x0000_5812, 0x4808_7000];
        assert_takes_as_long_from(&both, &cached(&start), "two waits");
    }
}

#[test]
fn turning_the_cache_off_counts_from_the_next_block() {
    // The last fifty times around the loop turn it off.
    let mut program = vec![
        0x3c08_fffe, // lui   r8,0xfffe
        0x3508_0130, // ori   r8,r8,0x130
        0x240a_0100, // li    r10,256
        0x2949_0032, // slti  r9,r10,50
        0x3929_0001, // xori  r9,r9,1
        0x0009_4ac0, // sll   r9,r9,11
        0xad09_0000, // sw    r9,0(r8)
        0x254a_ffff, // addiu r10,r10,-1
        0x1540_fffa, // bne   r10,r0,slti
        0,
    ];
    program.extend(LOOP);
    for saved_at in (1300..1480).step_by(3) {
        let run = |fresh: bool| {
            let mut board = Board::new();
            board.place(PROGRAM, &program);
            let mut cpu = cached(&[]);
            let mut recompiler = eager()?;
            recompiler.run(&mut cpu, &mut board, saved_at);
            if fresh {
                recompiler = eager()?;
            }
            recompiler.run(&mut cpu, &mut board, saved_at + 400);
            Some((cpu.cycles, cpu.registers.gpr[10]))
        };
        assert_eq!(run(false), run(true), "saved at {saved_at}");
    }
}

#[test]
fn turning_the_cache_off_counts_after_a_jump_from_uncached_code() {
    // Go back and forth between uncached code and a cached routine, which
    // already has a block by the time that the cache goes off.
    const ROUTINE: u32 = PROGRAM + 0x100;
    let program = [
        0x2949_0032, // slti  r9,r10,50
        0x3929_0001, // xori  r9,r9,1
        0x0009_4ac0, // sll   r9,r9,11
        0xad09_0000, // sw    r9,0(r8)
        0x0160_0008, // jr    r11
        0,
    ];
    let routine = [0x254a_ffff, 0x0180_0008, 0]; // addiu r10,r10,-1; jr r12
    let mut turned_off = false;
    for saved_at in (100..1500).step_by(7) {
        let mut run = |fresh: bool| {
            let mut board = Board::new();
            board.place(PROGRAM, &program);
            board.place(ROUTINE, &routine);
            let mut cpu = cached(&[
                (8, 0xfffe_0130),
                (10, 60),
                (11, 0x8000_0000 | ROUTINE),
                (12, 0xa000_0000 | PROGRAM),
            ]);
            (cpu.pc, cpu.next) = (0xa000_0000 | PROGRAM, 0xa000_0004 | PROGRAM);
            let mut recompiler = eager()?;
            recompiler.run(&mut cpu, &mut board, saved_at);
            if fresh {
                recompiler = eager()?;
            }
            recompiler.run(&mut cpu, &mut board, saved_at + 400);
            turned_off |= !cpu.cache_enabled();
            Some((cpu.cycles, cpu.registers.gpr[10]))
        };
        assert_eq!(run(false), run(true), "saved at {saved_at}");
    }
    assert!(turned_off || eager().is_none());
}

#[test]
fn a_product_takes_as_long_as_its_operand_makes_it() {
    // mult, then mflo at once, in the next block, and after the interpreter.
    for operand in [3, 0x1000, 0x40_0000, u32::MAX, 0x8000_0000] {
        for first in [0x0149_0018, 0x0149_0019, 0x0149_001a] {
            for between in [&[][..], &[0x1000_0001, 0], &[0x4080_1800]] {
                let mut program = vec![first];
                program.extend(between);
                program.extend([0x0000_5812, 0x2508_0001]); // mflo r11
                let start = cpu(&[(10, operand), (9, 7)]);
                assert_takes_as_long_from(&program, &start, "product");
            }
        }
    }
}

#[test]
fn the_target_of_a_computed_jump_sees_a_load_in_the_slot_land_late() {
    let program = [
        0x2408_0007, // li r8,7
        0x0320_0008, // jr r25
        0x8f48_0000, // lw r8,0(r26)
        0,
        0x0100_4821, // move r9,r8
        0x0100_5021, // move r10,r8
    ];
    let mut start = bases().to_vec();
    start.push((25, 0xa000_0000 + PROGRAM + 16));
    compare(&program, &cpu(&start), "load before a computed target");
}

#[test]
fn an_unrecordable_target_keeps_the_delay_of_a_slot_load() {
    // The jump target is constant, but we cannot look ahead there. Either
    // the cache is off or the fetch itself traps before the load lands.
    for target in [0x8000_0080, 3] {
        let mut board = Board::new();
        board.place(0, &[42]);
        board.place(
            PROGRAM,
            &[
                0x3c01_0000 | (target >> 16),    // lui r1,hi
                0x3421_0000 | (target & 0xffff), // ori r1,r1,lo
                0x0020_0008,                     // jr r1
                0x8c02_0000,                     // lw r2,0(zero)
            ],
        );
        // Both the aligned target and the exception handler read r2 twice.
        board.place(0x80, &[0x2443_0001, 0x2444_0001]);
        let run = |mut engine: Option<&mut Recompiler>| {
            let mut cpu = cpu(&[]);
            let mut bus = board.copy();
            for _ in 0..7 {
                if cpu.pc == 0x8000_0088 {
                    break;
                }
                if let Some(jit) = &mut engine {
                    let deadline = cpu.cycles + 1;
                    jit.run(&mut cpu, &mut bus, deadline);
                } else {
                    cpu.step(&mut bus);
                }
            }
            assert_eq!(cpu.pc, 0x8000_0088);
            assert!(cpu.load.is_none());
            assert_eq!(&cpu.registers.gpr[2..5], &[42, 1, 43], "target {target:x}");
            if target == 3 {
                assert_eq!((cpu.cop0[8], cpu.cop0[13], cpu.cop0[14]), (3, 16, 3));
            } else {
                assert_eq!(cpu.cop0[13], 0);
            }
            cpu.cycles
        };
        let cycles = run(None);
        let (Some(mut generated), Some(mut recorded)) = (eager(), patient(u32::MAX)) else {
            continue;
        };
        assert_eq!(run(Some(&mut generated)), cycles);
        assert!(generated.stats().runs > 0);
        assert_eq!(run(Some(&mut recorded)), cycles);
        assert!(recorded.stats().recorded > 0);
        assert_eq!(recorded.stats().runs, 0);
    }
}

#[test]
fn a_load_hides_time_past_a_branch_that_is_taken() {
    let add = 0x2508_0001; // addiu r8,r8,1
    let turns = 0x2409_0014; // li r9,20
    let next = 0x2529_ffff; // addiu r9,r9,-1
    let base = bases()[0].0 as u32;
    let load = 0x8c0a_0000 | base << 21; // lw r10,0(base)
    let back = |words: u32| 0x1520_0000 | (0x1_0000 - words - 1); // bne r9,r0
    // Let the last load end before a line that has to be fetched, which the block
    // before cannot know of.
    let check = |mut program: Vec<u32>, name| {
        program.extend([0; 6]);
        assert_cached_takes_as_long(&program, name);
    };
    for after in 0..6 {
        // The load is followed by the branch, then by the start of the loop.
        let mut program = vec![turns];
        program.extend(vec![add; after]);
        program.extend([next, load, 0, back(after as u32 + 3), 0]);
        check(program, "before the branch");
        // In the slot it has yet to land.
        let mut program = vec![turns];
        program.extend(vec![add; after]);
        program.extend([next, back(after as u32 + 1), load]);
        check(program, "in the slot");
        // Another load that follows it takes less.
        let mut program = vec![turns, 0x8f4b_0004]; // lw r11,4(r26)
        program.extend(vec![add; after]);
        program.extend([next, back(after as u32 + 2), load]);
        check(program, "before another load");
        // The start of the loop needs what was loaded, which ends it early.
        let mut program = vec![turns, 0];
        program.push(0x014a_5821); // addu r11,r10,r10
        program.extend(vec![add; after]);
        program.extend([next, load, 0, back(after as u32 + 4), 0]);
        check(program, "until it is used");
    }
}

#[test]
fn random_programs_take_as_long() {
    let mut r = Random(0x1234_5678_9abc_def1);
    for from_cache in [false, true] {
        let mut exact = 0;
        for _ in 0..300 {
            let mut start: Vec<(usize, u32)> = bases().into();
            start.extend((1..12).map(|reg| (reg, r.next() & 0xffff)));
            let length = 1 + r.below(40);
            // Without what the interpreter may have to run.
            let refused = |word: &u32| matches!(word >> 26, 34 | 38 | 42 | 46);
            let mut program: Vec<u32> = (0..length)
                .map(|_| instruction(&mut r))
                .filter(|word| !can_overflow(*word) && !refused(word))
                .collect();
            program.extend([0, 0x1000_0001, 0]);
            program.extend(LOOP);
            let start = if from_cache {
                cached(&start)
            } else {
                cpu(&start)
            };
            let expected = interpret(&program, &start).cycles;
            let Some(actual) = recompile(&program, &start) else {
                return;
            };
            let off = actual.cycles.abs_diff(expected);
            // See the list of differences for the second.
            assert!(
                off <= if from_cache { 16 } else { 0 },
                "{off}: {program:x?}"
            );
            exact += u32::from(off == 0);
        }
        assert!(exact > 220, "only {exact} exact");
    }
}
