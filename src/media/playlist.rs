// SPDX-License-Identifier: GPL-2.0-or-later
//! Ordering, comments and eager loading follow Beetle PSX `libretro.c`
//! (ReadM3U_r, MDFNI_LoadCD), 0e58788ab10521f18a96c5b0a956589044a7c6c1,
//! Mednafen and libretro contributors. Unlike upstream we never recurse or
//! accept system paths. Use the portable single-slash convention described
//! in `mednafen/general.c` (MDFN_EvalFIP_c) on both supported platforms.
use super::{ChdDisc, DiscImage, invalid, validated};
use retroflux_disc::{Playlist, RelativeFile};
use retroflux_sdk::PathContent;
use std::io;
use std::path::Path;

pub(super) fn open(content: PathContent) -> io::Result<Vec<DiscImage>> {
    let mut list = RelativeFile::from_file(content.file)
        .map_err(|e| io::Error::new(e.kind(), format!("cannot verify M3U directory: {e}")))?;
    if !list
        .name
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("m3u"))
    {
        return Err(invalid("expected a verified M3U playlist"));
    }
    let text = list
        .text(128 * 1024)
        .map_err(|e| io::Error::new(e.kind(), format!("M3U: {e}")))?;
    if text.len() as u64 != content.size {
        return Err(invalid("M3U changed during load"));
    }
    Playlist::parse(&text, 8)?
        .entries
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            open_disc(&list, entry)
                .and_then(validated)
                .map(|mut disc| {
                    disc.path = content.source.parent().map(|dir| dir.join(entry));
                    disc
                })
                .map_err(|e| io::Error::new(e.kind(), format!("M3U disc {}: {e}", i + 1)))
        })
        .collect()
}

fn open_disc(list: &RelativeFile, path: &str) -> io::Result<DiscImage> {
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if ext.eq_ignore_ascii_case("chd") {
        ChdDisc::from_reader(list.relative(path)?.file).map(DiscImage::from)
    } else if ext.eq_ignore_ascii_case("cue") {
        DiscImage::open_cue(list.relative(path)?)
    } else if ext.eq_ignore_ascii_case("bin") {
        DiscImage::open_bin(list.relative(path)?.file)
    } else {
        Err(invalid("expected a .chd, .cue or .bin disc"))
    }
}
