// SPDX-License-Identifier: GPL-2.0-or-later
//! FILE boundaries reset offsets; INDEX 00 occupies file space, PREGAP does not.
//! See Beetle PSX 0e58788, mednafen/cdrom/CDAccess_Image.c, CUE layout fixup.

use super::{Raw, SAMPLES, SectorType, Track, fingerprint, frame_count, invalid, layout, mode_two};
use retroflux_disc::{Cue, RelativeFile};
use std::io::{self, Read, Seek, SeekFrom};

pub(super) fn mount(mut sheet: RelativeFile, expected_size: Option<u64>) -> io::Result<Raw> {
    let text = sheet
        .text(128 * 1024)
        .map_err(|e| io::Error::new(e.kind(), format!("CUE: {e}")))?;
    if expected_size.is_some_and(|size| size != text.len() as u64) {
        return Err(invalid("CUE changed during load"));
    }
    let mut cue = Cue::mount(&text, |name| {
        let is_bin = name.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty() && ext.eq_ignore_ascii_case("bin")
        });
        if name.contains('/') || !is_bin {
            return Err(invalid("expected a sibling BIN"));
        }
        Ok(sheet.relative(name)?.file)
    })
    // The descriptor may contain private paths. Don't echo untrusted names.
    .map_err(|e| {
        io::Error::new(
            e.kind(),
            "invalid CUE; check directives, sector alignment and sibling BIN names (regular files only, no links)",
        )
    })?;

    let mut tracks = Vec::new();
    let mut file_indices = Vec::new();
    let mut lead_out = 0;
    for (i, t) in cue.sheet.tracks.iter().enumerate() {
        if cue.sheet.files[t.file].format != "BINARY"
            || !t.indexes.is_empty()
            || !t.flags.is_empty()
            || t.postgap.frames != 0
        {
            return Err(invalid(
                "expected BINARY CUE tracks with INDEX 00/01 only, no FLAGS or POSTGAP",
            ));
        }
        if file_indices.last() != Some(&t.file) && t.index_zero.unwrap_or(t.index_one) != 0 {
            return Err(invalid("each BIN must start at 00:00:00"));
        }
        if i == 0 && t.pregap.frames != 0 {
            return Err(invalid("track 01 must start at LBA 0 without a pregap"));
        }
        let kind = match t.kind.as_str() {
            "MODE2/2352" => {
                let file = &mut cue.files[t.file];
                file.seek(SeekFrom::Start(cue.offsets[i]))?;
                let mut header = [0; 16];
                file.read_exact(&mut header)?;
                if !mode_two(&header) {
                    return Err(invalid(
                        "expected raw MODE2/2352 sync and mode at INDEX 01; check the BIN and offsets",
                    ));
                }
                SectorType::Mode2Raw
            }
            "AUDIO" if i > 0 => SectorType::Audio,
            _ => {
                return Err(invalid(
                    "use MODE2/2352 track 01 and MODE2/2352 or AUDIO thereafter",
                ));
            }
        };
        file_indices.push(t.file);
        tracks.push(Track {
            number: t.number,
            kind,
            start_lba: lead_out + t.pregap.frames,
            sectors: cue.sectors[i],
            pregap: t.pregap.frames,
            stored_pregap: t.pregap.stored,
            file_start: t.index_one,
        });
        lead_out += t.pregap.frames + cue.sectors[i];
        if lead_out > layout::MAX_FRAMES {
            return Err(invalid("CUE exceeds 100 minutes including pregaps"));
        }
    }
    // Keep the state ID over the original sheet (including BOM and line endings)
    // and each BIN in FILE order, sampling only the ends of later files.
    let mut id = blake3::Hasher::new();
    id.update(&[1]).update(text.as_bytes());
    let mut hash = blake3::Hasher::new();
    hash.update(b"PSX-CUE-v2\0")
        .update(id.finalize().as_bytes());
    for (i, file) in cue.files.iter_mut().enumerate() {
        let size = file.metadata()?.len();
        frame_count(size)?;
        hash.update(&fingerprint(file, size, if i == 0 { SAMPLES } else { 2 })?);
    }
    Ok(Raw {
        files: cue.files,
        file_indices,
        tracks,
        lead_out,
        identity: *hash.finalize().as_bytes(),
    })
}
