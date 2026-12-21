//! Validate sizes before chd-rs allocates its hunk map and codec buffers.

use super::{FRAME_BYTES, SectorType, Track, invalid};
use chd::Chd;
use chd::map::{CompressionTypeV5, MapEntry};
use std::io::{self, Read, Seek, SeekFrom};

// 100 minutes at 75 Hz. One map entry per frame even in the worst case.
pub(super) const MAX_FRAMES: u32 = 100 * 60 * 75;
const HEADER_SIZE: u64 = 124;
pub(super) const MAX_IMAGE_BYTES: u64 = 1024 * 1024 * 1024;

fn read_at<const N: usize>(source: &mut (impl Read + Seek), pos: u64) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    source.seek(SeekFrom::Start(pos))?;
    source.read_exact(&mut bytes)?;
    Ok(bytes)
}

pub(super) fn read(source: &mut (impl Read + Seek), size: u64) -> io::Result<(Vec<Track>, u32)> {
    if size > MAX_IMAGE_BYTES
        || read_at::<8>(source, 0)? != *b"MComprHD"
        || u32::from_be_bytes(read_at(source, 8)?) != HEADER_SIZE as u32
        || u32::from_be_bytes(read_at(source, 12)?) != 5
    {
        return Err(invalid("expected a CHD v5 image at most 1 GiB"));
    }
    let compressed = read_at::<4>(source, 16)? != [0; 4];
    let logical = u64::from_be_bytes(read_at(source, 32)?);
    let map = u64::from_be_bytes(read_at(source, 40)?);
    let meta = u64::from_be_bytes(read_at(source, 48)?);
    let hunk = u32::from_be_bytes(read_at(source, 56)?);
    let unit = u32::from_be_bytes(read_at(source, 60)?);
    if read_at::<20>(source, 104)? != [0; 20] {
        return Err(invalid("CHD requires a parent"));
    }
    if unit != FRAME_BYTES
        || hunk == 0
        || hunk > 64 * FRAME_BYTES
        || !hunk.is_multiple_of(unit)
        || logical == 0
        || logical > u64::from(MAX_FRAMES * FRAME_BYTES)
        || !logical.is_multiple_of(u64::from(unit))
    {
        return Err(invalid("unsupported CHD CD geometry"));
    }
    if !(HEADER_SIZE..size).contains(&map) {
        return Err(invalid("missing CHD map"));
    }
    let hunks = logical.div_ceil(u64::from(hunk));
    let map_size = if compressed {
        let length = u64::from(u32::from_be_bytes(read_at(source, map)?));
        let [length_bits, self_bits, parent_bits, _] = read_at(source, map + 12)?;
        if length > hunks * 12 + 256 || length_bits > 24 || self_bits > 32 || parent_bits > 32 {
            return Err(invalid("invalid compressed CHD map"));
        }
        16 + length
    } else {
        4 * hunks
    };
    if map + map_size > size {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    tracks(source, meta, size, logical / u64::from(unit))
}

// Walk the linked list explicitly: the decoder's metadata iterator can end
// silently on I/O errors. Bound both the list and each payload before reading.
fn tracks(
    source: &mut (impl Read + Seek),
    mut offset: u64,
    size: u64,
    units: u64,
) -> io::Result<(Vec<Track>, u32)> {
    let mut tracks = Vec::new();
    let mut lba = 0;
    let mut file_frame = 0;
    while offset != 0 {
        if !(HEADER_SIZE..=size - 16).contains(&offset) || tracks.len() == 99 {
            return Err(invalid("invalid CHD track list"));
        }
        let tag = read_at::<4>(source, offset)?;
        let extended = match &tag {
            b"CHT2" => true,
            b"CHTR" => false,
            _ => return Err(invalid("unsupported CHD metadata")),
        };
        // High byte is flags, not part of the payload length.
        let length = (u32::from_be_bytes(read_at(source, offset + 4)?) & 0xff_ffff) as usize;
        offset = u64::from_be_bytes(read_at(source, offset + 8)?);
        let mut buffer = [0; 512];
        let text = buffer
            .get_mut(..length)
            .ok_or_else(|| invalid("oversize CHD track metadata"))?;
        source.read_exact(text)?;
        let text = std::str::from_utf8(text).map_err(|_| invalid("invalid CHD track text"))?;
        let number = tracks.len() as u8 + 1;
        let track = parse_track(
            text.trim_end_matches('\0'),
            extended,
            number,
            lba,
            file_frame,
        )?;
        lba = track.start_lba + track.sectors;
        file_frame = (track.file_start + track.sectors).next_multiple_of(4);
        if lba > MAX_FRAMES || u64::from(file_frame) > units {
            return Err(invalid("CHD tracks extend past disc"));
        }
        tracks.push(track);
    }
    if tracks.is_empty() || u64::from(file_frame) != units {
        return Err(invalid("missing CHD tracks or mismatched frame count"));
    }
    Ok((tracks, lba))
}

fn parse_track(
    text: &str,
    extended: bool,
    number: u8,
    lba: u32,
    file_frame: u32,
) -> io::Result<Track> {
    let mut fields = text.split_ascii_whitespace();
    let mut field = |name: &str| {
        fields
            .next()
            .and_then(|s| s.strip_prefix(name))
            .ok_or_else(|| invalid("missing CHD track field"))
    };
    if field("TRACK:")?.parse::<u8>() != Ok(number) {
        return Err(invalid("missing, duplicate or out of order CHD track"));
    }
    let kind = match field("TYPE:")? {
        "MODE2_RAW" => SectorType::Mode2Raw,
        "AUDIO" => SectorType::Audio,
        _ => return Err(invalid("unsupported CHD track type")),
    };
    if field("SUBTYPE:")? != "NONE" {
        return Err(invalid("recorded subchannels not supported"));
    }
    let frames = count(field("FRAMES:")?)?;
    let mut pregap = 0;
    let mut stored = 0;
    if extended {
        pregap = count(field("PREGAP:")?)?;
        let pgtype = field("PGTYPE:")?;
        if pgtype.starts_with('V') {
            stored = pregap;
        } else if number == 1 {
            // Track one's implicit 150-frame lead-in is outside LBA space.
            pregap = 0;
        }
        if !matches!(
            pgtype,
            "MODE1" | "MODE2_RAW" | "AUDIO" | "VAUDIO" | "VMODE2_RAW" | "VMODE1"
        ) || field("PGSUB:")? != "NONE"
            || count(field("POSTGAP:")?)? != 0
        {
            return Err(invalid("unsupported CHD gap layout"));
        }
    }
    if fields.next().is_some() || frames <= stored {
        return Err(invalid("invalid CHD track length or trailing fields"));
    }
    Ok(Track {
        number,
        kind,
        start_lba: lba + pregap,
        sectors: frames - stored,
        pregap,
        stored_pregap: stored != 0,
        file_start: file_frame + stored,
    })
}

fn count(text: &str) -> io::Result<u32> {
    text.parse()
        .ok()
        .filter(|&n| n <= MAX_FRAMES)
        .ok_or_else(|| invalid("invalid CHD frame count"))
}

pub(super) fn check_map<R: Read + Seek>(image: &Chd<R>, size: u64) -> io::Result<()> {
    for entry in image.map().iter() {
        let (offset, length) = match entry {
            // A zero v5 block index is an explicitly encoded sparse hunk,
            // not a request to read from offset zero or recover an I/O error.
            MapEntry::V5Uncompressed(block) if block.block_offset() == 0 => continue,
            MapEntry::V5Uncompressed(block) => (block.block_offset(), block.block_size()),
            MapEntry::V5Compressed(block) => match block.hunk_type()? {
                CompressionTypeV5::CompressionParent => {
                    return Err(invalid("CHD references parent"));
                }
                CompressionTypeV5::CompressionSelf => {
                    // chd-rs follows references recursively. Only direct copies
                    // are supported; never let a cycle reach the decoder.
                    let target = image.map().get_entry(block.block_offset() as usize);
                    if let Some(MapEntry::V5Compressed(other)) = target
                        && !matches!(other.hunk_type()?, CompressionTypeV5::CompressionSelf)
                    {
                        continue;
                    }
                    return Err(invalid("invalid or chained CHD hunk reference"));
                }
                _ => (block.block_offset(), block.block_size()),
            },
            MapEntry::LegacyEntry(_) => return Err(invalid("expected v5 CHD map")),
        };
        if offset < HEADER_SIZE || length == 0 || length > image.header().hunk_size() {
            return Err(invalid("invalid CHD hunk extent"));
        }
        if offset + u64::from(length) > size {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
    Ok(())
}
