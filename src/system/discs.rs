//! Mounted set and lid transitions. See Beetle PSX libretro.c CDSelect,
//! disk_set_eject_state and MainStateAction at the revision in NOTICE-Beetle.

use super::System;
use crate::cd::Tray;
#[cfg(test)]
use crate::media::SECTOR_BYTES;

#[cfg(test)]
pub(super) fn make(order: impl IntoIterator<Item = u8>) -> System {
    with_sectors(order.into_iter().map(|marker| {
        let mut bytes = sector();
        bytes[24] = marker;
        (marker, vec![bytes])
    }))
}

/// An empty one in mode 2.
#[cfg(test)]
pub(super) fn sector() -> [u8; SECTOR_BYTES] {
    let mut bytes = [0; SECTOR_BYTES];
    bytes[1..11].fill(0xff);
    bytes[15] = 2;
    bytes
}

/// A console that loops, with these discs.
#[cfg(test)]
pub(super) fn with_sectors(
    discs: impl IntoIterator<Item = (u8, Vec<[u8; SECTOR_BYTES]>)>,
) -> System {
    use crate::{bus::Memory, media::DiscImage};
    use retroflux_sdk::PathContent;
    use std::io::{Seek, Write};

    let mut system = System::from_memory(Memory::with_program(&[0x1000_ffff, 0]));
    for (marker, sectors) in discs {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(sectors.as_flattened()).unwrap();
        file.rewind().unwrap();
        let disc = DiscImage::from_content(PathContent {
            file,
            size: (sectors.len() * SECTOR_BYTES) as u64,
            content_id: [marker; 32],
        })
        .unwrap();
        system.bus.discs.push(disc);
    }
    system
}

#[cfg(test)]
#[test]
fn single_disc_eject_and_empty_close_keep_controller_running() {
    let mut system = make([1]);
    assert!(system.change_disc(Some(0)).is_err());
    system.change_disc(None).unwrap();
    system.change_disc(None).unwrap();
    let mut state = vec![0; System::STATE_BYTES];
    system.serialize(&mut state).unwrap();
    system.change_disc(Some(1)).unwrap();
    system.unserialize(&state).unwrap();
    assert!(system.tray_open());
    assert!(!system.empty_tray());
    system.change_disc(Some(0)).unwrap();
    system.change_disc(Some(0)).unwrap();
    assert!(!system.tray_open());
    assert!(system.change_disc(Some(1)).is_err());
    system.reset();
    system.serialize(&mut state).unwrap();
    system.change_disc(None).unwrap();
    system.change_disc(Some(1)).unwrap();
    system.unserialize(&state).unwrap();
    assert!(!system.tray_open());
    assert!(system.empty_tray());
    system.bus.devices.cd.write(1, 0x13);
    system.bus.advance(50_000).unwrap();
    assert_eq!(system.bus.devices.cd.read(1), 0x11);
    assert_eq!(system.bus.devices.cd.read(1), 0x80);
}

#[cfg(test)]
#[test]
fn swaps_preserve_cards_and_restore_only_into_the_same_ordered_set() {
    let mut system = make([1, 2]);
    let id = system.disc_id();
    assert!(system.change_disc(Some(2)).is_err());
    assert_eq!(system.disc_number(), 1);
    system.change_disc(None).unwrap();
    assert!(system.change_disc(Some(3)).is_err());
    system.reset();
    assert!(system.tray_open());
    let mut open = vec![0; System::STATE_BYTES];
    system.serialize(&mut open).unwrap();
    system.change_disc(Some(2)).unwrap();
    let mut spinning = vec![0; System::STATE_BYTES];
    system.serialize(&mut spinning).unwrap();
    assert_eq!(system.disc_id(), id);
    system.reset();
    assert_eq!(system.disc_number(), 2);
    system.change_disc(None).unwrap();
    system.change_disc(Some(0)).unwrap();
    system.reset();
    assert!(system.empty_tray());
    assert_eq!(system.disc_number(), 2);
    system.card_mut()[8192] = 42;
    system.unserialize(&open).unwrap();
    assert!(system.tray_open());
    assert_eq!(system.disc_number(), 1);
    system.unserialize(&spinning).unwrap();
    assert!(!system.tray_open());
    assert_eq!(system.disc_number(), 2);
    assert_eq!(system.card()[8192], 42);
    for order in [[2, 1], [1, 3]] {
        let mut other = make(order);
        assert!(other.unserialize(&spinning).is_err());
        assert_eq!(other.disc_number(), 1);
    }
}

impl System {
    /// Stable host save and snapshot identity. Each image digest already binds
    /// the tracks belonging to that image. Names and playlist formatting are
    /// deliberately excluded, but reordering discs changes the meaning of a slot.
    pub(crate) fn disc_id(&self) -> [u8; 32] {
        match self.bus.discs.as_slice() {
            [] => [0; 32],
            [disc] => disc.identity(),
            discs => {
                let mut hash = blake3::Hasher::new();
                hash.update(b"retroflux-psx:disc-set:v1\0");
                for disc in discs {
                    hash.update(&disc.identity());
                }
                *hash.finalize().as_bytes()
            }
        }
    }

    pub(crate) fn disc_count(&self) -> usize {
        self.bus.discs.len()
    }

    /// Last selected image, including while the tray is open or empty.
    pub(crate) fn disc_number(&self) -> u8 {
        self.bus.selected + 1
    }

    pub(crate) fn tray_open(&self) -> bool {
        self.bus.devices.cd.tray() == Tray::Open
    }

    pub(crate) fn empty_tray(&self) -> bool {
        self.bus.devices.cd.tray() == Tray::Empty
    }

    /// Choose initial media before power-on execution, without a lid event.
    pub(crate) fn boot_disc(&mut self, number: u8) {
        if (1..=self.disc_count()).contains(&usize::from(number)) {
            self.bus.selected = number - 1;
        }
    }

    /// None opens the lid; zero closes empty. Keep the last valid image
    /// index even without media so the bus still clocks the controller.
    pub(crate) fn change_disc(&mut self, number: Option<u8>) -> Result<(), &'static str> {
        if self.bus.discs.is_empty() {
            return Err("No disc images mounted.");
        }
        let current = match self.bus.devices.cd.tray() {
            Tray::Open => None,
            Tray::Empty => Some(0),
            Tray::Loaded => Some(self.disc_number()),
        };
        if number == current {
            return Ok(());
        }
        let tray = match number {
            None => Tray::Open,
            Some(n) if usize::from(n) > self.disc_count() => {
                return Err("Disc number is outside this playlist.");
            }
            Some(_) if current.is_some() => {
                return Err("Open the tray before choosing another disc.");
            }
            Some(0) => Tray::Empty,
            Some(n) => {
                self.bus.selected = n - 1;
                Tray::Loaded
            }
        };
        self.bus.devices.cd.set_tray(tray);
        self.bus.interrupts.set(4, self.bus.devices.cd.irq());
        Ok(())
    }
}
