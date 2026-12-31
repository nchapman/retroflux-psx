// SPDX-License-Identifier: GPL-2.0-or-later
//! Raw Mode 2 and little-endian BINARY audio layout, informed by Beetle PSX
//! mednafen/cdrom/CDAccess_Image.c at 0e58788ab10521f18a96c5b0a956589044a7c6c1.

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod cue;

use super::{
    ChdDisc, SAMPLES, SECTOR_BYTES, Sector, SectorType, Track, fingerprint, invalid, layout,
    locate, sector,
};
use retroflux_sdk::PathContent;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

/// A mounted image retaining the original SDK file or verified BIN handles.
pub struct DiscImage {
    backend: Backend,
    // Host metadata only. Reads always use the mounted handles.
    pub(crate) path: Option<std::path::PathBuf>,
}

enum Backend {
    Chd(Box<ChdDisc>),
    Raw(Raw),
}

enum Source {
    Bin(File),
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Cue(Box<retroflux_disc::Cue>),
}

struct Raw {
    source: Source,
    tracks: Vec<Track>,
    lead_out: u32,
    identity: [u8; 32],
}

fn mode_two(header: &[u8; 16]) -> bool {
    header[0] == 0 && header[1..11] == [0xff; 10] && header[11] == 0 && header[15] == 2
}

impl From<ChdDisc> for DiscImage {
    fn from(disc: ChdDisc) -> Self {
        Self {
            backend: Backend::Chd(Box::new(disc)),
            path: None,
        }
    }
}

impl DiscImage {
    /// Mount a CHD, standalone raw data BIN or local CUE sheet.
    ///
    /// # Errors
    /// Rejects unsupported layouts, unsafe references and incomplete media.
    pub fn from_content(content: PathContent) -> io::Result<Self> {
        let path = content.source.clone();
        let mut disc = Self::mount(content)?;
        disc.path = Some(path);
        Ok(disc)
    }

    fn mount(mut content: PathContent) -> io::Result<Self> {
        let metadata = content.file.metadata()?;
        if !metadata.is_file() || metadata.len() != content.size {
            return Err(invalid("expected an unchanged regular disc file"));
        }
        content.file.rewind()?;
        let mut header = [0; 16];
        content
            .file
            .read_exact(&mut header)
            .map_err(|_| invalid("truncated disc; select a CHD v4 or v5, CUE or raw Mode 2 BIN"))?;
        if &header[..8] == b"MComprHD" {
            return ChdDisc::from_content(content).map(Self::from);
        }
        if mode_two(&header) {
            return Self::single_bin(content.file, content.size);
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let sheet = retroflux_disc::RelativeFile::from_file(content.file)
                .map_err(|_| invalid("cannot verify CUE directory; use a self-contained CHD"))?;
            if !sheet
                .name
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("cue"))
            {
                return Err(invalid(
                    "expected CHD v4 or v5 or a raw MODE2/2352 BIN with sector sync; select the local .cue for audio or multi-track images",
                ));
            }
            cue::mount(sheet, Some(content.size)).map(Self::raw)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        Err(invalid(
            "expected CHD v4 or v5 or a single raw MODE2/2352 BIN",
        ))
    }

    fn raw(raw: Raw) -> Self {
        Self {
            backend: Backend::Raw(raw),
            path: None,
        }
    }

    fn single_bin(mut file: File, size: u64) -> io::Result<Self> {
        let sectors = frame_count(size)?;
        let identity = fingerprint(&mut file, size, SAMPLES)?;
        Ok(Self::raw(Raw {
            source: Source::Bin(file),
            tracks: vec![Track {
                number: 1,
                kind: SectorType::Mode2Raw,
                start_lba: 0,
                sectors,
                pregap: 0,
                stored_pregap: false,
            }],
            lead_out: sectors,
            identity,
        }))
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(super) fn open_bin(mut file: File) -> io::Result<Self> {
        let size = file.metadata()?.len();
        let mut header = [0; 16];
        file.read_exact(&mut header)?;
        if !mode_two(&header) {
            return Err(invalid("expected a raw MODE2/2352 BIN with sector sync"));
        }
        Self::single_bin(file, size)
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(super) fn open_cue(sheet: retroflux_disc::RelativeFile) -> io::Result<Self> {
        cue::mount(sheet, None).map(Self::raw)
    }

    /// What tells this disc from others, for saved states: the size and samples
    /// of the image, or of a sheet's text and every BIN that it names. For
    /// recordings, use the SDK's content ID instead.
    pub fn identity(&self) -> [u8; 32] {
        match &self.backend {
            Backend::Chd(d) => d.identity(),
            Backend::Raw(d) => d.identity,
        }
    }

    /// Tracks in ascending disc order.
    pub fn tracks(&self) -> &[Track] {
        match &self.backend {
            Backend::Chd(d) => d.tracks(),
            Backend::Raw(d) => &d.tracks,
        }
    }

    /// First LBA after the final track.
    pub fn lead_out_lba(&self) -> u32 {
        match &self.backend {
            Backend::Chd(d) => d.lead_out_lba(),
            Backend::Raw(d) => d.lead_out,
        }
    }

    /// Read one recorded sector without simulating guest time.
    ///
    /// # Errors
    /// Returns an error for virtual gaps, out-of-range LBAs or host I/O failures.
    pub fn read_sector(&mut self, lba: u32) -> io::Result<Sector> {
        match &mut self.backend {
            Backend::Chd(d) => d.read_sector(lba),
            Backend::Raw(d) => {
                let track = locate(&d.tracks, lba)?;
                let mut bytes = [0; SECTOR_BYTES];
                match &mut d.source {
                    Source::Bin(file) => {
                        file.seek(SeekFrom::Start(u64::from(lba) * SECTOR_BYTES as u64))?;
                        file.read_exact(&mut bytes)?;
                    }
                    #[cfg(any(target_os = "macos", target_os = "linux"))]
                    Source::Cue(cue) => cue.read_sector(
                        usize::from(track.number - 1),
                        lba as i32 - track.start_lba as i32,
                        &mut bytes,
                    )?,
                }
                Ok(sector(track, lba, bytes))
            }
        }
    }
}

fn frame_count(size: u64) -> io::Result<u32> {
    let frames = size / SECTOR_BYTES as u64;
    if frames == 0
        || frames > u64::from(layout::MAX_FRAMES)
        || !size.is_multiple_of(SECTOR_BYTES as u64)
    {
        return Err(invalid(
            "BIN must contain 1–450000 complete 2352-byte sectors",
        ));
    }
    Ok(frames as u32)
}
