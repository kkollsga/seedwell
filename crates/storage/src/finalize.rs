//! Moving finished files from the `.incomplete` staging tree to their final paths, crash-safely.
//!
//! # Protocol (per file)
//! * Same volume: `rename(2)` — atomic, no journal record needed. After a crash the file is at
//!   either the source or the destination, and the resume logic just looks.
//! * Different volume (`EXDEV`, or `force_copy`): a `Started` record is appended and fsynced,
//!   then the data is copied to `<dst>.seedwell-part`, fsynced, `rename`d to `<dst>`, the parent dir is
//!   fsynced and the source removed. `<dst>` therefore only ever appears complete; a leftover
//!   `.seedwell-part` (or one from before the 2026-11-07 rename) is discarded on resume. If both source and destination exist and `Started` was
//!   recorded, the copy finished and only the source removal is left.
//! * Destinations that exist without a `Started` record are foreign: we never overwrite them
//!   ([`StorageError::DestinationExists`]).
//!
//! # Journal
//! An append-only file: 17-byte header (`SWFJ`, version, file count, layout digest) followed by
//! 5-byte records `(file: u32 LE, state: u8)`; a torn trailing record is ignored. In memory it is
//! one byte per file. It is deleted when the move completes. A journal begun before the 2026-11-07
//! rename of the internal names has the magic [`PRE_RENAME_MAGIC`] and is resumed the same.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::disk::{Location, TorrentHandle, TorrentShared};
use crate::error::{Result, StorageError, is_not_found};
use crate::fsutil;
use crate::layout::Layout;
use crate::oneshot::Pending;

const MAGIC: &[u8; 4] = b"SWFJ";
/// The magic before the rename of the internal names (2026-11-07): a move cut off before the update resumes.
const PRE_RENAME_MAGIC: &[u8; 4] = b"TRSJ";
const VERSION: u8 = 1;
const HEADER_LEN: usize = 17;
const RECORD_LEN: usize = 5;
const COPY_CHUNK: usize = 1 << 20;

const ST_NONE: u8 = 0;
const ST_STARTED: u8 = 1;
const ST_DONE: u8 = 2;

/// Fault-injection hook: called with a step number before every filesystem mutation; returning
/// `false` makes finalize stop with [`StorageError::Interrupted`], simulating a crash.
pub type FaultHook = Arc<dyn Fn(u32) -> bool + Send + Sync>;

/// Called with a file's index once a finalize run has placed it at its final place.
pub type PlacedHook = Arc<dyn Fn(u32) + Send + Sync>;

/// Options for [`TorrentHandle::finalize`].
#[derive(Clone, Default)]
pub struct FinalizeOptions {
    /// Always use copy+fsync+remove (testing the cross-volume path on one volume).
    pub force_copy: bool,
    /// Crash simulation for tests.
    pub fault: Option<FaultHook>,
    /// Bytes kept free on a destination volume that the move copies to: a move whose copies do not fit with this
    /// much left fails with [`StorageError::InsufficientSpace`] before it copies anything.
    pub reserve_bytes: u64,
    /// Test hook: the free space of every destination volume, instead of asking the volume.
    pub free_space: Option<u64>,
    /// Told of every file the run places (or finds placed): another handle of the same torrent (a partial move runs on
    /// its own handle) then reads it there ([`TorrentHandle::mark_placed`]). The run's own handle is marked anyway.
    pub on_placed: Option<PlacedHook>,
    /// Optional companion journal (such as a per-file partial move journal) to remove together with
    /// the main journal when a full finalize finishes.
    pub extra_journal: Option<PathBuf>,
}

/// What a finalize run did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FinalizeReport {
    /// Files moved with `rename`.
    pub renamed: u32,
    /// Files moved by copy.
    pub copied: u32,
    /// Files already in place (resume).
    pub already_done: u32,
    /// Zero-length files created at the destination.
    pub empty_created: u32,
}

/// Per-file move state (one byte per file), serialisable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Journal {
    states: Vec<u8>,
    digest: u64,
}

impl Journal {
    /// Empty journal for `count` files of the layout identified by `digest`.
    pub fn new(count: usize, digest: u64) -> Self {
        Self {
            states: vec![ST_NONE; count],
            digest,
        }
    }

    /// Whether file `i` is completely moved.
    pub fn is_done(&self, i: usize) -> bool {
        self.states.get(i) == Some(&ST_DONE)
    }

    /// Whether a cross-volume copy of file `i` was started.
    pub fn is_started(&self, i: usize) -> bool {
        self.states.get(i).is_some_and(|&s| s >= ST_STARTED)
    }

    /// Serialises the whole journal (header + one record per touched file).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = header(self.states.len(), self.digest).to_vec();
        for (i, &s) in self.states.iter().enumerate() {
            if s != ST_NONE {
                out.extend_from_slice(&(i as u32).to_le_bytes());
                out.push(s);
            }
        }
        out
    }

    /// Parses a journal file, replaying its records. Tolerates a torn trailing record.
    pub fn decode(bytes: &[u8], count: usize, digest: u64) -> Result<Self> {
        if !header_matches(bytes, count, digest) {
            return Err(StorageError::CorruptJournal);
        }
        let mut j = Self::new(count, digest);
        for rec in bytes[HEADER_LEN..].as_chunks::<RECORD_LEN>().0 {
            let idx = u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]) as usize;
            let st = rec[4];
            if idx >= count || !(ST_STARTED..=ST_DONE).contains(&st) {
                return Err(StorageError::CorruptJournal);
            }
            j.states[idx] = j.states[idx].max(st);
        }
        Ok(j)
    }
}

fn header(count: usize, digest: u64) -> [u8; HEADER_LEN] {
    let mut h = [0u8; HEADER_LEN];
    h[..4].copy_from_slice(MAGIC);
    h[4] = VERSION;
    h[5..9].copy_from_slice(&(count as u32).to_le_bytes());
    h[9..].copy_from_slice(&digest.to_le_bytes());
    h
}

/// Whether `bytes` starts with this torrent's header, under the magic or the one before the rename.
fn header_matches(bytes: &[u8], count: usize, digest: u64) -> bool {
    let h = header(count, digest);
    bytes.len() >= HEADER_LEN
        && bytes[4..HEADER_LEN] == h[4..]
        && (bytes[..4] == *MAGIC || bytes[..4] == *PRE_RENAME_MAGIC)
}

/// Whether `bytes` is a readable journal of a torrent with `count` files, written for another layout (its digest is
/// none of this layout's): the files were to go elsewhere, so it says nothing about where they are now.
fn header_of_another_layout(bytes: &[u8], count: usize) -> bool {
    bytes.len() >= HEADER_LEN
        && (bytes[..4] == *MAGIC || bytes[..4] == *PRE_RENAME_MAGIC)
        && bytes[4] == VERSION
        && bytes[5..9] == (count as u32).to_le_bytes()
}

struct JournalFile {
    file: File,
    state: Journal,
}

impl JournalFile {
    /// The journal at `path` of a layout whose [`Layout::placement_digest`] is `digest` (`legacy`: its
    /// [`Layout::digest`], which journals carried before). One written for another layout (other final paths, such as
    /// a leftover of a partial move before the torrent's files were renamed) is not this move's: it is started anew,
    /// and the move looks at the files where they are. One that is not a journal of this torrent at all is an error.
    ///
    /// One that carries `legacy` was written by an earlier build for this very layout: it is written again under
    /// `digest`, so a start trusts what it placed ([`TorrentHandle::look_staged`] knows only the placement digest of a
    /// partial move); kept under `legacy`, every start and every retry rechecked those files until the move ended.
    fn open(path: &Path, count: usize, digest: u64, legacy: u64) -> Result<Self> {
        let existing = match fs::read(path) {
            Ok(b) if header_matches(&b, count, legacy) && !header_matches(&b, count, digest) => {
                Some((b, legacy))
            }
            Ok(b) if header_of_another_layout(&b, count) && !header_matches(&b, count, digest) => None,
            Ok(b) if b.len() >= HEADER_LEN => Some((b, digest)),
            Ok(_) => None, // crashed while writing the header: nothing was moved yet
            Err(e) if is_not_found(&e) => None,
            Err(e) => return Err(StorageError::io(e)),
        };
        match existing {
            Some((bytes, found)) => {
                let mut state = Journal::decode(&bytes, count, found)?;
                if found != digest {
                    state.digest = digest;
                    rewrite(path, &state.encode()).map_err(StorageError::io)?;
                }
                let file = OpenOptions::new()
                    .append(true)
                    .open(path)
                    .map_err(StorageError::io)?;
                Ok(Self { file, state })
            }
            None => {
                if let Some(parent) = path.parent() {
                    fsutil::create_dirs_guarded(parent).map_err(StorageError::io)?;
                }
                let mut file = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(path)
                    .map_err(StorageError::io)?;
                file.write_all(&header(count, digest))
                    .map_err(StorageError::io)?;
                file.sync_all().map_err(StorageError::io)?;
                sync_parent(path).map_err(StorageError::io)?;
                Ok(Self {
                    file,
                    state: Journal::new(count, digest),
                })
            }
        }
    }

    fn record(&mut self, i: usize, st: u8, sync: bool) -> Result<()> {
        let mut rec = [0u8; RECORD_LEN];
        rec[..4].copy_from_slice(&(i as u32).to_le_bytes());
        rec[4] = st;
        // One write(2) on an O_APPEND fd: the record is either there or not.
        self.file.write_all(&rec).map_err(StorageError::io)?;
        if sync {
            self.file.sync_data().map_err(StorageError::io)?;
        }
        if let Some(s) = self.state.states.get_mut(i) {
            *s = (*s).max(st);
        }
        Ok(())
    }
}

/// Replaces the file at `path` with `bytes` whole: written aside and synced, then renamed over it (a crash leaves the old
/// file or the new one, never part of either).
fn rewrite(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut aside = path.as_os_str().to_owned();
    aside.push(".new");
    let aside = PathBuf::from(aside);
    let mut f = File::create(&aside)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&aside, path)?;
    sync_parent(path)
}

fn sync_parent(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => seedwell_platform::fs::sync_dir(p),
        _ => Ok(()),
    }
}

fn exists(p: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(p) {
        Ok(_) => Ok(true),
        Err(e) if is_not_found(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

struct Ctx<'a> {
    opts: &'a FinalizeOptions,
    step: u32,
}

impl Ctx<'_> {
    fn step(&mut self) -> Result<()> {
        let n = self.step;
        self.step += 1;
        match &self.opts.fault {
            Some(f) if !f(n) => Err(StorageError::Interrupted),
            _ => Ok(()),
        }
    }
}

fn copy_file(src: &Path, part: &Path, ctx: &mut Ctx<'_>) -> Result<()> {
    let mut input = File::open(src).map_err(StorageError::io)?;
    let mtime = input.metadata().and_then(|m| m.modified()).ok();
    let mut out = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(part)
        .map_err(StorageError::io)?;
    let mut buf = vec![0u8; COPY_CHUNK];
    loop {
        ctx.step()?;
        let n = input.read(&mut buf).map_err(StorageError::io)?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n]).map_err(StorageError::io)?;
    }
    // Extended attributes (Finder tags and comments), ACLs and mode go with the data.
    let _ = crate::fsutil::copy_metadata(&input, &out);
    // Keep the mtime so stored fingerprints stay valid after a cross-volume move.
    if let Some(m) = mtime {
        let _ = out.set_modified(m);
    }
    out.sync_all().map_err(StorageError::io)?;
    Ok(())
}

enum Moved {
    Renamed,
    Copied,
    AlreadyDone,
    EmptyCreated,
}

fn is_sharing_violation(e: &io::Error) -> bool {
    #[cfg(windows)]
    {
        e.kind() == io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5 | 32 | 33))
    }
    #[cfg(not(windows))]
    {
        let _ = e;
        false
    }
}

/// Removes `src` after `dst` is already live and marked placed. On Windows a concurrent reader
/// finishing `read_exact_at` on the old handle may hold the file open for a few milliseconds.
fn remove_old_source(src: &Path) -> io::Result<()> {
    for attempt in 0..50 {
        match fs::remove_file(src) {
            Ok(()) => return Ok(()),
            Err(e) if is_not_found(&e) => return Ok(()),
            Err(e) if is_sharing_violation(&e) && attempt + 1 < 50 => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) if is_sharing_violation(&e) => {
                // Destination is already live and journaled ST_DONE; leave cleanup for later
                // rather than failing an already-completed move.
                return Ok(());
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Removes empty parent directories of `file` strictly below `stop` (never removes `stop` itself).
fn prune_ancestors_below(file: &Path, stop: &Path) {
    let mut cur = file.parent();
    while let Some(dir) = cur {
        if dir == stop || !dir.starts_with(stop) {
            break;
        }
        if !crate::fsutil::remove_dir_if_empty(dir) {
            break;
        }
        cur = dir.parent();
    }
}

fn move_one(
    t: &TorrentShared,
    layout: &Layout,
    i: u32,
    j: &mut JournalFile,
    ctx: &mut Ctx<'_>,
) -> Result<Moved> {
    let (src, _) = t.resolve(layout, i, Location::Staging);
    let (dst, base) = t.resolve(layout, i, Location::Final);
    // A destination on a network drive that is disconnected answers with a network error here: `from_io` makes it
    // `MissingRoot` (the torrent waits for the drive), not a hard I/O error.
    let io = |e: io::Error| StorageError::from_io(i, e);
    let src_exists = exists(&src).map_err(io)?;
    let dst_exists = exists(&dst).map_err(io)?;
    let len = layout.file_len(i as usize);

    match (src_exists, dst_exists) {
        (false, true) => {
            let _gate = t.path_gate.write().unwrap_or_else(|p| p.into_inner());
            placed(t, layout, i, ctx.opts);
            return Ok(Moved::AlreadyDone);
        }
        (false, false) => {
            if len != 0 {
                return Err(StorageError::MissingData { file: i });
            }
        }
        (true, true) => {
            if j.state.is_started(i as usize)
                && fs::metadata(&dst).map_err(io)?.len() == fs::metadata(&src).map_err(io)?.len()
            {
                // Copy finished before the crash; flip reads to `dst` first, then remove `src`.
                ctx.step()?;
                {
                    let _gate = t.path_gate.write().unwrap_or_else(|p| p.into_inner());
                    placed(t, layout, i, ctx.opts);
                }
                remove_old_source(&src).map_err(io)?;
                return Ok(Moved::Copied);
            }
            return Err(StorageError::DestinationExists { file: i });
        }
        (true, false) => {}
    }

    // Parent directories of the destination: never rebuild a vanished root/volume.
    if let Some(b) = &base
        && !b.is_dir() {
            return Err(StorageError::MissingRoot);
        }
    if let Some(parent) = dst.parent() {
        ctx.step()?;
        // Not there (the folder, or its volume: unplugged, a network drive that cannot be reached): a missing root.
        // `io` keeps the file's index on any other error and makes an unreachable volume a missing root too.
        fsutil::create_dirs_guarded(parent).map_err(|e| if is_not_found(&e) { StorageError::MissingRoot } else { io(e) })?;
    }

    if !src_exists {
        // Zero-length file that was never created during the download.
        ctx.step()?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dst)
            .map_err(io)?;
        let _gate = t.path_gate.write().unwrap_or_else(|p| p.into_inner());
        placed(t, layout, i, ctx.opts);
        return Ok(Moved::EmptyCreated);
    }

    if !ctx.opts.force_copy {
        ctx.step()?;
        // Hold `path_gate` exclusively across `rename` + `mark_placed` so concurrent readers
        // (such as an active video stream) never observe a gap where the file is at neither path.
        // On Windows filesystems that forbid renaming an open file (FAT32/exFAT/SMB) or under a
        // transient AV scan, retry briefly and then fall back to the copy-and-flip path below so
        // concurrent streams never stall or break.
        for attempt in 0..20 {
            let outcome = {
                let _gate = t.path_gate.write().unwrap_or_else(|p| p.into_inner());
                t.disk.fds.invalidate(crate::fdcache::key(t.id, i));
                match fs::rename(&src, &dst) {
                    Ok(()) => {
                        placed(t, layout, i, ctx.opts);
                        return Ok(Moved::Renamed);
                    }
                    Err(e) => e,
                }
            };
            if outcome.kind() == io::ErrorKind::CrossesDevices {
                break;
            }
            if is_sharing_violation(&outcome) {
                if attempt + 1 < 20 {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                }
                break;
            }
            return Err(io(outcome));
        }
    }

    // Cross-volume: copy without holding `path_gate` so active streams keep reading `src` at full
    // speed, publish `dst` atomically, flip reads to `dst` under `path_gate`, then unlink `src`.
    ctx.step()?;
    j.record(i as usize, ST_STARTED, true)?;
    let part = fsutil::part_path(&dst);
    fsutil::remove_part(&dst).map_err(io)?;
    copy_file(&src, &part, ctx)?;
    ctx.step()?;
    fs::rename(&part, &dst).map_err(io)?;
    sync_parent(&dst).map_err(io)?;
    {
        let _gate = t.path_gate.write().unwrap_or_else(|p| p.into_inner());
        placed(t, layout, i, ctx.opts);
    }
    ctx.step()?;
    remove_old_source(&src).map_err(io)?;
    Ok(Moved::Copied)
}

/// Removes empty directories below `dir` (and `dir` itself if it ends up empty).
pub fn prune_empty_staging(dir: &Path) -> bool {
    prune_empty(dir)
}

/// Removes empty directories below `dir` (and `dir` itself if it ends up empty).
fn prune_empty(dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    let mut empty = true;
    for e in rd.flatten() {
        let p = e.path();
        let ft = e.file_type();
        if ft.as_ref().is_ok_and(|t| t.is_dir()) && prune_empty(&p) {
            continue;
        }
        if ft.is_ok_and(|t| t.is_file()) && crate::fsutil::is_finder_litter(&e.file_name()) {
            continue;
        }
        empty = false;
    }
    empty && crate::fsutil::remove_dir_if_empty(dir)
}

/// Room for the copies the move still has to make: the files still in the staging tree whose destination is on
/// another volume (every one with `force_copy`), per pool of free space ([`fsutil::space_pool_of_nearest_existing`]:
/// on the Mac the volumes of one APFS container share theirs). Checked before anything is copied, so a move that
/// cannot fit fails at once with the bytes it needs instead of leaving half a copy, and a retry that still cannot fit
/// costs a few `stat` calls. A file it cannot look at is left to the move, which says what is wrong with it (a missing
/// or unreachable volume) after moving the files before it.
///
/// A destination whose root is not there (its drive away) is [`StorageError::MissingRoot`] before any room is
/// counted: the nearest folder that exists is then another volume's.
///
/// A copy an earlier run left cut off (`<dst>.seedwell-part`) is discarded before its copy starts again, so its bytes
/// count as free: a 50 GB copy cut off at 49 GB on a disk with 60 GB free must not wait for room for good. When the
/// move does not fit even so, those parts are removed at once: they would only hold the user's space while it waits.
fn check_room(t: &TorrentShared, layout: &Layout, j: &Journal, opts: &FinalizeOptions) -> Result<()> {
    let files: Vec<u32> = (0..layout.file_count() as u32)
        .filter(|&i| !layout.file_is_padding(i as usize) && !j.is_done(i as usize))
        .collect();
    check_room_for(t, layout, &files, opts)
}

fn check_room_for(t: &TorrentShared, layout: &Layout, files: &[u32], opts: &FinalizeOptions) -> Result<()> {
    struct Pool {
        key: u64,
        need: u64,
        parts: u64,
        sample: PathBuf,
        with_parts: Vec<PathBuf>,
    }
    let mut pools: Vec<Pool> = Vec::new();
    for &i in files {
        if layout.file_is_padding(i as usize) {
            continue;
        }
        let (src, _) = t.resolve(layout, i, Location::Staging);
        let (dst, base) = t.resolve(layout, i, Location::Final);
        if !matches!((exists(&src), exists(&dst)), (Ok(true), Ok(false))) {
            continue;
        }
        // The destination's root is not there (its drive is away): the nearest folder that exists is on another volume
        // (the boot disk, for `/Volumes/<drive>/...`), whose room says nothing. The move waits for the drive, as it
        // would at its first file, never for room on a disk it does not go to.
        if base.as_ref().is_some_and(|b| !b.is_dir()) {
            return Err(StorageError::MissingRoot);
        }
        let parent = dst.parent().unwrap_or(&dst).to_path_buf();
        let (Ok(dev), Ok(src_dev)) = (fsutil::dev_of_nearest_existing(&parent), fsutil::dev_of_nearest_existing(&src)) else {
            continue;
        };
        if !opts.force_copy && src_dev == dev {
            continue;
        }
        let key = fsutil::space_pool_of_nearest_existing(&parent).unwrap_or(dev);
        let (len, part) = (layout.file_len(i as usize), fsutil::part_len(&dst));
        let pool = match pools.iter().position(|p| p.key == key) {
            Some(x) => &mut pools[x],
            None => {
                pools.push(Pool { key, need: 0, parts: 0, sample: parent, with_parts: Vec::new() });
                pools.last_mut().expect("just pushed")
            }
        };
        pool.need += len;
        pool.parts += part;
        if part > 0 {
            pool.with_parts.push(dst);
        }
    }
    for p in pools {
        let needed = p.need.saturating_add(opts.reserve_bytes);
        let free = match opts.free_space {
            Some(f) => f,
            None => match fsutil::available_space(&p.sample) {
                Ok(a) => a,
                Err(_) => continue,
            },
        };
        let available = free.saturating_add(p.parts);
        if available < needed {
            for d in &p.with_parts {
                let _ = fsutil::remove_part(d);
            }
            return Err(StorageError::InsufficientSpace { needed, available });
        }
    }
    Ok(())
}

/// File `i` is at its final place: reads, checks and writes of a torrent still staged go there.
fn placed(t: &TorrentShared, layout: &Layout, i: u32, opts: &FinalizeOptions) {
    t.mark_placed(i, layout.file_count());
    if let Some(f) = &opts.on_placed {
        f(i);
    }
}

fn run_finalize(
    t: &Arc<TorrentShared>,
    layout: &Arc<Layout>,
    journal_path: &Path,
    opts: &FinalizeOptions,
) -> Result<FinalizeReport> {
    let mut report = FinalizeReport::default();
    let staging = t.staging_root();
    if t.location() == Location::Final || staging.is_none() {
        // Nothing staged (already finalized, or no staging configured). Idempotent.
        let _ = fs::remove_file(journal_path);
        if let Some(extra) = &opts.extra_journal {
            let _ = fs::remove_file(extra);
        }
        t.set_location_final();
        return Ok(report);
    }
    let mut j = JournalFile::open(journal_path, layout.file_count(), layout.placement_digest(), layout.digest())?;
    check_room(t, layout, &j.state, opts)?;
    let mut ctx = Ctx { opts, step: 0 };
    for i in 0..layout.file_count() as u32 {
        if layout.file_is_padding(i as usize) {
            continue;
        }
        if j.state.is_done(i as usize) || t.is_placed(i as usize) {
            let (src, _) = t.resolve(layout, i, Location::Staging);
            let (dst, _) = t.resolve(layout, i, Location::Final);
            let io = |e: io::Error| StorageError::from_io(i, e);
            match (exists(&src).map_err(io)?, exists(&dst).map_err(io)?) {
                // A second copy in the staging tree of a file this move placed already (a recheck while the move
                // was cut off found it missing there and downloaded it again): the placed one stays, the copy goes,
                // so that nothing is left behind.
                (true, true) if fs::metadata(&dst).map_err(io)?.len() == layout.file_len(i as usize) => {
                    ctx.step()?;
                    {
                        let _gate = t.path_gate.write().unwrap_or_else(|p| p.into_inner());
                        placed(t, layout, i, opts);
                    }
                    remove_old_source(&src).map_err(io)?;
                    if !j.state.is_done(i as usize) {
                        j.record(i as usize, ST_DONE, false)?;
                    }
                    report.already_done += 1;
                    continue;
                }
                // The placed file was changed since (its length is wrong): `move_one` refuses to touch either.
                (true, true) => {}
                // The placed file is gone again but the staging tree has it: move it once more.
                (true, false) => {}
                _ => {
                    {
                        let _gate = t.path_gate.write().unwrap_or_else(|p| p.into_inner());
                        placed(t, layout, i, opts);
                    }
                    if !j.state.is_done(i as usize) {
                        j.record(i as usize, ST_DONE, false)?;
                    }
                    report.already_done += 1;
                    continue;
                }
            }
        }
        ctx.step()?;
        match move_one(t, layout, i, &mut j, &mut ctx)? {
            Moved::Renamed => report.renamed += 1,
            Moved::Copied => report.copied += 1,
            Moved::AlreadyDone => report.already_done += 1,
            Moved::EmptyCreated => report.empty_created += 1,
        }
        ctx.step()?;
        j.record(i as usize, ST_DONE, false)?;
    }
    ctx.step()?;
    {
        let _gate = t.path_gate.write().unwrap_or_else(|p| p.into_inner());
        t.set_location_final();
    }
    // Journal first (it may live inside the staging tree), then the now-empty staging tree. A
    // crash in between is harmless: a rerun finds every file at its destination.
    match fs::remove_file(journal_path) {
        Ok(()) => {}
        Err(e) if is_not_found(&e) => {}
        Err(e) => return Err(StorageError::io(e)),
    }
    if let Some(extra) = &opts.extra_journal {
        match fs::remove_file(extra) {
            Ok(()) => {}
            Err(e) if is_not_found(&e) => {}
            Err(e) => return Err(StorageError::io(e)),
        }
    }
    let _ = sync_parent(journal_path);
    if let Some(s) = staging {
        prune_empty(&s);
    }
    Ok(report)
}

/// Moves one completed file from staging to its final path without interrupting concurrent
/// reads/streams or writes to other files, records `ST_DONE` in `journal_path`, and prunes empty
/// staging subfolders strictly below the staging root.
fn run_move_file(
    t: &Arc<TorrentShared>,
    layout: &Arc<Layout>,
    i: u32,
    journal_path: &Path,
    opts: &FinalizeOptions,
) -> Result<bool> {
    let Some(staging) = t.staging_root() else {
        return Ok(false);
    };
    if t.location() == Location::Final || layout.file_is_padding(i as usize) || t.is_placed(i as usize) {
        return Ok(false);
    }
    let mut j = JournalFile::open(journal_path, layout.file_count(), layout.placement_digest(), layout.digest())?;
    let (src, _) = t.resolve(layout, i, Location::Staging);
    let (dst, _) = t.resolve(layout, i, Location::Final);
    let io = |e: io::Error| StorageError::from_io(i, e);
    if j.state.is_done(i as usize) {
        match (exists(&src).map_err(io)?, exists(&dst).map_err(io)?) {
            (true, true) if fs::metadata(&dst).map_err(io)?.len() == layout.file_len(i as usize) => {
                {
                    let _gate = t.path_gate.write().unwrap_or_else(|p| p.into_inner());
                    placed(t, layout, i, opts);
                }
                remove_old_source(&src).map_err(io)?;
                prune_ancestors_below(&src, &staging);
                return Ok(true);
            }
            (false, true) => {
                let _gate = t.path_gate.write().unwrap_or_else(|p| p.into_inner());
                placed(t, layout, i, opts);
                return Ok(true);
            }
            _ => {}
        }
    }
    check_room_for(t, layout, &[i], opts)?;
    let mut ctx = Ctx { opts, step: 0 };
    move_one(t, layout, i, &mut j, &mut ctx)?;
    j.record(i as usize, ST_DONE, false)?;
    prune_ancestors_below(&src, &staging);
    Ok(true)
}

/// Writes a clean partial-move journal recording every file index `i` where `placed[i]` is `true`.
/// Replaces any previous journal at `journal_path` atomically.
pub fn write_placed_journal(
    journal_path: &Path,
    file_count: usize,
    placement_digest: u64,
    placed: &[bool],
) -> Result<()> {
    if let Some(parent) = journal_path.parent() {
        fsutil::create_dirs_guarded(parent).map_err(StorageError::io)?;
    }
    let mut j = Journal::new(file_count, placement_digest);
    for (i, &p) in placed.iter().enumerate().take(file_count) {
        if p {
            j.states[i] = ST_DONE;
        }
    }
    let tmp = fsutil::part_path(journal_path);
    let res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new().create(true).truncate(true).write(true).open(&tmp)?;
        f.write_all(&j.encode())?;
        f.sync_all()?;
        drop(f);
        // Atomic replace on Unix and Windows (`std::fs::rename` uses replace semantics), never
        // leaving a window where the journal is absent on crash.
        fs::rename(&tmp, journal_path)?;
        let _ = sync_parent(journal_path);
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.map_err(StorageError::io)
}

/// Where a staged torrent's file is, for a start that would rather not rehash ([`TorrentHandle::look_staged`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StagedFile {
    /// In the incomplete folder at its full length (or padding, or empty: the move creates it).
    Staged,
    /// At its final place at its full length, and a move journal says the move put it there.
    Placed,
    /// Something is there that is not trusted without a recheck: a file of the wrong length, or a file at the final
    /// place that no journal says the move put there (it may be someone else's: [`StagedLook::adopting`]).
    Unsure,
    /// In neither place.
    Missing,
}

/// What [`TorrentHandle::look_staged`] found, by file index.
#[derive(Clone, Debug, Default)]
pub struct StagedLook {
    /// Each file's place.
    pub files: Vec<StagedFile>,
    /// The files only found at their final place without a journal saying the move put them there: a recheck looks at
    /// them there, and keeps them only when every piece of theirs verifies ([`TorrentHandle::set_placed`]); otherwise
    /// they are someone else's, never read, written or adopted by the move.
    pub adopting: Vec<bool>,
    /// Length of each file in the staging folder when it exists there (`None` when absent). Lets
    /// resume validation trust a shrunk boundary-only edge file whose verified slice sits at the
    /// start of the file without forcing a recheck.
    pub staged_lens: Vec<Option<u64>>,
    /// Length of each file at its final path when it exists there (`None` when absent).
    pub final_lens: Vec<Option<u64>>,
}

/// The files a move journal records as placed (empty when it is missing, unreadable, or written for another layout:
/// other final paths). `digests`: the ones a journal of this layout may carry.
fn journal_done(path: &Path, count: usize, digests: &[u64]) -> Vec<bool> {
    let Ok(b) = fs::read(path) else { return Vec::new() };
    let Some(&d) = digests.iter().find(|d| header_matches(&b, count, **d)) else { return Vec::new() };
    Journal::decode(&b, count, d).map(|j| (0..count).map(|i| j.is_done(i)).collect()).unwrap_or_default()
}

fn look_staged_now(t: &TorrentShared, layout: &Layout, journal: &Path, partial: Option<&Path>) -> Result<StagedLook> {
    let n = layout.file_count();
    // A partial move's layout leaves the skipped files out as padding: its placement digest is the whole torrent's.
    // (A partial journal written before journals carried it is not trusted: what it placed is rechecked once.)
    let place = layout.placement_digest();
    let full = journal_done(journal, n, &[place, layout.digest()]);
    let part = partial.map(|p| journal_done(p, n, &[place])).unwrap_or_default();
    let mut out = StagedLook {
        files: Vec::with_capacity(n),
        adopting: vec![false; n],
        staged_lens: vec![None; n],
        final_lens: vec![None; n],
    };
    let mut placed = vec![false; n];
    #[allow(clippy::needless_range_loop)]
    for i in 0..n {
        if layout.file_is_padding(i) {
            out.files.push(StagedFile::Staged);
            continue;
        }
        let len = layout.file_len(i);
        let size = |p: &Path| match fs::metadata(p) {
            Ok(m) => Ok(Some(m.len())),
            Err(e) if is_not_found(&e) => Ok(None),
            Err(e) => Err(StorageError::from_io(i as u32, e)),
        };
        let staged = size(&t.resolve(layout, i as u32, Location::Staging).0)?;
        let fin = size(&t.resolve(layout, i as u32, Location::Final).0)?;
        out.staged_lens[i] = staged;
        out.final_lens[i] = fin;
        let done = full.get(i).copied().unwrap_or(false) || part.get(i).copied().unwrap_or(false);
        let f = match (staged, fin) {
            // The move removes a placed file's staging copy (a recheck may have downloaded one again).
            (_, Some(l)) if done && l == len => {
                placed[i] = true;
                StagedFile::Placed
            }
            (Some(l), _) if l == len => StagedFile::Staged,
            (None, None) if len == 0 => StagedFile::Staged,
            (None, None) => StagedFile::Missing,
            (None, Some(_)) => {
                placed[i] = true;
                out.adopting[i] = true;
                StagedFile::Unsure
            }
            (Some(_), _) => StagedFile::Unsure,
        };
        out.files.push(f);
    }
    t.set_placed_files(placed);
    Ok(out)
}

impl TorrentHandle {
    /// Where each file of a staged torrent is (a finished download whose move did not finish, or any staged torrent
    /// that starts): in the incomplete folder, at its final place where a move journal (`journal`, and a partial
    /// move's `partial`) says the move put it, or neither. Every file must have its full length to count; anything
    /// else is [`StagedFile::Unsure`] and needs a recheck. Sets [`TorrentHandle::set_placed`] to the placed files and
    /// the ones to adopt, so a recheck looks for each file where it is.
    pub fn look_staged(&self, journal: PathBuf, partial: Option<PathBuf>) -> Result<Pending<StagedLook>> {
        let t = self.shared().clone();
        let layout = self.layout()?;
        self.maint(move || look_staged_now(&t, &layout, &journal, partial.as_deref()))
    }

    /// Checks whether the destination volume(s) have room (including `opts.reserve_bytes`) for all
    /// cross-volume copies among `files` before moving any of them, running off the caller's thread
    /// on the maintenance pool.
    pub fn check_move_room(&self, files: Vec<u32>, opts: FinalizeOptions) -> Result<Pending<()>> {
        let t = self.shared().clone();
        let layout = self.layout()?;
        self.maint(move || check_room_for(&t, &layout, &files, &opts))
    }

    /// Moves one finished file `file` from staging to its final path while the torrent stays in
    /// [`Location::Staging`], without interrupting concurrent reads/streams on this file or writes
    /// to other files.
    ///
    /// * Same-volume: holds `path_gate` exclusively across `rename` + `mark_placed`, so active
    ///   readers (such as a video stream) never see the file vanish between the two paths.
    /// * Cross-volume: copies without holding `path_gate` (active readers read the staging file at
    ///   full speed), publishes `<dst>` atomically, flips reads to `<dst>` under `path_gate`, then
    ///   removes the staging copy.
    ///
    /// Records `ST_DONE` in `journal_path` so a restart knows the file is placed at its final path
    /// without rehashing. Returns `Ok(true)` if the file was moved or newly marked placed,
    /// `Ok(false)` if it was already at its final path or padding.
    pub fn move_file_to_final(
        &self,
        file: u32,
        journal_path: PathBuf,
        opts: FinalizeOptions,
    ) -> Result<Pending<bool>> {
        let t = self.shared().clone();
        let layout = self.layout()?;
        self.maint(move || run_move_file(&t, &layout, file, &journal_path, &opts))
    }

    /// Moves every file from the staging tree to its final path (SPEC §7A.3) and then switches
    /// the torrent to [`Location::Final`].
    ///
    /// Safe to call again after a crash with the same `journal_path`: it resumes where the
    /// interrupted run stopped. Never overwrites existing destination files. Switch the torrent to
    /// [`Mode::Seed`](crate::Mode) afterwards.
    pub fn finalize(
        &self,
        journal_path: PathBuf,
        opts: FinalizeOptions,
    ) -> Result<Pending<FinalizeReport>> {
        let t = self.shared().clone();
        let layout = self.layout()?;
        self.maint(move || run_finalize(&t, &layout, &journal_path, &opts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_codec_and_torn_tail() {
        let mut j = Journal::new(4, 77);
        j.states[1] = ST_STARTED;
        j.states[3] = ST_DONE;
        let mut bytes = j.encode();
        assert_eq!(Journal::decode(&bytes, 4, 77).unwrap(), j);
        bytes.extend_from_slice(&[1, 0]); // torn record
        assert_eq!(Journal::decode(&bytes, 4, 77).unwrap(), j);
        assert!(Journal::decode(&bytes, 5, 77).is_err());
        assert!(Journal::decode(&bytes, 4, 78).is_err());
        assert!(Journal::decode(&bytes[..5], 4, 77).is_err());
        let mut bad = j.encode();
        bad.extend_from_slice(&[9, 0, 0, 0, 2]); // index out of range
        assert!(Journal::decode(&bad, 4, 77).is_err());
    }
}
