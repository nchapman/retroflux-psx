// SPDX-License-Identifier: GPL-2.0-or-later
//! FILE boundaries reset offsets; INDEX 00 occupies file space, PREGAP does not.
//! See Beetle PSX 0e58788, mednafen/cdrom/CDAccess_Image.c, CUE layout fixup.

use super::{Raw, SectorType, Track, frame_count, invalid, layout, mode_two};
use crate::media::siblings;
use retroflux_sdk::PathContent;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

struct Entry<'a> {
    file: Option<&'a str>,
    kind: SectorType,
    pregap: Option<u32>,
    zero: Option<u32>,
    one: Option<u32>,
}

fn time(s: &str) -> io::Result<u32> {
    let bad = || invalid("expected MM:SS:FF (seconds < 60, frames < 75)");
    let mut fields = s.split(':');
    let mut next = || {
        fields
            .next()
            .filter(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(bad)
    };
    let (m, s, f) = (next()?, next()?, next()?);
    if fields.next().is_some() || s >= 60 || f >= 75 {
        return Err(bad());
    }
    Ok((m * 60 + s) * 75 + f)
}

fn filename(args: &str) -> io::Result<&str> {
    let (name, format) = if let Some(rest) = args.strip_prefix('"') {
        rest.split_once('"')
    } else {
        args.split_once(char::is_whitespace)
    }
    .ok_or_else(|| invalid("expected FILE \"track.bin\" BINARY"))?;
    if !format.trim().eq_ignore_ascii_case("BINARY") {
        return Err(invalid("only BINARY track files are supported"));
    }
    if name.contains(['/', '\\', ':', '"'])
        || name.chars().any(char::is_control)
        || !name
            .rsplit_once('.')
            .is_some_and(|(stem, ext)| !stem.is_empty() && ext.eq_ignore_ascii_case("bin"))
    {
        return Err(invalid(
            "use a plain sibling .bin filename without directories",
        ));
    }
    Ok(name)
}

impl<'a> Entry<'a> {
    fn new(args: &str, number: usize, file: Option<&'a str>) -> io::Result<Self> {
        let (n, kind) = args
            .split_once(char::is_whitespace)
            .ok_or_else(|| invalid("expected TRACK number and format"))?;
        if n.parse::<usize>().ok() != Some(number) || number > 99 {
            return Err(invalid("number tracks consecutively from 01 through 99"));
        }
        let kind = match kind.trim().to_ascii_uppercase().as_str() {
            "MODE2/2352" => SectorType::Mode2Raw,
            "AUDIO" if number > 1 => SectorType::Audio,
            _ => {
                return Err(invalid(
                    "use MODE2/2352 track 01 and MODE2/2352 or AUDIO thereafter",
                ));
            }
        };
        Ok(Self {
            file,
            kind,
            pregap: None,
            zero: None,
            one: None,
        })
    }

    fn index(&mut self, cmd: &str, args: &str) -> io::Result<()> {
        if self.one.is_some() {
            return Err(invalid("duplicate or misplaced INDEX/PREGAP"));
        }
        let no_gap = self.pregap.is_none() && self.zero.is_none();
        if cmd == "PREGAP" {
            if !no_gap {
                return Err(invalid("use only one PREGAP or INDEX 00 per track"));
            }
            self.pregap = Some(time(args)?);
            return Ok(());
        }
        let (index, value) = args
            .split_once(char::is_whitespace)
            .ok_or_else(|| invalid("expected INDEX number and time"))?;
        match (cmd, index) {
            ("INDEX", "00" | "0") if no_gap => self.zero = Some(time(value.trim())?),
            ("INDEX", "01" | "1") => self.one = Some(time(value.trim())?),
            _ => return Err(invalid("use optional INDEX 00 or PREGAP before INDEX 01")),
        }
        Ok(())
    }
}

fn parse(text: &str) -> io::Result<Vec<Entry<'_>>> {
    let mut entries: Vec<Entry<'_>> = Vec::new();
    let mut file = None;
    for (i, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = line.trim();
        let (cmd, args) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let args = args.trim();
        let result = match cmd.to_ascii_uppercase().as_str() {
            "" | "REM" | "TITLE" | "PERFORMER" | "CATALOG" | "ISRC" | "SONGWRITER" => continue,
            "FILE" if file.is_none() => filename(args).map(|name| file = Some(name)),
            "TRACK" if file.is_some() || !entries.is_empty() => {
                Entry::new(args, entries.len() + 1, file.take()).map(|t| entries.push(t))
            }
            tag @ ("INDEX" | "PREGAP") if file.is_none() => entries
                .last_mut()
                .ok_or_else(|| invalid("missing TRACK"))
                .and_then(|entry| entry.index(tag, args)),
            _ => Err(invalid(
                "unsupported or misplaced directive; expected FILE, TRACK, PREGAP or INDEX",
            )),
        };
        result.map_err(|e| io::Error::new(e.kind(), format!("CUE line {}: {e}", i + 1)))?;
    }
    if file.is_some() || entries.is_empty() || entries.iter().any(|e| e.one.is_none()) {
        return Err(invalid(
            "each CUE FILE needs a TRACK and every TRACK needs INDEX 01",
        ));
    }
    Ok(entries)
}

pub(super) fn mount(content: PathContent) -> io::Result<Raw> {
    let path = siblings::path(&content.file).map_err(|_| {
        invalid("cannot locate CUE/M3U directory from file handle; use a self-contained CHD")
    })?;
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cue"))
    {
        return Err(invalid(
            "expected CHD v5 or a raw MODE2/2352 BIN with sector sync; select the local .cue for audio or multi-track images",
        ));
    }
    let dir = siblings::directory(&content.file, &path)?;
    let id = content.content_id;
    let text = siblings::verified_text(content, "CUE")?;
    mount_in(&dir, &text, &id)
}

pub(super) fn mount_in(dir: &File, text: &str, id: &[u8; 32]) -> io::Result<Raw> {
    let entries = parse(text)?;
    let mut raw = Raw {
        files: Vec::new(),
        file_indices: Vec::new(),
        tracks: Vec::new(),
        lead_out: 0,
        identity: [0; 32],
    };
    // Length prefixes distinguish different FILE boundaries over the same bytes.
    let mut hash = blake3::Hasher::new();
    hash.update(b"PSX-CUE-v1\0").update(id);
    let mut frames = 0;
    let mut total = 0;
    for (i, t) in entries.iter().enumerate() {
        let start = t.one.ok_or_else(|| invalid("missing INDEX 01"))?;
        if let Some(name) = t.file {
            if t.zero.unwrap_or(start) != 0 {
                return Err(invalid("each BIN must start at 00:00:00"));
            }
            let mut file = siblings::open(dir, name).map_err(|e| {
                let message = format!(
                    "CUE track {:02}: check sibling BIN name and permissions (regular files only, no links): {e}",
                    i + 1
                );
                io::Error::new(e.kind(), message)
            })?;
            let size = file.metadata()?.len();
            frames = frame_count(size)?;
            total += frames;
            if total > layout::MAX_FRAMES {
                return Err(invalid("combined BIN files exceed 100 minutes"));
            }
            let before = hash.count();
            hash.update(&size.to_le_bytes())
                .update_reader(file.by_ref().take(size))?;
            if hash.count() - before != size + 8 || file.metadata()?.len() != size {
                return Err(invalid("BIN length changed during load"));
            }
            raw.files.push(file);
        }
        let end = entries
            .get(i + 1)
            .filter(|next| next.file.is_none())
            .and_then(|next| next.zero.or(next.one))
            .unwrap_or(frames);
        if start >= end || end > frames || t.zero.is_some_and(|z| z >= start) {
            return Err(invalid(
                "CUE indexes must increase within each BIN, leaving nonempty tracks",
            ));
        }
        let pregap = t.pregap.unwrap_or(start - t.zero.unwrap_or(start));
        if i == 0 && pregap != 0 {
            return Err(invalid("track 01 must start at LBA 0 without a pregap"));
        }
        if t.kind == SectorType::Mode2Raw {
            let file = raw.files.last_mut().ok_or_else(|| invalid("missing BIN"))?;
            file.seek(SeekFrom::Start(
                u64::from(start) * super::SECTOR_BYTES as u64,
            ))?;
            let mut header = [0; 16];
            file.read_exact(&mut header)?;
            if !mode_two(&header) {
                return Err(invalid(
                    "expected raw MODE2/2352 sync and mode at INDEX 01; check the BIN and offsets",
                ));
            }
        }
        let sectors = end - start;
        raw.file_indices.push(raw.files.len() - 1);
        raw.tracks.push(Track {
            number: i as u8 + 1,
            kind: t.kind,
            start_lba: raw.lead_out + pregap,
            sectors,
            pregap,
            stored_pregap: t.zero.is_some(),
            file_start: start,
        });
        raw.lead_out += pregap + sectors;
        if raw.lead_out > layout::MAX_FRAMES {
            return Err(invalid("CUE exceeds 100 minutes including pregaps"));
        }
    }
    raw.identity = *hash.finalize().as_bytes();
    Ok(raw)
}
