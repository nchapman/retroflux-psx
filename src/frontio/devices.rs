// SPDX-License-Identifier: GPL-2.0-or-later
//! Pad and card protocols from Mednafen / Beetle PSX `frontio.c`.

mod dualshock;
mod state;

pub(super) use dualshock::DualShock;

use super::{CARD_SIZE, Card};

const SECTOR: usize = 128;

pub(super) fn formatted_card() -> Box<[u8]> {
    let mut card = vec![0; CARD_SIZE].into_boxed_slice();
    card[..2].copy_from_slice(b"MC");
    card[127] = b'M' ^ b'C';
    for directory in card[SECTOR..0x800].as_chunks_mut::<SECTOR>().0 {
        directory[0] = 0xa0;
        directory[8..10].fill(0xff);
        directory[127] = 0xa0;
    }
    for broken_sector in card[0x800..0x1200].as_chunks_mut::<SECTOR>().0 {
        broken_sector[..4].fill(0xff);
        broken_sector[8..10].fill(0xff);
    }
    card
}

#[derive(Clone, Copy, Default)]
enum Phase {
    #[default]
    Select,
    PadCommand,
    Enter(u8),
    Shock(u8, u8),
    PadLow([u8; 2]),
    PadHigh(u8),
    CardCommand,
    CardId,
    CardReady,
    AddressHigh,
    AddressLow,
    ReadAck,
    ReadHigh,
    ReadLow,
    ReadData(usize),
    ReadChecksum,
    ReadEnd,
    WriteData(usize),
    WriteChecksum,
    WriteAck,
    WriteEnd,
    Done,
}

#[derive(Clone)]
pub(super) struct Port {
    bits: u8,
    input: u8,
    output: u8,
    phase: Phase,
    ack: u32,
    writing: bool,
    sector: usize,
    checksum: u8,
    staged: [u8; SECTOR],
    response: [u8; 6],
}

impl Default for Port {
    fn default() -> Self {
        Self {
            bits: 0,
            input: 0,
            output: 0xff,
            phase: Phase::Select,
            ack: 0,
            writing: false,
            sector: 0,
            checksum: 0,
            staged: [0; SECTOR],
            response: [0; 6],
        }
    }
}

impl Port {
    /// Shift LSB first. Only queue an ACK when a further byte is available,
    /// including when that byte happens to be 0xff.
    pub(super) fn clock(
        &mut self,
        bit: u8,
        buttons: Option<u16>,
        pad: &mut DualShock,
        written: &mut bool,
        card: &mut Card<'_>,
    ) -> (u8, u32) {
        let reply = (self.output >> self.bits) & 1;
        self.input |= bit << self.bits;
        self.bits += 1;
        if self.bits != 8 {
            return (reply, 0);
        }
        self.bits = 0;
        let input = std::mem::take(&mut self.input);
        let (phase, output) = self.exchange(input, buttons, pad, written, card);
        self.phase = phase;
        self.output = output.unwrap_or(0xff);
        (reply, if output.is_some() { self.ack } else { 0 })
    }

    // The response prepared at each byte boundary appears on the *next* byte.
    fn exchange(
        &mut self,
        input: u8,
        buttons: Option<u16>,
        pad: &mut DualShock,
        written: &mut bool,
        card: &mut Card<'_>,
    ) -> (Phase, Option<u8>) {
        use Phase::*;
        let (next, byte) = match self.phase {
            Select if input == 1 && buttons.is_some() => {
                self.ack = 64;
                (PadCommand, pad.id())
            }
            PadCommand | Enter(_) | Shock(_, _) if pad.enabled() => {
                return pad.exchange(
                    self.phase,
                    input,
                    buttons.unwrap_or_default(),
                    &mut self.response,
                );
            }
            PadCommand if input == 0x42 => {
                (PadLow((!buttons.unwrap_or_default()).to_le_bytes()), 0x5a)
            }
            PadLow([lo, hi]) => (PadHigh(hi), lo),
            PadHigh(hi) => (Done, hi),
            Select if input == 0x81 && !card.bytes.is_empty() => {
                self.ack = 256;
                (CardCommand, if *written { 0 } else { 8 })
            }
            CardCommand if matches!(input, b'R' | b'W') => {
                self.writing = input == b'W';
                (CardId, 0x5a)
            }
            CardId => (CardReady, 0x5d),
            CardReady => (AddressHigh, 0),
            AddressHigh => {
                self.sector = usize::from(input) << 8;
                self.checksum = input;
                (AddressLow, input)
            }
            AddressLow => {
                self.sector |= usize::from(input);
                self.checksum ^= input;
                if self.writing {
                    (WriteData(0), input)
                } else {
                    (ReadAck, 0x5c)
                }
            }
            ReadAck => {
                if self.sector >= CARD_SIZE / SECTOR {
                    self.sector = 0xffff;
                }
                (ReadHigh, 0x5d)
            }
            ReadHigh => (ReadLow, (self.sector >> 8) as u8),
            ReadLow if self.sector == 0xffff => (Done, 0xff),
            ReadLow => (ReadData(0), self.sector as u8),
            ReadData(i) => {
                let data = card.bytes[self.sector * SECTOR + i];
                self.checksum ^= data;
                (
                    if i + 1 == SECTOR {
                        ReadChecksum
                    } else {
                        ReadData(i + 1)
                    },
                    data,
                )
            }
            ReadChecksum => (ReadEnd, self.checksum),
            ReadEnd => (Done, b'G'),
            WriteData(i) => {
                self.staged[i] = input;
                self.checksum ^= input;
                (
                    if i + 1 == SECTOR {
                        WriteChecksum
                    } else {
                        WriteData(i + 1)
                    },
                    input,
                )
            }
            WriteChecksum => {
                self.checksum ^= input;
                (WriteAck, 0x5c)
            }
            WriteAck => (WriteEnd, 0x5d),
            WriteEnd if self.checksum != 0 => (Done, b'N'),
            WriteEnd if self.sector >= CARD_SIZE / SECTOR => (Done, 0xff),
            WriteEnd => {
                let offset = self.sector * SECTOR;
                let target = &mut card.bytes[offset..offset + SECTOR];
                if target != self.staged {
                    target.copy_from_slice(&self.staged);
                    *card.changes = card.changes.wrapping_add(1);
                }
                *written = true;
                (Done, b'G')
            }
            Select | PadCommand | Enter(_) | Shock(_, _) | CardCommand | Done => {
                return (Done, None);
            }
        };
        (next, Some(byte))
    }
}
