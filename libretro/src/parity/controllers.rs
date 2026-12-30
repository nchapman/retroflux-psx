//! Exercise both analog ports through the real export on its owner thread.
use super::*;

thread_local! {
    pub(super) static ACTIVE: Cell<bool> = const { Cell::new(false) };
    static MOTORS: RefCell<Vec<(u32, u32, u16)>> = const { RefCell::new(Vec::new()) };
    static AXES: Cell<[[i16; 4]; 2]> = const { Cell::new([[0; 4]; 2]) };
}

pub(super) fn options() -> &'static [(&'static str, &'static str)] {
    if ACTIVE.get() {
        &[
            ("retroflux_psx_pad1", "dualshock"),
            ("retroflux_psx_pad2", "dualshock"),
            ("retroflux_psx_analog_toggle", "enabled"),
            ("retroflux_psx_analog_toggle_combo", "l3+r3"),
            ("retroflux_psx_analog_toggle_hold", "0"),
        ]
    } else {
        &[]
    }
}

pub(super) extern "C" fn rumble(port: u32, effect: u32, strength: u16) -> bool {
    MOTORS.with_borrow_mut(|events| events.push((port, effect, strength)));
    true
}

pub(super) fn input(port: u32, device: u32, index: u32, id: u32) -> i16 {
    match device {
        sys::RETRO_DEVICE_ANALOG if port < 2 && index < 2 && id < 2 => {
            AXES.get()[port as usize][(index * 2 + id) as usize]
        }
        sys::RETRO_DEVICE_JOYPAD => i16::from(
            (port == 0 && id == Button::L3.control().id)
                || (port == 1 && id == Button::R3.control().id),
        ),
        _ => 0,
    }
}

fn run(host: &mut TestHost<Core>, axes: [[i16; 4]; 2]) -> Result<Checkpoint, CoreError> {
    AXES.set(axes);
    let mut controls = vec![
        ((0, Button::L3.control()), 1),
        ((1, Button::R3.control()), 1),
    ];
    for (port, sticks) in axes.into_iter().enumerate() {
        for (i, value) in sticks.into_iter().enumerate() {
            let axis = Control::analog(
                [AnalogStick::Left, AnalogStick::Right][i / 2],
                [AnalogAxis::X, AnalogAxis::Y][i % 2],
            );
            controls.push(((port as u32, axis), value));
        }
    }
    host.input.push(controls.into_iter().collect());
    let start = host.av.rumble().len();
    assert_eq!(host.run_frames(1)?, Step::Continue);
    // SAFETY: both instances are loaded and export callbacks remain registered.
    unsafe { retro_run() };
    use retroflux_sdk::RumbleMotor::{Strong, Weak};
    assert_eq!(
        &host.av.rumble()[start..],
        &[(0, Weak, 0), (0, Strong, 0), (1, Weak, 0), (1, Strong, 0)]
    );
    let mut events = MOTORS.take();
    events.sort_unstable();
    assert_eq!(events, [(0, 0, 0), (0, 1, 0), (1, 0, 0), (1, 1, 0)]);
    capture(host)
}

pub(super) fn check(path: &Path, bios: &[u8]) -> Result<(), CoreError> {
    struct RestoreInputs;
    impl Drop for RestoreInputs {
        fn drop(&mut self) {
            ACTIVE.set(false);
            MOTORS.take();
        }
    }
    ACTIVE.set(true);
    let _restore = RestoreInputs;
    let mut host = load(path, bios)?;
    let origin = capture(&mut host)?;
    let axes = [[-32767, -4096, 8192, 32767], [5000, -8000, 12345, -22222]];
    let both = run(&mut host, axes)?;
    for changed in [0, 1] {
        host.restore_state(&origin.export)?;
        // SAFETY: the state buffer is owned and disjoint from the export.
        unsafe {
            assert!(retro_unserialize(
                origin.native.as_ptr().cast(),
                origin.native.len()
            ))
        };
        let mut altered = axes;
        altered[changed] = [0; 4];
        assert!(
            run(&mut host, altered)?.native != both.native,
            "port {changed} axes ignored"
        );
    }
    host.reset()?;
    // SAFETY: owner thread, no active callbacks or borrowed frontend memory.
    unsafe { retro_reset() };
    assert!(run(&mut host, axes)?.native == both.native);
    // SAFETY: all snapshots and callback data have been copied.
    unsafe { retro_unload_game() };
    Ok(())
}
