//! The puller: makes the disk match the current versions, safely (SPEC §7G.2).
//!
//! For every step of the [`plan`](crate::plan):
//! - **check first:** the path must still be what our record says (same stamp), or absent when we
//!   have nothing. Anything else is a local change the scanner has not seen yet: the step is skipped
//!   and the path handed back for a scan, so it becomes a conflict instead of being overwritten;
//! - **build aside:** a file is built in `.seedwell.<name>.tmp` next to it, from a clone of the old
//!   version, local chunks and peers, every chunk checked against its SHA-256, its data on the medium before the
//!   rename: behind a write barrier ([`FileHandle::sync_barrier`]) when the round built it, and when a job built it
//!   apart ([`crate::lazy::build_chunks`], synced without order) after a full flush made since, one for every file
//!   finished before it ([`crate::lazy::Streams`]'s `flushed`);
//! - **check again, then swap:** right before the rename the target is checked once more;
//! - **keep what is replaced:** the old version goes to the archive (a hard link, or a rename for a
//!   delete), a losing concurrent version becomes a conflict copy.
//!
//! **Recording.** A finished step's record waits: every [`COMMIT_EVERY`] steps (or [`COMMIT_BYTES`] of files), at
//! the end of the round, and before a step on a path with a waiting record, the directories the steps changed are
//! made durable, then the records are committed in one batch. Each directory is handed to its drive without order
//! ([`Fs::sync_dir_unordered`], a plain `fsync` on macOS), then one full flush on each drive they are on
//! ([`Fs::full_flush`], `F_FULLFSYNC`, which also makes every file behind a barrier durable) makes them all durable
//! at once. So a record is never ahead of the disk (a crash could otherwise undo a rename the index already holds,
//! and the next scan would read the missing file as the user deleting it). A crash before the commit loses only
//! records, and the scanner recognises a finished-but-unrecorded file as the version it was built from (`scan.rs`).
//! One full flush per drive per batch, not per directory or file: a full flush costs 5 to 20 ms on a Mac's SSD
//! whatever it writes (15 ms on a USB SSD, where a barrier costs as much), a plain `fsync` 0.2 ms.
//!
//! **Placing rounds.** A round over every need ([`Puller::pull`]) reads and checks every pending path. Once jobs
//! fetched files with the core let go, [`Puller::place`] runs the same steps over just the paths whose downloads have
//! finished: a round placing ten files of a hundred thousand pending costs ten files' work.
//!
//! **The known window.** Between the check right before the swap and the rename itself, a save by
//! the user (an app's own atomic rename onto the file) is replaced by the pulled version; an in-place
//! write lands in the archived old version, which shares the file. The window is a few system calls
//! long. Closing it needs `renamex_np(RENAME_SWAP)` and a check of what was swapped out (unsafe FFI),
//! which is not worth it now.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;

use sha2::{Digest, Sha256};
use seedwell_sync_proto::ids::ShortId;
use seedwell_sync_proto::model::{Causality, ChunkRef, FileInfo, FileKind, STATE_DIR, SignedFile, Version};

use crate::chunk;
use crate::clock::{self, Clock};
use crate::conflict;
use crate::fs::{FileHandle, Fs, Meta};
use crate::global::Need;
use crate::index::{Batch, IndexStore, LocalRecord, NeedRecord, Stamp, TierMemo, offsets};
use crate::plan::{self, Step};
use crate::scan::Signer;

/// One chunk to fetch from peers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkRequest {
    /// The path (wire form) in the version being taken.
    pub path: String,
    /// Where the chunk starts in that version.
    pub offset: u64,
    /// Its length.
    pub len: u32,
    /// Its SHA-256.
    pub hash: [u8; 32],
    /// Devices that hold the version.
    pub holders: Vec<ShortId>,
}

/// Why a chunk could not be fetched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchError {
    /// No connected device has it now: try again when one connects.
    Unavailable,
    /// A device sent data that does not match the hash (it is told, and asked no more for this file).
    Corrupt(ShortId),
    /// The transfer failed (timeout, closed connection).
    Failed(String),
}

/// One piece of an unhashed file, asked of a device that holds it (its maker): SPEC §7G.11, *hashed when first fetched*.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamAsk {
    /// The path (wire form).
    pub path: String,
    /// The unhashed version.
    pub version: Version,
    /// Where the piece starts: 0, or where the last one ended.
    pub offset: u64,
    /// Its length (the last piece: what is left).
    pub len: u32,
    /// The version's maker: the one device that can stream it (it signs the hashed form). Another holder of the
    /// unhashed form is never asked.
    pub maker: ShortId,
}

/// A piece that came ([`ChunkSource::stream`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamGot {
    /// The bytes.
    pub data: Vec<u8>,
    /// The chunks that ended inside the bytes sent so far, not sent before.
    pub chunks: Vec<ChunkRef>,
    /// With the last piece: the maker's signature of the version with the chunks that came in all the pieces.
    pub sig: Option<[u8; 64]>,
}

/// Why a piece of a stream did not come ([`ChunkSource::stream`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamFail {
    /// The maker is not connected, or its answer did not come in time: the same piece is asked again later (what
    /// came so far is kept, [`crate::lazy::Resume`]).
    Unavailable,
    /// The maker has no read of the file where this one was (it started again, or let the read go): start again
    /// from the first byte.
    Restart,
    /// The file changed on its maker since it was listed or while it was read: nothing of it is kept.
    Changed,
    /// It failed otherwise.
    Failed(String),
}

/// Bytes asked for in one piece of a stream.
pub const STREAM_PIECE: u32 = seedwell_sync_proto::msg::STREAM_PIECE;

/// Fetches chunks from peers. Blocking; an implementation fetches the requests of one call in parallel.
pub trait ChunkSource: Sync {
    /// The next piece of an unhashed file, from its maker (`ask.maker`: it hashes the file as it reads it to us).
    fn stream(&self, ask: &StreamAsk) -> Result<StreamGot, StreamFail> {
        let _ = ask;
        Err(StreamFail::Unavailable)
    }

    /// The bytes to ask for in the next call to [`Self::fetch_each`] of chunks that `holders` have, at most `max`: as
    /// much as the link to them carries in a few seconds, so a window never holds up what comes after it (a file a host
    /// asks for, given way to between windows) for longer than that. The default: `max`.
    fn window(&self, holders: &[ShortId], max: u64) -> u64 {
        let _ = holders;
        max
    }

    /// One result per request, in order.
    fn fetch(&self, reqs: &[ChunkRequest]) -> Vec<Result<Vec<u8>, FetchError>>;

    /// The same results, each handed to `got` (with its request's index) in order as soon as it and those before it
    /// are known, before the call returns: the puller writes each chunk as it comes, so a fetch's partial file grows
    /// while a window that takes long (a slow link, a big file) is still on its way (SPEC §7G.11: a host shows how far
    /// a fetch is). The default hands them over once [`Self::fetch`] is done.
    fn fetch_each(&self, reqs: &[ChunkRequest], got: &mut dyn FnMut(usize, Result<Vec<u8>, FetchError>)) {
        for (i, r) in self.fetch(reqs).into_iter().enumerate() {
            got(i, r);
        }
    }
}

/// What a pull round did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PullReport {
    /// Steps finished.
    pub done: u64,
    /// Bytes fetched from peers.
    pub fetched_bytes: u64,
    /// Bytes copied from local files instead of fetched.
    pub reused_bytes: u64,
    /// Paths that changed on disk since they were scanned: scan them, then pull again.
    pub rescan: Vec<String>,
    /// Steps waiting for a device that has the data.
    pub waiting: u64,
    /// Steps that failed, and why (retried later).
    pub failed: Vec<(String, String)>,
    /// Steps this system cannot do (a symbolic link where this user may not make one). Not retried
    /// while the path's version stays the same: see [`Puller::unsupported`].
    pub unsupported: Vec<Unsupported>,
    /// Conflict copies made (their paths).
    pub conflicts: Vec<String>,
    /// Needed files no device announces held (to see whether they are unavailable).
    pub holderless: Vec<String>,
    /// Paths whose delete this device holds for its user ([`Puller::held`]) and that another device deleted too: that
    /// delete is taken, so they are held no more.
    pub released: Vec<String>,
    /// The round ended before its last step ([`Puller::end_early`]): what it did is recorded, the rest is a later
    /// round's.
    pub ended_early: bool,
    /// The steps of [`Puller::retrying`] it took (tried again; unsupported again, they are in `unsupported`).
    pub tried_again: Vec<String>,
}

/// A step this system cannot do, at the version it was tried at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsupported {
    /// The path.
    pub path: String,
    /// The version that was wanted.
    pub version: Version,
    /// Why, for the folder's issues.
    pub why: String,
}

/// Everything a pull needs.
pub struct Puller<'a> {
    /// The folder on disk.
    pub fs: &'a dyn Fs,
    /// This device.
    pub me: ShortId,
    /// Signs this device's versions (conflict copies). `None` on a read-only device.
    pub signer: Option<&'a dyn Signer>,
    /// Peers.
    pub source: &'a dyn ChunkSource,
    /// Checks a signed version (its writer's signature): the hashed form of an unhashed version that came with its
    /// last piece is taken only so.
    pub verify: &'a dyn Fn(&SignedFile) -> bool,
    /// Time.
    pub clock: &'a dyn Clock,
    /// Names devices for conflict copies (`None` = the first group of the device id is used).
    pub device_name: &'a dyn Fn(ShortId) -> String,
    /// The folder is case-insensitive: refuse a new name that differs only in case from an existing one.
    pub case_insensitive: bool,
    /// The disk keeps the executable bit (see [`crate::folder::FolderConfig::exec_bits`]).
    pub exec_bits: bool,
    /// Archive replaced and deleted versions.
    pub archive: bool,
    /// Most bytes asked of the source in one call (the source may ask fewer: [`ChunkSource::window`]).
    pub window: u64,
    /// Steps found unsupported before, by path: skipped (and reported again) while the wanted version
    /// is the same one.
    pub unsupported: &'a BTreeMap<String, Unsupported>,
    /// Steps found unsupported before that a scan let go of, to try again ([`PullReport::tried_again`]).
    pub retrying: &'a BTreeMap<String, Unsupported>,
    /// This device joins with write access but is not admitted yet ([`crate::folder::FolderCore::set_awaiting_write`]):
    /// its own changes (invalid records) become its versions once it may sign, so a step over one waits instead of
    /// keeping it as a read-only device's conflict copy.
    pub awaiting_write: bool,
    /// An on-demand folder (SPEC §7G.11): says whether a file's content is wanted on this device (below a folder kept
    /// here). A file not wanted, not asked for and not held here is taken as its version alone, without content
    /// (a dataless record). `None`: every file is fetched.
    pub on_demand: Option<&'a dyn Fn(&str) -> bool>,
    /// On demand: the online-only files by content, kept from round to round (start with `Default::default()`).
    pub online_only: Option<&'a RefCell<OnlineOnly>>,
    /// The streams of unhashed files, kept from round to round ([`crate::lazy::Streams`]): a round notes what it
    /// wants streamed and places what came, and never streams itself. `None`: an unhashed file waits.
    pub streams: Option<&'a std::sync::Mutex<crate::lazy::Streams>>,
    /// Peers' chunks of a hashed file are fetched with the core let go too ([`crate::lazy::ChunkJob`]): a round reuses
    /// what is here, notes what must come from peers as a job and goes on; the next round after the job places the
    /// file. Off: a round fetches them itself (needs `streams` on).
    pub fetch_apart: bool,
    /// Devices that are no members any more: no source (a need only they hold is reported holderless).
    pub not_members: &'a std::collections::BTreeSet<ShortId>,
    /// What this device ignores: a directory another device deleted goes here too when all that is left in it is
    /// ignored and deletable (`(?d)`, or OS metadata); other ignored files there keep it (said once, as unsupported).
    pub ignore: &'a crate::ignore::Ignore,
    /// The deletes this device holds for its user (SPEC §7G.2, *Mass deletes*; [`crate::guard`]): paths whose record says
    /// they are here and that are gone from disk. Nothing is made, fetched or renamed there or below while they are
    /// held, so no file the user deleted comes back while the user decides; another device's delete there is taken
    /// (the file is gone here too). Empty: nothing held.
    pub held: &'a BTreeSet<String>,
    /// Paths scans found gone that the folder has not decided over yet ([`crate::folder::FolderCore::settle_deletes`]):
    /// left alone as held ones are, so a pull before the decision neither brings them back nor asks for a scan of each
    /// (which would decide over it alone).
    pub gone: &'a BTreeSet<String>,
    /// Asked after every [`END_EARLY_EVERY`] steps a round ran: true ends the round there, all it did recorded, the
    /// rest a later round's ([`PullReport::ended_early`], [`crate::folder::FolderCore::set_round_end`]). `None`: a round
    /// goes to its end.
    pub end_early: Option<&'a (dyn Fn() -> bool + Send + Sync)>,
    /// Records waiting for their directories to be durable (start with `Default::default()`).
    pub(crate) round: RefCell<Round>,
}

/// Records of finished steps not committed yet, and the directories to make durable first.
#[derive(Default)]
pub(crate) struct Round {
    records: Vec<LocalRecord>,
    paths: BTreeSet<String>,
    /// Each directory changed, with a path in it (for [`Fs::full_flush`], which flushes the drive a path is on).
    dirs: BTreeMap<String, String>,
    /// Bytes of the files placed whose records wait.
    bytes: u64,
    /// The listings [`Puller::case_clash`] read, by directory: kept for the whole round (a `Puller` is one round), so a
    /// folder of n new files is read once, not n times. Not cleared by a commit.
    listings: std::collections::BTreeMap<String, Listing>,
}

/// A directory's names as a round last knew them, for the case-clash check in O(1) per name.
#[derive(Default)]
struct Listing {
    /// Every name, in the order the disk gave them (later additions last).
    raw: Vec<String>,
    /// The names as they go on the wire.
    wire: std::collections::HashSet<String>,
    /// Case-folded key of a wire name, to the raw names that have it.
    by_key: std::collections::HashMap<String, Vec<String>>,
}

impl Listing {
    fn add(&mut self, n: &str) {
        let w = crate::path::wire_name(n);
        if !self.wire.insert(w.clone()) {
            return;
        }
        self.by_key.entry(crate::path::key(&w, true)).or_default().push(n.to_string());
        self.raw.push(n.to_string());
    }
}

/// The needs a round was planned from: every one (a full round), or only some ([`Puller::place`]), where a step that
/// asks about another path reads that path's need from the store.
struct Planned {
    needs: BTreeMap<String, NeedRecord>,
    all: bool,
}

/// What is left on this device in a directory another device deleted ([`Puller::leftover`]).
enum Leftover {
    /// Only ignored paths whose deciding line says deletable: they go with the directory (path, is a directory).
    Deletable(Vec<(String, bool)>),
    /// Ignored paths, and this one of them is not deletable: the directory stays.
    Ignored(String),
    /// Something this device syncs, or has not scanned yet.
    Other,
}

/// Steps whose records may wait before they are committed in one batch. Each batch costs one full flush per drive
/// (after a plain `fsync` of each directory it changed) and one commit of the index, so a small batch of small files is
/// dominated by them (15 ms on a USB SSD, for files that take a fraction of a millisecond to place). A bigger batch
/// risks nothing more: a crash before its commit loses only records, and the next scan recognises each finished file
/// as the version it was built from (`scan.rs`), at the cost of reading it again. That reading is what bounds a batch
/// ([`COMMIT_BYTES`] too), not durability.
pub const COMMIT_EVERY: usize = 1024;
/// A round asks [`Puller::end_early`] after every this many steps it ran (steps left alone are not counted).
pub const END_EARLY_EVERY: usize = 256;
/// Bytes of placed files whose records may wait: what a crash before the commit makes the next scan read again.
pub const COMMIT_BYTES: u64 = 1 << 30;

/// The issue of a folder another device deleted that stays here because `q`, below it, is ignored on this device and not
/// deletable (SPEC §7G.2, *Deletable*). On-demand folders say the same of a folder their host keeps (§7G.11).
pub fn kept_words(q: &str) -> String {
    format!("kept: \"{q}\" is ignored on this device; a (?d) in front of its line in .seedwellignore lets it go with the folder")
}

/// A step that did not run, and why.
enum Skip {
    Rescan,
    Waiting,
    Failed(String),
    /// The system cannot do it; trying again would fail the same way.
    Unsupported(String),
}

impl From<io::Error> for Skip {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::Unsupported {
            Skip::Unsupported(e.to_string())
        } else {
            Skip::Failed(e.to_string())
        }
    }
}

fn stamp_of(m: &Meta) -> Stamp {
    Stamp { size: m.size, mtime_ns: m.mtime_ns, ctime_ns: m.ctime_ns, inode: m.inode }
}

fn parent(p: &str) -> &str {
    p.rfind('/').map_or("", |i| &p[..i])
}

fn name(p: &str) -> &str {
    p.rfind('/').map_or(p, |i| &p[i + 1..])
}

/// The temp file a stream of an unhashed version builds (SPEC §7G.11), beside `p`: its own, apart from
/// [`temp_path`], since it is written with the folder's core let go while a round may build `p` another way.
pub fn stream_temp_path(p: &str) -> String {
    let n = name(p);
    let tmp = if n.len() + 21 <= 255 {
        format!(".seedwell.{n}.stream.tmp")
    } else {
        let h = Sha256::digest(n.as_bytes());
        let hex: String = h[..16].iter().map(|b| format!("{b:02x}")).collect();
        format!(".seedwell.{hex}.stream.tmp")
    };
    match parent(p) {
        "" => tmp,
        dir => format!("{dir}/{tmp}"),
    }
}

/// `.seedwell.<name>.tmp` beside `p`; a hash stands in for names too long to fit.
pub fn temp_path(p: &str) -> String {
    let n = name(p);
    let tmp = if n.len() + 14 <= 255 {
        format!(".seedwell.{n}.tmp")
    } else {
        let h = Sha256::digest(n.as_bytes());
        let hex: String = h[..16].iter().map(|b| format!("{b:02x}")).collect();
        format!(".seedwell.{hex}.tmp")
    };
    match parent(p) {
        "" => tmp,
        dir => format!("{dir}/{tmp}"),
    }
}

/// A temp file of ours (`.seedwell.<name>.tmp`).
fn is_temp(name: &str) -> bool {
    name.starts_with(".seedwell.") && name.ends_with(".tmp")
}

/// What makes two files the same content (so a rename can stand in for a fetch, as the plan matches them): a digest of
/// it, so the lookup keeps 32 bytes per file, not its chunk list.
type ContentKey = [u8; 32];

/// An on-demand folder's online-only files by content (to find the new name of content a delete would remove), kept
/// up to date from the index's sequence numbers: read in full once, then only the records changed since. Every
/// dataless record is in it, asked for or not (`want` changes no sequence), so it is exact.
#[derive(Default)]
pub struct OnlineOnly {
    seq: u64,
    by_key: HashMap<ContentKey, BTreeSet<String>>,
    key_of: HashMap<String, ContentKey>,
}

impl OnlineOnly {
    fn forget(&mut self, path: &str) {
        if let Some(k) = self.key_of.remove(path)
            && let Some(set) = self.by_key.get_mut(&k)
        {
            set.remove(path);
            if set.is_empty() {
                self.by_key.remove(&k);
            }
        }
    }

    fn catch_up(&mut self, store: &dyn IndexStore) -> io::Result<()> {
        loop {
            let page = store.local_since(self.seq, 1000)?;
            let Some(last) = page.last().map(|r| r.sequence) else { return Ok(()) };
            for r in page {
                let path = r.file.info.path.clone();
                self.forget(&path);
                if r.dataless && !r.file.info.deleted && r.file.info.kind == FileKind::File {
                    let k = content_key(&r.file.info);
                    self.by_key.entry(k).or_default().insert(path.clone());
                    self.key_of.insert(path, k);
                }
            }
            self.seq = last;
        }
    }
}

fn content_key(i: &FileInfo) -> ContentKey {
    i.content_digest()
}

/// Says the record that something is on disk? A read-only device's own change keeps the version it
/// had received (invalid), so there the stamp tells: none for its local delete (nothing there, like a
/// tombstone), one for its own file, also over a received delete.
pub(crate) fn holds(rec: &LocalRecord) -> bool {
    if rec.dataless {
        false
    } else if rec.invalid {
        rec.stamp.is_some()
    } else {
        !rec.file.info.deleted
    }
}

/// Does the disk at `rel` still hold what `rec` says (or nothing, when we have no record)?
fn matches_record(meta: Option<&Meta>, rec: Option<&LocalRecord>) -> bool {
    let live = rec.filter(|r| holds(r));
    match (meta, live) {
        (None, None) => true,
        (Some(_), None) | (None, Some(_)) => false,
        (Some(m), Some(r)) => match (m.kind, r.file.info.kind) {
            (FileKind::Dir, FileKind::Dir) => true,
            (a, b) if a != b => false,
            _ => r.stamp == Some(stamp_of(m)),
        },
    }
}

impl Puller<'_> {
    /// One round over everything the folder needs. Call again while it makes progress (`done > 0`).
    pub fn pull(&self, store: &mut dyn IndexStore) -> io::Result<PullReport> {
        // Without the marker the folder is not there (an unmounted disk): writing would fill the empty
        // mount point, and the archive would create a marker there that makes the next scan read every
        // file as deleted. Same rule as the scanner.
        self.marker()?;
        let mut needs = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let page = store.needs(after.as_deref(), 1000)?;
            let Some((last, _)) = page.last().cloned() else { break };
            needs.extend(page);
            after = Some(last);
        }
        // Every need is read: whatever jobs ended so far, this round looks at their paths (a placing round asks no more).
        // Their marks go once it is over: all of them when it went to its end; when it ended early, only those of the
        // steps it took (each as it takes it, `round_over`), the rest left for a placing round (`ready`).
        let ended = self.streams.map(|s| crate::lazy::lock(s).ended.clone()).unwrap_or_default();
        let report = self.round_over(store, needs, true)?;
        if !report.ended_early
            && let Some(s) = self.streams
        {
            crate::lazy::lock(s).ended.retain(|p| !ended.contains(p));
        }
        Ok(report)
    }

    /// A placing round: the steps a full round ([`Self::pull`]) would run, with every check it makes, over `paths`
    /// alone, the files whose downloads finished with the core let go ([`crate::lazy::Streams::ready`]). Each is looked
    /// up in the store as it is now and taken only while it still wants a file's content (a version that changed
    /// meanwhile is noted as a job again, as a full round notes it; a delete, or anything other than a file, waits for
    /// the full round its change starts), with the directories above it that are still needed, so they are made first
    /// as a full round's plan makes them. The report and the records are a full round's. Costs what `paths` cost, not
    /// what is pending.
    ///
    /// Not for the ignore file: a full round takes it first and ends there (the caller runs one while it is needed).
    pub fn place(&self, store: &mut dyn IndexStore, paths: &[String]) -> io::Result<PullReport> {
        self.marker()?;
        let content = |n: &NeedRecord, kind: FileKind| {
            n.file.info.kind == kind && !n.file.info.deleted && matches!(n.need, Need::Take | Need::TakeOverConflict | Need::Repair)
        };
        let mut needs = Vec::new();
        let mut above = BTreeSet::new();
        for p in paths {
            let Some(n) = store.need(p)?.filter(|n| content(n, FileKind::File)) else {
                // Nothing to place there any more (its change starts a full round): looked at.
                self.looked_at(p);
                continue;
            };
            // (A directory seen once was walked up from then: those above it are seen too.)
            let mut at = parent(p);
            while !at.is_empty() && above.insert(at.to_string()) {
                if let Some(d) = store.need(at)?.filter(|d| content(d, FileKind::Dir)) {
                    needs.push((at.to_string(), d));
                }
                at = parent(at);
            }
            needs.push((p.clone(), n));
        }
        needs.sort_by(|a, b| a.0.cmp(&b.0));
        needs.dedup_by(|a, b| a.0 == b.0);
        self.round_over(store, needs, false)
    }

    /// One round over `needs`: all the folder has (`all`), or some ([`Self::place`]).
    fn round_over(&self, store: &mut dyn IndexStore, mut needs: Vec<(String, NeedRecord)>, all: bool) -> io::Result<PullReport> {
        let mut report = PullReport::default();
        if let Some(wanted) = self.on_demand {
            needs = self.take_online_only(store, needs, wanted, &mut report)?;
        }
        report.holderless = needs
            .iter()
            .filter(|(_, n)| n.holders.iter().all(|d| self.not_members.contains(d)) && n.file.info.kind == FileKind::File && !n.file.info.deleted && n.need != Need::Nothing)
            .map(|(p, _)| p.clone())
            .collect();
        let mut steps = plan::plan(&needs, &|p| store.local(p).ok().flatten());
        let needs = Planned { needs: needs.into_iter().collect(), all };
        let target = |s: &Step| match s {
            Step::MkDir(p) | Step::Fetch(p) | Step::Delete(p) | Step::Absorb(p) => p.clone(),
            Step::Rename { to, .. } => to.clone(),
        };
        // The folder's ignore file first: once it is here, the round ends, and the folder reads it before the next
        // one (`FolderCore::pull`), so what it ignores is never fetched, nor deleted or replaced here. While a job
        // fetches it with the core let go, the round ends too: the rest waits for it. One that cannot come now (its
        // last job came back with chunks or pieces no connected device had) holds nothing up, as a round that fetched
        // it itself would go on.
        let rules = steps.iter().position(|s| target(s) == crate::ignore::FILE);
        if let Some(i) = rules {
            let s = steps.remove(i);
            steps.insert(0, s);
        }
        let waits_for_rules = rules.is_some() && !self.came_in_part(crate::ignore::FILE);
        let before = report.done;
        // Steps run so far, and when `end_early` was last asked. Only those count: a step left alone (a download that
        // runs now, an unsupported name, a held delete) costs nothing, and rounds that ended early one after the other
        // would otherwise spend their turn on the same steps left alone, noting nothing.
        let (mut ran, mut asked) = (0usize, 0usize);
        for (i, step) in steps.into_iter().enumerate() {
            // Someone waits for the folder's core (a peer's index batch): the round ends here, what it did recorded below.
            if ran >= asked + END_EARLY_EVERY {
                asked = ran;
                if self.end_early.is_some_and(|f| f()) {
                    report.ended_early = true;
                    break;
                }
            }
            if i == 1 && rules.is_some() && (report.done > before || waits_for_rules && self.coming(crate::ignore::FILE)) {
                break;
            }
            let path = target(&step);
            // Its step is taken now (whatever comes of it): a later placing round needs it no more for its job's end.
            self.looked_at(&path);
            if self.retrying.contains_key(&path) {
                report.tried_again.push(path.clone());
            }
            let other = match &step {
                Step::Rename { from, .. } => Some(from.as_str()),
                _ => None,
            };
            let wanted = needs.needs.get(&path).map(|n| &n.file.info.version);
            if let Some(u) = self.unsupported.get(&path).filter(|u| Some(&u.version) == wanted) {
                report.unsupported.push(u.clone());
                continue;
            }
            // A name this disk cannot hold is not tried: it would fail on every round, and a folder
            // with a trailing dot or space would even be made under another name on Windows.
            if !matches!(step, Step::Delete(_))
                && let Some(v) = wanted
                && let Some(why) = path.split('/').find_map(|c| self.fs.name_problem(c))
            {
                report.unsupported.push(Unsupported { path, version: v.clone(), why: why.to_owned() });
                continue;
            }
            // A file whose download runs now with the core let go (its job writes the temp file) is left alone until it
            // ends, before anything of it is read: a full round over many pending files whose jobs are queued would
            // otherwise read each one's record, stat it and list its directory only to wait. Nothing is missed so:
            // the file is not placed while it runs, the round that places it after makes every check below (and checks
            // the path once more right before the rename), and a change the user makes there meanwhile is the
            // scanner's to find, as it finds every other.
            if let Step::Fetch(p) = &step
                && self.streams.is_some_and(|s| crate::lazy::lock(s).running.contains_key(p))
            {
                report.waiting += 1;
                continue;
            }
            // A delete held for the user: nothing comes back there while the user decides. Another device's delete
            // of what is gone here anyway is taken.
            if self.is_held(&path) || other.is_some_and(|f| self.is_held(f)) {
                if let Step::Delete(p) = &step
                    && (self.held.contains(p) || self.gone.contains(p))
                    && self.fs.lstat(p)?.is_none()
                    && let Some(n) = needs.needs.get(p).cloned()
                {
                    if self.pending(p) {
                        self.commit(store)?;
                    }
                    match self.record(store, n.file, None) {
                        Ok(()) => {
                            report.released.push(p.clone());
                            report.done += 1;
                        }
                        Err(Skip::Failed(why) | Skip::Unsupported(why)) => report.failed.push((p.clone(), why)),
                        Err(_) => {}
                    }
                }
                continue;
            }
            // A step reads the records of its paths: those must not be waiting.
            if self.pending(&path) || other.is_some_and(|f| self.pending(f)) {
                self.commit(store)?;
            }
            // Not admitted yet, with write access to come: a change of ours there waits to become our version.
            if self.awaiting_write
                && (store.local(&path)?.is_some_and(|l| l.own_change())
                    || other.map(|f| store.local(f)).transpose()?.flatten().is_some_and(|l| l.own_change()))
            {
                report.waiting += 1;
                continue;
            }
            ran += 1;
            match self.run(store, &needs, &step, &mut report) {
                Ok(()) => report.done += 1,
                Err(Skip::Rescan) => report.rescan.push(path),
                Err(Skip::Waiting) => report.waiting += 1,
                Err(Skip::Failed(why)) => report.failed.push((path, why)),
                Err(Skip::Unsupported(why)) => match wanted {
                    Some(v) => report.unsupported.push(Unsupported { path, version: v.clone(), why }),
                    None => report.failed.push((path, why)),
                },
            }
            let full = {
                let r = self.round.borrow();
                r.records.len() >= COMMIT_EVERY || r.bytes >= COMMIT_BYTES
            };
            if full {
                self.commit(store)?;
            }
        }
        self.commit(store)?;
        Ok(report)
    }

    /// On demand: every file needed whose content nobody wants here, and whose folder is recorded, is recorded as its
    /// version without the content (dataless, invalid: never served). Wanted are files asked for (`want`), below a
    /// folder kept on this device (`wanted`), and files whose content this device holds (they stay current). Returns
    /// the needs left for the round: directories, links, deletes and the wanted files.
    fn take_online_only(
        &self,
        store: &mut dyn IndexStore,
        needs: Vec<(String, NeedRecord)>,
        wanted: &dyn Fn(&str) -> bool,
        report: &mut PullReport,
    ) -> io::Result<Vec<(String, NeedRecord)>> {
        // Content held here that this round deletes may live on under another name (a rename elsewhere): that name
        // is taken with it (the plan moves our copy there instead of deleting it), never left online only, or the
        // delete would remove what may be the only copy.
        let mut moving: HashMap<ContentKey, usize> = HashMap::new();
        for (p, n) in &needs {
            if n.file.info.deleted
                && let Some(l) = store.local(p)?.filter(|l| holds(l) && !l.invalid && l.file.info.kind == FileKind::File)
            {
                *moving.entry(content_key(&l.file.info)).or_default() += 1;
            }
        }
        let mut left = Vec::with_capacity(needs.len());
        let mut online_only = Vec::new();
        for (p, n) in needs {
            let f = &n.file.info;
            let content = f.kind == FileKind::File && !f.deleted && matches!(n.need, Need::Take | Need::TakeOverConflict | Need::Repair);
            let keep = store.local(&p)?.is_some_and(|l| l.want || holds(&l) || l.own_change());
            let moved_here = content
                && moving.get_mut(&content_key(f)).is_some_and(|c| {
                    let any = *c > 0;
                    *c = c.saturating_sub(1);
                    any
                });
            if !content || keep || moved_here || wanted(&p) {
                left.push((p, n));
            } else if !parent(&p).is_empty() && !store.local(parent(&p))?.is_some_and(|d| d.file.info.kind == FileKind::Dir && !d.file.info.deleted) {
                // Its folder is not recorded yet (made by this round's steps): taken in the next round, so a host never
                // sees an item before its parent (the change feed is in this order too).
                continue;
            } else {
                online_only.push(LocalRecord { file: n.file, sequence: 0, invalid: true, stamp: None, tier: None, dataless: true, want: false });
            }
        }
        report.done += online_only.len() as u64;
        for chunk in online_only.chunks(1000) {
            let mut batch = Batch::new(&*store, self.me)?;
            for rec in chunk {
                batch.put_local(rec.clone());
            }
            let ops = batch.finish()?;
            store.apply(ops)?;
        }
        // Content still deleted with no name of this round to go to: an online-only file of an earlier round can have
        // it (the new name arrived before the old one's delete). It is asked for now, so the plan moves our copy there.
        moving.retain(|_, c| *c > 0);
        if !moving.is_empty() {
            // The online-only files by content: read in full once, then only what changed since.
            let own = RefCell::new(OnlineOnly::default());
            let mut keys = self.online_only.unwrap_or(&own).borrow_mut();
            keys.catch_up(&*store)?;
            let mut found = Vec::new();
            for (key, count) in &moving {
                // The lookup holds every online-only file (asked for or not: a pin or a request changes no sequence),
                // so it is exact; the ones asked for already are on their way.
                let mut n = 0;
                for p in keys.by_key.get(key).into_iter().flatten() {
                    if n == *count {
                        break;
                    }
                    if let Some(l) = store.local(p)?.filter(|l| l.dataless && !l.want) {
                        found.push(LocalRecord { want: true, ..l });
                        n += 1;
                    }
                }
            }
            drop(keys);
            if !found.is_empty() {
                let mut batch = Batch::new(&*store, self.me)?;
                for rec in &found {
                    batch.reflag_local(rec.clone());
                }
                let ops = batch.finish()?;
                store.apply(ops)?;
                for rec in found {
                    let p = rec.file.info.path;
                    if let Some(n) = store.need(&p)? {
                        left.push((p, n));
                    }
                }
                left.sort_by(|a, b| a.0.cmp(&b.0));
            }
        }
        Ok(left)
    }

    /// `p` or a directory above it is a delete held for the user ([`Self::held`]), or not decided over yet
    /// ([`Self::gone`]).
    fn is_held(&self, p: &str) -> bool {
        if self.held.is_empty() && self.gone.is_empty() {
            return false;
        }
        let mut at = p;
        loop {
            if self.held.contains(at) || self.gone.contains(at) {
                return true;
            }
            if at.is_empty() {
                return false;
            }
            at = parent(at);
        }
    }

    /// The versions other devices announce at `p` (valid ones), for [`crate::scan::adopt`].
    fn others(&self, store: &dyn IndexStore, p: &str) -> io::Result<Vec<Version>> {
        Ok(store.remote(p)?.into_iter().filter(|(_, e)| !e.invalid).map(|(_, e)| e.file.info.version).collect())
    }

    /// A job for `p` is noted or runs ([`crate::lazy::Streams`]): its file is on its way.
    fn coming(&self, p: &str) -> bool {
        self.streams.is_some_and(|s| {
            let s = crate::lazy::lock(s);
            s.jobs.contains_key(p) || s.running.contains_key(p)
        })
    }

    /// The last job for `p` ended with part of it missing (no connected device had the rest).
    fn came_in_part(&self, p: &str) -> bool {
        self.streams.is_some_and(|s| {
            let s = crate::lazy::lock(s);
            s.chunks.get(p).is_some_and(|c| !c.remaining.is_empty()) || s.resume.contains_key(p)
        })
    }

    /// A round took the step of `p`, whose job may have ended ([`crate::lazy::Streams::ready`]).
    fn looked_at(&self, p: &str) {
        if let Some(s) = self.streams {
            crate::lazy::lock(s).ended.remove(p);
        }
    }

    fn pending(&self, p: &str) -> bool {
        self.round.borrow().paths.contains(p)
    }

    /// The directory of `p`, whose entries this round changed (`p` itself is in it).
    fn changed_dir(&self, p: &str) {
        self.round.borrow_mut().dirs.entry(parent(p).to_string()).or_insert_with(|| p.to_string());
    }

    /// `p` is a new name on disk: the cached listing of its directory (if the round read it) has it too. This is what
    /// keeps a round of n new files at one `read_dir` of the directory; names the round removes or moves away go
    /// through [`Self::name_gone`] instead (the listing is read again, which is rare: deletes and archive moves).
    fn name_added(&self, p: &str) {
        if !self.case_insensitive {
            return;
        }
        if let Some(l) = self.round.borrow_mut().listings.get_mut(parent(p)) {
            l.add(name(p));
        }
    }

    /// `p` is gone from its directory, or moved: the listings of its directory, of `p` itself and of everything below
    /// it are dropped (read again on the next check).
    fn name_gone(&self, p: &str) {
        if !self.case_insensitive {
            return;
        }
        let mut r = self.round.borrow_mut();
        r.listings.remove(parent(p));
        r.listings.remove(p);
        let below = format!("{p}/");
        let keys: Vec<String> = r.listings.range(below.clone()..).take_while(|(k, _)| k.starts_with(&below)).map(|(k, _)| k.clone()).collect();
        for k in keys {
            r.listings.remove(&k);
        }
    }

    /// Makes the changed directories durable, then commits the waiting records in one batch. A
    /// directory gone since (removed by a later step) is skipped: its parent is synced too.
    fn commit(&self, store: &mut dyn IndexStore) -> io::Result<()> {
        let (records, dirs) = {
            let mut r = self.round.borrow_mut();
            r.paths.clear();
            r.bytes = 0;
            (std::mem::take(&mut r.records), std::mem::take(&mut r.dirs))
        };
        // Each directory handed to its drive without order (a plain `fsync` on macOS, 0.2 ms), then one full flush on
        // each drive they are on (a folder can hold another disk mounted below it), which makes them all durable at
        // once, with every file behind a barrier. Before the records: a record is never ahead of the disk. (Ordered
        // as the safety needs: a placed file's data was durable before its rename, `build`; its directory entry is
        // durable before its record, here.)
        // (Where each sync is durable on its own, no volume is asked and nothing more is flushed.)
        let flush = self.fs.syncs_need_a_full_flush();
        let gone = |e: &io::Error| matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory);
        let mut drives: BTreeMap<u64, &str> = BTreeMap::new();
        for (d, near) in &dirs {
            match self.fs.sync_dir_unordered(d) {
                Ok(()) if flush => match self.fs.volume_of(d) {
                    Ok(v) => {
                        drives.entry(v).or_insert(near);
                    }
                    // Removed between its sync and now (as a sync of one gone is skipped): its parent is synced too.
                    Err(e) if gone(&e) => {}
                    Err(e) => return Err(e),
                },
                Ok(()) => {}
                Err(e) if gone(&e) => {}
                Err(e) => return Err(e),
            }
        }
        for near in drives.values() {
            self.fs.full_flush(near)?;
        }
        // Every changed directory is gone again: the files behind barriers still get their full flush.
        if flush && !dirs.is_empty() && drives.is_empty() {
            self.fs.sync_dir("")?;
        }
        if records.is_empty() {
            return Ok(());
        }
        let mut batch = Batch::new(&*store, self.me)?;
        for rec in records {
            batch.put_local(rec);
        }
        let ops = batch.finish()?;
        store.apply(ops)
    }

    /// Queues a record (committed by [`Self::commit`]). `moved` says the step changed the disk at
    /// that path (its directory then has to be durable first).
    fn queue(&self, store: &mut dyn IndexStore, rec: LocalRecord, moved: bool) -> io::Result<()> {
        let p = rec.file.info.path.clone();
        if self.pending(&p) {
            self.commit(store)?;
        }
        if moved {
            self.changed_dir(&p);
        }
        let mut r = self.round.borrow_mut();
        if moved && !rec.file.info.deleted && rec.file.info.kind == FileKind::File {
            r.bytes += rec.file.info.size;
        }
        r.paths.insert(p);
        r.records.push(rec);
        Ok(())
    }

    fn run(&self, store: &mut dyn IndexStore, needs: &Planned, step: &Step, report: &mut PullReport) -> Result<(), Skip> {
        // The need as the store has it now: an earlier step of this round (a conflict copy made at a
        // name another device's copy also has, say) can have changed it since the round was planned.
        let need_of = |store: &dyn IndexStore, p: &str| -> Result<NeedRecord, Skip> {
            let planned = needs.needs.get(p);
            match store.need(p)? {
                Some(now)
                    if planned.is_some_and(|w| {
                        w.need == now.need && w.file.info.version == now.file.info.version && w.file.info.same_content(&now.file.info)
                    }) =>
                {
                    Ok(now)
                }
                _ => Err(Skip::Failed(format!("{p}: no longer needed"))),
            }
        };
        match step {
            Step::MkDir(p) => {
                let n = need_of(&*store, p)?;
                self.mkdir(store, p, n, report)
            }
            Step::Fetch(p) => {
                let n = need_of(&*store, p)?;
                self.fetch(store, p, n, needs, report)
            }
            Step::Delete(p) => {
                let n = need_of(&*store, p)?;
                self.delete(store, p, n)
            }
            Step::Rename { from, to } => {
                let (nf, nt) = (need_of(&*store, from)?, need_of(&*store, to)?);
                self.rename(store, from, nf, to, nt)
            }
            Step::Absorb(p) => self.absorb(store, p),
        }
    }

    /// Records a new version of what we hold at `p` that has seen the deletes that lost to it
    /// ([`Need::Absorb`]). Nothing changes on disk.
    fn absorb(&self, store: &mut dyn IndexStore, p: &str) -> Result<(), Skip> {
        let Some(signer) = self.signer else { return Err(Skip::Failed("a read-only device cannot sign".into())) };
        let Some(l) = store.local(p)?.filter(|l| holds(l) && !l.invalid) else {
            return Err(Skip::Failed(format!("{p}: no longer ours")));
        };
        // The disk must still hold it: a change not scanned yet is a new version, absorbed after.
        if !matches_record(self.lstat_at(p, Some(&l))?.as_ref(), Some(&l)) {
            return Err(Skip::Rescan);
        }
        // The deletes that lost, and the same content made concurrently elsewhere (the same change:
        // merged, so the new version does not lose to or tie with one of them, and absorbing ends).
        let ours = &l.file.info;
        let mut version = ours.version.clone();
        for (_, e) in store.remote(p)? {
            let theirs = &e.file.info;
            if !e.invalid
                && (theirs.deleted || theirs.same_content(ours))
                && theirs.version.compare(&ours.version) == Causality::Concurrent
            {
                version = version.merge(&theirs.version);
            }
        }
        let version = version.bump(self.me, (self.clock.now_ns() / 1_000_000_000).max(0) as u64);
        let file = signer.sign(FileInfo { version, modified_by: self.me, ..l.file.info.clone() });
        self.queue(store, LocalRecord { file, sequence: 0, ..l }, false)?;
        Ok(())
    }

    /// Records `file` as ours at its path, with the disk's current stamp.
    fn record(&self, store: &mut dyn IndexStore, file: SignedFile, tier: Option<TierMemo>) -> Result<(), Skip> {
        self.record_placed(store, file, tier, None)
    }

    /// [`Self::record`] for a file this step just renamed into place, `placed` being its meta from
    /// before the rename. If the path no longer holds that file (another inode, size or mtime), the user
    /// changed it in between: the stamp is left out, so the next scan reads the change instead of
    /// taking it for the version recorded here.
    fn record_placed(
        &self,
        store: &mut dyn IndexStore,
        file: SignedFile,
        tier: Option<TierMemo>,
        placed: Option<&Meta>,
    ) -> Result<(), Skip> {
        let meta = self.fs.lstat(&file.info.path)?;
        let moved = |m: &Meta| placed.is_some_and(|p| (p.inode, p.size, p.mtime_ns) != (m.inode, m.size, m.mtime_ns));
        let stamp = if file.info.deleted { None } else { meta.as_ref().filter(|m| !moved(m)).map(stamp_of) };
        if self.pending(&file.info.path) {
            self.commit(store)?;
        }
        let others = self.others(store, &file.info.path)?;
        let file = crate::scan::adopt(self.signer, self.me, store.local(&file.info.path)?.as_ref(), file, &others);
        self.queue(store, LocalRecord { file, sequence: 0, invalid: false, stamp, tier, dataless: false, want: false }, true)?;
        Ok(())
    }

    /// Creates the parents of `p` that are missing.
    fn ensure_parents(&self, p: &str) -> io::Result<()> {
        let dir = parent(p);
        if dir.is_empty() {
            return Ok(());
        }
        let mut at = String::new();
        for c in dir.split('/') {
            if !at.is_empty() {
                at.push('/');
            }
            at.push_str(c);
            match self.fs.lstat(&at)? {
                Some(m) if m.kind == FileKind::Dir => {}
                Some(_) => return Err(io::Error::other(format!("{at} is not a directory"))),
                None => {
                    self.fs.create_dir(&at)?;
                    self.name_added(&at);
                    self.changed_dir(&at);
                }
            }
        }
        Ok(())
    }

    /// On a case-insensitive folder, a new name must not clash with an existing name that differs
    /// only in case (it would silently become that file). Syncthing refuses it the same way.
    fn case_clash(&self, p: &str) -> io::Result<Option<String>> {
        if !self.case_insensitive {
            return Ok(None);
        }
        let dir = parent(p);
        if !dir.is_empty() && self.fs.lstat(dir)?.is_none() {
            return Ok(None);
        }
        // The listing is read once per directory and round, and kept true to what the round itself does
        // ([`Self::name_added`], [`Self::name_gone`]). A name that appears from outside meanwhile is missing from it,
        // and that is safe: a name the disk would take for `p` is found by the `lstat(p)` below, and again by `fetch`'s
        // and `mkdir`'s own checks of `p` right before they place it (`Rescan`). What `key` folds and the disk does not
        // is only this policy's reach (names that would clash on another disk): kept one round late at worst.
        if !self.round.borrow().listings.contains_key(dir) {
            let mut l = Listing::default();
            for e in self.fs.read_dir(dir)?.entries {
                l.add(&e.name);
            }
            self.round.borrow_mut().listings.insert(dir.to_string(), l);
        }
        let want = crate::path::key(name(p), true);
        let r = self.round.borrow();
        let listing = &r.listings[dir];
        if let Some(other) = listing.by_key.get(&want).and_then(|v| v.iter().find(|n| n.as_str() != name(p))) {
            return Ok(Some(other.clone()));
        }
        // The disk's own answer: it finds something at `p` although no name in the folder is `p`'s. It folds
        // further than `key` (`ß` and `ss`, ligatures, a volume's own case table), and writing `p` would replace
        // that file. Which one it is, its inode tells.
        let Some(m) = self.fs.lstat(p)? else { return Ok(None) };
        if listing.wire.contains(name(p)) {
            return Ok(None);
        }
        let at = |n: &str| if dir.is_empty() { n.to_string() } else { format!("{dir}/{n}") };
        let other = listing.raw.iter().find(|n| self.fs.lstat(&at(n)).ok().flatten().is_some_and(|x| x.inode == m.inode));
        Ok(Some(other.cloned().unwrap_or_else(|| "another name on this disk".to_string())))
    }

    /// The folder marker is there (else `NotFound`, *Folder missing*).
    fn marker(&self) -> io::Result<()> {
        match self.fs.lstat(STATE_DIR)? {
            Some(m) if m.kind == FileKind::Dir => Ok(()),
            _ => Err(io::Error::new(io::ErrorKind::NotFound, "folder missing: no .seedwell marker")),
        }
    }

    /// Moves the current file at `p` into the archive (a delete) or links it there (a replace).
    fn archive_current(&self, p: &str, replace: bool) -> io::Result<()> {
        if !self.archive || crate::in_pass_through(p) {
            if !replace {
                self.fs.remove_file(p)?;
                self.name_gone(p);
            }
            return Ok(());
        }
        // `ensure_parents` below must never create the marker itself (the disk may have gone mid-pull).
        self.marker()?;
        let stamp = clock::compact_stamp(self.clock.now_ns());
        let mut to = conflict::archive_path(p, &stamp);
        let mut n = 2;
        while self.fs.lstat(&to)?.is_some() {
            to = conflict::archive_path(p, &format!("{stamp}-{n}"));
            n += 1;
        }
        self.ensure_parents(&to)?;
        if replace {
            // exFAT, FAT and some network shares have no hard links (macOS: ENOTSUP; Linux vfat: EPERM): the
            // archive gets a copy instead (a clone where the disk can; a symlink as a symlink, not its target).
            match self.fs.hard_link(p, &to) {
                Err(e) if matches!(e.kind(), io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied) => {
                    if self.fs.lstat(p)?.is_some_and(|m| m.kind == FileKind::Symlink) {
                        self.fs.symlink(&self.fs.read_link(p)?, &to)?
                    } else {
                        self.fs.copy(p, &to)?
                    }
                }
                r => r?,
            }
        } else {
            self.fs.rename(p, &to)?;
            self.name_gone(p);
        }
        self.name_added(&to);
        // The archived version must be as durable as the record that replaces it.
        self.changed_dir(&to);
        self.changed_dir(p);
        Ok(())
    }

    /// `lstat`, where we hold nothing at `p`: on a case-insensitive disk it also finds a file under
    /// another spelling (`a` for `A`, after a case-only rename), which is not at `p` for us. The listing
    /// tells; it is read only in that case, so the common paths cost nothing more.
    fn lstat_at(&self, p: &str, local: Option<&LocalRecord>) -> io::Result<Option<Meta>> {
        let m = self.fs.lstat(p)?;
        if !self.case_insensitive || m.is_none() || local.is_some_and(holds) {
            return Ok(m);
        }
        let listing = self.fs.read_dir(parent(p))?;
        Ok(m.filter(|_| listing.entries.iter().any(|e| crate::path::wire_name(&e.name) == name(p))))
    }

    fn mkdir(&self, store: &mut dyn IndexStore, p: &str, n: NeedRecord, report: &mut PullReport) -> Result<(), Skip> {
        let local = store.local(p)?;
        let meta = self.lstat_at(p, local.as_ref())?;
        // A read-only device's own change here (a file where it had received a directory, say) is
        // expected to differ from the record; its stamp still has to match the disk.
        let ours_changed = local.as_ref().is_some_and(|l| l.invalid && l.stamp.is_some());
        let fine = if ours_changed {
            meta.as_ref().is_none_or(|m| m.kind == FileKind::Dir || local.as_ref().and_then(|l| l.stamp) == Some(stamp_of(m)))
        } else {
            // A directory already there that we never recorded is fine: it is what we want.
            matches_record(meta.as_ref(), local.as_ref()) || meta.as_ref().is_some_and(|m| m.kind == FileKind::Dir)
        };
        if !fine {
            return Err(Skip::Rescan);
        }
        match meta {
            Some(m) if m.kind == FileKind::Dir => {}
            Some(m) => {
                // A file (or link) we hold is replaced by a directory. One made concurrently with the
                // directory lost the conflict (a directory beats a file), and a read-only device's
                // own file is its user's: they become conflict copies. One the directory has seen
                // goes to the archive.
                let conflict = matches!(n.need, Need::TakeOverConflict | Need::Repair) || ours_changed;
                match local.as_ref().filter(|l| conflict && holds(l)) {
                    Some(l) => {
                        let copy = self.make_conflict_copy(store, p, l, &m)?;
                        report.conflicts.push(copy);
                    }
                    None => self.archive_current(p, false)?,
                }
                self.fs.create_dir(p)?;
                self.name_gone(p);
                self.name_added(p);
            }
            None => {
                if let Some(other) = self.case_clash(p)? {
                    return Err(Skip::Failed(format!("name differs only in case from \"{other}\"")));
                }
                if self.under_own_change(store, p)? {
                    return self.skip_under_own_change(store, n);
                }
                self.ensure_parents(p)?;
                self.fs.create_dir(p)?;
                self.name_added(p);
            }
        }
        self.record(store, n.file, None)
    }

    /// Is a parent of `p` a read-only device's own change that is not a directory (a file where it
    /// had received a directory)? Then nothing can be put below it.
    fn under_own_change(&self, store: &dyn IndexStore, p: &str) -> io::Result<bool> {
        let mut at = parent(p);
        while !at.is_empty() {
            if self.fs.lstat(at)?.is_some_and(|m| m.kind != FileKind::Dir) && store.local(at)?.is_some_and(|r| r.own_change()) {
                return Ok(true);
            }
            at = parent(at);
        }
        Ok(false)
    }

    /// Records `n` as not here, by the user's own change above it (invalid, no stamp, like a local
    /// delete), so the need settles until that change is undone.
    fn skip_under_own_change(&self, store: &mut dyn IndexStore, n: NeedRecord) -> Result<(), Skip> {
        self.queue(store, LocalRecord { file: n.file, sequence: 0, invalid: true, stamp: None, tier: None, dataless: false, want: false }, false)?;
        Ok(())
    }

    fn delete(&self, store: &mut dyn IndexStore, p: &str, n: NeedRecord) -> Result<(), Skip> {
        let local = store.local(p)?;
        let meta = self.lstat_at(p, local.as_ref())?;
        // A read-only device's own change here is its user's and stays, as a change arriving would keep
        // it as a conflict copy: the delete is recorded under it (still invalid, never served). Else a
        // local file over a received delete waits for a rescan forever.
        if let Some(l) = local.as_ref().filter(|l| l.invalid && l.stamp.is_some()) {
            if !meta.as_ref().is_some_and(|m| m.kind == FileKind::Dir || Some(stamp_of(m)) == l.stamp) {
                return Err(Skip::Rescan);
            }
            self.queue(store, LocalRecord { file: n.file, sequence: 0, invalid: true, stamp: l.stamp, tier: l.tier, dataless: false, want: false }, false)?;
            return Ok(());
        }
        if !matches_record(meta.as_ref(), local.as_ref()) {
            return Err(Skip::Rescan);
        }
        if let Some(m) = meta {
            if m.kind == FileKind::Dir {
                // An empty directory goes, and one that holds only ignored paths that are deletable (`(?d)`, OS
                // metadata: they go with it, to the archive as a replaced file goes). One with anything else stays.
                let listing = self.fs.read_dir(p)?;
                let (temps, left): (Vec<&str>, Vec<&str>) = listing.entries.iter().map(|e| e.name.as_str()).partition(|n| is_temp(n));
                if !left.is_empty() || !listing.skipped.is_empty() {
                    let found = if listing.skipped.is_empty() { self.leftover(p, &left)? } else { Leftover::Other };
                    match found {
                        Leftover::Deletable(paths) => self.remove_deletable(paths)?,
                        found => {
                            // On a read-only device, its own files keep the directory: it is recorded as a local
                            // change (the received delete, invalid, stamped), so the need settles. Only when
                            // every file left is its own (a synced one may still be on its way out).
                            if self.signer.is_none() && listing.skipped.is_empty() {
                                self.commit(store)?;
                                let mut own = true;
                                for name in &left {
                                    own &= store.local(&format!("{p}/{name}"))?.is_none_or(|r| r.own_change());
                                }
                                if own {
                                    let rec = LocalRecord { file: n.file, sequence: 0, invalid: true, stamp: Some(stamp_of(&m)), tier: None, dataless: false, want: false };
                                    self.queue(store, rec, false)?;
                                    return Ok(());
                                }
                            }
                            return Err(match found {
                                // Only ignored files keep it: that stays so until someone removes them or marks their
                                // line `(?d)`. Said once (an issue), not tried again until something there changes.
                                Leftover::Ignored(q) => Skip::Unsupported(kept_words(&q)),
                                _ => Skip::Failed("the directory holds files that are not synced".into()),
                            });
                        }
                    }
                }
                for t in temps {
                    self.fs.remove_file(&format!("{p}/{t}"))?;
                }
                self.fs.remove_dir(p)?;
                self.name_gone(p);
            } else {
                self.archive_current(p, false)?;
            }
        }
        self.record(store, n.file, None)
    }

    /// What is left in the directory `p` (`names`, its listing without temps) that another device deleted: every path
    /// below it is looked at, since the first line that matches decides (a plain `*.pyc` before `(?d)__pycache__/`
    /// keeps a `.pyc` in it). Links are not followed.
    fn leftover(&self, p: &str, names: &[&str]) -> io::Result<Leftover> {
        let mut deletable = Vec::new();
        let mut kept = None;
        let mut stack: Vec<String> = names.iter().map(|n| format!("{p}/{}", crate::path::wire_name(n))).collect();
        while let Some(q) = stack.pop() {
            let Some(m) = self.fs.lstat(&q)? else { continue };
            let dir = m.kind == FileKind::Dir && !m.other;
            match self.ignore.matches(&q, dir) {
                Some(crate::ignore::Match { ignored: true, deletable: true }) => {
                    if dir {
                        let l = self.fs.read_dir(&q)?;
                        if !l.skipped.is_empty() {
                            return Ok(Leftover::Other);
                        }
                        stack.extend(l.entries.iter().map(|e| format!("{q}/{}", crate::path::wire_name(&e.name))));
                    }
                    deletable.push((q, dir));
                }
                Some(crate::ignore::Match { ignored: true, deletable: false }) => {
                    kept.get_or_insert(q);
                }
                // Synced here (on its way out, or not scanned yet), or kept in by a negated line.
                _ => return Ok(Leftover::Other),
            }
        }
        Ok(match kept {
            Some(q) => Leftover::Ignored(q),
            None => Leftover::Deletable(deletable),
        })
    }

    /// Removes what [`Self::leftover`] found deletable: files and links to the archive (as a deleted file goes), then
    /// the directories, deepest first.
    fn remove_deletable(&self, mut paths: Vec<(String, bool)>) -> io::Result<()> {
        paths.sort_by(|a, b| b.0.matches('/').count().cmp(&a.0.matches('/').count()).then_with(|| b.0.cmp(&a.0)));
        for (q, dir) in paths {
            if dir {
                self.fs.remove_dir(&q)?;
                self.name_gone(&q);
                self.changed_dir(&q);
            } else {
                self.archive_current(&q, false)?;
            }
        }
        Ok(())
    }

    fn rename(
        &self,
        store: &mut dyn IndexStore,
        from: &str,
        from_need: NeedRecord,
        to: &str,
        to_need: NeedRecord,
    ) -> Result<(), Skip> {
        let (lf, lt) = (store.local(from)?, store.local(to)?);
        // A case-only rename (`a` → `A`) on a case-insensitive disk: `lstat(to)` finds `from`.
        let (mf, mt) = (self.lstat_at(from, lf.as_ref())?, self.lstat_at(to, lt.as_ref())?);
        if !matches_record(mf.as_ref(), lf.as_ref()) || !matches_record(mt.as_ref(), lt.as_ref()) || mt.is_some() {
            return Err(Skip::Rescan);
        }
        if let Some(other) = self.case_clash(to)? {
            // A case-only rename (`a` → `A`) is the one clash that is fine: it is the same file.
            if other != name(from) || parent(from) != parent(to) {
                // `to` is refused, as a fetch of it would be; the delete of `from` it stood in for
                // still happens (else it waits as long as the clash stays).
                self.delete(store, from, from_need)?;
                return Err(Skip::Failed(format!("name differs only in case from \"{other}\"")));
            }
        }
        self.ensure_parents(to)?;
        self.fs.rename(from, to)?;
        self.name_gone(from);
        self.name_added(to);
        let tier = lf.and_then(|l| l.tier);
        self.record_placed(store, to_need.file, tier, mf.as_ref())?;
        self.record(store, from_need.file, None)
    }

    fn fetch(
        &self,
        store: &mut dyn IndexStore,
        p: &str,
        n: NeedRecord,
        needs: &Planned,
        report: &mut PullReport,
    ) -> Result<(), Skip> {
        let want = &n.file.info;
        let local = store.local(p)?;
        let meta = self.lstat_at(p, local.as_ref())?;
        // A read-only device's own change (invalid record) is expected to differ: it becomes a
        // conflict copy below. Anything else that differs from our record is a change not yet scanned.
        let ours_changed = local.as_ref().is_some_and(|l| l.own_change());
        if !ours_changed && !matches_record(meta.as_ref(), local.as_ref()) {
            return Err(Skip::Rescan);
        }
        // The same content as what we hold (a merged or absorbed version of it): only the record
        // changes, and the mtime if it moved.
        if let (Some(l), Some(m)) = (&local, &meta)
            && !ours_changed
            && holds(l)
            && l.file.info.same_content(want)
        {
            let mtime = if want.kind == FileKind::File && m.mtime_ns != want.mtime_ns {
                self.fs.set_mtime(p, want.mtime_ns)?;
                want.mtime_ns
            } else {
                m.mtime_ns
            };
            // Not the file we checked any more (a save in between): leave the stamp out, the scan reads it.
            let stamp = self.fs.lstat(p)?.filter(|n| (n.inode, n.size, n.mtime_ns) == (m.inode, m.size, mtime)).as_ref().map(stamp_of);
            let others = self.others(store, p)?;
            let file = crate::scan::adopt(self.signer, self.me, Some(l), n.file, &others);
            self.queue(store, LocalRecord { file, sequence: 0, invalid: false, stamp, tier: l.tier, dataless: false, want: false }, false)?;
            return Ok(());
        }
        if meta.as_ref().is_some_and(|m| m.kind == FileKind::Dir) {
            // A directory is replaced by a file: only once it is empty (its deletes come later in the
            // round, so this step comes again). Our own temp files there do not count (else a child's
            // interrupted download keeps it forever).
            let listing = self.fs.read_dir(p)?;
            if listing.entries.iter().any(|e| !is_temp(&e.name)) || !listing.skipped.is_empty() {
                // Files that stay (made concurrently with the file that replaced the directory, or
                // not synced): a directory with live content beats a file, as in a conflict. Else
                // they are deleted later in this round.
                let Some(dir) = local.as_ref().filter(|l| ours_changed || l.file.info.kind == FileKind::Dir) else {
                    return Err(Skip::Failed("waiting for the directory to empty".into()));
                };
                // (A read-only device's own directory is its local change whatever is in it.)
                if ours_changed || !self.subtree_goes(&*store, p, needs)? {
                    return self.keep_dir(store, p, dir, meta.as_ref().expect("a directory"), &n, report);
                }
                return Err(Skip::Failed("waiting for the directory to empty".into()));
            }
            for e in &listing.entries {
                self.fs.remove_file(&format!("{p}/{}", e.name))?;
            }
            self.fs.remove_dir(p)?;
            self.name_gone(p);
        }
        if meta.is_none()
            && let Some(other) = self.case_clash(p)?
        {
            return Err(Skip::Failed(format!("name differs only in case from \"{other}\"")));
        }
        if meta.is_none() && self.under_own_change(store, p)? {
            return self.skip_under_own_change(store, n);
        }
        // A transfer of it runs with the core let go (it writes the temp file): left alone until it ends.
        if self.streams.is_some_and(|s| crate::lazy::lock(s).running.contains_key(p)) {
            return Err(Skip::Waiting);
        }
        self.ensure_parents(p)?;
        let tmp = if want.kind == FileKind::File && want.is_unhashed() { stream_temp_path(p) } else { temp_path(p) };

        // An unhashed version comes as a stream from its maker, hashed as it is read: what is recorded is its hashed form.
        let mut hashed: Option<SignedFile> = None;
        let tier = match want.kind {
            FileKind::Symlink => {
                if self.fs.lstat(&tmp)?.is_some() {
                    self.fs.remove_file(&tmp)?;
                }
                self.fs.symlink(&want.symlink_target, &tmp)?;
                None
            }
            FileKind::File if want.is_unhashed() => {
                let (tier, file) = self.take_streamed(p, &tmp, local.as_ref(), &n)?;
                hashed = Some(file);
                Some(tier)
            }
            FileKind::File => Some(self.build(store, p, &tmp, local.as_ref(), &n, report)?),
            FileKind::Dir => return Err(Skip::Failed("a directory is not fetched".into())),
        };

        // Check again right before the swap: the user may have saved the file meanwhile.
        let now = self.lstat_at(p, local.as_ref())?;
        let still = if ours_changed {
            local.as_ref().and_then(|l| l.stamp) == now.as_ref().map(stamp_of)
        } else {
            matches_record(now.as_ref(), local.as_ref()) || now.as_ref().is_some_and(|m| m.kind == FileKind::Dir)
        };
        if !still {
            return Err(Skip::Rescan);
        }

        // What we hold now loses: keep it as a conflict copy if it is real content that differs.
        let conflict = matches!(n.need, Need::TakeOverConflict | Need::Repair) || ours_changed;
        if let (Some(l), Some(m)) = (&local, &now)
            && m.kind != FileKind::Dir
        {
            let differs = ours_changed || !l.file.info.same_content(want);
            if conflict && differs && !(l.file.info.deleted && !ours_changed) {
                let copy = self.make_conflict_copy(store, p, l, m)?;
                report.conflicts.push(copy);
            } else {
                self.archive_current(p, true)?;
            }
        }
        let placed = self.fs.lstat(&tmp)?;
        // The temp file as this round leaves it (its time set): what is put back as finished, should the rename or the
        // record fail (`Streams::placed`), is that file.
        if let (Some(streams), Some(m)) = (self.streams, &placed) {
            crate::lazy::lock(streams).retake(p, m);
        }
        if let Some(h) = &hashed {
            // What is placed, noted first: a stop between the rename and the commit is then recognised by its bytes.
            crate::lazy::note_hashed(self.fs, h)?;
        }
        self.fs.rename(&tmp, p)?;
        self.name_added(p);
        let streamed = hashed.is_some();
        self.record_placed(store, hashed.unwrap_or(n.file), tier, placed.as_ref())?;
        if streamed {
            // Its record at once, not with the round's batch.
            self.commit(store)?;
            crate::lazy::forget_noted(self.fs, p);
        }
        if let Some(streams) = self.streams {
            crate::lazy::lock(streams).placed_one(p);
        }
        Ok(())
    }

    /// The stream of an unhashed version (SPEC §7G.11) that came to its end ([`crate::lazy::Streams`]), to place:
    /// its temp file as the stream left it, and its version (put together from what was asked for and the chunks
    /// that came) signed by the maker the version names, for exactly these chunks. None yet: the stream is noted as
    /// wanted, for whoever drives the folder to run with the core let go, and the step waits. A stream that failed
    /// says why, once.
    fn take_streamed(&self, p: &str, tmp: &str, local: Option<&LocalRecord>, n: &NeedRecord) -> Result<(TierMemo, SignedFile), Skip> {
        let want = &n.file.info;
        let Some(streams) = self.streams else { return Err(Skip::Waiting) };
        let mut s = crate::lazy::lock(streams);
        if let Some((v, why)) = s.failed.remove(p)
            && v == want.version
        {
            return Err(Skip::Failed(why));
        }
        let Some(pr) = s.prepared.remove(p).filter(|pr| pr.file.info.version == want.version && pr.file.info.path == want.path && pr.file.info.same_content(want))
        else {
            s.jobs.insert(p.to_string(), crate::lazy::Wanted::Stream(n.file.clone()));
            return Err(Skip::Waiting);
        };
        // Whole all the same if anything below fails (a look at the disk, the rename, the record): put back when the
        // round is over, for the next round to place without streaming it again.
        s.take_to_place(p, crate::lazy::Taken::Stream(pr.clone()));
        let pause = s.test_place_pause;
        drop(s);
        std::thread::sleep(pause);
        let left = self.fs.lstat(tmp)?;
        if !left.is_some_and(|m| m.kind == FileKind::File && m.size == want.size && (m.inode, m.mtime_ns) == pr.tmp) {
            // Not the file the stream left (changed or gone since): streamed again.
            let mut s = crate::lazy::lock(streams);
            s.not_taken(p);
            s.jobs.insert(p.to_string(), crate::lazy::Wanted::Stream(n.file.clone()));
            return Err(Skip::Waiting);
        }
        if pr.file.info.is_unhashed() || !(self.verify)(&pr.file) {
            crate::lazy::lock(streams).not_taken(p);
            let _ = self.fs.remove_file(tmp);
            return Err(Skip::Failed("the device that has it signed something other than what it sent".into()));
        }
        self.fs.set_mtime(tmp, want.mtime_ns)?;
        if self.exec_bits {
            self.fs.set_exec(tmp, want.exec)?;
        }
        let prev = local.and_then(|l| l.tier).map(|t| (chunk::Tier { avg: t.avg }, t.chosen_at));
        let (tier, chosen_at) = chunk::choose_tier(want.size, prev);
        Ok((TierMemo { avg: tier.avg, chosen_at }, pr.file))
    }

    /// Is everything under the directory `p` on its way out in this round (a delete is needed for
    /// each path below it)? A placing round looks up the paths it did not plan from.
    fn subtree_goes(&self, store: &dyn IndexStore, p: &str, needs: &Planned) -> io::Result<bool> {
        let mut stack = vec![p.to_string()];
        while let Some(dir) = stack.pop() {
            let listing = self.fs.read_dir(&dir)?;
            if !listing.skipped.is_empty() {
                return Ok(false);
            }
            for e in listing.entries.into_iter().filter(|e| !is_temp(&e.name)) {
                let c = format!("{dir}/{}", crate::path::wire_name(&e.name));
                let deleted = match needs.needs.get(&c) {
                    Some(n) => n.file.info.deleted,
                    None if needs.all => false,
                    None => store.need(&c)?.is_some_and(|n| n.file.info.deleted),
                };
                if !deleted {
                    return Ok(false);
                }
                if self.fs.lstat(&c)?.is_some_and(|m| m.kind == FileKind::Dir) {
                    stack.push(c);
                }
            }
        }
        Ok(true)
    }

    /// A file replaced the directory `p` elsewhere, but the directory has content here that stays.
    /// The directory wins: the file comes in as a conflict copy beside it (the same copy any device
    /// in this position makes), and a new version of the directory that has seen the file is
    /// recorded, so the file's device takes the directory back. A read-only device cannot sign: it
    /// keeps its directory as a local change when the content is all its own, else it waits.
    fn keep_dir(
        &self,
        store: &mut dyn IndexStore,
        p: &str,
        dir: &LocalRecord,
        dir_meta: &Meta,
        n: &NeedRecord,
        report: &mut PullReport,
    ) -> Result<(), Skip> {
        let want = &n.file.info;
        let Some(signer) = self.signer else {
            self.commit(store)?;
            let mut own = true;
            for e in self.fs.read_dir(p)?.entries.iter().filter(|e| !is_temp(&e.name)) {
                own &= store.local(&format!("{p}/{}", e.name))?.is_none_or(|r| r.own_change());
            }
            if !own {
                return Err(Skip::Failed("waiting for the directory to empty".into()));
            }
            let rec = LocalRecord { file: n.file.clone(), sequence: 0, invalid: true, stamp: Some(stamp_of(dir_meta)), tier: None, dataless: false, want: false };
            self.queue(store, rec, false)?;
            return Ok(());
        };
        if want.kind == FileKind::File {
            if let (copy, true) = self.copy_name(store, p, want, want.modified_by, want.mtime_ns)? {
                let tmp = temp_path(&copy);
                let tier = self.build(store, p, &tmp, None, n, report)?;
                let placed = self.fs.lstat(&tmp)?;
                if self.fs.lstat(&copy)?.is_some() {
                    return Err(Skip::Rescan);
                }
                self.fs.rename(&tmp, &copy)?;
                self.name_added(&copy);
                let file = signer.sign(self.copy_info(&copy, p, want));
                let meta = self.fs.lstat(&copy)?;
                let moved = |m: &Meta| placed.as_ref().is_some_and(|q| (q.inode, q.size, q.mtime_ns) != (m.inode, m.size, m.mtime_ns));
                let stamp = meta.as_ref().filter(|m| !moved(m)).map(stamp_of);
                self.queue(store, LocalRecord { file, sequence: 0, invalid: false, stamp, tier: Some(tier), dataless: false, want: false }, true)?;
                report.conflicts.push(copy);
                // (Placed as the copy: nothing of the download is put back.)
                if let Some(streams) = self.streams {
                    crate::lazy::lock(streams).placed_one(p);
                }
            }
        } else {
            // A symlink: nothing to fetch; the scanner would make it anew anyway. It is kept as a
            // conflict copy too.
            if let (copy, true) = self.copy_name(store, p, want, want.modified_by, want.mtime_ns)? {
                self.fs.symlink(&want.symlink_target, &copy)?;
                self.name_added(&copy);
                let file = signer.sign(self.copy_info(&copy, p, want));
                let stamp = self.fs.lstat(&copy)?.as_ref().map(stamp_of);
                self.queue(store, LocalRecord { file, sequence: 0, invalid: false, stamp, tier: None, dataless: false, want: false }, true)?;
                report.conflicts.push(copy);
            }
        }
        let version = dir.file.info.version.merge(&want.version).bump(self.me, (self.clock.now_ns() / 1_000_000_000).max(0) as u64);
        let file = signer.sign(FileInfo { version, modified_by: self.me, ..dir.file.info.clone() });
        self.queue(store, LocalRecord { file, sequence: 0, ..dir.clone() }, false)?;
        Ok(())
    }

    /// The conflict copy of `loser` at `p`, as every device that keeps it names it, and whether it is
    /// still to be made (false: it is here already, made here or synced from a device that made it).
    fn copy_name(&self, store: &mut dyn IndexStore, p: &str, loser: &FileInfo, by: ShortId, mtime_ns: i64) -> Result<(String, bool), Skip> {
        let who = (self.device_name)(by);
        let stamp = clock::utc_stamp(mtime_ns);
        let mut n = 1;
        loop {
            let copy = conflict::conflict_path(p, &who, &stamp, n);
            n += 1;
            if self.pending(&copy) {
                self.commit(store)?;
            }
            let rec = store.local(&copy)?;
            match self.fs.lstat(&copy)? {
                // A name we hold nothing live at (a tombstone there is fine: a delete of this very
                // copy, which then wins).
                None if rec.as_ref().is_none_or(|r| !holds(r)) => return Ok((copy, true)),
                Some(m)
                    if rec.as_ref().is_some_and(|r| {
                        !r.invalid
                            && r.file.info.same_content(loser)
                            && r.file.info.version == loser.version
                            && r.stamp == Some(stamp_of(&m))
                    }) =>
                {
                    return Ok((copy, false));
                }
                _ => {}
            }
        }
    }

    /// The entry of the conflict copy at `copy` of `loser` at `p`. Every device that keeps this loser
    /// makes the same one: the loser's own version vector, a file id derived from the loser's, the
    /// loser's mtime. Two such copies are Equal with the same content (no conflict), and a delete of
    /// the copy anywhere dominates them all.
    fn copy_info(&self, copy: &str, p: &str, loser: &FileInfo) -> FileInfo {
        let id: [u8; 32] = Sha256::new().chain_update(b"conflict").chain_update(loser.file_id).finalize().into();
        FileInfo {
            path: copy.to_string(),
            version: loser.version.clone(),
            modified_by: self.me,
            file_id: id[..16].try_into().expect("16 bytes"),
            conflict_of: Some(p.to_string()),
            ..loser.clone()
        }
    }

    /// Builds the file `want` in `tmp`: a clone of our old version when we have one, then every chunk
    /// that is not already in place from local files or peers. Returns the tier memo for the record.
    fn build(
        &self,
        store: &dyn IndexStore,
        p: &str,
        tmp: &str,
        local: Option<&LocalRecord>,
        n: &NeedRecord,
        report: &mut PullReport,
    ) -> Result<TierMemo, Skip> {
        let want = &n.file.info;
        // Apart: everything that reads the disk in proportion to the file or waits for the network (the clone of our old
        // version, local chunks, the check of a temp file left over, the peers' chunks) is a job's, run with the core
        // let go (SPEC §7G.2); a round only notes it, and places the file once a job has built it.
        if let Some(streams) = self.streams.filter(|_| self.fetch_apart) {
            let mut s = crate::lazy::lock(streams);
            if let Some((v, why)) = s.failed.remove(p)
                && v == want.version
            {
                s.chunks.remove(p);
                return Err(Skip::Failed(why));
            }
            let ours = local.map(|l| (l.file.info.version.clone(), l.stamp));
            let mut known = None;
            if let Some(st) = s.chunks.remove(p) {
                let now = match self.fs.lstat(tmp) {
                    Ok(now) => now,
                    Err(e) => {
                        s.chunks.insert(p.to_string(), st);
                        return Err(e.into());
                    }
                };
                // Built for this version from our record as it still is, the temp file as the job left it.
                let as_left = st.version == want.version && st.local == ours && now.is_some_and(|m| m.kind == FileKind::File && (m.inode, m.size, m.mtime_ns) == st.tmp);
                if as_left && st.remaining.is_empty() {
                    // Handed to the drive without order by its job: durable before its rename once a full flush made
                    // since covers it. One flush covers every file finished before it, so a round of many placements
                    // makes one, not one each (a full flush or a barrier is 15 ms on a USB SSD).
                    let (synced, volume) = (st.synced, st.volume);
                    let flush = (synced > s.flushed.get(&volume).copied().unwrap_or(0)).then_some(s.synced);
                    // Whole all the same if anything below fails (the flush, the rename, the record): put back when
                    // the round is over, for the next round to place without a job.
                    s.take_to_place(p, crate::lazy::Taken::Chunks(st));
                    let pause = s.test_place_pause;
                    drop(s);
                    std::thread::sleep(pause);
                    if let Some(upto) = flush {
                        // (On its own drive: a folder can hold another disk mounted below it.)
                        self.fs.full_flush(tmp)?;
                        let mut s = crate::lazy::lock(streams);
                        let done = s.flushed.entry(volume).or_default();
                        *done = (*done).max(upto);
                    }
                    let fh = self.fs.open_rw(tmp)?;
                    return self.finish_build(fh, tmp, local, want, synced > 0);
                }
                if as_left {
                    known = Some((st.tmp, st.remaining));
                }
            }
            let old = local
                .filter(|l| !l.invalid && !l.dataless && !l.file.info.deleted && l.file.info.kind == FileKind::File)
                .and_then(|l| l.stamp.map(|st| (st, l.file.info.chunks.clone())));
            let job = crate::lazy::ChunkJob {
                path: p.to_string(),
                tmp: tmp.to_string(),
                version: want.version.clone(),
                chunks: want.chunks.clone(),
                old,
                known,
                holders: n.holders.clone(),
                local: ours,
            };
            s.jobs.insert(p.to_string(), crate::lazy::Wanted::Chunks(job));
            return Err(Skip::Waiting);
        }
        // What is in the temp file to start with: a resumed temp file is trusted only chunk by chunk
        // (each is hashed before it is kept); a fresh clone of our old version holds its chunks.
        let mut in_place: BTreeMap<u64, [u8; 32]> = BTreeMap::new();
        let left = self.fs.lstat(tmp)?;
        // A leftover that is not a file (a symlink this step was making when it stopped) would make
        // `open_rw` fail on every round: start over.
        match left.as_ref().map(|m| m.kind) {
            Some(FileKind::Symlink) => self.fs.remove_file(tmp)?,
            Some(FileKind::Dir) => self.fs.remove_dir(tmp)?,
            _ => {}
        }
        let resumed = left.is_some_and(|m| m.kind == FileKind::File);
        if !resumed
            && let Some(l) = local.filter(|l| !l.invalid && !l.dataless && !l.file.info.deleted && l.file.info.kind == FileKind::File)
        {
            self.fs.copy(p, tmp)?;
            for (off, c) in offsets(&l.file.info.chunks) {
                in_place.insert(off, c.hash);
            }
        }
        let fh = self.fs.open_rw(tmp)?;
        let mut missing: Vec<(u64, ChunkRef)> = Vec::new();
        for (off, c) in offsets(&want.chunks) {
            if in_place.get(&off) == Some(&c.hash) {
                continue;
            }
            if resumed && chunk_at(&*fh, off, c)? {
                continue;
            }
            if self.copy_local(store, &*fh, off, c)? {
                report.reused_bytes += u64::from(c.len);
                continue;
            }
            missing.push((off, *c));
        }
        // Peers, in windows of at most `window` bytes (as many as the link carries in a few seconds).
        let mut i = 0;
        let mut waiting = false;
        while i < missing.len() {
            let window = self.source.window(&n.holders, self.window);
            let mut j = i;
            let mut bytes = 0u64;
            while j < missing.len() && (j == i || bytes + u64::from(missing[j].1.len) <= window) {
                bytes += u64::from(missing[j].1.len);
                j += 1;
            }
            let reqs: Vec<ChunkRequest> = missing[i..j]
                .iter()
                .map(|(off, c)| ChunkRequest {
                    path: p.to_string(),
                    offset: *off,
                    len: c.len,
                    hash: c.hash,
                    holders: n.holders.clone(),
                })
                .collect();
            // Each chunk is written as it comes (in order), so the temp file shows how far the fetch is; the first
            // failure (in order) ends the step once the window is over, what came before it kept for the next try.
            let window = &missing[i..j];
            let mut failed: Option<Skip> = None;
            self.source.fetch_each(&reqs, &mut |k, res| {
                if failed.is_some() {
                    return;
                }
                let (off, c) = &window[k];
                match res {
                    Ok(data) if data.len() == c.len as usize && hash(&data) == c.hash => match fh.write_at(*off, &data) {
                        Ok(()) => report.fetched_bytes += data.len() as u64,
                        Err(e) => failed = Some(Skip::from(e)),
                    },
                    Ok(_) | Err(FetchError::Corrupt(_)) => failed = Some(Skip::Failed("a device sent data that does not match its hash".into())),
                    Err(FetchError::Unavailable) => waiting = true,
                    Err(FetchError::Failed(why)) => failed = Some(Skip::Failed(why)),
                }
            });
            if let Some(e) = failed {
                return Err(e);
            }
            i = j;
        }
        if waiting {
            // What arrived stays in the temp file; the rest comes when a device that has it connects.
            fh.sync_barrier()?;
            return Err(Skip::Waiting);
        }
        self.finish_build(fh, tmp, local, want, false)
    }

    /// The temp file holds every chunk of `want`: its length, its data durable before the rename, its time and bits,
    /// and its tier. `flushed`: a job built it at that length and a full flush since made it durable
    /// ([`crate::lazy::Chunks::synced`]); else it gets a barrier (ordered before the rename, durable at the batch's full
    /// flush, before its record is committed).
    fn finish_build(&self, fh: Box<dyn FileHandle>, tmp: &str, local: Option<&LocalRecord>, want: &FileInfo, flushed: bool) -> Result<TierMemo, Skip> {
        // (A length already right is left alone: a needless truncate is a metadata write of its own.)
        let cut = fh.len()? != want.size;
        if cut {
            fh.set_len(want.size)?;
        }
        if cut || !flushed {
            fh.sync_barrier()?;
        }
        drop(fh);
        self.fs.set_mtime(tmp, want.mtime_ns)?;
        if self.exec_bits {
            self.fs.set_exec(tmp, want.exec)?;
        }
        let prev = local.and_then(|l| l.tier).map(|t| (chunk::Tier { avg: t.avg }, t.chosen_at));
        let (tier, chosen_at) = chunk::choose_tier(want.size, prev);
        Ok(TierMemo { avg: tier.avg, chosen_at })
    }

    /// Copies a chunk from any local file that has it (checked against the hash: the file may have
    /// changed since it was scanned). True when it was found.
    fn copy_local(&self, store: &dyn IndexStore, to: &dyn FileHandle, off: u64, c: &ChunkRef) -> io::Result<bool> {
        for (src, src_off) in store.chunk_sources(&c.hash, 4)? {
            let Ok(fh) = self.fs.open_read(&src) else { continue };
            let mut buf = vec![0u8; c.len as usize];
            if read_full(&*fh, src_off, &mut buf)? && hash(&buf) == c.hash {
                to.write_at(off, &buf)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Moves our losing content at `p` to a conflict copy and records the copy as a new file.
    fn make_conflict_copy(
        &self,
        store: &mut dyn IndexStore,
        p: &str,
        ours: &LocalRecord,
        meta: &Meta,
    ) -> Result<String, Skip> {
        let loser = &ours.file.info;
        // A read-only device's own change is this device's, whoever wrote the version it was made over.
        let by = if ours.own_change() { self.me } else { loser.modified_by };
        let (copy, fresh) = self.copy_name(store, p, loser, by, meta.mtime_ns)?;
        if !fresh {
            // The copy is here already (another device that kept the same loser made it, and it
            // synced): the loser is kept, `p` is only replaced.
            self.archive_current(p, true)?;
            return Ok(copy);
        }
        self.fs.rename(p, &copy)?;
        self.name_gone(p);
        self.name_added(&copy);
        // The copy is a new file: the scanner would find it too, but recording it now keeps its
        // chunks known for reuse and announces it at once.
        let now = self.fs.lstat(&copy)?.ok_or_else(|| Skip::Failed("the conflict copy vanished".into()))?;
        let info = self.copy_info(&copy, p, loser);
        let rec = match (self.signer, ours.own_change()) {
            // A read-only device's local change, now known only by its stamp: rescan it rather than
            // trust a record that described other content.
            (_, true) => None,
            (Some(signer), false) => Some(LocalRecord {
                file: signer.sign(info),
                sequence: 0,
                invalid: false,
                stamp: Some(stamp_of(&now)),
                tier: ours.tier,
                dataless: false,
                want: false,
            }),
            (None, false) => Some(LocalRecord {
                file: SignedFile { info: FileInfo { version: Version::new(), ..info }, sig: [0; 64] },
                sequence: 0,
                invalid: true,
                stamp: Some(stamp_of(&now)),
                tier: ours.tier,
                dataless: false,
                want: false,
            }),
        };
        if let Some(rec) = rec {
            self.queue(store, rec, true)?;
        } else {
            self.changed_dir(&copy);
        }
        Ok(copy)
    }
}

pub(crate) fn hash(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

/// Reads exactly `buf.len()` bytes at `off`; false when the file is shorter.
fn read_full(fh: &dyn FileHandle, mut off: u64, mut buf: &mut [u8]) -> io::Result<bool> {
    while !buf.is_empty() {
        let n = fh.read_at(off, buf)?;
        if n == 0 {
            return Ok(false);
        }
        off += n as u64;
        buf = &mut buf[n..];
    }
    Ok(true)
}

/// The temp file already holds this chunk at this offset (a resumed download).
fn chunk_at(fh: &dyn FileHandle, off: u64, c: &ChunkRef) -> io::Result<bool> {
    if fh.len()? < off + u64::from(c.len) {
        return Ok(false);
    }
    let mut buf = vec![0u8; c.len as usize];
    Ok(read_full(fh, off, &mut buf)? && hash(&buf) == c.hash)
}
