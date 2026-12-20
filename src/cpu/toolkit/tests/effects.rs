// SPDX-License-Identifier: GPL-2.0-or-later
use super::{CAUSE, Cpu, Load, Plan, SR, assert_same, compare, compare_plan, compare_with};

fn pending(reg: usize) -> Load {
    Load {
        reg,
        value: 0xfeed_face,
        latency: 5,
    }
}

#[test]
fn branches_use_live_operands_before_load_writeback() {
    // BEQ/BNE r1,r2,-2. Keep the same plan while the condition changes.
    for (word, branch_if_equal) in [(0x1022_fffe, true), (0x1422_fffe, false)] {
        let plan = Plan::decode(word);
        for equal in [false, true] {
            for load in [None, Some(pending(1)), Some(pending(2))] {
                let mut cpu = Cpu {
                    load,
                    ..Cpu::default()
                };
                cpu.gpr[1] = 1;
                cpu.gpr[2] = u32::from(equal);
                cpu.overlap.fill(3);
                let base = cpu.next;
                let cpu = compare_plan(cpu, word, true, plan);
                let taken = equal == branch_if_equal;
                assert_eq!(cpu.delay_taken, Some(taken));
                assert_eq!(cpu.next, if taken { base - 8 } else { base + 4 });
                if let Some(load) = load {
                    assert_eq!(cpu.reg(load.reg), load.value);
                }
            }
        }
    }
}

#[test]
fn memory_rebinds_address_data_and_pending_load_across_bus_regions() {
    // LW/SW r2,-4(r1): RAM alias, scratchpad, timer, SPU, and a bad address.
    for word in [0x8c22_fffc, 0xac22_fffc] {
        let plan = Plan::decode(word);
        for address in [
            0x8000_0040,
            0x1f80_0000,
            0x1f80_1100,
            0xbf80_1c00,
            0x1f80_1101,
        ] {
            for load in [None, Some(pending(1)), Some(pending(2))] {
                let mut cpu = Cpu {
                    load,
                    ..Cpu::default()
                };
                cpu.gpr[1] = address + 4;
                cpu.gpr[2] = !address;
                cpu.overlap.fill(3);
                cpu.set_dma_cycle_steal(7);
                let cpu = compare_plan(cpu, word, true, plan);
                if address & 3 != 0 {
                    assert_eq!(cpu.cop0(8), address);
                    assert!(cpu.load.is_none());
                } else if word == 0x8c22_fffc {
                    // A successful second LW to r2 cancels rather than commits.
                    assert_eq!(cpu.reg(2), !address);
                    assert_eq!(cpu.load.unwrap().reg, 2);
                }
            }
        }
    }
}

#[test]
fn a_fault_or_irq_in_either_branch_slot_preserves_exception_context() {
    for (branch, taken) in [(0x1000_0004, true), (0x1400_0004, false)] {
        let slot = compare(Cpu::default(), branch, true);
        for (word, code) in [(0x8c02_0002, 4), (0xac02_0002, 5)] {
            for irq in [false, true] {
                let mut cpu = slot.clone();
                cpu.cop0[SR] |= 0x401;
                cpu.set_irq(irq);
                let cpu = compare(cpu, word, !irq);
                assert_eq!(cpu.cop0(14), 0xbfc0_0000); // EPC
                assert_eq!(cpu.cop0(6), slot.next); // TAR
                assert_eq!(cpu.cop0(CAUSE) >> 30, 2 + u32::from(taken));
                assert_eq!(cpu.cop0(CAUSE) >> 2 & 31, if irq { 0 } else { code });
            }
        }
    }
}

#[test]
fn stale_plans_decline_before_any_dependency_or_bus_effect() {
    for word in [
        0x0022_1820,
        0x0022_1821,
        0x0022_1823,
        0x2422_0001,
        0x0002_1840,
        0x1022_0001,
        0x1422_0001,
        0x8c22_0000,
        0xac22_0000,
    ] {
        let plan = Plan::decode(word);
        for changed in [word ^ (1 << 21), word ^ 1, 0xffff_ffff] {
            let mut cpu = Cpu::default();
            cpu.gpr[1] = 0x1f80_1100;
            cpu.gpr[2] = 42;
            cpu.overlap.fill(3);
            cpu.load = Some(pending(2));
            compare_with(cpu, changed, false, |direct, fetched| {
                let before = direct.cpu.clone();
                let events = direct.bus.events.len();
                let result = plan.guarded(direct, fetched);
                assert_same(changed, &before, direct.cpu);
                assert_eq!(direct.bus.events.len(), events);
                result
            });
        }
    }
}
