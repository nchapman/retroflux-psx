// SPDX-License-Identifier: GPL-2.0-or-later
mod dualshock;

use super::*;
use retroflux_state::{State, decode, encode};

#[test]
fn invalid_widths_have_no_serial_side_effects() {
    let mut io = FrontIo::default();
    for width in [0, 5, u32::MAX] {
        io.write(CONTROL, width, 7);
        assert_eq!(io.read(DATA, width), 0);
        assert_eq!(io.read(CONTROL, 2), 0);
        assert_eq!(io.next_event(), None);
    }
}

const PERIOD: u32 = 136;
const BYTE: u32 = 8 * PERIOD;
const SELECT: u32 = 0x1003;

fn select(io: &mut FrontIo, control: u32) {
    io.write(CONTROL, 2, 0x40);
    io.write(MODE, 2, 0xd);
    io.write(BAUD, 2, PERIOD);
    io.write(CONTROL, 2, control);
    assert_eq!(io.read(DATA, 1), 0);
}

fn transfer(io: &mut FrontIo, input: u8, delay: u32) -> u8 {
    io.write(DATA, 1, input.into());
    assert_eq!(io.read(STATUS, 2), 0);
    io.advance(BYTE - 1);
    assert_eq!(io.read(STATUS, 2), 0);
    io.advance(1);
    assert_eq!(io.read(STATUS, 2), 3);
    let byte = io.read(DATA, 1) as u8;
    if delay != 0 {
        assert_eq!(io.next_event(), Some(delay));
        io.advance(delay - 1);
        assert!(!io.irq());
        io.advance(1);
        assert!(io.irq());
        assert_eq!(io.read(STATUS, 2), 0x281);
        let control = io.read(CONTROL, 2);
        io.write(CONTROL, 2, control | 0x10);
        io.advance(31);
        assert_eq!(io.read(STATUS, 2), 0x81);
        io.advance(1);
    }
    assert_eq!(io.next_event(), None);
    assert_eq!(io.read(STATUS, 2), 1);
    byte
}

#[test]
fn digital_poll_latches_at_command_and_stops_acknowledging() {
    let mut io = FrontIo::default();
    select(&mut io, SELECT);
    assert_eq!(transfer(&mut io, 1, 64), 0xff);
    io.set_buttons(0x4008);
    assert_eq!(transfer(&mut io, 0x42, 64), 0x41);
    io.set_buttons(0);
    assert_eq!(transfer(&mut io, 0, 64), 0x5a);
    assert_eq!(transfer(&mut io, 0, 64), 0xf7);
    assert_eq!(transfer(&mut io, 0, 0), 0xbf);
    assert_eq!(transfer(&mut io, 1, 0), 0xff);
}

#[test]
fn disconnected_second_port_and_unsupported_commands() {
    let mut io = FrontIo::default();
    for device in [1, 0x81] {
        select(&mut io, SELECT | 0x2000);
        assert_eq!(transfer(&mut io, device, 0), 0xff);
        assert_eq!(transfer(&mut io, 0x42, 0), 0xff);
        select(&mut io, SELECT);
        transfer(&mut io, device, if device == 1 { 64 } else { 256 });
        transfer(&mut io, 0x53, 0);
        assert_eq!(transfer(&mut io, 1, 0), 0xff);
    }
}

#[test]
fn divider_masks_completion_irqs_and_receive_replication() {
    for irq in [0x400, 0x800] {
        let mut io = FrontIo::default();
        io.write(MODE, 2, 0xfffe);
        assert_eq!(io.read(MODE, 2), 0x13e);
        io.write(BAUD, 2, 3);
        io.write(DATA, 1, 1);
        io.read(DATA, 1);
        io.write(CONTROL, 2, irq | 3);
        assert_eq!(io.next_event(), Some(48));
        io.advance(48 * 8);
        assert_eq!(io.read(STATUS, 2), 0x203);
        assert_eq!(io.read(DATA, 4), u32::MAX);
        io.write(CONTROL, 2, 0x40);
        assert_eq!(io.read(STATUS, 2), 1);
        assert_eq!(io.next_event(), None);
        io.write(CONTROL, 2, 4);
        io.read(DATA, 1);
        assert_eq!(io.next_event(), Some(32));
        io.advance(256);
        assert_eq!(io.read(DATA, 2), 0xffff);
    }
}

#[test]
fn formatted_card_matches_reference_load_sha256() {
    // Use the standard library of the project's Python tooling, not a second
    // implementation of SHA-256 in the emulator.
    use std::io::Write;
    use std::process::{Command, Stdio};
    let io = FrontIo::default();
    assert_eq!(io.card().len(), 131072);
    let mut digest = Command::new("python3")
        .args([
            "-c",
            "import hashlib,sys; print(hashlib.sha256(sys.stdin.buffer.read()).hexdigest())",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    digest.stdin.take().unwrap().write_all(io.card()).unwrap();
    let result = digest.wait_with_output().unwrap();
    assert!(result.status.success());
    assert_eq!(
        result.stdout,
        b"78b6d4ac9ab4d23caf7e5f04f83539bf5d994cccfb0a709d14ac53d05c8e21ef\n"
    );
}

fn card(io: &mut FrontIo, command: u8, sector: u16, flag: u8) {
    select(io, SELECT);
    card_header(io, command, sector, flag);
}

fn card_header(io: &mut FrontIo, command: u8, sector: u16, flag: u8) {
    let [hi, lo] = sector.to_be_bytes();
    let header = [0x81, command, 0, 0, hi, lo].map(|input| transfer(io, input, 256));
    assert_eq!(header, [0xff, flag, 0x5a, 0x5d, 0, hi]);
}

fn stage(io: &mut FrontIo, sector: u16, xor: u8) {
    select(io, SELECT);
    stage_selected(io, sector, xor);
}

fn stage_selected(io: &mut FrontIo, sector: u16, xor: u8) {
    card_header(io, b'W', sector, 8);
    let mut echo = sector as u8;
    for byte in (0..127).chain([0xfe]) {
        assert_eq!(transfer(io, byte, 256), echo);
        echo = byte;
    }
    assert_eq!(transfer(io, xor, 256), 0xfe);
    assert_eq!(transfer(io, 0, 256), 0x5c);
}

#[test]
fn serial_write_commits_at_final_ack_then_reads_back_with_checksum() {
    let mut io = FrontIo::default();
    stage(&mut io, 1023, 0x7d);
    io.write(DATA, 1, 0);
    io.advance(BYTE - 1);
    let checkpoint: SerialState = decode(&snapshot(&io)).unwrap();
    let mut branch = io.clone();
    assert_eq!(io.card()[CARD_SIZE - 1], 0);
    io.advance(1);
    assert_eq!(io.card()[CARD_SIZE - 1], 0xfe);
    assert_eq!(io.card_changes(), 1);
    assert_eq!(io.read(DATA, 1), 0x5d);
    io.advance(288);
    io.write(CONTROL, 2, SELECT | 0x10);
    assert_eq!(transfer(&mut io, 0, 0), b'G');
    branch.card_mut()[0] = 42;
    branch.write(CONTROL, 2, 0);
    branch.advance(1);
    assert_eq!(branch.card()[CARD_SIZE - 1], 0);
    branch.restore_serial(checkpoint.clone()).unwrap();
    branch.advance(1);
    assert_eq!(branch.card()[0], 42);
    assert_eq!(&branch.card()[1..], &io.card()[1..]);
    // Replaying against already-committed host RAM must not dirty it twice.
    branch.restore_serial(checkpoint).unwrap();
    branch.advance(1);
    assert_eq!(branch.card_changes(), 1);
    read_last_sector(&mut io, 0);
}

fn read_last_sector(io: &mut FrontIo, flag: u8) {
    select(io, SELECT);
    read_selected(io, flag);
}

fn read_selected(io: &mut FrontIo, flag: u8) {
    card_header(io, b'R', 1023, flag);
    for expected in [0x5c, 0x5d, 3, 0xff]
        .into_iter()
        .chain(0..127)
        .chain([0xfe, 0x7d])
    {
        assert_eq!(transfer(io, 0, 256), expected);
    }
    assert_eq!(transfer(io, 0, 0), b'G');
}

#[test]
fn serial_sector_survives_a_host_file_and_fresh_process() -> std::io::Result<()> {
    use std::fs::{self, File};
    use std::io::{Read, Write};
    use std::process::Command;

    const CHILD: &str = "PSX_TEST_CARD_READER";
    let mut io = FrontIo::default();
    if std::env::var_os(CHILD).is_some() {
        assert_eq!(io.card()[CARD_SIZE - 1], 0);
        std::io::stdin().read_exact(io.card_mut())?;
        read_last_sector(&mut io, 8);
        return Ok(());
    }

    stage(&mut io, 1023, 0x7d);
    assert_eq!(transfer(&mut io, 0, 256), 0x5d);
    assert_eq!(transfer(&mut io, 0, 0), b'G');
    let path = std::env::temp_dir().join(format!("psx-card-{}.mcr", std::process::id()));
    let mut file = File::create_new(&path)?;
    file.write_all(io.card())?;
    file.sync_all()?;
    drop(file);
    let reader = File::open(&path)?;
    fs::remove_file(path)?;
    let result = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "frontio::tests::serial_sector_survives_a_host_file_and_fresh_process",
        ])
        .env(CHILD, "1")
        .stdin(reader)
        .output()?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stdout)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
    Ok(())
}

#[test]
fn invalid_checksum_and_out_of_range_access_do_not_mutate_card() {
    let mut io = FrontIo::default();
    let initial = io.card().to_vec();
    for (sector, xor, status) in [(0, 1, b'N'), (1024, 0x85, 0xff)] {
        stage(&mut io, sector, xor);
        assert_eq!(transfer(&mut io, 0, 256), 0x5d);
        assert_eq!(transfer(&mut io, 0, 0), status);
        assert_eq!(io.card(), initial);
        assert_eq!(io.card_changes(), 0);
    }
    card(&mut io, b'R', 1024, 8);
    for byte in [0x5c, 0x5d, 0xff] {
        assert_eq!(transfer(&mut io, 0, 256), byte);
    }
    assert_eq!(transfer(&mut io, 0, 0), 0xff);
}

fn snapshot(io: &FrontIo) -> [u8; SerialState::SIZE] {
    let mut bytes = [0; SerialState::SIZE];
    encode(&io.serial_state(), &mut bytes).unwrap();
    bytes
}

#[test]
fn snapshot_preserves_latched_pad_and_pending_ack() {
    let mut io = FrontIo::default();
    select(&mut io, SELECT);
    transfer(&mut io, 1, 64);
    io.set_buttons(0x1234);
    io.write(DATA, 1, 0x42);
    io.advance(BYTE + 63);
    io.set_buttons(0);
    let mut branch = FrontIo::default();
    branch
        .restore_serial(decode(&snapshot(&io)).unwrap())
        .unwrap();
    for port in [&mut io, &mut branch] {
        assert_eq!(port.next_event(), Some(1));
        port.advance(1);
        assert!(port.irq());
        assert_eq!(port.read(DATA, 1), 0x41);
        port.write(CONTROL, 2, SELECT | 0x10);
        port.advance(32);
        assert_eq!(transfer(port, 0, 64), 0x5a);
        assert_eq!(transfer(port, 0, 64), 0xcb);
        assert_eq!(transfer(port, 0, 0), 0xed);
    }
    assert_eq!(snapshot(&io), snapshot(&branch));
}

#[test]
fn snapshot_rejects_invalid_shift_phase_and_card_indices() {
    let mut io = FrontIo::default();
    card(&mut io, b'R', 0, 8);
    for _ in 0..3 {
        transfer(&mut io, 0, 256);
    }
    let bytes = snapshot(&io);
    io.card_mut().fill(0xaa);
    assert_eq!(bytes, snapshot(&io));
    io.restore_serial(decode(&bytes).unwrap()).unwrap();
    assert_eq!(transfer(&mut io, 0, 256), 0);
    assert_eq!(transfer(&mut io, 0, 256), 0xaa);
    // TX remaining, port bit, phase tag, byte cursor, sector high byte.
    for (offset, value) in [(8, 9), (32, 8), (35, 255), (36, 128), (44, 4)] {
        let mut bad = bytes;
        bad[offset] = value;
        assert!(decode::<SerialState>(&bad).is_err(), "offset {offset}");
    }
}

#[test]
fn snapshot_resumes_partial_sector_with_running_checksum() {
    let mut io = FrontIo::default();
    card(&mut io, b'W', 100, 8);
    transfer(&mut io, 0x35, 256);
    let mut branch = FrontIo::default();
    branch
        .restore_serial(decode(&snapshot(&io)).unwrap())
        .unwrap();
    for port in [&mut io, &mut branch] {
        for _ in 1..128 {
            transfer(port, 0xaa, 256);
        }
        transfer(port, 100 ^ 0x35 ^ 0xaa, 256);
        transfer(port, 0, 256);
        transfer(port, 0, 256);
        assert_eq!(transfer(port, 0, 0), b'G');
        assert_eq!(port.card_changes(), 1);
        assert_eq!(port.card()[100 * 128], 0x35);
    }
    assert_eq!(io.card(), branch.card());
    assert_eq!(snapshot(&io), snapshot(&branch));
}

const SECOND: u32 = SELECT | 0x2000;

#[test]
fn sockets_poll_independent_pads_and_switching_cancels_dsr() {
    let mut io = FrontIo::new(Socket2 {
        pad: true,
        card: false,
    });
    io.set_buttons(0x1234);
    io.set_second_buttons(0x5678);
    select(&mut io, SECOND);
    assert_eq!(transfer(&mut io, 0x81, 0), 0xff);
    for (control, low, high) in [(SELECT, 0x34, 0x12), (SECOND, 0x78, 0x56)] {
        select(&mut io, control);
        assert_eq!(transfer(&mut io, 1, 64), 0xff);
        assert_eq!(transfer(&mut io, 0x42, 64), 0x41);
        assert_eq!(transfer(&mut io, 0, 64), 0x5a);
        assert_eq!(transfer(&mut io, 0, 64), !low);
        assert_eq!(transfer(&mut io, 0, 0), !high);
    }
    for elapsed in [63, 64] {
        select(&mut io, SECOND);
        io.write(DATA, 1, 1);
        io.advance(BYTE + elapsed);
        assert_eq!(io.read(DATA, 1), 0xff);
        io.write(CONTROL, 2, SELECT | 0x10);
        assert_eq!(io.next_event(), None);
        assert_eq!(io.read(STATUS, 2), 1);
        assert_eq!(transfer(&mut io, 0x81, 256), 0xff);
    }
}

#[test]
fn switching_before_commit_discards_staged_card_without_crossing_slots() {
    let config = Socket2 {
        pad: false,
        card: true,
    };
    let mut io = FrontIo::new(config);
    let initial = io.card().to_vec();
    assert_eq!(initial.len(), 2 * CARD_SIZE);
    assert_eq!(initial[..CARD_SIZE], initial[CARD_SIZE..]);
    select(&mut io, SECOND);
    assert_eq!(transfer(&mut io, 1, 0), 0xff);
    for (from, to) in [(SELECT, SECOND), (SECOND, SELECT)] {
        select(&mut io, from);
        stage_selected(&mut io, 1023, 0x7d);
        io.write(DATA, 1, 0);
        io.advance(BYTE - 1);
        io.write(CONTROL, 2, to);
        io.advance(1);
        assert_eq!(io.next_event(), None);
        assert_eq!(io.card(), initial);
        assert_eq!(io.card_changes(), 0);
    }
    select(&mut io, SECOND);
    stage_selected(&mut io, 1023, 0x7d);
    let staged = decode(&snapshot(&io)).unwrap();
    // A forged configuration must not resume a write into an absent card.
    let mut forged = snapshot(&io);
    forged[SerialState::SIZE - 1] = 0;
    assert!(decode::<SerialState>(&forged).is_err());
    io.reset();
    assert_eq!(io.card(), initial);
    io.restore_serial(staged).unwrap();
    assert_eq!(transfer(&mut io, 0, 256), 0x5d);
    assert_eq!(transfer(&mut io, 0, 0), b'G');
    assert_eq!(io.card_changes(), 1);
    assert_eq!(io.card()[..CARD_SIZE], initial[..CARD_SIZE]);
    card(&mut io, b'R', 1023, 8);
    select(&mut io, SECOND);
    read_selected(&mut io, 0);
    let mut fresh = FrontIo::new(config);
    fresh.card_mut().copy_from_slice(io.card());
    for machine in [&mut fresh, &mut io] {
        machine.reset();
        select(machine, SECOND);
        read_selected(machine, 8);
    }
}
