use super::{System, discs};
use crate::{Core, DISC, mode};
use retroflux_sdk::Emulator;

pub(crate) fn mounted() -> Core {
    let mut system = discs::make([1, 2]);
    Core {
        disc_menu: crate::disc_menu::Menu::boot(&mut system, "1").unwrap(),
        cpu_notice: None,
        told: None,
        system,
        av: mode(320, 240, 2560, true, None),
    }
}

#[test]
fn startup_commands_distinguish_open_empty_and_inserted() {
    for (value, open, inserted) in [
        ("open", true, None),
        ("empty", false, None),
        ("2", false, Some(2)),
        ("8", false, Some(1)),
    ] {
        let mut core = mounted();
        core.disc_menu = crate::disc_menu::Menu::boot(&mut core.system, value).unwrap();
        assert_eq!(core.tray_open(), open);
        assert_eq!(core.inserted_disc(), inserted);
        assert_eq!(core.disc_menu.notice.is_some(), value == "8");
    }
}

#[test]
fn restoring_does_not_suppress_a_retry_of_an_unavailable_boot_disc() {
    let mut core = mounted();
    core.disc_menu = crate::disc_menu::Menu::boot(&mut core.system, "8").unwrap();
    let mut snapshot = vec![0; Core::STATE_BYTES];
    core.serialize(&mut snapshot).unwrap();
    core.unserialize(&snapshot).unwrap();
    core.disc_menu.notice.take();
    core.set_option(DISC, "8").unwrap();
    assert!(core.disc_menu.notice.unwrap().contains("outside"));
}

#[test]
fn repeated_failed_disc_request_is_not_silently_dropped() {
    let mut core = mounted();
    for _ in 0..2 {
        core.set_option(DISC, "3").unwrap();
        assert!(core.disc_menu.notice.take().is_some());
        assert_eq!(core.inserted_disc(), Some(1));
    }
}

#[test]
fn restored_drive_reports_actual_media_and_ignores_stale_menu_until_rearmed() {
    let mut core = mounted();
    core.set_option(DISC, "open").unwrap();
    let mut open = vec![0; Core::STATE_BYTES];
    core.serialize(&mut open).unwrap();
    core.set_option(DISC, "2").unwrap();
    core.unserialize(&open).unwrap();
    core.set_option(DISC, "2").unwrap();
    assert_eq!(core.inserted_disc(), None);
    assert!(core.disc_menu.notice.take().unwrap().contains("open"));
    core.set_option(DISC, "status").unwrap();
    assert!(core.disc_menu.notice.take().unwrap().contains("open"));
    core.set_option(DISC, "2").unwrap();
    assert_eq!(core.inserted_disc(), Some(2));
}

#[test]
fn motor_writes_reach_host_after_the_next_input_latch() {
    let mut core = mounted();
    let system = &mut core.system;
    let io = system.controllers();
    io.configure_dualshock([true, false]);
    const DATA: u32 = 0x1f80_1040;
    io.write(DATA + 8, 2, 0xd);
    io.write(DATA + 14, 2, 136);
    io.write(DATA + 10, 2, 3);
    // A guest poll requesting the legacy weak motor during frame N.
    for byte in [1, 0x42, 0, 0x40, 1, 0, 0, 0, 0] {
        io.write(DATA, 1, byte);
        io.advance(1200);
        io.read(DATA, 1);
    }
    io.write(DATA + 10, 2, 0);
    assert_eq!(io.motors(0), [255, 0]);
    // N+1 publishes the previous input buffer, then latches the new request.
    assert_eq!(system.motor_output(0), Some([0, 0]));
    system.run_frame(0).unwrap();
    assert_eq!(system.motor_output(0), Some([255, 0]));
    let mut snapshot = vec![0; System::STATE_BYTES];
    system.serialize(&mut snapshot).unwrap();
    system.reset();
    assert_eq!(system.motor_output(0), Some([0, 0]));
    system.unserialize(&snapshot).unwrap();
    assert_eq!(system.motor_output(0), Some([255, 0]));
}

#[test]
fn borrowed_audio_matches_standalone_even_after_rejected_submission() {
    let mut standalone = discs::make([1]);
    let mut direct = discs::make([1]);
    for rejected in [true, false] {
        standalone.run_frame(0).unwrap();
        direct.run_pads([0, 0]).unwrap();
        let result = direct.drain_audio(|pairs| {
            assert!(!pairs.is_empty());
            assert_eq!(pairs, standalone.audio());
            if rejected { Err("short write") } else { Ok(()) }
        });
        assert_eq!(result.is_err(), rejected);
        assert_eq!(direct.audio.capacity(), 0);
        let mut expected = vec![0; System::STATE_BYTES];
        let mut actual = vec![0; System::STATE_BYTES];
        standalone.serialize(&mut expected).unwrap();
        direct.serialize(&mut actual).unwrap();
        assert!(actual == expected);
    }
}

#[test]
fn a_player_who_chose_the_gpu_hears_once_that_it_is_missing() {
    let mut core = mounted();
    assert_eq!(core.gpu_notice(), None);
    let settings = |hardware| crate::gpu::Settings {
        shift: 1,
        hardware,
        ..Default::default()
    };
    core.system.enhance(settings(false));
    assert_eq!(core.gpu_notice(), None);
    assert!(!retroflux_sdk::Emulator::wants_hardware(&core));
    core.system.enhance(settings(true));
    assert!(retroflux_sdk::Emulator::wants_hardware(&core));
    assert!(core.gpu_notice().is_some());
    assert_eq!(core.gpu_notice(), None);
}

#[test]
fn a_player_who_wants_the_recompiler_hears_when_it_cannot_run() {
    let mut core = mounted();
    let recompiler = [(crate::CPU, "recompiler")];
    assert_eq!(crate::choose_cpu(&mut core.system, &[]), None);
    let notice = crate::choose_cpu(&mut core.system, &recompiler);
    let generates = cfg!(any(
        target_arch = "aarch64",
        target_arch = "x86_64",
        target_arch = "arm"
    ));
    assert_eq!(notice.is_none(), generates);
    core.system.enhance(crate::enhancements(&[
        (crate::GEOMETRY, "vertices"),
        (crate::CPU, "recompiler"),
    ]));
    // Their own choice, and the option told them.
    assert_eq!(crate::choose_cpu(&mut core.system, &recompiler), None);
    assert!(!core.system.recompile(true));
}

#[test]
fn sdk_disc_selection_survives_reset_and_restore_even_when_empty() {
    let mut core = mounted();
    let drive = core.disc_drive().expect("PSX exposes its drive");
    assert_eq!(Core::DISC_CONTROL, retroflux_sdk::DiscControl::Fixed);
    assert_eq!(drive.count(), 2);
    assert_eq!(drive.selected(), Some(0));
    assert_eq!(drive.image(0).unwrap().label, Some("fixture"));
    assert!(drive.image(2).is_none());
    assert!(drive.select(Some(1)).is_err());
    assert!(drive.set_initial(2).is_err());
    drive.set_ejected(true).unwrap();
    assert!(drive.select(Some(u32::MAX)).is_err());
    assert_eq!(drive.selected(), Some(0));
    let mut state = vec![0; Core::STATE_BYTES];
    for selection in [Some(1), None] {
        core.disc_drive().unwrap().select(selection).unwrap();
        assert_eq!(core.inserted_disc(), None);
        core.serialize(&mut state).unwrap();
        core.disc_drive().unwrap().select(Some(0)).unwrap();
        core.disc_drive().unwrap().set_ejected(false).unwrap();
        core.unserialize(&state).unwrap();
        core.reset().unwrap();
        core.set_option(DISC, "1").unwrap();
        let drive = core.disc_drive().unwrap();
        assert!(drive.ejected());
        assert_eq!(drive.selected(), selection);
        drive.set_ejected(false).unwrap();
        assert!(core.disc_menu.notice.is_none());
        assert_eq!(core.inserted_disc(), selection.map(|_| 2));
        let drive = core.disc_drive().unwrap();
        drive.set_ejected(true).unwrap();
        assert_eq!(drive.selected(), selection);
    }
}

#[test]
fn initial_disc_keeps_controller_and_interrupt_state_consistent() {
    let mut core = mounted();
    // Exercise the drive directly, bypassing the session's startup cutoff.
    let bus = &mut core.system.bus;
    bus.devices.cd.write(3, 0x20);
    bus.devices.cd.write(0, 1);
    bus.devices.cd.write(2, 0x10);
    assert!(bus.devices.cd.irq());
    bus.interrupts.set(4, true);
    core.disc_drive().unwrap().set_initial(1).unwrap();
    let mut state = vec![0; Core::STATE_BYTES];
    core.serialize(&mut state).unwrap();
    core.unserialize(&state).unwrap();
}

#[test]
fn sdk_initial_disc_supersedes_boot_command_without_a_lid_event() {
    let mut cold = mounted();
    cold.disc_menu = crate::disc_menu::Menu::boot(&mut cold.system, "2").unwrap();
    let mut expected = vec![0; Core::STATE_BYTES];
    cold.serialize(&mut expected).unwrap();
    let mut actual = vec![0; Core::STATE_BYTES];
    for value in ["open", "empty", "1", "8"] {
        let mut core = mounted();
        core.disc_menu = crate::disc_menu::Menu::boot(&mut core.system, value).unwrap();
        core.disc_drive().unwrap().set_initial(1).unwrap();
        core.set_option(DISC, value).unwrap();
        assert_eq!(core.inserted_disc(), Some(2));
        assert!(core.disc_menu.notice.is_none());
        core.serialize(&mut actual).unwrap();
        assert!(actual == expected, "boot command {value}");
    }
    // A host may also manipulate the drive before the first frame.
    let mut core = mounted();
    let drive = core.disc_drive().unwrap();
    drive.set_ejected(true).unwrap();
    drive.set_ejected(false).unwrap();
    drive.set_initial(1).unwrap();
    core.serialize(&mut actual).unwrap();
    assert!(actual == expected);
}
