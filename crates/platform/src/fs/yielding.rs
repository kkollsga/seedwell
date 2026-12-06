//! [`open_yielding`]: reading a file that other programs write (a user's), without ever standing in their way.
//!
//! Windows refuses an open that shares less than the handles already open on the file need: a program that writes a
//! file sharing nothing, or sharing only writing (PowerShell's `Set-Content` and `Clear-Content`, .NET's
//! `FileShare.None`), fails with "being used by another process" while anyone has the file open to read it, however
//! freely that reader shares. Seedwell reads a user's file for moments at a time (a placeholder just filled, checked
//! against the version it was filled with; a file copied once it was saved), and a save that lands in such a moment
//! failed (Windows CI, `ondemandchanges`: `Set-Content` right after the read that filled the placeholder).
//!
//! Here the file is read under a read-and-handle oplock (`FSCTL_REQUEST_OPLOCK`, `OPLOCK_LEVEL_CACHE_READ |
//! OPLOCK_LEVEL_CACHE_HANDLE`), as the system's own indexer and Cloud Files readers do. An open that this read would
//! refuse breaks the oplock first and waits; a thread-pool callback then closes the handle at once (a read under way
//! finishes first, never one that waits for the reader to read again), and the program's open goes on. Every read
//! after that fails with [`io::ErrorKind::ResourceBusy`] ([`super::is_busy`]): the caller reads the file again later.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A file opened by [`open_yielding`]: read by offset, never written.
pub struct YieldingFile {
    path: PathBuf,
    #[cfg(not(windows))]
    file: std::fs::File,
    #[cfg(windows)]
    win: win::Yielding,
}

/// Opens the file at `path` to read it so that another program's open of it is never refused because of this read.
///
/// The promise, Windows: while this file is open (reading or not), another program's open of it that shares less than
/// reading needs (writing with no sharing, or sharing only writing) succeeds, after a wait of a moment (the read
/// under way, if any, and closing the handle). This read then gives way: [`YieldingFile::read_at`] and
/// [`YieldingFile::size`] fail with [`io::ErrorKind::ResourceBusy`] from then on, so the caller treats the file as busy
/// and reads it again later. A write by another handle while it is read ends the read the same way. A file another
/// program holds now so that this read cannot open it fails as [`std::fs::File::open`] does ("being used by another
/// process", [`super::is_busy`]). The handle has its oplock from the moment it opens (`FILE_FLAG_OPEN_REQUIRING_OPLOCK`)
/// until it closes (never let go of first), so no open meets it without one. Where the system
/// grants no oplock, or fails the request later without a break (a disk without oplocks such as FAT or some network
/// shares, a filter that refuses it, other handles that an oplock would conflict with), it reads as
/// [`std::fs::File::open`] does: sharing read, write and delete, and standing in the way of a program that shares
/// nothing, as before.
///
/// Elsewhere nothing locks a file against an open: a plain [`std::fs::File`].
pub fn open_yielding(path: &Path) -> io::Result<YieldingFile> {
    Ok(YieldingFile {
        path: path.to_path_buf(),
        #[cfg(not(windows))]
        file: std::fs::File::open(path)?,
        #[cfg(windows)]
        win: win::Yielding::open(path)?,
    })
}

impl YieldingFile {
    /// Reads up to `buf.len()` bytes at `offset`; 0 means the end of the file. Fails with `ResourceBusy` once the file
    /// gave way to another program (see [`open_yielding`]).
    pub fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        #[cfg(not(windows))]
        let n = super::read_at(&self.file, buf, offset)?;
        #[cfg(windows)]
        let n = self.win.read_at(buf, offset)?.ok_or_else(|| self.gave_way())?;
        test_hook_fire(&self.path);
        Ok(n)
    }

    /// The file's size now. Fails with `ResourceBusy` once the file gave way to another program.
    pub fn size(&self) -> io::Result<u64> {
        #[cfg(not(windows))]
        {
            Ok(self.file.metadata()?.len())
        }
        #[cfg(windows)]
        {
            self.win.size()?.ok_or_else(|| self.gave_way())
        }
    }

    /// Whether another program's open made this read give way (Windows; never elsewhere).
    pub fn gave_way_already(&self) -> bool {
        #[cfg(not(windows))]
        {
            false
        }
        #[cfg(windows)]
        {
            self.win.closed()
        }
    }

    #[cfg(windows)]
    fn gave_way(&self) -> io::Error {
        io::Error::new(
            io::ErrorKind::ResourceBusy,
            format!("{}: another program opened it while Seedwell read it; read it again later", self.path.display()),
        )
    }
}

type ReadHook = (PathBuf, Box<dyn FnMut() + Send>);
static READ_HOOKS: Mutex<Vec<ReadHook>> = Mutex::new(Vec::new());
static READ_HOOKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// **Tests:** `hook` runs after each [`YieldingFile::read_at`] of the file at `path` (compared by its canonical path),
/// while the file is open and no read is under way (as another program's open landing between two reads); `None` takes
/// `path`'s away. A hook must not read the same file through [`open_yielding`].
#[doc(hidden)]
pub fn test_while_reading(path: &Path, hook: Option<Box<dyn FnMut() + Send>>) {
    let at = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut hooks = READ_HOOKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    hooks.retain(|(p, _)| p != &at);
    hooks.extend(hook.map(|f| (at, f)));
    READ_HOOKED.store(!hooks.is_empty(), std::sync::atomic::Ordering::SeqCst);
}

#[cfg(windows)]
thread_local! {
    static UNLOCKED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// An [`open_yielding`] open held the file without its oplock for a while (opened without the atomic flag, or no oplock
/// granted): a program that shares less was refused if it opened then.
#[cfg(windows)]
fn note_unlocked() {
    UNLOCKED.with(|n| n.set(n.get() + 1));
}

/// Giving-way reads open now and opened so far, in this process (Windows), for a test to tell whether a
/// refusal another open met may have been one of them.
#[cfg(windows)]
static HANDLES: (std::sync::atomic::AtomicUsize, std::sync::atomic::AtomicU64) =
    (std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicU64::new(0));

/// A giving-way read opened the file (counted a moment after the system opened it: a test looks again a moment after a
/// refusal).
#[cfg(windows)]
fn handle_opened() {
    HANDLES.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    HANDLES.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// That read.s handle is closed (counted after the system closed it).
#[cfg(windows)]
fn handle_closed() {
    HANDLES.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
}

/// Giving-way reads started so far (counted before the system is asked to open the file), in this process (Windows):
/// a read started after another open was refused cannot have been what refused it.
#[cfg(windows)]
static STARTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(windows)]
fn read_starting() {
    STARTED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// Where a read without an oplock is told ([`on_read_without_oplock`]).
type UnlockedSink = Box<dyn Fn(String) + Send + Sync>;
static UNLOCKED_SINK: Mutex<Option<UnlockedSink>> = Mutex::new(None);
static UNLOCKED_RATE: Mutex<UnlockedRate> = Mutex::new(UnlockedRate { last: None, left_out: 0 });

/// At most one line this often; the reads in between are counted in the next.
const UNLOCKED_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

/// `note` is given a line each time an [`open_yielding`] read had no oplock at all (Windows: the system granted none, as
/// on a disk without oplocks, or one could not be kept): the one case where the core's read stands in a writer's way, as
/// any reader's does, so a program that saves the file sharing less than reading needs (PowerShell's `Set-Content`) is
/// refused while it reads. The app sends it to the developer log, so a refused save (a CI failure) can be traced to
/// the read. At most one line every 10 s; the next one counts the reads left out. Called from the reading thread:
/// `note` must not block. `None`: no lines.
pub fn on_read_without_oplock(note: Option<UnlockedSink>) {
    *UNLOCKED_SINK.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = note;
}

/// The rate limit of [`on_read_without_oplock`]'s lines.
struct UnlockedRate {
    last: Option<std::time::Instant>,
    left_out: u64,
}

impl UnlockedRate {
    /// At `now`, whether a line may be given (none was less than [`UNLOCKED_EVERY`] ago), and if so how many reads
    /// were left out since the last.
    fn allow(&mut self, now: std::time::Instant) -> Option<u64> {
        if self.last.is_some_and(|t| now.saturating_duration_since(t) < UNLOCKED_EVERY) {
            self.left_out += 1;
            return None;
        }
        self.last = Some(now);
        Some(std::mem::take(&mut self.left_out))
    }
}

/// A read of `path` had no oplock (`why`): told to [`on_read_without_oplock`]'s `note`, rate-limited.
#[cfg_attr(not(windows), allow(dead_code))]
fn say_unlocked(path: &Path, why: &str) {
    say_unlocked_at(std::time::Instant::now(), path, why);
}

fn say_unlocked_at(now: std::time::Instant, path: &Path, why: &str) {
    if UNLOCKED_SINK.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_none() {
        return;
    }
    let Some(more) = UNLOCKED_RATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).allow(now) else { return };
    let more = if more > 0 { format!(" ({more} more such reads since the last line)") } else { String::new() };
    let line = format!(
        "read {} without an oplock ({why}): a program that opened it sharing less than reading needs while it was read \
         was refused{more}",
        file_kind(path)
    );
    if let Some(note) = UNLOCKED_SINK.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
        note(line);
    }
}

/// What a read read, for the developer log: the kind of file and of volume, never its name or its folders (they hold
/// the user's name and the names of the files they sync): "a .docx file on a network drive (NTFS)".
fn file_kind(path: &Path) -> String {
    let ext = path.extension().and_then(|e| e.to_str()).filter(|e| e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric()));
    let file = ext.map_or_else(|| "a file".to_string(), |e| format!("a .{} file", e.to_ascii_lowercase()));
    format!("{file} on {}", volume_kind(path))
}

#[cfg(not(windows))]
fn volume_kind(_path: &Path) -> String {
    "a disk".to_string()
}

/// `path`'s volume: what kind of drive (`GetDriveTypeW`) and its file system (`GetVolumeInformationW`), the two things
/// that decide whether it grants oplocks.
#[cfg(windows)]
fn volume_kind(path: &Path) -> String {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW, GetVolumePathNameW};
    let p: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut root = vec![0u16; 1024];
    // SAFETY: `p` is NUL-terminated; `root` has room for the length given.
    if unsafe { GetVolumePathNameW(p.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        return "a disk".to_string();
    }
    // SAFETY: `root` is the NUL-terminated root path the call above wrote.
    let kind = match unsafe { GetDriveTypeW(root.as_ptr()) } {
        2 => "a removable drive",
        3 => "a fixed disk",
        4 => "a network drive",
        5 => "an optical drive",
        6 => "a RAM disk",
        _ => "a disk",
    };
    let mut fs = [0u16; 64];
    // SAFETY: `root` is NUL-terminated; only the file system's name is asked for, into `fs` of the length given.
    let named = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    } != 0;
    let name = String::from_utf16_lossy(&fs[..fs.iter().position(|&c| c == 0).unwrap_or(fs.len())]);
    if named && !name.is_empty() { format!("{kind} ({name})") } else { kind.to_string() }
}

/// **Tests:** giving-way reads started so far, in this process (Windows).
#[cfg(all(test, windows))]
pub(super) fn test_started() -> u64 {
    STARTED.load(std::sync::atomic::Ordering::SeqCst)
}

/// Giving-way reads that gave way so far (their oplock broke; counted just before the handle closes), in this process (Windows): an open
/// that met one of them was let through by it, so a refusal that open still met came from another handle.
#[cfg(windows)]
static GAVE_WAY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// **Tests:** giving-way reads open now and opened so far, in this process (Windows).
#[cfg(all(test, windows))]
pub(super) fn test_handles() -> (usize, u64) {
    (HANDLES.0.load(std::sync::atomic::Ordering::SeqCst), HANDLES.1.load(std::sync::atomic::Ordering::SeqCst))
}

/// **Tests:** giving-way reads that gave way so far, in this process (Windows).
#[cfg(all(test, windows))]
pub(super) fn test_gave_way() -> u64 {
    GAVE_WAY.load(std::sync::atomic::Ordering::SeqCst)
}

/// **Tests:** how many [`open_yielding`] opens made on this thread held the file without an oplock for a while (Windows;
/// nothing locks a file elsewhere). On NTFS none should, unless another handle writes the file meanwhile.
#[cfg(all(test, windows))]
pub(super) fn test_unlocked_opens() -> u64 {
    UNLOCKED.with(std::cell::Cell::get)
}

fn test_hook_fire(path: &Path) {
    if !READ_HOOKED.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let at = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    // Taken out while it runs, so a hook (or another thread's read) never waits on the hooks' lock.
    let taken = {
        let mut hooks = READ_HOOKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        hooks.iter().position(|(p, _)| p == &at).map(|i| hooks.swap_remove(i))
    };
    let Some((at, mut f)) = taken else { return };
    f();
    let mut hooks = READ_HOOKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // Unless the test set another, or took it away, meanwhile.
    if !hooks.iter().any(|(p, _)| p == &at) && READ_HOOKED.load(std::sync::atomic::Ordering::SeqCst) {
        hooks.push((at, f));
    }
}

#[cfg(windows)]
mod win {
    use std::cell::UnsafeCell;
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::mem::ManuallyDrop;
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use std::path::Path;
    use std::sync::{Mutex, MutexGuard, PoisonError};

    use windows_sys::Win32::Foundation::{
        ERROR_CANNOT_BREAK_OPLOCK, ERROR_HANDLE_EOF, ERROR_IO_PENDING, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED, READ_CONTROL, ReadFile};
    use windows_sys::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED, OVERLAPPED_0, OVERLAPPED_0_0};
    use windows_sys::Win32::System::Ioctl::{
        FSCTL_REQUEST_OPLOCK, OPLOCK_LEVEL_CACHE_HANDLE, OPLOCK_LEVEL_CACHE_READ, REQUEST_OPLOCK_CURRENT_VERSION, REQUEST_OPLOCK_INPUT_BUFFER,
        REQUEST_OPLOCK_INPUT_FLAG_REQUEST, REQUEST_OPLOCK_OUTPUT_BUFFER,
    };
    use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, RegisterWaitForSingleObject, UnregisterWaitEx, WT_EXECUTEONLYONCE, WaitForSingleObject};

    /// `FILE_FLAG_OPEN_REQUIRING_OPLOCK`: the open and the oplock request are one step, so no open in between meets
    /// the handle without its oplock. (Defined here: windows-sys keeps it in a large feature of its own.)
    const OPEN_REQUIRING_OPLOCK: u32 = 0x0004_0000;

    /// What the oplock's callback and the reads share; boxed, so its address holds for the system's writes.
    struct Shared {
        /// The handle, until the file gives way (the callback takes it) or the file is dropped.
        file: Mutex<Option<File>>,
        /// The oplock request's: written by the system when the request completes (the oplock broken, or cancelled).
        request: UnsafeCell<OVERLAPPED>,
        reply: UnsafeCell<REQUEST_OPLOCK_OUTPUT_BUFFER>,
        /// Set when the oplock request completes.
        broken: OwnedHandle,
        /// Set when a read completes.
        read: OwnedHandle,
    }

    pub(super) struct Yielding {
        /// Freed by `drop` once the oplock request completed; left behind if the system never says it did.
        shared: ManuallyDrop<Box<Shared>>,
        /// The thread-pool wait on `broken` (null: no oplock, so nothing to give way to).
        wait: HANDLE,
    }

    // SAFETY: the handle is behind a mutex; the request's buffers are written only by the system and read by no one
    // here; the wait handle is used only by `drop`, which has `&mut self`.
    unsafe impl Send for Yielding {}
    // SAFETY: as above: `&self` only reads through the mutex.
    unsafe impl Sync for Yielding {}

    fn event() -> io::Result<OwnedHandle> {
        // SAFETY: a manual-reset event, not signalled, no name, no security attributes.
        let h = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `h` is a new event handle that nothing else owns.
        Ok(unsafe { OwnedHandle::from_raw_handle(h) })
    }

    fn lock(m: &Mutex<Option<File>>) -> MutexGuard<'_, Option<File>> {
        m.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The oplock request completed. Broken (another program's open waits on it, or another handle wrote): the handle
    /// closes now, which lets that open go on; a read under way holds the mutex and finishes first. Failed without a
    /// break (a filter refused the request after it was pending): the handle stays, and reads go on without an oplock,
    /// as `File::open`'s would.
    unsafe extern "system" fn gave_way(context: *mut c_void, _timed_out: u8) {
        // SAFETY: `context` is the `Shared` the wait was registered with; `drop` unregisters the wait (and waits for
        // this callback) before it frees it.
        let shared = unsafe { &*(context as *const Shared) };
        let mut file = lock(&shared.file);
        let Some(f) = file.as_ref() else { return };
        let mut n = 0u32;
        // SAFETY: `f` is open; the request completed (its event fired), so this only reads its status.
        let broken = unsafe { GetOverlappedResult(f.as_raw_handle(), shared.request.get(), &mut n, 0) } != 0;
        if broken {
            // Counted before the close lets the waiting open go on, so a test that sees its refusal sees this too.
            super::GAVE_WAY.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            drop(file.take());
            super::handle_closed();
        }
    }

    impl Yielding {
        pub(super) fn open(path: &Path) -> io::Result<Yielding> {
            // Everything the request needs is made first, so nothing but the request comes between the open and it.
            let broken = event()?;
            let request = OVERLAPPED { hEvent: broken.as_raw_handle(), ..Default::default() };
            let shared = Box::new(Shared {
                file: Mutex::new(None),
                request: UnsafeCell::new(request),
                reply: UnsafeCell::new(REQUEST_OPLOCK_OUTPUT_BUFFER {
                    StructureVersion: REQUEST_OPLOCK_CURRENT_VERSION as u16,
                    StructureLength: size_of::<REQUEST_OPLOCK_OUTPUT_BUFFER>() as u16,
                    ..Default::default()
                }),
                broken,
                read: event()?,
            });
            let ask = REQUEST_OPLOCK_INPUT_BUFFER {
                StructureVersion: REQUEST_OPLOCK_CURRENT_VERSION as u16,
                StructureLength: size_of::<REQUEST_OPLOCK_INPUT_BUFFER>() as u16,
                RequestedOplockLevel: OPLOCK_LEVEL_CACHE_READ | OPLOCK_LEVEL_CACHE_HANDLE,
                Flags: REQUEST_OPLOCK_INPUT_FLAG_REQUEST,
            };
            let opts = |flags: u32| std::fs::OpenOptions::new().read(true).custom_flags(FILE_FLAG_OVERLAPPED | flags).open(path);
            let cannot_break = |e: &io::Error| e.raw_os_error() == Some(ERROR_CANNOT_BREAK_OPLOCK as i32);
            let open = || -> io::Result<File> {
                Ok(match opts(OPEN_REQUIRING_OPLOCK) {
                    Ok(f) => f,
                    // Another program holds an oplock that this open would break (one that caches writes or handles). It
                    // is broken by an open that reads no data, so it stands in no one's way (sharing counts only data and
                    // delete access); that open waits until the program let the oplock go. Then the open is made again.
                    Err(e) if cannot_break(&e) => {
                        drop(std::fs::OpenOptions::new().access_mode(READ_CONTROL).open(path)?);
                        match opts(OPEN_REQUIRING_OPLOCK) {
                            Ok(f) => f,
                            Err(e) if cannot_break(&e) => {
                                return Err(io::Error::new(io::ErrorKind::ResourceBusy, format!("{}: {e}", path.display())));
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    // Held now by a program that shares less than this read needs: busy, read it later. Never opened again
                    // without the flag (as before, Windows CI's `a_writer_is_never_refused_while_copying`): that open
                    // succeeds the moment the program closes, and the program's next open, landing before the oplock below
                    // was granted, met a plain read handle and was refused.
                    Err(e) if super::super::is_not_found(&e) || super::super::is_in_use(&e) => return Err(e),
                    // A file system that knows no such flag: opened as anyone opens it, its oplock asked for after.
                    Err(_) => {
                        let f = opts(0)?;
                        super::note_unlocked();
                        f
                    }
                })
            };
            super::read_starting();
            let file = open()?;
            super::handle_opened();
            let h = file.as_raw_handle();
            // SAFETY: `h` is open; `ask` is copied at the call (a buffered FSCTL); `reply` and `request` live in the box
            // until the request completes (the callback, or `drop`'s close and wait).
            let ok = unsafe {
                DeviceIoControl(
                    h,
                    FSCTL_REQUEST_OPLOCK,
                    (&raw const ask).cast(),
                    size_of::<REQUEST_OPLOCK_INPUT_BUFFER>() as u32,
                    shared.reply.get().cast(),
                    size_of::<REQUEST_OPLOCK_OUTPUT_BUFFER>() as u32,
                    std::ptr::null_mut(),
                    shared.request.get(),
                )
            };
            // SAFETY: plain call, right after the one it asks about.
            let err = if ok == 0 { unsafe { GetLastError() } } else { 0 };
            let pending = ok == 0 && err == ERROR_IO_PENDING;
            *lock(&shared.file) = Some(file);
            let mut y = Yielding { shared: ManuallyDrop::new(shared), wait: std::ptr::null_mut() };
            // Granted: the request stays pending until the oplock breaks. Anything else (refused, a file system without
            // oplocks, done at once): no oplock, and the file reads as `File::open`'s would. Said in the developer log:
            // the one way this read stands in a writer's way.
            if !pending {
                super::note_unlocked();
                let why = if ok == 0 {
                    format!("the system granted none: {}", io::Error::from_raw_os_error(err as i32))
                } else {
                    "the request ended at once, granting none".to_string()
                };
                super::say_unlocked(path, &why);
                return Ok(y);
            }
            let context: *const Shared = &**y.shared;
            let mut wait: HANDLE = std::ptr::null_mut();
            // SAFETY: `context` stays valid until `drop` has unregistered the wait; `broken` lives as long. A break
            // before this call leaves the event set, and the wait then fires at once.
            let registered = unsafe {
                RegisterWaitForSingleObject(&mut wait, y.shared.broken.as_raw_handle(), Some(gave_way), context.cast(), INFINITE, WT_EXECUTEONLYONCE)
            };
            if registered == 0 {
                // No one would close the handle when the oplock breaks: let the oplock go, and read without one.
                let e = io::Error::last_os_error();
                y.cancel(h);
                super::note_unlocked();
                super::say_unlocked(path, &format!("no wait for its break could be registered: {e}"));
                return Ok(y);
            }
            y.wait = wait;
            Ok(y)
        }

        /// Cancels the oplock request on `h` and waits until it completed, so the box may go.
        fn cancel(&self, h: HANDLE) {
            let mut n = 0u32;
            // SAFETY: `h` is open; the OVERLAPPED is the request's. Cancelling a request that completed already fails
            // harmlessly, and the wait then returns at once.
            unsafe {
                CancelIoEx(h, self.shared.request.get());
                GetOverlappedResult(h, self.shared.request.get(), &mut n, 1);
            }
        }

        /// Up to `buf.len()` bytes at `offset` (0: the end), or `None` once the file gave way.
        pub(super) fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<Option<usize>> {
            let file = lock(&self.shared.file);
            let Some(f) = file.as_ref() else { return Ok(None) };
            let h = f.as_raw_handle();
            let mut ov = OVERLAPPED {
                Anonymous: OVERLAPPED_0 { Anonymous: OVERLAPPED_0_0 { Offset: offset as u32, OffsetHigh: (offset >> 32) as u32 } },
                hEvent: self.shared.read.as_raw_handle(),
                ..Default::default()
            };
            let len = buf.len().min(1 << 30) as u32;
            // SAFETY: `h` is open (the mutex keeps the callback from closing it); `buf` and `ov` outlive the read, which
            // is waited for below before either goes.
            if unsafe { ReadFile(h, buf.as_mut_ptr(), len, std::ptr::null_mut(), &mut ov) } == 0 {
                // SAFETY: plain call.
                match unsafe { GetLastError() } {
                    ERROR_HANDLE_EOF => return Ok(Some(0)),
                    ERROR_IO_PENDING => {}
                    e => return Err(io::Error::from_raw_os_error(e as i32)),
                }
            }
            let mut got = 0u32;
            // SAFETY: as above; waits for the read to complete.
            if unsafe { GetOverlappedResult(h, &raw const ov, &mut got, 1) } == 0 {
                // SAFETY: plain call.
                return match unsafe { GetLastError() } {
                    ERROR_HANDLE_EOF => Ok(Some(0)),
                    e => Err(io::Error::from_raw_os_error(e as i32)),
                };
            }
            Ok(Some(got as usize))
        }

        /// The file's size, or `None` once the file gave way.
        pub(super) fn size(&self) -> io::Result<Option<u64>> {
            match lock(&self.shared.file).as_ref() {
                Some(f) => Ok(Some(f.metadata()?.len())),
                None => Ok(None),
            }
        }

        pub(super) fn closed(&self) -> bool {
            lock(&self.shared.file).is_none()
        }
    }

    impl Drop for Yielding {
        fn drop(&mut self) {
            if !self.wait.is_null() {
                // Waits for a callback under way; none runs after this.
                // SAFETY: `wait` is the registered wait, unregistered once.
                unsafe { UnregisterWaitEx(self.wait, INVALID_HANDLE_VALUE) };
            }
            let file = lock(&self.shared.file).take();
            let mut free = true;
            if let Some(f) = file {
                drop(f);
                super::handle_closed();
                // An oplock still held: closed with it, never cancelled first (an open landing between the cancel and
                // the close met a plain read handle and was refused). The close breaks it to none and completes the
                // request (IRP_MJ_CLEANUP), which sets `broken`; the box may go only once the system wrote to it.
                // SAFETY: `broken` is the request's event, open as long as `shared`.
                if !self.wait.is_null() && unsafe { WaitForSingleObject(self.shared.broken.as_raw_handle(), 10_000) } != WAIT_OBJECT_0 {
                    // Never seen: rather than free what the system may still write, the box stays.
                    free = false;
                }
            }
            if free {
                // SAFETY: dropped once, here; nothing (no callback, no request) refers to it any more.
                unsafe { ManuallyDrop::drop(&mut self.shared) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// A read with no oplock stands in a writer's way (a save sharing less than reading needs is refused while it reads),
    /// so a refused save on CI must be traceable to it. The failures: nothing is said (the path was a test counter only),
    /// a file read again and again floods the log with a line each time, the reads left out are lost from the count, or
    /// the line names the file's folders (a user profile's: the user's name) or the file.
    #[test]
    fn a_read_without_an_oplock_is_told_once_in_a_while_with_the_rest_counted() {
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let l = lines.clone();
        on_read_without_oplock(Some(Box::new(move |s| l.lock().unwrap().push(s))));
        let t = Instant::now();
        let path = Path::new("C:/Users/kristian/Seedwell/Private notes/plan.txt");
        say_unlocked_at(t, path, "the system granted none: not supported");
        say_unlocked_at(t + Duration::from_secs(1), path, "the system granted none");
        say_unlocked_at(t + Duration::from_secs(9), path, "the system granted none");
        say_unlocked_at(t + Duration::from_secs(11), path, "the system granted none");
        on_read_without_oplock(None);
        say_unlocked_at(t + Duration::from_secs(60), path, "the system granted none");
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("a .txt file on ") && lines[0].contains("without an oplock (the system granted none: not supported)"), "{lines:?}");
        // Neither the user's name nor the synced file's or folder's.
        assert!(lines.iter().all(|l| !l.contains("kristian") && !l.contains("Private") && !l.contains("plan")), "{lines:?}");
        assert!(lines[0].contains("refused") && !lines[0].contains("more"), "{lines:?}");
        assert!(lines[1].contains("(2 more such reads since the last line)"), "{lines:?}");
    }
}
