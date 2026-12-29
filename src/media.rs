// SPDX-License-Identifier: GPL-2.0-or-later
//! Read-only CHD, BIN/CUE and M3U media. Track addressing, four-frame padding and CD-DA byte
//! order follow Mednafen/Beetle PSX `mednafen/cdrom/CDAccess_CHD.c` at
//! `0e58788ab10521f18a96c5b0a956589044a7c6c1` (Mednafen and libretro contributors).
//! The drive, not this cache, owns guest time and decides how to play gaps.

mod ahead;
mod layout;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod playlist;
mod raw;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod siblings;
pub use raw::DiscImage;
#[cfg(test)]
mod tests;

use ahead::Hunks;
use chd::Chd;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// Open one disc or a nonempty M3U in playlist order. No partial sets.
pub(crate) fn open_set(content: retroflux_sdk::PathContent) -> io::Result<Vec<DiscImage>> {
    // A missing descriptor path must not prevent self-contained CHD/BIN loads.
    // Never infer a playlist by retrying a failed disc or CUE parse as text.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Ok(path) = siblings::path(&content.file)
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("m3u"))
    {
        return playlist::open(content, &path);
    }
    let disc = DiscImage::from_content(content);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let disc = disc
        .map_err(|e| io::Error::new(e.kind(), format!("{e}; M3U and CUE require macOS or Linux")));
    Ok(vec![validated(disc?)?])
}

fn validated(mut disc: DiscImage) -> io::Result<DiscImage> {
    disc.read_sector(0)
        .map_err(|e| io::Error::new(e.kind(), format!("cannot read PlayStation sector 0: {e}")))?;
    Ok(disc)
}

/// Bytes in one raw sector, excluding the 96 subchannel bytes.
pub const SECTOR_BYTES: usize = 2352;
const FRAME_BYTES: u32 = 2448;
/// Offset from logical block address to absolute CD position in 75 Hz frames.
pub const LEAD_IN: u32 = 150;

/// Supported track encodings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SectorType {
    /// Raw Mode 2, including sync, header and XA subheader.
    Mode2Raw,
    /// 588 interleaved stereo sample pairs.
    Audio,
}

/// A track's position on the disc. LBA 0 corresponds to 00:02:00.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Track {
    /// One-based track number.
    pub number: u8,
    /// Encoding of this track's sectors.
    pub kind: SectorType,
    /// First LBA of index 01.
    pub start_lba: u32,
    /// Length of index 01, excluding CHD padding.
    pub sectors: u32,
    /// Length of index 00 before index 01 (excluding the implicit lead-in).
    pub pregap: u32,
    /// Whether the pregap has physical sectors in the image.
    pub stored_pregap: bool,
    file_start: u32,
}

/// One recorded sector, independent of the hunk cache.
#[derive(Debug, Eq, PartialEq)]
pub struct Sector {
    /// Absolute position in 75 Hz frames, including the lead-in.
    pub absolute_frame: u32,
    /// One-based track number.
    pub track: u8,
    /// Zero for a recorded pregap, one for program material.
    pub index: u8,
    /// Encoding of `bytes`.
    pub kind: SectorType,
    /// Raw Mode 2 bytes, or signed little-endian 16-bit CD-DA (left, right).
    pub bytes: [u8; SECTOR_BYTES],
}

/// A self-contained CHD v5 CD, backed by an immutable seekable source.
/// Keeps the bounded map, codec scratch space and two decoded hunks.
pub struct ChdDisc<R: Read + Seek = File> {
    hunks: Hunks<R>,
    identity: [u8; 32],
    byte_len: u64,
    tracks: Vec<Track>,
    lead_out: u32,
}

impl ChdDisc {
    /// Mount the image that the SDK opened, with the same descriptor.
    ///
    /// # Errors
    /// Returns an error for a changed length or unsupported layout.
    pub fn from_content(content: retroflux_sdk::PathContent) -> io::Result<Self> {
        if content.file.metadata()?.len() != content.size {
            return Err(invalid("disc length changed during load"));
        }
        Self::from_reader(content.file)
    }

    /// Open an image, and keep the handle for all subsequent reads.
    ///
    /// # Errors
    /// Returns file access or [`Self::from_reader`] errors.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::from_reader(File::open(path)?)
    }
}

impl<R: Read + Seek> ChdDisc<R> {
    /// Mount an already opened image. The source must remain unchanged, and
    /// nothing else may move its position.
    ///
    /// # Errors
    /// Rejects short reads, missing tracks, parents and unsupported disc layouts.
    pub fn from_reader(mut source: R) -> io::Result<Self> {
        let byte_len = source.seek(SeekFrom::End(0))?;
        if byte_len > layout::MAX_IMAGE_BYTES {
            return Err(invalid("CHD exceeds the maximum container size"));
        }
        let identity = fingerprint(&mut source, byte_len, SAMPLES)?;
        let (tracks, lead_out) = layout::read(&mut source, byte_len)?;
        source.rewind()?;
        let image = decode(|| Chd::open(source, None))?;
        layout::check_map(&image, byte_len)?;
        Ok(Self {
            hunks: Hunks::new(image),
            identity,
            byte_len,
            tracks,
            lead_out,
        })
    }

    /// What tells this container from others. See [`DiscImage::identity`].
    pub fn identity(&self) -> [u8; 32] {
        self.identity
    }

    /// Length of the container, not its decoded contents.
    pub fn byte_len(&self) -> u64 {
        self.byte_len
    }

    /// Tracks in ascending disc order, starting at track 1.
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// First LBA following the last track.
    pub fn lead_out_lba(&self) -> u32 {
        self.lead_out
    }
}

impl<R: Read + Seek + Send + 'static> ChdDisc<R> {
    /// Read one recorded sector by logical block address.
    ///
    /// # Errors
    /// `InvalidInput` denotes a virtual pregap or LBA beyond the program area.
    /// Host read and decode failures never return substitute sectors.
    pub fn read_sector(&mut self, lba: u32) -> io::Result<Sector> {
        let (track, frame) = locate(&self.tracks, lba)?;
        let per_hunk = self.hunks.size() as u32 / FRAME_BYTES;
        let hunk = self.hunks.read(frame / per_hunk)?;
        let offset = ((frame % per_hunk) * FRAME_BYTES) as usize;
        let mut bytes = [0; SECTOR_BYTES];
        bytes.copy_from_slice(&hunk[offset..offset + SECTOR_BYTES]);
        if track.kind == SectorType::Audio {
            for sample in bytes.as_chunks_mut::<2>().0 {
                sample.swap(0, 1);
            }
        }
        Ok(sector(track, lba, bytes))
    }
}

fn locate(tracks: &[Track], lba: u32) -> io::Result<(Track, u32)> {
    let track = *tracks
        .iter()
        .find(|t| lba < t.start_lba + t.sectors)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "LBA outside disc"))?;
    if lba < track.start_lba && !track.stored_pregap {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unrecorded pregap",
        ));
    }
    Ok((track, track.file_start + lba - track.start_lba))
}

fn sector(track: Track, lba: u32, bytes: [u8; SECTOR_BYTES]) -> Sector {
    #[cfg(feature = "profile")]
    crate::profile::add(crate::profile::Counter::MediaSectorsRead, 1);
    Sector {
        absolute_frame: lba + LEAD_IN,
        track: track.number,
        index: u8::from(lba >= track.start_lba),
        kind: track.kind,
        bytes,
    }
}

// Enough for the first to include a disc's volume name and dates, which start
// 16 sectors in.
const SAMPLE: u64 = 64 << 10;
const SAMPLES: u64 = 64;

// Reading a whole disc from an SD card takes up to a minute, so read at most this
// many samples of it. That tells discs apart, but does not prove that every byte
// of two is the same. Leaves the source at its start.
fn fingerprint(source: &mut (impl Read + Seek), size: u64, samples: u64) -> io::Result<[u8; 32]> {
    let mut hash = blake3::Hasher::new();
    hash.update(&size.to_le_bytes());
    if size <= samples * SAMPLE {
        source.rewind()?;
        let read = io::copy(&mut source.by_ref().take(size), &mut hash)?;
        if read != size {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    } else {
        // Evenly spaced, from the header to the very end.
        let last = size - SAMPLE;
        let mut sample = vec![0; SAMPLE as usize];
        for index in 0..samples {
            let start = if index == samples - 1 {
                last
            } else {
                last / (samples - 1) * index
            };
            source.seek(SeekFrom::Start(start))?;
            source.read_exact(&mut sample)?;
            hash.update(&sample);
        }
    }
    if source.read(&mut [0])? != 0 {
        return Err(invalid("disc length changed during load"));
    }
    source.rewind()?;
    Ok(*hash.finalize().as_bytes())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

// chd-rs 0.4 indexes embedded CD codec lengths before checking the input
// slice. Contain malformed streams at the decoder boundary.
fn decode<T>(f: impl FnOnce() -> chd::Result<T>) -> io::Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .map_err(|_| invalid("malformed CHD bitstream"))?
        .map_err(io::Error::from)
}
