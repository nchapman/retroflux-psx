// SPDX-License-Identifier: GPL-2.0-or-later
//! Detect a playlist by extension before choosing a verified descriptor or
//! a self-contained image. CHD/BIN loads do not require a resolvable path.
use std::fs::File;
use std::io;
use std::path::PathBuf;

#[cfg(target_os = "macos")]
pub(super) fn path(file: &File) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    Ok(std::ffi::OsString::from_vec(rustix::fs::getpath(file)?.into_bytes()).into())
}

#[cfg(target_os = "linux")]
pub(super) fn path(file: &File) -> io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
}
