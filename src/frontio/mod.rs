// SPDX-License-Identifier: GPL-2.0-or-later
//! SIO0, digital and DualShock pads and memory cards. Ported from Mednafen / Beetle PSX
//! `mednafen/psx/frontio.c` at 0e58788ab10521f18a96c5b0a956589044a7c6c1.
//! Both devices see the same clocks; their selection bytes are disjoint.
//! Only one socket has DTR asserted. Switching sockets discards the old
//! transaction and DSR pulse (frontio.c:896–915, 1056–1064, 5366–5404).

mod devices;
mod state;

#[cfg(test)]
mod tests;

use devices::{DualShock, Port};

const MODE_MASK: u16 = 0x13f;
const CONTROL_MASK: u16 = 0x3f2f;
const DATA: u32 = 0x1f80_1040;
const STATUS: u32 = DATA + 4;
const MODE: u32 = DATA + 8;
const CONTROL: u32 = DATA + 10;
const BAUD: u32 = DATA + 14;

/// Size of one card, in bytes.
pub const CARD_SIZE: usize = 128 * 1024;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Socket2 {
    pub pad: bool,
    pub card: bool,
}

/// SIO0 controller, two front ports and host save RAM. Clone for a full branch.
#[derive(Clone)]
pub struct FrontIo {
    serial: SerialState,
    cards: Box<[u8]>,
    changes: u64,
}

struct Card<'a> {
    bytes: &'a mut [u8],
    changes: &'a mut u64,
}

/// Continuation without host-owned save RAM, including any staged sector.
#[derive(Clone, Default)]
pub struct SerialState {
    controller: Controller,
    port: Port,
    socket2: Socket2,
    buttons: [u16; 2],
    pads: [DualShock; 2],
    toggle: Toggle,
    written: [bool; 2],
}

// Active-high PSX button masks in Beetle's analog_toggle_combo option order.
pub(crate) const TOGGLE_MASKS: [u16; 10] = [
    0x0f09, 0x0c01, 0x0c08, 0x0c02, 0x0c04, 0x0301, 0x0308, 0x0302, 0x0304, 0x0006,
];

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Toggle {
    digital_start: bool,
    combo: u16, // Zero disables the manual switch.
    seconds: u8,
}

impl Toggle {
    fn clocks(self) -> u32 {
        u32::from(self.seconds) * 33_868_800
    }
}

#[derive(Clone, Default)]
struct Controller {
    mode: u16,
    control: u16,
    baud: u16,
    tx: Shift,
    rx: Shift,
    available: bool,
    divider: u32,
    ack_delay: u32,
    ack_left: u32,
    irq: bool,
}

#[derive(Clone, Default)]
struct Shift {
    byte: u8,
    pending: bool,
    remaining: u8,
}

impl Default for FrontIo {
    fn default() -> Self {
        Self::new(Socket2::default())
    }
}

impl FrontIo {
    pub(crate) fn new(socket2: Socket2) -> Self {
        let card = devices::formatted_card();
        Self {
            serial: SerialState {
                socket2,
                ..Default::default()
            },
            cards: if socket2.card {
                card.repeat(2).into_boxed_slice()
            } else {
                card
            },
            changes: 0,
        }
    }

    /// Set controller types at startup; socket presence is configured separately.
    pub(crate) fn configure_dualshock(&mut self, enabled: [bool; 2]) {
        self.serial.pads = [enabled[0], enabled[1] && self.serial.socket2.pad]
            .map(|enabled| DualShock::new(enabled, self.serial.toggle.digital_start));
    }

    pub(crate) fn configure_toggle(&mut self, digital_start: bool, combo: u16, seconds: u8) {
        self.serial.toggle = if combo == 0 {
            Toggle::default()
        } else {
            Toggle {
                digital_start,
                combo,
                seconds,
            }
        };
        self.configure_dualshock(self.serial.pads.each_ref().map(DualShock::enabled));
    }

    pub(crate) fn dualshock(&self, port: usize) -> bool {
        self.serial.pads[port].enabled()
    }

    pub(crate) fn motors(&self, port: usize) -> [u8; 2] {
        self.serial.pads[port].motors()
    }

    /// PSX order RX, RY, LX, LY.
    pub(crate) fn set_sticks(&mut self, port: usize, axes: [u8; 4]) {
        self.serial.pads[port].set_sticks(axes);
    }

    pub(crate) fn reset(&mut self) {
        let enabled = self.serial.pads.each_ref().map(DualShock::enabled);
        self.serial = SerialState {
            socket2: self.serial.socket2,
            toggle: self.serial.toggle,
            ..Default::default()
        };
        self.configure_dualshock(enabled);
    }

    /// Contiguous raw save RAM in slot order.
    pub fn card(&self) -> &[u8] {
        &self.cards
    }

    /// Mutable host mapping of the same bytes used by serial reads and writes.
    pub fn card_mut(&mut self) -> &mut [u8] {
        &mut self.cards
    }

    /// Count of successful serial writes that changed save RAM, excluding host edits.
    pub fn card_changes(&self) -> u64 {
        self.changes
    }

    /// Snapshot the in-flight transfer, controller and pad, excluding save RAM.
    pub fn serial_state(&self) -> SerialState {
        self.serial.clone()
    }

    /// Resume a snapshot without replacing or relocating host-owned save RAM.
    ///
    /// # Errors
    /// Rejects a different startup configuration before changing any state.
    pub fn restore_serial(&mut self, state: SerialState) -> Result<(), &'static str> {
        if self.serial.socket2 != state.socket2
            || self.serial.toggle != state.toggle
            || self.serial.pads.each_ref().map(DualShock::enabled)
                != state.pads.each_ref().map(DualShock::enabled)
        {
            return Err("wrong controller or card configuration");
        }
        self.serial = state;
        Ok(())
    }

    /// Active-high PSX order, low bit first: Select, L3, R3, Start, Up, Right,
    /// Down, Left, L2, R2, L1, R1, Triangle, Circle, Cross, Square.
    pub fn set_buttons(&mut self, buttons: u16) {
        self.update_buttons(0, buttons);
    }

    fn update_buttons(&mut self, slot: usize, buttons: u16) {
        let s = &mut self.serial;
        s.buttons[slot] = buttons;
        if !s.controller.selected() || s.controller.slot() != slot {
            s.pads[slot].check_toggle(buttons, s.toggle);
        }
    }

    pub(crate) fn second_pad_connected(&self) -> bool {
        self.serial.socket2.pad
    }

    pub(crate) fn set_second_buttons(&mut self, buttons: u16) {
        if self.serial.socket2.pad {
            self.update_buttons(1, buttons);
        }
    }

    /// IRQ_SIO (I_STAT bit 7). Sample after advancing and after control writes.
    pub fn irq(&self) -> bool {
        self.serial.controller.irq
    }

    /// Stock CPU clocks to the next shift or ACK transition, or None if idle.
    pub fn next_event(&self) -> Option<u32> {
        let c = &self.serial.controller;
        crate::earliest_countdown(c.divider, c.ack_delay, c.ack_left)
    }

    // Beetle's DualShock_ResetTS credits the entire frame once, not on
    // serial accesses. DTR can drop several times between input samples.
    pub(crate) fn finish_frame(&mut self, clocks: u32) {
        if self.serial.toggle.combo != 0 {
            for pad in &mut self.serial.pads {
                pad.advance_hold(clocks);
            }
        }
    }

    /// Advance by elapsed stock CPU clocks. Synchronize before each MMIO access.
    #[inline]
    pub fn advance(&mut self, clocks: u32) {
        let c = &self.serial.controller;
        if c.divider | c.ack_delay | c.ack_left == 0 {
            return;
        }
        self.advance_serial(clocks);
    }

    fn advance_serial(&mut self, mut clocks: u32) {
        while clocks != 0 {
            let Some(event) = self.next_event() else {
                break;
            };
            let step = clocks.min(event);
            clocks -= step;
            let c = &mut self.serial.controller;
            c.ack_left = c.ack_left.saturating_sub(step);
            if c.ack_delay != 0 {
                c.ack_delay -= step;
                if c.ack_delay == 0 {
                    c.ack_left = 32;
                    c.irq |= c.control & 0x1000 != 0;
                }
            }
            if c.divider != 0 {
                c.divider -= step;
                if c.divider == 0 {
                    self.shift();
                }
            }
        }
    }

    fn shift(&mut self) {
        let s = &mut self.serial;
        let c = &mut s.controller;
        let mut bit = 0;
        if c.tx.remaining != 0 {
            bit = (c.tx.byte >> (8 - c.tx.remaining)) & 1;
            c.tx.remaining -= 1;
            c.irq |= c.tx.remaining == 0 && c.control & 0x400 != 0;
        }
        let reply = if c.selected() {
            // Each new clock also cancels a not-yet-started DSR pulse.
            let slot = c.slot();
            let buttons = (slot == 0 || s.socket2.pad).then_some(s.buttons[slot]);
            let mut card = Card {
                bytes: self
                    .cards
                    .chunks_mut(CARD_SIZE)
                    .nth(slot)
                    .unwrap_or_default(),
                changes: &mut self.changes,
            };
            let (reply, delay) = s.port.clock(
                bit,
                buttons,
                &mut s.pads[slot],
                &mut s.written[slot],
                &mut card,
            );
            c.ack_delay = delay;
            reply
        } else {
            1
        };
        if c.rx.remaining != 0 {
            c.rx.byte |= reply << (8 - c.rx.remaining);
            c.rx.remaining -= 1;
            if c.rx.remaining == 0 {
                c.available = true;
                c.irq |= c.control & 0x800 != 0;
            }
        }
        c.divider = c.period();
        c.update_transfer();
    }

    /// Read a physical SIO0 register (width in bytes). DATA also arms reception.
    pub fn read(&mut self, address: u32, width: u32) -> u32 {
        if !(1..=4).contains(&width) {
            return 0;
        }
        // FrontIO_Read decodes the entire low nibble, not a word index.
        let c = &mut self.serial.controller;
        let value = match address {
            DATA => {
                let byte = c.rx.byte;
                c.available = false;
                c.rx.pending = true;
                c.rx.remaining = 0;
                c.update_transfer();
                u32::from_le_bytes([byte; 4])
            }
            STATUS => {
                u32::from(!c.tx.pending && c.tx.remaining == 0)
                    | (u32::from(c.available) << 1)
                    | (u32::from(c.ack_left != 0) << 7)
                    | (u32::from(c.irq) << 9)
            }
            MODE => c.mode.into(),
            CONTROL => c.control.into(),
            BAUD => c.baud.into(),
            _ => 0,
        };
        value & width_mask(width)
    }

    /// Write a physical SIO0 register (width in bytes).
    pub fn write(&mut self, address: u32, width: u32, value: u32) {
        if !(1..=4).contains(&width) {
            return;
        }
        let value = (value & width_mask(width)) as u16;
        let c = &mut self.serial.controller;
        match address {
            DATA => {
                c.tx = Shift {
                    byte: value as u8,
                    pending: true,
                    remaining: 0,
                }
            }
            MODE => c.mode = value & MODE_MASK,
            CONTROL => {
                let old_slot = c.slot();
                let was_selected = c.selected();
                c.control = value & CONTROL_MASK;
                if value & 0x10 != 0 {
                    c.irq = false;
                }
                if value & 0x40 != 0 {
                    *c = Controller::default();
                }
                if !c.selected() || old_slot != c.slot() {
                    if was_selected {
                        self.serial.pads[old_slot]
                            .check_toggle(self.serial.buttons[old_slot], self.serial.toggle);
                    }
                    self.serial.port = Port::default();
                    c.ack_delay = 0;
                    c.ack_left = 0;
                }
            }
            BAUD => c.baud = value,
            _ => return,
        }
        c.update_transfer();
    }
}

impl Controller {
    fn selected(&self) -> bool {
        self.control & 2 != 0
    }

    fn slot(&self) -> usize {
        usize::from(self.control & 0x2000 != 0)
    }

    fn period(&self) -> u32 {
        let shift = [0, 0, 4, 6][usize::from(self.mode & 3)];
        ((u32::from(self.baud) << shift) & !1).max(32)
    }

    fn update_transfer(&mut self) {
        // A trigger on either enabled direction starts *both* pending halves.
        // Normally software primes RX with a DATA read, then writes with TX enabled.
        if (self.rx.pending && self.control & 4 != 0) || (self.tx.pending && self.control & 1 != 0)
        {
            if self.rx.pending {
                self.rx.pending = false;
                self.rx.byte = 0;
                self.rx.remaining = 8;
                self.available = false;
            }
            if self.tx.pending {
                self.tx.pending = false;
                self.tx.remaining = 8;
            }
            self.divider = self.period();
        }
        if self.control & 5 == 0 {
            self.rx.remaining = 0;
            self.tx.remaining = 0;
        }
        if self.rx.remaining == 0 && self.tx.remaining == 0 {
            self.divider = 0;
        }
    }
}

fn width_mask(width: u32) -> u32 {
    match width {
        1 => 0xff,
        2 => 0xffff,
        3 => 0xff_ffff,
        4 => u32::MAX,
        _ => panic!("invalid front I/O access width: {width}"),
    }
}
