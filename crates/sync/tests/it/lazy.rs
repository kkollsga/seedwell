//! Listed first, hashed when first fetched (SPEC §7G.11): an on-demand folder's scan reads no file; the first download
//! reads the file once on its maker, hashing it as it streams; the copy it leaves serves it by those hashes.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use seedwell_sync::chunk::{Tier, chunk_bytes};
use seedwell_sync::clock::Clock;
use seedwell_sync::folder::{DeviceSigner, FolderConfig, FolderCore, RemoteIndex, Requested};
use seedwell_sync::fs::{FileHandle, Fs, Listing, MemFs, Meta, read_all, write_all};
use seedwell_sync::ignore::Ignore;
use seedwell_sync::index::{IndexStore, LocalRecord, Meta as IndexMeta, MemStore, NeedRecord, Op, PeerState};
use seedwell_sync::lazy::{ChunksEnd, JobEnd, Report, Stream, StreamEnd, StreamError, run_job, run_jobs};
use seedwell_sync::pull::{ChunkRequest, ChunkSource, FetchError, PullReport, StreamAsk, StreamFail, StreamGot};
use seedwell_sync::scan::Signer;
use seedwell_sync_proto::device::DeviceKey;
use seedwell_sync_proto::ids::ShortId;
use seedwell_sync_proto::model::{FileInfo, IndexEntry, SignedFile};
use seedwell_sync_proto::sign::Writer;

use crate::flow::{Key, learn_writers};

struct Utc(AtomicU64);
impl Clock for Utc {
    fn now_ns(&self) -> i64 {
        (1_792_938_725 + self.0.fetch_add(1, Ordering::SeqCst) as i64) * 1_000_000_000
    }
}

/// A disk that counts the bytes read from it.
#[derive(Clone)]
struct Counted {
    fs: MemFs,
    read: Arc<AtomicU64>,
    /// Runs once a copy is made (a save to the source during the copy: what it does to both).
    on_copy: Arc<Mutex<Option<CopyHook>>>,
    /// Writes to these files fail (a disk error of one file).
    fail_writes: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Looks at the disk (`lstat`, `read_dir`) so far.
    looks: Arc<AtomicU64>,
    /// A crash (the disk back to what is durable) instead of the full flush this many from now (`0`: none), which fails.
    crash_at_flush: Arc<AtomicU64>,
    /// The next rename onto each of these paths is refused, once (Windows: another program has the file open).
    refuse_rename_to: Arc<Mutex<std::collections::HashSet<String>>>,
}

/// What a save during a copy does to its source and the copy ([`Counted::on_copy`]).
type CopyHook = Box<dyn Fn(&MemFs, &str, &str) + Send>;

struct CountedFile {
    f: Box<dyn FileHandle>,
    read: Arc<AtomicU64>,
    /// Its writes fail ([`Counted::fail_writes`]).
    fail: bool,
}

impl FileHandle for CountedFile {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.f.read_at(offset, buf)?;
        self.read.fetch_add(n as u64, Ordering::SeqCst);
        Ok(n)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if self.fail {
            return Err(io::Error::other("the disk failed a write"));
        }
        self.f.write_at(offset, buf)
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.f.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.f.len()
    }
    fn sync_all(&self) -> io::Result<()> {
        self.f.sync_all()
    }
    fn sync_barrier(&self) -> io::Result<()> {
        self.f.sync_barrier()
    }
    fn sync_unordered(&self) -> io::Result<()> {
        self.f.sync_unordered()
    }
}

impl Fs for Counted {
    fn lstat(&self, rel: &str) -> io::Result<Option<Meta>> {
        self.looks.fetch_add(1, Ordering::SeqCst);
        self.fs.lstat(rel)
    }
    fn read_dir(&self, rel: &str) -> io::Result<Listing> {
        self.looks.fetch_add(1, Ordering::SeqCst);
        self.fs.read_dir(rel)
    }
    fn open_read(&self, rel: &str) -> io::Result<Box<dyn FileHandle>> {
        Ok(Box::new(CountedFile { f: self.fs.open_read(rel)?, read: self.read.clone(), fail: false }))
    }
    fn open_rw(&self, rel: &str) -> io::Result<Box<dyn FileHandle>> {
        let fail = self.fail_writes.lock().unwrap().contains(rel);
        Ok(Box::new(CountedFile { f: self.fs.open_rw(rel)?, read: self.read.clone(), fail }))
    }
    fn create_dir(&self, rel: &str) -> io::Result<()> {
        self.fs.create_dir(rel)
    }
    fn remove_dir(&self, rel: &str) -> io::Result<()> {
        self.fs.remove_dir(rel)
    }
    fn remove_file(&self, rel: &str) -> io::Result<()> {
        self.fs.remove_file(rel)
    }
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        if self.refuse_rename_to.lock().unwrap().remove(to) {
            return Err(io::Error::new(io::ErrorKind::ResourceBusy, format!("{to}: being used by another process")));
        }
        self.fs.rename(from, to)
    }
    fn hard_link(&self, from: &str, to: &str) -> io::Result<()> {
        self.fs.hard_link(from, to)
    }
    fn copy(&self, from: &str, to: &str) -> io::Result<()> {
        // (A copy reads all of the source.)
        self.read.fetch_add(self.fs.lstat(from)?.map_or(0, |m| m.size), Ordering::SeqCst);
        self.fs.copy(from, to)?;
        if let Some(hook) = self.on_copy.lock().unwrap().take() {
            hook(&self.fs, from, to);
        }
        Ok(())
    }
    fn set_mtime(&self, rel: &str, mtime_ns: i64) -> io::Result<()> {
        self.fs.set_mtime(rel, mtime_ns)
    }
    fn set_exec(&self, rel: &str, exec: bool) -> io::Result<()> {
        self.fs.set_exec(rel, exec)
    }
    fn symlink(&self, target: &str, rel: &str) -> io::Result<()> {
        self.fs.symlink(target, rel)
    }
    fn read_link(&self, rel: &str) -> io::Result<String> {
        self.fs.read_link(rel)
    }
    fn sync_dir(&self, rel: &str) -> io::Result<()> {
        self.fs.sync_dir(rel)
    }
    fn sync_dir_unordered(&self, rel: &str) -> io::Result<()> {
        self.fs.sync_dir_unordered(rel)
    }
    fn full_flush(&self, near: &str) -> io::Result<()> {
        let n = self.crash_at_flush.load(Ordering::SeqCst);
        if n > 0 {
            self.crash_at_flush.store(n - 1, Ordering::SeqCst);
            if n == 1 {
                self.fs.restore();
                return Err(io::Error::other("crashed"));
            }
        }
        self.fs.full_flush(near)
    }
}

struct Dev {
    disk: Counted,
    core: FolderCore,
    seed: u8,
    /// The core's clock (seconds move on with each reading, and as a test moves them).
    clock: Arc<Utc>,
    /// Pages of every need read from the core's store so far ([`Reads`]).
    needs_read: Arc<AtomicU64>,
    /// Single records read from it so far (a need, a record, a path's remote entries).
    reads: Arc<AtomicU64>,
}

/// The core's store, counting what is read from it: a round over every need reads them a page at a time
/// ([`IndexStore::needs`]), a placing round only the paths it places.
struct Reads {
    inner: MemStore,
    needs: Arc<AtomicU64>,
    reads: Arc<AtomicU64>,
}

impl IndexStore for Reads {
    fn meta(&self) -> io::Result<IndexMeta> {
        self.inner.meta()
    }
    fn local(&self, path: &str) -> io::Result<Option<LocalRecord>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.local(path)
    }
    fn local_since(&self, after: u64, limit: usize) -> io::Result<Vec<LocalRecord>> {
        self.inner.local_since(after, limit)
    }
    fn local_paths(&self, prefix: &str, after: Option<&str>, limit: usize) -> io::Result<Vec<String>> {
        self.inner.local_paths(prefix, after, limit)
    }
    fn remote(&self, path: &str) -> io::Result<Vec<(ShortId, IndexEntry)>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.remote(path)
    }
    fn remote_paths(&self, device: ShortId, after: Option<&str>, limit: usize) -> io::Result<Vec<String>> {
        self.inner.remote_paths(device, after, limit)
    }
    fn peer(&self, device: ShortId) -> io::Result<Option<PeerState>> {
        self.inner.peer(device)
    }
    fn peer_ids(&self) -> io::Result<Vec<ShortId>> {
        self.inner.peer_ids()
    }
    fn writers(&self) -> io::Result<Vec<(ShortId, Writer)>> {
        self.inner.writers()
    }
    fn need(&self, path: &str) -> io::Result<Option<NeedRecord>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.need(path)
    }
    fn needs(&self, after: Option<&str>, limit: usize) -> io::Result<Vec<(String, NeedRecord)>> {
        self.needs.fetch_add(1, Ordering::SeqCst);
        self.inner.needs(after, limit)
    }
    fn need_totals(&self) -> io::Result<(u64, u64)> {
        self.inner.need_totals()
    }
    fn local_totals(&self) -> io::Result<(u64, u64)> {
        self.inner.local_totals()
    }
    fn shown_since(&self, after: u64, limit: usize) -> io::Result<Vec<(u64, String)>> {
        self.inner.shown_since(after, limit)
    }
    fn shown_at(&self, path: &str) -> io::Result<Option<u64>> {
        self.inner.shown_at(path)
    }
    fn retired(&self, after: u64, upto: u64) -> io::Result<Vec<(u64, String, [u8; 16])>> {
        self.inner.retired(after, upto)
    }
    fn unavailable(&self) -> io::Result<Vec<(String, u64)>> {
        self.inner.unavailable()
    }
    fn unavailable_at(&self, path: &str) -> io::Result<Option<u64>> {
        self.inner.unavailable_at(path)
    }
    fn any_unavailable(&self) -> io::Result<bool> {
        self.inner.any_unavailable()
    }
    fn needs_at(&self, paths: &[String]) -> io::Result<Vec<(Option<NeedRecord>, bool)>> {
        self.inner.needs_at(paths)
    }
    fn feed_floor(&self) -> io::Result<u64> {
        self.inner.feed_floor()
    }
    fn feeds_host(&self) -> bool {
        self.inner.feeds_host()
    }
    fn set_feeds_host(&mut self, on: bool) {
        self.inner.set_feeds_host(on);
    }
    fn ignore(&self) -> Option<Arc<Ignore>> {
        self.inner.ignore()
    }
    fn set_ignore(&mut self, ignore: Option<Arc<Ignore>>) {
        self.inner.set_ignore(ignore);
    }
    fn owners_only(&self) -> Option<Arc<std::collections::BTreeSet<ShortId>>> {
        self.inner.owners_only()
    }
    fn set_owners_only(&mut self, owners: Option<Arc<std::collections::BTreeSet<ShortId>>>) {
        self.inner.set_owners_only(owners);
    }
    fn ignore_applied(&self) -> io::Result<Option<String>> {
        self.inner.ignore_applied()
    }
    fn held(&self) -> io::Result<bool> {
        self.inner.held()
    }
    fn delete_guard(&self) -> io::Result<seedwell_sync::guard::GuardState> {
        self.inner.delete_guard()
    }
    fn chunk_sources(&self, hash: &[u8; 32], limit: usize) -> io::Result<Vec<(String, u64)>> {
        self.inner.chunk_sources(hash, limit)
    }
    fn apply(&mut self, ops: Vec<Op>) -> io::Result<()> {
        self.inner.apply(ops)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn dev(seed: u8, key: &Key) -> Dev {
    dev_in(seed, key, true)
}

/// A device whose folder is on demand here (`on_demand`), or full here.
fn dev_in(seed: u8, key: &Key, on_demand: bool) -> Dev {
    let fs = MemFs::new();
    fs.create_dir(".seedwell").unwrap();
    let disk = Counted {
        fs,
        read: Arc::new(AtomicU64::new(0)),
        on_copy: Arc::new(Mutex::new(None)),
        looks: Arc::new(AtomicU64::new(0)),
        crash_at_flush: Arc::new(AtomicU64::new(0)),
        fail_writes: Arc::default(),
        refuse_rename_to: Arc::default(),
    };
    let dk = Arc::new(DeviceKey::from_seed(&[seed; 32]));
    let cfg = FolderConfig {
        me: dk.device_id(),
        folder_pk: *key.public_key(),
        access: key.access(),
        case_insensitive: false,
        byte_exact_names: false,
        exec_bits: true,
        archive: true,
        on_demand,
    };
    let ids = Arc::new(AtomicU64::new(u64::from(seed) << 32));
    let new_id = Arc::new(move || {
        let mut id = [0u8; 16];
        id[..8].copy_from_slice(&ids.fetch_add(1, Ordering::SeqCst).to_be_bytes());
        id
    });
    let (needs_read, reads) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let store = Box::new(Reads { inner: MemStore::new(u64::from(seed)), needs: needs_read.clone(), reads: reads.clone() });
    let clock = Arc::new(Utc(AtomicU64::new(0)));
    let core = FolderCore::new(cfg, store, Arc::new(disk.clone()), Some(dk), clock.clone(), new_id, Ignore::defaults()).unwrap();
    Dev { disk, core, seed, clock, needs_read, reads }
}

fn send(from: &Dev, to: &mut Dev) {
    learn_writers(&mut to.core, &from.core.writers()).unwrap();
    let (index_id, _) = from.core.index_state().unwrap();
    let entries = from.core.announce_since(0, usize::MAX).unwrap();
    to.core.apply_remote(from.core.me(), RemoteIndex { index_id, full: true, done: true, entries }).unwrap();
}

fn noise(n: usize, seed: u64) -> Vec<u8> {
    let mut s = seed;
    (0..n)
        .map(|_| {
            s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (s >> 33) as u8
        })
        .collect()
}

/// Signs a stream's end in a test ([`Maker::sign`]).
type EndSigner<'a> = &'a (dyn Fn(FileInfo) -> [u8; 64] + Sync);

/// The maker's side of the network, as `seedwell-sync-net` serves it: unhashed files streamed from its disk (one
/// [`Stream`] per file, hashed as read, the last piece signed), chunks read from its disk. `meddle` runs before each
/// piece after the first (a program writing the file meanwhile). Only the version's maker streams.
struct Maker<'a> {
    disk: &'a Counted,
    me: ShortId,
    records: HashMap<String, LocalRecord>,
    signer: DeviceSigner,
    streams: Mutex<HashMap<String, Stream>>,
    meddle: Option<&'a (dyn Fn() + Sync)>,
    /// Signs the end of a stream instead of the maker (what a wrong or lying end looks like).
    sign: Option<EndSigner<'a>>,
    /// The piece at this offset is served, and its answer lost on the way (a timeout), once.
    lose: Mutex<Option<u64>>,
    /// The offsets asked for, in order.
    asked: Mutex<Vec<u64>>,
}

impl<'a> Maker<'a> {
    fn of(d: &'a Dev, meddle: Option<&'a (dyn Fn() + Sync)>) -> Maker<'a> {
        let store = d.core.store();
        let mut records = HashMap::new();
        for p in store.local_paths("", None, 10_000).unwrap() {
            records.insert(p.clone(), store.local(&p).unwrap().unwrap());
        }
        let signer = DeviceSigner::new(Arc::new(DeviceKey::from_seed(&[d.seed; 32])), d.core.folder_id());
        Maker { disk: &d.disk, me: d.core.me(), records, signer, streams: Mutex::new(HashMap::new()), meddle, sign: None, lose: Mutex::new(None), asked: Mutex::new(Vec::new()) }
    }
}

impl ChunkSource for Maker<'_> {
    fn stream(&self, ask: &StreamAsk) -> Result<StreamGot, StreamFail> {
        if ask.maker != self.me {
            return Err(StreamFail::Failed("not its maker".into()));
        }
        self.asked.lock().unwrap().push(ask.offset);
        let mut all = self.streams.lock().unwrap();
        if ask.offset == 0 {
            let rec = self.records.get(&ask.path).ok_or(StreamFail::Unavailable)?;
            all.insert(ask.path.clone(), Stream::start(self.disk, rec).map_err(|e| StreamFail::Failed(format!("{e:?}")))?);
        } else if let Some(m) = self.meddle {
            m();
        }
        let s = all.get_mut(&ask.path).ok_or(StreamFail::Restart)?;
        match s.piece(self.disk, ask.offset, ask.len) {
            Ok(p) => {
                let mut lose = self.lose.lock().unwrap();
                if *lose == Some(ask.offset) {
                    *lose = None;
                    return Err(StreamFail::Unavailable);
                }
                let sig = p.done.map(|h| match self.sign {
                    Some(sign) => sign(h.info),
                    None => {
                        // (As `seedwell-sync-net` serves it: what was signed is noted.)
                        let signed = self.signer.sign(h.info);
                        seedwell_sync::lazy::note_hashed(self.disk, &signed).unwrap();
                        signed.sig
                    }
                });
                Ok(StreamGot { data: p.data, chunks: p.chunks, sig })
            }
            Err(StreamError::Changed) => Err(StreamFail::Changed),
            Err(StreamError::OutOfOrder) => Err(StreamFail::Restart),
            Err(e) => Err(StreamFail::Failed(format!("{e:?}"))),
        }
    }

    fn fetch(&self, reqs: &[ChunkRequest]) -> Vec<Result<Vec<u8>, FetchError>> {
        reqs.iter()
            .map(|r| {
                let fh = self.disk.open_read(&r.path).map_err(|_| FetchError::Unavailable)?;
                let mut buf = vec![0; r.len as usize];
                (fh.read_at(r.offset, &mut buf).ok() == Some(buf.len())).then_some(buf).ok_or(FetchError::Unavailable)
            })
            .collect()
    }
}

/// Pull rounds until nothing more is done, running the jobs the rounds want in between (as `seedwell-sync-net`'s lanes
/// do, with the folder's core let go: the hashed files' builds in one batch).
fn pull(to: &mut Dev, source: &dyn ChunkSource) -> PullReport {
    let name = |_: ShortId| "device".to_string();
    let mut total = PullReport::default();
    loop {
        let r = to.core.pull(source, &name, 64 << 20).unwrap();
        total.done += r.done;
        total.fetched_bytes += r.fetched_bytes;
        total.failed.extend(r.failed.clone());
        let mut settled = false;
        let jobs = to.core.take_jobs();
        let streams = to.core.streams();
        for (path, end) in run_jobs(&*to.core.fs(), source, to.core.store(), jobs, &|| false, 64 << 20, &mut total.fetched_bytes, &*streams) {
            let end = end.unwrap();
            settled |= match &end {
                JobEnd::Stream(e) => !matches!(e, StreamEnd::Waiting(_)),
                JobEnd::Chunks(ChunksEnd::Fetched(c)) => c.remaining.is_empty(),
                JobEnd::Chunks(_) => true,
            };
            to.core.job_ended(&path, end);
        }
        if r.done == 0 && !settled {
            return total;
        }
    }
}

/// The failure: adding a folder on demand reads every byte of it before anything is listed (0.1.18: 28 minutes for
/// 914 GB). Its scan reads no file, and records each as an unhashed version; a scan of it unchanged records nothing.
/// Both ways a folder is on demand: its copies freed here (the cache), and a full folder here that is on demand for
/// the devices without its files (the app's *Files on demand*, SPEC §7G.11, *Modes*).
#[test]
fn an_on_demand_folders_scan_reads_no_file() {
    let key = Key::rw([9; 32]);
    for freed in [true, false] {
        let mut a = dev_in(1, &key, freed);
        if !freed {
            a.core.set_list_first(true);
        }
        a.disk.fs.create_dir("Films").unwrap();
        write_all(&a.disk.fs, "Films/a.mkv", &noise(9_000_000, 1)).unwrap();
        write_all(&a.disk.fs, "notes.txt", b"hello").unwrap();
        let r = a.core.scan("").unwrap();
        assert_eq!(a.disk.read.load(Ordering::SeqCst), 0, "nothing read (freed: {freed})");
        assert_eq!((r.unhashed, r.hashed_bytes), (2, 0));
        for p in ["Films/a.mkv", "notes.txt"] {
            let rec = a.core.store().local(p).unwrap().unwrap();
            assert!(rec.file.info.is_unhashed() && !rec.invalid && !rec.dataless, "{p}: listed, valid, not hashed");
        }
        let again = a.core.scan("").unwrap();
        assert_eq!((again.changed, a.disk.read.load(Ordering::SeqCst)), (0, 0));
        // Moved away and back (as moving a folder into the cache does to every file): another inode or change time,
        // the same size and time: the same version, no change for the other devices to take.
        let seq = a.core.index_state().unwrap().1;
        a.disk.fs.rename("Films/a.mkv", "moved.mkv").unwrap();
        a.disk.fs.rename("moved.mkv", "Films/a.mkv").unwrap();
        let moved = a.core.scan("").unwrap();
        assert_eq!((moved.changed, a.disk.read.load(Ordering::SeqCst)), (0, 0));
        assert_eq!(a.core.index_state().unwrap().1, seq, "nothing announced again");
        // Changed: listed again as a new unhashed version, still not read.
        write_all(&a.disk.fs, "notes.txt", b"hello again").unwrap();
        let before = a.disk.read.load(Ordering::SeqCst);
        assert_eq!(a.core.scan("").unwrap().changed, 1);
        assert_eq!(a.disk.read.load(Ordering::SeqCst), before, "a change is listed, not read");
        assert!(a.core.store().local("notes.txt").unwrap().unwrap().file.info.is_unhashed());
    }
}

/// The failure: the folder is marked on demand for the other devices while its first scan already walks (a folder
/// added, then marked); that scan hashes every big file it found (the whole folder, for a folder of films) before
/// anything of them is announced. The mark reaches the scan between two steps, and what it has not read yet is
/// listed instead.
#[test]
fn a_folder_marked_on_demand_while_its_first_scan_walks_reads_none_of_its_big_files() {
    let key = Key::rw([9; 32]);
    let mut a = dev_in(1, &key, false);
    for i in 0..3 {
        write_all(&a.disk.fs, &format!("Film {i}.mkv"), &noise(6_000_000, i)).unwrap();
    }
    write_all(&a.disk.fs, "notes.txt", b"hello").unwrap();
    let mut job = seedwell_sync::scan::ScanJob::stepped("", std::time::Duration::from_secs(60), 4 << 20);
    // The walk: small files read as met, the big ones left for after it.
    assert!(!a.core.scan_step(&mut job).unwrap());
    a.core.set_list_first(true);
    let mut steps = 0;
    while !a.core.scan_step(&mut job).unwrap() {
        assert!(job.take_to_hash().is_empty(), "no big file is read once the folder lists first");
        steps += 1;
        assert!(steps < 100);
    }
    assert_eq!(a.disk.read.load(Ordering::SeqCst), 5, "only the small file the walk met before the mark");
    for i in 0..3 {
        let rec = a.core.store().local(&format!("Film {i}.mkv")).unwrap().unwrap();
        assert!(rec.file.info.is_unhashed() && !rec.invalid, "Film {i}: listed");
    }
    // The failure: a file hashed before the mark whose change time or file id moves (a tag, a move away and back) is
    // listed again as a new unhashed version, which every device takes for a change. Its hashes say it is the same.
    let seq = a.core.index_state().unwrap().1;
    a.disk.fs.rename("notes.txt", "moved.txt").unwrap();
    a.disk.fs.rename("moved.txt", "notes.txt").unwrap();
    assert_eq!(a.core.scan("").unwrap().changed, 0);
    assert_eq!(a.core.index_state().unwrap().1, seq, "nothing announced again");
    assert!(!a.core.store().local("notes.txt").unwrap().unwrap().file.info.is_unhashed(), "still the hashed version");
}

/// The failures: the first download of an unhashed file reads it twice on its maker (once to hash, once to send) or
/// takes bytes nobody checked; and the copy it leaves cannot serve another device (no hashes recorded), so the maker
/// must be there for every download.
#[test]
fn the_first_download_reads_the_file_once_and_its_copy_serves_it_by_those_hashes() {
    let key = Key::rw([9; 32]);
    let (mut a, mut b, mut c) = (dev(1, &key), dev(2, &key), dev(3, &key));
    let film = noise(20_000_000, 7);
    a.disk.fs.create_dir("Films").unwrap();
    write_all(&a.disk.fs, "Films/a.mkv", &film).unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    pull(&mut b, &Maker::of(&a, None));
    assert!(b.core.store().local("Films/a.mkv").unwrap().unwrap().dataless, "listed, online only");
    assert!(matches!(b.core.request("Films/a.mkv").unwrap(), Requested::Fetching(_)));
    let r = pull(&mut b, &Maker::of(&a, None));
    assert!(r.failed.is_empty(), "{:?}", r.failed);
    assert_eq!(read_all(&b.disk.fs, "Films/a.mkv").unwrap(), film);
    assert_eq!(a.disk.read.load(Ordering::SeqCst), film.len() as u64, "the maker read every byte once");
    let rec = b.core.store().local("Films/a.mkv").unwrap().unwrap();
    assert_eq!(rec.file.info.chunks, chunk_bytes(&film, Tier::for_size(film.len() as u64)), "the hashed version, as a scan would hash it");
    assert!(!rec.dataless && !rec.invalid);

    // C fetches it from B's copy alone, chunk by chunk, each checked against the hashes B recorded.
    send(&a, &mut c);
    send(&b, &mut c);
    pull(&mut c, &Maker::of(&b, None));
    c.core.request("Films/a.mkv").unwrap();
    let before = b.disk.read.load(Ordering::SeqCst);
    let r = pull(&mut c, &Maker::of(&b, None));
    assert!(r.failed.is_empty(), "{:?}", r.failed);
    assert_eq!(read_all(&c.disk.fs, "Films/a.mkv").unwrap(), film);
    assert!(b.disk.read.load(Ordering::SeqCst) > before, "served from B's copy");
    assert_eq!(a.disk.read.load(Ordering::SeqCst), film.len() as u64, "the maker read nothing more");
}

/// The failure: a file written to on its maker while it streams is recorded on the receiving device with hashes of
/// mixed content (part old, part new), which every later download then checks against.
#[test]
fn a_file_changed_while_it_streams_is_never_recorded_mixed() {
    let key = Key::rw([9; 32]);
    let (mut a, mut b) = (dev(1, &key), dev(2, &key));
    write_all(&a.disk.fs, "f.bin", &noise(20_000_000, 2)).unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    pull(&mut b, &Maker::of(&a, None));
    b.core.request("f.bin").unwrap();
    let once = AtomicBool::new(false);
    let fs = a.disk.fs.clone();
    let meddle = move || {
        if !once.swap(true, Ordering::SeqCst) {
            fs.open_rw("f.bin").unwrap().write_at(15_000_000, &[7; 4096]).unwrap();
        }
    };
    let r = pull(&mut b, &Maker::of(&a, Some(&meddle)));
    assert!(!r.failed.is_empty(), "the stream fails");
    let rec = b.core.store().local("f.bin").unwrap().unwrap();
    assert!(rec.dataless && rec.file.info.is_unhashed(), "nothing recorded but the listing");
    assert!(b.disk.fs.lstat("f.bin").unwrap().is_none());
    // The maker's scan finds the change; the next fetch takes the file as it is now.
    a.core.scan("").unwrap();
    let now = read_all(&a.disk.fs, "f.bin").unwrap();
    send(&a, &mut b);
    let r = pull(&mut b, &Maker::of(&a, None));
    assert!(r.failed.is_empty(), "{:?}", r.failed);
    assert_eq!(read_all(&b.disk.fs, "f.bin").unwrap(), now);
}

/// Every file in the folder (not the state folder), for a conflict copy made where none should be.
fn files(d: &Dev) -> Vec<String> {
    let mut out = Vec::new();
    let mut dirs = vec![String::new()];
    while let Some(dir) = dirs.pop() {
        for e in d.disk.fs.read_dir(&dir).unwrap().entries {
            let p = if dir.is_empty() { e.name.clone() } else { format!("{dir}/{}", e.name) };
            if p == ".seedwell" {
                continue;
            }
            match d.disk.fs.lstat(&p).unwrap().unwrap().kind {
                seedwell_sync_proto::model::FileKind::Dir => dirs.push(p),
                _ => out.push(p),
            }
        }
    }
    out.sort();
    out
}

/// The maker `a` of an unhashed film, a device `c` that streamed it (its hashed form, as `c` recorded it), and a
/// device `b` whose pull placed the film and stopped before recording it: the film at its path with the version's
/// size and time, and the note the puller makes before the rename (`bytes` the file it left there).
fn placed_and_stopped(key: &Key, on_demand: bool, announced: bool, film: &[u8], bytes: &[u8]) -> (Dev, Dev, SignedFile) {
    let (mut a, mut c) = (dev_in(1, key, false), dev(3, key));
    a.core.set_list_first(true);
    write_all(&a.disk.fs, "f.bin", film).unwrap();
    a.core.scan("").unwrap();
    let v = a.core.store().local("f.bin").unwrap().unwrap().file;
    assert!(v.info.is_unhashed());
    send(&a, &mut c);
    pull(&mut c, &Maker::of(&a, None));
    c.core.request("f.bin").unwrap();
    assert!(pull(&mut c, &Maker::of(&a, None)).failed.is_empty());
    let h = c.core.store().local("f.bin").unwrap().unwrap().file;
    assert!(!h.info.is_unhashed() && h.info.version == v.info.version);
    let mut b = dev_in(2, key, on_demand);
    send(&a, &mut b);
    if announced {
        send(&c, &mut b);
    }
    if on_demand {
        pull(&mut b, &Maker::of(&a, None));
        b.core.request("f.bin").unwrap();
    }
    write_all(&b.disk.fs, "f.bin", bytes).unwrap();
    b.disk.fs.set_mtime("f.bin", v.info.mtime_ns).unwrap();
    seedwell_sync::lazy::note_hashed(&b.disk.fs, &h).unwrap();
    (a, b, h)
}

/// The failure (a stop between placing a streamed file and committing its record): the restarted device's scan finds
/// the file, needed as the maker's unhashed version, takes it for new content and signs a version of its own,
/// concurrent with the maker's: a conflict copy on every device (the maker's own file one, if it loses the tie), or on
/// an on-demand device the file kept aside as a stray. The scan takes it for that version's hashed form, by its bytes
/// (the puller's note, or a device's announcement): no new version, no conflict, and the hashes announced.
#[test]
fn a_streamed_file_placed_and_not_recorded_before_a_stop_is_that_version_and_no_conflict() {
    let key = Key::rw([9; 32]);
    let film = noise(9_000_000, 11);
    for (on_demand, announced) in [(false, false), (true, false), (false, true), (true, true)] {
        let (mut a, mut b, h) = placed_and_stopped(&key, on_demand, announced, &film, &film);
        b.core.scan("").unwrap();
        let rec = b.core.store().local("f.bin").unwrap().unwrap();
        let case = format!("on demand: {on_demand}, hashes announced: {announced}");
        assert_eq!(rec.file, h, "{case}: the maker's version, with its hashes");
        assert!(!rec.dataless && !rec.invalid, "{case}: held");
        assert_eq!(b.core.need_totals().unwrap().0, 0, "{case}");
        assert_eq!(files(&b), ["f.bin"], "{case}: nothing kept aside");
        send(&b, &mut a);
        assert_eq!(a.core.need_totals().unwrap().0, 0, "{case}: no conflict on the maker");
        pull(&mut a, &Maker::of(&b, None));
        assert_eq!(files(&a), ["f.bin"], "{case}");
        assert_eq!(read_all(&a.disk.fs, "f.bin").unwrap(), film);
    }
}

/// The failure: the rescue above goes by the listing alone (size, time and bits), so other bytes at that path with the
/// same listing are taken for the maker's version, and hashes recorded for them that they do not have. Other bytes
/// are what they always were: an on-demand device keeps them aside, a full one takes them for its own change.
#[test]
fn other_bytes_with_a_streamed_files_listing_are_not_taken_for_it() {
    let key = Key::rw([9; 32]);
    let film = noise(9_000_000, 11);
    let mut other = film.clone();
    other[4_000_000] ^= 1;
    for on_demand in [false, true] {
        let (_a, mut b, h) = placed_and_stopped(&key, on_demand, false, &film, &other);
        b.core.scan("").unwrap();
        let rec = b.core.store().local("f.bin").unwrap().unwrap();
        assert_ne!(rec.file, h, "on demand: {on_demand}: not the maker's version");
        if on_demand {
            assert!(rec.dataless, "still online only");
            assert!(b.disk.fs.lstat("f.bin").unwrap().is_none(), "kept aside (in the folder's archive): {:?}", files(&b));
        } else {
            assert_eq!(rec.file.info.modified_by, b.core.me(), "this device's own change");
        }
    }
}

/// The failures at the end of a stream: the last piece's signature is not the maker's (another writer signed it),
/// is over another chunk list than the one that came, or is no signature at all; the file is placed and recorded all
/// the same, with hashes nobody vouches for. It is never placed.
#[test]
fn a_stream_whose_end_does_not_check_is_never_placed() {
    let key = Key::rw([9; 32]);
    let folder = dev(3, &key).core.folder_id();
    let other = DeviceKey::from_seed(&[3; 32]);
    let by_another = |info: FileInfo| other.sign(&seedwell_sync_proto::sign::file_payload(&folder, &info));
    let maker = DeviceSigner::new(Arc::new(DeviceKey::from_seed(&[1; 32])), dev(1, &key).core.folder_id());
    let other_chunks = |mut info: FileInfo| {
        info.chunks[0].hash[0] ^= 1;
        maker.sign(info).sig
    };
    let garbage = |_: FileInfo| [7u8; 64];
    let ends: [(&str, EndSigner<'_>); 3] = [("another writer", &by_another), ("other chunks", &other_chunks), ("no signature", &garbage)];
    for (what, sign) in ends {
        let (mut a, mut b) = (dev(1, &key), dev(2, &key));
        learn_writers(&mut a.core, &dev(3, &key).core.writers()).unwrap();
        write_all(&a.disk.fs, "f.bin", &noise(5_000_000, 4)).unwrap();
        a.core.scan("").unwrap();
        send(&a, &mut b);
        pull(&mut b, &Maker::of(&a, None));
        b.core.request("f.bin").unwrap();
        let source = Maker { sign: Some(sign), ..Maker::of(&a, None) };
        let r = pull(&mut b, &source);
        assert!(!r.failed.is_empty(), "{what}: the fetch fails");
        let rec = b.core.store().local("f.bin").unwrap().unwrap();
        assert!(rec.dataless && rec.file.info.is_unhashed(), "{what}: nothing recorded");
        assert!(b.disk.fs.lstat("f.bin").unwrap().is_none(), "{what}: nothing placed");
    }
}

/// The failure: an answer that does not come in time (a slow link, the maker's upload limit) gives the whole stream up,
/// and the next round starts the file again from its first byte: over a slow link a big file never arrives. The
/// next round asks the same piece again, the maker serves it once more, and the stream goes on from there.
#[test]
fn a_piece_that_timed_out_is_asked_again_and_the_stream_goes_on() {
    let key = Key::rw([9; 32]);
    let (mut a, mut b) = (dev(1, &key), dev(2, &key));
    let film = noise(20_000_000, 8);
    write_all(&a.disk.fs, "f.bin", &film).unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    pull(&mut b, &Maker::of(&a, None));
    b.core.request("f.bin").unwrap();
    let source = Maker::of(&a, None);
    *source.lose.lock().unwrap() = Some(8 << 20);
    let first = pull(&mut b, &source);
    assert!(first.failed.is_empty(), "waiting, not failed: {:?}", first.failed);
    assert!(b.disk.fs.lstat("f.bin").unwrap().is_none());
    let r = pull(&mut b, &source);
    assert!(r.failed.is_empty(), "{:?}", r.failed);
    assert_eq!(read_all(&b.disk.fs, "f.bin").unwrap(), film);
    assert_eq!(*source.asked.lock().unwrap(), [0, 8 << 20, 8 << 20, 16 << 20], "the lost piece again, never the first");
    assert_eq!(a.disk.read.load(Ordering::SeqCst), film.len() as u64 + (8 << 20), "every byte read once, the lost piece twice");
}

/// The failure: a folder no longer marked on demand hashes a file it listed unhashed when its change time moves (a
/// tag, an attribute, Spotlight) and signs a new version of the same content, which every device takes for a change.
/// It records the version's hashed form instead: the same version, signed again with its chunks.
#[test]
fn unmarked_a_touched_file_listed_unhashed_keeps_its_version() {
    let key = Key::rw([9; 32]);
    let (mut a, mut b) = (dev_in(1, &key, false), dev(2, &key));
    a.core.set_list_first(true);
    write_all(&a.disk.fs, "f.bin", &noise(3_000_000, 9)).unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    pull(&mut b, &Maker::of(&a, None));
    let v = a.core.store().local("f.bin").unwrap().unwrap().file.info;
    a.core.set_list_first(false);
    a.disk.fs.rename("f.bin", "moved.bin").unwrap();
    a.disk.fs.rename("moved.bin", "f.bin").unwrap();
    a.core.scan("").unwrap();
    let now = a.core.store().local("f.bin").unwrap().unwrap().file.info;
    assert_eq!((now.version.clone(), now.modified_by), (v.version.clone(), v.modified_by), "the same version");
    assert!(!now.is_unhashed() && now.same_content(&v), "now with its hashes");
    send(&a, &mut b);
    assert_eq!(b.core.need_totals().unwrap().0, 0, "no change for the other devices");
}

/// The failure: a file the maker listed unhashed is changed in place with its size and time kept (an editor that
/// restores the time); a device already fetched it (its hashes are recorded), and the maker restamps the record as the
/// same version, so the next stream signs that version with other chunks: two hashed forms of one version, a
/// conflict of itself. Its hashes known, the file is read again: other chunks are a new version.
#[test]
fn a_streamed_file_changed_with_its_size_and_time_kept_is_a_new_version() {
    let key = Key::rw([9; 32]);
    let (mut a, mut b) = (dev_in(1, &key, false), dev(2, &key));
    a.core.set_list_first(true);
    write_all(&a.disk.fs, "f.bin", &noise(3_000_000, 10)).unwrap();
    a.core.scan("").unwrap();
    let v = a.core.store().local("f.bin").unwrap().unwrap().file.info;
    send(&a, &mut b);
    pull(&mut b, &Maker::of(&a, None));
    b.core.request("f.bin").unwrap();
    assert!(pull(&mut b, &Maker::of(&a, None)).failed.is_empty());
    send(&b, &mut a);
    // Unchanged, only touched: the same version (read once to confirm).
    a.disk.fs.rename("f.bin", "moved.bin").unwrap();
    a.disk.fs.rename("moved.bin", "f.bin").unwrap();
    a.core.scan("").unwrap();
    assert_eq!(a.core.store().local("f.bin").unwrap().unwrap().file.info.version, v.version);
    // Changed in place, the time put back.
    a.disk.fs.open_rw("f.bin").unwrap().write_at(1_000_000, &[1; 4096]).unwrap();
    a.disk.fs.set_mtime("f.bin", v.mtime_ns).unwrap();
    a.core.scan("").unwrap();
    let now = a.core.store().local("f.bin").unwrap().unwrap().file.info;
    assert!(now.version.dominates(&v.version) && now.version != v.version, "a new version");
    send(&a, &mut b);
    assert_eq!(b.core.need_totals().unwrap().0, 1, "B takes the change");
    assert!(pull(&mut b, &Maker::of(&a, None)).failed.is_empty());
    assert_eq!(read_all(&b.disk.fs, "f.bin").unwrap(), read_all(&a.disk.fs, "f.bin").unwrap());
}

/// The failure: a mark that comes while a scan walks makes the next step list what was left to read, but a big file
/// that must still be read (its hashes to confirm, a need there) is read in that step, the folder's core held for as
/// long as reading it takes. It is read apart, as any big file.
#[test]
fn a_file_still_read_after_a_mark_is_read_apart_with_the_core_let_go() {
    let key = Key::rw([9; 32]);
    let mut a = dev_in(1, &key, false);
    write_all(&a.disk.fs, "Film.mkv", &noise(6_000_000, 12)).unwrap();
    a.core.scan("").unwrap();
    let v = a.core.store().local("Film.mkv").unwrap().unwrap().file.info;
    a.disk.fs.rename("Film.mkv", "moved.mkv").unwrap();
    a.disk.fs.rename("moved.mkv", "Film.mkv").unwrap();
    let mut job = seedwell_sync::scan::ScanJob::stepped("", std::time::Duration::from_secs(60), 4 << 20);
    assert!(!a.core.scan_step(&mut job).unwrap());
    assert!(job.take_to_hash().is_empty(), "left for after the walk");
    a.core.set_list_first(true);
    let mut tasks = Vec::new();
    loop {
        let before = a.disk.read.load(Ordering::SeqCst);
        let done = a.core.scan_step(&mut job).unwrap();
        assert_eq!(a.disk.read.load(Ordering::SeqCst), before, "nothing read with the core held");
        if done {
            break;
        }
        let t = job.take_to_hash();
        let hashed = t.iter().map(|t| t.run(&a.disk)).collect();
        tasks.extend(t);
        job.hashed(hashed);
    }
    assert_eq!(tasks.len(), 1, "read apart");
    let now = a.core.store().local("Film.mkv").unwrap().unwrap().file.info;
    assert_eq!(now.version, v.version, "its hashes confirmed: the same version");
}

/// The failure: the maker records nothing of what it signs at the end of a stream, so its scans know a version's
/// chunks only from a receiver's announcement; a receiver that never announces them (it stopped before recording)
/// leaves the maker to sign the version again with other chunks after an edit that kept the size and time. What it
/// signed is noted: unmarked and touched, the file is recorded in that hashed form; edited with its size and time kept,
/// it is a new version.
#[test]
fn the_maker_knows_what_it_signed_without_the_receivers_announcement() {
    let key = Key::rw([9; 32]);
    let (mut a, mut b) = (dev_in(1, &key, false), dev(2, &key));
    a.core.set_list_first(true);
    write_all(&a.disk.fs, "f.bin", &noise(3_000_000, 13)).unwrap();
    a.core.scan("").unwrap();
    let v = a.core.store().local("f.bin").unwrap().unwrap().file.info;
    send(&a, &mut b);
    pull(&mut b, &Maker::of(&a, None));
    b.core.request("f.bin").unwrap();
    assert!(pull(&mut b, &Maker::of(&a, None)).failed.is_empty());
    let h = b.core.store().local("f.bin").unwrap().unwrap().file;
    // (B's index never reaches A.)
    a.core.set_list_first(false);
    a.disk.fs.rename("f.bin", "moved.bin").unwrap();
    a.disk.fs.rename("moved.bin", "f.bin").unwrap();
    a.core.scan("").unwrap();
    let now = a.core.store().local("f.bin").unwrap().unwrap().file;
    assert_eq!(now.info, h.info, "the hashed form it signed, the same version");
    a.core.set_list_first(true);
    // Edited, size and time kept: a hashed record now, read again whatever its listing says.
    a.disk.fs.open_rw("f.bin").unwrap().write_at(1_000_000, &[1; 4096]).unwrap();
    a.disk.fs.set_mtime("f.bin", v.mtime_ns).unwrap();
    a.core.scan("").unwrap();
    let edited = a.core.store().local("f.bin").unwrap().unwrap().file.info;
    assert!(edited.version.dominates(&v.version) && edited.version != v.version, "a new version");
    // A file listed unhashed again (marked), streamed to nobody since its note: an edit that keeps the size and time
    // is read again because the maker noted what it signed.
    let (mut a, mut b) = (dev_in(1, &key, false), dev(2, &key));
    a.core.set_list_first(true);
    write_all(&a.disk.fs, "g.bin", &noise(3_000_000, 14)).unwrap();
    a.core.scan("").unwrap();
    let v = a.core.store().local("g.bin").unwrap().unwrap().file.info;
    send(&a, &mut b);
    pull(&mut b, &Maker::of(&a, None));
    b.core.request("g.bin").unwrap();
    assert!(pull(&mut b, &Maker::of(&a, None)).failed.is_empty());
    a.disk.fs.open_rw("g.bin").unwrap().write_at(1_000_000, &[1; 4096]).unwrap();
    a.disk.fs.set_mtime("g.bin", v.mtime_ns).unwrap();
    a.core.scan("").unwrap();
    let edited = a.core.store().local("g.bin").unwrap().unwrap().file.info;
    assert!(edited.version.dominates(&v.version) && edited.version != v.version, "a new version, not V signed again with other chunks");
}

/// A maker that loses the answer of the piece at `lose`, for a stream of `f.bin` (20 MB) from `a` to `b` that is cut
/// off there in its first pull.
fn cut_off(key: &Key) -> (Dev, Dev, Vec<u8>) {
    let (mut a, mut b) = (dev(1, key), dev(2, key));
    let film = noise(20_000_000, 15);
    write_all(&a.disk.fs, "f.bin", &film).unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    pull(&mut b, &Maker::of(&a, None));
    b.core.request("f.bin").unwrap();
    let source = Maker::of(&a, None);
    *source.lose.lock().unwrap() = Some(8 << 20);
    assert!(pull(&mut b, &source).failed.is_empty());
    assert!(b.disk.fs.lstat("f.bin").unwrap().is_none(), "cut off");
    (a, b, film)
}

/// The failures of a stream cut off and gone on with: another version is wanted there by then (the maker changed the
/// file), or its temp file is gone (a scan, the user), or it was left too long (the maker has let its read go), and
/// the stream goes on from where it stopped all the same, its old bytes taken for the new ones. Each starts again from
/// the first byte.
#[test]
fn a_cut_off_stream_starts_again_when_its_version_or_temp_file_changed_or_it_was_left_too_long() {
    let key = Key::rw([9; 32]);
    // Another version.
    let (mut a, mut b, _) = cut_off(&key);
    let film2 = noise(20_000_000, 16);
    write_all(&a.disk.fs, "f.bin", &film2).unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    let source = Maker::of(&a, None);
    assert!(pull(&mut b, &source).failed.is_empty());
    assert_eq!(source.asked.lock().unwrap().first(), Some(&0), "from the first byte");
    assert_eq!(read_all(&b.disk.fs, "f.bin").unwrap(), film2);
    // The temp file gone.
    let (a, mut b, film) = cut_off(&key);
    let tmp = seedwell_sync::pull::stream_temp_path("f.bin");
    assert!(b.disk.fs.lstat(&tmp).unwrap().is_some());
    b.disk.fs.remove_file(&tmp).unwrap();
    let source = Maker::of(&a, None);
    assert!(pull(&mut b, &source).failed.is_empty());
    assert_eq!(source.asked.lock().unwrap().first(), Some(&0));
    assert_eq!(read_all(&b.disk.fs, "f.bin").unwrap(), film);
    // Left longer than the maker keeps its read.
    let (a, mut b, film) = cut_off(&key);
    b.clock.0.fetch_add(seedwell_sync::lazy::STREAM_IDLE.as_secs() + 1, Ordering::SeqCst);
    let source = Maker::of(&a, None);
    assert!(pull(&mut b, &source).failed.is_empty());
    assert_eq!(source.asked.lock().unwrap().first(), Some(&0));
    assert_eq!(read_all(&b.disk.fs, "f.bin").unwrap(), film);
}

/// A source that answers the chunks at some offsets with "not here now" once (a device that went away, a request that
/// timed out), and counts what was asked.
struct Flaky<'a> {
    inner: Maker<'a>,
    lose: Mutex<std::collections::BTreeSet<u64>>,
    asked: Mutex<Vec<(String, u64)>>,
}

impl ChunkSource for Flaky<'_> {
    fn fetch(&self, reqs: &[ChunkRequest]) -> Vec<Result<Vec<u8>, FetchError>> {
        let got = self.inner.fetch(reqs);
        reqs.iter()
            .zip(got)
            .map(|(r, g)| {
                self.asked.lock().unwrap().push((r.path.clone(), r.offset));
                if self.lose.lock().unwrap().remove(&r.offset) { Err(FetchError::Unavailable) } else { g }
            })
            .collect()
    }
}

/// The failure: a full round that ends early (a peer's index batch waits for the core) takes the end marks off every
/// download that ended, also of those whose steps it never reached; a download whose temp file went (its end says so
/// and nothing else) is then looked at by no placing round, and waits for the next full pass. A round ended early
/// takes off only the marks of the steps it took: the placing round after it notes the others again.
#[test]
fn a_round_ended_early_leaves_the_ends_it_did_not_reach_to_a_placing_round() {
    let key = Key::rw([9; 32]);
    let (mut a, mut b) = (dev_in(1, &key, false), dev_in(2, &key, false));
    b.core.set_fetch_apart(true);
    let n = 2 * seedwell_sync::pull::END_EARLY_EVERY + 100;
    a.disk.fs.create_dir("d").unwrap();
    for i in 0..n {
        write_all(&a.disk.fs, &format!("d/f{i:04}"), &noise(100 + i, 500 + i as u64)).unwrap();
    }
    a.core.scan("").unwrap();
    send(&a, &mut b);
    let source = Maker::of(&a, None);
    let name = |_: ShortId| "device".to_string();
    b.core.pull(&source, &name, 64 << 20).unwrap();
    let jobs = b.core.take_jobs();
    assert_eq!(jobs.len(), n, "a job noted for each file");
    // Every download ends with its temp file gone (removed while it ran): only its end mark says so.
    for j in jobs {
        b.core.job_ended(j.path(), JobEnd::Chunks(ChunksEnd::Gone));
    }
    // A batch waits at every look: the round ends early.
    b.core.set_round_end(Some(Arc::new(|| true)));
    let r = b.core.pull(&source, &name, 64 << 20).unwrap();
    assert!(r.ended_early);
    let mut noted: std::collections::BTreeSet<String> = b.core.take_jobs().iter().map(|j| j.path().to_string()).collect();
    assert!(noted.len() < n, "the round ended before it noted them all: {}", noted.len());
    b.core.set_round_end(None);
    b.core.place(&source, &name, 64 << 20).unwrap();
    noted.extend(b.core.take_noted_jobs().iter().map(|j| j.path().to_string()));
    assert_eq!(noted.len(), n, "the placing round noted the ones the cut round did not reach");
}

/// The failure: a round ends early after a few hundred steps when a peer's batch waits, counting the steps it leaves
/// alone (downloads that run now) as well, so rounds cut one after the other spend their turn on the same running
/// downloads and note nothing new: no file is queued while a list streams in. Only the steps a round runs count.
#[test]
fn a_round_ended_early_counts_only_the_steps_it_ran() {
    let key = Key::rw([9; 32]);
    let (mut a, mut b) = (dev_in(1, &key, false), dev_in(2, &key, false));
    b.core.set_fetch_apart(true);
    let every = seedwell_sync::pull::END_EARLY_EVERY;
    let n = 3 * every;
    a.disk.fs.create_dir("d").unwrap();
    for i in 0..n {
        // One size: the round takes them in path order.
        write_all(&a.disk.fs, &format!("d/f{i:04}"), &noise(500, 700 + i as u64)).unwrap();
    }
    a.core.scan("").unwrap();
    send(&a, &mut b);
    let source = Maker::of(&a, None);
    let name = |_: ShortId| "device".to_string();
    b.core.pull(&source, &name, 64 << 20).unwrap();
    let jobs = b.core.take_jobs();
    assert_eq!(jobs.len(), n);
    // The first files' downloads run on; the rest ended with their temp files gone (to note again).
    for j in jobs.iter().filter(|j| j.path() >= format!("d/f{:04}", every + 50).as_str()) {
        b.core.job_ended(j.path(), JobEnd::Chunks(ChunksEnd::Gone));
    }
    b.core.set_round_end(Some(Arc::new(|| true)));
    let r = b.core.pull(&source, &name, 64 << 20).unwrap();
    assert!(r.ended_early);
    let noted = b.core.take_jobs().len();
    assert!(noted >= every, "a turn's worth of steps run before the round ends: {noted} noted");
}

/// The failures of fetching a hashed file's chunks with the core let go (as `seedwell-sync-net` does: the round notes what
/// must come from peers, a job fetches it, a later round places the file): what is here already fetched again, a
/// chunk that did not come lost (or the file placed without it), a chunk fetched twice, or the file placed with the
/// round's checks skipped. The changed file is built from the old one plus the changed chunks, a chunk that did not
/// come is asked for again (and only it), and both are placed and recorded as a round in one go would.
#[test]
fn a_hashed_files_chunks_fetched_apart_are_placed_as_a_round_would() {
    let key = Key::rw([9; 32]);
    let (mut a, mut b) = (dev_in(1, &key, false), dev_in(2, &key, false));
    b.core.set_fetch_apart(true);
    let mut doc = noise(6_000_000, 31);
    write_all(&a.disk.fs, "doc.bin", &doc).unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    assert!(pull(&mut b, &Maker::of(&a, None)).failed.is_empty());
    assert_eq!(read_all(&b.disk.fs, "doc.bin").unwrap(), doc);
    // A edits a part of it, and adds a film.
    doc[3_000_000..3_010_000].fill(7);
    write_all(&a.disk.fs, "doc.bin", &doc).unwrap();
    let film = noise(9_000_000, 32);
    write_all(&a.disk.fs, "film.bin", &film).unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    let film_chunks = chunk_bytes(&film, Tier::for_size(film.len() as u64));
    let lost = film_chunks[0].len as u64;
    let source = Flaky { inner: Maker::of(&a, None), lose: Mutex::new([lost].into()), asked: Mutex::new(Vec::new()) };
    // The rounds alone (the core held): nothing asked of a peer, nothing of the disk read; jobs noted for both files.
    let before = b.disk.read.load(Ordering::SeqCst);
    let name = |_: ShortId| "device".to_string();
    for _ in 0..2 {
        let r = b.core.pull(&source, &name, 64 << 20).unwrap();
        assert_eq!(r.done, 0, "nothing placed before a job built it");
    }
    assert!(source.asked.lock().unwrap().is_empty(), "the rounds asked a peer for nothing");
    assert_eq!(b.disk.read.load(Ordering::SeqCst), before, "the rounds read nothing of the files");
    let jobs = b.core.take_jobs();
    assert_eq!(jobs.iter().map(|j| j.path().to_string()).collect::<Vec<_>>(), ["doc.bin", "film.bin"]);
    for j in jobs {
        b.core.streams().lock().unwrap().cancelled(j.path());
    }
    // (The pull goes round by round, the jobs in between, until nothing more comes.)
    let r = pull(&mut b, &source);
    assert!(r.failed.is_empty(), "{:?}", r.failed);
    assert_eq!(read_all(&b.disk.fs, "doc.bin").unwrap(), doc, "the edit, placed");
    assert_eq!(read_all(&b.disk.fs, "film.bin").unwrap(), film, "whole, its lost chunk asked for again");
    let asked = source.asked.lock().unwrap().clone();
    let of = |p: &str| asked.iter().filter(|(q, _)| q == p).map(|(_, o)| *o).collect::<Vec<u64>>();
    assert!(of("doc.bin").len() <= 3, "only the edited chunks of the document: {:?}", of("doc.bin"));
    let film_asked = of("film.bin");
    assert_eq!(film_asked.len(), film_chunks.len() + 1, "each of the film's chunks once, the lost one twice");
    assert_eq!(film_asked.iter().filter(|o| **o == lost).count(), 2);
    for p in ["doc.bin", "film.bin"] {
        let (ours, theirs) = (b.core.store().local(p).unwrap().unwrap().file, a.core.store().local(p).unwrap().unwrap().file);
        assert_eq!(ours, theirs, "{p}: recorded as A's version");
    }
    assert_eq!(b.core.need_totals().unwrap().0, 0);
}

/// The failure: every file fetched apart pays flushes of its own, a barrier when its job ends and another when it is
/// placed, and on a disk where a barrier is a full flush (a USB SSD: 15 ms) many small files crawl (20 000 of them took
/// 17 minutes, `tools/bench-sync.sh`). Such files get no barrier; the round that places them makes one full flush for
/// all of them before their renames (the disk model refuses a rename before it), and one per commit batch, so the count
/// does not grow with the files. Every file is whole after a crash right after the pull.
#[test]
fn many_small_files_fetched_apart_cost_a_few_full_flushes_not_one_each() {
    let key = Key::rw([9; 32]);
    let (mut a, mut b) = (dev_in(1, &key, false), dev_in(2, &key, false));
    b.core.set_fetch_apart(true);
    let n = 200;
    a.disk.fs.create_dir("d").unwrap();
    let bodies: Vec<Vec<u8>> = (0..n).map(|i| noise(1000 + i * 7, 100 + i as u64)).collect();
    for (i, body) in bodies.iter().enumerate() {
        write_all(&a.disk.fs, &format!("d/f{i:03}"), body).unwrap();
    }
    a.core.scan("").unwrap();
    send(&a, &mut b);
    b.disk.fs.snapshot();
    let (flushes, barriers) = (b.disk.fs.full_flushes(), b.disk.fs.barriers());
    let r = pull(&mut b, &Maker::of(&a, None));
    assert!(r.failed.is_empty(), "{:?}", r.failed);
    assert_eq!(b.disk.fs.barriers() - barriers, 0, "no barrier for a file fetched apart");
    // One before the round's renames, and one per commit batch of 64 records (and the directory's own).
    let flushes = b.disk.fs.full_flushes() - flushes;
    assert!(flushes <= 2 + 2 * n.div_ceil(64) as u64, "{flushes} full flushes for {n} files");
    b.disk.fs.restore();
    for (i, body) in bodies.iter().enumerate() {
        assert_eq!(&read_all(&b.disk.fs, &format!("d/f{i:03}")).unwrap(), body, "d/f{i:03} after a crash");
    }
}

/// A source that counts its network calls, and answers the chunks of some files wrongly (a device that sends other
/// bytes) or with "not here now" (a device away), as told.
struct Batched<'a> {
    inner: Maker<'a>,
    calls: AtomicU64,
    /// Answered with bytes that do not match.
    corrupt: Mutex<std::collections::HashSet<String>>,
    /// Answered "not here now".
    away: Mutex<std::collections::HashSet<String>>,
    /// Runs once, before the first call is answered (something done to the receiver's disk meanwhile).
    meanwhile: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl<'a> Batched<'a> {
    fn of(d: &'a Dev) -> Self {
        Batched { inner: Maker::of(d, None), calls: AtomicU64::new(0), corrupt: Mutex::default(), away: Mutex::default(), meanwhile: Mutex::default() }
    }
}

impl ChunkSource for Batched<'_> {
    fn fetch(&self, reqs: &[ChunkRequest]) -> Vec<Result<Vec<u8>, FetchError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(f) = self.meanwhile.lock().unwrap().take() {
            f();
        }
        let got = self.inner.fetch(reqs);
        let (corrupt, away) = (self.corrupt.lock().unwrap(), self.away.lock().unwrap());
        reqs.iter()
            .zip(got)
            .map(|(r, g)| match () {
                _ if away.contains(&r.path) => Err(FetchError::Unavailable),
                _ if corrupt.contains(&r.path) => Ok(vec![0xee; r.len as usize]),
                _ => g,
            })
            .collect()
    }
}

/// `n` small files of `a`'s in `d/`, a big one of several chunks between them (`d/f005.big`), all announced to `b`
/// (which fetches apart): the bodies, by path.
fn small_files(a: &mut Dev, b: &mut Dev, n: usize) -> Vec<(String, Vec<u8>)> {
    a.disk.fs.create_dir("d").unwrap();
    let mut files: Vec<(String, Vec<u8>)> = (0..n).map(|i| (format!("d/f{i:03}"), noise(1000 + i * 7, 300 + i as u64))).collect();
    files.push(("d/f005.big".into(), noise(3_000_000, 299)));
    for (p, body) in &files {
        write_all(&a.disk.fs, p, body).unwrap();
    }
    a.core.scan("").unwrap();
    send(a, b);
    files
}

/// The failure: each file fetched apart is its own job, its chunks asked in a network call of their own, so many small
/// files cost a round trip each (5000 files over a 30 ms link: 37 ms a file, `tools/bench-sync.sh --rtt 30`). Their
/// builds run as one batch: a few calls for 200 files, and each is placed whole.
#[test]
fn many_small_files_fetched_apart_cost_a_few_network_calls_not_one_each() {
    let key = Key::rw([9; 32]);
    let (mut a, mut b) = (dev_in(1, &key, false), dev_in(2, &key, false));
    b.core.set_fetch_apart(true);
    let files = small_files(&mut a, &mut b, 200);
    let source = Batched::of(&a);
    let r = pull(&mut b, &source);
    assert!(r.failed.is_empty(), "{:?}", r.failed);
    for (p, body) in &files {
        assert_eq!(&read_all(&b.disk.fs, p).unwrap(), body, "{p}");
    }
    let calls = source.calls.load(Ordering::SeqCst);
    assert!(calls <= 3, "{calls} network calls for {} files", files.len());
}

/// What a batch said as it ran ([`Report`]).
#[derive(Default)]
struct Said {
    whole: Mutex<Vec<String>>,
    here: Mutex<HashMap<String, u64>>,
}

impl Report for Said {
    fn whole(&self, path: &str) {
        self.whole.lock().unwrap().push(path.to_string());
    }
    fn here(&self, path: &str, _: &seedwell_sync_proto::model::Version, bytes: u64) {
        self.here.lock().unwrap().insert(path.to_string(), bytes);
    }
}

/// The runs of one batch of `b`'s jobs (the rounds noted them for `files`) with `source`: each file's end, by path.
fn one_batch(b: &mut Dev, source: &dyn ChunkSource) -> HashMap<String, ChunksEnd> {
    let name = |_: ShortId| "device".to_string();
    b.core.pull(source, &name, 64 << 20).unwrap();
    let jobs = b.core.take_jobs();
    let said = Said::default();
    let ends = run_jobs(&*b.core.fs(), source, b.core.store(), jobs, &|| false, 64 << 20, &mut 0, &said);
    let mut out = HashMap::new();
    for (p, end) in ends {
        let JobEnd::Chunks(end) = end.unwrap() else { panic!("{p}: a stream") };
        let is_whole = matches!(&end, ChunksEnd::Fetched(c) if c.remaining.is_empty());
        assert_eq!(said.whole.lock().unwrap().contains(&p), is_whole, "{p}: said whole exactly when it is");
        // How much is here, as the time left counts it: all of a whole file, none of one gone.
        let size = b.core.store().need(&p).unwrap().unwrap().file.info.size;
        let here = said.here.lock().unwrap().get(&p).copied().unwrap_or(0);
        match &end {
            ChunksEnd::Fetched(c) => assert_eq!(here, size - c.remaining.iter().map(|(_, c)| u64::from(c.len)).sum::<u64>(), "{p}: bytes here"),
            ChunksEnd::Gone => assert_eq!(here, 0, "{p}: nothing here once gone"),
            ChunksEnd::Failed(_) => {}
        }
        out.insert(p, end);
    }
    out
}

/// The failure (per-file isolation of a batch): one file's wrong bytes, or a write to it that fails, ends the whole
/// batch, or marks its neighbours failed or their chunks still to come, or leaves its own end unsaid. The file with
/// bad bytes and the one whose disk write failed fail alone, each with its reason; every other file of the batch is
/// whole (its neighbours in the same window included) and placed; the two are fetched by their next jobs.
#[test]
fn one_file_of_a_batch_that_gets_bad_bytes_or_a_failed_write_fails_alone() {
    let key = Key::rw([9; 32]);
    let (mut a, mut b) = (dev_in(1, &key, false), dev_in(2, &key, false));
    b.core.set_fetch_apart(true);
    let files = small_files(&mut a, &mut b, 10);
    let source = Batched::of(&a);
    source.corrupt.lock().unwrap().insert("d/f003".into());
    b.disk.fail_writes.lock().unwrap().insert(seedwell_sync::pull::temp_path("d/f006"));
    let ends = one_batch(&mut b, &source);
    assert_eq!(ends.len(), files.len(), "one end per file");
    for (p, end) in &ends {
        match (p.as_str(), end) {
            ("d/f003", ChunksEnd::Failed(why)) => assert!(why.contains("does not match its hash"), "{why}"),
            ("d/f006", ChunksEnd::Failed(why)) => assert!(why.contains("the disk failed a write"), "{why}"),
            (_, ChunksEnd::Fetched(c)) if c.remaining.is_empty() && p != "d/f003" && p != "d/f006" => {}
            (p, _) => panic!("{p}: not as it should end"),
        }
    }
    for (p, end) in ends {
        b.core.job_ended(&p, JobEnd::Chunks(end));
    }
    // The device sends the right bytes now, and the disk writes again.
    source.corrupt.lock().unwrap().clear();
    b.disk.fail_writes.lock().unwrap().clear();
    let r = pull(&mut b, &source);
    let failed: Vec<&str> = r.failed.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(failed, ["d/f003", "d/f006"], "each failure said once, for its own file: {:?}", r.failed);
    let r = pull(&mut b, &source);
    assert!(r.failed.is_empty(), "{:?}", r.failed);
    for (p, body) in &files {
        assert_eq!(&read_all(&b.disk.fs, p).unwrap(), body, "{p}");
    }
    assert_eq!(b.core.need_totals().unwrap().0, 0);
}

/// The failure: chunks of one file of a batch that are not there now (its device went away) leave other files of the
/// batch waiting too, or count as written (the file placed with a hole). Only that file waits, for exactly its own
/// chunks; the rest are placed, and it comes once its device is back.
#[test]
fn chunks_of_one_file_of_a_batch_not_there_now_leave_only_that_file_waiting() {
    let key = Key::rw([9; 32]);
    let (mut a, mut b) = (dev_in(1, &key, false), dev_in(2, &key, false));
    b.core.set_fetch_apart(true);
    let files = small_files(&mut a, &mut b, 10);
    let source = Batched::of(&a);
    source.away.lock().unwrap().insert("d/f005.big".into());
    let big = files.iter().find(|(p, _)| p == "d/f005.big").unwrap().1.clone();
    let big_chunks = chunk_bytes(&big, Tier::for_size(big.len() as u64)).len();
    assert!(big_chunks > 1, "the big file is of several chunks");
    let ends = one_batch(&mut b, &source);
    for (p, end) in &ends {
        let ChunksEnd::Fetched(c) = end else { panic!("{p}: failed or gone") };
        let want = if p == "d/f005.big" { big_chunks } else { 0 };
        assert_eq!(c.remaining.len(), want, "{p}: its chunks to come");
    }
    for (p, end) in ends {
        b.core.job_ended(&p, JobEnd::Chunks(end));
    }
    let name = |_: ShortId| "device".to_string();
    b.core.pull(&source, &name, 64 << 20).unwrap();
    for (p, body) in &files {
        let here = read_all(&b.disk.fs, p).ok();
        if p == "d/f005.big" {
            assert!(here.is_none(), "not placed without its chunks");
        } else {
            assert_eq!(here.as_ref(), Some(body), "{p}: placed");
        }
    }
    source.away.lock().unwrap().clear();
    let r = pull(&mut b, &source);
    assert!(r.failed.is_empty(), "{:?}", r.failed);
    assert_eq!(read_all(&b.disk.fs, "d/f005.big").unwrap(), big, "come once its device is back");
}

/// The failures of a temp file removed while its batch waits for its answers (a cleanup, the user deleting the folder
/// below): the build makes an empty temp file there again and leaves it behind, or, its folder gone, ends as a write
/// error ("could not be written") instead of gone. Each such file ends gone, nothing is made again, and the others of
/// the batch are whole.
#[test]
fn a_temp_file_or_its_folder_removed_while_its_batch_runs_ends_gone_and_nothing_is_made_again() {
    let key = Key::rw([9; 32]);
    let (mut a, mut b) = (dev_in(1, &key, false), dev_in(2, &key, false));
    b.core.set_fetch_apart(true);
    a.disk.fs.create_dir("e").unwrap();
    write_all(&a.disk.fs, "e/g", &noise(3000, 401)).unwrap();
    small_files(&mut a, &mut b, 6);
    let source = Batched::of(&a);
    let disk = b.disk.fs.clone();
    let (lone, in_dir) = (seedwell_sync::pull::temp_path("d/f003"), seedwell_sync::pull::temp_path("e/g"));
    let (l2, d2) = (lone.clone(), in_dir.clone());
    *source.meanwhile.lock().unwrap() = Some(Box::new(move || {
        disk.remove_file(&l2).unwrap();
        disk.remove_file(&d2).unwrap();
        disk.remove_dir("e").unwrap();
    }));
    let ends = one_batch(&mut b, &source);
    for (p, end) in &ends {
        match (p.as_str(), end) {
            ("d/f003" | "e/g", ChunksEnd::Gone) => {}
            (_, ChunksEnd::Fetched(c)) if c.remaining.is_empty() && p != "d/f003" && p != "e/g" => {}
            (p, _) => panic!("{p}: not as it should end"),
        }
    }
    assert!(b.disk.fs.lstat(&lone).unwrap().is_none(), "no temp file made again");
    assert!(b.disk.fs.lstat("e").unwrap().is_none(), "no folder made again");
}

/// The failures while a batch runs: a round in the meantime takes a file of the batch again (two jobs writing one temp
/// file), or a newer version of one of them noted meanwhile is never fetched because the old version's build is
/// placed, or its path stays "running" after the batch and no round touches it again. The round leaves the batch's
/// files alone; after the batch the old version's build is not placed, the newer one is fetched and placed, and so is
/// every other file.
#[test]
fn a_newer_version_noted_while_its_batch_runs_is_the_one_placed() {
    let key = Key::rw([9; 32]);
    let (mut a, mut b) = (dev_in(1, &key, false), dev_in(2, &key, false));
    b.core.set_fetch_apart(true);
    let mut files = small_files(&mut a, &mut b, 6);
    let name = |_: ShortId| "device".to_string();
    // The batch runs (the old versions' chunks come) while A changes a file and B hears of it.
    let ends = {
        let source = Batched::of(&a);
        b.core.pull(&source, &name, 64 << 20).unwrap();
        let jobs = b.core.take_jobs();
        assert_eq!(jobs.len(), files.len());
        run_jobs(&*b.core.fs(), &source, b.core.store(), jobs, &|| false, 64 << 20, &mut 0, &())
    };
    let newer = noise(2000, 777);
    write_all(&a.disk.fs, "d/f002", &newer).unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    files.iter_mut().find(|(p, _)| p == "d/f002").unwrap().1 = newer;
    let r = b.core.pull(&Batched::of(&a), &name, 64 << 20).unwrap();
    assert_eq!(r.done, 0, "nothing of a running batch placed");
    assert!(b.core.take_jobs().is_empty(), "no job for a file of the batch while it runs");
    for (p, end) in ends {
        b.core.job_ended(&p, end.unwrap());
    }
    let r = pull(&mut b, &Batched::of(&a));
    assert!(r.failed.is_empty(), "{:?}", r.failed);
    for (p, body) in &files {
        assert_eq!(&read_all(&b.disk.fs, p).unwrap(), body, "{p}");
    }
    assert_eq!(b.core.need_totals().unwrap().0, 0, "nothing left behind as running");
}

/// `a` with `files` (path, content), announced to a fresh `b` that fetches apart as the app does, and `b`'s first round:
/// each file noted as a job, every job taken (queued or running, as the app's lane holds them) and handed back.
fn noted(key: &Key, files: &[(String, Vec<u8>)]) -> (Dev, Dev, Vec<seedwell_sync::lazy::Job>) {
    let (mut a, mut b) = (dev_in(1, key, false), dev_in(2, key, false));
    b.core.set_fetch_apart(true);
    for (p, body) in files {
        if let Some((dir, _)) = p.rsplit_once('/')
            && a.disk.fs.lstat(dir).unwrap().is_none()
        {
            a.disk.fs.create_dir(dir).unwrap();
        }
        write_all(&a.disk.fs, p, body).unwrap();
    }
    a.core.scan("").unwrap();
    send(&a, &mut b);
    let r = b.core.pull(&Maker::of(&a, None), &|_| "device".to_string(), 64 << 20).unwrap();
    assert_eq!(r.waiting as usize, files.len(), "each noted as a job: {r:?}");
    let jobs = b.core.take_jobs();
    assert_eq!(jobs.len(), files.len());
    (a, b, jobs)
}

/// Runs `job` as the app's lane does and hands its end back.
fn run(b: &mut Dev, source: &dyn ChunkSource, job: seedwell_sync::lazy::Job) {
    let path = job.path().to_string();
    let mut n = 0;
    let end = run_job(&*b.core.fs(), source, b.core.store(), job, &|| false, 64 << 20, &mut n, &|| {}).unwrap();
    b.core.job_ended(&path, end);
}

fn small(n: usize, dirs: usize) -> Vec<(String, Vec<u8>)> {
    (0..n).map(|i| (format!("d{:03}/f{i:05}", i % dirs), noise(200 + i % 300, i as u64 + 1))).collect()
}

/// What `b`'s disk and store have read so far: (pages of every need, single records, looks at the disk).
fn work(b: &Dev) -> (u64, u64, u64) {
    (b.needs_read.load(Ordering::SeqCst), b.reads.load(Ordering::SeqCst), b.disk.looks.load(Ordering::SeqCst))
}

fn less(after: (u64, u64, u64), before: (u64, u64, u64)) -> (u64, u64, u64) {
    (after.0 - before.0, after.1 - before.1, after.2 - before.2)
}

/// The failure: every job's end starts rounds that read and check every pending file (its need, its record, a stat, a
/// listing of its directory) to place the few that finished since: with 100 000 files pending, each file placed costs
/// the whole folder's worth of work, and a pull slows as the folder fills. A placing round reads the finished paths
/// alone: of 2000 files pending, the 50 whose downloads finished are placed with work in proportion to the 50, and not
/// one page of needs is read.
#[test]
fn a_placing_round_reads_only_the_finished_downloads() {
    let key = Key::rw([9; 32]);
    let files = small(2000, 20);
    let (a, mut b, jobs) = noted(&key, &files);
    let maker = Maker::of(&a, None);
    let name = |_: ShortId| "device".to_string();
    let finished: std::collections::BTreeSet<&str> = files.iter().step_by(40).map(|(p, _)| p.as_str()).collect();
    let mut rest = Vec::new();
    for job in jobs {
        if finished.contains(job.path()) {
            run(&mut b, &maker, job);
        } else {
            rest.push(job);
        }
    }
    let (before, flushes) = (work(&b), b.disk.fs.full_flushes());
    let r = b.core.place(&maker, &name, 64 << 20).unwrap();
    let (pages, reads, looks) = less(work(&b), before);
    let flushes = b.disk.fs.full_flushes() - flushes;
    eprintln!("placing 50 of 2000: {reads} records read, {looks} looks at the disk, {flushes} full flushes");
    assert!(r.failed.is_empty() && r.rescan.is_empty(), "{r:?}");
    assert_eq!(r.done, 50, "the finished ones placed");
    assert_eq!(pages, 0, "no page of every need read");
    assert!(reads <= 50 * 8 && looks <= 50 * 12, "{reads} records read and {looks} looks at the disk to place 50 files");
    assert!(flushes <= 2, "{flushes} full flushes: one before the renames, one before the records");
    for (p, body) in &files {
        let here = read_all(&b.disk.fs, p).ok();
        assert_eq!(here.as_ref(), finished.contains(p.as_str()).then_some(body), "{p}");
    }
    // Nothing more finished: the next one reads nothing but whether the ignore file is needed.
    let before = work(&b);
    assert_eq!(b.core.place(&maker, &name, 64 << 20).unwrap().done, 0);
    assert_eq!(less(work(&b), before), (0, 1, 0));
    // The others end; the round after places them, and the folder needs nothing more.
    for job in rest {
        run(&mut b, &maker, job);
    }
    assert_eq!(b.core.place(&maker, &name, 64 << 20).unwrap().done, 1950);
    assert_eq!(b.core.need_totals().unwrap().0, 0);
    for (p, body) in &files {
        assert_eq!(&read_all(&b.disk.fs, p).unwrap(), body, "{p}");
    }
}

/// The failure: a full round over many files whose downloads are queued reads each one's record, stats it, walks the
/// directories above it and looks for a name differing in case before it sees that its job is still to run, and moves
/// on: with tens of thousands queued, every round a scan or a peer's change starts costs that much disk work for
/// nothing. A file whose job is queued or running is left alone before anything of it is read.
#[test]
fn a_full_round_leaves_queued_downloads_alone_before_looking_at_them() {
    let key = Key::rw([9; 32]);
    let files = small(2000, 20);
    let (a, mut b, _jobs) = noted(&key, &files);
    let before = work(&b);
    let r = b.core.pull(&Maker::of(&a, None), &|_| "device".to_string(), 64 << 20).unwrap();
    let (_, reads, looks) = less(work(&b), before);
    eprintln!("a full round over 2000 queued: {reads} records read, {looks} looks at the disk");
    assert_eq!((r.done, r.waiting), (0, 2000), "{r:?}");
    assert!(looks < 100, "{looks} looks at the disk for 2000 files whose jobs are queued");
    assert!(reads < 2000 * 2, "{reads} records read for 2000 files whose jobs are queued");
}

/// The failure: a placing round trusts what a finished download was built for and places it although the folder's
/// need moved on meanwhile: a newer version arrived (the old one would be recorded as the current one), or the file was
/// deleted on the other device (it would come back here). Each path's need is read as it is now: the newer version is
/// noted as a job again, the delete is left to the full round it starts, and neither old download is placed.
#[test]
fn a_placing_round_does_not_place_a_download_whose_need_changed() {
    let key = Key::rw([9; 32]);
    let files: Vec<(String, Vec<u8>)> = ["keep", "edited", "gone"].iter().enumerate().map(|(i, p)| (format!("d/{p}"), noise(3000, 40 + i as u64))).collect();
    let (mut a, mut b, jobs) = noted(&key, &files);
    {
        let maker = Maker::of(&a, None);
        for job in jobs {
            run(&mut b, &maker, job);
        }
    }
    let newer = noise(5000, 77);
    write_all(&a.disk.fs, "d/edited", &newer).unwrap();
    a.disk.fs.remove_file("d/gone").unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    let maker = Maker::of(&a, None);
    let name = |_: ShortId| "device".to_string();
    let r = b.core.place(&maker, &name, 64 << 20).unwrap();
    assert_eq!(r.done, 1, "only the one still wanted: {r:?}");
    assert_eq!(read_all(&b.disk.fs, "d/keep").unwrap(), files[0].1);
    assert!(b.disk.fs.lstat("d/edited").unwrap().is_none(), "the old version is not placed");
    assert!(b.disk.fs.lstat("d/gone").unwrap().is_none(), "a deleted file is not placed");
    let again = b.core.take_jobs();
    assert_eq!(again.iter().map(|j| j.path()).collect::<Vec<_>>(), ["d/edited"], "the newer version is fetched");
    for job in again {
        run(&mut b, &maker, job);
    }
    // And the full rounds that follow settle it.
    pull(&mut b, &maker);
    assert_eq!(read_all(&b.disk.fs, "d/edited").unwrap(), newer);
    assert!(b.disk.fs.lstat("d/gone").unwrap().is_none());
    assert_eq!(b.core.need_totals().unwrap().0, 0);
}

/// The failure: a placing round takes a finished download (a build with every chunk, a stream that ended whole) out of
/// the jobs' state to place it, and its rename is refused (Windows: another program has the file open), or its record
/// is not committed: the download is lost to the jobs' state, the file no longer counts as finished (a fetch waiting
/// on it sees it in no lane, waiting on the devices, and gives up), and it is fetched again on the pull's retry. It
/// stays finished, as the round left it, and the next placing round places it without a job or a byte from the maker.
#[test]
fn a_finished_download_whose_rename_is_refused_stays_finished_and_is_placed_next_round() {
    let key = Key::rw([9; 32]);
    let name = |_: ShortId| "device".to_string();
    for stream in [false, true] {
        let (a, mut b, jobs) = if stream {
            let (mut a, mut b) = (dev_in(1, &key, false), dev(2, &key));
            a.core.set_list_first(true);
            a.disk.fs.create_dir("d").unwrap();
            write_all(&a.disk.fs, "d/f", &noise(300_000, 5)).unwrap();
            a.core.scan("").unwrap();
            assert!(a.core.store().local("d/f").unwrap().unwrap().file.info.is_unhashed());
            send(&a, &mut b);
            pull(&mut b, &Maker::of(&a, None));
            b.core.request("d/f").unwrap();
            b.core.pull(&Maker::of(&a, None), &name, 64 << 20).unwrap();
            let jobs = b.core.take_jobs();
            (a, b, jobs)
        } else {
            noted(&key, &[("d/f".to_string(), noise(300_000, 5))])
        };
        assert_eq!(jobs.len(), 1, "stream: {stream}");
        let body = read_all(&a.disk.fs, "d/f").unwrap();
        let maker = Maker::of(&a, None);
        for job in jobs {
            run(&mut b, &maker, job);
        }
        let asked = (a.disk.read.load(Ordering::SeqCst), maker.asked.lock().unwrap().len());
        b.disk.refuse_rename_to.lock().unwrap().insert("d/f".to_string());
        let r = b.core.place(&maker, &name, 64 << 20).unwrap();
        assert!(r.done == 0 && r.failed.iter().any(|(p, _)| p == "d/f"), "stream: {stream}: the rename refused: {r:?}");
        assert!(b.core.streams().lock().unwrap().finished("d/f"), "stream: {stream}: still finished after the refused rename");
        let r = b.core.place(&maker, &name, 64 << 20).unwrap();
        assert_eq!(r.done, 1, "stream: {stream}: placed by the next round: {r:?}");
        assert!(b.core.take_jobs().is_empty(), "stream: {stream}: no job to fetch it again");
        assert_eq!((a.disk.read.load(Ordering::SeqCst), maker.asked.lock().unwrap().len()), asked, "stream: {stream}: nothing read from the maker again");
        assert_eq!(read_all(&b.disk.fs, "d/f").unwrap(), body, "stream: {stream}");
        assert_eq!(b.core.need_totals().unwrap().0, 0, "stream: {stream}");
    }
}

/// The failure: a job ends with its temp file gone (nothing of it to place: the next round notes it again), and the
/// placing round that should note it fails before its step (the disk went away for a moment) or leaves it for later; the
/// path is taken off the ones whose job ended all the same, so no placing round looks at it again and it waits for the
/// retry timer (minutes once backed off). It stays among them until a round takes its step.
#[test]
fn a_job_whose_temp_file_went_is_noted_again_by_a_later_placing_round_if_one_fails() {
    let key = Key::rw([9; 32]);
    let files = small(3, 1);
    let (a, mut b, jobs) = noted(&key, &files);
    let maker = Maker::of(&a, None);
    let name = |_: ShortId| "device".to_string();
    let gone = jobs[0].path().to_string();
    for job in jobs {
        b.core.job_ended(job.path(), JobEnd::Chunks(ChunksEnd::Gone));
    }
    b.disk.fs.rename(".seedwell", ".seedwell-away").unwrap();
    assert!(b.core.place(&maker, &name, 64 << 20).is_err(), "the folder is missing");
    b.disk.fs.rename(".seedwell-away", ".seedwell").unwrap();
    let r = b.core.place(&maker, &name, 64 << 20).unwrap();
    assert_eq!(r.waiting, 3, "each noted again: {r:?}");
    let again = b.core.take_jobs();
    assert!(again.iter().any(|j| j.path() == gone) && again.len() == 3);
    // Looked at once: the next placing round has nothing to do.
    assert_eq!(b.core.place(&maker, &name, 64 << 20).unwrap().waiting, 0);
}

/// The failure: every pull, placing ones too, looks up each download kept between rounds (the partial ones whose
/// device went away, the failures not said yet) to drop those whose path needs nothing any more: with thousands kept, a
/// placing pass per batch of downloads costs thousands of lookups. After placing rounds only the jobs noted are taken;
/// the full rounds, whose needs changed, still clear what is kept.
#[test]
fn taking_the_jobs_a_placing_round_noted_reads_no_download_kept() {
    let key = Key::rw([9; 32]);
    let files = small(500, 5);
    let (a, mut b, jobs) = noted(&key, &files);
    // Its device has none of it now: every job comes back with all its chunks still to come.
    for (p, _) in &files {
        a.disk.fs.remove_file(p).unwrap();
    }
    let maker = Maker::of(&a, None);
    for job in jobs {
        run(&mut b, &maker, job);
    }
    let before = work(&b).1;
    assert!(b.core.take_noted_jobs().is_empty());
    assert_eq!(work(&b).1 - before, 0, "no download kept looked up");
    let before = work(&b).1;
    b.core.take_jobs();
    assert!(work(&b).1 - before >= 500, "after a full round, each one");
}

/// The failure: every download that ever ran stays among the bytes here ([`seedwell_sync::lazy::Streams::keep_here`]),
/// those cut off before their first byte came (a listing's jobs, while its device answers busy) as well as those placed,
/// and each settling looks up every one in the store, holding the jobs' lock the running downloads report to: the cost
/// of a settling grows with the folder, and a big first sync slows as it goes (seen at a million files). What is kept is
/// what is here and not placed: of 200 files placed and 200 cut off with nothing here, none.
#[test]
fn settling_looks_at_no_download_placed_or_cut_off_with_nothing_here() {
    let key = Key::rw([9; 32]);
    let files = small(400, 4);
    let (a, mut b, jobs) = noted(&key, &files);
    let maker = Maker::of(&a, None);
    let streams = b.core.streams();
    let placed: std::collections::BTreeSet<&str> = files[..200].iter().map(|(p, _)| p.as_str()).collect();
    let (first, later): (Vec<_>, Vec<_>) = jobs.into_iter().partition(|j| placed.contains(j.path()));
    assert_eq!((first.len(), later.len()), (200, 200));
    for (p, end) in run_jobs(&*b.core.fs(), &maker, b.core.store(), first, &|| false, 64 << 20, &mut 0, &*streams) {
        b.core.job_ended(&p, end.unwrap());
    }
    let name = |_: ShortId| "device".to_string();
    assert_eq!(b.core.place(&maker, &name, 64 << 20).unwrap().done, 200);
    // Their device has none of the rest now: each comes back with all of it still to come.
    for (p, _) in &files[200..] {
        a.disk.fs.remove_file(p).unwrap();
    }
    let maker = Maker::of(&a, None);
    for (p, end) in run_jobs(&*b.core.fs(), &maker, b.core.store(), later, &|| false, 64 << 20, &mut 0, &*streams) {
        let end = end.unwrap();
        assert!(matches!(&end, JobEnd::Chunks(ChunksEnd::Fetched(c)) if !c.remaining.is_empty()), "{p}: cut off");
        b.core.job_ended(&p, end);
    }
    let visits = std::cell::Cell::new(0);
    let mut s = seedwell_sync::lazy::lock(&streams);
    s.keep_here(|_, _| {
        visits.set(visits.get() + 1);
        true
    });
    assert_eq!(visits.get(), 0, "no download placed or with nothing here looked at");
    assert_eq!(s.here_total(), 0);
}

/// The failure: a round's commit makes each directory it changed durable with a full flush of its own (macOS
/// `F_FULLFSYNC` on the directory, 15 ms on a USB SSD), so a pull of files spread over many directories costs a full
/// flush per directory (here, one per file). Each directory is synced without order and one full flush makes them all
/// durable before the records; every file is there after a crash right after the pull.
#[test]
fn a_round_over_many_directories_costs_a_few_full_flushes_not_one_each() {
    let key = Key::rw([9; 32]);
    let (mut a, mut b) = (dev_in(1, &key, false), dev_in(2, &key, false));
    b.core.set_fetch_apart(true);
    let n = 120;
    let files = small(n, n);
    for (p, body) in &files {
        a.disk.fs.create_dir(p.rsplit_once('/').unwrap().0).unwrap();
        write_all(&a.disk.fs, p, body).unwrap();
    }
    a.core.scan("").unwrap();
    send(&a, &mut b);
    b.disk.fs.snapshot();
    let (flushes, dirs) = (b.disk.fs.full_flushes(), b.disk.fs.unordered_dir_syncs());
    let r = pull(&mut b, &Maker::of(&a, None));
    assert!(r.failed.is_empty(), "{:?}", r.failed);
    let (flushes, dirs) = (b.disk.fs.full_flushes() - flushes, b.disk.fs.unordered_dir_syncs() - dirs);
    // The directories' round (one flush), the files' (one before the renames, one before the records).
    assert!(flushes <= 4, "{flushes} full flushes for {n} files in {n} directories");
    assert!(dirs >= n as u64, "each directory synced ({dirs})");
    b.disk.fs.restore();
    for (p, body) in &files {
        assert_eq!(&read_all(&b.disk.fs, p).unwrap(), body, "{p} after a crash");
    }
}

/// Every record `b` holds of `files` says what its disk holds: no record ahead of the disk.
fn records_match_disk(b: &Dev, files: &[(String, Vec<u8>)]) -> usize {
    let mut recorded = 0;
    for (p, body) in files {
        if let Some(l) = b.core.store().local(p).unwrap().filter(|l| !l.file.info.deleted) {
            assert_eq!(read_all(&b.disk.fs, p).ok().as_ref(), Some(body), "{p} is recorded, so it must be on the disk");
            assert_eq!(l.file.info.size, body.len() as u64);
            recorded += 1;
        }
    }
    recorded
}

/// The failure: a round commits its records after its directories were synced without order but before the full
/// flush that makes those syncs durable (or without one), and a crash then leaves records of files the disk no longer
/// has: the next scan reads each as the user's delete, which goes to every device. A crash at the commit's full flush
/// loses the round's renames and its records together, never a record without its file, and the next pull places the
/// files again; a crash right after the round loses neither.
#[test]
fn a_crash_before_the_commits_full_flush_loses_records_not_files() {
    let key = Key::rw([9; 32]);
    let files = small(30, 3);
    for crash_at in [Some(2), None] {
        let (a, mut b, jobs) = noted(&key, &files);
        let maker = Maker::of(&a, None);
        for job in jobs {
            run(&mut b, &maker, job);
        }
        let name = |_: ShortId| "device".to_string();
        match crash_at {
            // The first full flush is the one before the renames; the second, the commit's.
            Some(k) => {
                b.disk.crash_at_flush.store(k, Ordering::SeqCst);
                assert!(b.core.place(&maker, &name, 64 << 20).is_err(), "crashed at the commit's flush");
                assert_eq!(b.disk.crash_at_flush.load(Ordering::SeqCst), 0, "it got there");
                assert_eq!(records_match_disk(&b, &files), 0, "no record committed");
                pull(&mut b, &maker);
                assert_eq!(records_match_disk(&b, &files), files.len());
            }
            None => {
                assert_eq!(b.core.place(&maker, &name, 64 << 20).unwrap().done, files.len() as u64);
                b.disk.fs.restore();
                assert_eq!(records_match_disk(&b, &files), files.len(), "every record, and its file, after the crash");
            }
        }
    }
}

/// The failure: a round places files while their downloads' bytes still count as here, and the bytes needed (which the
/// app's counts now move with each round) no longer hold them: the time left (needed less here) counts them twice and
/// reads too little until the pull settles. What a round placed leaves both at once; what it did not place stays here.
#[test]
fn a_placing_round_takes_what_it_placed_off_the_bytes_here() {
    let key = Key::rw([9; 32]);
    let files = small(30, 3);
    let (a, mut b, jobs) = noted(&key, &files);
    let maker = Maker::of(&a, None);
    let streams = b.core.streams();
    let (first, later): (Vec<_>, Vec<_>) = jobs.into_iter().partition(|j| j.path() < files[20].0.as_str());
    let (n_first, n_later) = (first.len(), later.len());
    assert!(n_first > 0 && n_later > 0);
    for (p, end) in run_jobs(&*b.core.fs(), &maker, b.core.store(), first, &|| false, 64 << 20, &mut 0, &*streams) {
        b.core.job_ended(&p, end.unwrap());
    }
    let size = |p: &str| files.iter().find(|(q, _)| q == p).unwrap().1.len() as u64;
    let here = seedwell_sync::lazy::lock(&streams).here_total();
    let (_, needed) = b.core.store().need_totals().unwrap();
    let name = |_: ShortId| "device".to_string();
    let r = b.core.place(&maker, &name, 64 << 20).unwrap();
    assert_eq!(r.done as usize, n_first);
    let placed: u64 = files.iter().filter(|(p, _)| p.as_str() < files[20].0.as_str()).map(|(p, _)| size(p)).sum();
    assert_eq!(here, placed, "all of each finished download counted as here");
    assert_eq!(seedwell_sync::lazy::lock(&streams).here_total(), 0, "placed: here no more");
    assert_eq!(b.core.store().need_totals().unwrap().1, needed - placed, "and needed no more");
    for (p, end) in run_jobs(&*b.core.fs(), &maker, b.core.store(), later, &|| false, 64 << 20, &mut 0, &*streams) {
        b.core.job_ended(&p, end.unwrap());
    }
    assert_eq!(seedwell_sync::lazy::lock(&streams).here_total(), needed - placed, "the rest here, not placed yet");
    assert_eq!(b.core.place(&maker, &name, 64 << 20).unwrap().done as usize, n_later);
    assert_eq!(seedwell_sync::lazy::lock(&streams).here_total(), 0);
}

/// The failure: a `.seedwellignore` arrives with files it ignores here, and the round that fetches it apart notes its
/// job and goes on to place the others whose downloads finished: what the new patterns ignore is placed and recorded
/// before they apply (SPEC §7G.2: a pull takes the ignore file before anything else). The round ends while its job
/// brings it, the one after places it alone, and a placing round asked for meanwhile is a full one, which does the same.
#[test]
fn the_ignore_file_fetched_apart_is_placed_before_anything_it_may_ignore() {
    let key = Key::rw([9; 32]);
    let files = vec![("d/skip.log".to_string(), noise(2000, 5)), ("d/keep.txt".to_string(), noise(2000, 6))];
    let (mut a, mut b, jobs) = noted(&key, &files);
    b.core.follow_ignore_file(&[]).unwrap();
    {
        let maker = Maker::of(&a, None);
        for job in jobs {
            run(&mut b, &maker, job);
        }
    }
    write_all(&a.disk.fs, ".seedwellignore", b"*.log\n").unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    let maker = Maker::of(&a, None);
    let name = |_: ShortId| "device".to_string();
    for placing in [false, true] {
        let r = if placing { b.core.place(&maker, &name, 64 << 20) } else { b.core.pull(&maker, &name, 64 << 20) }.unwrap();
        assert_eq!(r.done, 0, "nothing placed while the ignore file comes (placing: {placing}): {r:?}");
        assert!(b.disk.fs.lstat("d/skip.log").unwrap().is_none() && b.disk.fs.lstat("d/keep.txt").unwrap().is_none());
    }
    for job in b.core.take_jobs() {
        assert_eq!(job.path(), ".seedwellignore");
        run(&mut b, &maker, job);
    }
    assert_eq!(b.core.place(&maker, &name, 64 << 20).unwrap().done, 1, "the ignore file alone");
    assert!(b.disk.fs.lstat("d/skip.log").unwrap().is_none());
    pull(&mut b, &maker);
    assert!(b.disk.fs.lstat("d/skip.log").unwrap().is_none(), "ignored here");
    assert_eq!(read_all(&b.disk.fs, "d/keep.txt").unwrap(), files[1].1);
}

/// The failure: the round waits for an ignore file no connected device can give (the one that changed it went away),
/// and nothing else of the folder is placed until that device is back. Once its job came back without it, the rest
/// goes on as a round that fetched it itself would (SPEC §7G.2).
#[test]
fn an_ignore_file_no_device_can_give_holds_nothing_up() {
    let key = Key::rw([9; 32]);
    let files = vec![("d/keep.txt".to_string(), noise(2000, 6))];
    let (mut a, mut b, jobs) = noted(&key, &files);
    b.core.follow_ignore_file(&[]).unwrap();
    {
        let maker = Maker::of(&a, None);
        for job in jobs {
            run(&mut b, &maker, job);
        }
    }
    write_all(&a.disk.fs, ".seedwellignore", b"*.log\n").unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    // Its only holder has it no more (as if it were away).
    a.disk.fs.remove_file(".seedwellignore").unwrap();
    let maker = Maker::of(&a, None);
    let name = |_: ShortId| "device".to_string();
    let r = b.core.pull(&maker, &name, 64 << 20).unwrap();
    assert_eq!(r.done, 0, "it may come: the rest waits ({r:?})");
    for job in b.core.take_jobs() {
        run(&mut b, &maker, job);
    }
    let r = b.core.pull(&maker, &name, 64 << 20).unwrap();
    assert_eq!(r.done, 1, "it did not come: the rest goes on ({r:?})");
    assert_eq!(read_all(&b.disk.fs, "d/keep.txt").unwrap(), files[0].1);
}

/// A device `b` with `doc.bin` of `a`'s, and `a`'s edit of it (one part changed) announced to `b`: its fetch builds on
/// `b`'s old version.
fn edited(key: &Key) -> (Dev, Dev, Vec<u8>, Vec<u8>) {
    let (mut a, mut b) = (dev_in(1, key, false), dev_in(2, key, false));
    b.core.set_fetch_apart(true);
    let old = noise(6_000_000, 51);
    write_all(&a.disk.fs, "doc.bin", &old).unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    assert!(pull(&mut b, &Maker::of(&a, None)).failed.is_empty());
    let mut new = old.clone();
    new[3_000_000..3_010_000].fill(7);
    write_all(&a.disk.fs, "doc.bin", &new).unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    (a, b, old, new)
}

/// The failure (the review's): the user saves the old version while it is cloned into the temp file (a full copy on
/// NTFS or ext4 takes long), so the clone holds part of the save; the old version's hashes are trusted for it, only
/// the changed chunks come from peers, and the file is placed with the save's bytes mixed in, recorded under the new
/// version's hashes. A clone whose source changed during the copy is never trusted: what is placed, at the path or as
/// a conflict copy, is the remote version or the save, each whole.
#[test]
fn a_save_during_the_clone_is_never_placed_mixed_with_the_new_version() {
    let key = Key::rw([9; 32]);
    let (a, mut b, _old, new) = edited(&key);
    let saved = noise(6_000_000, 52);
    let s2 = saved.clone();
    // During the copy: the user's save reaches both the file and the part of the copy read after it.
    *b.disk.on_copy.lock().unwrap() = Some(Box::new(move |fs: &MemFs, from: &str, to: &str| {
        write_all(fs, from, &s2).unwrap();
        // (Older than the new version, so it loses the conflict and the new version is placed over it.)
        fs.set_mtime(from, 1_000_000_000).unwrap();
        fs.open_rw(to).unwrap().write_at(1_000_000, &s2[1_000_000..2_000_000]).unwrap();
    }));
    // A round notes the job; the job clones (the save comes in during the copy) and fetches; a scan finds the save
    // before a round places the file (the user's version, a conflict with the new one); then the rounds go on.
    let name = |_: ShortId| "device".to_string();
    b.core.pull(&Maker::of(&a, None), &name, 64 << 20).unwrap();
    for j in b.core.take_jobs() {
        let path = j.path().to_string();
        let end = run_job(&*b.core.fs(), &Maker::of(&a, None), b.core.store(), j, &|| false, 64 << 20, &mut 0, &|| {}).unwrap();
        b.core.job_ended(&path, end);
    }
    b.core.scan("").unwrap();
    for _ in 0..3 {
        pull(&mut b, &Maker::of(&a, None));
        b.core.scan("").unwrap();
    }
    for f in files(&b) {
        let bytes = read_all(&b.disk.fs, &f).unwrap();
        assert!(bytes == new || bytes == saved, "{f}: neither the new version nor the save, whole");
    }
    assert!(files(&b).iter().any(|f| read_all(&b.disk.fs, f).unwrap() == saved), "the save is kept");
}

/// The failure: a round checks a temp file left over (a stop, a restart) chunk by chunk, every byte of it read with
/// the core held (tens of seconds for a big file), and again every round while no device has the rest. The round
/// reads nothing; the job checks it, and the file is placed from what was there and what came.
#[test]
fn a_temp_file_left_over_is_checked_by_the_job_not_the_round() {
    let key = Key::rw([9; 32]);
    let (mut a, mut b) = (dev_in(1, &key, false), dev_in(2, &key, false));
    b.core.set_fetch_apart(true);
    let film = noise(9_000_000, 53);
    write_all(&a.disk.fs, "film.bin", &film).unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    // Half of it in a temp file, as a stop leaves it.
    write_all(&b.disk.fs, &seedwell_sync::pull::temp_path("film.bin"), &film[..4_500_000]).unwrap();
    let before = b.disk.read.load(Ordering::SeqCst);
    let name = |_: ShortId| "device".to_string();
    let source = Maker::of(&a, None);
    for _ in 0..3 {
        b.core.pull(&source, &name, 64 << 20).unwrap();
    }
    assert_eq!(b.disk.read.load(Ordering::SeqCst), before, "the rounds read nothing of the temp file");
    let jobs = b.core.take_jobs();
    assert_eq!(jobs.len(), 1);
    for j in jobs {
        b.core.streams().lock().unwrap().cancelled(j.path());
    }
    let asked_before = a.disk.read.load(Ordering::SeqCst);
    assert!(pull(&mut b, &source).failed.is_empty());
    assert_eq!(read_all(&b.disk.fs, "film.bin").unwrap(), film);
    assert!(a.disk.read.load(Ordering::SeqCst) - asked_before < film.len() as u64, "what was in the temp file not fetched again");
}

/// The failures between a job and the round that places its file: another version is wanted by then (the job's file
/// placed for it), or the temp file was changed (its bytes placed unchecked). Another version is built anew; a changed
/// temp file is checked again chunk by chunk (by a job), and only its good chunks kept.
#[test]
fn a_job_for_an_old_version_or_a_changed_temp_file_is_never_placed_as_it_is() {
    let key = Key::rw([9; 32]);
    let name = |_: ShortId| "device".to_string();
    // Another version while the job runs.
    let (mut a, mut b) = (dev_in(1, &key, false), dev_in(2, &key, false));
    b.core.set_fetch_apart(true);
    write_all(&a.disk.fs, "f.bin", &noise(5_000_000, 54)).unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    b.core.pull(&Maker::of(&a, None), &name, 64 << 20).unwrap();
    let jobs = b.core.take_jobs();
    let v2 = noise(5_000_000, 55);
    write_all(&a.disk.fs, "f.bin", &v2).unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    let old_source = Maker::of(&a, None);
    for j in jobs {
        let path = j.path().to_string();
        // (Built from what the maker has now: the job's chunks are of the old version, so they do not come.)
        let end = run_job(&*b.core.fs(), &old_source, b.core.store(), j, &|| false, 64 << 20, &mut 0, &|| {}).unwrap();
        b.core.job_ended(&path, end);
    }
    assert!(pull(&mut b, &Maker::of(&a, None)).failed.is_empty());
    assert_eq!(read_all(&b.disk.fs, "f.bin").unwrap(), v2, "the version wanted now");
    // A temp file changed after its job.
    let (mut a, mut b) = (dev_in(1, &key, false), dev_in(2, &key, false));
    b.core.set_fetch_apart(true);
    let film = noise(5_000_000, 56);
    write_all(&a.disk.fs, "f.bin", &film).unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    b.core.pull(&Maker::of(&a, None), &name, 64 << 20).unwrap();
    for j in b.core.take_jobs() {
        let path = j.path().to_string();
        let end = run_job(&*b.core.fs(), &Maker::of(&a, None), b.core.store(), j, &|| false, 64 << 20, &mut 0, &|| {}).unwrap();
        b.core.job_ended(&path, end);
    }
    b.disk.fs.open_rw(&seedwell_sync::pull::temp_path("f.bin")).unwrap().write_at(2_000_000, &[0; 100]).unwrap();
    assert!(pull(&mut b, &Maker::of(&a, None)).failed.is_empty());
    assert_eq!(read_all(&b.disk.fs, "f.bin").unwrap(), film, "the changed part fetched again");
}

/// The failure: a job's failure is kept by path alone, so the next round fails another version wanted there by then
/// for it (a version that never failed). It fails only the version it was of.
#[test]
fn a_failed_job_fails_only_its_own_version() {
    let key = Key::rw([9; 32]);
    let name = |_: ShortId| "device".to_string();
    let (mut a, mut b) = (dev_in(1, &key, false), dev_in(2, &key, false));
    b.core.set_fetch_apart(true);
    write_all(&a.disk.fs, "f.bin", &noise(5_000_000, 57)).unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    b.core.pull(&Maker::of(&a, None), &name, 64 << 20).unwrap();
    let jobs = b.core.take_jobs();
    for j in jobs {
        let path = j.path().to_string();
        b.core.job_ended(&path, seedwell_sync::lazy::JobEnd::Chunks(seedwell_sync::lazy::ChunksEnd::Failed("a device sent nonsense".into())));
    }
    let v2 = noise(5_000_000, 58);
    write_all(&a.disk.fs, "f.bin", &v2).unwrap();
    a.core.scan("").unwrap();
    send(&a, &mut b);
    let r = pull(&mut b, &Maker::of(&a, None));
    assert!(r.failed.is_empty(), "not the old version's failure: {:?}", r.failed);
    assert_eq!(read_all(&b.disk.fs, "f.bin").unwrap(), v2);
}


/// While the folder is Read only (SPEC §7G.1) members pass the owner's versions on, but an unhashed one (no chunk hash
/// signed yet, §7G.11) is asked of its maker, the owner, alone: never of a member that holds or claims it, whose bytes
/// nothing could check. Fails when a device asks anyone but the owner for an unhashed owner's version, or takes its
/// bytes by chunk from anyone.
#[test]
fn under_read_only_an_unhashed_owners_version_is_asked_of_the_owner_alone() {
    /// Every device but the owner: notes whom each stream is asked of, and answers nothing.
    struct Others {
        asked: Mutex<Vec<ShortId>>,
        fetched: AtomicU64,
    }
    impl ChunkSource for Others {
        fn stream(&self, ask: &StreamAsk) -> Result<StreamGot, StreamFail> {
            self.asked.lock().unwrap().push(ask.maker);
            Err(StreamFail::Unavailable)
        }
        fn fetch(&self, reqs: &[ChunkRequest]) -> Vec<Result<Vec<u8>, FetchError>> {
            self.fetched.fetch_add(reqs.len() as u64, Ordering::SeqCst);
            reqs.iter().map(|r| Ok(vec![b'x'; r.len as usize])).collect()
        }
    }
    let key = Key::rw([9; 32]);
    let owners = [*DeviceKey::from_seed(&[1; 32]).public_key()];
    let mut a = dev(1, &key);
    let mut c = dev_in(3, &key, false);
    for d in [&mut a, &mut c] {
        d.core.set_read_only(Some(&owners[..])).unwrap();
    }
    let film = noise(300_000, 7);
    write_all(&a.disk.fs, "film.mkv", &film).unwrap();
    a.core.scan("").unwrap();
    assert!(a.core.store().local("film.mkv").unwrap().unwrap().file.info.is_unhashed());
    send(&a, &mut c);
    let others = Others { asked: Mutex::new(Vec::new()), fetched: AtomicU64::new(0) };
    pull(&mut c, &others);
    let asked = others.asked.lock().unwrap().clone();
    assert!(!asked.is_empty() && asked.iter().all(|m| *m == a.core.me()), "asked of another device: {asked:?}");
    assert_eq!(others.fetched.load(Ordering::SeqCst), 0, "an unhashed version's bytes taken by chunk");
    assert!(read_all(&c.disk.fs, "film.mkv").is_err(), "placed without its maker");
    pull(&mut c, &Maker::of(&a, None));
    assert_eq!(read_all(&c.disk.fs, "film.mkv").unwrap(), film);
}

/// The failure: a download that fails mid-file counted as placed. Its bytes left the bytes here and were also taken off
/// the bytes needed in force ([`seedwell_sync::lazy::Streams::left_since`]), so the next try, reporting what its kept
/// temp file holds, had them taken off twice: the time left fell to nothing with half the file to come. A failure that
/// keeps the temp file, one whose temp file is gone and a stream that failed each leave the bytes left at the file less
/// what its temp file holds now, never less; placed, the file is taken off once.
#[test]
fn a_download_that_fails_mid_file_is_never_taken_off_twice() {
    use seedwell_sync::lazy::Streams;
    use seedwell_sync_proto::model::Version;
    const MIB: u64 = 1 << 20;
    let (p, v, size) = ("film.bin", Version::default(), 8 * MIB);
    let mut s = Streams::default();
    let era = s.need_taken();
    let left = |s: &Streams| size.saturating_sub(s.here_total() + s.left_since(era));
    s.here(p, &v, 4 * MIB);
    assert_eq!(left(&s), 4 * MIB);
    // A device sent a wrong chunk: the temp file keeps its 4 MiB, which the next try reports again.
    s.job_ended(p, JobEnd::Chunks(ChunksEnd::Failed("a wrong chunk".into())), 0);
    assert_eq!(left(&s), size, "nothing counted until the next try says what is here");
    s.here(p, &v, 4 * MIB);
    assert_eq!(left(&s), 4 * MIB, "the kept bytes taken off once");
    s.here(p, &v, 6 * MIB);
    assert_eq!(left(&s), 2 * MIB);
    // Its temp file gone: all of it comes again.
    s.job_ended(p, JobEnd::Chunks(ChunksEnd::Gone), 0);
    assert_eq!(left(&s), size);
    // A stream that failed keeps nothing.
    s.here(p, &v, MIB);
    s.job_ended(p, JobEnd::Stream(StreamEnd::Failed("it changed on its maker".into())), 0);
    assert_eq!(left(&s), size);
    // Placed (no longer wanted, as a settling finds): taken off once, until newer bytes needed are shown.
    s.here(p, &v, size);
    s.keep_here(|_, _| false);
    assert_eq!(left(&s), 0);
}
