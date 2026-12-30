//! Synthetic, file-backed SDK load boundary: no BIOS or game data.
use native_retroflux_psx::media::{DiscImage, SECTOR_BYTES, SectorType};
use retroflux_sdk::PathContent;
use std::{fs, io, path::Path};

fn content(path: &Path) -> PathContent {
    let file = fs::File::open(path).unwrap();
    let size = file.metadata().unwrap().len();
    PathContent {
        file,
        size,
        source: path.to_owned(),
    }
}

fn data() -> Vec<u8> {
    let mut bytes = vec![0; SECTOR_BYTES * 2];
    for (i, sector) in bytes.chunks_mut(SECTOR_BYTES).enumerate() {
        sector[1..11].fill(0xff);
        sector[15] = 2;
        sector[24] = i as u8 + 4;
    }
    bytes
}

#[test]
fn raw_bin_uses_original_descriptor() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("one.BIN");
    let mut bytes = data();
    fs::write(&path, &bytes)?;
    let mut disc = DiscImage::from_content(content(&path))?;
    assert_eq!(disc.lead_out_lba(), 2);
    assert_eq!(disc.tracks()[0].kind, SectorType::Mode2Raw);
    assert_eq!(disc.read_sector(1)?.bytes[24], 5);
    assert_eq!(disc.read_sector(0)?.absolute_frame, 150);
    assert!(disc.read_sector(2).is_err());
    bytes.pop();
    fs::write(&path, &bytes)?;
    assert_eq!(
        disc.read_sector(1).unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
    assert!(DiscImage::from_content(content(&path)).is_err());
    bytes.push(0);
    bytes[15] = 1;
    fs::write(&path, bytes)?;
    assert!(DiscImage::from_content(content(&path)).is_err());
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod cue {
    use super::*;

    const SHEET: &str = "\u{feff}REM synthetic\r\nfile \"disc one.BIN\" binary\r\n  TRACK 01 MODE2/2352\n  INDEX 01 00:00:00\n  TRACK 02 AUDIO\n  INDEX 00 00:00:02\n  INDEX 01 00:00:03\nFILE more.bin BINARY\n  TRACK 03 AUDIO\n  PREGAP 00:02:00\n  INDEX 01 00:00:00\n";

    #[test]
    fn mixed_files_reset_offsets_without_swapping_audio_or_materializing_gaps() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("game.CUE");
        let other = dir.path().join("more.bin");
        let mut bytes = data();
        bytes.extend([1; SECTOR_BYTES]);
        bytes.extend([0x12, 0x34].repeat(SECTOR_BYTES / 2));
        fs::write(dir.path().join("disc one.BIN"), &bytes)?;
        fs::write(&other, [7; SECTOR_BYTES])?;
        fs::write(&path, SHEET)?;
        let mut disc = DiscImage::from_content(content(&path))?;
        let id = disc.identity();
        assert_eq!(DiscImage::from_content(content(&path))?.identity(), id);
        assert_eq!(disc.tracks().len(), 3);
        assert_eq!(disc.tracks()[0].sectors, 2);
        assert_eq!(disc.read_sector(1)?.bytes[24], 5);
        let gap = disc.read_sector(2)?;
        assert_eq!((gap.track, gap.index, gap.bytes[0]), (2, 0, 1));
        let audio = disc.read_sector(3)?;
        assert_eq!(audio.kind, SectorType::Audio);
        assert_eq!(&audio.bytes[..2], &[0x12, 0x34]);
        assert_eq!(
            disc.read_sector(4).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(disc.tracks()[2].start_lba, 154);
        assert_eq!(disc.lead_out_lba(), 155);
        fs::rename(&other, dir.path().join("old.bin"))?;
        fs::write(&other, [9; SECTOR_BYTES])?;
        assert_eq!(disc.read_sector(154)?.bytes[0], 7);
        let mut replaced = DiscImage::from_content(content(&path))?;
        assert_ne!(replaced.identity(), id);
        assert_eq!(replaced.read_sector(154)?.bytes[0], 9);
        Ok(())
    }

    #[test]
    fn a_sheet_reads_only_the_ends_of_its_music() -> io::Result<()> {
        use std::os::unix::fs::FileExt;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("game.cue");
        let sheet = "FILE data.bin BINARY\nTRACK 01 MODE2/2352\nINDEX 01 00:00:00\nFILE music.bin BINARY\nTRACK 02 AUDIO\nINDEX 01 00:00:00";
        fs::write(&path, sheet)?;
        fs::write(dir.path().join("data.bin"), data())?;
        let music = fs::File::create(dir.path().join("music.bin"))?;
        let size = 4000 * SECTOR_BYTES as u64;
        music.set_len(size)?;
        let id = || DiscImage::from_content(content(&path)).map(|disc| disc.identity());
        let original = id()?;
        // Not read, so a disc with many tracks starts quickly.
        music.write_all_at(&[1], size / 2)?;
        assert_eq!(id()?, original);
        for at in [0, size - 1] {
            music.write_all_at(&[1], at)?;
            assert_ne!(id()?, original, "changed at {at}");
            music.write_all_at(&[0], at)?;
        }
        Ok(())
    }

    #[test]
    fn sheet_cannot_disguise_cooked_or_audio_bytes_as_mode_two_data() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("disc.cue");
        fs::write(
            &path,
            "FILE test.bin BINARY\nTRACK 01 MODE2/2352\nINDEX 01 00:00:00",
        )?;
        fs::write(dir.path().join("test.bin"), [0; SECTOR_BYTES])?;
        assert!(DiscImage::from_content(content(&path)).is_err());
        Ok(())
    }

    #[test]
    fn unsafe_missing_or_special_siblings_never_resolve() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("sub");
        fs::create_dir(&root)?;
        let path = root.join("test.cue");
        let outside = dir.path().join("outside.bin");
        fs::write(&outside, data())?;
        std::os::unix::fs::symlink(&outside, root.join("link.bin"))?;
        fs::create_dir(root.join("directory.bin"))?;
        for name in [
            outside.to_str().unwrap(),
            "../outside.bin",
            "..\\outside.bin",
            "C:outside.bin",
            "x\0.bin",
            "link.bin",
            "directory.bin",
            "missing.bin",
            "outside.iso",
        ] {
            fs::write(
                &path,
                format!("FILE \"{name}\" BINARY\nTRACK 01 MODE2/2352\nINDEX 01 00:00:00"),
            )?;
            let error = DiscImage::from_content(content(&path))
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains("CUE") && !error.contains(name), "{error}");
        }
        Ok(())
    }

    #[test]
    fn rejects_non_psx_layouts_even_if_the_sheet_is_valid() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("disc.cue");
        fs::write(dir.path().join("track.bin"), data())?;
        let sheet = "FILE track.bin BINARY\nTRACK 01 MODE2/2352\nINDEX 01 00:00:00";
        for unsupported in [
            sheet.replace("BINARY", "MOTOROLA"),
            sheet.replace("MODE2/2352", "AUDIO"),
            sheet.replace("MODE2/2352", "MODE1/2352"),
            sheet.replace("INDEX", "FLAGS PRE\nINDEX"),
            sheet.replace("INDEX", "PREGAP 00:00:01\nINDEX"),
            format!("{sheet}\nINDEX 02 00:00:01"),
        ] {
            fs::write(&path, &unsupported)?;
            assert!(
                DiscImage::from_content(content(&path)).is_err(),
                "{unsupported}"
            );
        }
        Ok(())
    }

    #[test]
    fn malformed_or_changed_sheets_and_partial_files_fail_closed() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("disc.cue");
        let bin = dir.path().join("test.bin");
        fs::write(&bin, data())?;
        let head = "FILE test.bin BINARY\nTRACK 01 MODE2/2352\n";
        for tail in [
            "",
            "INDEX 01 00:60:00",
            "INDEX 01 00:00:75",
            "INDEX 01 00:00:01",
            "INDEX 01 00:00:00\nINDEX 01 00:00:00",
            "INDEX 01 00:00:00\nTRACK 03 AUDIO\nINDEX 01 00:00:01",
            "INDEX 01 00:00:00\nTRACK 02 AUDIO\nINDEX 01 00:00:02",
            "INDEX 01 00:00:00\nTRACK 02 AUDIO\nINDEX 00 00:00:01\nINDEX 01 00:00:00",
            "INDEX 01 00:00:00\nPOSTGAP 00:02:00",
        ] {
            fs::write(&path, format!("{head}{tail}"))?;
            assert!(DiscImage::from_content(content(&path)).is_err(), "{tail}");
        }
        fs::write(&path, format!("{head}INDEX 01 00:00:00"))?;
        let mut changed = content(&path);
        changed.size += 1;
        assert!(DiscImage::from_content(changed).is_err());
        fs::write(&bin, [0; SECTOR_BYTES - 1])?;
        assert!(DiscImage::from_content(content(&path)).is_err());
        fs::write(&path, vec![b' '; 128 * 1024 + 1])?;
        assert!(DiscImage::from_content(content(&path)).is_err());
        Ok(())
    }
}
