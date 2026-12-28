// SPDX-License-Identifier: GPL-2.0-or-later
use super::{CAUSE, Cpu, Event, Load, Probe, SR, step};

pub(super) fn pending(reg: usize) -> Load {
    Load {
        reg,
        value: 0xfeed_face,
        latency: 5,
    }
}

#[test]
fn branches_use_live_operands_before_load_writeback() {
    for (word, branch_if_equal) in [(0x1022_fffe, true), (0x1422_fffe, false)] {
        for equal in [false, true] {
            for load in [None, Some(pending(1)), Some(pending(2))] {
                let mut cpu = Cpu {
                    load,
                    ..Cpu::default()
                };
                cpu.registers.gpr[1] = 1;
                cpu.registers.gpr[2] = u32::from(equal);
                cpu.overlap.fill(3);
                let base = cpu.next;
                let cpu = step(cpu, word);
                let taken = equal == branch_if_equal;
                assert_eq!(cpu.delay_taken, Some(taken));
                assert_eq!(cpu.next, if taken { base - 8 } else { base + 4 });
                if let Some(load) = load {
                    assert_eq!(cpu.reg(load.reg), load.value);
                    assert_eq!(cpu.overlap[load.reg], 5);
                }
            }
        }
    }
}

#[test]
fn blez_and_bgtz_ignore_rt_and_preserve_the_decision_on_a_slot_fault() {
    // BLEZ/BGTZ r1,+32767 with the unused rt field set to r31. Only r1
    // is consumed, and its delayed replacement must not decide the branch.
    for (word, positive) in [(0x183f_7fff, false), (0x1c3f_7fff, true)] {
        for value in [i32::MIN, -1, 0, 1, i32::MAX] {
            let mut cpu = Cpu {
                load: Some(pending(1)),
                ..Cpu::default()
            };
            cpu.registers.gpr[1] = value as u32;
            cpu.overlap[31] = 3;
            cpu.cop0[SR] |= 0x39;
            let slot = step(cpu, word);
            let taken = (value > 0) == positive;
            let target = if taken { 0xbfc2_0000 } else { 0xbfc0_0008 };
            assert_eq!(
                (slot.delay_taken, slot.next, slot.reg(1), slot.overlap[31]),
                (Some(taken), target, 0xfeed_face, 3),
                "{word:08x} r1={value} (taken, next, r1, r31 overlap)"
            );

            // Reserved primary 63 supplies CE=3. Push both user/interrupt
            // mode pairs and retain the branch context even when not taken.
            let fault = step(slot, 0xffff_ffff);
            let cause = if taken { 0xf000_0028 } else { 0xb000_0028 };
            assert_eq!(
                (
                    fault.cop0(CAUSE),
                    fault.cop0(14),
                    fault.cop0(6),
                    fault.cop0(SR)
                ),
                (cause, 0xbfc0_0000, target, 0x0060_0024),
                "{word:08x} r1={value} slot=ffffffff (Cause, EPC, TAR, SR)"
            );
        }
    }
}

#[test]
fn memory_latches_address_and_data_before_load_writeback() {
    // LW/SW r2,-4(r1): RAM alias, scratchpad, timer, SPU, and a bad address.
    for word in [0x8c22_fffc, 0xac22_fffc] {
        for (address, latency, sync) in [
            (0x8000_0040, 12, None),
            (0x1f80_0000, 0, None),
            (0x1f80_1100, 10, Some(12)),
            (0xbf80_1c00, 45, Some(48)),
            (0x1f80_1101, 0, None),
        ] {
            for load in [None, Some(pending(1)), Some(pending(2))] {
                let mut cpu = Cpu {
                    load,
                    ..Cpu::default()
                };
                cpu.registers.gpr[1] = address + 4;
                cpu.registers.gpr[2] = !address;
                cpu.overlap.fill(3);
                cpu.set_dma_cycle_steal(7);
                let mut bus = Probe::new(word);
                cpu.step(&mut bus);
                let mut events = vec![Event::Read(0x1fc0_0000, 4, word)];
                let mut cycles = 5;
                let physical = address & 0x1fff_ffff;
                if address & 3 != 0 {
                    assert_eq!(cpu.cop0(8), address);
                    assert!(cpu.load.is_none());
                } else if word == 0x8c22_fffc {
                    let setup = if latency != 0 && load.is_none() { 2 } else { 0 };
                    cycles += setup + latency;
                    if let Some(time) = sync {
                        events.push(Event::Sync(time + setup));
                    }
                    events.push(Event::Read(physical, 4, 0xcafe_1234));
                    assert_eq!(cpu.reg(2), !address);
                    let next = cpu.load.unwrap();
                    assert_eq!(
                        (next.reg, next.value, next.latency),
                        (2, 0xcafe_1234, latency as u8)
                    );
                } else {
                    if sync.is_some() {
                        events.push(Event::Sync(5));
                    }
                    events.push(Event::Write(physical, 4, !address));
                }
                if let Some(load) = load
                    && (load.reg != 2 || cpu.load.is_none())
                {
                    assert_eq!(cpu.reg(load.reg), load.value);
                }
                let pending = load.map(|load| load.reg);
                assert_eq!(
                    bus.events, events,
                    "{word:08x} address={address:08x} pending={pending:?}"
                );
                assert_eq!(
                    cpu.cycles(),
                    cycles,
                    "{word:08x} address={address:08x} pending={pending:?} events={:?}",
                    bus.events
                );
            }
        }
    }
}

#[test]
fn a_fault_or_irq_in_either_branch_slot_preserves_exception_context() {
    for (branch, taken) in [(0x1000_0004, true), (0x1400_0004, false)] {
        let slot = step(Cpu::default(), branch);
        for (word, code) in [(0x8c02_0002, 4), (0xac02_0002, 5)] {
            for irq in [false, true] {
                let mut cpu = slot.clone();
                cpu.cop0[SR] |= 0x401;
                cpu.set_irq(irq);
                let cpu = step(cpu, word);
                assert_eq!(cpu.cop0(14), 0xbfc0_0000);
                assert_eq!(cpu.cop0(6), slot.next);
                assert_eq!(cpu.cop0(CAUSE) >> 30, 2 + u32::from(taken));
                assert_eq!(cpu.cop0(CAUSE) >> 2 & 31, if irq { 0 } else { code });
            }
        }
    }
}
