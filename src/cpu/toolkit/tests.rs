// SPDX-License-Identifier: GPL-2.0-or-later
use crate::cpu::{Bus, CAUSE, Cpu, Load, SR};

mod arithmetic;
mod effects;
mod encodings;
mod memory;
mod prepared;

#[derive(Debug, PartialEq)]
enum Event {
    Sync(u64),
    Read(u32, u32, u32),
    Write(u32, u32, u32),
}

struct Probe {
    words: [u32; 4],
    events: Vec<Event>,
}

impl Probe {
    fn new(word: u32) -> Self {
        Self {
            words: [word; 4],
            events: Vec::new(),
        }
    }
}

impl Bus for Probe {
    fn synchronize(&mut self, cycle: u64) {
        self.events.push(Event::Sync(cycle));
    }

    fn read(&mut self, address: u32, width: u32) -> u32 {
        let value = match address {
            0x1fc0_0000..=0x1fc0_000f => self.words[(address as usize & 15) / 4],
            _ => 0xcafe_1234,
        };
        self.events.push(Event::Read(address, width, value));
        value
    }

    fn write(&mut self, address: u32, width: u32, value: u32) {
        self.events.push(Event::Write(address, width, value));
    }
}

fn step(mut cpu: Cpu, word: u32) -> Cpu {
    let mut bus = Probe::new(word);
    let pc = cpu.pc() & 0x1fff_ffff;
    cpu.step(&mut bus);
    assert_eq!(bus.events, [Event::Read(pc, 4, word)], "{word:08x}");
    cpu
}

#[test]
fn aliases_and_pending_loads() {
    for (word, dst, value) in [
        (0x0022_1820, 3, 2), // add r3,r1,r2
        (0x0022_0fe0, 1, 2), // add r1,r1,r2 with ignored shamt
        (0x0022_1021, 2, 2),
        (0x0022_0fe3, 1, 0xffff_fffc),
        (0x0041_1023, 2, 4),
        (0x0021_0821, 1, 0xffff_fffe),
        (0x0022_0021, 0, 0),
        (0x2421_8000, 1, 0xffff_7fff),
        (0x2422_7fff, 2, 0x7ffe),
        (0x241f_ffff, 31, u32::MAX),
        (0x0002_17c0, 2, 0x8000_0000),
        (0x0022_1840, 3, 6), // sll with ignored rs
        (0, 0, 0),
    ] {
        for pending in [None, Some(0), Some(1), Some(2), Some(3), Some(31)] {
            let mut cpu = Cpu::default();
            cpu.registers.gpr[1] = u32::MAX;
            cpu.registers.gpr[2] = 3;
            cpu.overlap.fill(2);
            let mut expected = cpu.registers.gpr;
            if let Some(reg) = pending {
                cpu.load = Some(effects::pending(reg));
                expected[reg] = 0xfeed_face;
            }
            expected[0] = 0;
            expected[dst] = value;
            let cpu = step(cpu, word);
            assert_eq!(
                cpu.registers.gpr, expected,
                "{word:08x} pending {pending:?}"
            );
            assert_eq!(cpu.cycles(), 5);
            assert!(cpu.load.is_none());
        }
    }
}

#[test]
fn cached_load_overlap_ends_at_first_consumer() {
    // LW r4,16(zero); NOP; ADDIU r5,r4,1; SLL r5,r5,1.
    let words = [0x8c04_0010, 0, 0x2485_0001, 0x0005_2840];
    let mut bus = Probe {
        words,
        events: Vec::new(),
    };
    let mut cpu = Cpu {
        pc: 0x9fc0_0000,
        next: 0x9fc0_0004,
        ..Cpu::default()
    };
    cpu.write_data(&mut bus, 0xfffe_0130, 4, 0x800);
    for (index, cycles) in [15, 16, 16, 17].into_iter().enumerate() {
        if index == 1 {
            // The backing word changed after the fill. The I-cache still delivers NOP.
            bus.words[index] = 0xac04_0010;
        }
        cpu.step(&mut bus);
        assert_eq!(cpu.cycles(), cycles);
    }
    assert_eq!(cpu.reg(5), 0x95fc_246a);
    assert_eq!(
        bus.events,
        [
            Event::Read(0x1fc0_0000, 4, words[0]),
            Event::Read(0x1fc0_0004, 4, words[1]),
            Event::Read(0x1fc0_0008, 4, words[2]),
            Event::Read(0x1fc0_000c, 4, words[3]),
            Event::Read(16, 4, 0xcafe_1234),
        ]
    );
}

#[test]
fn overflow_in_delay_slot_commits_load_but_not_add() {
    for (a, b) in [(i32::MAX, 1), (i32::MIN, -1)] {
        let mut cpu = Cpu {
            delay_taken: Some(true),
            ..Cpu::default()
        };
        cpu.registers.gpr[1] = a as u32;
        cpu.registers.gpr[2] = b as u32;
        cpu.load = Some(Load {
            reg: 1,
            value: 42,
            latency: 5,
        });
        for word in [0x0022_0820, 0x0022_0020] {
            let result = step(cpu.clone(), word);
            assert_eq!(result.cop0(CAUSE), 0xc000_0030);
            assert_eq!(result.reg(1), 42);
        }
    }
}

#[test]
fn irq_preempts_dispatch() {
    let mut cpu = Cpu::default();
    cpu.cop0[SR] |= 0x401;
    cpu.set_irq(true);
    cpu.load = Some(effects::pending(2));
    for word in [
        0x2421_0001,
        0x1022_0001,
        0x1422_0001,
        0x8c22_0000,
        0xac22_0000,
        0xffff_ffff,
    ] {
        let result = step(cpu.clone(), word);
        assert_eq!(result.cop0(CAUSE) & 0xffff, 0x400);
        assert_eq!(result.pc(), 0xbfc0_0180);
        assert_eq!(result.reg(1), 0);
        assert_eq!(result.reg(2), 0xfeed_face);
        assert_eq!(result.cycles(), 5);
    }
}
