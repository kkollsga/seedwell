//! Hashing an unhashed file as it is first fetched (SPEC §7G.11, *Listed first, hashed when first fetched*).
//!
//! An on-demand folder's scan records what it finds without reading it: an unhashed version (a size, no chunks). The
//! first device that needs its content asks the version's maker for it in pieces, in order. The maker's [`Stream`]
//! reads each piece once, runs it through the chunker and answers with the bytes and the chunks that ended in them; at
//! the end it checks that the file did not change while it was read (its stamp before the first byte, as recorded, and
//! after the last) and hands back the chunk list, which the maker signs into the version's hashed form. The receiver's
//! [`StreamCheck`] checks each chunk's hash as its bytes arrive and, at the end, that the chunks are the ones the
//! signed version lists.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;

use sha2::{Digest, Sha256};
use seedwell_sync_proto::model::{ChunkRef, FileInfo, FileKind, STATE_DIR, SignedFile, Version};

use crate::chunk::{self, Chunker, Tier};
use crate::fs::{Fs, Meta};
use crate::index::{LocalRecord, Stamp, TierMemo};
use crate::pull::{ChunkRequest, ChunkSource, FetchError, STREAM_PIECE, StreamAsk, StreamFail};
use seedwell_sync_proto::ids::ShortId;

fn stamp_of(m: &Meta) -> Stamp {
    Stamp { size: m.size, mtime_ns: m.mtime_ns, ctime_ns: m.ctime_ns, inode: m.inode }
}

/// Why a piece was not served.
#[derive(Debug)]
pub enum StreamError {
    /// No unhashed version of this device's own at that path (any more): hashed meanwhile, changed, deleted, or not
    /// this device's to hash.
    Gone,
    /// The file changed since it was recorded, or while it was read: nothing of it is recorded.
    Changed,
    /// Not where the read is (a piece out of order): start again from the first.
    OutOfOrder,
    /// The disk could not be read.
    Io(io::Error),
}

impl From<io::Error> for StreamError {
    fn from(e: io::Error) -> Self {
        StreamError::Io(e)
    }
}

/// One piece of a [`Stream`].
#[derive(Clone, Debug)]
pub struct Piece {
    /// The bytes.
    pub data: Vec<u8>,
    /// The chunks that ended inside the bytes read so far and were not handed out before.
    pub chunks: Vec<ChunkRef>,
    /// With the last piece: the whole file's chunks, the file unchanged from its record to its last byte.
    pub done: Option<Hashed>,
}

/// A file read to its end: what its hashed version is made of.
#[derive(Clone, Debug)]
pub struct Hashed {
    /// The version as recorded, with its chunks (to be signed by the maker).
    pub info: FileInfo,
    /// The stamp it had throughout.
    pub stamp: Stamp,
    /// Its tier.
    pub tier: TierMemo,
}

/// The maker's read of one unhashed file for one device: each byte read once, in order.
pub struct Stream {
    info: FileInfo,
    stamp: Stamp,
    tier: TierMemo,
    next: u64,
    chunker: Option<Chunker>,
    all: Vec<ChunkRef>,
    handed: usize,
    /// The last piece handed out (where, how long, its chunks and end), so an answer lost on the way (a slow link that
    /// timed out) can be asked for again: its bytes are read again, the rest is as it was.
    last: Option<(u64, u32, Vec<ChunkRef>, Option<Hashed>)>,
    /// The last piece was served again already: once only (a receiver asking it a third time starts again from 0).
    again: bool,
}

impl Stream {
    /// A read of `rec` (this device's own unhashed version, valid and held) from its first byte. The disk must hold
    /// the file as recorded (its stamp), else [`StreamError::Changed`] (the scan records what is there now).
    pub fn start(fs: &dyn Fs, rec: &LocalRecord) -> Result<Stream, StreamError> {
        let info = &rec.file.info;
        if rec.invalid || rec.dataless || !info.is_unhashed() {
            return Err(StreamError::Gone);
        }
        let now = fs.lstat(&info.path)?.map(|m| stamp_of(&m));
        if now.is_none() || now != rec.stamp {
            return Err(StreamError::Changed);
        }
        let (tier, chosen_at) = chunk::choose_tier(info.size, rec.tier.map(|t| (Tier { avg: t.avg }, t.chosen_at)));
        Ok(Stream {
            info: info.clone(),
            stamp: rec.stamp.expect("checked"),
            tier: TierMemo { avg: tier.avg, chosen_at },
            next: 0,
            chunker: Some(Chunker::new(tier)),
            all: Vec::new(),
            handed: 0,
            last: None,
            again: false,
        })
    }

    /// The version it reads.
    pub fn version(&self) -> &Version {
        &self.info.version
    }

    /// Where the next piece starts.
    pub fn next(&self) -> u64 {
        self.next
    }

    /// Reads the `len` bytes at `offset` (where the last piece ended; fewer only at the end of the file). The last
    /// piece checks the file's stamp again: changed while it was read, it is [`StreamError::Changed`] and nothing is
    /// handed back to record.
    ///
    /// The last piece again (its answer was lost: the receiver asks the same offset and length once more) is read
    /// again and handed back with the same chunks and end, the file's stamp checked again first.
    pub fn piece(&mut self, fs: &dyn Fs, offset: u64, len: u32) -> Result<Piece, StreamError> {
        let size = self.info.size;
        if let Some((at, n, chunks, done)) = self.last.clone().filter(|(at, n, ..)| *at == offset && *n == len && offset != self.next) {
            if std::mem::replace(&mut self.again, true) {
                return Err(StreamError::OutOfOrder);
            }
            if fs.lstat(&self.info.path)?.map(|m| stamp_of(&m)) != Some(self.stamp) {
                return Err(StreamError::Changed);
            }
            let data = self.read(fs, at, u64::from(n).min(size - at) as usize)?;
            return Ok(Piece { data, chunks, done });
        }
        if offset != self.next || offset >= size || len == 0 {
            return Err(StreamError::OutOfOrder);
        }
        let want = u64::from(len).min(size - offset) as usize;
        let data = self.read(fs, offset, want)?;
        let chunker = self.chunker.as_mut().ok_or(StreamError::OutOfOrder)?;
        chunker.feed(&data, &mut self.all);
        self.next += want as u64;
        let mut done = None;
        if self.next == size {
            self.all.extend(self.chunker.take().and_then(Chunker::finish));
            let after = fs.lstat(&self.info.path)?.map(|m| stamp_of(&m));
            if after != Some(self.stamp) {
                return Err(StreamError::Changed);
            }
            done = Some(Hashed { info: FileInfo { chunks: self.all.clone(), ..self.info.clone() }, stamp: self.stamp, tier: self.tier });
        }
        let chunks = self.all[self.handed..].to_vec();
        self.handed = self.all.len();
        self.last = Some((offset, len, chunks.clone(), done.clone()));
        self.again = false;
        Ok(Piece { data, chunks, done })
    }

    /// Every piece was handed out (the last one may still be asked for again).
    pub fn ended(&self) -> bool {
        self.next == self.info.size
    }

    /// `want` bytes at `offset`; fewer on the disk than recorded is a change.
    fn read(&self, fs: &dyn Fs, offset: u64, want: usize) -> Result<Vec<u8>, StreamError> {
        let mut data = vec![0u8; want];
        let fh = fs.open_read(&self.info.path)?;
        let mut got = 0;
        while got < want {
            match fh.read_at(offset + got as u64, &mut data[got..])? {
                // Shorter than recorded: it changed.
                0 => return Err(StreamError::Changed),
                n => got += n,
            }
        }
        Ok(data)
    }
}

/// A receiver's stream of one file cut off in the middle (the maker went away for a while, an answer did not come in
/// time): kept between pull rounds so the next one goes on from where it stopped, while the maker still keeps its
/// read ([`STREAM_IDLE`] there). The temp file holds the bytes fed.
#[derive(Clone)]
pub struct Resume {
    /// The unhashed version streamed.
    pub version: Version,
    /// The check, as far as the bytes came.
    pub check: StreamCheck,
}

/// How long a maker keeps a read nobody asks a piece of, and a receiver its [`Resume`].
pub const STREAM_IDLE: std::time::Duration = std::time::Duration::from_secs(600);

/// The streams of one folder between pull rounds (in [`crate::folder::FolderCore`]). A pull never streams with the
/// folder's core held (a piece can take minutes on a slow link, and the hosts' calls and the scan wait for the core):
/// a round that needs an unhashed file's content notes a job and goes on; whoever drives the folder runs the jobs
/// with the core let go ([`stream_file`]) and hands the end back ([`crate::folder::FolderCore::stream_ended`]); the
/// next round places a finished file and records it.
#[derive(Default)]
pub struct Streams {
    /// Wanted by the last rounds, by path.
    pub(crate) jobs: BTreeMap<String, Wanted>,
    /// Taken ([`crate::folder::FolderCore::take_jobs`]) and not ended yet, by path: the version, and how many (a job
    /// taken again before the one before it ended, as a race allows, runs after it). A round leaves those paths alone
    /// (their temp files are being written).
    pub(crate) running: HashMap<String, (Version, u32)>,
    /// The peers' chunks of hashed files fetched apart so far, by path ([`ChunkJob`]).
    pub(crate) chunks: HashMap<String, Chunks>,
    /// Cut off in the middle, by path, and when (the clock's ns): dropped after [`STREAM_IDLE`], or when another
    /// version is wanted there.
    pub(crate) resume: HashMap<String, (Resume, i64)>,
    /// Finished, to place, by path.
    pub(crate) prepared: HashMap<String, Prepared>,
    /// Taken by the pull round running now to place ([`Self::prepared`], a build with no chunk left), until that round
    /// has committed (or failed): its bytes are all here, its record says so only from that commit.
    pub(crate) placing: std::collections::HashSet<String>,
    /// What that round took out to place them and has not placed yet, by path, its temp file's stamp as the round left
    /// it: put back by [`Self::placed`] for each it did not place after all (a rename refused, as Windows refuses one while another
    /// program has the file open; a record not committed), so the file stays finished and the next round places it
    /// without fetching it again.
    pub(crate) taken: HashMap<String, Taken>,
    /// **Tests:** the round that takes a finished download to place pauses this long first, the core held (a slow disk
    /// under load: the bytes are here, and the round has yet to rename and commit them).
    pub test_place_pause: std::time::Duration,
    /// Failed, by path: the version and why. The next round that wants that version says so, once.
    pub(crate) failed: HashMap<String, (Version, String)>,
    /// Running jobs that have every byte of their file ([`Self::whole`]).
    pub(crate) whole: std::collections::HashSet<String>,
    /// Monotonic counter incremented each time [`Self::whole`] marks a download finished.
    pub(crate) whole_gen: u64,
    /// Generation of the most recent [`Self::whole`] call for each active path, so an on-demand fetch
    /// can tell a single slow recording pass from a new retry of the same bytes.
    pub(crate) finished_gen: HashMap<String, u64>,
    /// Whole files the jobs built and handed to the drive without order so far ([`Chunks::synced`]).
    pub(crate) synced: u64,
    /// By volume, the last of those that a full flush there made durable: a round places those on it up to that number
    /// without another ([`crate::pull`]).
    pub(crate) flushed: HashMap<u64, u64>,
    /// How much of each path's version its download has in its temp file so far (chunks found here or fetched, a
    /// stream's bytes), by path, as its jobs said ([`Report::here`]): the bytes the time left counts as here already
    /// ([`Self::here_total`]). Kept until the version is no longer wanted there ([`Self::keep_here`]).
    pub(crate) here: HashMap<String, (Version, u64)>,
    /// Their sum.
    pub(crate) here_total: u64,
    /// The bytes needed as last worked out ([`Self::need_taken`]) are of this generation.
    pub(crate) need_gen: u64,
    /// Bytes that stopped counting as here (placed, or no longer wanted), by the generation of the bytes needed then:
    /// those of the generation the folder shows still count, as its bytes needed still count them ([`Self::left_since`]).
    pub(crate) left: BTreeMap<u64, u64>,
    /// A version found no longer wanted while its job still runs ([`Self::keep_here`]): what the job says of it is not
    /// counted, until the path's job ends.
    pub(crate) unwanted: HashMap<String, Version>,
    /// Paths whose job came to its end ([`Self::job_ended`]: done, failed, or its temp file gone) and that no round has
    /// looked at since ([`Self::ready`]; a placing round takes each off as it takes its step, a full round all of them
    /// once it has read every need).
    pub(crate) ended: BTreeSet<String>,
}

/// A finished download a round took out of the jobs' state to place ([`Streams::taken`]).
pub(crate) enum Taken {
    /// A build with no chunk left ([`Streams::chunks`]).
    Chunks(Chunks),
    /// A stream that ended whole ([`Streams::prepared`]).
    Stream(Prepared),
}

impl Streams {
    /// A round took the finished download of `path` out to place it ([`Self::placing`]): put back as it is if the round
    /// does not place it ([`Self::placed`]).
    pub(crate) fn take_to_place(&mut self, path: &str, taken: Taken) {
        self.placing.insert(path.to_string());
        self.taken.insert(path.to_string(), taken);
    }

    /// The round that took `path` to place changed its temp file (its length, its time) and left it as `m` says: the
    /// download put back if the placing fails is that file.
    pub(crate) fn retake(&mut self, path: &str, m: &Meta) {
        match self.taken.get_mut(path) {
            Some(Taken::Chunks(c)) => c.tmp = stamp_meta(m),
            Some(Taken::Stream(p)) => p.tmp = (m.inode, m.mtime_ns),
            None => {}
        }
    }

    /// The round that took `path` to place renamed and recorded it: nothing of it is put back.
    pub(crate) fn placed_one(&mut self, path: &str) {
        self.taken.remove(path);
    }

    /// The round that took `path` to place found its temp file not as the download left it (changed or gone): nothing of
    /// it is put back.
    pub(crate) fn not_taken(&mut self, path: &str) {
        self.taken.remove(path);
    }
}

/// What a running job says as it goes ([`run_jobs`]); the app's lanes hand it to the folder's jobs' state
/// ([`Streams`], which implements it).
pub trait Report {
    /// Every byte of `path` is here and checked ([`Streams::whole`]).
    fn whole(&self, path: &str);
    /// The temp file of `path` holds `bytes` of `version` now ([`Streams::here`]).
    fn here(&self, path: &str, version: &Version, bytes: u64);
}

/// A run nobody follows.
impl Report for () {
    fn whole(&self, _: &str) {}
    fn here(&self, _: &str, _: &Version, _: u64) {}
}

impl Report for std::sync::Mutex<Streams> {
    fn whole(&self, path: &str) {
        lock(self).whole(path);
    }
    fn here(&self, path: &str, version: &Version, bytes: u64) {
        lock(self).here(path, version, bytes);
    }
}

/// A run that says only when its one file is whole ([`run_job`]).
struct OnWhole<'a>(&'a dyn Fn());

impl Report for OnWhole<'_> {
    fn whole(&self, _: &str) {
        (self.0)();
    }
    fn here(&self, _: &str, _: &Version, _: u64) {}
}

/// What a round wants done with the core let go.
pub enum Wanted {
    /// A stream of this unhashed version.
    Stream(SignedFile),
    /// These chunks of a hashed file from peers.
    Chunks(ChunkJob),
}

/// Work to do with the folder's core let go ([`run_job`]).
pub enum Job {
    /// A stream of an unhashed file (boxed: its check holds a hasher's state).
    Stream(Box<StreamJob>),
    /// A hashed file's build.
    Chunks(Box<ChunkJob>),
}

/// What an earlier job of a hashed file left ([`ChunkJob::known`]): the temp file as it was then (file id, size,
/// mtime), and the chunks still missing.
pub type Known = ((u64, u64, i64), Vec<(u64, ChunkRef)>);

impl Job {
    /// The path it is for.
    pub fn path(&self) -> &str {
        match self {
            Job::Stream(j) => &j.path,
            Job::Chunks(j) => &j.path,
        }
    }
}

/// How a [`Job`] ended.
pub enum JobEnd {
    /// A stream's.
    Stream(StreamEnd),
    /// A fetch of chunks'.
    Chunks(ChunksEnd),
}

/// A hashed file to build in its temp file with the folder's core let go (SPEC §7G.2): every disk read and network wait
/// of it (the clone of our old version, chunks found in other local files, the check of a temp file left over, the
/// peers' chunks) is the job's; the round that notes it does none, and a later round places the file.
#[derive(Clone, Debug)]
pub struct ChunkJob {
    /// The path (wire form).
    pub path: String,
    /// Its temp file ([`crate::pull::temp_path`]).
    pub tmp: String,
    /// The version to build.
    pub version: Version,
    /// Its chunks.
    pub chunks: Vec<ChunkRef>,
    /// Our version at the path to start from (its stamp as recorded and its chunks), when there is one: cloned only if
    /// the file has that stamp before and after the copy (a save during the copy would mix its bytes in).
    pub old: Option<(Stamp, Vec<ChunkRef>)>,
    /// What an earlier job left (the temp file as it was then, and the chunks still missing), trusted only while the
    /// temp file is still so.
    pub known: Option<Known>,
    /// The devices that hold the version.
    pub holders: Vec<ShortId>,
    /// Our record at the path when the job was noted (its version and stamp): the file is placed only while it is
    /// still so.
    pub local: Option<(Version, Option<Stamp>)>,
}

/// How far a job came ([`build_chunks`]): the chunks still to come (none: the temp file is whole), the temp file as
/// the job left it (file id, size, mtime), and our record as the job started from it; a later round trusts the temp
/// file only while both are still so.
#[derive(Clone, Debug)]
pub struct Chunks {
    /// The version.
    pub version: Version,
    /// The temp file as left.
    pub tmp: (u64, u64, i64),
    /// Still to come.
    pub remaining: Vec<(u64, ChunkRef)>,
    /// Our record at the path as the job started ([`ChunkJob::local`]).
    pub local: Option<(Version, Option<Stamp>)>,
    /// Whole, its data handed to the drive as the [`Streams::synced`]-th such file ([`Streams::job_ended`] numbers it):
    /// placed once a full flush on its volume covers that number.
    pub synced: u64,
    /// The volume its temp file is on ([`crate::fs::Fs::volume_of`]).
    pub volume: u64,
}

/// How a fetch of chunks ended.
pub enum ChunksEnd {
    /// As far as it came ([`Chunks::remaining`] empty: all of it).
    Fetched(Chunks),
    /// A device sent what does not match its hash, or the fetch failed: what came is in the temp file, which the next
    /// job checks chunk by chunk again.
    Failed(String),
    /// The temp file is gone (or not a file): the next job starts over.
    Gone,
}

fn stamp_meta(m: &Meta) -> (u64, u64, i64) {
    (m.inode, m.size, m.mtime_ns)
}

fn read_full(fh: &dyn crate::fs::FileHandle, mut off: u64, mut buf: &mut [u8]) -> io::Result<bool> {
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

/// How many hashed files one batch of builds takes at most ([`build_chunks_many`], the app's lane of them): enough for
/// their chunks to fill a link's round trip many times over (a request per file at 30 ms each is 30 ms a file), few
/// enough that a batch ends, and its files are placed, every second or so.
pub const BATCH_FILES: usize = 512;

/// And how many bytes of them: a file bigger than this is built alone (its chunks fill windows of their own).
pub const BATCH_BYTES: u64 = 16 << 20;

impl ChunkJob {
    /// The size of the version it builds.
    pub fn size(&self) -> u64 {
        self.chunks.iter().map(|c| u64::from(c.len)).sum()
    }
}

/// The local part of a build ([`build_chunks_many`]): a temp file an earlier job left as it was, or one left over
/// checked chunk by chunk, or our old version cloned (only if it is unchanged from before to after the copy); then each
/// chunk still missing from another local file that has it (`index`, a read-only view: every chunk checked against its
/// hash). The chunks still to come from peers and the temp file's id, or `None` when there is no temp file to write.
fn build_local(fs: &dyn Fs, index: &dyn crate::index::IndexStore, job: &mut ChunkJob) -> io::Result<Option<Local>> {
    let left = fs.lstat(&job.tmp)?;
    let missing: Vec<(u64, ChunkRef)> = match job.known.take() {
        Some((at, still)) if left.as_ref().is_some_and(|m| m.kind == FileKind::File && stamp_meta(m) == at) => still,
        _ => {
            // A leftover that is not a file (a symlink a step was making when it stopped) would fail every time.
            match left.as_ref().map(|m| m.kind) {
                Some(FileKind::Symlink) => fs.remove_file(&job.tmp)?,
                Some(FileKind::Dir) => fs.remove_dir(&job.tmp)?,
                _ => {}
            }
            let resumed = left.is_some_and(|m| m.kind == FileKind::File);
            let mut in_place: HashMap<u64, [u8; 32]> = HashMap::new();
            if !resumed && let Some((stamp, chunks)) = &job.old {
                let before = fs.lstat(&job.path)?.map(|m| stamp_of(&m));
                if before == Some(*stamp) {
                    fs.copy(&job.path, &job.tmp)?;
                    // Saved to during the copy: what was copied may be part old and part new. Not trusted.
                    if fs.lstat(&job.path)?.map(|m| stamp_of(&m)) == Some(*stamp) {
                        in_place.extend(crate::index::offsets(chunks).map(|(off, c)| (off, c.hash)));
                    } else {
                        fs.remove_file(&job.tmp)?;
                    }
                }
            }
            let fh = fs.open_rw(&job.tmp)?;
            let mut missing = Vec::new();
            for (off, c) in crate::index::offsets(&job.chunks) {
                if in_place.get(&off) == Some(&c.hash) {
                    continue;
                }
                let mut buf = vec![0u8; c.len as usize];
                if resumed && fh.len()? >= off + u64::from(c.len) && read_full(&*fh, off, &mut buf)? && crate::pull::hash(&buf) == c.hash {
                    continue;
                }
                // From another local file that has the chunk (checked: that file may have changed since it was scanned).
                let mut found = false;
                for (src, src_off) in index.chunk_sources(&c.hash, 4)? {
                    let Ok(from) = fs.open_read(&src) else { continue };
                    if read_full(&*from, src_off, &mut buf)? && crate::pull::hash(&buf) == c.hash {
                        fh.write_at(off, &buf)?;
                        found = true;
                        break;
                    }
                }
                if !found {
                    missing.push((off, *c));
                }
            }
            // (No flush: the next job trusts what is here only while this process runs, which reads it back from the
            // cache; after a stop a leftover is checked chunk by chunk.)
            missing
        }
    };
    Ok(fs.lstat(&job.tmp)?.filter(|m| m.kind == FileKind::File).map(|m| (missing, m.inode)))
}

/// A path or its folder is not there (any more).
fn gone(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory)
}

/// What a build's local part left ([`build_local`]): the chunks still to come from peers (by offset), and the temp file's id.
type Local = (Vec<(u64, ChunkRef)>, u64);

/// One file of a batch ([`build_chunks_many`]) as far as it came.
struct Build {
    job: ChunkJob,
    /// Its temp file's id after the local part: a later open of another file there writes nothing of it.
    inode: u64,
    /// The chunks to ask peers for.
    missing: Vec<(u64, ChunkRef)>,
    /// Of those, the ones not answered yet.
    left: usize,
    /// The ones that did not come.
    remaining: Vec<(u64, ChunkRef)>,
    /// Why it failed (a chunk that did not check, a write): its other chunks are not asked for.
    failed: Option<String>,
    /// Its temp file could not be opened or written (as a build's own disk error).
    error: Option<io::Error>,
    /// How it ended, once it did.
    end: Option<io::Result<ChunksEnd>>,
    /// Bytes of it in its temp file ([`Report::here`]).
    here: u64,
}

impl Build {
    /// It has `bytes` more of its version in its temp file.
    fn more(&mut self, bytes: u64, report: &dyn Report) {
        self.here += bytes;
        report.here(&self.job.path, &self.job.version, self.here);
    }

    /// Its temp file is gone (or another file): it ends, none of it here.
    fn gone(&mut self, report: &dyn Report) {
        self.here = 0;
        report.here(&self.job.path, &self.job.version, 0);
        self.end = Some(Ok(ChunksEnd::Gone));
    }

    /// A chunk of it given up on: not asked, or not answered.
    fn give_up(&mut self, k: usize) {
        self.remaining.push(self.missing[k]);
        self.left -= 1;
    }

    /// Ends it, once nothing of it is on its way ([`Self::end_of`]).
    fn finish(&mut self, fs: &dyn Fs, fh: Option<Box<dyn crate::fs::FileHandle>>, report: &dyn Report) {
        let end = self.end_of(fs, fh, report);
        self.end = Some(end);
    }

    /// Its end: failed, or the temp file as it is now with the chunks that did not come. Whole, it is cut to its length
    /// and handed to the drive first (`fh`: its temp file, open already).
    fn end_of(&mut self, fs: &dyn Fs, fh: Option<Box<dyn crate::fs::FileHandle>>, report: &dyn Report) -> io::Result<ChunksEnd> {
        if let Some(e) = self.error.take() {
            return Err(e);
        }
        if let Some(why) = self.failed.take() {
            return Ok(ChunksEnd::Failed(why));
        }
        if self.remaining.is_empty() {
            // Every byte is here and checked: it counts as finished from now on, before the last steps (a flush can be
            // slow under load), or a fetch waiting on it would see the device it came from send nothing and give up.
            report.whole(&self.job.path);
            // Whole: its length as wanted (a clone of a longer old version is cut), then its data handed to the drive.
            // Not ordered and not waited for (a barrier costs a full flush on some disks, 15 ms on a USB SSD): the round
            // places it only after a full flush made since ([`Streams::flushed`]), one for every file finished before it.
            let fh = match fh {
                Some(fh) => fh,
                // (Nothing came from peers: the local part left it a moment ago. Gone since, its folder too: gone.)
                None => match fs.lstat(&self.job.tmp)? {
                    Some(m) if m.kind == FileKind::File && m.inode == self.inode => match fs.open_rw(&self.job.tmp) {
                        Ok(fh) => fh,
                        Err(e) if gone(&e) => return Ok(ChunksEnd::Gone),
                        Err(e) => return Err(e),
                    },
                    _ => return Ok(ChunksEnd::Gone),
                },
            };
            fh.set_len(self.job.size())?;
            fh.sync_unordered()?;
        } else {
            drop(fh);
        }
        let Some(m) = fs.lstat(&self.job.tmp)? else { return Ok(ChunksEnd::Gone) };
        // The disk it is on: a full flush covers the files synced on its own drive only.
        let volume = if self.remaining.is_empty() { fs.volume_of(&self.job.tmp)? } else { 0 };
        let remaining = std::mem::take(&mut self.remaining);
        Ok(ChunksEnd::Fetched(Chunks { version: self.job.version.clone(), tmp: stamp_meta(&m), remaining, local: self.job.local.clone(), synced: 0, volume }))
    }
}

/// Builds `jobs`' files (each its own path) in their temp files (SPEC §7G.2) with the folder's core let go. Each
/// file's local part is its own ([`build_local`]); then the chunks still missing of all of them are asked of peers
/// together, in windows of at most `window` bytes, file after file, so many small files cost one pipelined stream of
/// requests and not a round trip each. Every chunk is checked and written to its own file as it comes (a host shows how
/// far a fetch is, and `report` hears how much of each is here), and each file is finished as soon as its last chunk is
/// in: `report` told it is whole, then
/// cut to its length and handed to the drive. Blocking, and holding nothing of the folder's. `stop` is asked between
/// windows; `fetched` counts the bytes that came from peers.
///
/// Each file ends alone, one end per job (in the order of `jobs`): a chunk that does not check or a write that fails
/// fails that file only (its chunks not asked yet are not asked); a chunk not there now (a device away) leaves that
/// file's chunk to come and nothing else; a temp file gone ends that file only. A disk error of one file is its own
/// `Err`.
#[allow(clippy::too_many_arguments)]
pub fn build_chunks_many(
    fs: &dyn Fs,
    source: &dyn ChunkSource,
    index: &dyn crate::index::IndexStore,
    jobs: Vec<ChunkJob>,
    stop: &dyn Fn() -> bool,
    window: u64,
    fetched: &mut u64,
    report: &dyn Report,
) -> Vec<(String, io::Result<ChunksEnd>)> {
    let mut builds: Vec<Build> = jobs
        .into_iter()
        .map(|mut job| {
            let local = build_local(fs, index, &mut job);
            let mut b = Build { job, inode: 0, missing: Vec::new(), left: 0, remaining: Vec::new(), failed: None, error: None, end: None, here: 0 };
            match local {
                Err(e) => b.end = Some(Err(e)),
                Ok(None) => b.end = Some(Ok(ChunksEnd::Gone)),
                // No device has it now: all of it to come later.
                Ok(Some((missing, inode))) if b.job.holders.is_empty() => (b.inode, b.remaining) = (inode, missing),
                Ok(Some((missing, inode))) => (b.inode, b.left, b.missing) = (inode, missing.len(), missing),
            }
            if b.end.is_none() {
                // What the local part found, of all of it.
                let to_come: u64 = b.missing.iter().chain(&b.remaining).map(|(_, c)| u64::from(c.len)).sum();
                b.more(b.job.size().saturating_sub(to_come), report);
            }
            b
        })
        .collect();
    // Those with nothing to ask for end now.
    for b in builds.iter_mut().filter(|b| b.end.is_none() && b.left == 0) {
        b.finish(fs, None, report);
    }
    // Every chunk to ask for, file after file: (its file, which of the file's missing chunks).
    let asks: Vec<(usize, usize)> = builds.iter().enumerate().filter(|(_, b)| b.end.is_none()).flat_map(|(i, b)| (0..b.left).map(move |k| (i, k))).collect();
    // The temp file written to now (answers come in order, so one file's open at a time).
    let mut open: Option<(usize, Box<dyn crate::fs::FileHandle>)> = None;
    let mut next = 0;
    while next < asks.len() {
        let stopped = stop();
        // The next window: at least one chunk, at most `window` bytes (as many as the link to the next chunk's holders
        // carries in a few seconds); the chunks of a file that failed are not asked.
        let size = source.window(&builds[asks[next].0].job.holders, window);
        let mut win: Vec<(usize, usize)> = Vec::new();
        let mut bytes = 0u64;
        while next < asks.len() {
            let (i, k) = asks[next];
            let b = &mut builds[i];
            if b.end.is_some() {
                next += 1;
                continue;
            }
            if stopped || b.failed.is_some() || b.error.is_some() {
                b.give_up(k);
                if b.left == 0 {
                    // (Its handle closed first: its stamp is read after, and NTFS may move its time on close.)
                    let fh = open.take_if(|(at, _)| *at == i).map(|(_, fh)| fh);
                    b.finish(fs, fh, report);
                }
                next += 1;
                continue;
            }
            let len = u64::from(b.missing[k].1.len);
            if !win.is_empty() && bytes + len > size {
                break;
            }
            bytes += len;
            win.push((i, k));
            next += 1;
        }
        if win.is_empty() {
            continue;
        }
        let reqs: Vec<ChunkRequest> = win
            .iter()
            .map(|&(i, k)| {
                let (b, (off, c)) = (&builds[i], builds[i].missing[k]);
                ChunkRequest { path: b.job.path.clone(), offset: off, len: c.len, hash: c.hash, holders: b.job.holders.clone() }
            })
            .collect();
        let mut answered = vec![false; win.len()];
        source.fetch_each(&reqs, &mut |n, res| {
            let Some(&(i, k)) = win.get(n) else { return };
            if std::mem::replace(&mut answered[n], true) {
                return;
            }
            let b = &mut builds[i];
            if b.end.is_some() {
                return;
            }
            let (off, c) = b.missing[k];
            if b.failed.is_some() || b.error.is_some() {
                b.give_up(k);
            } else {
                match res {
                    Ok(data) if data.len() == c.len as usize && crate::pull::hash(&data) == c.hash => {
                        // Its temp file, open already or opened now: only the one the local part left (an open makes
                        // a file that is not there, and its folder may be gone too). Gone or another file since (it
                        // was removed, or removed and made again): it ends, and nothing of it is written.
                        if open.as_ref().is_none_or(|(at, _)| *at != i) {
                            open = None;
                            match fs.lstat(&b.job.tmp) {
                                Ok(Some(m)) if m.kind == FileKind::File && m.inode == b.inode => match fs.open_rw(&b.job.tmp) {
                                    Ok(fh) => open = Some((i, fh)),
                                    Err(e) if gone(&e) => b.gone(report),
                                    Err(e) => b.error = Some(e),
                                },
                                Ok(_) => b.gone(report),
                                Err(e) if gone(&e) => b.gone(report),
                                Err(e) => b.error = Some(e),
                            }
                        }
                        match &open {
                            Some((at, fh)) if *at == i => match fh.write_at(off, &data) {
                                Ok(()) => {
                                    *fetched += data.len() as u64;
                                    b.left -= 1;
                                    b.more(data.len() as u64, report);
                                }
                                Err(e) => {
                                    b.failed = Some(e.to_string());
                                    b.give_up(k);
                                }
                            },
                            _ => b.give_up(k),
                        }
                    }
                    Ok(_) | Err(FetchError::Corrupt(_)) => {
                        b.failed = Some("a device sent data that does not match its hash".into());
                        b.give_up(k);
                    }
                    Err(FetchError::Unavailable) => b.give_up(k),
                    Err(FetchError::Failed(why)) => {
                        b.failed = Some(why);
                        b.give_up(k);
                    }
                }
            }
            if b.left == 0 && b.end.is_none() {
                let fh = open.take_if(|(at, _)| *at == i).map(|(_, fh)| fh);
                b.finish(fs, fh, report);
            }
        });
        // A request the source never answered: to come later (never taken for written).
        for (n, &(i, k)) in win.iter().enumerate() {
            let b = &mut builds[i];
            if !answered[n] && b.end.is_none() {
                b.give_up(k);
                if b.left == 0 {
                    let fh = open.take_if(|(at, _)| *at == i).map(|(_, fh)| fh);
                    b.finish(fs, fh, report);
                }
            }
        }
    }
    drop(open);
    builds
        .into_iter()
        .map(|mut b| {
            // (Every file ends above; one that did not is as far as it came.)
            if b.end.is_none() {
                b.finish(fs, None, report);
            }
            (b.job.path.clone(), b.end.expect("ended"))
        })
        .collect()
}

/// Builds one `job`'s file in its temp file ([`build_chunks_many`], a batch of one): `whole` is called once every byte
/// is here and checked.
#[allow(clippy::too_many_arguments)]
pub fn build_chunks(
    fs: &dyn Fs,
    source: &dyn ChunkSource,
    index: &dyn crate::index::IndexStore,
    job: ChunkJob,
    stop: &dyn Fn() -> bool,
    window: u64,
    fetched: &mut u64,
    whole: &dyn Fn(),
) -> io::Result<ChunksEnd> {
    let mut ends = build_chunks_many(fs, source, index, vec![job], stop, window, fetched, &OnWhole(whole));
    ends.pop().expect("one job, one end").1
}

/// Runs a [`Job`] with the folder's core let go: a stream ([`stream_file`]) or a hashed file's build ([`build_chunks`],
/// `index` a read-only view of the folder's index, peers asked in windows of `window` bytes).
/// `whole` is called once every byte is here and checked, before the job's last steps (its length, its flush): from
/// then on its path counts as finished ([`Streams::whole`]).
#[allow(clippy::too_many_arguments)]
pub fn run_job(
    fs: &dyn Fs,
    source: &dyn ChunkSource,
    index: &dyn crate::index::IndexStore,
    job: Job,
    stop: &dyn Fn() -> bool,
    window: u64,
    fetched: &mut u64,
    whole: &dyn Fn(),
) -> io::Result<JobEnd> {
    Ok(match job {
        Job::Stream(j) => JobEnd::Stream(stream_file(fs, source, *j, stop, fetched, &OnWhole(whole))?),
        Job::Chunks(j) => JobEnd::Chunks(build_chunks(fs, source, index, *j, stop, window, fetched, whole)?),
    })
}

/// Runs `jobs` (one per path) with the folder's core let go, as [`run_job`] does each: the streams one after another,
/// the hashed files' builds together ([`build_chunks_many`]: their chunks asked of peers in one stream of requests).
/// One end per job, each its own (a disk error of one is its `Err` alone); `report` hears how far each file is, and
/// when every byte of one is here and checked.
#[allow(clippy::too_many_arguments)]
pub fn run_jobs(
    fs: &dyn Fs,
    source: &dyn ChunkSource,
    index: &dyn crate::index::IndexStore,
    jobs: Vec<Job>,
    stop: &dyn Fn() -> bool,
    window: u64,
    fetched: &mut u64,
    report: &dyn Report,
) -> Vec<(String, io::Result<JobEnd>)> {
    let mut ends = Vec::with_capacity(jobs.len());
    let mut builds = Vec::new();
    for job in jobs {
        match job {
            Job::Stream(j) => {
                let path = j.path.clone();
                let end = stream_file(fs, source, *j, stop, fetched, report).map(JobEnd::Stream);
                ends.push((path, end));
            }
            Job::Chunks(j) => builds.push(*j),
        }
    }
    if !builds.is_empty() {
        let built = build_chunks_many(fs, source, index, builds, stop, window, fetched, report);
        ends.extend(built.into_iter().map(|(p, e)| (p, e.map(JobEnd::Chunks))));
    }
    ends
}

/// Locks the jobs' state ([`Streams`]), poisoned or not (it holds no invariant a panic could break halfway).
pub fn lock(m: &std::sync::Mutex<Streams>) -> std::sync::MutexGuard<'_, Streams> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Streams {
    /// The download of `path` came to its end and waits for a pull round to place and record it: a stream that ended
    /// whole, or a build with no chunk left to come, also while the round that took it places it. Its bytes are all
    /// here; until that round commits, its record still says it is not.
    pub fn finished(&self, path: &str) -> bool {
        self.whole.contains(path)
            || self.prepared.contains_key(path)
            || self.placing.contains(path)
            || self.chunks.get(path).is_some_and(|c| c.remaining.is_empty())
    }

    /// A job for `path` is taken and has not ended yet: it waits its turn in a lane, or runs. A path that has none and is
    /// not [`Self::finished`] either has nothing on its way here, or was placed and its download let go of.
    pub fn job_taken(&self, path: &str) -> bool {
        self.running.contains_key(path)
    }

    /// What the jobs' state holds of `path`, in words (for a fetch that gives up to say where its files were): its job
    /// noted, running (how many), whole, prepared, being placed, its chunks (how many still to come), cut off, failed
    /// (why), ended and not looked at yet, the bytes its temp file holds; "nothing" when none of these.
    pub fn describe(&self, path: &str) -> String {
        let mut out: Vec<String> = Vec::new();
        if self.jobs.contains_key(path) {
            out.push("noted".into());
        }
        if let Some((_, n)) = self.running.get(path) {
            out.push(format!("running ×{n}"));
        }
        if self.whole.contains(path) {
            out.push("whole".into());
        }
        if self.prepared.contains_key(path) {
            out.push("prepared".into());
        }
        if self.placing.contains(path) {
            out.push("placing".into());
        }
        if let Some(c) = self.chunks.get(path) {
            out.push(format!("chunks ({} to come)", c.remaining.len()));
        }
        if self.resume.contains_key(path) {
            out.push("cut off".into());
        }
        if let Some((_, why)) = self.failed.get(path) {
            out.push(format!("failed ({why})"));
        }
        if self.ended.contains(path) {
            out.push("ended".into());
        }
        if let Some((_, b)) = self.here.get(path) {
            out.push(format!("{b} bytes here"));
        }
        if out.is_empty() { "nothing".into() } else { out.join(", ") }
    }

    /// Every byte of the running job for `path` is here ([`run_job`]'s `whole`): finished until its end is handed in
    /// ([`Self::job_ended`], which takes the mark off as it hands the file over, so the path never stops counting).
    pub fn whole(&mut self, path: &str) {
        self.whole_gen = self.whole_gen.wrapping_add(1).max(1);
        self.whole.insert(path.to_string());
        self.finished_gen.insert(path.to_string(), self.whole_gen);
    }

    /// Generation of the most recent [`Self::whole`] call for `path` (0 if none recorded).
    pub fn finished_gen(&self, path: &str) -> u64 {
        self.finished_gen.get(path).copied().unwrap_or(0)
    }

    /// The temp file of `path` holds `bytes` of `version` now (a running job's [`Report::here`]); not counted for a
    /// version found no longer wanted meanwhile ([`Self::keep_here`]).
    pub fn here(&mut self, path: &str, version: &Version, bytes: u64) {
        if self.unwanted.get(path) == Some(version) {
            return;
        }
        let before = self.here.insert(path.to_string(), (version.clone(), bytes)).map_or(0, |(_, b)| b);
        self.here_total = self.here_total.saturating_sub(before) + bytes;
    }

    /// How much of `path`'s download is in its temp file now, as its job last said ([`Self::here`]): what a running
    /// batch has of each file, which grows while its bytes come.
    pub fn here_of(&self, path: &str) -> u64 {
        self.here.get(path).map_or(0, |(_, b)| *b)
    }

    /// Nothing of `path` counts as here any more. `left`: because its version is not needed any more (placed, or
    /// another wanted there), which the bytes needed in force still count ([`Self::left_since`]); else its bytes are
    /// to come again (a download that failed, or whose temp file is gone), and nothing counts them.
    fn forget_here(&mut self, path: &str, left: bool) {
        self.finished_gen.remove(path);
        if let Some((_, b)) = self.here.remove(path) {
            self.here_total = self.here_total.saturating_sub(b);
            if left && b > 0 {
                *self.left.entry(self.need_gen).or_default() += b;
            }
        }
    }

    /// The bytes needed were worked out just now, from the same records as the bytes here (the caller holds the
    /// folder's core): their generation, to show them with ([`Self::left_since`], [`Self::need_shown`]). What stops
    /// counting as here from now on is of this generation.
    pub fn need_taken(&mut self) -> u64 {
        self.need_gen += 1;
        self.need_gen
    }

    /// The bytes that stopped counting as here since the bytes needed of generation `era` were worked out: placed or
    /// no longer wanted, so left out of [`Self::here_total`], while bytes needed that old still count them. The time
    /// left is those bytes needed less [`Self::here_total`] less these: a file placed between a round's commit and the
    /// folder showing the bytes needed it left never counts as all still to come.
    pub fn left_since(&self, era: u64) -> u64 {
        self.left.range(era..).map(|(_, b)| b).sum()
    }

    /// The bytes needed of generation `era` are shown now: what left before them is in them. Kept a few generations
    /// longer, for a look that read the bytes needed just before they were shown and this right after.
    pub fn need_shown(&mut self, era: u64) {
        self.left = self.left.split_off(&era.saturating_sub(4));
    }

    /// The bytes of the wanted versions' downloads here already, not placed yet ([`Self::here`]): a folder's time left
    /// is the bytes it needs less these. Exact whatever happened to the bytes that came (a stream that started again
    /// from its first byte, a temp file gone, a version that came for nothing): only what is in the temp files of the
    /// versions still wanted counts, once [`Self::keep_here`] ran with the need of now.
    pub fn here_total(&self) -> u64 {
        self.here_total
    }

    /// Keeps counting only the versions `wanted` (at the path, now): a file placed, or a version another replaced,
    /// no longer counts. One whose job still runs is not counted again until that job ends. Run it whenever the
    /// bytes needed are worked out (they count each file until it is placed).
    pub fn keep_here(&mut self, wanted: impl Fn(&str, &Version) -> bool) {
        let gone: Vec<(String, Version)> = self.here.iter().filter(|(p, (v, _))| !wanted(p, v)).map(|(p, (v, _))| (p.clone(), v.clone())).collect();
        for (p, v) in gone {
            self.forget_here(&p, true);
            if self.running.contains_key(&p) {
                self.unwanted.insert(p, v);
            }
        }
    }

    /// The round that took [`Self::placing`] to place is over: those it placed (their version not wanted any more, as
    /// `wanted` says now) no longer count as here ([`Self::here_total`]), in time with the bytes needed, which they left
    /// too. Costs what the round placed, not every download here ([`Self::keep_here`] still runs when a pull settles).
    /// A download it took and did not place ([`Self::taken`], never [`Self::placed_one`]) is put back as the round left
    /// it: finished, for the next round to place.
    pub(crate) fn placed(&mut self, wanted: impl Fn(&str, &Version) -> bool) {
        for p in std::mem::take(&mut self.placing) {
            // Not placed after all (a step that failed leaves the need as it was: the core is held for the round).
            match self.taken.remove(&p) {
                Some(Taken::Chunks(c)) => {
                    self.chunks.entry(p.clone()).or_insert(c);
                }
                Some(Taken::Stream(pr)) => {
                    self.prepared.entry(p.clone()).or_insert(pr);
                }
                None => {}
            }
            if self.here.get(&p).is_some_and(|(v, _)| !wanted(&p, v)) {
                self.forget_here(&p, true);
            }
        }
    }

    /// The paths a placing round looks at ([`crate::pull::Puller::place`]): every download that came to its end and
    /// waits to be placed ([`Self::finished`], less those still running), every failure not said yet, and the paths
    /// whose job ended since a round last looked at them (a temp file gone: the round notes the job again). What a
    /// round does not place stays finished, and a path whose job ended stays among them until a round took its step
    /// (or a full round read every need), so the next call has it again; the running ones come once their job ends.
    pub fn ready(&mut self) -> Vec<String> {
        let mut out = self.ended.clone();
        out.extend(self.prepared.keys().cloned());
        out.extend(self.chunks.iter().filter(|(_, c)| c.remaining.is_empty()).map(|(p, _)| p.clone()));
        out.extend(self.failed.keys().cloned());
        out.retain(|p| !self.running.contains_key(p) && !self.whole.contains(p));
        out.into_iter().collect()
    }

    /// Some download waits to be placed ([`Self::finished`]).
    pub fn any_finished(&self) -> bool {
        !self.prepared.is_empty() || self.chunks.values().any(|c| c.remaining.is_empty())
    }

    /// How a job for `path` ended ([`crate::folder::FolderCore::take_jobs`]), `now_ns` the time now. A stream: done,
    /// it is placed and recorded by the next pull round (if that version is still wanted there); cut off, the next one
    /// goes on from there; failed, the next round says why. A fetch of chunks: the next round asks for what is still
    /// missing, or places the file; failed, it says why. Needs no core: a round never holds up a job's end.
    pub fn job_ended(&mut self, path: &str, end: JobEnd, now_ns: i64) {
        self.whole.remove(path);
        // What its temp file holds still counts (its job said how much); an end that keeps nothing, nothing. Nor is a
        // path kept that has nothing here (a download cut off before its first byte came): every settling looks at what
        // is kept ([`Self::keep_here`]), and a listing's jobs cut off while its device is busy would be all of them.
        let kept = matches!(&end, JobEnd::Stream(StreamEnd::Done(_) | StreamEnd::Waiting(Some(_))) | JobEnd::Chunks(ChunksEnd::Fetched(_)))
            && self.here.get(path).is_some_and(|(_, b)| *b > 0);
        if !kept {
            self.forget_here(path, false);
        }
        self.unwanted.remove(path);
        // Anything but a stream cut off or a build still missing chunks (those wait for the pull's own retry).
        let settled = match &end {
            JobEnd::Stream(e) => !matches!(e, StreamEnd::Waiting(_)),
            JobEnd::Chunks(ChunksEnd::Fetched(c)) => c.remaining.is_empty(),
            JobEnd::Chunks(_) => true,
        };
        if settled {
            self.ended.insert(path.to_string());
        }
        let version = self.running.get(path).map(|(v, _)| v.clone());
        self.cancelled(path);
        let failed = |why: String| version.clone().map(|v| (path.to_string(), (v, why)));
        match end {
            JobEnd::Stream(end) => {
                self.resume.remove(path);
                match end {
                    StreamEnd::Done(p) => {
                        self.prepared.insert(path.to_string(), p);
                    }
                    StreamEnd::Waiting(r) => {
                        if let Some(r) = r {
                            self.resume.insert(path.to_string(), (r, now_ns));
                        }
                    }
                    StreamEnd::Failed(why) => {
                        self.failed.extend(failed(why));
                    }
                }
            }
            JobEnd::Chunks(end) => match end {
                ChunksEnd::Fetched(mut c) => {
                    if c.remaining.is_empty() {
                        self.synced += 1;
                        c.synced = self.synced;
                    }
                    self.chunks.insert(path.to_string(), c);
                }
                ChunksEnd::Failed(why) => {
                    self.chunks.remove(path);
                    self.failed.extend(failed(why));
                }
                ChunksEnd::Gone => {
                    self.chunks.remove(path);
                }
            },
        }
    }
}

impl Streams {
    /// A job for `path` taken and not run after all (the runner dropped it for a later one of the same path).
    pub fn cancelled(&mut self, path: &str) {
        if let Some((_, n)) = self.running.get_mut(path) {
            *n -= 1;
            if *n == 0 {
                self.running.remove(path);
            }
        }
    }

    /// A job for `path` of `version` is taken: until it ends, a round leaves the path alone.
    pub(crate) fn taken(&mut self, path: &str, version: &Version) {
        self.unwanted.remove(path);
        let e = self.running.entry(path.to_string()).or_insert((version.clone(), 0));
        e.0 = version.clone();
        e.1 += 1;
    }
}

/// A stream to run: the path, the unhashed version wanted, and where an earlier one stopped.
#[derive(Clone)]
pub struct StreamJob {
    /// The path (wire form).
    pub path: String,
    /// The unhashed version.
    pub want: SignedFile,
    /// Where an earlier stream of it stopped (its temp file holds that much).
    pub resume: Option<Resume>,
}

/// A stream that came to its end: its temp file ([`crate::pull::stream_temp_path`]) holds the bytes, every chunk
/// checked; `file` is the version put together with the chunks that came and the maker's signature (checked against
/// the folder's writers when it is placed).
#[derive(Clone, Debug)]
pub struct Prepared {
    /// The hashed version.
    pub file: SignedFile,
    /// The temp file as it was left (file id, mtime): placed only if it is still that file.
    pub tmp: (u64, i64),
}

/// How a stream ended.
pub enum StreamEnd {
    /// All of it came.
    Done(Prepared),
    /// The maker is away or slow, or the stream was stopped: what came is kept, to go on from.
    Waiting(Option<Resume>),
    /// It failed (the file changed on its maker, a wrong hash): nothing of it is kept.
    Failed(String),
}

/// Runs a stream of `job` from its maker into its temp file (SPEC §7G.11): each piece in order, every chunk checked
/// against its hash as its bytes arrive, written as it comes (a host shows how far it is). Blocking, and holding
/// nothing of the folder's: run it with the folder's core let go. `stop` is asked before each piece (the folder stops);
/// `fetched` counts the bytes that came.
pub fn stream_file(fs: &dyn Fs, source: &dyn ChunkSource, job: StreamJob, stop: &dyn Fn() -> bool, fetched: &mut u64, report: &dyn Report) -> io::Result<StreamEnd> {
    let want = &job.want.info;
    let tmp = crate::pull::stream_temp_path(&job.path);
    let resumed = job.resume.filter(|r| r.version == want.version);
    let (fh, mut check) = match resumed {
        Some(r) if fs.lstat(&tmp)?.is_some_and(|m| m.kind == FileKind::File && m.size >= r.check.fed()) => (fs.open_rw(&tmp)?, r.check),
        _ => {
            match fs.lstat(&tmp)?.map(|m| m.kind) {
                Some(FileKind::Dir) => fs.remove_dir(&tmp)?,
                Some(_) => fs.remove_file(&tmp)?,
                None => {}
            }
            (fs.open_rw(&tmp)?, StreamCheck::new())
        }
    };
    let keep = |check: StreamCheck| (check.fed() > 0).then(|| Resume { version: want.version.clone(), check });
    // (How far it is, from where an earlier stream stopped.)
    report.here(&job.path, &want.version, check.fed());
    let mut sig: Option<[u8; 64]> = None;
    let mut restarted = false;
    while check.fed() < want.size {
        let off = check.fed();
        if stop() {
            fh.sync_barrier()?;
            return Ok(StreamEnd::Waiting(keep(check)));
        }
        let ask = StreamAsk {
            path: job.path.clone(),
            version: want.version.clone(),
            offset: off,
            len: u32::try_from(want.size - off).unwrap_or(u32::MAX).min(STREAM_PIECE),
            maker: want.modified_by,
        };
        let got = match source.stream(&ask) {
            Ok(g) => g,
            // Kept for a later round: the maker serves the piece whose answer was lost once more.
            Err(StreamFail::Unavailable) => {
                fh.sync_barrier()?;
                return Ok(StreamEnd::Waiting(keep(check)));
            }
            // The maker's read is gone: once more from the first byte, now.
            Err(StreamFail::Restart) if off > 0 && !restarted => {
                restarted = true;
                fh.set_len(0)?;
                check = StreamCheck::new();
                // What came is thrown away: none of it is here now.
                report.here(&job.path, &want.version, 0);
                continue;
            }
            Err(StreamFail::Restart) => return Ok(StreamEnd::Waiting(None)),
            Err(StreamFail::Changed) => {
                return Ok(StreamEnd::Failed("it changed on the device that has it while it was read; it is fetched again once its new version is here".into()));
            }
            Err(StreamFail::Failed(why)) => return Ok(StreamEnd::Failed(why)),
        };
        let short = got.data.len() as u64 != u64::from(ask.len);
        if short || !check.feed(&got.data, &got.chunks) {
            return Ok(StreamEnd::Failed("a device sent data that does not match its hash".into()));
        }
        fh.write_at(off, &got.data)?;
        *fetched += got.data.len() as u64;
        report.here(&job.path, &want.version, check.fed());
        if got.sig.is_some() {
            sig = got.sig;
            break;
        }
    }
    let (Some(sig), Some(chunks)) = (sig, check.finish(want.size)) else {
        return Ok(StreamEnd::Failed("the device that has it ended the file without its signature".into()));
    };
    // (Finished from now on: see [`build_chunks`].)
    report.whole(&job.path);
    fh.set_len(want.size)?;
    fh.sync_barrier()?;
    drop(fh);
    let Some(m) = fs.lstat(&tmp)? else { return Ok(StreamEnd::Waiting(None)) };
    Ok(StreamEnd::Done(Prepared { file: SignedFile { info: FileInfo { chunks, ..want.clone() }, sig }, tmp: (m.inode, m.mtime_ns) }))
}

/// Where the hashed form of a path's unhashed version is noted: in the folder's state directory.
fn note_path(p: &str) -> String {
    let h = Sha256::digest(p.as_bytes());
    let hex: String = h[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("{STATE_DIR}/hashed/{hex}")
}

/// Notes the hashed form of an unhashed version (SPEC §7G.11): on its maker, what it signed at the end of a stream (its
/// file unchanged throughout), so its scans know the version's chunks even when no receiver's index has come (a
/// receiver that stopped before recording it never announces it); on a receiver, what it is about to place, so a
/// stop between the rename and the commit is recognised by its bytes. Durable before it returns.
pub fn note_hashed(fs: &dyn Fs, file: &SignedFile) -> io::Result<()> {
    let dir = format!("{STATE_DIR}/hashed");
    if fs.lstat(&dir)?.is_none() {
        fs.create_dir(&dir)?;
    }
    let mut b = Vec::new();
    seedwell_sync_proto::msg::encode_entry(&mut b, 0, false, file);
    let fh = fs.open_rw(&note_path(&file.info.path))?;
    fh.set_len(0)?;
    fh.write_at(0, &b)?;
    fh.sync_all()
}

/// The hashed form noted for the unhashed version `v` ([`note_hashed`]): the same version of the same file, with
/// its chunks; `None` when none is noted (or the note is of another version, or unreadable).
pub fn noted_hashed(fs: &dyn Fs, v: &FileInfo) -> Option<SignedFile> {
    if !v.is_unhashed() {
        return None;
    }
    let b = crate::fs::read_all(fs, &note_path(&v.path)).ok()?;
    let e = seedwell_sync_proto::msg::decode_entry(&mut seedwell_sync_proto::codec::Reader::new(&b)).ok()?;
    let f = e.file;
    (!f.info.is_unhashed() && f.info.path == v.path && f.info.same_content(v)).then_some(f)
}

/// Forgets a path's note ([`note_hashed`]), if there is one.
pub fn forget_noted(fs: &dyn Fs, p: &str) {
    let _ = fs.remove_file(&note_path(p));
}

/// The receiver's check of a streamed file: every chunk's hash over its bytes as they arrive, and at the end that the
/// chunks cover the file exactly.
#[derive(Clone, Default)]
pub struct StreamCheck {
    /// Bytes fed so far.
    pos: u64,
    /// Where the chunk being hashed starts.
    start: u64,
    sha: Sha256,
    chunks: Vec<ChunkRef>,
}

impl StreamCheck {
    /// A check from the first byte.
    pub fn new() -> Self {
        StreamCheck::default()
    }

    /// The next piece's bytes and the chunks that ended in them (or in the bytes before): false when a chunk does not
    /// hash to what it says, or ends outside the bytes sent so far.
    pub fn feed(&mut self, mut data: &[u8], ends: &[ChunkRef]) -> bool {
        for c in ends {
            let end = self.start + u64::from(c.len);
            if c.len == 0 || end < self.pos || end - self.pos > data.len() as u64 {
                return false;
            }
            let take = (end - self.pos) as usize;
            self.sha.update(&data[..take]);
            data = &data[take..];
            self.pos = end;
            let hash: [u8; 32] = self.sha.finalize_reset().into();
            if hash != c.hash {
                return false;
            }
            self.start = end;
            self.chunks.push(*c);
        }
        self.sha.update(data);
        self.pos += data.len() as u64;
        true
    }

    /// Bytes fed so far.
    pub fn fed(&self) -> u64 {
        self.pos
    }

    /// The chunks of a file of `size` bytes, once every byte was fed and is in a checked chunk.
    pub fn finish(self, size: u64) -> Option<Vec<ChunkRef>> {
        (self.pos == size && self.start == size).then_some(self.chunks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{MemFs, write_all};
    use seedwell_sync_proto::ids::ShortId;
    use seedwell_sync_proto::model::{FileKind, SignedFile};

    fn data(n: usize) -> Vec<u8> {
        let mut s = 7u64;
        (0..n)
            .map(|_| {
                s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                (s >> 33) as u8
            })
            .collect()
    }

    fn record(fs: &MemFs, path: &str) -> LocalRecord {
        let m = fs.lstat(path).unwrap().unwrap();
        let info = FileInfo {
            path: path.into(),
            kind: FileKind::File,
            size: m.size,
            mtime_ns: m.mtime_ns,
            exec: false,
            deleted: false,
            version: Version::new().bump(ShortId(1), 5),
            modified_by: ShortId(1),
            file_id: [1; 16],
            symlink_target: String::new(),
            conflict_of: None,
            chunks: Vec::new(),
        };
        let stamp = Stamp { size: m.size, mtime_ns: m.mtime_ns, ctime_ns: m.ctime_ns, inode: m.inode };
        LocalRecord { file: SignedFile { info, sig: [0; 64] }, sequence: 1, invalid: false, stamp: Some(stamp), tier: None, dataless: false, want: false }
    }

    /// The failure: a streamed file's chunks differ from the ones a scan would record (another cut, a lost chunk at a
    /// piece's edge), so the receiver's check or a later chunk by chunk download of the hashed version fails.
    #[test]
    fn a_stream_in_pieces_hashes_the_file_as_a_scan_would_and_the_receiver_checks_every_chunk() {
        let fs = MemFs::new();
        let bytes = data(5_000_000);
        write_all(&fs, "f.bin", &bytes).unwrap();
        let rec = record(&fs, "f.bin");
        let mut s = Stream::start(&fs, &rec).unwrap();
        let mut check = StreamCheck::new();
        let (mut off, mut hashed) = (0u64, None);
        while hashed.is_none() {
            let p = s.piece(&fs, off, 777_777).unwrap();
            assert!(check.feed(&p.data, &p.chunks), "every chunk checks at {off}");
            off += p.data.len() as u64;
            hashed = p.done;
        }
        let hashed = hashed.unwrap();
        let scanned = chunk::chunk_bytes(&bytes, Tier::for_size(bytes.len() as u64));
        assert_eq!(hashed.info.chunks, scanned);
        assert_eq!(check.finish(bytes.len() as u64), Some(scanned));
        assert!(hashed.info.same_content(&rec.file.info), "the same version, now with its hashes");
    }

    /// The failure: a file written to while it is streamed is recorded with chunks of no version (part old, part new).
    #[test]
    fn a_file_changed_while_it_is_streamed_hands_back_nothing_to_record() {
        let fs = MemFs::new();
        write_all(&fs, "f.bin", &data(3_000_000)).unwrap();
        let rec = record(&fs, "f.bin");
        let mut s = Stream::start(&fs, &rec).unwrap();
        s.piece(&fs, 0, 1 << 20).unwrap();
        // Rewritten in place with the same size: only its stamp says so.
        fs.open_rw("f.bin").unwrap().write_at(2 << 20, &[9; 1000]).unwrap();
        let mut off = 1 << 20;
        let end = loop {
            match s.piece(&fs, off, 1 << 20) {
                Ok(p) => {
                    assert!(p.done.is_none(), "no hashes of mixed content");
                    off += p.data.len() as u64;
                }
                Err(e) => break e,
            }
        };
        assert!(matches!(end, StreamError::Changed), "{end:?}");
        // Changed since its record: not even started.
        assert!(matches!(Stream::start(&fs, &rec), Err(StreamError::Changed)));
    }

    /// The failure: a piece asked out of order (a second request racing the first, an earlier piece) is hashed into
    /// the chunker, which then cuts chunks of bytes in the wrong order. Only the last piece may be asked again (its
    /// answer was lost), once: the same bytes and chunks, the chunker untouched.
    #[test]
    fn a_piece_out_of_order_is_refused_and_only_the_last_is_served_again() {
        let fs = MemFs::new();
        write_all(&fs, "f.bin", &data(100_000)).unwrap();
        let mut s = Stream::start(&fs, &record(&fs, "f.bin")).unwrap();
        assert!(matches!(s.piece(&fs, 10, 100), Err(StreamError::OutOfOrder)));
        s.piece(&fs, 0, 100).unwrap();
        let second = s.piece(&fs, 100, 60_000).unwrap();
        let again = s.piece(&fs, 100, 60_000).unwrap();
        assert_eq!((again.data, again.chunks), (second.data, second.chunks));
        // The failure: a receiver (or anyone) asks the same piece over and over, and the maker reads it every time.
        assert!(matches!(s.piece(&fs, 100, 60_000), Err(StreamError::OutOfOrder)), "served again once only");
        assert!(matches!(s.piece(&fs, 0, 100), Err(StreamError::OutOfOrder)), "not an earlier one");
        assert!(matches!(s.piece(&fs, 100, 100), Err(StreamError::OutOfOrder)), "nor the last with another length");
        assert_eq!(s.next(), 60_100);
        let last = s.piece(&fs, 60_100, 39_900).unwrap();
        assert!(last.done.is_some());
        assert!(s.piece(&fs, 60_100, 39_900).unwrap().done.is_some(), "the end again, with the file's hashes");
        assert!(matches!(s.piece(&fs, 60_100, 39_900), Err(StreamError::OutOfOrder)), "once");
        assert!(s.ended());
    }

    /// The failure: a receiver takes bytes that do not hash to the chunks sent with them, or a chunk list that leaves
    /// bytes out.
    #[test]
    fn the_receiver_refuses_a_wrong_hash_and_an_incomplete_list() {
        let bytes = data(300_000);
        let chunks = chunk::chunk_bytes(&bytes, Tier::for_size(300_000));
        let mut bad = chunks.clone();
        bad[0].hash[0] ^= 1;
        assert!(!StreamCheck::new().feed(&bytes, &bad));
        let mut check = StreamCheck::new();
        assert!(check.feed(&bytes, &chunks[..chunks.len() - 1]));
        assert_eq!(check.finish(300_000), None, "the last chunk never came");
        let mut long = StreamCheck::new();
        assert!(!long.feed(&bytes[..10], &chunks), "a chunk ending past the bytes sent");
    }
}
