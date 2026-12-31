// SPDX-License-Identifier: GPL-2.0-or-later
use super::*;
use retroflux_sdk::PathContent;
use std::fs;
use std::os::unix::fs::symlink;

fn content(path: &Path) -> io::Result<PathContent> {
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    Ok(PathContent {
        file,
        size,
        source: path.to_owned(),
    })
}

fn bin(marker: u8) -> [u8; SECTOR_BYTES] {
    let mut data = [0; SECTOR_BYTES];
    data[1..11].fill(0xff);
    data[15] = 2;
    data[24] = marker;
    data
}

const SHEET: &str = "FILE track.bin BINARY\nTRACK 01 MODE2/2352\nINDEX 01 00:00:00";

#[test]
fn padded_chd_and_split_cue_deliver_the_same_sectors() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let dir = root.path();
    let mut image = fixture(&[DATA, AUDIO], 3);
    let mut data = File::create(dir.join("track.bin"))?;
    let mut audio = File::create(dir.join("audio.bin"))?;
    for (i, frame) in image[HUNK..]
        .as_chunks_mut::<{ FRAME_BYTES as usize }>()
        .0
        .iter_mut()
        .enumerate()
    {
        if i < 5 {
            frame[..SECTOR_BYTES].copy_from_slice(&bin(i as u8));
            data.write_all(&frame[..SECTOR_BYTES])?;
        } else if i >= 8 {
            // Physical frames 5..8 are padding. Audio starts with a stored INDEX 00.
            audio.write_all(&[0xab, i as u8, 0xef, 0xcd])?;
            audio.write_all(&[0; SECTOR_BYTES - 4])?;
        }
    }
    fs::write(dir.join("disc.chd"), image)?;
    fs::write(
        dir.join("disc.cue"),
        format!(
            "{SHEET}\nFILE audio.bin BINARY\nTRACK 02 AUDIO\nINDEX 00 00:00:00\nINDEX 01 00:00:01"
        ),
    )?;
    let list = dir.join("set.m3u");
    fs::write(&list, "disc.chd\ndisc.cue")?;
    let mut set = open_set(content(&list)?)?;
    assert_eq!(set[0].tracks(), set[1].tracks());
    for lba in [8, 5, 4, 6, 0, 1, 2, 3, 7] {
        assert_eq!(set[0].read_sector(lba)?, set[1].read_sector(lba)?);
    }
    audio.set_len(SECTOR_BYTES as u64)?;
    assert_eq!(
        set[1].read_sector(6).unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
    assert_eq!(set[0].read_sector(5)?, set[1].read_sector(5)?);
    Ok(())
}

#[test]
fn mixed_set_preserves_order_handles_and_single_disc_identities() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let sub = root.path().join("_hidden/multi-disc");
    fs::create_dir_all(&sub)?;
    let list = root.path().join("game.M3U");
    let chd = sub.join("Title (Disc 1).chd");
    let cue = sub.join("two.CUE");
    let raw = root.path().join("track.bin");
    fs::write(&chd, fixture(&[DATA], 2))?;
    fs::write(&cue, SHEET)?;
    fs::write(sub.join("track.bin"), bin(2))?;
    fs::write(&raw, bin(3))?;
    fs::write(
        &list,
        "\u{feff}#EXTM3U\r\n\r\n/_hidden/multi-disc/Title (Disc 1).chd\r\n  # disc two\n_hidden/multi-disc/two.CUE\ntrack.bin",
    )?;
    let mut set = open_set(content(&list)?)?;
    assert_eq!(set.len(), 3);
    for (disc, path) in set.iter().zip([&chd, &cue, &raw]) {
        let single = open_set(content(path)?)?;
        assert_eq!(single.len(), 1);
        assert_eq!(disc.path.as_ref(), Some(path));
        assert_eq!(disc.path, single[0].path);
        assert_eq!(disc.identity(), single[0].identity());
        assert_eq!(disc.tracks(), single[0].tracks());
    }
    fs::rename(&raw, root.path().join("old.bin"))?;
    fs::write(&raw, bin(9))?;
    assert_eq!(set[0].read_sector(4)?.bytes[0], 4);
    assert_eq!(set[1].read_sector(0)?.bytes[24], 2);
    assert_eq!(set[2].read_sector(0)?.bytes[24], 3);
    Ok(())
}

#[test]
fn only_a_verified_m3u_can_name_discs() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("track.bin"), bin(1))?;
    for name in ["broken.cue", "notes.txt", "fake.chd", "fake.bin"] {
        let path = root.path().join(name);
        fs::write(&path, "# not a disc\ntrack.bin\n")?;
        assert!(open_set(content(&path)?).is_err(), "{name}");
        // Source metadata never grants permission to open companions.
        let mut descriptor = content(&path)?;
        descriptor.source = root.path().join("set.m3u");
        assert!(open_set(descriptor).is_err(), "{name}");
    }
    let list = root.path().join("set.m3u");
    fs::write(&list, "track.bin")?;
    assert_eq!(open_set(content(&list)?)?.len(), 1);
    let mut bad = content(&list)?;
    bad.size += 1;
    assert!(open_set(bad).is_err());
    fs::hard_link(&list, root.path().join("link.m3u"))?;
    assert!(open_set(content(&list)?).is_err());
    Ok(())
}

#[test]
fn rejects_empty_malformed_oversize_or_recursive_lists() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let list = root.path().join("set.m3u");
    fs::write(root.path().join("a.bin"), bin(1))?;
    fs::write(root.path().join("nested.M3U"), "a.bin")?;
    fs::write(root.path().join("bad.iso"), bin(1))?;
    fs::write(&list, "a.bin\n".repeat(8))?;
    assert_eq!(open_set(content(&list)?)?.len(), 8);
    for text in [
        "",
        "#EXTM3U\n  # only comments\n",
        "a.bin\nset.m3u",
        "nested.M3U",
        "bad.iso",
        "a.bin\nmissing.bin",
        "#embedded\0NUL\na.bin",
        &"a.bin\n".repeat(9),
        &format!("#{}\na.bin", "x".repeat(128 * 1024)),
    ] {
        fs::write(&list, text)?;
        assert!(open_set(content(&list)?).is_err());
    }
    fs::write(&list, b"#\xff\na.bin")?;
    assert!(open_set(content(&list)?).is_err());
    Ok(())
}

#[test]
fn paths_cannot_escape_or_follow_links_even_through_cue_tracks() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("set");
    fs::create_dir_all(root.join("sub"))?;
    let outside = dir.path().join("outside.bin");
    fs::write(&outside, bin(1))?;
    fs::write(root.join("safe.bin"), bin(2))?;
    fs::write(root.join("sub/game.cue"), SHEET)?;
    symlink(&outside, root.join("sub/track.bin"))?;
    symlink(dir.path(), root.join("sub/link"))?;
    fs::write(root.join("sub/good.bin"), bin(4))?;
    symlink("sub", root.join("alias"))?;
    fs::write(dir.path().join("other.bin"), bin(3))?;
    fs::hard_link(dir.path().join("other.bin"), root.join("hard.bin"))?;
    fs::create_dir(root.join("directory.bin"))?;
    let list = root.join("set.m3u");
    for entry in [
        outside.to_str().unwrap(),
        "../outside.bin",
        "/../outside.bin",
        "sub/../safe.bin",
        "sub/link/outside.bin",
        "sub/track.bin",
        "sub/game.cue",
        "alias/good.bin",
        "hard.bin",
        "directory.bin",
        "//safe.bin",
        r"..\outside.bin",
        "C:/outside.bin",
        "safe\0.bin",
    ] {
        fs::write(&list, format!("safe.bin\n{entry}"))?;
        let error = open_set(content(&list)?).err().unwrap().to_string();
        assert!(error.contains("M3U") && !error.contains(entry), "{error}");
    }
    Ok(())
}

#[test]
fn special_files_are_rejected_before_opening() -> io::Result<()> {
    // Keep the path short enough for sockaddr_un even with a long TMPDIR.
    let root = tempfile::tempdir_in("/tmp")?;
    let _socket = std::os::unix::net::UnixListener::bind(root.path().join("socket.bin"))?;
    let list = root.path().join("set.m3u");
    fs::write(&list, "socket.bin")?;
    let error = open_set(content(&list)?).err().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("regular file"));
    Ok(())
}

#[test]
fn sector_zero_must_decode_even_on_a_later_disc() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let disc = root.path().join("bad.chd");
    let list = root.path().join("set.m3u");
    let mut bytes = compressed_fixture();
    bytes[530] ^= 1;
    fs::write(&disc, bytes)?;
    fs::write(root.path().join("first.bin"), bin(1))?;
    fs::write(&list, "first.bin\nbad.chd")?;
    assert!(DiscImage::from_content(content(&disc)?).is_ok());
    for path in [&disc, &list] {
        let error = open_set(content(path)?).err().unwrap().to_string();
        assert!(error.contains("sector 0"), "{error}");
    }
    Ok(())
}

#[test]
fn state_keys_match_the_original_media_backend() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let chd = dir.path().join("disc.chd");
    let cue = dir.path().join("disc.cue");
    let raw = dir.path().join("track.bin");
    fs::write(&chd, fixture(&[DATA, AUDIO], 3))?;
    fs::write(&raw, bin(7))?;
    fs::write(
        &cue,
        format!(
            "\u{feff}{SHEET}\r\nFILE music.bin BINARY\r\nTRACK 02 AUDIO\r\nINDEX 01 00:00:00\r\n"
        ),
    )?;
    fs::write(dir.path().join("music.bin"), [42; SECTOR_BYTES * 60])?;
    // Captured with the pre-migration backend at 0b4f5dd6.
    let expected = [
        "7fa2355d68835c5971e47889f076a1d2357d2b30843dc6b72209b0936c1bcd2e",
        "686be6a580df1df611b3bfa6f4b290ac8e8d323d8938ebd0811945cfb74b90be",
        "c90cd15e1ade9fa51074fa6b8aae99fde98d45a186aa40f9ced460ccd323955f",
    ];
    for (path, key) in [chd, raw, cue].into_iter().zip(expected) {
        let id = DiscImage::from_content(content(&path)?)?.identity();
        assert_eq!(blake3::Hash::from_bytes(id).to_hex().as_str(), key);
    }
    Ok(())
}
