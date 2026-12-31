use super::*;
use std::io::{Cursor, Write};

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod playlist;

const FRAME_BYTES: u32 = retroflux_disc::FRAME_BYTES as u32;
const HUNK: usize = FRAME_BYTES as usize * 4;
const DATA: &str = "TRACK:1 TYPE:MODE2_RAW SUBTYPE:NONE FRAMES:5";
const AUDIO: &str =
    "TRACK:2 TYPE:AUDIO SUBTYPE:NONE FRAMES:4 PREGAP:1 PGTYPE:VAUDIO PGSUB:NONE POSTGAP:0";

fn fixture(tracks: &[&str], hunks: usize) -> Vec<u8> {
    let mut bytes = vec![0; HUNK * (hunks + 1)];
    let mut header = Cursor::new(&mut bytes[..]);
    header.write_all(b"MComprHD").unwrap();
    header.write_all(&124u32.to_be_bytes()).unwrap();
    header.write_all(&5u32.to_be_bytes()).unwrap();
    header.set_position(32);
    header
        .write_all(&((hunks * HUNK) as u64).to_be_bytes())
        .unwrap();
    header.write_all(&124u64.to_be_bytes()).unwrap();
    let metadata = (124 + hunks as u64 * 4).max(256);
    header.write_all(&metadata.to_be_bytes()).unwrap();
    header.write_all(&(HUNK as u32).to_be_bytes()).unwrap();
    header.write_all(&FRAME_BYTES.to_be_bytes()).unwrap();
    header.set_position(124);
    for hunk in 1..=hunks {
        header.write_all(&(hunk as u32).to_be_bytes()).unwrap();
    }
    for (i, text) in tracks.iter().enumerate() {
        let pos = metadata + i as u64 * 512;
        header.set_position(pos);
        header
            .write_all(if text.contains("PREGAP") {
                b"CHT2"
            } else {
                b"CHTR"
            })
            .unwrap();
        header
            .write_all(&(text.len() as u32 + 1).to_be_bytes())
            .unwrap();
        let next = if i + 1 == tracks.len() { 0 } else { pos + 512 };
        header.write_all(&next.to_be_bytes()).unwrap();
        header.write_all(text.as_bytes()).unwrap();
    }
    for (i, frame) in bytes[HUNK..]
        .as_chunks_mut::<{ FRAME_BYTES as usize }>()
        .0
        .iter_mut()
        .enumerate()
    {
        frame[..4].copy_from_slice(&[i as u8, 0xab, 0xcd, 0xef]);
        frame[SECTOR_BYTES..].fill(0xff);
    }
    bytes
}

#[test]
fn separates_hunks_padding_and_stored_audio_pregaps() {
    let mut disc = ChdDisc::from_reader(Cursor::new(fixture(&[DATA, AUDIO], 3))).unwrap();
    assert_eq!(disc.tracks()[0].start_lba, 0);
    assert_eq!(disc.tracks()[1].start_lba, 6);
    assert_eq!(disc.lead_out_lba(), 9);
    for lba in [3, 4, 0, 4, 3] {
        let sector = disc.read_sector(lba).unwrap();
        assert_eq!(sector.kind, SectorType::Mode2Raw);
        assert_eq!(sector.absolute_frame, lba + 150);
        assert_eq!(sector.bytes[..4], [lba as u8, 0xab, 0xcd, 0xef]);
        assert_eq!(sector.bytes[SECTOR_BYTES - 1], 0);
    }
    for lba in 5..9 {
        let sector = disc.read_sector(lba).unwrap();
        assert_eq!(sector.kind, SectorType::Audio);
        assert_eq!((sector.track, sector.index), (2, u8::from(lba != 5)));
        assert_eq!(sector.bytes[..4], [0xab, lba as u8 + 3, 0xef, 0xcd]);
    }
    assert_eq!(
        disc.read_sector(9).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn virtual_pregaps_take_disc_time_but_no_storage() {
    let gap = AUDIO.replace("VAUDIO", "AUDIO");
    let mut disc = ChdDisc::from_reader(Cursor::new(fixture(&[DATA, &gap], 3))).unwrap();
    assert_eq!(disc.lead_out_lba(), 10);
    assert_eq!(
        disc.read_sector(5).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(disc.read_sector(6).unwrap().bytes[1], 8);
}

// As chdman wrote it into version 4 files, for example.
#[test]
fn a_gap_of_nothing_may_name_subchannels() {
    let track = format!("{DATA} PREGAP:0 PGTYPE:MODE1 PGSUB:RW POSTGAP:0");
    let disc = ChdDisc::from_reader(Cursor::new(fixture(&[&track], 2))).unwrap();
    assert_eq!(disc.lead_out_lba(), 5);
}

#[test]
fn invalid_tracks_and_unbounded_geometry_are_rejected() {
    for bad in [
        AUDIO.replace("TRACK:2", "TRACK:3"),
        AUDIO.replace("TRACK:2", "TRACK:1"),
        AUDIO.replace("PREGAP:1", "PREGAP:4"),
        AUDIO.replace("TYPE:AUDIO", "TYPE:MODE1"),
        AUDIO.replace("FRAMES:4", "FRAMES:4294967295"),
        AUDIO.replace("SUBTYPE:NONE", "SUBTYPE:BAD"),
        AUDIO.replace("POSTGAP:0", "POSTGAP:1"),
        AUDIO.replace("PGSUB:NONE", "PGSUB:RW"),
        AUDIO.replace("PGTYPE:VAUDIO", "PGTYPE:VMODE2"),
    ] {
        assert!(
            ChdDisc::from_reader(Cursor::new(fixture(&[DATA, &bad], 3))).is_err(),
            "{bad}"
        );
    }
    for (offset, value) in [
        (32, 255),
        (56, 255),
        (63, 0),
        (104, 1),
        (257, 0),
        (262, 255),
        (270, 1),
    ] {
        let mut bytes = fixture(&[DATA], 2);
        bytes[offset] = value;
        assert!(
            ChdDisc::from_reader(Cursor::new(bytes)).is_err(),
            "offset {offset}"
        );
    }
    assert!(ChdDisc::from_reader(Cursor::new(fixture(&[DATA], 3))).is_err());
}

#[test]
fn reject_oversize_before_reading_container_bytes() {
    struct Oversize;
    impl Seek for Oversize {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            Ok(if pos == SeekFrom::End(0) { u64::MAX } else { 0 })
        }
    }
    impl Read for Oversize {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("oversize container reached the reader")
        }
    }
    assert!(ChdDisc::from_reader(Oversize).is_err());
}

#[test]
fn sparse_hunks_are_not_reads_from_the_file_header() {
    let mut bytes = fixture(&[DATA], 2);
    bytes[128..132].fill(0);
    bytes.truncate(2 * HUNK);
    let mut disc = ChdDisc::from_reader(Cursor::new(bytes)).unwrap();
    assert_eq!(disc.read_sector(3).unwrap().bytes[0], 3);
    assert_eq!(disc.read_sector(4).unwrap().bytes, [0; SECTOR_BYTES]);
}

#[test]
fn missing_tracks_and_oversize_compressed_maps_fail_before_decoding() {
    let mut bytes = fixture(&[DATA], 2);
    bytes[48..56].fill(0);
    assert!(ChdDisc::from_reader(Cursor::new(&bytes)).is_err());
    bytes[48..56].copy_from_slice(&256u64.to_be_bytes());
    bytes[16..20].copy_from_slice(b"cdzl");
    bytes[124..128].fill(255);
    assert!(ChdDisc::from_reader(Cursor::new(&bytes)).is_err());
}

#[test]
fn short_reads_never_publish_a_partial_or_stale_hunk() {
    let mut bytes = fixture(&[DATA], 2);
    bytes.pop();
    assert!(ChdDisc::from_reader(Cursor::new(&bytes)).is_err());
    bytes.push(0);
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&bytes).unwrap();
    let mut disc = ChdDisc::from_reader(file.try_clone().unwrap()).unwrap();
    // Truncate before the first read so even speculative reads see the EOF.
    file.set_len((2 * HUNK + 100) as u64).unwrap();
    let first = disc.read_sector(0).unwrap();
    // The shared decoder reports a truncated hunk as invalid image data.
    assert_eq!(
        disc.read_sector(4).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(disc.read_sector(0).unwrap(), first);
}

#[test]
fn reading_ahead_changes_neither_sectors_nor_errors() {
    let track = DATA.replace("FRAMES:5", "FRAMES:24");
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&fixture(&[&track], 6)).unwrap();
    let mut disc = ChdDisc::from_reader(file.try_clone().unwrap()).unwrap();
    // In order, back, over a hunk that was decoded ahead, and on from there.
    for lba in (0..13).chain(2..9).chain([17, 18, 3]).chain(4..12) {
        let sector = disc.read_sector(lba).unwrap();
        assert_eq!(sector.bytes[..2], [lba as u8, 0xab]);
    }
    // Mount afresh before truncating so no cache can mask the missing data.
    drop(disc);
    let mut disc = ChdDisc::from_reader(file.try_clone().unwrap()).unwrap();
    file.set_len((5 * HUNK) as u64).unwrap();
    disc.read_sector(8).unwrap();
    for lba in 12..16 {
        assert_eq!(disc.read_sector(lba).unwrap().bytes[0], lba as u8);
    }
    for _ in 0..2 {
        let error = disc.read_sector(16).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
    assert_eq!(disc.read_sector(12).unwrap().bytes[0], 12);
}

fn compressed_fixture() -> Vec<u8> {
    let mut bytes = fixture(&[&DATA.replace("FRAMES:5", "FRAMES:4")], 1);
    bytes[16..20].copy_from_slice(b"cdzl");
    // Single-entry Huffman map: 16 four-bit codes, codec zero, 37 bytes
    // starting at 512. CRC16s cover the expanded map and decoded hunk.
    bytes[124..145].copy_from_slice(&[
        0, 0, 0, 5, 0, 0, 0, 0, 2, 0, 67, 37, 8, 0, 0, 0, 20, 208, 37, 245, 187,
    ]);
    bytes.truncate(512);
    // Raw DEFLATE streams of 4 * 2352 'Z' bytes and 4 * 96 zero bytes.
    bytes.extend_from_slice(&[
        0, 0, 27, 237, 193, 49, 1, 0, 0, 0, 194, 160, 158, 235, 31, 196, 24, 62, 64, 1, 0, 0, 0, 0,
        0, 0, 0, 0, 124, 12, 99, 96, 24, 5, 3, 9, 0,
    ]);
    bytes
}

#[test]
fn cd_zlib_map_and_hunk_checksums_are_verified() {
    let mut bytes = compressed_fixture();
    let mut disc = ChdDisc::from_reader(Cursor::new(bytes.clone())).unwrap();
    assert_eq!(disc.read_sector(3).unwrap().bytes, [b'Z'; SECTOR_BYTES]);
    bytes[530] ^= 1;
    let mut bad = ChdDisc::from_reader(Cursor::new(bytes.clone())).unwrap();
    assert!(bad.read_sector(0).is_err());
    bytes[134] ^= 1;
    assert!(ChdDisc::from_reader(Cursor::new(&bytes)).is_err());
}

#[test]
fn path_and_reader_identify_all_bytes_even_past_the_last_hunk() -> io::Result<()> {
    let mut bytes = fixture(&[DATA], 2);
    let reader = ChdDisc::from_reader(Cursor::new(bytes.clone()))?;
    bytes.push(1);
    let longer = ChdDisc::from_reader(Cursor::new(bytes.clone()))?;
    assert_ne!(reader.identity(), longer.identity());
    bytes.pop();
    let path = std::env::temp_dir().join(format!("psx-media-{}.chd", std::process::id()));
    let mut file = File::create_new(&path)?;
    file.write_all(&bytes)?;
    let mut first = ChdDisc::open(&path)?;
    assert_eq!(first.identity(), reader.identity());
    let sector = first.read_sector(4)?;
    let mut native = reader;
    assert_eq!(native.read_sector(4)?, sector);
    drop(first);
    file.set_len(256 * 1024 * 1024 + 1)?;
    drop(file);
    let reopened = ChdDisc::open(&path);
    std::fs::remove_file(&path)?;
    let mut reopened = reopened?;
    assert_eq!(reopened.byte_len(), 256 * 1024 * 1024 + 1);
    assert_ne!(reopened.identity(), native.identity());
    assert_eq!(reopened.read_sector(4)?, sector);
    Ok(())
}

#[cfg(feature = "profile")]
#[test]
fn profile_counts_successful_reads_and_cache_fills() {
    use crate::profile::{Counter, take};

    let _ = take();
    let mut disc = ChdDisc::from_reader(Cursor::new(fixture(&[DATA, AUDIO], 3))).unwrap();
    for lba in [0, 1, 4, 0] {
        disc.read_sector(lba).unwrap();
    }
    assert!(disc.read_sector(disc.lead_out_lba()).is_err());
    let counts = take();
    assert_eq!(counts[Counter::MediaSectorsRead as usize].1, 4);
    assert_eq!(counts[Counter::MediaHunksDecoded as usize].1, 3);
}

#[test]
fn sdk_mount_keeps_chd_identity_and_drive_layout() -> io::Result<()> {
    use crate::cd::Disc;
    let bytes = fixture(&[DATA, AUDIO], 3);
    let [file, other] = [tempfile::tempfile()?, tempfile::tempfile()?];
    for mut file in [&file, &other] {
        file.write_all(&bytes)?;
    }
    let mut expected = ChdDisc::from_reader(other)?;
    let mut mounted = DiscImage::from_content(retroflux_sdk::PathContent {
        file,
        size: bytes.len() as u64,
        source: std::path::absolute("fixture.chd")?,
    })?;
    assert_eq!(mounted.identity(), expected.identity());
    assert_eq!(mounted.tracks(), expected.tracks());
    assert_eq!(mounted.lead_out_lba(), expected.lead_out_lba());
    for lba in 0..expected.lead_out_lba() {
        assert_eq!(
            Disc::read_sector(&mut mounted, lba)?,
            Disc::read_sector(&mut expected, lba)?
        );
    }
    Ok(())
}

/// A source that counts what is read from it.
struct Counted<R>(R, u64);

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let count = self.0.read(bytes)?;
        self.1 += count as u64;
        Ok(count)
    }
}

impl<R: Seek> Seek for Counted<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.0.seek(to)
    }
}

fn id(image: &[u8]) -> [u8; 32] {
    fingerprint(&mut Cursor::new(image), image.len() as u64, SAMPLES).unwrap()
}

#[test]
fn a_large_disc_is_told_from_others_without_reading_all_of_it() -> io::Result<()> {
    let mut image = vec![0; 100 << 20];
    let size = image.len() as u64;

    let mut source = Counted(Cursor::new(&image), 0);
    let original = fingerprint(&mut source, size, SAMPLES)?;

    assert!(source.1 <= 4 << 20, "read {} bytes", source.1);
    assert_eq!(source.stream_position()?, 0);
    assert_ne!(original, id(&image[1..]));
    let volume_name = 16 * SECTOR_BYTES + 24 + 40;
    let middle = (size - 65536) / u64::from(SAMPLES - 1) * 31;
    for at in [0, volume_name, middle as usize, image.len() - 1] {
        image[at] = 1;
        assert_ne!(original, id(&image), "changed at {at}");
        image[at] = 0;
    }
    assert_eq!(original, id(&image));
    Ok(())
}

#[test]
fn every_byte_of_a_small_disc_counts() {
    let mut image = vec![0; 4 << 20];
    let original = id(&image);
    for at in [123_456, image.len() - 1] {
        image[at] = 1;
        assert_ne!(original, id(&image));
        image[at] = 0;
    }
}

#[test]
fn an_image_that_changes_its_length_is_refused() {
    let image = vec![0; 40 << 20];
    for size in [1 << 20, 36 << 20, 50 << 20] {
        assert!(fingerprint(&mut Cursor::new(&image), size, SAMPLES).is_err());
        assert!(fingerprint(&mut Cursor::new(&image[..1000]), size, SAMPLES).is_err());
    }
}

#[test]
#[ignore = "release-mode sequential disc benchmark"]
fn time_sequential_chd_reads() -> io::Result<()> {
    const HUNKS: usize = 2048;
    let track = DATA.replace("FRAMES:5", &format!("FRAMES:{}", HUNKS * 4));
    let bytes = fixture(&[&track], HUNKS);
    let mut file = tempfile::tempfile()?;
    file.write_all(&bytes)?;
    let mut disc = ChdDisc::from_reader(file)?;
    for _ in 0..5 {
        let start = std::time::Instant::now();
        for lba in 0..disc.lead_out_lba() {
            let sector = std::hint::black_box(disc.read_sector(lba)?);
            assert_eq!(sector.bytes[0], lba as u8);
        }
        eprintln!("8192 sectors: {:?}", start.elapsed());
    }
    Ok(())
}

#[test]
fn only_a_recorded_first_pregap_occupies_lba_space() -> io::Result<()> {
    for (mode, start) in [("MODE2_RAW", 0), ("VMODE2_RAW", 2)] {
        let track = format!("{DATA} PREGAP:2 PGTYPE:{mode} PGSUB:NONE POSTGAP:0");
        let mut disc = ChdDisc::from_reader(Cursor::new(fixture(&[&track], 2)))?;
        assert_eq!(disc.tracks()[0].start_lba, start);
        assert_eq!(disc.lead_out_lba(), 5);
        assert_eq!(disc.read_sector(0)?.index, u8::from(start == 0));
        assert_eq!(disc.read_sector(start)?.bytes[0], start as u8);
    }
    Ok(())
}
