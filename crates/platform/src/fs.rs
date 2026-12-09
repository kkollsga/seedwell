//! File operations whose system calls differ.

use std::fs::{File, Metadata};
use std::io;
use std::path::Path;

mod trash;
mod yielding;

pub use trash::{OtherVolume, TrashError, TrashPlace, Trashed, move_to_trash, system_trash, trash_check};
pub use yielding::{YieldingFile, on_read_without_oplock, open_yielding, test_while_reading};

/// Read exactly `buf.len()` bytes at `offset`, without using or moving a shared cursor on Unix.
///
/// On Windows the positioned read moves the file's cursor, so a file read this way must only ever
/// be read and written by offset (every caller in Seedwell does).
pub fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
    }
    #[cfg(windows)]
    {
        let (mut buf, mut offset) = (buf, offset);
        while !buf.is_empty() {
            match std::os::windows::fs::FileExt::seek_read(file, buf, offset) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "failed to fill whole buffer")),
                Ok(n) => {
                    buf = &mut buf[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// Read up to `buf.len()` bytes at `offset`; 0 means the end of the file.
pub fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_at(file, buf, offset)
    }
    #[cfg(windows)]
    {
        match std::os::windows::fs::FileExt::seek_read(file, buf, offset) {
            // Reading at or past the end is an error on Windows, 0 bytes on Unix.
            Err(e) if e.raw_os_error() == Some(windows_sys::Win32::Foundation::ERROR_HANDLE_EOF as i32) => Ok(0),
            r => r,
        }
    }
}

/// Write all of `buf` at `offset` (see [`read_exact_at`] about the cursor on Windows).
pub fn write_all_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::write_all_at(file, buf, offset)
    }
    #[cfg(windows)]
    {
        let (mut buf, mut offset) = (buf, offset);
        while !buf.is_empty() {
            match std::os::windows::fs::FileExt::seek_write(file, buf, offset) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "failed to write whole buffer")),
                Ok(n) => {
                    buf = &buf[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// An id of the volume (file system) `path` is on, equal for two paths exactly when a rename
/// between them can work. `path` must exist; [`Metadata`] is not enough on Windows.
pub fn volume_id(path: &Path) -> io::Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(std::fs::metadata(path)?.dev())
    }
    #[cfg(windows)]
    {
        Ok(u64::from(file_info(path)?.dwVolumeSerialNumber))
    }
}

/// The volume id from metadata already read, where the system keeps it there (Unix); `None` on
/// Windows, where [`volume_id`] has to open the path.
pub fn volume_id_of(meta: &Metadata) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(meta.dev())
    }
    #[cfg(windows)]
    {
        let _ = meta;
        None
    }
}

/// `GetFileInformationByHandle` of a file or folder (folders need backup semantics to open).
#[cfg(windows)]
fn file_info(path: &Path) -> io::Result<windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, GetFileInformationByHandle};
    let f = std::fs::OpenOptions::new().access_mode(0).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path)?;
    // SAFETY: an all-zero BY_HANDLE_FILE_INFORMATION is a valid value of this plain C struct.
    let mut info = unsafe { std::mem::zeroed() };
    // SAFETY: `f` is an open handle for the duration of the call and `info` is writable.
    if unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

/// Reserves `len` bytes for a freshly created (empty) file, then sets its length.
///
/// Uses `fcntl(F_PREALLOCATE)` (contiguous first, then any) on macOS and `posix_fallocate` on Linux
/// (a file system that cannot allocate ahead, such as some network or overlay mounts, gets a sparse
/// file instead); elsewhere only `set_len`.
pub fn preallocate(file: &File, len: u64) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        if len > 0 && len <= i64::MAX as u64 {
            let mut st = libc::fstore_t {
                fst_flags: libc::F_ALLOCATECONTIG,
                fst_posmode: libc::F_PEOFPOSMODE,
                fst_offset: 0,
                fst_length: len as libc::off_t,
                fst_bytesalloc: 0,
            };
            let fd = file.as_raw_fd();
            // SAFETY: `fd` is a valid open descriptor owned by `file`; `st` is a fully initialised
            // fstore_t that outlives the call.
            let mut r = unsafe { libc::fcntl(fd, libc::F_PREALLOCATE, &mut st) };
            if r == -1 {
                st.fst_flags = libc::F_ALLOCATEALL;
                // SAFETY: as above.
                r = unsafe { libc::fcntl(fd, libc::F_PREALLOCATE, &mut st) };
            }
            if r == -1 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        if len > 0 && len <= i64::MAX as u64 {
            // SAFETY: `file` owns a valid open descriptor; the call takes no pointers.
            let r = unsafe { libc::posix_fallocate(file.as_raw_fd(), 0, len as libc::off_t) };
            // The call returns the error number itself. "Not supported" is not an error here: the
            // setting asked for a reservation where the file system can give one.
            match r {
                0 => {}
                libc::EOPNOTSUPP | libc::EINVAL | libc::ENOSYS => {}
                e => return Err(io::Error::from_raw_os_error(e)),
            }
        }
    }
    file.set_len(len)
}

/// Marks `file` as sparse on file systems that require an explicit opt-in (NTFS on Windows), so
/// writing a small boundary slice at a high offset does not allocate gigabytes of zeros. Best
/// effort: file systems without sparse support (FAT/exFAT) simply ignore it.
pub fn set_sparse(file: &File) {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::IO::DeviceIoControl;
        use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
        let mut returned: u32 = 0;
        // SAFETY: `file` owns a valid open file handle; `FSCTL_SET_SPARSE` takes no input or output
        // buffer when setting the sparse attribute, and `returned` is a valid out pointer.
        unsafe {
            DeviceIoControl(
                file.as_raw_handle() as HANDLE,
                FSCTL_SET_SPARSE,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = file;
    }
}

/// Bytes physically allocated on disk for `path` (counting sparse holes as 0 when the file system
/// reports allocated blocks/compressed size, falling back to logical length).
pub fn allocated_bytes(path: &Path) -> io::Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(path)?;
        Ok(m.blocks().saturating_mul(512))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{GetCompressedFileSizeW, INVALID_FILE_SIZE};
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let mut high: u32 = 0;
        // SAFETY: `wide` is a NUL-terminated UTF-16 path and `high` is a valid out pointer.
        let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
        if low == INVALID_FILE_SIZE {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(0) {
                return std::fs::symlink_metadata(path).map(|m| m.len());
            }
        }
        Ok((u64::from(high) << 32) | u64::from(low))
    }
}

/// Renames `from` to `to`, failing with `AlreadyExists` instead of replacing `to`.
///
/// macOS: `renamex_np(RENAME_EXCL)`, atomic. Filesystems without support (some exFAT/FAT/SMB
/// volumes answer `ENOTSUP`/`EINVAL`) fall back to "check, then rename", which is racy but is the
/// best those volumes offer. A cross-volume attempt fails with `EXDEV` so callers can copy instead.
/// Linux: `link` then `unlink`. Windows: `MoveFileExW` without the replace flag.
pub fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let cf = std::ffi::CString::new(from.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let ct = std::ffi::CString::new(to.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: both pointers are valid NUL-terminated strings that outlive the call;
        // RENAME_EXCL is a documented flag of renamex_np.
        let r = unsafe { libc::renamex_np(cf.as_ptr(), ct.as_ptr(), libc::RENAME_EXCL) };
        if r == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::ENOTSUP) | Some(libc::EINVAL) => rename_checked(from, to),
            _ => Err(e),
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // link(2) fails with EEXIST instead of replacing; then drop the old name.
        match std::fs::hard_link(from, to) {
            Ok(()) => std::fs::remove_file(from),
            Err(e) if e.raw_os_error() == Some(libc::EPERM) => rename_checked(from, to),
            Err(e) => Err(e),
        }
    }
    #[cfg(windows)]
    {
        // MoveFileExW without MOVEFILE_REPLACE_EXISTING fails with ERROR_ALREADY_EXISTS instead of
        // replacing; without MOVEFILE_COPY_ALLOWED a move to another volume fails (ERROR_NOT_SAME_DEVICE)
        // so callers can copy instead.
        use std::os::windows::ffi::OsStrExt;
        let wide = |p: &Path| p.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<u16>>();
        let (f, t) = (wide(from), wide(to));
        // SAFETY: both are NUL-terminated UTF-16 strings that outlive the call.
        if unsafe { windows_sys::Win32::Storage::FileSystem::MoveFileExW(f.as_ptr(), t.as_ptr(), 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(unix)]
fn rename_checked(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(to) {
        Ok(_) => Err(io::Error::from(io::ErrorKind::AlreadyExists)),
        Err(e) if is_not_found(&e) => std::fs::rename(from, to),
        Err(e) => Err(e),
    }
}

/// Turns the page cache off for `file` (`F_NOCACHE`): bulk copies must not evict the working set
/// that seeding needs. Best effort; a no-op off macOS.
pub fn set_nocache(file: &File) {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: `file` owns a valid descriptor; F_NOCACHE takes an int argument and no pointers.
        unsafe {
            libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = file;
}

/// Copy a file's metadata (extended attributes: Finder tags, comments, quarantine and so on; ACLs;
/// owner and mode where permitted) from `src` to `dst`, both open. Best effort in the parts the
/// caller may not own (a different owner cannot be set by an ordinary user), strict about the
/// rest: an error is returned only when nothing could be copied at all.
///
/// macOS: `fcopyfile(COPYFILE_METADATA)`, falling back to extended attributes and ACLs only when
/// the security part is refused. Linux: every extended attribute (POSIX ACLs are the
/// `system.posix_acl_*` ones). Windows: nothing yet (alternate data streams and ACLs stay behind).
pub fn copy_metadata(src: &File, dst: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        let (s, d) = (src.as_raw_fd(), dst.as_raw_fd());
        // SAFETY: both descriptors are open for the call; a null state is allowed.
        let rc = unsafe { libc::fcopyfile(s, d, std::ptr::null_mut(), libc::COPYFILE_METADATA) };
        if rc == 0 {
            return Ok(());
        }
        let first = io::Error::last_os_error();
        // SAFETY: as above.
        let rc = unsafe { libc::fcopyfile(s, d, std::ptr::null_mut(), libc::COPYFILE_XATTR | libc::COPYFILE_ACL) };
        if rc == 0 {
            return Ok(());
        }
        // SAFETY: as above.
        let rc = unsafe { libc::fcopyfile(s, d, std::ptr::null_mut(), libc::COPYFILE_XATTR) };
        if rc == 0 { Ok(()) } else { Err(first) }
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let (s, d) = (src.as_raw_fd(), dst.as_raw_fd());
        // SAFETY: valid descriptor; a null buffer with size 0 asks for the needed length.
        let need = unsafe { libc::flistxattr(s, std::ptr::null_mut(), 0) };
        if need <= 0 {
            return if need < 0 { Err(io::Error::last_os_error()) } else { Ok(()) };
        }
        let mut names = vec![0u8; need as usize];
        // SAFETY: `names` has `need` writable bytes.
        let got = unsafe { libc::flistxattr(s, names.as_mut_ptr().cast(), names.len()) };
        if got < 0 {
            return Err(io::Error::last_os_error());
        }
        names.truncate(got as usize);
        for name in names.split(|&b| b == 0).filter(|n| !n.is_empty()) {
            let mut cname = name.to_vec();
            cname.push(0);
            // SAFETY: `cname` is NUL-terminated.
            let len = unsafe { libc::fgetxattr(s, cname.as_ptr().cast(), std::ptr::null_mut(), 0) };
            if len < 0 {
                continue;
            }
            let mut val = vec![0u8; len as usize];
            // SAFETY: `val` has `len` writable bytes.
            let n = unsafe { libc::fgetxattr(s, cname.as_ptr().cast(), val.as_mut_ptr().cast(), val.len()) };
            if n < 0 {
                continue;
            }
            // SAFETY: `val` has `n` readable bytes.
            unsafe { libc::fsetxattr(d, cname.as_ptr().cast(), val.as_ptr().cast(), n as usize, 0) };
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (src, dst);
        Ok(())
    }
}

/// How many times [`copy_shared`] copies a file that changes while it is read before it gives up.
pub const COPY_TRIES: u32 = 4;

/// Copies the file `from` to `to` (made or replaced) as `std::fs::copy` does (the permissions; on macOS and Windows the
/// modification time too), while other programs may be writing `from` (a user's file): returns the bytes copied.
///
/// - **Never stands in a writer's way.** Windows' own copy (`CopyFileExW`, which `std::fs::copy` is) opens the source
///   without `FILE_SHARE_WRITE`, so another program's save during the copy fails with "being used by another process".
///   Here the source is opened sharing read, write and delete, and streamed to `to`; and as [`open_yielding`] opens
///   it, so a program that opens it sharing less than reading needs (PowerShell's `Set-Content`, .NET's
///   `FileShare.None`) is not refused either: the copy gives way and fails with [`io::ErrorKind::ResourceBusy`] for
///   now, `to` removed. On Unix nothing locks a file: `std::fs::copy` stays (on APFS a clone, sharing the blocks; on
///   Linux `copy_file_range`).
/// - **Never hands back a copy that overlapped a write**, which may hold old and new bytes mixed: the source's size,
///   modification and change times and file id are read before and after, and a copy during which they moved is made
///   again, [`COPY_TRIES`] times in all. Then it fails with [`io::ErrorKind::ResourceBusy`] ("changed while it was
///   copied"), `to` removed, and the caller takes the file later (the writer's close tells the host to offer it
///   again). A write within the same tick of the system's clock as the file's last change, of the same size, is not
///   seen: the host's notice of the writer's close is what catches that one.
///
/// Windows copies no alternate data streams (the Mark of the Web among them), which `CopyFileExW` did.
pub fn copy_shared(from: &Path, to: &Path) -> io::Result<u64> {
    for attempt in 0..COPY_TRIES {
        let before = copy_stamp(from)?;
        let n = match copy_once(from, to) {
            Ok(n) => n,
            Err(e) => {
                // Gave way to another program part way (Windows): no part of a copy is left behind.
                if e.kind() == io::ErrorKind::ResourceBusy {
                    let _ = std::fs::remove_file(to);
                }
                return Err(e);
            }
        };
        test_hook_fire(from, attempt);
        if copy_stamp(from)? == before {
            #[cfg(windows)]
            std::fs::set_permissions(to, std::fs::metadata(from)?.permissions())?;
            return Ok(n);
        }
    }
    let _ = std::fs::remove_file(to);
    Err(io::Error::new(io::ErrorKind::ResourceBusy, format!("{} changed while it was copied; try again", from.display())))
}

/// What tells [`copy_shared`] the source changed: its length and [`FileStamp`].
fn copy_stamp(path: &Path) -> io::Result<(u64, FileStamp)> {
    let meta = std::fs::metadata(path)?;
    Ok((meta.len(), file_stamp(path, &meta)?))
}

/// One copy of [`copy_shared`]'s; on Windows without the permissions yet (a read-only copy could not be made again).
fn copy_once(from: &Path, to: &Path) -> io::Result<u64> {
    #[cfg(unix)]
    {
        std::fs::copy(from, to)
    }
    #[cfg(windows)]
    {
        use std::io::Write as _;
        // Shares read, write and delete, and gives way to a program that shares less (`open_yielding`).
        let src = open_yielding(from)?;
        let modified = std::fs::metadata(from)?.modified();
        let mut dst = File::create(to)?;
        let mut buf = vec![0u8; 1 << 20];
        let mut n = 0u64;
        loop {
            let got = src.read_at(&mut buf, n)?;
            if got == 0 {
                break;
            }
            dst.write_all(&buf[..got])?;
            n += got as u64;
        }
        // As `CopyFileExW`: the copy keeps the source's last-write time.
        if let Ok(t) = modified {
            dst.set_modified(t)?;
        }
        Ok(n)
    }
}

type CopyHook = (std::path::PathBuf, Box<dyn FnMut(u32) + Send>);
static COPY_HOOKS: std::sync::Mutex<Vec<CopyHook>> = std::sync::Mutex::new(Vec::new());
static COPY_HOOKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// **Tests:** `hook(attempt)` runs in each [`copy_shared`] of `from`, after the bytes are copied and before the source is
/// looked at again (as a write landing during the copy); `None` takes `from`'s away. A hook must not copy.
#[doc(hidden)]
pub fn test_while_copying(from: &Path, hook: Option<Box<dyn FnMut(u32) + Send>>) {
    let mut hooks = COPY_HOOKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    hooks.retain(|(p, _)| p != from);
    hooks.extend(hook.map(|f| (from.to_path_buf(), f)));
    COPY_HOOKED.store(!hooks.is_empty(), std::sync::atomic::Ordering::SeqCst);
}

fn test_hook_fire(from: &Path, attempt: u32) {
    if !COPY_HOOKED.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let mut hooks = COPY_HOOKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, f)) = hooks.iter_mut().find(|(p, _)| p == from) {
        f(attempt);
    }
}

/// Whether entries can be created in and removed from folder `dir`. On Unix `access(W_OK)`, which
/// also reports a locked folder (`uchg`) and a read-only volume; on Windows the read-only attribute
/// of the folder and of its volume are not reliable signs, so only a missing folder says no.
pub fn dir_writable(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else { return false };
        // SAFETY: `c` is a valid NUL-terminated path for the duration of the call.
        unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
    }
    #[cfg(windows)]
    {
        dir.is_dir()
    }
}

/// Which pool of free space `path` (which must exist) draws on: two folders with the same pool share the bytes
/// [`available_space`] reports, so what one fills the other loses. On the Mac the volumes of one APFS container share
/// its space while each has its own device id: their pool is the container (the synthesized disk `diskN` that every
/// one of its volumes, `diskNsM`, and their snapshots, `diskNsMsK`, are mounted from). Everywhere else, and for other
/// file systems, the pool is the volume ([`volume_id`]). The ids of the two kinds never collide.
pub fn space_pool(path: &Path) -> io::Result<u64> {
    #[cfg(target_os = "macos")]
    {
        if let Some(container) = apfs_container(path)? {
            return Ok((1u64 << 40) | container);
        }
    }
    volume_id(path)
}

/// The number of the APFS container `path` lives in (`None`: not APFS).
#[cfg(target_os = "macos")]
fn apfs_container(path: &Path) -> io::Result<Option<u64>> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: `st` is plain-old-data that statfs fully initialises on success; `c` is a valid NUL-terminated string
    // that outlives the call.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: as above; the pointer is to a live, writable statfs.
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let text = |b: &[libc::c_char]| -> String {
        let bytes: Vec<u8> = b.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    if text(&st.f_fstypename) != "apfs" {
        return Ok(None);
    }
    Ok(apfs_container_of(&text(&st.f_mntfromname)))
}

/// `/dev/disk3s5` (a volume), `/dev/disk3s1s1` (its snapshot) -> 3. `None` for anything else.
#[cfg(any(target_os = "macos", test))]
fn apfs_container_of(from: &str) -> Option<u64> {
    let rest = from.strip_prefix("/dev/disk")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() || !rest[digits.len()..].starts_with('s') {
        return None;
    }
    digits.parse().ok()
}

/// Bytes available to an unprivileged writer on the volume holding `path`, which must exist.
pub fn available_space(path: &Path) -> io::Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: `st` is plain-old-data that statvfs fully initialises on success; `c` is a valid
        // NUL-terminated string that outlives the call.
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: as above; the pointer is to a live, writable statvfs.
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        #[allow(clippy::unnecessary_cast)]
        Ok((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let w: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut free = 0u64;
        // SAFETY: `w` is NUL-terminated; `free` is writable; the other two outputs may be null.
        let ok = unsafe { windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(w.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(free)
    }
}

/// The Unix permission bits of a file, `None` where the system has none (Windows).
pub fn unix_mode(meta: &Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(meta.mode())
    }
    #[cfg(windows)]
    {
        let _ = meta;
        None
    }
}

/// Create the file with these Unix permission bits (ignored where there are none).
pub fn set_create_mode(opts: &mut std::fs::OpenOptions, mode: u32) -> &mut std::fs::OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode)
    }
    #[cfg(windows)]
    {
        let _ = mode;
        opts
    }
}

/// Whether a file carries a lock flag that stops it from being renamed or removed (Finder's
/// "Locked" is `uchg` on macOS). No such flags elsewhere: `false`.
pub fn is_locked(meta: &Metadata) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt as _;
        const LOCKED: u32 = libc::UF_IMMUTABLE | libc::UF_APPEND | libc::SF_IMMUTABLE | libc::SF_APPEND;
        meta.st_flags() & LOCKED != 0
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = meta;
        false
    }
}

/// The words after a locked file's name in the message about it: macOS's lock flag is set in
/// Finder; on Windows a file is "locked" when another program has it open.
pub const LOCKED_WORDS: &str =
    if cfg!(windows) { "is open in another program" } else { "is locked (Finder \u{203a} Get Info \u{203a} Locked)" };

/// Whether `e` means another program holds the file so that it cannot be renamed, removed or opened
/// now: on Windows a sharing or lock violation (ERROR_SHARING_VIOLATION 32, ERROR_LOCK_VIOLATION 33);
/// never elsewhere (a file held open can be renamed there).
pub fn is_in_use(e: &io::Error) -> bool {
    cfg!(windows) && matches!(e.raw_os_error(), Some(32 | 33))
}

/// Whether `e` means the file is busy for now and the same call may work a moment later: another program holds it
/// ([`is_in_use`]: on Windows ERROR_SHARING_VIOLATION 32, ERROR_LOCK_VIOLATION 33, which std leaves uncategorized),
/// or [`io::ErrorKind::ResourceBusy`] (a file [`copy_shared`] saw change during every copy; `EBUSY`; Windows'
/// ERROR_BUSY). Anything else (missing, denied, a full disk) does not go away by trying again.
pub fn is_busy(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::ResourceBusy || is_in_use(e)
}

/// Whether another program holds the file at `path` so that it cannot be renamed or removed now
/// (Windows: open without letting others delete it). Opens the file once to ask, with delete access
/// and no data access; nothing is read or changed. Always `false` elsewhere.
pub fn held_by_another_program(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // DELETE access, and every share mode: the only question is whether another opener refuses deletes.
        const DELETE: u32 = 0x0001_0000;
        std::fs::OpenOptions::new().access_mode(DELETE).share_mode(7).open(path).is_err_and(|e| is_in_use(&e))
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// A path's bytes as stored in Seedwell's own files: the bytes themselves on Unix, UTF-8 (WTF-8
/// for the rare unpaired surrogate) on Windows. [`path_from_bytes`] reads them back.
pub fn path_bytes(p: &Path) -> &[u8] {
    p.as_os_str().as_encoded_bytes()
}

/// A path from bytes written by [`path_bytes`]. `None` for bytes that cannot be a path here (on
/// Windows: not UTF-8), so a damaged file is refused instead of read wrongly.
pub fn path_from_bytes(b: &[u8]) -> Option<std::path::PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(std::ffi::OsStr::from_bytes(b).into())
    }
    #[cfg(windows)]
    {
        std::str::from_utf8(b).ok().map(std::path::PathBuf::from)
    }
}

/// A time as Unix seconds and nanoseconds, the way `stat` gives a modification time (seconds may
/// be negative before 1970; nanoseconds are always 0..1e9).
pub fn unix_time(t: std::time::SystemTime) -> (i64, u32) {
    match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            let (s, n) = (d.as_secs() as i64, d.subsec_nanos());
            if n == 0 { (-s, 0) } else { (-s - 1, 1_000_000_000 - n) }
        }
    }
}

/// What Folder Sync compares to tell an edited or moved file from an untouched one, beyond
/// [`Metadata`]: times in nanoseconds since 1970, the file's id on its volume, the owner's
/// executable bit and whether the data lives elsewhere (a cloud placeholder).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStamp {
    /// Last change of the content.
    pub mtime_ns: i64,
    /// Last change of the content or the metadata (`st_ctime`; NTFS's ChangeTime).
    pub ctime_ns: i64,
    /// Inode number; NTFS file index. Stays with the file through renames.
    pub file_id: u64,
    /// The owner's executable bit; always `false` where files have none (Windows).
    pub exec: bool,
    /// The data is not on this disk (iCloud / File Provider placeholder, OneDrive file on demand).
    pub dataless: bool,
}

/// The [`FileStamp`] of the file at `path`, whose `symlink_metadata` is `meta` (links are not
/// followed). On Unix everything comes from `meta`; Windows has to open the file for its id and
/// change time.
pub fn file_stamp(path: &Path, meta: &Metadata) -> io::Result<FileStamp> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = path;
        let ns = |s: i64, n: i64| s.saturating_mul(1_000_000_000).saturating_add(n);
        #[cfg(target_os = "macos")]
        let dataless = {
            use std::os::darwin::fs::MetadataExt as _;
            /// `SF_DATALESS` in `st_flags`.
            const SF_DATALESS: u32 = 0x4000_0000;
            meta.st_flags() & SF_DATALESS != 0
        };
        #[cfg(not(target_os = "macos"))]
        let dataless = false;
        Ok(FileStamp {
            mtime_ns: ns(meta.mtime(), meta.mtime_nsec()),
            ctime_ns: ns(meta.ctime(), meta.ctime_nsec()),
            file_id: meta.ino(),
            exec: meta.mode() & 0o100 != 0,
            dataless,
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_BASIC_INFO,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FileBasicInfo, GetFileInformationByHandle,
            GetFileInformationByHandleEx,
        };
        let f = std::fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let h = f.as_raw_handle();
        // SAFETY: plain C structs, all-zero is valid; `h` is open for both calls and the sizes match.
        let (id, basic) = unsafe {
            let mut id = std::mem::zeroed();
            if GetFileInformationByHandle(h, &mut id) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut basic: FILE_BASIC_INFO = std::mem::zeroed();
            if GetFileInformationByHandleEx(h, FileBasicInfo, (&raw mut basic).cast(), size_of::<FILE_BASIC_INFO>() as u32) == 0 {
                return Err(io::Error::last_os_error());
            }
            (id, basic)
        };
        let id: windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION = id;
        // 100 ns ticks since 1601 to ns since 1970.
        let ns = |t: i64| (t - 116_444_736_000_000_000).saturating_mul(100);
        let attrs = meta.file_attributes();
        Ok(FileStamp {
            mtime_ns: ns(basic.LastWriteTime),
            ctime_ns: ns(basic.ChangeTime),
            file_id: (u64::from(id.nFileIndexHigh) << 32) | u64::from(id.nFileIndexLow),
            exec: false,
            dataless: attrs & (FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS) != 0,
        })
    }
}

/// When the file at `path` (with metadata `meta`) last changed in content or metadata, a rename
/// into its folder included: `st_ctime`; NTFS's ChangeTime. `None` when the system cannot say.
pub fn change_time(path: &Path, meta: &Metadata) -> Option<std::time::SystemTime> {
    let ns = file_stamp(path, meta).ok()?.ctime_ns;
    let d = std::time::Duration::from_nanos(ns.unsigned_abs());
    if ns >= 0 { std::time::UNIX_EPOCH.checked_add(d) } else { std::time::UNIX_EPOCH.checked_sub(d) }
}

/// Set or clear the executable bits (owner, group, other alike). Where files have none (Windows)
/// nothing changes and it is not an error: the folder then reports that it does not keep them.
pub fn set_exec(path: &Path, exec: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = std::fs::symlink_metadata(path)?.mode() & 0o7777;
        let mode = if exec { mode | 0o111 } else { mode & !0o111 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(windows)]
    {
        let _ = (path, exec);
        Ok(())
    }
}

/// Make a symbolic link at `link` pointing to `target`, written with `/` as on the wire (§3.3).
/// Windows needs to know whether the target is a folder (resolved from the link's folder) and the
/// right to make links (Developer Mode or an administrator); without it this fails with
/// [`io::ErrorKind::Unsupported`] and [`SYMLINK_UNSUPPORTED`], and the caller reports the path.
pub fn symlink(target: &str, link: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        // ERROR_PRIVILEGE_NOT_HELD
        const NO_PRIVILEGE: i32 = 1314;
        let native = target.replace('/', "\\");
        let resolved = link.parent().map_or_else(|| Path::new(&native).to_path_buf(), |d| d.join(&native));
        let made = if resolved.is_dir() {
            std::os::windows::fs::symlink_dir(&native, link)
        } else {
            std::os::windows::fs::symlink_file(&native, link)
        };
        match made {
            Err(e) if e.raw_os_error() == Some(NO_PRIVILEGE) => Err(io::Error::new(io::ErrorKind::Unsupported, SYMLINK_UNSUPPORTED)),
            r => r,
        }
    }
}

/// Why [`symlink`] could not make a link: the system does not let this user make them.
pub const SYMLINK_UNSUPPORTED: &str =
    "symbolic links need Developer Mode on Windows (Settings > System > For developers); this link is not synced";

/// The target of the symbolic link at `link`, with `/` as on the wire; an error for a target that
/// is not UTF-8.
pub fn read_link(link: &Path) -> io::Result<String> {
    let t = std::fs::read_link(link)?.into_os_string().into_string().map_err(|raw| {
        io::Error::new(io::ErrorKind::InvalidData, format!("link target {raw:?} is not UTF-8"))
    })?;
    #[cfg(windows)]
    let t = t.replace('\\', "/");
    Ok(t)
}

/// Make the entries of folder `dir` durable (a new or renamed name survives a power cut). Unix
/// syncs the folder itself; NTFS journals its metadata, and Windows cannot flush a folder: nothing.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        // `sync_all` is F_FULLFSYNC on macOS: a full flush.
        File::open(dir)?.sync_all()
    }
    #[cfg(windows)]
    {
        // Nothing to flush, but a folder that is not there is the same error as on Unix.
        std::fs::metadata(dir).map(|_| ())
    }
}

/// Set the modification time of the file or folder at `path` (links are followed). Windows needs a
/// handle with write-attribute access for it, and backup semantics to open a folder.
pub fn set_modified(path: &Path, t: std::time::SystemTime) -> io::Result<()> {
    #[cfg(unix)]
    let f = File::open(path)?;
    #[cfg(windows)]
    let f = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES};
        std::fs::OpenOptions::new().access_mode(FILE_WRITE_ATTRIBUTES).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path)?
    };
    f.set_modified(t)
}

/// Marks a file as one that came from another computer, so the system asks before it runs or opens it as code: on
/// macOS the quarantine attribute (`com.apple.quarantine`, Gatekeeper's check, "downloaded by Seedwell"), on Windows
/// the Mark of the Web (a `Zone.Identifier` stream, Internet zone, which SmartScreen and Office read). Other systems
/// have no such mark: nothing is done. A volume that keeps no extended attributes or streams (FAT, some network
/// shares) fails with the system's error; callers treat that as best effort.
pub fn mark_downloaded(path: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        // flags (0x0081: downloaded, from an app) ; time (hex) ; agent ; event id (none)
        let value = format!("0081;{secs:08x};Seedwell;");
        let p = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let name = c"com.apple.quarantine";
        // SAFETY: `p` and `name` are NUL-terminated strings and `value` a buffer of the given length, all alive
        // across the call; position 0 and options 0 are the documented values for a whole attribute on a file.
        let r = unsafe { libc::setxattr(p.as_ptr(), name.as_ptr(), value.as_ptr().cast(), value.len(), 0, 0) };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        std::fs::write(std::path::PathBuf::from(stream), b"[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=about:internet\r\n")
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = path;
        Ok(())
    }
}

/// Whether the file carries the mark [`mark_downloaded`] sets (always false where there is none).
pub fn is_marked_downloaded(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let Ok(p) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
        // SAFETY: `p` and the name are NUL-terminated and alive across the call; a null buffer of size 0 only asks
        // for the attribute's length.
        unsafe { libc::getxattr(p.as_ptr(), c"com.apple.quarantine".as_ptr(), std::ptr::null_mut(), 0, 0, 0) >= 0 }
    }
    #[cfg(windows)]
    {
        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        std::fs::metadata(std::path::PathBuf::from(stream)).is_ok()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = path;
        false
    }
}

/// Flush the file at `path` to the drive (`File::sync_all`). Windows flushes only a handle with
/// write access, so there the file is opened for writing (never created or truncated); a read-only
/// file (a copy keeps the original's attribute) cannot be opened so and is left to the system's own
/// flush rather than failing.
pub fn sync_file(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    let f = File::open(path)?;
    #[cfg(windows)]
    let f = match std::fs::OpenOptions::new().write(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && std::fs::metadata(path)?.permissions().readonly() => return Ok(()),
        Err(e) => return Err(e),
    };
    f.sync_all()
}

/// `name` as a name this system can give a file or folder of its own choosing (a joined folder named
/// after its link): without control characters, `/` and `:` (Finder shows `:` as `/`), and on Windows
/// also without `\ * ? " < > |`, trailing dots and spaces, and with `_` after a reserved device name
/// (`CON`, `NUL`, `COM1`…). May be empty.
pub fn clean_name(name: &str) -> String {
    let bad = |c: char| c.is_control() || c == '/' || c == ':' || windows_bad_char(c);
    let n: String = name.chars().filter(|&c| !bad(c)).collect();
    #[cfg(windows)]
    {
        let n = n.trim_end_matches(['.', ' ']);
        if reserved_device_name(n) { format!("{n}_") } else { n.to_owned() }
    }
    #[cfg(not(windows))]
    n
}

/// Why this system cannot hold a file or folder named `name` (one component, as on the wire), or
/// `None`. Windows refuses `\ : * ? " < > |` and control characters, drops a trailing dot or space
/// without a word (the item would land under another name), and makes reserved device names
/// (`CON`, `NUL`, `COM1`…) that most programs cannot open, move or delete. Same rules as
/// [`clean_name`].
pub fn name_problem(name: &str) -> Option<&'static str> {
    #[cfg(windows)]
    {
        let bad = name.chars().any(|c| c.is_control() || windows_bad_char(c)) || name.ends_with(['.', ' ']) || reserved_device_name(name);
        bad.then_some(NAME_NOT_ALLOWED)
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        None
    }
}

/// Why [`name_problem`] refuses a name.
pub const NAME_NOT_ALLOWED: &str = "this name is not allowed on Windows; it is not synced";

/// A character Windows does not allow in a name (besides `/` and control characters); none elsewhere.
fn windows_bad_char(c: char) -> bool {
    cfg!(windows) && matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
}

/// `CON`, `PRN`, `AUX`, `NUL`, `COM1`-`COM9` or `LPT1`-`LPT9`, with or without an extension.
#[cfg(windows)]
fn reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.as_bytes()[3].is_ascii_digit() && stem.as_bytes()[3] != b'0')
}

/// Whether the volume of `dir` (an existing folder, best resolved: [`crate::dirs::real_path`]) finds a name in any case,
/// as APFS and HFS+ by default, NTFS and FAT do: `Movies` and `movies` are one folder there. Always on Windows.
/// Elsewhere the disk is asked, read-only and in a few stats: the deepest name of `dir` on its volume that has an ASCII
/// letter is looked up with its letters' case swapped, and the volume folds case when that finds the same folder (same
/// volume, same file id). `false` when no name has such a letter or `dir` cannot be read.
pub fn folds_case(dir: &Path) -> bool {
    #[cfg(windows)]
    {
        let _ = dir;
        true
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(top) = std::fs::metadata(dir) else { return false };
        for p in dir.ancestors() {
            let (Some(name), Some(parent)) = (p.file_name().and_then(|n| n.to_str()), p.parent()) else { break };
            let Ok(m) = std::fs::metadata(p) else { break };
            if m.dev() != top.dev() {
                break;
            }
            let swapped: String = name.chars().map(|c| if c.is_ascii_lowercase() { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() }).collect();
            if swapped != name {
                return std::fs::metadata(parent.join(&swapped)).is_ok_and(|o| o.dev() == m.dev() && o.ino() == m.ino());
            }
        }
        false
    }
}

/// The raw Windows errors of a network volume that cannot be reached now: a mapped drive that is
/// "Disconnected" (`net use`), a share whose server is off or gone, a connection that dropped.
/// Each one says the place is not reachable, never that a file in it was deleted.
const UNREACHABLE_VOLUME_CODES: [i32; 13] = [
    51,   // ERROR_REM_NOT_LIST: "Windows cannot find the network path" (the server is off)
    53,   // ERROR_BAD_NETPATH: the network path was not found
    55,   // ERROR_DEV_NOT_EXIST: the network resource or device is no longer available
    59,   // ERROR_UNEXP_NET_ERR: an unexpected network error
    64,   // ERROR_NETNAME_DELETED: the network name is no longer available (dropped mid-call)
    67,   // ERROR_BAD_NET_NAME: the network name (share) cannot be found
    1201, // ERROR_CONNECTION_UNAVAIL: not connected, but a remembered connection (a mapped drive)
    1203, // ERROR_NO_NET_OR_BAD_PATH: the network provider is not available
    1222, // ERROR_NO_NETWORK: the network is not present or not started
    1231, // ERROR_NETWORK_UNREACHABLE: the network location cannot be reached
    1232, // ERROR_HOST_UNREACHABLE: the server cannot be reached
    1326, // ERROR_LOGON_FAILURE: what a disconnected mapped drive answers an open with
    2250, // ERROR_NOT_CONNECTED: this network connection does not exist
];

/// Whether `e` means the volume a path is on cannot be reached now, as an unplugged disk: on Windows
/// the network errors of a mapped drive that is disconnected or a share whose server is off
/// (`UNREACHABLE_VOLUME_CODES`; such a drive answers opens with these, not with "not found"). Never
/// elsewhere: a network mount that is gone on macOS or Linux leaves its mount point empty or absent,
/// which already reads as not found.
///
/// Not part of [`is_not_found`] on purpose: callers that take "not found" for "deleted" (sync) must
/// never take a disconnected drive for deleted files. Callers that decide "the location's volume is
/// missing" (storage's `MissingRoot`) ask both.
pub fn is_unreachable_volume(e: &io::Error) -> bool {
    let Some(code) = e.raw_os_error() else { return false };
    (cfg!(windows) && UNREACHABLE_VOLUME_CODES.contains(&code)) || stands_in_as_unreachable(code)
}

/// The raw OS errors live [`TreatAsUnreachable`] guards count as unreachable volumes (one entry per guard).
#[cfg(feature = "testkit")]
static TEST_UNREACHABLE: std::sync::Mutex<Vec<i32>> = std::sync::Mutex::new(Vec::new());

fn stands_in_as_unreachable(code: i32) -> bool {
    #[cfg(feature = "testkit")]
    {
        code != 0 && TEST_UNREACHABLE.lock().is_ok_and(|v| v.contains(&code))
    }
    #[cfg(not(feature = "testkit"))]
    {
        let _ = code;
        false
    }
}

/// **Tests only** (the `testkit` feature, which only dev-dependencies turn on): while the guard lives, the raw OS
/// error `code` counts as an unreachable volume ([`is_unreachable_volume`]) on every system, so that a test can stand
/// in for a disconnected network drive with an error it can make on demand (a symbolic link loop's `ELOOP`). It is
/// process-wide while it lives, so pick a code the other tests of the process never meet.
#[cfg(feature = "testkit")]
#[must_use = "the stand-in ends when the guard is dropped"]
pub struct TreatAsUnreachable(i32);

#[cfg(feature = "testkit")]
impl TreatAsUnreachable {
    /// Starts counting `code` as an unreachable volume.
    pub fn new(code: i32) -> Self {
        TEST_UNREACHABLE.lock().unwrap_or_else(|p| p.into_inner()).push(code);
        Self(code)
    }
}

#[cfg(feature = "testkit")]
impl Drop for TreatAsUnreachable {
    fn drop(&mut self) {
        let mut v = TEST_UNREACHABLE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(i) = v.iter().position(|c| *c == self.0) {
            v.swap_remove(i);
        }
    }
}

/// "Not found" also when a path component is a file: both mean the path is not there.
pub fn is_not_found(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory)
}

/// **Tests (Windows):** the root of a drive letter nothing uses (`Z:\` down to `D:\`), for a place on a disk that is
/// not there. Not one that merely fails `exists()`: a remembered network drive that is disconnected (`net use` lists
/// it "Disconnected") is in `GetLogicalDrives`' mask and answers an open with its own error (1326, "The user name or
/// password is incorrect"), not "not found" (two tests failed on a PC with Y: and Z: mapped to a NAS that was off).
/// So the letter must be outside the mask and have no root directory (`GetDriveTypeW`: `DRIVE_NO_ROOT_DIR`).
#[cfg(windows)]
#[doc(hidden)]
pub fn unused_drive_root() -> Option<std::path::PathBuf> {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    const DRIVE_NO_ROOT_DIR: u32 = 1;
    let used = unsafe { GetLogicalDrives() };
    (b'D'..=b'Z').rev().find_map(|l| {
        let root = format!("{}:\\", l as char);
        let wide: Vec<u16> = root.encode_utf16().chain([0]).collect();
        let free = used & (1 << (l - b'A')) == 0 && unsafe { GetDriveTypeW(wide.as_ptr()) } == DRIVE_NO_ROOT_DIR;
        free.then(|| std::path::PathBuf::from(root))
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_downloaded_file_is_marked_where_the_system_has_a_mark() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("tool.sh");
        std::fs::write(&p, b"echo hi").unwrap();
        assert!(!super::is_marked_downloaded(&p));
        super::mark_downloaded(&p).unwrap();
        assert_eq!(super::is_marked_downloaded(&p), cfg!(any(target_os = "macos", windows)));
        assert_eq!(std::fs::read(&p).unwrap(), b"echo hi", "the file itself is unchanged");
    }

    use super::*;

    /// A guard that compares paths needs to know whether `Movies` and `movies` are one folder: fails when the answer
    /// disagrees with what the disk does with the other case (it would let a torrent's files be moved away on a Mac or
    /// a PC, or join two folders on a disk that keeps them apart).
    #[test]
    fn folds_case_says_what_the_disk_does_with_a_name_in_the_other_case() {
        let dir = tempfile::tempdir().unwrap();
        let real = crate::dirs::real_path(dir.path()).unwrap();
        let movies = real.join("Movies");
        std::fs::create_dir(&movies).unwrap();
        let same = std::fs::metadata(real.join("mOVIES")).is_ok();
        assert_eq!(folds_case(&movies), same || cfg!(windows), "{}", movies.display());
        // A name without letters looks further up, on the same volume.
        let digits = movies.join("2005");
        std::fs::create_dir(&digits).unwrap();
        assert_eq!(folds_case(&digits), folds_case(&movies));
    }

    #[test]
    fn positioned_reads_and_writes_meet() {
        let t = tempfile::tempdir().unwrap();
        let f = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(t.path().join("f")).unwrap();
        write_all_at(&f, b"world", 6).unwrap();
        write_all_at(&f, b"hello ", 0).unwrap();
        let mut buf = [0u8; 11];
        read_exact_at(&f, &mut buf, 0).unwrap();
        assert_eq!(&buf, b"hello world");
        let mut tail = [0u8; 8];
        assert_eq!(read_at(&f, &mut tail, 6).unwrap(), 5);
        assert_eq!(read_at(&f, &mut tail, 11).unwrap(), 0, "at the end: 0 bytes, not an error");
        assert_eq!(read_exact_at(&f, &mut tail, 6).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn a_folder_and_a_file_in_it_share_a_volume() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("f"), b"x").unwrap();
        assert_eq!(volume_id(t.path()).unwrap(), volume_id(&t.path().join("f")).unwrap());
        assert!(volume_id(&t.path().join("missing")).is_err());
    }

    /// Two folders that share free space must share a pool, or the space rule counts the same free bytes twice and
    /// lets two downloads fill one disk. A folder's pool is its own volume's, the same for a file in it.
    #[test]
    fn folders_that_share_free_space_share_a_pool() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("f"), b"x").unwrap();
        assert_eq!(space_pool(t.path()).unwrap(), space_pool(&t.path().join("f")).unwrap());
        assert_eq!(apfs_container_of("/dev/disk3s5"), Some(3));
        assert_eq!(apfs_container_of("/dev/disk12s1s1"), Some(12), "a snapshot of a volume");
        assert_eq!(apfs_container_of("/dev/disk4"), None, "a whole disk is not a volume of a container");
        assert_eq!(apfs_container_of("//user@server/share"), None);
    }

    /// The Mac's startup disk is one APFS container of several volumes (the data volume at `/`, the VM, Preboot and
    /// Update volumes), each with its own device id and all with one free space: keyed by device id they looked like
    /// separate disks. Fails when the pool is the device id.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_volumes_of_one_apfs_container_are_one_pool() {
        let root = Path::new("/");
        let other = ["/System/Volumes/VM", "/System/Volumes/Preboot", "/System/Volumes/Update"]
            .into_iter()
            .map(Path::new)
            .find(|p| volume_id(p).is_ok_and(|v| v != volume_id(root).unwrap()));
        let Some(other) = other else { return };
        assert_eq!(space_pool(root).unwrap(), space_pool(other).unwrap(), "{} and / are one pool of free space", other.display());
    }

    #[test]
    fn times_before_1970_count_down_with_positive_nanoseconds() {
        use std::time::{Duration, UNIX_EPOCH};
        // (Nanoseconds in steps of 100: Windows keeps SystemTime in 100 ns units.)
        assert_eq!(unix_time(UNIX_EPOCH + Duration::new(5, 700)), (5, 700));
        assert_eq!(unix_time(UNIX_EPOCH - Duration::new(5, 0)), (-5, 0));
        assert_eq!(unix_time(UNIX_EPOCH - Duration::new(4, 999_999_900)), (-5, 100));
    }

    #[test]
    fn a_file_and_its_folder_are_flushed_and_dated_by_path() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("f");
        std::fs::write(&f, b"x").unwrap();
        // Windows: a read-only handle cannot be flushed, nor a folder opened as a file.
        sync_file(&f).unwrap();
        sync_dir(t.path()).unwrap();
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        for p in [f.as_path(), t.path()] {
            set_modified(p, old).unwrap();
            assert_eq!(std::fs::metadata(p).unwrap().modified().unwrap(), old, "{}", p.display());
        }
        assert!(is_not_found(&sync_file(&t.path().join("missing")).unwrap_err()));
        assert_eq!(std::fs::read(&f).unwrap(), b"x", "never truncated");
    }

    #[test]
    fn a_cleaned_name_is_one_this_system_can_hold() {
        assert_eq!(clean_name("Notes"), "Notes");
        assert_eq!(clean_name("a/b:c\u{7}"), "abc");
        if cfg!(windows) {
            assert_eq!(clean_name(r#"a\b*?"<>|c. ."#), "abc");
            assert_eq!(clean_name("con"), "con_");
            assert_eq!(clean_name("COM1.txt"), "COM1.txt_");
            assert_eq!(clean_name("COM0"), "COM0");
            assert_eq!(clean_name("Console"), "Console");
        } else {
            assert_eq!(clean_name(r#"a\b*?"<>|c. ."#), r#"a\b*?"<>|c. ."#);
        }
    }

    /// The failure: a copy that overlapped a write (old and new bytes mixed) is handed back as the file's content.
    #[test]
    fn a_copy_that_overlapped_a_write_is_made_again() {
        let t = tempfile::tempdir().unwrap();
        let (from, to) = (t.path().join("doc.txt"), t.path().join("copy"));
        std::fs::write(&from, b"before").unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (s, f) = (seen.clone(), from.clone());
        let hook = move |attempt| {
            s.lock().unwrap().push(attempt);
            if attempt == 0 {
                std::fs::write(&f, b"after, and longer").unwrap();
            }
        };
        test_while_copying(&from, Some(Box::new(hook)));
        let n = copy_shared(&from, &to);
        test_while_copying(&from, None);
        assert_eq!(n.unwrap(), 17);
        assert_eq!(std::fs::read(&to).unwrap(), b"after, and longer", "the copy is the file as it is now");
        assert_eq!(*seen.lock().unwrap(), [0, 1], "copied again once");
    }

    /// The failure: a source that changes during every copy is handed back anyway, or its partial copy left behind.
    #[test]
    fn a_source_that_keeps_changing_is_refused_for_now() {
        let t = tempfile::tempdir().unwrap();
        let (from, to) = (t.path().join("log.txt"), t.path().join("copy"));
        std::fs::write(&from, b"x").unwrap();
        let f = from.clone();
        test_while_copying(&from, Some(Box::new(move |attempt| std::fs::write(&f, vec![b'y'; attempt as usize + 2]).unwrap())));
        let e = copy_shared(&from, &to).unwrap_err();
        test_while_copying(&from, None);
        assert_eq!(e.kind(), io::ErrorKind::ResourceBusy, "{e}");
        assert!(!to.exists(), "no torn copy is left");
    }

    /// The failure: a file busy for now (another program holds it, or it changed during every copy) is told apart from
    /// a lasting error by its words or not at all, so a host either gives up on a save that a moment later would work
    /// or tries every error again. Windows' sharing and lock violations reach std as uncategorized raw errors 32 and 33:
    /// they count only there (32 is EPIPE on Unix).
    #[test]
    fn busy_is_only_a_file_held_or_changing_now() {
        assert!(is_busy(&io::Error::new(io::ErrorKind::ResourceBusy, "changed while it was copied")));
        for lasting in [io::ErrorKind::NotFound, io::ErrorKind::PermissionDenied, io::ErrorKind::StorageFull, io::ErrorKind::Other] {
            assert!(!is_busy(&io::Error::from(lasting)), "{lasting:?}");
        }
        assert_eq!(is_busy(&io::Error::from_raw_os_error(32)), cfg!(windows), "a sharing violation");
        assert_eq!(is_busy(&io::Error::from_raw_os_error(33)), cfg!(windows), "a lock violation");
        #[cfg(unix)]
        assert!(is_busy(&io::Error::from_raw_os_error(libc::EBUSY)));

        // Changed during every copy.
        let t = tempfile::tempdir().unwrap();
        let (from, to) = (t.path().join("log.txt"), t.path().join("copy"));
        std::fs::write(&from, b"x").unwrap();
        let f = from.clone();
        test_while_copying(&from, Some(Box::new(move |attempt| std::fs::write(&f, vec![b'y'; attempt as usize + 2]).unwrap())));
        let e = copy_shared(&from, &to).unwrap_err();
        test_while_copying(&from, None);
        assert!(is_busy(&e), "{e}");

        // Another program holds it with no sharing (Windows): opening it is a sharing violation, busy.
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            let held = std::fs::OpenOptions::new().read(true).write(true).share_mode(0).open(&from).unwrap();
            let e = File::open(&from).unwrap_err();
            assert!(is_busy(&e), "{e} ({:?})", e.raw_os_error());
            drop(held);
            assert!(File::open(&from).is_ok());
        }
    }

    /// The failure: a download whose folder is on a mapped network drive that is disconnected (`net use`:
    /// "Disconnected", the NAS off) fails with a raw I/O error ("The user name or password is incorrect.", 1326)
    /// instead of waiting for the drive as for an unplugged disk, because such a drive answers opens with network
    /// errors, not "not found". The codes are Windows' own and count only there (on Unix 53, 55, 59, 64 and 67 are
    /// other errors). Also fails when these errors start to read as "not found": sync takes that for deleted files.
    #[test]
    fn a_disconnected_network_drive_is_unreachable_never_not_found() {
        for (code, name) in [
            (51, "ERROR_REM_NOT_LIST"),
            (53, "ERROR_BAD_NETPATH"),
            (55, "ERROR_DEV_NOT_EXIST"),
            (59, "ERROR_UNEXP_NET_ERR"),
            (64, "ERROR_NETNAME_DELETED"),
            (67, "ERROR_BAD_NET_NAME"),
            (1201, "ERROR_CONNECTION_UNAVAIL"),
            (1203, "ERROR_NO_NET_OR_BAD_PATH"),
            (1222, "ERROR_NO_NETWORK"),
            (1231, "ERROR_NETWORK_UNREACHABLE"),
            (1232, "ERROR_HOST_UNREACHABLE"),
            (1326, "ERROR_LOGON_FAILURE"),
            (2250, "ERROR_NOT_CONNECTED"),
        ] {
            let e = io::Error::from_raw_os_error(code);
            assert_eq!(is_unreachable_volume(&e), cfg!(windows), "{name} ({code})");
            // std itself files ERROR_BAD_NETPATH and ERROR_BAD_NET_NAME under NotFound; nothing here adds to that.
            if cfg!(windows) && !matches!(code, 53 | 67) {
                assert!(!is_not_found(&e), "{name} ({code}) must not read as a deleted file");
            }
        }
        // A file that is not there, or a lasting refusal, is not an unreachable volume.
        for other in [io::ErrorKind::NotFound, io::ErrorKind::PermissionDenied, io::ErrorKind::StorageFull, io::ErrorKind::Other] {
            assert!(!is_unreachable_volume(&io::Error::from(other)), "{other:?}");
        }
        for code in [2, 3, 5, 32] {
            assert!(!is_unreachable_volume(&io::Error::from_raw_os_error(code)), "os error {code}");
        }
    }

    /// The failure (Windows): the copy opens its source without `FILE_SHARE_WRITE`, as `CopyFileExW` does, and another
    /// program's save meanwhile fails with "being used by another process"; or the copy shares everything, and a
    /// program that saves sharing only writing (PowerShell's `Set-Content`) is refused all the same, because the copy
    /// reads; or the copy's read opened again without the atomic oplock flag the moment the writer closed, and the
    /// writer's next open, landing before the oplock was granted, met a plain read handle. While the writer shares only
    /// writing, no read may hold the file without its oplock even for a moment (the writer's own open is the only other
    /// handle, and it cannot be open beside ours): that is counted, so the gap fails the test even when the writer missed
    /// it. Unix has no such locks. NTFS (the temp folder).
    ///
    /// Another program can hold the file a moment after each save (most likely the virus scanner reading it: Windows CI
    /// refused the writer 4 to 7 times in some 70 opens while not one copy had the file open, and a PC with Defender's
    /// real-time protection on about half of the time), and its refusals are not the copy's. A refusal counts against
    /// the copy only when all three hold:
    /// - one of this process's giving-way reads may have been open (open when the writer tried, or started before its
    ///   open was refused: a read that opens a moment after a scanner's refusal is not counted);
    /// - no read gave way meanwhile: a read whose oplock broke let the open through (the system breaks it and waits
    ///   for the close before it checks the sharing again), so a refusal after that came from another handle (that
    ///   PC: 20 of 20 reads gave way, and the writer was still refused while the scanner held the file);
    /// - the same open, made again at once, is refused while a read of ours stays open across it without giving way
    ///   (waiting for our reads to close first let the scanner finish too, and its refusal was counted as ours).
    ///
    /// The writer pauses a moment between saves, as a program does, so the copies open the file between them; the test
    /// fails if they never do (nothing would be tested).
    #[cfg(windows)]
    #[test]
    fn a_writer_is_never_refused_while_copying() {
        use std::os::windows::fs::OpenOptionsExt as _;
        use std::sync::atomic::{AtomicBool, Ordering};
        let t = tempfile::tempdir().unwrap();
        let (from, to) = (t.path().join("big.bin"), t.path().join("copy"));
        let data = vec![7u8; 16 << 20];
        std::fs::write(&from, &data).unwrap();
        // The writer's open again at once (it may break a read of ours: that is allowed): "open" when nothing holds the
        // file now, "ours" when it is refused while a read of ours stayed open across it without giving way (that read
        // stood in the way, or the system did not ask it to), "other" when it is refused otherwise (another handle).
        fn probe(f: &Path, share: u32) -> &'static str {
            let (b, g) = (yielding::test_handles(), yielding::test_gave_way());
            let refused = std::fs::OpenOptions::new().write(true).share_mode(share).open(f).is_err();
            let (a, g2) = (yielding::test_handles(), yielding::test_gave_way());
            match refused {
                false => "open",
                true if b.0 > 0 && a.0 > 0 && a.1 == b.1 && g2 == g => "ours",
                true => "other",
            }
        }
        // Sharing everything (std's), and sharing only writing (`Set-Content`'s).
        for share in [7u32, 2] {
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let (st, f) = (stop.clone(), from.clone());
            let writer = std::thread::spawn(move || {
                let (mut opened, mut ours, mut others) = (0, Vec::new(), Vec::new());
                while !st.load(Ordering::Relaxed) {
                    let (before, started, gave_way) = (yielding::test_handles(), yielding::test_started(), yielding::test_gave_way());
                    match std::fs::OpenOptions::new().write(true).share_mode(share).open(&f) {
                        // The same bytes again: the opens are what is tested.
                        Ok(file) => {
                            opened += 1;
                            write_all_at(&file, &[7u8; 4096], 0).unwrap();
                        }
                        Err(e) => {
                            // At once: a read started after the refusal cannot have caused it. A read that gave way to
                            // this open is counted before its close let the open go on.
                            let (meanwhile, broke) = (yielding::test_started() != started, yielding::test_gave_way() != gave_way);
                            let at_start = before.0 > 0;
                            let again = probe(&f, share);
                            let why = format!(
                                "{} (read open at the start {at_start}, started meanwhile {meanwhile}, gave way {broke}, at once again: {again})",
                                e.raw_os_error().map_or_else(|| e.to_string(), |c| format!("os error {c}")),
                            );
                            if (at_start || meanwhile) && !broke && again == "ours" { ours.push(why) } else { others.push(why) }
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                (opened, ours, others)
            });
            let (unlocked, handles) = (yielding::test_unlocked_opens(), yielding::test_handles().1);
            let (mut copied, mut busy) = (0, Vec::new());
            let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
            // Until the copies opened the file a good many times (or tried for a while): a read open is what is tested.
            while yielding::test_handles().1 - handles < 20 && (copied + busy.len() < 20 || std::time::Instant::now() < end) {
                // A write moves the times, and a writer that shares nothing holds the file for a moment: a copy may
                // give up for now, but never locks the writer out.
                match copy_shared(&from, &to) {
                    Ok(n) => {
                        assert_eq!(n, data.len() as u64);
                        copied += 1;
                    }
                    Err(e) => {
                        assert!(is_busy(&e), "{e}");
                        busy.push(e.to_string());
                    }
                }
            }
            let (unlocked, reads) = (yielding::test_unlocked_opens() - unlocked, yielding::test_handles().1 - handles);
            stop.store(true, Ordering::Relaxed);
            let (opened, ours, others) = writer.join().unwrap();
            assert!(opened > 0);
            let tagged = |tag: &str| others.iter().filter(|w| w.contains(tag)).count();
            let seen = format!(
                "share mode {share}: the writer was refused {} times by a copy's read, {ours:?}, and {} times by another \
                 handle (first {:?}; {} after a read gave way, {} open at once again) ({opened} opens); copies: {reads} \
                 reads opened, {copied} made, {} busy (first {:?}); reads that held the file without an oplock: {unlocked}",
                ours.len(),
                others.len(),
                others.first(),
                tagged("gave way true"),
                tagged("again: open"),
                busy.len(),
                busy.first(),
            );
            assert!(reads > 0, "the copies never opened the file, so nothing was tested: {seen}");
            assert!(ours.is_empty(), "{seen}");
            // The writer's handle cannot be open beside a read here, so every read had its oplock.
            assert!(share != 2 || unlocked == 0, "{seen}");
        }
    }

    /// A read that gives way reads as any other while no one opens the file: fails when a read at an offset, past the
    /// end (0 bytes, not Windows' error) or the size comes back wrong, also while another program has the file open to
    /// write (Windows grants no oplock then), when a missing file is not "not found", and when closing a read that holds
    /// its oplock hangs (the close, not a cancel, is what ends the oplock request on Windows).
    #[test]
    fn a_yielding_read_reads_like_any_other() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("f.bin");
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&p, &data).unwrap();
        let check = || {
            let f = open_yielding(&p).unwrap();
            assert_eq!(f.size().unwrap(), data.len() as u64);
            let (mut buf, mut all) = (vec![0u8; 1 << 20], Vec::new());
            loop {
                let n = f.read_at(&mut buf, all.len() as u64).unwrap();
                if n == 0 {
                    break;
                }
                all.extend_from_slice(&buf[..n]);
            }
            assert!(all == data, "read {} bytes, not the file's {}", all.len(), data.len());
            assert_eq!(f.read_at(&mut buf, data.len() as u64 + 10).unwrap(), 0);
            assert!(!f.gave_way_already());
            // Windows: the close ends the oplock request (it is not cancelled first), and the drop waits for that.
            let closing = std::time::Instant::now();
            drop(f);
            assert!(closing.elapsed() < std::time::Duration::from_secs(5), "closing the read waited {:?} for its oplock request", closing.elapsed());
        };
        check();
        let held = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        check();
        drop(held);
        assert!(open_yielding(&t.path().join("missing")).is_err_and(|e| is_not_found(&e)));
    }

    /// The failure (Windows, CI's `ondemandchanges`): Seedwell read a user's file (a placeholder it had just filled)
    /// when a program opened it to write sharing only writing, as PowerShell's `Set-Content` does, and the program's
    /// open failed with "being used by another process" (`File::open` shares everything, but it reads, and the program
    /// shares no reading). Here the read is open and idle between two reads, as a check between chunks is: the
    /// program's open must succeed within seconds (it waits only for the handle to close), the read then says busy,
    /// and the program's bytes are what the file holds. Also for a program that shares nothing at all.
    #[cfg(windows)]
    #[test]
    fn a_program_that_shares_nothing_opens_a_file_being_read() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("edit.txt");
        for share in [2u32, 0] {
            std::fs::write(&p, b"edit text").unwrap();
            let r = open_yielding(&p).unwrap();
            let mut buf = [0u8; 64];
            assert_eq!(r.read_at(&mut buf, 0).unwrap(), 9);
            let (tx, rx) = std::sync::mpsc::channel();
            let q = p.clone();
            std::thread::spawn(move || {
                let wrote = std::fs::OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .share_mode(share)
                    .open(&q)
                    .and_then(|mut f| io::Write::write_all(&mut f, b"edited on B"));
                let _ = tx.send(wrote.map_err(|e| format!("{e} ({:?})", e.raw_os_error())));
            });
            let wrote = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("the program's open still waits after 10 s");
            assert_eq!(wrote, Ok(()), "share mode {share}: the program's open was refused");
            assert!(r.gave_way_already());
            let e = r.read_at(&mut buf, 0).unwrap_err();
            assert!(is_busy(&e), "{e}");
            drop(r);
            assert_eq!(std::fs::read(&p).unwrap(), b"edited on B");
        }
    }

    #[test]
    fn paths_round_trip_through_their_bytes() {
        let p = std::path::Path::new("a/b é/c.txt");
        assert_eq!(path_from_bytes(path_bytes(p)).as_deref(), Some(p));
    }
}
