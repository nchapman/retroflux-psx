// SPDX-License-Identifier: GPL-2.0-or-later
//! Ordering, comments and eager loading follow Beetle PSX `libretro.c`
//! (ReadM3U_r, MDFNI_LoadCD), 0e58788ab10521f18a96c5b0a956589044a7c6c1,
//! Mednafen and libretro contributors. Unlike upstream we never recurse or
//! accept system paths. Use the portable single-slash convention described
//! in `mednafen/general.c` (MDFN_EvalFIP_c) on both supported platforms.
use super::{ChdDisc, DiscImage, invalid, siblings, validated};
use retroflux_sdk::PathContent;
use std::fs::File;
use std::io;
use std::path::Path;

const MAX_DISCS: usize = 8;
const MAX_PATH_BYTES: usize = 2048;

pub(super) fn open(content: PathContent, path: &Path) -> io::Result<Vec<DiscImage>> {
    let dir = siblings::directory(&content.file, path)
        .map_err(|e| io::Error::new(e.kind(), format!("cannot verify M3U directory: {e}")))?;
    let (text, _) = siblings::verified_text(content, "M3U")?;
    if text.contains('\0') {
        return Err(invalid("M3U contains a NUL byte"));
    }
    let mut entries = Vec::new();
    for (i, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if entries.len() == MAX_DISCS {
            return Err(invalid("M3U exceeds 8 discs"));
        }
        entries.push((i + 1, line));
    }
    if entries.is_empty() {
        return Err(invalid("M3U contains no discs"));
    }
    entries
        .into_iter()
        .map(|(line, entry)| {
            open_disc(&dir, entry)
                .and_then(validated)
                .map_err(|e| io::Error::new(e.kind(), format!("M3U line {line}: {e}")))
        })
        .collect()
}

fn open_disc(root: &File, entry: &str) -> io::Result<DiscImage> {
    let path = entry.strip_prefix('/').unwrap_or(entry);
    if path.len() > MAX_PATH_BYTES
        || path.contains(['\\', ':', '"'])
        || path.chars().any(char::is_control)
    {
        return Err(invalid("expected a local M3U path of at most 2048 bytes"));
    }
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if ext.eq_ignore_ascii_case("m3u") {
        return Err(invalid("nested M3U playlists are not supported"));
    }
    if !["chd", "cue", "bin"]
        .iter()
        .any(|s| ext.eq_ignore_ascii_case(s))
    {
        return Err(invalid("expected a .chd, .cue or .bin disc"));
    }
    let (dir, file) = siblings::open_relative(root, path)?;
    if ext.eq_ignore_ascii_case("chd") {
        ChdDisc::from_reader(file).map(DiscImage::from)
    } else if ext.eq_ignore_ascii_case("cue") {
        DiscImage::open_cue(&dir, file)
    } else {
        DiscImage::open_bin(file)
    }
}
