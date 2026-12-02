//! The two OS calls `std` lacks on macOS: a write barrier (`fcntl(F_BARRIERFSYNC)`) and a plain `fsync` (`std`'s
//! `sync_all` and `sync_data` are both `F_FULLFSYNC` there), of a file or a directory. The only `unsafe` in this crate.
//!
//! On macOS `File::sync_all` is `F_FULLFSYNC`: the drive empties its whole write cache to the medium before it
//! answers, some 5 to 20 ms, whatever was written. `F_BARRIERFSYNC` pushes the file's data to the drive and puts a
//! barrier behind it: everything written later reaches the medium after it, but nothing waits for the medium.
//! A plain `fsync` hands the data to the drive and neither orders it nor waits: on an external USB disk a barrier
//! costs as much as a full flush (15 ms), a plain `fsync` 0.2 ms. The puller builds each hashed file it fetches apart
//! with a plain `fsync` and places it after one full flush on its drive that covers every such file (`lazy.rs`,
//! `pull.rs`), and each file it builds in a round, and each stream of an unhashed version, behind a barrier. A commit
//! batch syncs each directory it changed with a plain `fsync` and makes one full flush per drive after them, before its
//! records are committed: a round touching 50 directories flushes once, not 50 times.
//! Elsewhere `fsync` is the full flush, the barrier and the plain one alike.
#![allow(unsafe_code)]

use std::fs::File;
use std::io;

/// `F_BARRIERFSYNC` (`<sys/fcntl.h>`).
#[cfg(target_os = "macos")]
const F_BARRIERFSYNC: libc::c_int = 85;

/// The file's data reaches the drive before anything written after this call.
#[cfg(target_os = "macos")]
pub(crate) fn barrier(f: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: `fcntl` with F_BARRIERFSYNC takes no third argument and only reads the descriptor, which `f`
    // keeps open for the call.
    let r = unsafe { libc::fcntl(f.as_raw_fd(), F_BARRIERFSYNC) };
    if r == -1 {
        // A filesystem without barriers (some network or FAT volumes): the full flush does it.
        return f.sync_all();
    }
    Ok(())
}

/// Elsewhere `fsync` gives the ordering (and more).
#[cfg(not(target_os = "macos"))]
pub(crate) fn barrier(f: &File) -> io::Result<()> {
    f.sync_all()
}

/// The file's data handed to the drive: on the medium, and ordered before later writes, only from the next full flush.
#[cfg(target_os = "macos")]
pub(crate) fn unordered(f: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: `fsync` only reads the descriptor, which `f` keeps open for the call.
    if unsafe { libc::fsync(f.as_raw_fd()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Elsewhere `fsync` is durable at once.
#[cfg(not(target_os = "macos"))]
pub(crate) fn unordered(f: &File) -> io::Result<()> {
    f.sync_all()
}

/// A directory's entries handed to the drive, as [`unordered`] hands a file's data: durable from the next full flush.
#[cfg(target_os = "macos")]
pub(crate) fn dir_unordered(dir: &std::path::Path) -> io::Result<()> {
    unordered(&File::open(dir)?)
}

/// Elsewhere the directory's own sync is durable at once (Linux `fsync`; Windows has nothing to flush).
#[cfg(not(target_os = "macos"))]
pub(crate) fn dir_unordered(dir: &std::path::Path) -> io::Result<()> {
    seedwell_platform::fs::sync_dir(dir)
}

/// macOS: a plain `fsync` and a barrier are durable only from the next full flush (`F_FULLFSYNC`).
#[cfg(target_os = "macos")]
pub(crate) const SYNCS_NEED_A_FULL_FLUSH: bool = true;

/// Elsewhere `fsync` is durable at once (Linux), or a directory has nothing to flush (Windows).
#[cfg(not(target_os = "macos"))]
pub(crate) const SYNCS_NEED_A_FULL_FLUSH: bool = false;
