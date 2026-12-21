//! The SDK provides only a handle. Anchor lookups to the sheet's verified
//! directory, never the working directory or an untrusted path in the sheet.
use super::{invalid, io};
use rustix::fs::{self, AtFlags, Mode, OFlags};
use std::fs::File;
use std::path::PathBuf;

#[cfg(target_os = "macos")]
fn path(file: &File) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    Ok(std::ffi::OsString::from_vec(fs::getpath(file)?.into_bytes()).into())
}

#[cfg(target_os = "linux")]
fn path(file: &File) -> io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

pub(super) fn directory(sheet: &File) -> io::Result<File> {
    let path = path(sheet).map_err(|_| {
        invalid("cannot locate CUE directory from file handle; use a self-contained CHD")
    })?;
    if !path.is_absolute()
        || !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cue"))
    {
        return Err(invalid(
            "expected CHD v5 or a raw MODE2/2352 BIN with sector sync; select the local .cue for audio or multi-track images",
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| invalid("missing CUE directory"))?;
    let name = path
        .file_name()
        .ok_or_else(|| invalid("missing CUE filename"))?;
    let dir = File::from(fs::open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )?);
    let entry = fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    let original = fs::fstat(sheet)?;
    if (entry.st_dev, entry.st_ino) != (original.st_dev, original.st_ino) {
        return Err(invalid("CUE directory entry changed during load"));
    }
    Ok(dir)
}

pub(super) fn open(dir: &File, name: &str) -> io::Result<File> {
    let stat = fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if !fs::FileType::from_raw_mode(stat.st_mode).is_file() {
        return Err(invalid("not a regular BIN"));
    }
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = File::from(fs::openat(dir, name, flags, Mode::empty())?);
    let opened = fs::fstat(&file)?;
    if !fs::FileType::from_raw_mode(opened.st_mode).is_file()
        || (stat.st_dev, stat.st_ino) != (opened.st_dev, opened.st_ino)
    {
        return Err(invalid("BIN changed during load"));
    }
    Ok(file)
}
