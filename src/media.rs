// SPDX-License-Identifier: GPL-2.0-or-later
//! Read-only CHD, BIN/CUE and M3U media. Track addressing, four-frame padding and CD-DA byte
//! order follow Mednafen/Beetle PSX `mednafen/cdrom/CDAccess_CHD.c` at
//! `0e58788ab10521f18a96c5b0a956589044a7c6c1` (Mednafen and libretro contributors).
//! The drive, not this cache, owns guest time and decides how to play gaps.

mod layout;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod playlist;
mod raw;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod siblings;
pub use raw::DiscImage;
#[cfg(test)]
mod tests;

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
/// Keeps the bounded map, codec scratch space and a single decoded hunk.
pub struct ChdDisc<R: Read + Seek = File> {
    image: Chd<R>,
    identity: [u8; 32],
    byte_len: u64,
    tracks: Vec<Track>,
    lead_out: u32,
    compressed: Vec<u8>,
    decoded: Vec<u8>,
    cached: Option<u32>,
}

impl ChdDisc {
    /// Reuse the SDK's verified container identity and open descriptor.
    ///
    /// # Errors
    /// Returns an error for a changed length or unsupported layout.
    pub fn from_content(content: retroflux_sdk::PathContent) -> io::Result<Self> {
        if content.file.metadata()?.len() != content.size {
            return Err(invalid("disc length changed during load"));
        }
        Self::mount(content.file, content.size, content.content_id)
    }

    /// Open and hash the same file handle used for all subsequent reads.
    ///
    /// # Errors
    /// Returns file access or [`Self::from_reader`] errors.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::from_reader(File::open(path)?)
    }
}

impl<R: Read + Seek> ChdDisc<R> {
    /// Mount an already opened image. The source must remain unchanged.
    ///
    /// # Errors
    /// Rejects short reads, missing tracks, parents and unsupported disc layouts.
    pub fn from_reader(mut source: R) -> io::Result<Self> {
        let byte_len = source.seek(SeekFrom::End(0))?;
        if byte_len > layout::MAX_IMAGE_BYTES {
            return Err(invalid("CHD exceeds the maximum container size"));
        }
        source.rewind()?;
        let identity = content_id(&mut source, byte_len)?;
        Self::mount(source, byte_len, identity)
    }

    fn mount(mut source: R, byte_len: u64, identity: [u8; 32]) -> io::Result<Self> {
        let (tracks, lead_out) = layout::read(&mut source, byte_len)?;
        source.rewind()?;
        let image = decode(|| Chd::open(source, None))?;
        layout::check_map(&image, byte_len)?;
        Ok(Self {
            decoded: image.get_hunksized_buffer(),
            image,
            identity,
            byte_len,
            tracks,
            lead_out,
            compressed: Vec::new(),
            cached: None,
        })
    }

    /// Retroflux recording content ID: BLAKE3 of `0x01` followed by the entire CHD.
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

    /// Read one recorded sector by logical block address.
    ///
    /// # Errors
    /// `InvalidInput` denotes a virtual pregap or LBA beyond the program area.
    /// Host read and decode failures never return substitute sectors.
    pub fn read_sector(&mut self, lba: u32) -> io::Result<Sector> {
        let (track, frame) = locate(&self.tracks, lba)?;
        let per_hunk = self.image.header().hunk_size() / FRAME_BYTES;
        let hunk = frame / per_hunk;
        if self.cached != Some(hunk) {
            // A failed decode can partially overwrite the previous hunk.
            self.cached = None;
            let size = decode(|| {
                self.image
                    .hunk(hunk)?
                    .read_hunk_in(&mut self.compressed, &mut self.decoded)
            })?;
            if size != self.decoded.len() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            #[cfg(feature = "profile")]
            crate::profile::add(crate::profile::Counter::MediaHunksDecoded, 1);
            self.cached = Some(hunk);
        }
        let offset = ((frame % per_hunk) * FRAME_BYTES) as usize;
        let mut bytes = [0; SECTOR_BYTES];
        bytes.copy_from_slice(&self.decoded[offset..offset + SECTOR_BYTES]);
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

// Match retroflux-recording::content_id(Some(reader)): hash the marker and
// all bytes on the retained handle, including any trailing container data.
fn content_id(source: &mut impl Read, size: u64) -> io::Result<[u8; 32]> {
    let mut hash = blake3::Hasher::new();
    hash.update(&[1])
        .update_reader(source.by_ref().take(size))?;
    if hash.count() - 1 != size {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    if source.read(&mut [0])? != 0 {
        return Err(invalid("disc length changed during load"));
    }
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
