// SPDX-License-Identifier: GPL-2.0-or-later
use super::*;

fn pads(enabled: [bool; 2]) -> FrontIo {
    let mut io = FrontIo::new(Socket2 {
        pad: true,
        card: false,
    });
    io.configure_dualshock(enabled);
    io
}

// Round-trip every byte boundary, including mode changes before end of packet.
fn packet(io: &mut FrontIo, control: u32, id: u8, cmd: u8, args: &[u8], expected: &[u8]) {
    select(io, control);
    let mut input = [1, cmd, 0]
        .into_iter()
        .chain(args.iter().copied())
        .chain(std::iter::repeat(0));
    for (i, byte) in [0xff, id, 0x5a]
        .into_iter()
        .chain(expected.iter().copied())
        .enumerate()
    {
        let ack = if i == expected.len() + 2 { 0 } else { 64 };
        assert_eq!(
            transfer(io, input.next().unwrap(), ack),
            byte,
            "command {cmd:#x} byte {i}"
        );
        io.restore_serial(decode(&snapshot(io)).unwrap()).unwrap();
    }
    assert_eq!(transfer(io, 0, 0), 0xff);
    io.write(CONTROL, 2, 0);
}

const CENTER: [u8; 6] = [255, 255, 128, 128, 128, 128];

#[test]
fn mixed_pads_and_disconnected_socket_keep_their_own_protocol() {
    let mut io = pads([false, true]);
    assert!(!io.dualshock(0));
    assert!(io.dualshock(1));
    io.set_sticks(0, [0; 4], true);
    io.set_sticks(1, [0, 255, 77, 88], false);
    io.set_buttons(0x4008);
    io.set_second_buttons(0x1206);
    packet(&mut io, SELECT, 0x41, 0x42, &[], &[0xf7, 0xbf]);
    packet(
        &mut io,
        SECOND,
        0x73,
        0x42,
        &[],
        &[0xf9, 0xed, 0, 255, 77, 88],
    );
    select(&mut io, SELECT);
    transfer(&mut io, 1, 64);
    assert_eq!(transfer(&mut io, 0x43, 0), 0x41);
    let mut absent = FrontIo::default();
    absent.configure_dualshock([true, true]);
    select(&mut absent, SECOND);
    assert_eq!(transfer(&mut absent, 1, 0), 0xff);
    card(&mut absent, b'R', 0, 8);
}

#[test]
fn poll_latches_at_sync_and_switch_waits_for_dtr_release_across_restore() {
    let mut io = pads([true, true]);
    select(&mut io, SECOND);
    transfer(&mut io, 1, 64);
    assert_eq!(transfer(&mut io, 0x42, 64), 0x73);
    io.set_sticks(1, [10, 20, 30, 40], true);
    io.set_second_buttons(0x0102);
    assert_eq!(transfer(&mut io, 0, 64), 0x5a);
    io.set_second_buttons(0);
    io.set_sticks(1, [128; 4], true);
    io.write(DATA, 1, 0);
    io.advance(BYTE / 2);
    let mut branch = pads([true, true]);
    branch
        .restore_serial(decode(&snapshot(&io)).unwrap())
        .unwrap();
    for machine in [&mut io, &mut branch] {
        machine.advance(BYTE / 2 + 96);
        assert_eq!(machine.read(DATA, 1), 0xfd);
        machine.write(CONTROL, 2, SECOND | 0x10);
        for byte in [0xfe, 10, 20, 30] {
            assert_eq!(transfer(machine, 0, 64), byte);
        }
        assert_eq!(transfer(machine, 0, 0), 40);
        machine.write(CONTROL, 2, SELECT);
        machine.set_sticks(1, [128; 4], true);
        packet(machine, SECOND, 0x41, 0x42, &[], &[255; 2]);
        packet(machine, SELECT, 0x73, 0x42, &[], &CENTER);
        machine.set_sticks(1, [128; 4], false);
        machine.set_sticks(1, [128; 4], true);
        packet(machine, SECOND, 0x73, 0x42, &[], &CENTER);
    }
    assert_eq!(snapshot(&io), snapshot(&branch));
}

#[test]
fn configuration_queries_mode_lock_and_reset() {
    let mut io = pads([true, true]);
    packet(&mut io, SELECT, 0x73, 0x43, &[1], &CENTER);
    for (cmd, arg, data) in [
        (0x45, 0, [1, 2, 1, 2, 1, 0]),
        (0x46, 0, [0, 0, 1, 2, 0, 10]),
        (0x46, 1, [0, 0, 1, 1, 1, 20]),
        (0x47, 0, [0, 0, 2, 0, 1, 0]),
        (0x4c, 0, [0, 0, 0, 4, 0, 0]),
        (0x4c, 1, [0, 0, 0, 7, 0, 0]),
        (0x4f, 0, [0; 6]),
    ] {
        packet(&mut io, SELECT, 0xf3, cmd, &[arg], &data);
    }
    packet(&mut io, SELECT, 0xf3, 0x44, &[0, 3], &[0; 6]);
    packet(&mut io, SELECT, 0xf3, 0x45, &[], &[1, 2, 0, 2, 1, 0]);
    packet(&mut io, SELECT, 0xf3, 0x42, &[], &CENTER);
    packet(&mut io, SELECT, 0xf3, 0x43, &[0], &[0; 6]);
    io.set_sticks(0, [128; 4], true);
    packet(&mut io, SELECT, 0x41, 0x43, &[1], &[255; 2]);
    packet(&mut io, SELECT, 0xf3, 0x44, &[1, 2], &[0; 6]);
    packet(&mut io, SELECT, 0xf3, 0x43, &[0], &[0; 6]);
    io.set_sticks(0, [128; 4], true);
    packet(&mut io, SELECT, 0x73, 0x42, &[], &CENTER);
    io.set_sticks(0, [128; 4], false);
    io.set_sticks(0, [128; 4], true);
    packet(&mut io, SELECT, 0x41, 0x43, &[1], &[255; 2]);
    io.reset();
    assert_eq!(snapshot(&io), snapshot(&pads([true, true])));
}

#[test]
fn rumble_is_per_pad_survives_restore_and_switches_protocol_on_entry() {
    let mut io = pads([true, true]);
    packet(&mut io, SECOND, 0x73, 0x42, &[0x40, 1], &CENTER);
    assert_eq!(io.motors(1), [255, 0]);
    assert_eq!(io.motors(0), [0; 2]);
    packet(&mut io, SECOND, 0x73, 0x43, &[1], &CENTER);
    assert_eq!(io.motors(1), [0; 2]);
    packet(
        &mut io,
        SECOND,
        0xf3,
        0x4d,
        &[0, 1, 255, 255, 255, 255],
        &[255; 6],
    );
    packet(&mut io, SECOND, 0xf3, 0x43, &[0], &[0; 6]);
    packet(&mut io, SECOND, 0x73, 0x42, &[1, 125], &CENTER);
    let running = snapshot(&io);
    assert_eq!(io.motors(1), [255, 125]);
    assert_eq!(io.motors(0), [0; 2]);
    packet(&mut io, SECOND, 0x73, 0x42, &[2, 0], &CENTER);
    assert_eq!(io.motors(1), [0; 2]);
    io.restore_serial(decode(&running).unwrap()).unwrap();
    assert_eq!(io.motors(1), [255, 125]);
    io.reset();
    assert_eq!(io.motors(1), [0; 2]);
}

#[test]
fn actuator_mapping_echo_readback_and_extended_digital_poll() {
    let mut io = pads([true, false]);
    packet(&mut io, SELECT, 0x73, 0x42, &[0x40, 1], &CENTER);
    assert_eq!(io.motors(0), [255, 0]);
    packet(&mut io, SELECT, 0x73, 0x43, &[1], &CENTER);
    assert_eq!(io.motors(0), [0, 0]);
    let map = [255, 0, 1, 255, 255, 7];
    packet(&mut io, SELECT, 0xf3, 0x4d, &map, &[255; 6]);
    packet(&mut io, SELECT, 0xf3, 0x4d, &map, &map);
    packet(&mut io, SELECT, 0xf3, 0x44, &[0, 3], &[0; 6]);
    packet(&mut io, SELECT, 0xf3, 0x43, &[0], &[0; 6]);
    packet(&mut io, SELECT, 0x41, 0x42, &[0, 1, 91], &[255, 255, 0, 0]);
    packet(&mut io, SELECT, 0x41, 0x43, &[1], &[255; 2]);
    assert_eq!(io.motors(0), [255, 91]);
    assert_eq!(io.motors(1), [0, 0]);
    for (motor, value) in [(0, 1), (1, 91)] {
        packet(
            &mut io,
            SELECT,
            0xf3,
            0x48,
            &[motor],
            &[0, 0, 0, 0, 1, value],
        );
    }
}

#[test]
fn invalid_commands_stop_ack_and_incompatible_restore_is_atomic() {
    let mut io = pads([true, true]);
    select(&mut io, SELECT);
    transfer(&mut io, 1, 64);
    assert_eq!(transfer(&mut io, 0x44, 0), 0x73);
    packet(&mut io, SELECT, 0x73, 0x43, &[1], &CENTER);
    select(&mut io, SELECT);
    transfer(&mut io, 1, 64);
    assert_eq!(transfer(&mut io, 0x44, 64), 0xf3);
    let before = snapshot(&io);
    for enabled in [[false, true], [true, false]] {
        assert!(io.restore_serial(pads(enabled).serial_state()).is_err());
        assert_eq!(snapshot(&io), before);
    }
    let mut bad = before;
    bad[37] = 7; // Payload cursor past the last byte.
    assert!(decode::<SerialState>(&bad).is_err());
    assert_eq!(transfer(&mut io, 1, 0), 0x5a);
    assert_eq!(transfer(&mut io, 0, 0), 0xff);
}
