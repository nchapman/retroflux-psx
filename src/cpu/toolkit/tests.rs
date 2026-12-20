// SPDX-License-Identifier: GPL-2.0-or-later
use super::{Direct, Outcome, Plan, integer};
use crate::cpu::{Bus, CAUSE, Cpu, Load, SR};
use retroflux_state::{State, encode};

mod effects;
mod prepared;

const _: () = assert!(size_of::<Plan>() <= 8);

impl Plan {
    // A guessed entry must not even clear a dependency before the timed fetch
    // confirms the complete word (not just its opcode or the plan's row).
    fn guarded(self, direct: &mut Direct<'_, impl Bus>, fetched: u32) -> Option<Outcome> {
        if self.word() != fetched {
            return None;
        }
        integer(direct, self)
    }
}

fn assert_dispatch(word: u32, hit: bool, expected: bool) {
    let path = |hit| if hit { "pilot" } else { "stock fallback" };
    assert!(
        hit == expected,
        "word={word:08x} op={} funct={} shamt={}: expected {}, got {}",
        word >> 26,
        word & 63,
        word >> 6 & 31,
        path(expected),
        path(hit)
    );
}

#[derive(Clone, Debug, PartialEq)]
enum Event {
    Sync(u64),
    Read(u32, u32, u32),
    Write(u32, u32, u32),
}

#[derive(Clone)]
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

fn assert_same(word: u32, stock: &Cpu, candidate: &Cpu) {
    assert_eq!(stock.cycles(), candidate.cycles(), "cycles {word:08x}");
    let mut expected = vec![0; Cpu::SIZE];
    let mut actual = vec![0; Cpu::SIZE];
    encode(stock, &mut expected).unwrap();
    encode(candidate, &mut actual).unwrap();
    if let Some(offset) = expected.iter().zip(&actual).position(|(a, b)| a != b) {
        panic!(
            "CPU mismatch {word:08x} byte {offset}: {} != {}",
            expected[offset], actual[offset]
        );
    }
}

fn compare_with(
    mut stock: Cpu,
    word: u32,
    expect_hit: bool,
    run: impl FnOnce(&mut Direct<'_, Probe>, u32) -> Option<Outcome>,
) -> Cpu {
    let mut candidate = stock.clone();
    let mut reference = Probe::new(word);
    let mut actual = Probe::new(word);
    stock.step_with(&mut reference, |_, _, _| None);
    let mut hit = false;
    candidate.step_with(&mut actual, |cpu, bus, fetched| {
        let result = run(&mut Direct { cpu, bus }, fetched);
        hit = result.is_some();
        result
    });
    assert_dispatch(word, hit, expect_hit);
    assert_eq!(reference.events, actual.events, "bus {word:08x}");
    assert_same(word, &stock, &candidate);
    candidate
}

fn compare_plan(cpu: Cpu, word: u32, expect_hit: bool, plan: Plan) -> Cpu {
    compare_with(cpu.clone(), word, expect_hit, |direct, fetched| {
        direct.toolkit(fetched)
    });
    compare_with(cpu, word, expect_hit, |direct, fetched| {
        plan.guarded(direct, fetched)
    })
}

fn compare(cpu: Cpu, word: u32, expect_hit: bool) -> Cpu {
    compare_plan(cpu, word, expect_hit, Plan::decode(word))
}

// An accidentally narrowed pattern could pass state comparison by falling back.
#[test]
fn pilot_claims_exactly_its_primary_and_special_encodings() {
    for op in 0..64 {
        for function in 0..64 {
            // Include r1/r2 for the MMIO address and pending load in the stale probe.
            for fields in [0, 0x0022_0000, 0x0155_5540, 0x02aa_aa80, 0x03ff_ffc0] {
                let word = op << 26 | fields | function;
                let recordable = op == 9 || (op == 0 && matches!(function, 0 | 32 | 33 | 35));
                let live_only = matches!(op, 4 | 5 | 35 | 43);
                compare(Cpu::default(), word, recordable || live_only);
                assert_eq!(prepared::can_record(word), recordable, "record {word:08x}");
                if recordable || live_only {
                    effects::assert_stale_plan_is_inert(word);
                }
            }
        }
    }
}

#[test]
fn aliases_and_pending_loads() {
    for word in [
        0x0022_1820, // add r3,r1,r2
        0x0022_0fe0, // add r1,r1,r2 with ignored shamt
        0x0022_1021, // addu r2,r1,r2
        0x0022_0fe3, // subu r1,r1,r2 with ignored shamt
        0x0041_1023, // subu r2,r2,r1
        0x0021_0821, // addu r1,r1,r1
        0x0022_0021, // addu zero,r1,r2
        0x2421_8000, // addiu r1,r1,-32768
        0x2422_7fff, // addiu r2,r1,32767
        0x241f_ffff, // addiu r31,zero,-1
        0x0002_17c0, // sll r2,r2,31
        0x0022_1840, // sll r3,r2,1 with ignored rs
        0,           // nop (sll zero,zero,0)
    ] {
        for pending in [None, Some(0), Some(1), Some(2), Some(3), Some(31)] {
            let mut cpu = Cpu::default();
            cpu.gpr[1] = u32::MAX;
            cpu.gpr[2] = 3;
            cpu.overlap.fill(2);
            cpu.load = pending.map(|reg| Load {
                reg,
                value: 0xfeed_face,
                latency: 5,
            });
            compare(cpu, word, true);
        }
    }
}

#[test]
fn cached_load_overlap_ends_at_first_consumer() {
    // LW r4,16(zero); NOP; ADDIU r5,r4,1; SLL r5,r5,1.
    let words = [0x8c04_0010, 0, 0x2485_0001, 0x0005_2840];
    let mut reference = Probe {
        words,
        events: Vec::new(),
    };
    let mut stock = Cpu {
        pc: 0x9fc0_0000,
        next: 0x9fc0_0004,
        ..Cpu::default()
    };
    stock.write_data(&mut reference, 0xfffe_0130, 4, 0x800);
    let mut candidate = stock.clone();
    let mut actual = reference.clone();
    let mut compact = stock.clone();
    let mut guarded = reference.clone();
    for (index, cycles) in [15, 16, 16, 17].into_iter().enumerate() {
        let word = words[index];
        if index == 1 {
            // The backing word changed after the line fill. A store planned
            // from memory must miss when the I-cache still delivers NOP.
            reference.words[index] = 0xac04_0010;
            actual.words[index] = reference.words[index];
            guarded.words[index] = reference.words[index];
        }
        let plan = Plan::decode(guarded.words[index]);
        stock.step_with(&mut reference, |_, _, _| None);
        candidate.step(&mut actual);
        compact.step_with(&mut guarded, |cpu, bus, fetched| {
            let result = plan.guarded(&mut Direct { cpu, bus }, fetched);
            assert_dispatch(word, result.is_some(), index != 1);
            result
        });
        assert_eq!(reference.events, actual.events, "bus {word:08x}");
        assert_eq!(reference.events, guarded.events, "guarded bus {word:08x}");
        assert_eq!(candidate.cycles(), cycles);
        assert_same(word, &stock, &candidate);
        assert_same(word, &stock, &compact);
    }
}

#[test]
fn overflow_in_delay_slot_commits_load_but_not_add() {
    for (a, b) in [(i32::MAX, 1), (i32::MIN, -1)] {
        let mut cpu = Cpu {
            delay_taken: Some(true),
            ..Cpu::default()
        };
        cpu.gpr[1] = a as u32;
        cpu.gpr[2] = b as u32;
        cpu.load = Some(Load {
            reg: 1,
            value: 42,
            latency: 5,
        });
        for word in [0x0022_0820, 0x0022_0020] {
            // destination r1 or zero
            let result = compare(cpu.clone(), word, true);
            assert_eq!(result.cop0(CAUSE), 0xc000_0030);
            assert_eq!(result.reg(1), 42);
        }
    }
}

#[test]
fn irq_preempts_dispatch_and_other_words_fall_back() {
    let mut cpu = Cpu::default();
    cpu.cop0[SR] |= 0x401;
    cpu.set_irq(true);
    cpu.load = Some(Load {
        reg: 2,
        value: 42,
        latency: 5,
    });
    for word in [
        0x2421_0001,
        0x1022_0001,
        0x1422_0001,
        0x8c22_0000,
        0xac22_0000,
    ] {
        compare(cpu.clone(), word, false);
    }
    for word in [0x0022_1822, 0xffff_ffff, 0x8422_0000, 0xa422_0000] {
        let mut cpu = Cpu::default();
        cpu.gpr[1] = 0x1f80_1100; // MMIO read/write with synchronization
        cpu.gpr[2] = 42;
        compare(cpu, word, false);
    }
}

#[test]
#[should_panic(expected = "CPU mismatch 24010001")]
fn checker_detects_corrupt_result() {
    let mut stock = Cpu::default();
    let mut candidate = stock.clone();
    let word = 0x2401_0001;
    stock.step_with(&mut Probe::new(word), |_, _, _| None);
    candidate.step(&mut Probe::new(word));
    candidate.gpr[1] ^= 1;
    assert_same(word, &stock, &candidate);
}
