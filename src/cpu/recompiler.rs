// SPDX-License-Identifier: GPL-2.0-or-later
//! Runs the instruction table in [`super::toolkit`] as generated code.
//!
//! Load delays, branch slots and overlapping loads are resolved while
//! recording, so they cost nothing later. What differs from the interpreter:
//!
//! - The time that a load hides ends with the block.
//! - Where that time spans a miss in the instruction cache, it can be a few
//!   cycles off: after a load from the scratchpad, if the block is left before
//!   the end of it, or if the line after that one is there.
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
//! - GPU commands issue without waiting for the time that drawing takes, which
//!   is estimated from their size.
//! - Texels come straight from VRAM. A program that changes a texture and draws
//!   with what the console still has cached looks different. So does one that
//!   draws with the area that it is drawing to.

mod record;
#[cfg(test)]
mod tests;

use super::memory::{LoadTarget, Place, physical};
use super::toolkit::alu::Duration;
use super::{BatchBus, Cpu, LINES, Registers, SLOTS, SR};
use record::Recorder;
use retroflux_recompiler::{Clock, CodeMap, Compiler, Layout, Machine, Region, Stats};

const RAM: u8 = 0;
const SCRATCH: u8 = 1;
const COP2_ENABLE: u32 = 1 << 30;

// The slots of generated code are `Registers`, one word each.
const GEOMETRY: usize = SLOTS;
const GEOMETRY_CONTROL: usize = GEOMETRY + 32;
const ALL_SLOTS: usize = size_of::<Registers>() / 4 - LINES;

/// Memory that generated code may reach without the bus.
pub(crate) trait Compiled: BatchBus {
    fn ram(&mut self) -> &mut [u8];
    fn scratch(&mut self) -> &mut [u8];
    /// Present while recompiling.
    fn code_map(&mut self) -> Option<&mut CodeMap>;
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

struct Session<'a, B> {
    cpu: &'a mut Cpu,
    bus: &'a mut B,
}

impl<B: Compiled> Machine for Session<'_, B> {
    #[inline]
    fn registers(&mut self) -> &mut [u32] {
        bytemuck::cast_slice_mut(std::slice::from_mut(&mut self.cpu.registers))
    }

    #[inline]
    fn region(&mut self, index: usize) -> &mut [u8] {
        if index == usize::from(RAM) {
            self.bus.ram()
        } else {
            self.bus.scratch()
        }
    }

    #[inline]
    fn code_map(&mut self) -> &mut CodeMap {
        self.bus.code_map().expect("follows code while recompiling")
    }

    fn load(&mut self, clock: &mut Clock<'_>, address: u32, width: u32, note: u8) -> u32 {
        let now = clock.now();
        self.cpu.cycles = now;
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
        if self.bus.accessed() {
            clock.stop();
        }
        value
    }

    fn store(&mut self, clock: &mut Clock<'_>, address: u32, width: u32, value: u32) {
        self.cpu.cycles = clock.now();
        let address = address & !(width - 1);
        let cached = self.cpu.cache_enabled();
        self.cpu.write_data(self.bus, address, width, value);
        // Every block after this one takes as long as fetches do now.
        if self.bus.accessed() || self.cpu.cache_enabled() != cached {
            clock.stop();
        }
    }

    #[inline]
    fn call(&mut self, clock: &mut Clock<'_>, id: u32, arg: u32) -> u32 {
        // The recorder accounts for the time that these take, other than to
        // wait for what it cannot know.
        let now = clock.now();
        let mut wait = |done: u64| clock.charge(done.saturating_sub(clock.now()) as i32);
        let geometry = &mut self.cpu.registers.gte;
        match Task::decode(id) {
            Task::Command(word) => {
                wait(self.cpu.gte_done);
                self.cpu.gte_done = clock.now() + geometry.execute(word);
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
    // Blocks assume whether the geometry unit can be used.
    geometry: bool,
}

impl Recompiler {
    /// `None` if this host cannot run generated code.
    pub(crate) fn new() -> Option<Self> {
        let compiler = Compiler::new(Layout {
            slots: ALL_SLOTS,
            lines: LINES,
            regions: vec![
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
            ],
        })?;
        Some(Self {
            compiler,
            geometry: false,
        })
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
            let geometry = cpu.cop0[SR] & COP2_ENABLE != 0;
            if geometry != self.geometry {
                self.geometry = geometry;
                if let Some(map) = bus.code_map() {
                    self.compiler.clear(map);
                }
            }
            if !cpu.at_rest() || !self.enter(cpu, bus, deadline) {
                cpu.step_by_lines(bus);
            }
        }
    }

    // Returns false if the interpreter has to run the next instruction.
    fn enter<B: Compiled>(&mut self, cpu: &mut Cpu, bus: &mut B, deadline: u64) -> bool {
        let (pc, now, geometry) = (cpu.pc, cpu.cycles, self.geometry);
        let mut session = Session { cpu, bus };
        let left = self
            .compiler
            .run(&mut session, pc, now, deadline, |session, builder| {
                let registers = session.registers()[..ALL_SLOTS]
                    .try_into()
                    .expect("that many");
                let fetch = |pc| fetch(session.bus, pc);
                Recorder::new(builder, registers, fetch, geometry).record(pc);
            });
        let Some(left) = left else {
            return false;
        };
        cpu.pc = left.pc;
        cpu.next = left.pc.wrapping_add(4);
        cpu.cycles = left.now;
        cpu.stop_overlap();
        !left.interpret
    }
}

// Instructions come from RAM or the BIOS. Reading either changes nothing.
fn fetch(bus: &mut impl Compiled, pc: u32) -> Option<u32> {
    let address = physical(pc);
    let plain = address < 0x80_0000 || (0x1fc0_0000..0x1fc8_0000).contains(&address);
    (plain && pc & 3 == 0).then(|| bus.read(address, 4))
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
            && !self.irq_pending()
    }

    // As `step`, with what generated code knows of the instruction cache.
    pub(crate) fn step_by_lines(&mut self, bus: &mut impl BatchBus) {
        if self.pc & 3 != 0 {
            return self.step(bus);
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
