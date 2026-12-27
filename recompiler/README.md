# Adding a CPU

This crate finds, links, runs and discards blocks, and generates code for
ARM64, x86-64 and 32-bit ARM. A core supplies three things, all in safe Rust:

1. **Instructions**, written once over `Int`. The interpreter calls them with
   `u32`, and the recorder with `Sym`, so the two cannot disagree.
2. **`Machine`**: where registers and memory are, and what to do when an
   access is not plain memory.
3. **A recorder**: fetch, decode, call the shared instruction, and stop at a
   branch. Anything difficult can go to the interpreter. Start with a few
   instructions, and add those that programs spend their time in.

Here is all of it for a processor with four instructions:

```rust
use retroflux_recompiler::*;

// Each word is `op:8 d:8 n:16`.
#[derive(Clone, Copy)]
struct Op { code: u8, d: usize, n: u32 }

fn decode(word: u32) -> Op {
    Op { code: (word >> 24) as u8, d: (word >> 16 & 7) as usize, n: word & 0xffff }
}

// 1. The instructions, for the interpreter and the recorder alike.
fn add_scaled<W: Int>(d: W, n: u32) -> W {
    d.shl(W::constant(1)).wrapping_add(W::constant(n))
}
fn count_down<W: Int>(d: W) -> (W, W::Flag) {
    let left = d.wrapping_sub(W::constant(1));
    (left, !left.is_zero())
}

struct Toy { regs: [u32; 8], ram: Vec<u8>, map: CodeMap }

impl Toy {
    fn word(&self, at: u32) -> u32 {
        let at = at as usize;
        u32::from_le_bytes(self.ram[at..at + 4].try_into().unwrap())
    }
    fn write(&mut self, at: u32, value: u32) {
        let at = at & 0xffc;
        self.ram[at as usize..][..4].copy_from_slice(&value.to_le_bytes());
        self.map.wrote(at); // Discards any block made from this word.
    }

    fn interpret(&mut self, pc: u32) -> u32 {
        let Op { code, d, n } = decode(self.word(pc));
        match code {
            1 => self.regs[d] = add_scaled(self.regs[d], n),
            2 => self.write(n, self.regs[d]),
            3 => {
                let (left, again) = count_down(self.regs[d]);
                self.regs[d] = left;
                if again { return n; }
            }
            _ => return pc, // Halt.
        }
        pc + 4
    }

    // 3. The recorder.
    fn record(&self, b: &Builder, start: u32) {
        let (mut pc, mut cost) = (start, 0);
        loop {
            let Op { code, d, n } = decode(self.word(pc));
            // Even if this declines it: the word can change into one that we take.
            b.source(pc, pc + 4);
            match code {
                1 => b.set(d, add_scaled(b.get(d), n)),
                2 => {
                    b.store(Sym::Imm(n), b.get(d), Access {
                        width: Width::Word, region: Some(0), extra: None, clock: cost, note: 0, retry: None,
                    });
                    // It may have changed the next instruction. A real core
                    // would only stop here if the address is close.
                    b.exit(Sym::Imm(pc + 4), cost + 1, None);
                }
                3 => {
                    let (left, again) = count_down(b.get(d));
                    b.set(d, left);
                    b.exit_if(again, n, cost + 1, None);
                    b.exit(Sym::Imm(pc + 4), cost + 1, None);
                }
                // Leave the rest to the interpreter. A block that would start
                // with it records nothing, which says the same.
                _ if pc == start => return,
                _ => b.interpret(pc, cost, None),
            }
            if b.is_closed() { return; }
            pc += 4;
            cost += 1;
        }
    }
}

// 2. How generated code reaches the machine.
impl Machine for Toy {
    fn registers(&mut self) -> &mut [u32] { &mut self.regs }
    fn region(&mut self, _: usize) -> &mut [u8] { &mut self.ram }
    fn code_map(&mut self) -> &mut CodeMap { &mut self.map }
    // Devices would go here.
    fn load(&mut self, _: &mut Clock<'_>, at: u32, _: u32, _: u8) -> u32 { self.word(at & 0xffc) }
    fn store(&mut self, _: &mut Clock<'_>, at: u32, _: u32, value: u32) { self.write(at, value); }
    fn call(&mut self, _: &mut Clock<'_>, _: u32, _: u32) -> u32 { 0 }
}

fn run(recompile: bool) -> ([u32; 8], Vec<u8>, u64) {
    let program = [
        0x0101_0007u32, // r1 = r1 * 2 + 7
        0x0201_0800,    // [0x800] = r1
        0x0302_0000,    // r2 -= 1, go to 0 unless it is zero
        0x0000_0000,    // halt
    ];
    let mut toy = Toy { regs: [0; 8], ram: vec![0; 4096], map: CodeMap::new(4096) };
    toy.regs[2] = 1000;
    for (i, word) in program.iter().enumerate() { toy.write(i as u32 * 4, *word); }

    // `None` on a host that we cannot generate code for.
    let mut compiler = recompile.then(|| Compiler::new(Layout {
        slots: 8,
        lines: 0,
        regions: vec![Region { mask: !0xfff, value: 0, size: 4096, holds_code: true }],
    })).flatten();

    let (mut pc, mut now) = (0, 0);
    while toy.word(pc) != 0 {
        let ran = compiler.as_mut().and_then(|c| {
            c.run(&mut toy, pc, now, now + 500, |toy, b| toy.record(b, pc))
        });
        if let Some(left) = ran {
            (pc, now) = (left.pc, left.now);
            if !left.interpret { continue; }
        }
        if toy.word(pc) != 0 {
            pc = toy.interpret(pc);
            now += 1;
        }
    }
    if let Some(compiler) = compiler { assert!(compiler.stats().runs > 0); }
    (toy.regs, toy.ram, now)
}

assert_eq!(run(true), run(false));
assert_eq!(run(true).2, 3000);
```

## What else is there

| The guest has | Use |
|---|---|
| Instructions too involved to generate | `Builder::call`, or `call_with` if they use registers |
| Exceptions or modes that end a block early | `exit_if` and `interpret_if` |
| Several kinds of memory behind one address space | `estimate`, to guess the region from the registers at hand. A wrong guess is slower, never wrong |
| Single-precision floating point | `float` and `dot`. Every host gives the bits that `FloatMode` defines. x86-64 and ARM differ in one rare case, described there |

## What to watch for

- Every block ends in `exit` or `interpret`. One that does not panics.
- The memory that `Machine` returns stays the same during a run. Replacing it
  panics.
- Memory is little-endian. A direct access rounds a misaligned address down;
  `Machine::load` and `store` get it as it was.
- Tell the `CodeMap` about every write to code, by devices too. After a reset
  or loading a state, call `Compiler::clear`.
- Registers and values have 32 bits. Guests with 64-bit registers do not fit.

## Finding mistakes

Generate random programs, run them in both the interpreter and the recompiler,
and compare registers, memory and cycles. That finds nearly everything before a
game does. See `src/tests.rs` here for programs made of operations.

## Keeping it fast

- Each trip into Rust costs far more than an instruction. Count what calls
  `load`, `store` and `call`, and look at the most frequent first.
- Leave a block for the interpreter only where that is rare.
- `Compiler::stats` shows blocks that are generated again and again, which
  means that data beside code is being written.
