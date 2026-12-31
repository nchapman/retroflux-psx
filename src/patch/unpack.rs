// SPDX-License-Identifier: GPL-2.0-or-later
//! Packed files that patches have unpacked, after Beetle PSX
//! `patch_manager/patch_manager_unpack.c` at the revision in NOTICE-Beetle.
//! There is no result unless the whole file is there and fits.

use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::{DecompressorOxide, decompress, inflate_flags};

pub(crate) struct Unpacked {
    pub bytes: Vec<u8>,
    /// How much of the packed file that took.
    pub used: usize,
}

/// Formats by their numbers at the port, of which [`FORMATS`] has the bits.
pub(crate) fn unpack(format: u32, packed: &[u8], room: usize) -> Option<Unpacked> {
    match format {
        LZSS => lzss(packed, room),
        GZIP => gzip(packed, room),
        _ => None,
    }
}

pub(crate) const FORMATS: u32 = 1 << LZSS | 1 << GZIP;
const LZSS: u32 = 1;
const GZIP: u32 = 2;

/// The size, then groups of eight items, each after a byte that says which of
/// them are plain bytes. The others are a place in a 4 KiB window and a length.
fn lzss(packed: &[u8], room: usize) -> Option<Unpacked> {
    const FIRST: usize = 0xfee;
    let (size, rest) = packed.split_first_chunk()?;
    let size = u32::from_le_bytes(*size) as usize;
    let mut input = rest.get(..size)?.iter().map(|&byte| usize::from(byte));
    let mut bytes = Vec::new();
    while let Some(plain) = input.next() {
        for item in 0..8 {
            let Some(first) = input.next() else { break };
            if plain >> item & 1 != 0 {
                bytes.push(first as u8);
            } else {
                let second = input.next()?;
                let place = first | (second & 0xf0) << 4;
                let end = bytes.len() + (second & 15) + 3;
                let back = (bytes.len() + FIRST).wrapping_sub(place) & 0xfff;
                if back == 0 {
                    return None;
                }
                // The window is empty before the first byte. All of that is
                // taken, even if it is more than the length.
                bytes.resize(bytes.len().max(back), 0);
                let mut from = bytes.len() - back;
                while bytes.len() < end {
                    bytes.push(bytes[from]);
                    from += 1;
                }
            }
            if bytes.len() > room {
                return None;
            }
        }
    }
    (!bytes.is_empty()).then_some(Unpacked {
        bytes,
        used: 4 + size,
    })
}

/// One member. What follows its data is not looked at.
fn gzip(packed: &[u8], room: usize) -> Option<Unpacked> {
    let (&[0x1f, 0x8b, 8, flags, ..], mut rest) = packed.split_first_chunk::<10>()? else {
        return None;
    };
    if flags & 0xe0 != 0 {
        return None;
    }
    if flags & 4 != 0 {
        let (size, extra) = rest.split_first_chunk()?;
        rest = extra.get(usize::from(u16::from_le_bytes(*size))..)?;
    }
    // A name and a comment.
    for flag in [8, 16] {
        if flags & flag != 0 {
            rest = &rest[rest.iter().position(|&byte| byte == 0)? + 1..];
        }
    }
    if flags & 2 != 0 {
        rest = rest.get(2..)?;
    }
    let mut bytes = vec![0; room];
    let (status, used, wrote) = decompress(
        &mut DecompressorOxide::new(),
        rest,
        &mut bytes,
        0,
        inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
    );
    bytes.truncate(wrote);
    (status == TINFLStatus::Done && wrote != 0).then_some(Unpacked {
        bytes,
        used: packed.len() - rest.len() + used,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lzss_file(packed: &[u8]) -> Vec<u8> {
        [&(packed.len() as u32).to_le_bytes(), packed].concat()
    }

    #[test]
    fn lzss_repeats_what_came_before() {
        // Two bytes, then five from the first of them on, over themselves.
        let file = lzss_file(&[0b011, 7, 8, 0xee, 0xf2]);
        let unpacked = unpack(LZSS, &file, 7).unwrap();
        assert_eq!(unpacked.bytes, [7, 8, 7, 8, 7, 8, 7]);
        assert_eq!(unpacked.used, file.len());
        assert!(unpack(LZSS, &file, 6).is_none());
        assert!(unpack(LZSS, &file[..file.len() - 1], 7).is_none());
        assert!(unpack(LZSS, &lzss_file(&[0, 1]), 100).is_none());
        assert!(unpack(LZSS, &[0; 4], 100).is_none());
    }

    #[test]
    fn lzss_has_zeros_before_the_start() {
        // From two bytes before the first byte.
        let file = lzss_file(&[0b01, 9, 0xec, 0xf0]);
        assert_eq!(unpack(LZSS, &file, 9).unwrap().bytes, [9, 0, 0, 9]);
        // Four zeros, for a length of three.
        let file = lzss_file(&[0, 0xea, 0xf0]);
        assert_eq!(unpack(LZSS, &file, 9).unwrap().bytes, [0; 4]);
    }

    #[test]
    fn gzip_skips_its_header() {
        let stored = [1, 3, 0, 0xfc, 0xff, 1, 2, 3];
        let head = |flags| [0x1f, 0x8b, 8, flags, 0, 0, 0, 0, 0, 3];
        let end = [0; 8];
        let plain = [&head(0)[..], &stored, &end].concat();
        let full = [
            &head(30)[..],
            &[1, 0, 9],
            b"name\0",
            b"\0",
            &[5, 5],
            &stored,
            &end,
        ]
        .concat();
        for file in [plain, full] {
            let unpacked = unpack(GZIP, &file, 3).unwrap();
            assert_eq!(unpacked.bytes, [1, 2, 3]);
            assert_eq!(unpacked.used, file.len() - end.len());
            assert!(unpack(GZIP, &file, 2).is_none());
            assert!(unpack(GZIP, &file[..file.len() - 9], 3).is_none());
        }
        assert!(unpack(GZIP, &[0; 30], 3).is_none());
        assert!(unpack(3, &[0; 30], 3).is_none());
    }
}
