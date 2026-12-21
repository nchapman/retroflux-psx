//! Host-side controller mapping. See Beetle PSX input.c and frontio.c (NOTICE-Beetle).

use crate::{buttons, frontio::FrontIo};
use retroflux_sdk::{Control, Device, FrameContext, InputDescriptor, RumbleMotor};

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
    // Bias the signed host range, preserving neutral 0x80 and both endpoints.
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
            // Reserve the exact L1 + R1 + Select chord for the physical Analog switch.
            let toggle = *pad == 0x0c01;
            if toggle {
                *pad = 0;
            }
            io.set_sticks(port, axes, toggle);
        }
    }
    pads
}

pub(super) fn feedback(io: &FrontIo, frame: &mut FrameContext<'_>) {
    for port in 0..2 {
        if io.dualshock(port) {
            let [weak, strong] = io.motors(port);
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
