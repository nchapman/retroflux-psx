// SPDX-License-Identifier: GPL-2.0-or-later
//! Which game a disc contains, by the program that the BIOS starts.

use super::{DiscImage, SectorType};

/// Of the files on a disc, in each sector.
pub(crate) const DATA_BYTES: usize = 2048;
const VOLUME: u32 = 16;
const ROOT: usize = 156;
// More than any game has, but few enough to read at once.
const MAX_DIRECTORY_SECTORS: u32 = 32;

impl DiscImage {
    /// The part of a sector that belongs to a file. `None` for sound, and for
    /// what is not on the disc or cannot be read.
    pub(crate) fn file_data(&mut self, lba: u32) -> Option<[u8; DATA_BYTES]> {
        let sector = self.read_sector(lba).ok()?;
        (sector.kind == SectorType::Mode2Raw)
            .then(|| sector.bytes[24..].first_chunk().copied())
            .flatten()
    }

    /// The game's serial number, such as `SCUS-94300`.
    pub(crate) fn serial(&mut self) -> Option<String> {
        let volume = self.file_data(VOLUME)?;
        if volume[..6] != *b"\x01CD001" {
            return None;
        }
        let (start, bytes) = extent(&volume[ROOT..])?;
        let sectors = bytes.div_ceil(DATA_BYTES as u32).min(MAX_DIRECTORY_SECTORS);
        let file = (0..sectors).find_map(|n| {
            let directory = self.file_data(start.checked_add(n)?)?;
            find(&directory, b"SYSTEM.CNF;1")
        })?;
        let settings = self.file_data(file)?;
        parse(&String::from_utf8_lossy(&settings))
    }
}

fn word(bytes: &[u8]) -> Option<u32> {
    bytes.first_chunk().copied().map(u32::from_le_bytes)
}

// Where an ISO 9660 directory entry says that its file is, and its length.
fn extent(entry: &[u8]) -> Option<(u32, u32)> {
    Some((word(entry.get(2..)?)?, word(entry.get(10..)?)?))
}

fn find(mut directory: &[u8], name: &[u8]) -> Option<u32> {
    loop {
        let length = usize::from(*directory.first()?);
        let entry = directory.get(..length).filter(|entry| entry.len() > 33)?;
        let end = 33 + usize::from(entry[32]);
        if entry.get(33..end) == Some(name) {
            return Some(extent(entry)?.0);
        }
        directory = &directory[length..];
    }
}

// BOOT = cdrom:\SCUS_943.00;1
fn parse(settings: &str) -> Option<String> {
    let program = settings.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.trim() == "BOOT").then_some(value)
    })?;
    let file = program.rsplit(['\\', '/', ':']).next()?;
    let name = file.split(';').next()?.trim();
    let plain: String = name.chars().filter(char::is_ascii_alphanumeric).collect();
    let (maker, number) = plain.split_at_checked(4)?;
    let is_serial = maker.bytes().all(|b| b.is_ascii_alphabetic())
        && number.len() == 5
        && number.bytes().all(|b| b.is_ascii_digit());
    is_serial.then(|| format!("{}-{number}", maker.to_ascii_uppercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serials_come_from_the_program_that_boots() {
        for (settings, serial) in [
            (
                "BOOT = cdrom:\\SCUS_943.00;1\r\nTCB = 4\r\n",
                Some("SCUS-94300"),
            ),
            ("TCB=4\nBOOT=cdrom:\\EXE\\slus_002.14;1", Some("SLUS-00214")),
            ("BOOT=cdrom:PSX.EXE;1", None),
            ("BOOT2 = cdrom0:\\SLUS_200.02;1", None),
            ("", None),
        ] {
            assert_eq!(parse(settings).as_deref(), serial, "{settings:?}");
        }
    }

    #[test]
    fn damaged_directories_have_no_files() {
        assert_eq!(find(&[], b"A"), None);
        assert_eq!(find(&[0; 64], b"A"), None);
        assert_eq!(find(&[200; 64], b"A"), None);
        assert_eq!(find(&[255; 255], b"A"), None);
    }
}
