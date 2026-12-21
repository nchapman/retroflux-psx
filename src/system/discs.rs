//! Mounted set and lid transitions. See Beetle PSX libretro.c CDSelect,
//! disk_set_eject_state and MainStateAction at the revision in NOTICE-Beetle.

use super::System;

#[cfg(test)]
#[test]
fn swaps_preserve_cards_and_restore_only_into_the_same_ordered_set() {
    use crate::{
        bus::Memory,
        media::{DiscImage, SECTOR_BYTES},
    };
    use retroflux_sdk::PathContent;
    use std::io::{Seek, Write};

    let make = |order: [u8; 2]| {
        let mut system = System::from_memory(Memory::with_program(&[]));
        for marker in order {
            let mut bytes = [0; SECTOR_BYTES];
            bytes[1..11].fill(0xff);
            bytes[15] = 2;
            bytes[24] = marker;
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(&bytes).unwrap();
            file.rewind().unwrap();
            let disc = DiscImage::from_content(PathContent {
                file,
                size: SECTOR_BYTES as u64,
                content_id: [marker; 32],
            })
            .unwrap();
            system.bus.discs.push(disc);
        }
        system
    };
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

    pub(crate) fn disc_number(&self) -> u8 {
        self.bus.selected + 1
    }

    pub(crate) fn tray_open(&self) -> bool {
        self.bus.devices.cd.tray_open()
    }

    /// Choose initial media before power-on execution, without a lid event.
    pub(crate) fn boot_disc(&mut self, number: u8) {
        if (1..=self.disc_count()).contains(&usize::from(number)) {
            self.bus.selected = number - 1;
        }
    }

    /// None opens the lid. Changing the image and closing are a single action
    /// only after eject; callers can leave the lid open for any number of frames.
    pub(crate) fn change_disc(&mut self, number: Option<u8>) -> Result<(), &'static str> {
        if self.disc_count() < 2 {
            return Err("Load a multi-disc M3U playlist to change discs.");
        }
        if let Some(number) = number {
            if !(1..=self.disc_count()).contains(&usize::from(number)) {
                return Err("Disc number is outside this playlist.");
            }
            if !self.tray_open() {
                return if number == self.disc_number() {
                    Ok(())
                } else {
                    Err("Open the tray before choosing another disc.")
                };
            }
            self.bus.selected = number - 1;
        } else if self.tray_open() {
            return Ok(());
        }
        self.bus.devices.cd.set_tray_open(number.is_none());
        self.bus.interrupts.set(4, self.bus.devices.cd.irq());
        Ok(())
    }
}
