// SPDX-License-Identifier: GPL-2.0-or-later
//! Records blocks of instructions, with the pipeline that they meet.

use super::{ALL_SLOTS, GEOMETRY, GEOMETRY_CONTROL, PATCHES, RAM, SCRATCH, Task, note};
use crate::bus::is_patch;
use crate::cpu::memory::{Access as Lane, Mem, Place, physical};
use crate::cpu::toolkit::{Pipeline, alu::Duration, execute};
use crate::cpu::{Exception, HI, LO};
use crate::gte::Gte;
use retroflux_cpu::Word;
use retroflux_recompiler::{Access, Builder, Fetch, Flag, Int, Mark, Retry, Sym, Width};

// Long enough for most loops. The scheduler can wait for one block.
const MAX_INSTRUCTIONS: u32 = 64;
// How much further to look for a place to end.
const MAX_OVERRUN: u32 = 16;
const IN_SCRATCH: u32 = 0x1f80_0000;
const LOAD: u32 = 5;
const LOAD_COP: u32 = 4;
// What a load costs more that does not follow another.
const FIRST: u32 = 2;
// What a load costs less from the memory of patches, where no bus waits.
const RAM_WAIT: i8 = 3;

#[derive(Clone, Copy)]
struct Pending<'b> {
    reg: usize,
    value: Sym<'b>,
    latency: u8,
    origin: Origin,
}

/// A load that takes less if it turns out to be from the scratchpad: its
/// place in [`Recorder::loads`], plus one. 0 is for everything else.
type Origin = u8;

/// The pipeline between two instructions, as [`crate::cpu::Cpu`] keeps it.
#[derive(Clone, Copy)]
struct State<'b> {
    pending: Option<Pending<'b>>,
    overlap: [u8; 32],
    // Where each of those comes from.
    origin: [Origin; 32],
    active: usize,
    // Cycles since the block began.
    cost: u32,
    // HI and LO, and the geometry unit.
    product: Done,
    command: Done,
    // The last line fetched since a load began to hide time.
    fetched: Option<Fetch>,
}

/// When something that runs on its own is done.
#[derive(Clone, Copy)]
enum Done {
    // It started before the block.
    Unknown,
    // Only the generated code will know, for it depends on an operand, or on
    // how long something else took since the start.
    Around(u32),
    At(u32),
}

/// A point in the block to go back to.
struct Here<'b> {
    mark: Mark,
    state: State<'b>,
    pc: u32,
    loads: usize,
    hidden: usize,
    exposed: usize,
}

/// Where an access goes.
struct Target<'b> {
    address: Sym<'b>,
    region: Option<u8>,
    // If not, `region` is the one to try first.
    known: bool,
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
    // Registers as the block is entered for the first time. They decide only
    // which memory to try first. Anything that the guest could notice has to
    // depend on the code alone, for a loaded state comes without its blocks.
    live: [u32; ALL_SLOTS],
    fetch: F,
    geometry: bool,
    // Whether patches have memory.
    has_patches: bool,
    // Where the block starts, and where it is.
    start: u32,
    pc: u32,
    state: State<'b>,
    // Where to start again if the interpreter has to run the instruction, and
    // the cost until then. `None` in the slot of a branch that cannot repeat.
    retry: Option<(u32, u32)>,
    // Loads from an address that is not known.
    loads: Vec<Sym<'b>>,
    // For every cycle that one of those hid, which it was.
    hidden: Vec<Origin>,
    // For every cycle that a load hides unless this line has to be filled.
    exposed: Vec<Fetch>,
}

impl<'b, F: FnMut(u32) -> Option<u32>> Recorder<'b, F> {
    pub(super) fn new(
        builder: &'b Builder,
        live: [u32; ALL_SLOTS],
        fetch: F,
        (geometry, has_patches): (bool, bool),
    ) -> Self {
        Self {
            builder,
            live,
            fetch,
            geometry,
            has_patches,
            start: 0,
            pc: 0,
            retry: None,
            loads: Vec::new(),
            hidden: Vec::new(),
            exposed: Vec::new(),
            state: State {
                pending: None,
                overlap: [0; 32],
                origin: [0; 32],
                active: 0,
                cost: 0,
                product: Done::Unknown,
                command: Done::Unknown,
                fetched: None,
            },
        }
    }

    /// Record from `pc` for as long as we can. Records nothing if we cannot
    /// even start.
    pub(super) fn record(&mut self, pc: u32) {
        (self.start, self.pc) = (pc, pc);
        self.run();
        for &fetch in &self.exposed {
            self.builder.delay(fetch, 1);
        }
        // The scratchpad is too fast to hide anything.
        for &origin in &self.hidden {
            let load = self.loads[usize::from(origin) - 1];
            self.builder.charge(load, SCRATCH.into(), 1);
        }
    }

    fn run(&mut self) {
        // The last point with no load in flight.
        let mut rest = self.here();
        let mut count = 0;
        loop {
            if count >= MAX_INSTRUCTIONS && !self.would_notice(self.pc) {
                let cost = self.cost_before(self.pc);
                return self.builder.exit(Sym::Imm(self.pc), cost, self.landing());
            }
            if self.state.pending.is_none() {
                rest = self.here();
            }
            let word = self.issue_word(self.pc);
            let Some(word) = word.filter(|_| count < MAX_INSTRUCTIONS + MAX_OVERRUN) else {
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
        self.retry = Some((self.pc, self.state.cost));
        let loading = self.is_loading_for(word);
        self.tick();
        match execute(self, word) {
            Step::Next => {
                self.pc += 4;
                true
            }
            Step::Refuse => false,
            Step::Branch(taken, target) => {
                // The interpreter runs the branch again as well.
                if loading || replaces_operand(word) {
                    self.retry = None;
                }
                let done = self.slot(taken, target);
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
            loads: self.loads.len(),
            hidden: self.hidden.len(),
            exposed: self.exposed.len(),
        }
    }

    fn go_back(&mut self, here: Here<'b>) {
        self.builder.rewind(here.mark);
        self.state = here.state;
        self.pc = here.pc;
        self.loads.truncate(here.loads);
        self.hidden.truncate(here.hidden);
        self.exposed.truncate(here.exposed);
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
        } else if self.pc & 15 == 0 || self.pc == self.start {
            let place = Place::of(self.pc);
            let (word, cycles) = (place.word as u8, place.cycles() as u8);
            let fetch = self.builder.fetch(place.line, place.tag, word, cycles);
            self.lose_track();
            self.state.fetched = Some(fetch);
        }
        let overlap = &mut self.state.overlap[self.state.active];
        if *overlap == 0 {
            self.state.cost += 1;
        } else {
            *overlap -= 1;
            let origin = self.state.origin[self.state.active];
            self.hidden.extend((origin != 0).then_some(origin));
            self.exposed.extend(self.state.fetched);
        }
    }

    // Something takes a time that only the generated code will know. Whatever
    // still runs by then has less left than it seems.
    fn lose_track(&mut self) {
        let now = self.state.cost;
        for done in [&mut self.state.product, &mut self.state.command] {
            if let Done::At(cycle) = *done
                && cycle > now
            {
                *done = Done::Around(cycle);
            }
        }
    }

    // Returns how long that takes, as far as the block can know. Only if the
    // answer is certain does the block have to charge for it.
    fn wait(&mut self, done: Done, task: Task) -> (u32, bool) {
        let left = |cycle: u32| cycle.saturating_sub(self.state.cost);
        let (stall, is_certain) = match done {
            Done::Unknown => (0, false),
            Done::Around(cycle) => (left(cycle), false),
            Done::At(cycle) => (left(cycle), true),
        };
        if !is_certain {
            self.lose_track();
            self.call(task, Sym::Imm(0));
        }
        (stall, is_certain)
    }

    fn stop_overlap(&mut self) {
        self.state.overlap[self.state.active] = 0;
        self.state.active = 0;
    }

    // Record the instruction after a branch, then the branch itself.
    fn slot(&mut self, taken: Flag<'b>, target: Sym<'b>) -> bool {
        self.pc += 4;
        let word = self.issue_word(self.pc);
        let done = word.is_some_and(|word| {
            self.tick();
            matches!(execute(self, word), Step::Next)
        });
        self.pc -= 4;
        // Whatever a computed target is, it could notice.
        let noticed = match target.known() {
            Some(pc) => self.would_notice(pc),
            None => self.landing().is_some(),
        };
        if !done || noticed {
            return false;
        }
        match target.known() {
            Some(target) => {
                let cost = self.cost_before(target);
                self.builder.exit_if(taken, target, cost, self.landing());
            }
            // Only unconditional jumps compute where they go.
            None => self.finish(target),
        }
        true
    }

    // What the block costs if it goes on to `target`. A load can hide the first
    // instructions there too, which the next block charges for in full. Assumes
    // that they are cached, as they are when this is a loop.
    fn cost_before(&mut self, target: u32) -> u32 {
        let cost = self.state.cost;
        if target >= 0xa000_0000 {
            return cost;
        }
        // A load right after another takes less, wherever that one was.
        let follows = self.state.pending.is_some()
            && self
                .issue_word(target)
                .is_some_and(|word| matches!(word >> 26, 32..=38 | 50));
        let mut hidden = if follows { FIRST } else { 0 };
        // Record them to see how long that lasts, then forget them again.
        let here = self.here();
        let retry = self.retry;
        let mut origins = Vec::new();
        let mut fetches = Vec::new();
        self.pc = target;
        let mut in_slot = false;
        while self.hides_more() {
            let Some(word) = self.issue_word(self.pc) else {
                break;
            };
            let overlap = &mut self.state.overlap[self.state.active];
            if *overlap != 0 {
                *overlap -= 1;
                hidden += 1;
                let origin = self.state.origin[self.state.active];
                origins.extend((origin != 0).then_some(origin));
                fetches.extend(self.state.fetched);
            }
            self.retry = Some((self.pc, cost));
            if ends_overlap(word) || in_slot {
                break;
            }
            match execute(self, word) {
                Step::Next => {}
                // The slot runs either way, but what follows it may differ.
                Step::Branch(..) => in_slot = true,
                Step::Refuse => break,
            }
            self.pc += 4;
        }
        self.go_back(here);
        self.retry = retry;
        // As in this block, unless the load was from the scratchpad or a line
        // has to be filled first.
        self.hidden.extend(origins);
        self.exposed.extend(fetches);
        cost.saturating_sub(hidden)
    }

    // Whether a load hides the next cycles, or will once it lands.
    fn hides_more(&self) -> bool {
        self.state.overlap[self.state.active] != 0
            || self.state.pending.is_some_and(|load| load.latency != 0)
    }

    // Whether the instruction that the block goes on to depends on the old
    // value of a register that is still being loaded. If we cannot see the
    // instruction, even a fetch exception can leave that load in flight.
    fn would_notice(&mut self, pc: u32) -> bool {
        self.landing()
            .is_some_and(|(reg, _)| self.issue_word(pc).is_none_or(|word| may_read(word, reg)))
    }

    fn region(&self, place: u32) -> Option<u8> {
        match place {
            0..0x80_0000 => Some(RAM),
            _ if place & !0x3ff == IN_SCRATCH => Some(SCRATCH),
            _ if self.has_patches && is_patch(place) => Some(PATCHES),
            _ => None,
        }
    }

    // `None` if generated code cannot do this access. `partial` ones transfer
    // part of the word that they are in, which devices can tell from the whole.
    fn target(&self, mem: Mem, width: Width, partial: bool) -> Option<Target<'b>> {
        let address = self.address(mem);
        let Some(known) = address.known() else {
            // One that was computed in this block is most likely an index
            // into RAM.
            let live = self.live[mem.rs].wrapping_add(mem.offset);
            let likely = self.builder.is_untouched(mem.rs).then_some(physical(live));
            return Some(Target {
                address,
                region: likely.and_then(|place| self.region(place)).or(Some(RAM)),
                known: false,
            });
        };
        let place = physical(known);
        let region = self.region(place);
        let possible = if partial {
            region.is_some()
        } else {
            known & (width.bytes() - 1) == 0
        };
        possible.then_some(Target {
            address: Sym::Imm(if region.is_some() { place } else { known }),
            region,
            known: true,
        })
    }

    // Let the interpreter repeat the instruction if need be. `None` if it
    // could not, because one of these registers has a new value by then.
    fn retry(&self, rounds: bool, needed: &[usize]) -> Option<Retry> {
        let (pc, cost) = self.retry?;
        let landing = self.landing();
        if landing.is_some_and(|(reg, _)| needed.contains(&reg)) {
            return None;
        }
        Some(self.builder.retry(rounds, pc, cost, landing))
    }

    fn address(&self, mem: Mem) -> Sym<'b> {
        self.read(mem.rs).wrapping_add(Sym::Imm(mem.offset))
    }

    // Read memory and charge for it. Every address that is not known counts as
    // RAM until it turns out to be something else.
    fn read_memory(
        &mut self,
        target: &Target<'b>,
        (width, signed): (Width, bool),
        (consecutive, coprocessor): (bool, bool),
        retry: Option<Retry>,
    ) -> Sym<'b> {
        self.stop_overlap();
        if !target.known || target.region.is_none() {
            self.lose_track();
        }
        let latency = if coprocessor { LOAD_COP } else { LOAD };
        let ram = latency + if consecutive { 0 } else { FIRST };
        let is_scratch = target.known && target.region == Some(SCRATCH);
        let expected = if is_scratch { 0 } else { ram };
        let less = if target.known { 0 } else { -(ram as i8) };
        let access = Access {
            width,
            region: target.region,
            extra: Some([0, less, -RAM_WAIT]),
            clock: self.state.cost,
            note: note(expected, consecutive, coprocessor),
            retry,
        };
        self.state.cost += expected;
        self.builder.load(target.address, signed, access)
    }

    // Writing takes no time.
    fn write_memory(
        &mut self,
        target: &Target<'b>,
        width: Width,
        value: Sym<'b>,
        retry: Option<Retry>,
    ) {
        let access = Access {
            width,
            region: target.region,
            extra: Some([0; 3]),
            clock: self.state.cost,
            note: 0,
            retry,
        };
        self.builder.store(target.address, value, access);
    }

    // Retire the previous load, unless one to the same register replaces it.
    fn replace(&mut self, reg: usize) -> Option<Sym<'b>> {
        match self.state.pending {
            Some(load) if load.reg == reg => {
                self.state.pending = None;
                self.state.overlap[0] = load.latency;
                self.state.origin[0] = load.origin;
                self.state.fetched = None;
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

    // Returns how long that took, as far as the block can know.
    fn wait_geometry(&mut self) -> u8 {
        let (stall, is_certain) = self.wait(self.state.command, Task::WaitGeometry);
        self.state.cost += if is_certain { stall } else { 0 };
        self.state.command = Done::At(self.state.cost);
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
        self.state.origin[load.reg] = load.origin;
        self.state.fetched = None;
        self.state.active |= load.reg;
    }

    fn done(&mut self) -> Step<'b> {
        Step::Next
    }

    fn done_unless_overflow(&mut self, dst: usize, value: Sym<'b>, overflow: Flag<'b>) -> Step<'b> {
        // Leave before the instruction. The interpreter runs it and traps.
        let Some((pc, cost)) = self.retry else {
            return Step::Refuse;
        };
        self.builder.interpret_if(overflow, pc, cost);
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
        // The next block may have to wait for it.
        self.call(Task::StartProduct(duration), source);
        // Most operands are short.
        let cycles = duration.cycles(source.known().unwrap_or(0x1000)) as u32;
        let done = self.state.cost + cycles;
        self.state.product = match (duration, source.known()) {
            (Duration::Divide, _) | (_, Some(_)) => Done::At(done),
            _ => Done::Around(done),
        };
    }

    fn wait_product(&mut self) {
        let (stall, is_certain) = self.wait(self.state.product, Task::WaitProduct);
        if stall != 1 {
            let overlap = &mut self.state.overlap[self.state.active];
            *overlap = overlap.saturating_sub(stall as u8);
            self.state.cost += if is_certain { stall } else { 0 };
        }
        self.state.product = Done::At(self.state.cost);
    }

    fn load_memory(&mut self, mem: Mem, access: Lane) -> Step<'b> {
        let (width, signed) = match access {
            Lane::Byte => (Width::Byte, false),
            Lane::SignedByte => (Width::Byte, true),
            Lane::Half => (Width::Half, false),
            Lane::SignedHalf => (Width::Half, true),
            Lane::Full | Lane::Left | Lane::Right => (Width::Word, false),
        };
        let partial = matches!(access, Lane::Left | Lane::Right);
        let Some(target) = self.target(mem, width, partial) else {
            return Step::Refuse;
        };
        // The load that this one adds to lands if the interpreter has to repeat
        // this. The next instruction must not see that.
        let adds = |(reg, _)| partial && !target.known && reg == mem.rt;
        if self.landing().is_some_and(adds) && self.would_notice(self.pc.wrapping_add(4)) {
            return Step::Refuse;
        }
        let retry = if target.known || width == Width::Byte {
            None
        } else {
            match self.retry(partial, &[mem.rs]) {
                None => return Step::Refuse,
                retry => retry,
            }
        };
        self.end_overlaps([mem.rs]);
        let consecutive = self.state.pending.is_some();
        let old = self.read(mem.rt);
        let previous = self.replace(mem.rt).unwrap_or(old);
        let data = self.read_memory(&target, (width, signed), (consecutive, false), retry);
        let address = target.address;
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
        let mut origin = 0;
        if !target.known {
            self.loads.push(data);
            origin = self.loads.len() as Origin;
        }
        let is_scratch = target.known && target.region == Some(SCRATCH);
        self.state.pending = Some(Pending {
            reg: mem.rt,
            value,
            latency: if is_scratch { 0 } else { LOAD as u8 },
            origin,
        });
        Step::Next
    }

    fn store_memory(&mut self, mem: Mem, access: Lane) -> Step<'b> {
        let width = match access {
            Lane::Byte | Lane::SignedByte => Width::Byte,
            Lane::Half | Lane::SignedHalf => Width::Half,
            Lane::Full | Lane::Left | Lane::Right => Width::Word,
        };
        let partial = matches!(access, Lane::Left | Lane::Right);
        let Some(target) = self.target(mem, width, partial) else {
            return Step::Refuse;
        };
        let Some(retry) = self.retry(partial, &[mem.rs, mem.rt]) else {
            return Step::Refuse;
        };
        self.end_overlaps([mem.rs]);
        self.end_overlaps([mem.rt]);
        let mut value = self.read(mem.rt);
        // Replace part of the word in memory. Free, unlike a load.
        let is_left = matches!(access, Lane::Left);
        if partial {
            let access = Access {
                width,
                region: target.region,
                extra: Some([0; 3]),
                clock: self.state.cost,
                note: 0,
                retry: Some(retry),
            };
            let old = self.builder.load(target.address, false, access);
            let shift = lane(target.address);
            let all = Sym::Imm(u32::MAX);
            value = if is_left {
                let shift = shift ^ Sym::Imm(24);
                old & all.shr(shift).not() | value.shr(shift)
            } else {
                old & all.shl(shift).not() | value.shl(shift)
            };
        }
        self.write_memory(&target, width, value, Some(retry));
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
            origin: 0,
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
            // The command itself waits, if we cannot tell how long.
            if let Done::At(_) = self.state.command {
                self.wait_geometry();
            } else {
                self.lose_track();
            }
            self.command(word);
            self.state.command = Done::At(self.state.cost + Gte::duration(word) as u32);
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
                    origin: 0,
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
        let Some(target) = self.target(mem, Width::Word, false) else {
            return Step::Refuse;
        };
        let Some(retry) = self.retry(false, &[mem.rs]) else {
            return Step::Refuse;
        };
        let consecutive = self.state.pending.is_some();
        self.commit();
        self.wait_geometry();
        let kind = (Width::Word, false);
        let value = self.read_memory(&target, kind, (consecutive, true), Some(retry));
        self.write_geometry(mem.rt, value);
        Step::Next
    }

    fn store_cop(&mut self, number: u32, mem: Mem) -> Step<'b> {
        if number != 2 || !self.geometry {
            return Step::Refuse;
        }
        let Some(target) = self.target(mem, Width::Word, false) else {
            return Step::Refuse;
        };
        let Some(retry) = self.retry(false, &[mem.rs]) else {
            return Step::Refuse;
        };
        self.wait_geometry();
        let value = self.read_geometry(mem.rt);
        self.write_memory(&target, Width::Word, value, Some(retry));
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
pub(super) fn can_overflow(word: u32) -> bool {
    word >> 26 == 8 || word >> 26 == 0 && matches!(word & 63, 32 | 34)
}

// JALR, BLTZAL and BGEZAL, if they replace the register that they read.
fn replaces_operand(word: u32) -> bool {
    let (rs, rd) = (word >> 21 & 31, word >> 11 & 31);
    match word >> 26 {
        0 => word & 63 == 9 && rs == rd,
        1 => word >> 17 & 15 == 8 && rs == 31,
        _ => false,
    }
}

// Loads, and what may wait for the geometry unit or the interpreter. Nothing
// before one of these hides what comes after.
fn ends_overlap(word: u32) -> bool {
    matches!(word >> 26, 16..=19 | 32..=38 | 48..=51)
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
