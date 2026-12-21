// SPDX-License-Identifier: GPL-2.0-or-later
//! SIO0, digital P1 and memory card 1. Ported from Mednafen / Beetle PSX
//! `mednafen/psx/frontio.c` at 0e58788ab10521f18a96c5b0a956589044a7c6c1.
//! Both devices see the same clocks; their selection bytes are disjoint.
//! Port 2 always returns the pulled-up line and never acknowledges.

mod devices;
mod state;

#[cfg(test)]
mod tests;

use devices::Port;

const MODE_MASK: u16 = 0x13f;
const CONTROL_MASK: u16 = 0x3f2f;
const DATA: u32 = 0x1f80_1040;
const STATUS: u32 = DATA + 4;
const MODE: u32 = DATA + 8;
const CONTROL: u32 = DATA + 10;
const BAUD: u32 = DATA + 14;

/// Size of the sole connected card, in bytes.
pub const CARD_SIZE: usize = 128 * 1024;

/// SIO0 controller, two front ports and slot 1 save RAM. Clone for a full branch.
#[derive(Clone)]
pub struct FrontIo {
    serial: SerialState,
    card: Card,
}

#[derive(Clone)]
struct Card {
    bytes: Box<[u8]>,
    changes: u64,
}

/// Continuation without host-owned save RAM, including any staged sector.
#[derive(Clone, Default)]
pub struct SerialState {
    controller: Controller,
    port: Port,
    buttons: u16,
    written: bool,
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
        Self {
            serial: SerialState::default(),
            card: Card {
                bytes: devices::formatted_card(),
                changes: 0,
            },
        }
    }
}

impl FrontIo {
    /// Slot 1 save RAM in raw sector order.
    pub fn card(&self) -> &[u8] {
        &self.card.bytes
    }

    /// Mutable host mapping of the same bytes used by serial reads and writes.
    pub fn card_mut(&mut self) -> &mut [u8] {
        &mut self.card.bytes
    }

    /// Count of successful serial writes that changed save RAM, excluding host edits.
    pub fn card_changes(&self) -> u64 {
        self.card.changes
    }

    /// Snapshot the in-flight transfer, controller and pad, excluding save RAM.
    pub fn serial_state(&self) -> SerialState {
        self.serial.clone()
    }

    /// Resume a snapshot without replacing or relocating host-owned save RAM.
    pub fn restore_serial(&mut self, state: SerialState) {
        self.serial = state;
    }

    /// Active-high PSX order, low bit first: Select, L3, R3, Start, Up, Right,
    /// Down, Left, L2, R2, L1, R1, Triangle, Circle, Cross, Square.
    pub fn set_buttons(&mut self, buttons: u16) {
        self.serial.buttons = buttons;
    }

    /// IRQ_SIO (I_STAT bit 7). Sample after advancing and after control writes.
    pub fn irq(&self) -> bool {
        self.serial.controller.irq
    }

    /// Stock CPU clocks to the next shift or ACK transition, or None if idle.
    pub fn next_event(&self) -> Option<u32> {
        let c = &self.serial.controller;
        [c.divider, c.ack_delay, c.ack_left]
            .into_iter()
            .filter(|&x| x != 0)
            .min()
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
            let (reply, delay) = s.port.clock(bit, s.buttons, &mut s.written, &mut self.card);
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
                c.control = value & CONTROL_MASK;
                if value & 0x10 != 0 {
                    c.irq = false;
                }
                if value & 0x40 != 0 {
                    *c = Controller::default();
                }
                if !c.selected() {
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
        self.control & 0x2002 == 2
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
