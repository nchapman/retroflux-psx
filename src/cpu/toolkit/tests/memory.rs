// SPDX-License-Identifier: GPL-2.0-or-later
use super::{CAUSE, Cpu, Event, Probe, SR, effects::pending, step};

#[test]
fn aliased_base_wraps_before_forwarding_the_pending_load() {
    // LWR r1,4(r1): use the old base for addressing, pending r1 for merging.
    let word = 0x9821_0004;
    let mut cpu = Cpu {
        load: Some(pending(1)),
        ..Cpu::default()
    };
    cpu.registers.gpr[1] = 0xffff_fffd;
    let mut bus = Probe::new(word);
    cpu.step(&mut bus);
    assert_eq!(
        bus.events,
        [
            Event::Read(0x1fc0_0000, 4, word),
            Event::Read(1, 3, 0xcafe_1234),
        ]
    );
    assert_eq!(cpu.cycles(), 10);
    assert_eq!(cpu.reg(1), 0xffff_fffd);
    assert_eq!(step(cpu, 0).reg(1), 0xfefe_1234);
}

#[test]
fn cop2_interlock_precedes_mmio_and_only_the_read_has_a_tail() {
    // LWC2/SWC2 VXY0,-4(r1): the pending base suppresses read setup but
    // doesn't change the address latched before the GTE wait.
    for word in [0xc820_fffc, 0xe820_fffc] {
        let mut cpu = Cpu {
            load: Some(pending(1)),
            gte_done: 17,
            ..Cpu::default()
        };
        cpu.cop0[SR] |= 1 << 30;
        cpu.registers.gpr[1] = 0xbf80_1104;
        cpu.registers.gte.write_data(0, 0x1234_5678);
        let mut bus = Probe::new(word);
        cpu.step(&mut bus);
        let event = if word == 0xc820_fffc {
            assert_eq!(cpu.cycles(), 19);
            assert_eq!(cpu.registers.gte.read_data(0), 0xcafe_1234);
            Event::Read(0x1f80_1100, 4, 0xcafe_1234)
        } else {
            assert_eq!(cpu.cycles(), 17);
            Event::Write(0x1f80_1100, 4, 0x1234_5678)
        };
        assert_eq!(
            bus.events,
            [Event::Read(0x1fc0_0000, 4, word), Event::Sync(17), event]
        );
        assert_eq!(cpu.reg(1), 0xfeed_face);
        assert!(cpu.load.is_none());
    }
}

#[test]
fn partial_words_use_one_mmio_strobe_and_forward_only_to_loads() {
    // r2,-4+lane(r1). The probe returns cafe1234 even for narrow reads.
    // Loads merge with pending feedface; stores still see live 87654321.
    for (load, store, start, width, merged, written) in [
        (0x8822_fffc, 0xa822_fffc, 0, 1, 0x34ed_face, 0x87),
        (0x8822_fffd, 0xa822_fffd, 0, 2, 0x1234_face, 0x8765),
        (0x8822_fffe, 0xa822_fffe, 0, 3, 0xfe12_34ce, 0x87_6543),
        (0x8822_ffff, 0xa822_ffff, 0, 4, 0xcafe_1234, 0x8765_4321),
        (0x9822_fffc, 0xb822_fffc, 0, 4, 0xcafe_1234, 0x8765_4321),
        (0x9822_fffd, 0xb822_fffd, 1, 3, 0xfefe_1234, 0x65_4321),
        (0x9822_fffe, 0xb822_fffe, 2, 2, 0xfeed_1234, 0x4321),
        (0x9822_ffff, 0xb822_ffff, 3, 1, 0xfeed_fa34, 0x21),
    ] {
        let mut cpu = Cpu {
            load: Some(pending(2)),
            ..Cpu::default()
        };
        cpu.registers.gpr[1] = 0xbf80_1104;
        cpu.registers.gpr[2] = 0x8765_4321;
        let mut reader = cpu.clone();
        let mut bus = Probe::new(load);
        reader.step(&mut bus);
        assert_eq!(
            bus.events,
            [
                Event::Read(0x1fc0_0000, 4, load),
                Event::Sync(5),
                Event::Read(0x1f80_1100 + start, width, 0xcafe_1234),
            ]
        );
        assert_eq!(reader.cycles(), 8);
        assert_eq!(reader.reg(2), 0x8765_4321);
        assert_eq!(step(reader, 0).reg(2), merged, "{load:08x}");

        let mut bus = Probe::new(store);
        cpu.step(&mut bus);
        assert_eq!(
            bus.events,
            [
                Event::Read(0x1fc0_0000, 4, store),
                Event::Sync(5),
                Event::Write(0x1f80_1100 + start, width, written),
            ]
        );
        assert_eq!(cpu.cycles(), 5);
        assert_eq!(cpu.reg(2), 0xfeed_face);
        assert!(cpu.load.is_none());
    }
}

#[test]
fn misaligned_transfers_commit_even_a_matching_load_without_touching_mmio() {
    for (word, code, lane) in [
        (0x8422_fffd, 4, 1), // LH
        (0x9422_ffff, 4, 3), // LHU
        (0x8c22_fffe, 4, 2), // LW
        (0xa422_ffff, 5, 3), // SH
        (0xac22_fffe, 5, 2), // SW
    ] {
        let mut cpu = Cpu {
            load: Some(pending(2)),
            ..Cpu::default()
        };
        cpu.registers.gpr[1] = 0xbf80_1104;
        let cpu = step(cpu, word);
        assert_eq!(cpu.cop0(CAUSE) >> 2 & 31, code);
        assert_eq!(cpu.cop0(8), 0xbf80_1100 + lane);
        assert_eq!(cpu.cycles(), 5);
        assert_eq!(cpu.reg(2), 0xfeed_face);
        assert!(cpu.load.is_none());
    }
}
