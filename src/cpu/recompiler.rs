// SPDX-License-Identifier: GPL-2.0-or-later
//! Runs the instruction table in [`super::toolkit`] as generated code.
//!
//! Load delays, branch slots and overlapping loads are resolved while
//! recording, so they cost nothing later. What differs from the interpreter:
//!
//! - A load hides time past the end of its block only where the next block is
//!   known, and as if that code were cached.
//! - Where that time spans a miss in the instruction cache, it can be a few
//!   cycles off: after a load from the scratchpad, if the block is left before
//!   the end of it, or if the line after that one is there.
//! - A load from RAM does not wait for the cycles that a transfer takes.
//! - Turning the instruction cache off counts from the next block.
//! - The instruction cache only takes time. A program that overwrites itself
//!   runs what it wrote, even where the console still has the old code cached.
//!
//! Misaligned addresses, parts of words in devices and blocks that overwrite
//! themselves are left to the interpreter as they come up.
//!
//! What a block does and how long it takes depends on nothing but its code and
//! the state of the machine. So a loaded state goes on exactly as when it was
//! saved.
//!
//! Anything that can change the CPU's mode is left to the interpreter.
//!
//! The machine around it is less exact too:
//!
//! - Devices catch up when a program looks at them or an event is due, not
//!   every few cycles.
//! - A CPU that a transfer stopped does not finish its fetch first.
//! - A counter of dots gets them at the end of a line, when a program looks, or
//!   a few cycles after they should have interrupted.
//! - Transfers run ahead by up to 4096 clocks, and sound and disc data arrive at
//!   once. Empty entries of a list pass even while the GPU draws. A program that
//!   changes a list while the GPU goes through it can get a different picture.
//! - The words of a sound or disc transfer move a block at a time, except the
//!   last word. It keeps to its time, and so does the interrupt at the end.
//! - Interrupts can be late by the rest of a block, and reading a timer takes a
//!   clock less.
//! - GPU commands issue without waiting for the time that drawing takes, which
//!   is estimated from their size.
//! - Texels come straight from VRAM. A program that draws over a texture and then
//!   uses what the console still has cached looks different. So does one that
//!   draws with the area that it is drawing to.

mod record;
#[cfg(test)]
mod tests;

use super::memory::{LoadTarget, Place, physical};
use super::patch::is_patch;
use super::toolkit::alu::Duration;
use super::{BatchBus, Cpu, LINES, Registers, SLOTS, SR};
use crate::bus::{PATCH_BASE, PATCH_BYTES};
use record::Recorder;
use retroflux_recompiler::{
    At, Clock, CodeMap, Compiler, Layout, Machine, Next, Parts, Region, Stats,
};

const RAM: u8 = 0;
const SCRATCH: u8 = 1;
const PATCHES: u8 = 2;
const COP2_ENABLE: u32 = 1 << 30;

// The slots of generated code are `Registers`, one word each.
const GEOMETRY: usize = SLOTS;
const GEOMETRY_CONTROL: usize = GEOMETRY + 32;
const ALL_SLOTS: usize = size_of::<Registers>() / 4 - LINES;

/// Memory that generated code may reach without the bus.
pub(crate) trait Compiled: BatchBus {
    /// RAM, the scratchpad and the memory of patches, if any. Then what is
    /// compiled, which is there while recompiling.
    fn parts(&mut self) -> ([&mut [u8]; 3], Option<&mut CodeMap>);

    /// The cycle that the devices are at. A block takes every load to hide as
    /// much as one from RAM. After a fast device that is too much, and would put
    /// the CPU behind it.
    fn now(&self) -> u64;
}

/// Work that generated code hands back, packed into one number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Task {
    Command(u32),
    // Data registers of the geometry unit. For those that are not plain storage.
    ReadGeometry(u32),
    WriteGeometry(u32),
    ReadCop0(u32),
    // Wait for the last command.
    WaitGeometry,
    // HI and LO take this long from now.
    StartProduct(Duration),
    WaitProduct,
}

impl Task {
    fn encode(self) -> u32 {
        match self {
            Self::Command(word) => word & 0x01ff_ffff,
            Self::ReadGeometry(register) => 1 << 28 | register,
            Self::WriteGeometry(register) => 2 << 28 | register,
            Self::ReadCop0(register) => 3 << 28 | register,
            Self::WaitGeometry => 4 << 28,
            Self::StartProduct(Duration::Divide) => 5 << 28,
            Self::StartProduct(Duration::Signed) => 5 << 28 | 1,
            Self::StartProduct(Duration::Unsigned) => 5 << 28 | 2,
            Self::WaitProduct => 6 << 28,
        }
    }

    fn decode(id: u32) -> Self {
        let register = id & 31;
        match id >> 28 {
            0 => Self::Command(id),
            1 => Self::ReadGeometry(register),
            2 => Self::WriteGeometry(register),
            3 => Self::ReadCop0(register),
            4 => Self::WaitGeometry,
            5 => Self::StartProduct(match register {
                0 => Duration::Divide,
                1 => Duration::Signed,
                _ => Duration::Unsigned,
            }),
            _ => Self::WaitProduct,
        }
    }
}

// What an access was expected to cost, for the machine to correct.
fn note(expected: u32, consecutive: bool, coprocessor: bool) -> u8 {
    expected.min(63) as u8 | u8::from(consecutive) << 6 | u8::from(coprocessor) << 7
}

/// Whose code runs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Code {
    Game,
    Patch,
    /// The game's, called by a patch that has it take no time either.
    Section,
}

struct Session<'a, B> {
    cpu: &'a mut Cpu,
    bus: &'a mut B,
    code: Code,
}

impl<B: Compiled> Session<'_, B> {
    // Whether a device has to catch up first. Not in a patch, which takes no
    // time.
    fn has_to_stop(&self) -> bool {
        self.code == Code::Game && self.bus.accessed()
    }
}

impl<B: Compiled> Machine for Session<'_, B> {
    #[inline(always)]
    fn parts(&mut self) -> Parts<'_> {
        let (regions, code_map) = self.bus.parts();
        Parts {
            registers: self.cpu.registers.words(),
            regions,
            code_map: code_map.expect("follows code while recompiling"),
        }
    }

    fn load(&mut self, clock: &mut Clock<'_>, address: u32, width: u32, note: u8) -> Option<u32> {
        let now = clock.now();
        // See `Compiled::now`. Whatever this adds is charged below.
        self.cpu.cycles = now.max(self.bus.now());
        let target = if note & 0x80 != 0 {
            LoadTarget::Coprocessor
        } else {
            LoadTarget::Gpr
        };
        let address = address & !(width - 1);
        let consecutive = note & 0x40 != 0;
        let (value, _) = self
            .cpu
            .read_data(self.bus, address, width, consecutive, target);
        clock.charge((self.cpu.cycles - now) as i32 - i32::from(note & 63));
        if self.has_to_stop() {
            clock.stop();
        }
        Some(value)
    }

    fn store(&mut self, clock: &mut Clock<'_>, address: u32, width: u32, value: u32) -> Option<()> {
        let address = address & !(width - 1);
        if controls_transfers(address) {
            return None;
        }
        self.cpu.cycles = clock.now().max(self.bus.now());
        let cached = self.cpu.cache_enabled();
        self.cpu.write_data(self.bus, address, width, value);
        // Every block after this one takes as long as fetches do now.
        if self.has_to_stop() || self.cpu.cache_enabled() != cached {
            clock.stop();
        }
        Some(())
    }

    #[inline(always)]
    fn call(&mut self, clock: &mut Clock<'_>, id: u32, arg: u32) -> u32 {
        // The recorder accounts for the time that these take, other than to
        // wait for what it cannot know.
        let now = clock.now();
        let mut wait = |done: u64| clock.charge(done.saturating_sub(clock.now()) as i32);
        let geometry = &mut self.cpu.registers.gte;
        match Task::decode(id) {
            Task::Command(word) => {
                wait(self.cpu.gte_done);
                let cycles = geometry.execute_squeezed(word, self.bus.squeeze());
                self.cpu.gte_done = clock.now() + cycles;
                0
            }
            Task::WaitGeometry => {
                wait(self.cpu.gte_done);
                0
            }
            Task::StartProduct(duration) => {
                self.cpu.muldiv_done = now + duration.cycles(arg);
                0
            }
            Task::WaitProduct => {
                // As the interpreter, which gives away the last cycle.
                if self.cpu.muldiv_done == now + 1 {
                    self.cpu.muldiv_done = now;
                }
                wait(self.cpu.muldiv_done);
                0
            }
            Task::ReadGeometry(register) => geometry.read_data(register as usize),
            Task::WriteGeometry(register) => {
                geometry.write_data(register as usize, arg);
                0
            }
            Task::ReadCop0(register) => self.cpu.cop0[register as usize],
        }
    }
}

/// The CPU as generated code.
pub(crate) struct Recompiler {
    compiler: Compiler,
}

impl Recompiler {
    /// `None` if this host cannot run generated code. `patches` says whether
    /// there is memory for them, and has to stay true.
    pub(crate) fn new(patches: bool) -> Option<Self> {
        let mut regions = vec![
            // KUSEG and KSEG0 reach RAM, four times over. So does KSEG1,
            // but no one mask selects just these three. It is the rarest,
            // and goes through the bus.
            Region {
                mask: 0x7f80_0000,
                value: 0,
                size: 2 << 20,
                holds_code: true,
            },
            Region {
                mask: 0x7fff_fc00,
                value: 0x1f80_0000,
                size: 1024,
                holds_code: false,
            },
        ];
        if patches {
            let size = PATCH_BYTES as u32;
            regions.push(Region {
                mask: 0x7fff_ffff & !(size - 1),
                value: PATCH_BASE,
                size,
                // That changes only when everything is discarded.
                holds_code: false,
            });
        }
        let compiler = Compiler::new(Layout {
            slots: ALL_SLOTS,
            lines: LINES,
            shortest: 4,
            // Events can be late by the rest of a block.
            exact: false,
            burst: None,
            regions,
        })?;
        Some(Self { compiler })
    }

    pub(crate) fn clear(&mut self, map: &mut CodeMap) {
        self.compiler.clear(map);
    }

    #[allow(dead_code, reason = "for tests and tuning")]
    pub(crate) fn stats(&self) -> Stats {
        self.compiler.stats()
    }

    /// Run until `deadline`, or a device access that ends the window.
    pub(crate) fn run<B: Compiled>(&mut self, cpu: &mut Cpu, bus: &mut B, deadline: u64) {
        while cpu.cycles < deadline && !bus.accessed() {
            if cpu.is_in_patch(bus) {
                self.run_patch(cpu, bus);
            } else if !cpu.at_rest()
                || cpu.irq_pending()
                || !self.enter(cpu, bus, deadline, Code::Game)
            {
                cpu.step_by_lines(bus);
            }
        }
    }

    // Unpacking a file can take a patch millions of instructions.
    fn run_patch<B: Compiled>(&mut self, cpu: &mut Cpu, bus: &mut B) {
        // It leaves the instruction cache as it was.
        let lines = cpu.registers.lines;
        cpu.run_patch_with(bus, |cpu, bus, deadline| {
            let before = (cpu.pc, cpu.cycles);
            if cpu.at_rest() {
                let code = if is_patch(cpu.pc) {
                    Code::Patch
                } else {
                    Code::Section
                };
                self.enter(cpu, bus, deadline, code);
            }
            (cpu.pc, cpu.cycles) != before
        });
        cpu.registers.lines = lines;
    }

    // Returns false if the interpreter has to run the next instruction.
    fn enter<B: Compiled>(
        &mut self,
        cpu: &mut Cpu,
        bus: &mut B,
        deadline: u64,
        code: Code,
    ) -> bool {
        let (pc, now) = (cpu.pc, cpu.cycles);
        let geometry = cpu.cop0[SR] & COP2_ENABLE != 0;
        // What blocks assume. With the instruction cache off there are none
        // where it would be used, so uncached code cannot go straight to one.
        let cached = cpu.cache_enabled();
        // Blocks of a patch never go on to the game's, or the other way around.
        let context = u32::from(geometry) | u32::from(cached) << 1 | (code as u32) << 2;
        let start = At { pc, context };
        let mut session = Session { cpu, bus, code };
        let left = self
            .compiler
            .run(&mut session, start, now, deadline, |session, builder| {
                let registers = session.cpu.registers.words()[..ALL_SLOTS]
                    .try_into()
                    .expect("that many");
                let has_patches = !session.bus.parts().0[usize::from(PATCHES)].is_empty();
                let fetch = |pc| {
                    let word = match code {
                        Code::Game | Code::Section => fetch(session.bus, pc),
                        Code::Patch => fetch_patch(session.bus, pc),
                    };
                    word.filter(|_| cached || pc >= 0xa000_0000)
                };
                Recorder::new(builder, registers, fetch, (geometry, has_patches)).record(pc);
            });
        if (left.pc, left.now) == (pc, now) {
            return false;
        }
        let devices = bus.now();
        cpu.pc = left.pc;
        cpu.next = left.pc.wrapping_add(4);
        cpu.cycles = left.now.max(devices);
        // All of it, or the time would depend on how often blocks stop. What was
        // compiled before decides that, and a loaded state comes without it.
        cpu.overlap.fill(0);
        cpu.active = 0;
        left.next == Next::Run
    }
}

// A transfer can overwrite the block that starts it. The interpreter would then
// repeat the store, and the disc has no second copy of its data. So it does
// these from the start.
fn controls_transfers(address: u32) -> bool {
    let address = physical(address);
    (0x1f80_1080..0x1f80_1100).contains(&address)
        && (address & 12 == 8 || address & !3 == 0x1f80_10f0)
}

// Instructions come from RAM or the BIOS. Reading either changes nothing.
fn fetch(bus: &mut impl Compiled, pc: u32) -> Option<u32> {
    let address = physical(pc);
    let plain = address < 0x80_0000 || (0x1fc0_0000..0x1fc8_0000).contains(&address);
    (plain && pc & 3 == 0).then(|| bus.read(address, 4))
}

// The code of patches only changes when everything compiled is discarded.
fn fetch_patch(bus: &mut impl Compiled, pc: u32) -> Option<u32> {
    (is_patch(pc) && pc & 3 == 0).then(|| bus.read(physical(pc), 4))
}

impl Registers {
    fn words(&mut self) -> &mut [u32] {
        bytemuck::cast_slice_mut(std::slice::from_mut(self))
    }
}

impl Cpu {
    // Generated code starts between instructions, with nothing in flight.
    fn at_rest(&self) -> bool {
        self.load.is_none()
            && self.delay_taken.is_none()
            && self.next == self.pc.wrapping_add(4)
            && self.pc & 3 == 0
            && (self.pc >= 0xa000_0000 || self.cache_enabled())
            && !self.isolated()
    }

    // As `step`, with what generated code knows of the instruction cache.
    pub(crate) fn step_by_lines(&mut self, bus: &mut impl BatchBus) {
        if self.pc & 3 != 0 {
            return self.step(bus);
        }
        if self.is_in_patch(bus) {
            return self.run_patch(bus);
        }
        if self.pc >= 0xa000_0000 || !self.cache_enabled() {
            self.stop_overlap();
            self.cycles += 4;
        } else {
            let place = Place::of(self.pc);
            if !place.is_in(self.registers.lines[place.line]) {
                self.registers.lines[place.line] = place.tag + place.word;
                self.stop_overlap();
                self.cycles += u64::from(place.cycles());
            }
        }
        let word = bus.read(physical(self.pc), 4);
        self.tick();
        if let Some(word) = self.arbitrate(word) {
            let result = self.execute(bus, word);
            self.retire(word, result);
        }
    }
}
