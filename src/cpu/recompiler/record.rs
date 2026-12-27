// SPDX-License-Identifier: GPL-2.0-or-later
//! Records blocks of instructions, with the pipeline that they meet.

use super::{ALL_SLOTS, GEOMETRY, GEOMETRY_CONTROL, RAM, SCRATCH, Task, note};
use crate::cpu::memory::{Access as Lane, Mem, physical};
use crate::cpu::toolkit::{Pipeline, alu::Duration, execute};
use crate::cpu::{Exception, HI, LO};
use crate::gte::Gte;
use retroflux_cpu::Word;
use retroflux_recompiler::{Access, Builder, Flag, Int, Mark, Sym, Width};

// Long enough for most loops. The scheduler can wait for one block.
const MAX_INSTRUCTIONS: u32 = 64;
// How much further to look for a place to end.
const MAX_OVERRUN: u32 = 16;
const LOAD: u32 = 5;
const LOAD_COP: u32 = 4;

#[derive(Clone, Copy)]
struct Pending<'b> {
    reg: usize,
    value: Sym<'b>,
    latency: u8,
}

/// The pipeline between two instructions, as [`crate::cpu::Cpu`] keeps it.
#[derive(Clone, Copy)]
struct State<'b> {
    pending: Option<Pending<'b>>,
    overlap: [u8; 32],
    active: usize,
    // Cycles since the block began.
    cost: u32,
    product_done: u32,
    geometry_done: u32,
}

/// A point in the block to go back to.
struct Here<'b> {
    mark: Mark,
    state: State<'b>,
    pc: u32,
}

/// What an instruction does to the block.
pub(in crate::cpu) enum Step<'b> {
    Next,
    Branch(Flag<'b>, Sym<'b>),
    // Nothing was recorded. The interpreter has to run it.
    Refuse,
}

pub(super) struct Recorder<'b, F> {
    builder: &'b Builder,
    // Registers as the block is entered for the first time. Only a hint of
    // which memory it uses.
    live: [u32; ALL_SLOTS],
    fetch: F,
    geometry: bool,
    pc: u32,
    state: State<'b>,
    // Where to start again if the instruction traps, and the cost until then.
    retry: (u32, u32),
    // Words of RAM that the block probably stored to. It has to end before it
    // gets there.
    stored: Vec<u32>,
}

impl<'b, F: FnMut(u32) -> Option<u32>> Recorder<'b, F> {
    pub(super) fn new(
        builder: &'b Builder,
        live: [u32; ALL_SLOTS],
        fetch: F,
        geometry: bool,
    ) -> Self {
        Self {
            builder,
            live,
            fetch,
            geometry,
            pc: 0,
            retry: (0, 0),
            stored: Vec::new(),
            state: State {
                pending: None,
                overlap: [0; 32],
                active: 0,
                cost: 0,
                product_done: 0,
                geometry_done: 0,
            },
        }
    }

    /// Record from `pc` for as long as we can. Records nothing if we cannot
    /// even start.
    pub(super) fn record(&mut self, pc: u32) {
        self.pc = pc;
        // The last point with no load in flight.
        let mut rest = self.here();
        let mut count = 0;
        loop {
            // The next instruction can be a branch that brings its slot along.
            let changed = self.has_stored(self.pc) || self.has_stored(self.pc.wrapping_add(4));
            if (changed || count >= MAX_INSTRUCTIONS) && !self.would_notice(self.pc) {
                return self.finish(Sym::Imm(self.pc));
            }
            if self.state.pending.is_none() {
                rest = self.here();
            }
            let word = self.issue_word(self.pc);
            let Some(word) = word.filter(|_| !changed && count < MAX_INSTRUCTIONS + MAX_OVERRUN)
            else {
                return self.stop(rest, None);
            };
            let here = self.here();
            if !self.instruction(word) {
                self.go_back(here);
                return self.stop(rest, Some(word));
            }
            if self.builder.is_closed() {
                return;
            }
            count += 1;
        }
    }

    // Returns false if the interpreter has to run it.
    fn instruction(&mut self, word: u32) -> bool {
        // If it traps, the interpreter runs it again, after the load landed.
        if can_overflow(word) && self.is_loading_for(word) {
            return false;
        }
        self.retry = (self.pc, self.state.cost);
        let loading = self.is_loading_for(word);
        self.tick();
        match execute(self, word) {
            Step::Next => {
                self.pc += 4;
                true
            }
            Step::Refuse => false,
            Step::Branch(taken, target) => {
                // A trap in the slot runs the branch again as well.
                let repeats = !loading && !links_through_register(word);
                let done = self.slot(taken, target, repeats);
                self.pc += 8;
                done
            }
        }
    }

    fn here(&self) -> Here<'b> {
        Here {
            mark: self.builder.mark(),
            state: self.state,
            pc: self.pc,
        }
    }

    fn go_back(&mut self, here: Here<'b>) {
        self.builder.rewind(here.mark);
        self.state = here.state;
        self.pc = here.pc;
    }

    // End the block before an instruction it cannot hold.
    fn stop(&mut self, rest: Here<'b>, word: Option<u32>) {
        // Loads land as we leave, but this one has to see the old value.
        if word.is_none_or(|word| self.is_loading_for(word)) {
            self.go_back(rest);
        }
        if self.state.cost != 0 {
            self.builder
                .interpret(self.pc, self.state.cost, self.landing());
        }
    }

    // Whether this may read the register that is being loaded.
    fn is_loading_for(&self, word: u32) -> bool {
        self.landing().is_some_and(|(reg, _)| may_read(word, reg))
    }

    fn finish(&mut self, target: Sym<'b>) {
        self.builder.exit(target, self.state.cost, self.landing());
    }

    // A load that has not reached its register when we leave.
    fn landing(&self) -> Option<(usize, Sym<'b>)> {
        self.state
            .pending
            .filter(|load| load.reg != 0)
            .map(|load| (load.reg, load.value))
    }

    // The instruction at `pc`. The block now depends on it.
    fn issue_word(&mut self, pc: u32) -> Option<u32> {
        let word = (self.fetch)(pc)?;
        if let Some(offset) = ram_word(pc) {
            self.builder.source(offset, offset + 4);
        }
        Some(word)
    }

    fn tick(&mut self) {
        if self.pc >= 0xa000_0000 {
            self.stop_overlap();
            self.state.cost += 4;
        }
        let overlap = &mut self.state.overlap[self.state.active];
        if *overlap == 0 {
            self.state.cost += 1;
        } else {
            *overlap -= 1;
        }
    }

    fn stop_overlap(&mut self) {
        self.state.overlap[self.state.active] = 0;
        self.state.active = 0;
    }

    // Record the instruction after a branch, then the branch itself.
    fn slot(&mut self, taken: Flag<'b>, target: Sym<'b>, repeats: bool) -> bool {
        self.pc += 4;
        let word = self.issue_word(self.pc);
        let done = word.is_some_and(|word| {
            self.tick();
            (repeats || !can_overflow(word)) && matches!(execute(self, word), Step::Next)
        });
        self.pc -= 4;
        if !done || target.known().is_some_and(|pc| self.would_notice(pc)) {
            return false;
        }
        match target.known() {
            Some(target) => {
                self.builder
                    .exit_if(taken, target, self.state.cost, self.landing());
            }
            // Only unconditional jumps compute where they go.
            None => self.finish(target),
        }
        true
    }

    // Whether the instruction that the block goes on to depends on the old
    // value of a register that is still being loaded.
    fn would_notice(&mut self, pc: u32) -> bool {
        self.landing().is_some_and(|(reg, _)| {
            // What the block wrote there is not known yet.
            let word = self.issue_word(pc);
            self.has_stored(pc) || word.is_some_and(|word| may_read(word, reg))
        })
    }

    // The address that an access will probably have, unless it was computed in
    // this block. Then it is most likely an index into RAM.
    fn probable(&self, mem: Mem, address: Sym<'b>) -> Option<u32> {
        let live = || self.live[mem.rs].wrapping_add(mem.offset);
        address
            .known()
            .or_else(|| self.builder.is_untouched(mem.rs).then(live))
    }

    fn remember_store(&mut self, mem: Mem, address: Sym<'b>) {
        self.stored
            .extend(self.probable(mem, address).and_then(ram_word));
    }

    fn has_stored(&self, pc: u32) -> bool {
        ram_word(pc).is_some_and(|word| self.stored.contains(&word))
    }

    // Which memory generated code should try to reach directly.
    fn region(&self, mem: Mem, address: Sym<'b>) -> Option<u8> {
        match self.probable(mem, address) {
            None | Some(0..0x80_0000 | 0x8000_0000..0x8080_0000) => Some(RAM),
            Some(0x1f80_0000..0x1f80_0400 | 0x9f80_0000..0x9f80_0400) => Some(SCRATCH),
            _ => None,
        }
    }

    // Part of a word is recorded as the whole word, which devices can tell.
    fn is_partial_device(&self, mem: Mem, address: Sym<'b>, access: Lane) -> bool {
        let is_memory =
            |address| matches!(physical(address), 0..0x80_0000 | 0x1f80_0000..0x1f80_0400);
        matches!(access, Lane::Left | Lane::Right)
            && self
                .probable(mem, address)
                .is_some_and(|address| !is_memory(address))
    }

    fn address(&self, mem: Mem) -> Sym<'b> {
        self.read(mem.rs).wrapping_add(Sym::Imm(mem.offset))
    }

    // Charge for a read and describe it to the machine.
    fn read_access(
        &mut self,
        width: Width,
        region: Option<u8>,
        consecutive: bool,
        coprocessor: bool,
    ) -> Access {
        self.stop_overlap();
        let clock = self.state.cost;
        let latency = if coprocessor { LOAD_COP } else { LOAD };
        let ram = latency + if consecutive { 0 } else { 2 };
        // Only one of the two takes any time.
        let (expected, other) = match region {
            Some(SCRATCH) => (0, ram as i8),
            _ => (ram, -(ram as i8)),
        };
        self.state.cost += expected;
        Access {
            width,
            region,
            other: Some(other),
            clock,
            note: note(expected, consecutive, coprocessor),
        }
    }

    // Retire the previous load, unless one to the same register replaces it.
    fn replace(&mut self, reg: usize) -> Option<Sym<'b>> {
        match self.state.pending {
            Some(load) if load.reg == reg => {
                self.state.pending = None;
                self.state.overlap[0] = load.latency;
                Some(load.value)
            }
            _ => {
                self.commit();
                None
            }
        }
    }

    fn call(&mut self, task: Task, arg: Sym<'b>) -> Sym<'b> {
        self.builder.call(task.encode(), arg, self.state.cost)
    }

    // --- Geometry unit. See `Gte` for what its registers do. ---

    fn wait_geometry(&mut self) -> u8 {
        let stall = self.state.geometry_done.saturating_sub(self.state.cost);
        self.state.cost += stall;
        stall as u8
    }

    fn command(&mut self, word: u32) {
        // It leaves the vectors and the color to light, and all control
        // registers but the flags.
        let changes: [usize; 26] = std::array::from_fn(|i| match i {
            25 => GEOMETRY_CONTROL + 31,
            _ => GEOMETRY + 7 + i,
        });
        self.builder.call_with(
            Task::Command(word).encode(),
            Sym::Imm(0),
            self.state.cost,
            &ALL_GEOMETRY,
            &changes,
        );
    }

    fn read_geometry(&mut self, register: usize) -> Sym<'b> {
        match register {
            15 => self.builder.get(GEOMETRY + 14),
            28 | 29 => self.builder.call_with(
                Task::ReadGeometry(register as u32).encode(),
                Sym::Imm(0),
                self.state.cost,
                &[GEOMETRY + 9, GEOMETRY + 10, GEOMETRY + 11],
                &[],
            ),
            _ => self.builder.get(GEOMETRY + register),
        }
    }

    fn write_geometry(&mut self, register: usize, value: Sym<'b>) {
        let set = |register: usize, value| self.builder.set(GEOMETRY + register, value);
        let call = |changes: &[usize]| {
            let task = Task::WriteGeometry(register as u32).encode();
            self.builder
                .call_with(task, value, self.state.cost, &[], changes);
        };
        match register {
            1 | 3 | 5 | 8..=11 => set(register, signed_half(value)),
            7 | 16..=19 => set(register, value & Sym::Imm(0xffff)),
            15 => {
                set(12, self.builder.get(GEOMETRY + 13));
                set(13, self.builder.get(GEOMETRY + 14));
                set(14, value);
            }
            28 => call(&[GEOMETRY + 9, GEOMETRY + 10, GEOMETRY + 11]),
            29 | 31 => {}
            30 => call(&[GEOMETRY + 30, GEOMETRY + 31]),
            _ => set(register, value),
        }
    }

    fn write_geometry_control(&mut self, register: usize, value: Sym<'b>) {
        let value = match register {
            4 | 12 | 20 | 26 | 27 | 29 | 30 => signed_half(value),
            31 => {
                let error = !(value & Sym::Imm(0x7f87_e000)).is_zero();
                let error = Sym::select(error, Sym::Imm(1 << 31), Sym::Imm(0));
                value & Sym::Imm(0x7fff_f000) | error
            }
            _ => value,
        };
        self.builder.set(GEOMETRY_CONTROL + register, value);
    }
}

impl<'b, F: FnMut(u32) -> Option<u32>> Pipeline for Recorder<'b, F> {
    type Value = Sym<'b>;
    type Outcome = Step<'b>;

    fn read(&self, reg: usize) -> Sym<'b> {
        if reg == 0 {
            Sym::Imm(0)
        } else {
            self.builder.get(reg)
        }
    }

    fn write(&mut self, reg: usize, value: Sym<'b>) {
        if reg != 0 {
            self.builder.set(reg, value);
        }
    }

    fn end_overlaps<const N: usize>(&mut self, registers: [usize; N]) {
        for reg in registers.into_iter().filter(|&reg| reg != 0) {
            self.state.overlap[reg] = 0;
        }
    }

    fn commit(&mut self) {
        let Some(load) = self.state.pending.take() else {
            self.state.active |= 2;
            return;
        };
        self.write(load.reg, load.value);
        self.state.overlap[load.reg] = load.latency;
        self.state.active |= load.reg;
    }

    fn done(&mut self) -> Step<'b> {
        Step::Next
    }

    fn done_unless_overflow(&mut self, dst: usize, value: Sym<'b>, overflow: Flag<'b>) -> Step<'b> {
        // Leave before the instruction. The interpreter runs it and traps.
        self.builder
            .interpret_if(overflow, self.retry.0, self.retry.1);
        if self.builder.is_closed() {
            return Step::Refuse;
        }
        self.write(dst, value);
        Step::Next
    }

    fn return_address(&self) -> u32 {
        self.pc.wrapping_add(8)
    }

    fn branch(&mut self, imm: u32, taken: Flag<'b>) -> Step<'b> {
        let target = self.pc.wrapping_add(4).wrapping_add(imm << 2);
        Step::Branch(taken, Sym::Imm(target))
    }

    fn jump(&mut self, target: Sym<'b>) -> Step<'b> {
        Step::Branch(Flag::Known(true), target)
    }

    fn jump_near(&mut self, target: u32) -> Step<'b> {
        let target = self.pc.wrapping_add(4) & 0xf000_0000 | target << 2;
        Step::Branch(Flag::Known(true), Sym::Imm(target))
    }

    fn trap(&mut self, _: Exception) -> Step<'b> {
        Step::Refuse
    }

    fn start_product(&mut self, source: Sym<'b>, duration: Duration) {
        // Only the interpreter knows the operand. Most are short.
        let source = source.known().unwrap_or(0x1000);
        self.state.product_done = self.state.cost + duration.cycles(source) as u32;
    }

    fn wait_product(&mut self) {
        let stall = self.state.product_done.saturating_sub(self.state.cost);
        if stall == 1 {
            self.state.product_done = self.state.cost;
        } else {
            let overlap = &mut self.state.overlap[self.state.active];
            *overlap = overlap.saturating_sub(stall as u8);
            self.state.cost += stall;
        }
    }

    fn load_memory(&mut self, mem: Mem, access: Lane) -> Step<'b> {
        let address = self.address(mem);
        if self.is_partial_device(mem, address, access) {
            return Step::Refuse;
        }
        self.end_overlaps([mem.rs]);
        let consecutive = self.state.pending.is_some();
        let old = self.read(mem.rt);
        let previous = self.replace(mem.rt).unwrap_or(old);
        let region = self.region(mem, address);
        let (width, signed) = match access {
            Lane::Byte => (Width::Byte, false),
            Lane::SignedByte => (Width::Byte, true),
            Lane::Half => (Width::Half, false),
            Lane::SignedHalf => (Width::Half, true),
            Lane::Full | Lane::Left | Lane::Right => (Width::Word, false),
        };
        let about = self.read_access(width, region, consecutive, false);
        let data = self.builder.load(address, signed, about);
        let value = match access {
            // Bytes from the start of the word up to the address, high in rt.
            Lane::Left => {
                let shift = lane(address) ^ Sym::Imm(24);
                let kept = Sym::Imm(u32::MAX).shl(shift).not();
                previous & kept | data.shl(shift)
            }
            // Bytes from the address up to the end of the word, low in rt.
            Lane::Right => {
                let shift = lane(address);
                let kept = Sym::Imm(u32::MAX).shr(shift).not();
                previous & kept | data.shr(shift)
            }
            _ => data,
        };
        self.state.pending = Some(Pending {
            reg: mem.rt,
            value,
            latency: if region == Some(SCRATCH) {
                0
            } else {
                LOAD as u8
            },
        });
        Step::Next
    }

    fn store_memory(&mut self, mem: Mem, access: Lane) -> Step<'b> {
        let address = self.address(mem);
        if self.is_partial_device(mem, address, access) {
            return Step::Refuse;
        }
        self.remember_store(mem, address);
        self.end_overlaps([mem.rs]);
        self.end_overlaps([mem.rt]);
        let region = self.region(mem, address);
        let value = self.read(mem.rt);
        let about = |width| Access {
            width,
            region,
            other: Some(0),
            clock: self.state.cost,
            note: 0,
        };
        let (width, value) = match access {
            Lane::Byte | Lane::SignedByte => (Width::Byte, value),
            Lane::Half | Lane::SignedHalf => (Width::Half, value),
            Lane::Full => (Width::Word, value),
            // Replace part of the word in memory. Free, unlike a load.
            Lane::Left | Lane::Right => {
                let old = self.builder.load(address, false, about(Width::Word));
                let shift = lane(address);
                let all = Sym::Imm(u32::MAX);
                let merged = if matches!(access, Lane::Left) {
                    let shift = shift ^ Sym::Imm(24);
                    old & all.shr(shift).not() | value.shr(shift)
                } else {
                    old & all.shl(shift).not() | value.shl(shift)
                };
                (Width::Word, merged)
            }
        };
        self.builder.store(address, value, about(width));
        self.commit();
        Step::Next
    }

    fn system(&mut self, word: u32) -> Step<'b> {
        let (rt, rd) = ((word >> 16 & 31) as usize, word >> 11 & 31);
        // MFC0 of a register that exists. The rest can change the mode.
        if word >> 21 & 31 != 0 || !matches!(rd, 3 | 5..=9 | 11..=15) {
            return Step::Refuse;
        }
        self.replace(rt);
        let value = self.call(Task::ReadCop0(rd), Sym::Imm(0));
        self.state.pending = Some(Pending {
            reg: rt,
            value,
            latency: 0,
        });
        Step::Next
    }

    fn geometry(&mut self, word: u32) -> Step<'b> {
        if !self.geometry {
            return Step::Refuse;
        }
        let (rt, register) = ((word >> 16 & 31) as usize, (word >> 11 & 31) as usize);
        if word >> 25 & 1 != 0 {
            self.commit();
            self.wait_geometry();
            self.command(word);
            self.state.geometry_done = self.state.cost + Gte::duration(word) as u32;
            return Step::Next;
        }
        match word >> 21 & 31 {
            from @ (0 | 2) => {
                self.replace(rt);
                let latency = self.wait_geometry();
                let value = if from == 0 {
                    self.read_geometry(register)
                } else {
                    self.builder.get(GEOMETRY_CONTROL + register)
                };
                self.state.pending = Some(Pending {
                    reg: rt,
                    value,
                    latency,
                });
            }
            to @ (4 | 6) => {
                let value = self.read(rt);
                self.commit();
                self.wait_geometry();
                if to == 4 {
                    self.write_geometry(register, value);
                } else {
                    self.write_geometry_control(register, value);
                }
            }
            _ => return Step::Refuse,
        }
        Step::Next
    }

    fn absent(&mut self, _: u32, _: u32) -> Step<'b> {
        Step::Refuse
    }

    fn load_cop(&mut self, number: u32, mem: Mem) -> Step<'b> {
        if number != 2 || !self.geometry {
            return Step::Refuse;
        }
        let address = self.address(mem);
        let consecutive = self.state.pending.is_some();
        self.commit();
        let region = self.region(mem, address);
        let about = self.read_access(Width::Word, region, consecutive, true);
        let value = self.builder.load(address, false, about);
        self.wait_geometry();
        self.write_geometry(mem.rt, value);
        Step::Next
    }

    fn store_cop(&mut self, number: u32, mem: Mem) -> Step<'b> {
        if number != 2 || !self.geometry {
            return Step::Refuse;
        }
        let address = self.address(mem);
        let region = self.region(mem, address);
        self.wait_geometry();
        let value = self.read_geometry(mem.rt);
        self.remember_store(mem, address);
        let about = Access {
            width: Width::Word,
            region,
            other: Some(0),
            clock: self.state.cost,
            note: 0,
        };
        self.builder.store(address, value, about);
        self.commit();
        Step::Next
    }
}

const ALL_GEOMETRY: [usize; ALL_SLOTS - GEOMETRY] = {
    let mut slots = [0; ALL_SLOTS - GEOMETRY];
    let mut i = 0;
    while i < slots.len() {
        slots[i] = GEOMETRY + i;
        i += 1;
    }
    slots
};

fn signed_half(value: Sym<'_>) -> Sym<'_> {
    value.shl(Sym::Imm(16)).sar(Sym::Imm(16))
}

// Where in RAM a word is, whichever of its addresses this is.
fn ram_word(address: u32) -> Option<u32> {
    let address = physical(address);
    (address < 0x80_0000).then_some(address & 0x1f_fffc)
}

// ADDI, ADD and SUB.
fn can_overflow(word: u32) -> bool {
    word >> 26 == 8 || word >> 26 == 0 && matches!(word & 63, 32 | 34)
}

// JALR, BLTZAL and BGEZAL. They may replace the register that they read.
fn links_through_register(word: u32) -> bool {
    word >> 26 == 0 && word & 63 == 9 || word >> 26 == 1 && word >> 20 & 1 != 0
}

fn may_read(word: u32, reg: usize) -> bool {
    let (rs, rt) = ((word >> 21 & 31) as usize, (word >> 16 & 31) as usize);
    match word >> 26 {
        // J and JAL have no register fields.
        2 | 3 => false,
        // Immediates only write rt. Loads do too, but one to the same register
        // cancels the load in flight, which shows its old value once more.
        8..=15 => rs == reg,
        _ => rs == reg || rt == reg,
    }
}

// Bits below an address within its word.
fn lane(address: Sym<'_>) -> Sym<'_> {
    (address & Sym::Imm(3)).shl(Sym::Imm(3))
}

const _: () = assert!(HI == 32 && LO == 33, "above every register that MIPS names");
