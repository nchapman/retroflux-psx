//! Host-side controller mapping. See Beetle PSX input.c and frontio.c (NOTICE-Beetle).

use crate::{buttons, frontio::FrontIo};
use retroflux_sdk::{Control, CoreOption, Device, FrameContext, InputDescriptor, RumbleMotor};

// Option spellings and order follow Beetle's libretro_core_options.h.
pub(crate) const TOGGLE_OPTIONS: &[CoreOption] = &[
    CoreOption {
        key: "retroflux_psx_analog_toggle",
        description: "DualShock analog toggle (enabled starts digital, reload required)",
        default: "disabled",
        values: &["disabled", "enabled", "enabled-analog"],
    },
    CoreOption {
        key: "retroflux_psx_analog_toggle_combo",
        description: "DualShock analog toggle buttons (reload required)",
        default: "l1+r1+select",
        values: &[
            "l1+l2+r1+r2+start+select",
            "l1+r1+select",
            "l1+r1+start",
            "l1+r1+l3",
            "l1+r1+r3",
            "l2+r2+select",
            "l2+r2+start",
            "l2+r2+l3",
            "l2+r2+r3",
            "l3+r3",
        ],
    },
    CoreOption {
        key: "retroflux_psx_analog_toggle_hold",
        description: "DualShock analog toggle hold in seconds (reload required)",
        default: "1",
        values: &["0", "1", "2", "3", "4", "5"],
    },
];

pub(crate) fn configure_toggle(io: &mut FrontIo, options: &[(&str, &str)]) {
    let setting = |option: &CoreOption| {
        option
            .values
            .iter()
            .copied()
            .find(|&value| options.contains(&(option.key, value)))
            .unwrap_or(option.default)
    };
    let mode = setting(&TOGGLE_OPTIONS[0]);
    let combos = &TOGGLE_OPTIONS[1];
    let combo = setting(combos);
    let mask = combos
        .values
        .iter()
        .zip(crate::frontio::TOGGLE_MASKS)
        .find_map(|(&name, mask)| (name == combo).then_some(mask))
        .expect("button mask for each combo");
    let seconds = setting(&TOGGLE_OPTIONS[2])
        .parse()
        .expect("numeric hold option");
    io.configure_toggle(
        mode == "enabled",
        if mode == "disabled" { 0 } else { mask },
        seconds,
    );
}

const fn axis(index: u32, id: u32, description: &'static str) -> InputDescriptor {
    InputDescriptor {
        port: 0,
        control: Control {
            device: Device::Analog,
            index,
            id,
        },
        description,
    }
}

// PSX wire order is right before left, unlike the host's stick numbering.
pub(super) const STICKS: [InputDescriptor; 4] = [
    axis(1, 0, "Right analog X"),
    axis(1, 1, "Right analog Y"),
    axis(0, 0, "Left analog X"),
    axis(0, 1, "Left analog Y"),
];

fn position(value: i16) -> u8 {
    // Beetle scales negative magnitudes by 32768/32767. At i16::MIN that
    // underflows to -1 and wraps to 255. Keep full left/up at zero instead.
    (i32::from(value) + 32768).to_le_bytes()[1]
}

pub(super) fn sample(io: &mut FrontIo, frame: &FrameContext<'_>) -> [u16; 2] {
    let mut pads = [0; 2];
    for (port, pad) in pads.iter_mut().enumerate() {
        if port == 1 && !io.second_pad_connected() {
            break;
        }
        *pad = buttons(frame.joypad(port as u32));
        if io.dualshock(port) {
            let axes = STICKS.map(|axis| position(frame.input(port as u32, axis.control)));
            io.set_sticks(port, axes);
        }
    }
    pads
}

pub(super) fn feedback(system: &crate::system::System, frame: &mut FrameContext<'_>) {
    for port in 0..2 {
        if let Some([weak, strong]) = system.motor_output(port) {
            // A disconnected or unsupported host must not affect guest negotiation.
            frame.set_rumble(port as u32, RumbleMotor::Weak, u16::from(weak) * 257);
            frame.set_rumble(port as u32, RumbleMotor::Strong, u16::from(strong) * 257);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn axis_endpoints_center_and_quantization() {
        assert_eq!(
            [i16::MIN, -32767, -1, 0, 255, 256, i16::MAX].map(position),
            [0, 0, 127, 128, 128, 129, 255]
        );
    }
}
