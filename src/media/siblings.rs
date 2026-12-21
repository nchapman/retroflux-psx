// SPDX-License-Identifier: GPL-2.0-or-later
//! The SDK provides only a handle. Anchor lookups to the verified CUE or
//! M3U directory, never the working directory or a path supplied by the host.
use super::{invalid, io};
use retroflux_sdk::PathContent;
use rustix::fs::{self, AtFlags, Mode, OFlags};
use std::fs::File;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};

const MAX_TEXT: u64 = 128 * 1024;

#[cfg(target_os = "macos")]
pub(super) fn path(file: &File) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    Ok(std::ffi::OsString::from_vec(fs::getpath(file)?.into_bytes()).into())
}

#[cfg(target_os = "linux")]
pub(super) fn path(file: &File) -> io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn regular(stat: &fs::Stat) -> bool {
    fs::FileType::from_raw_mode(stat.st_mode).is_file() && stat.st_nlink == 1
}

fn verify(entry: &fs::Stat, file: &File) -> io::Result<()> {
    let opened = fs::fstat(file)?;
    if !regular(entry)
        || !regular(&opened)
        || (entry.st_dev, entry.st_ino) != (opened.st_dev, opened.st_ino)
    {
        return Err(invalid("expected an unchanged regular file without links"));
    }
    Ok(())
}

fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW
}

pub(super) fn directory(sheet: &File, path: &Path) -> io::Result<File> {
    let parent = path
        .parent()
        .filter(|p| p.is_absolute())
        .ok_or_else(|| invalid("missing absolute CUE/M3U directory"))?;
    let name = path
        .file_name()
        .ok_or_else(|| invalid("missing CUE/M3U filename"))?;
    let dir = File::from(fs::open(parent, directory_flags(), Mode::empty())?);
    let entry = fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    verify(&entry, sheet)?;
    Ok(dir)
}

// NOFOLLOW protects only the final component of each openat call. Keep the
// containing directory pinned as well, so a CUE never has to rediscover it.
pub(super) fn open_relative(root: &File, path: &str) -> io::Result<(File, File)> {
    let mut parts = path.split('/');
    if parts.clone().any(|part| matches!(part, "" | "." | "..")) {
        return Err(invalid(
            "M3U paths cannot contain empty, . or .. components",
        ));
    }
    let name = parts
        .next_back()
        .ok_or_else(|| invalid("missing disc name"))?;
    let mut dir = root.try_clone()?;
    for part in parts {
        dir = File::from(fs::openat(&dir, part, directory_flags(), Mode::empty())?);
    }
    let file = open(&dir, name)?;
    Ok((dir, file))
}

pub(super) fn open(dir: &File, name: &str) -> io::Result<File> {
    if name.contains('/') || matches!(name, "" | "." | "..") {
        return Err(invalid("expected a plain filename"));
    }
    let stat = fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if !regular(&stat) {
        return Err(invalid("expected a regular file without links"));
    }
    let flags =
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY;
    let file = File::from(fs::openat(dir, name, flags, Mode::empty())?);
    verify(&stat, &file)?;
    Ok(file)
}

pub(super) fn verified_text(content: PathContent, kind: &str) -> io::Result<String> {
    let (text, id) = text(content.file, kind)?;
    if text.len() as u64 != content.size || id != content.content_id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{kind} changed during load"),
        ));
    }
    Ok(text)
}

pub(super) fn text(mut file: File, kind: &str) -> io::Result<(String, [u8; 32])> {
    let size = file.metadata()?.len();
    if size > MAX_TEXT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{kind} exceeds 128 KiB"),
        ));
    }
    file.rewind()?;
    let mut bytes = vec![0; size as usize];
    file.read_exact(&mut bytes)?;
    if file.metadata()?.len() != size {
        return Err(invalid("CUE/M3U length changed during load"));
    }
    let mut hash = blake3::Hasher::new();
    hash.update(&[1]).update(&bytes);
    let text = String::from_utf8(bytes).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("save the {kind} as UTF-8"),
        )
    })?;
    Ok((text, *hash.finalize().as_bytes()))
}
