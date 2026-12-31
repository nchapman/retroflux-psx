// SPDX-License-Identifier: GPL-2.0-or-later
//! Translate physical CHD tracks to the PlayStation's LBA space.

use super::{SectorType, Track, invalid};
use retroflux_disc::{FRAME_BYTES, Header};
use std::io;

pub(super) const MAX_FRAMES: u32 = 100 * 60 * 75;
pub(super) const MAX_IMAGE_BYTES: u64 = 1024 * 1024 * 1024;

pub(super) fn read(
    header: &Header,
    image: &[retroflux_disc::Track],
) -> io::Result<(Vec<Track>, u32)> {
    if !matches!(header.version, 4 | 5)
        || header.frames > MAX_FRAMES
        || header.hunk_bytes > 64 * FRAME_BYTES as u32
    {
        return Err(invalid("unsupported CHD version or CD geometry"));
    }
    if image
        .last()
        .is_none_or(|track| track.next_offset() != header.frames)
    {
        return Err(invalid("missing CHD tracks or mismatched frame count"));
    }
    let mut tracks = Vec::with_capacity(image.len());
    let mut lba = 0;
    for t in image {
        let kind = match t.kind.as_str() {
            "MODE2_RAW" => SectorType::Mode2Raw,
            "AUDIO" => SectorType::Audio,
            _ => return Err(invalid("unsupported CHD track type")),
        };
        if t.subtype.as_deref() != Some("NONE") {
            return Err(invalid("recorded subchannels not supported"));
        }
        // Old versions of chdman name subchannels of a gap that is not there.
        let valid_gap = match &t.tag {
            b"CHTR" => t.pgtype.is_none() && t.pgsub.is_none() && t.pregap.frames == 0,
            b"CHT2" => {
                matches!(
                    t.pgtype.as_deref(),
                    Some("MODE1" | "MODE2_RAW" | "AUDIO" | "VAUDIO" | "VMODE2_RAW" | "VMODE1")
                ) && (t.pgsub.as_deref() == Some("NONE") || t.pregap.stored_frames() == 0)
            }
            _ => false,
        };
        if !valid_gap || t.postgap.frames != 0 || t.pad != 0 || t.pregap.frames > MAX_FRAMES {
            return Err(invalid("unsupported CHD gap layout"));
        }
        // The implicit lead-in is outside LBA space; a recorded INDEX 00 isn't.
        let pregap = if t.number == 1 && !t.pregap.stored {
            0
        } else {
            t.pregap.frames
        };
        let track = Track {
            number: t.number,
            kind,
            start_lba: lba + pregap,
            sectors: t.sectors(),
            pregap,
            stored_pregap: t.pregap.stored_frames() != 0,
        };
        lba = track.start_lba + track.sectors;
        if lba > MAX_FRAMES {
            return Err(invalid("CHD tracks extend past disc"));
        }
        tracks.push(track);
    }
    Ok((tracks, lba))
}
