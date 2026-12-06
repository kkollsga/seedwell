//! One synced folder: the index, the scanner, the puller and the rules for what peers send, together.
//!
//! [`FolderCore`] is what the driver (and the simulator) talk to. It owns no threads and no sockets:
//! every method does its work and returns. The driver serialises calls per folder.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;

use seedwell_sync_proto::device::DeviceKey;
use seedwell_sync_proto::ids::{DeviceId, FolderId, ShortId};
use seedwell_sync_proto::keys::Access;
use seedwell_sync_proto::model::{FileInfo, FileKind, IndexEntry, STATE_DIR, SignedFile, validate_path};
use seedwell_sync_proto::msg::HeldFile;
use seedwell_sync_proto::sign::{BadWriter, Writer, WriterTable, sign_file};

use crate::archive::{self, Archived, Retention};
use crate::clock::Clock;
use crate::fs::Fs;
use crate::ignore::Ignore;
use crate::index::{Batch, IndexStore, LocalRecord, NeedRecord, Op, PeerState};
use crate::ondemand::{self, ChangePage, Deleted, Evicted, Item, Items, Page};
use crate::pull::{ChunkSource, PullReport, Puller, Unsupported};
use crate::scan::{ScanError, ScanJob, ScanReport, Scanner, Signer};

/// The stamp of a file renamed as recorded: the new one (a rename changes its ctime) when its size, time and inode are
/// still the record's (`old`); `None` otherwise, so the scanner reads it again (a write between the check and the
/// rename is never taken for the recorded content).
fn restamped(old: Option<crate::index::Stamp>, m: &crate::fs::Meta) -> Option<crate::index::Stamp> {
    old.filter(|o| o.size == m.size && o.mtime_ns == m.mtime_ns && o.inode == m.inode)
        .map(|_| crate::index::Stamp { size: m.size, mtime_ns: m.mtime_ns, ctime_ns: m.ctime_ns, inode: m.inode })
}

/// The folder's `.seedwellignore` as the core follows it ([`FolderCore::follow_ignore_file`]).
struct IgnoreFile {
    /// This device's own patterns, after the file's.
    local: String,
    /// The file's stamp when it was last read (`Some(None)`: there was none); `None` before the first read.
    read: Option<Option<crate::index::Stamp>>,
}

/// A digest of records' paths and versions, added in the index's order (the same on every device).
#[derive(Default)]
struct Seen(sha2::Sha256);

impl Seen {
    fn add(&mut self, r: &LocalRecord) {
        use sha2::Digest;
        let i = &r.file.info;
        self.0.update((i.path.len() as u64).to_le_bytes());
        self.0.update(i.path.as_bytes());
        self.0.update((i.version.counters().len() as u64).to_le_bytes());
        for c in i.version.counters() {
            self.0.update(c.id.0.to_le_bytes());
            self.0.update(c.value.to_le_bytes());
        }
    }

    fn finish(self) -> [u8; 32] {
        use sha2::Digest;
        self.0.finalize().into()
    }
}

/// What a rename reports when no device that has the files is connected to do it.
pub const RENAME_NEEDS_HOLDER: &str = "Renaming needs a device that has these files to be connected";

/// How many sequences of retired file ids an on-demand folder keeps for its host's feed.
pub const FEED_KEPT: u64 = 1_000_000;

/// Signs this device's versions for one folder.
pub struct DeviceSigner {
    key: Arc<DeviceKey>,
    folder: FolderId,
}

impl DeviceSigner {
    /// A signer with this device key for this folder.
    pub fn new(key: Arc<DeviceKey>, folder: FolderId) -> Self {
        DeviceSigner { key, folder }
    }
}

impl Signer for DeviceSigner {
    fn sign(&self, info: FileInfo) -> SignedFile {
        sign_file(&self.key, &self.folder, info)
    }
}

/// How a folder behaves on this device.
pub struct FolderConfig {
    /// This device's id.
    pub me: DeviceId,
    /// The folder's signing public key (identifies it).
    pub folder_pk: [u8; 32],
    /// What this device may do (from its role; changed with [`FolderCore::set_membership`]).
    pub access: Access,
    /// The folder is case-insensitive (default APFS): refuse names that clash by case only.
    pub case_insensitive: bool,
    /// Names compare byte for byte on this filesystem (Linux): names not in NFC are not synced.
    pub byte_exact_names: bool,
    /// The disk keeps the executable bit ([`crate::path::probe_exec_bits`]). Off (exFAT, FAT, NTFS, many network
    /// shares, which report every file executable or none): a file keeps the bit of the version this device has,
    /// and a change of it is never read from the disk or written to it.
    pub exec_bits: bool,
    /// Archive replaced and deleted versions.
    pub archive: bool,
    /// On demand (SPEC §7G.11): the root is this device's content cache, every file is known but only the ones asked
    /// for, kept here (pinned) or changed here have their content, and the host (File Provider, Cloud Files) shows the
    /// tree and reports the user's changes ([`FolderCore::host_delete`] and the others).
    pub on_demand: bool,
}

/// Why a peer's index was refused. The peer is misbehaving or out of date; the driver closes the
/// connection with this reason.
#[derive(Debug)]
pub enum RemoteError {
    /// An entry is not signed by a writer of this folder.
    BadSignature(String),
    /// A writer could not be recorded.
    BadWriter(BadWriter),
    /// The index could not be stored.
    Io(io::Error),
}

impl From<io::Error> for RemoteError {
    fn from(e: io::Error) -> Self {
        RemoteError::Io(e)
    }
}

impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RemoteError::BadSignature(p) => write!(f, "{p}: not signed by a writer of this folder"),
            RemoteError::BadWriter(e) => write!(f, "writer refused: {e}"),
            RemoteError::Io(e) => write!(f, "index: {e}"),
        }
    }
}

/// An index batch from a peer, as it came off the wire.
pub struct RemoteIndex {
    /// The peer's index id.
    pub index_id: u64,
    /// Part of a full send (everything it has), not changes since what we hold.
    pub full: bool,
    /// The last batch of a full send.
    pub done: bool,
    /// The entries.
    pub entries: Vec<IndexEntry>,
}

/// One folder on this device.
pub struct FolderCore {
    cfg: FolderConfig,
    me: ShortId,
    store: Box<dyn IndexStore>,
    fs: Arc<dyn Fs>,
    writers: WriterTable,
    device_key: Option<Arc<DeviceKey>>,
    signer: Option<DeviceSigner>,
    clock: Arc<dyn Clock>,
    new_file_id: Arc<dyn Fn() -> [u8; 16] + Send + Sync>,
    /// What this device does not sync, as it is now (shared with the driver, which reads the index without the core).
    ignore: crate::ignore::Current,
    /// The folder's `.seedwellignore` is followed ([`Self::follow_ignore_file`]): the local-only patterns, and the
    /// file as it was when last read.
    ignore_file: Option<IgnoreFile>,
    /// The patterns changed since [`Self::take_ignore_changed`] was last asked.
    ignore_changed: bool,
    /// Live files of ours that are ignored now, and their bytes (left out of [`Self::local_totals`]).
    ignored_totals: (u64, u64),
    /// Peers whose full send is in progress, with the index id it is of (their old entries were
    /// dropped at its start).
    receiving_full: BTreeMap<ShortId, u64>,
    /// Needed paths this system cannot make at the version they were tried at (see
    /// [`Puller::unsupported`]); kept until the folder restarts, [`Self::retry_unsupported`], or a scan of something there.
    unsupported: BTreeMap<String, Unsupported>,
    /// Unsupported steps a scan let go of ([`Self::take_retry_due`]): the next pull tries them again, and until it has,
    /// they still count as unsupported (not needed, not waited for).
    retrying: BTreeMap<String, Unsupported>,
    /// A scan found something where an unsupported path is: [`Self::take_retry_due`].
    retry_due: bool,
    /// Joining with write access, not admitted yet (see [`FolderCore::set_awaiting_write`]).
    awaiting_write: bool,
    /// A full folder on demand for the devices that do not hold its files ([`FolderCore::set_list_first`]).
    list_first: bool,
    /// What the pull rounds want fetched with the core let go, and how far it came ([`crate::lazy::Streams`]): shared
    /// with whoever runs the jobs, who hands their ends back without the core ([`Self::streams`]).
    streams: Arc<std::sync::Mutex<crate::lazy::Streams>>,
    /// Peers' chunks are fetched with the core let go ([`Self::set_fetch_apart`]).
    fetch_apart: bool,
    /// Ends a pull round early ([`Self::set_round_end`]).
    round_end: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// On demand: the folders (and files) kept on this device, `""` for all of it.
    pins: BTreeSet<String>,
    /// On demand: item identifiers, read from the records when first asked for.
    items: Option<Items>,
    /// On demand: the online-only files by content, for the puller.
    online_only: std::cell::RefCell<crate::pull::OnlineOnly>,
    /// The last of our sequences [`Self::follow_availability`] has looked at.
    avail_seq: u64,
    /// Devices whose index is stored here but that are no members any more ([`Self::set_members`]): their entries
    /// still decide which version is current, but they are no source or holder of anything.
    not_members: BTreeSet<ShortId>,
    /// On demand: this device's deletes through the host a moment ago (SPEC §7G.11, *Save by replace*).
    replacing: ondemand::Replacing,
    /// Paths scans found gone and did not record, not decided over yet ([`Self::settle_deletes`]).
    gone: BTreeSet<String>,
    /// The scopes of the scans that found them (a held path in one of them that is not found gone again is back).
    scanned: Vec<String>,
    /// The deletes held for the user (SPEC §7G.2, *Mass deletes*): records that say the path is here, and nothing is
    /// there. Found again by the scans after a restart (the state is in the index, [`IndexStore::delete_guard`]).
    held: BTreeSet<String>,
    /// `held` is every path held: the hold began here, or a whole scan was decided over since this core opened (until
    /// then, after a restart, the paths are found again and the count the index keeps stands).
    held_known: bool,
    /// The new files this device's own scans recorded since the last decision ([`crate::scan::ScanReport::arrived`]):
    /// where a file gone in the same pass went by a rename ([`Self::moved`]).
    arrived: Vec<crate::scan::Arrival>,
}

impl FolderCore {
    /// Opens a folder. `device_key` signs this device's versions while its access is Write; it is then in the
    /// writer table too. The driver keeps the table and the access in line with the folder's membership
    /// ([`FolderCore::set_membership`]).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: FolderConfig,
        store: Box<dyn IndexStore>,
        fs: Arc<dyn Fs>,
        device_key: Option<Arc<DeviceKey>>,
        clock: Arc<dyn Clock>,
        new_file_id: Arc<dyn Fn() -> [u8; 16] + Send + Sync>,
        ignore: Ignore,
    ) -> Result<Self, RemoteError> {
        let mut writers = WriterTable::new(cfg.folder_pk);
        for (_, w) in store.writers()? {
            writers.insert(w).map_err(RemoteError::BadWriter)?;
        }
        let me = cfg.me.short();
        let mut store = store;
        // Every folder feeds a host: the Mac's hub shows full folders too (SPEC §7G.11).
        store.set_feeds_host(true);
        let ignore = Arc::new(ignore);
        store.set_ignore(Some(ignore.clone()));
        let mut core = FolderCore {
            signer: None,
            device_key,
            cfg,
            me,
            store,
            fs,
            writers,
            clock,
            new_file_id,
            ignore: crate::ignore::Current::new(ignore.clone()),
            ignore_file: None,
            ignore_changed: false,
            ignored_totals: (0, 0),
            receiving_full: BTreeMap::new(),
            unsupported: BTreeMap::new(),
            retrying: BTreeMap::new(),
            retry_due: false,
            awaiting_write: false,
            list_first: false,
            streams: Default::default(),
            fetch_apart: false,
            round_end: None,
            pins: BTreeSet::new(),
            items: None,
            online_only: Default::default(),
            avail_seq: 0,
            not_members: BTreeSet::new(),
            replacing: ondemand::Replacing::default(),
            gone: BTreeSet::new(),
            scanned: Vec::new(),
            held: BTreeSet::new(),
            held_known: false,
            arrived: Vec::new(),
        };
        if core.cfg.access == Access::Write
            && let Some(key) = core.device_key.clone()
        {
            let mut keys: Vec<[u8; 32]> = core.writers.iter().map(|w| w.device_pk).collect();
            keys.push(*key.public_key());
            core.set_membership(&keys, Access::Write)?;
        }
        // The stored needs were worked out with other patterns (they changed while the folder was closed, or the index
        // is from before needs left ignored paths out): what the change touches is worked out again.
        let applied = core.store.ignore_applied()?;
        if applied.as_deref() != Some(ignore.identity().as_str()) {
            core.reconcile_ignore(&Ignore::from_identity(applied.as_deref().unwrap_or("")), &ignore)?;
        } else {
            core.count_ignored()?;
        }
        // An on-demand folder knows which of its items no device can give before any batch is applied (its host
        // lists them from the start).
        if core.cfg.on_demand {
            core.availability_from_scratch(true)?;
        }
        Ok(core)
    }

    /// This device's short id.
    pub fn me(&self) -> ShortId {
        self.me
    }

    /// The folder's id.
    pub fn folder_id(&self) -> FolderId {
        self.writers.folder_id()
    }

    /// The index (read access for status and announcements).
    pub fn store(&self) -> &dyn IndexStore {
        &*self.store
    }

    /// What this device may do.
    pub fn access(&self) -> Access {
        self.cfg.access
    }

    /// *Read only* (SPEC §7G.1): `Some(owners)` while the folder's owners' setting is on. Then another device's version
    /// counts only when an owner made it (its signature, whoever relays it) or an owner's device announces it; the rest
    /// stay stored and count again once it is off. Every path's need is worked out again when it changes. (Whether this
    /// device signs is its access: [`Self::set_membership`].) True when it changed.
    pub fn set_read_only(&mut self, owners: Option<&[[u8; 32]]>) -> io::Result<bool> {
        let owners = owners.map(|o| Arc::new(o.iter().map(|pk| DeviceId::of_public_key(pk).short()).collect::<BTreeSet<ShortId>>()));
        if self.store.owners_only() == owners {
            return Ok(false);
        }
        self.store.set_owners_only(owners);
        let mut paths = BTreeSet::new();
        let mut after: Option<String> = None;
        loop {
            let page = self.store.local_paths("", after.as_deref(), 1000)?;
            let Some(last) = page.last().cloned() else { break };
            paths.extend(page);
            after = Some(last);
        }
        for peer in self.store.peer_ids()? {
            let mut after: Option<String> = None;
            loop {
                let page = self.store.remote_paths(peer, after.as_deref(), 1000)?;
                let Some(last) = page.last().cloned() else { break };
                paths.extend(page);
                after = Some(last);
            }
        }
        let paths: Vec<String> = paths.into_iter().collect();
        for chunk in paths.chunks(1000) {
            let mut batch = Batch::new(&*self.store, self.me)?;
            for p in chunk {
                batch.touch(p);
            }
            let ops = batch.finish()?;
            self.store.apply(ops)?;
        }
        self.follow_availability(&paths)?;
        Ok(true)
    }

    /// Replaces the ignore patterns (the `.seedwellignore` file changed). Paths that are no longer ignored are picked
    /// up by the next scan ([`Self::take_ignore_changed`] says one is due).
    pub fn set_ignore(&mut self, ignore: Ignore) -> io::Result<()> {
        let old = self.ignore.get();
        if ignore.identity() == old.identity() {
            return Ok(());
        }
        let new = Arc::new(ignore);
        self.ignore.set(new.clone());
        self.store.set_ignore(Some(new.clone()));
        self.ignore_changed = true;
        self.reconcile_ignore(&old, &new)
    }

    /// The patterns changed from `old` to `new`: every path the index knows (ours or announced) whose verdict changed
    /// has its need worked out again: ignored now, it needs nothing; ignored no longer, it may need something again.
    /// Our own records there are announced again (SPEC §7G.2, *newly ignored*, as Syncthing): ignored now, as invalid
    /// (this device has the path but does not sync it, so no device fetches it from here or waits for it); ignored no
    /// longer, as before. Nothing on disk changes. A delete of ours stays announced as it was.
    fn reconcile_ignore(&mut self, old: &Ignore, new: &Ignore) -> io::Result<()> {
        if old.identity() != new.identity() {
            let changed = |p: &str| [false, true].into_iter().any(|dir| old.is_ignored(p, dir) != new.is_ignored(p, dir));
            let mut paths = BTreeSet::new();
            let mut after: Option<String> = None;
            loop {
                let page = self.store.local_paths("", after.as_deref(), 1000)?;
                let Some(last) = page.last().cloned() else { break };
                paths.extend(page.into_iter().filter(|p| changed(p)));
                after = Some(last);
            }
            for peer in self.store.peer_ids()? {
                let mut after: Option<String> = None;
                loop {
                    let page = self.store.remote_paths(peer, after.as_deref(), 1000)?;
                    let Some(last) = page.last().cloned() else { break };
                    paths.extend(page.into_iter().filter(|p| changed(p)));
                    after = Some(last);
                }
            }
            let paths: Vec<String> = paths.into_iter().collect();
            for chunk in paths.chunks(1000) {
                let mut batch = Batch::new(&*self.store, self.me)?;
                for p in chunk {
                    let flipped = batch.local(p)?.filter(|r| {
                        let dir = r.file.info.kind == FileKind::Dir;
                        !r.file.info.deleted && old.is_ignored(p, dir) != new.is_ignored(p, dir)
                    });
                    match flipped {
                        // A new sequence: announced again, with the verdict it has now (`announce_since`).
                        Some(r) => batch.put_local(r),
                        None => batch.touch(p),
                    }
                }
                let ops = batch.finish()?;
                self.store.apply(ops)?;
            }
            self.follow_availability(&paths)?;
        }
        self.store.apply(vec![Op::IgnoreApplied(new.identity())])?;
        self.count_ignored()
    }

    /// Works out [`Self::ignored_totals`]: the live files of ours that are ignored now. They stay as they are while they
    /// are ignored (no scan or pull touches them), so this is done when the patterns change, at open and after every
    /// full scan.
    fn count_ignored(&mut self) -> io::Result<()> {
        let ignore = self.ignore.get();
        let mut totals = (0, 0);
        // (The defaults count too: an earlier build may have indexed what a later list of them ignores.)
        let mut after: Option<String> = None;
        loop {
            let page = self.store.local_paths("", after.as_deref(), 1000)?;
            let Some(last) = page.last().cloned() else { break };
            for p in page.iter().filter(|p| ignore.is_ignored(p, false) || ignore.is_ignored(p, true)) {
                if let Some(r) = self.store.local(p)?
                    && ignore.is_ignored(p, r.file.info.kind == FileKind::Dir)
                    && let Some(size) = crate::index::counted(&r)
                {
                    totals = (totals.0 + 1, totals.1 + size);
                }
            }
            after = Some(last);
        }
        self.ignored_totals = totals;
        Ok(())
    }

    /// The ignore patterns as they are now, kept up to date by the core (for reads of the index without it).
    pub fn ignore(&self) -> crate::ignore::Current {
        self.ignore.clone()
    }

    /// The patterns come from the folder's `.seedwellignore` (SPEC §7G.2), then `local` (this device's own): the file
    /// is read now, and again whenever it changed, before every scan step and after every pull round. So a rules file
    /// that arrives or changes while the folder runs applies to the next path scanned, whatever finds it (a full scan,
    /// a watcher event, a directory made later), and to what the next pull round fetches.
    pub fn follow_ignore_file(&mut self, local: &[String]) -> io::Result<()> {
        self.ignore_file = Some(IgnoreFile { local: local.join("\n"), read: None });
        self.refresh_ignore()
    }

    /// This device's own patterns changed (the folder's settings): they apply at once, as a changed `.seedwellignore`
    /// does (after the file's, when it is followed). [`Self::take_ignore_changed`] then says a full scan is due.
    pub fn set_local_ignore(&mut self, local: &[String]) -> io::Result<()> {
        match self.ignore_file.as_mut() {
            Some(f) => {
                f.local = local.join("\n");
                // Read the file again too: the patterns are made from both.
                f.read = None;
                self.refresh_ignore()
            }
            None => self.set_ignore(Ignore::parse_all(&[&local.join("\n")]).0),
        }
    }

    /// Reads the `.seedwellignore` again if it changed since it was last read ([`Self::follow_ignore_file`]).
    fn refresh_ignore(&mut self) -> io::Result<()> {
        let Some(file) = &self.ignore_file else { return Ok(()) };
        let meta = match self.fs.lstat(crate::ignore::FILE) {
            Ok(m) => m.filter(|m| m.kind == FileKind::File),
            // Not readable now (the disk went away): the patterns stay as they are.
            Err(_) => return Ok(()),
        };
        let stamp = meta.as_ref().map(|m| crate::index::Stamp { size: m.size, mtime_ns: m.mtime_ns, ctime_ns: m.ctime_ns, inode: m.inode });
        if file.read == Some(stamp) {
            return Ok(());
        }
        let text = match meta {
            Some(_) => match crate::fs::read_all(&*self.fs, crate::ignore::FILE) {
                Ok(b) => String::from_utf8(b).unwrap_or_default(),
                // Gone or not readable between the two calls: tried again next time.
                Err(_) => return Ok(()),
            },
            None => String::new(),
        };
        let local = file.local.clone();
        if let Some(f) = self.ignore_file.as_mut() {
            f.read = Some(stamp);
        }
        self.set_ignore(Ignore::parse_all(&[&text, &local]).0)
    }

    /// Whether the ignore patterns changed since this was last asked: a full scan is then due (paths no longer ignored
    /// were never scanned).
    pub fn take_ignore_changed(&mut self) -> bool {
        std::mem::take(&mut self.ignore_changed)
    }

    /// Scans `scope` (`""` = everything).
    pub fn scan(&mut self, scope: &str) -> Result<ScanReport, ScanError> {
        self.scan_with(scope, false)
    }

    /// One step of a scan in steps ([`ScanJob`]): true when it is done. Between steps the caller may let go of the core
    /// (and hash [`ScanJob::take_to_hash`] with [`Self::fs`] meanwhile).
    ///
    /// What the scan finds gone is not recorded: once it is done, it waits with what other scans found for the folder
    /// to decide over them all ([`Self::settle_deletes`], which the driver calls when the scans of a pass are done).
    /// A scan that does not finish (stopped, or the folder went missing) leaves nothing to decide: the next one finds
    /// it again.
    pub fn scan_step(&mut self, job: &mut ScanJob) -> Result<bool, ScanError> {
        self.refresh_ignore()?;
        let done = self.with_scanner(false, |s, store| s.step(store, job))?;
        if done {
            self.gone.extend(job.take_gone());
            self.arrived.extend(job.take_arrived());
            self.scanned.push(job.scope().to_string());
            self.scanned(job.scope())?;
        }
        Ok(done)
    }

    /// A scan of `scope` is done: what the folder works out from the whole index, and the unsupported steps there are
    /// tried again (someone may have removed what kept a directory another device deleted).
    fn scanned(&mut self, scope: &str) -> io::Result<()> {
        if scope.is_empty() {
            self.count_ignored()?;
        }
        let (retry, keep) = std::mem::take(&mut self.unsupported)
            .into_iter()
            .partition(|(p, _)| crate::index::under(p, scope) || crate::index::under(scope, p));
        self.unsupported = keep;
        let retry: BTreeMap<String, Unsupported> = retry;
        self.retry_due |= !retry.is_empty();
        self.retrying.extend(retry);
        Ok(())
    }

    /// Whether a scan let go of unsupported steps since this was last asked: a pull is due to try them again.
    pub fn take_retry_due(&mut self) -> bool {
        std::mem::take(&mut self.retry_due)
    }

    /// The folder on disk, for work done off the core (hashing a scan's big files).
    pub fn fs(&self) -> Arc<dyn Fs> {
        self.fs.clone()
    }

    fn scan_with(&mut self, scope: &str, host_write: bool) -> Result<ScanReport, ScanError> {
        self.scan_reusing(scope, host_write, None, true, Vec::new())
    }

    /// Scans `scope` for a host's change in a full folder (the Mac's hub: the name before a write, both names before a
    /// rename): what is there is recorded at once, so the change sees its own target as it is, but what is found gone
    /// is only collected. The folder's loop decides over it with the rest of its pass ([`Self::settle_deletes`]), so a
    /// host's write in the middle of a big delete at the place (the Finder writes as it moves things to the Trash)
    /// never lets the first part of that delete out on its own.
    pub fn scan_deferred(&mut self, scope: &str) -> Result<ScanReport, ScanError> {
        self.scan_reusing(scope, false, None, false, Vec::new())
    }

    /// [`Self::scan_with`]; `reuse`: the file id the first new record gets (a host's new item that takes the place of
    /// one it deleted a moment ago, [`Self::replaced_at`]).
    ///
    /// With `settle`, what it finds gone is decided over at once, with whatever earlier scans left
    /// ([`Self::settle_deletes`]): the report counts the deletes recorded in `deleted`, those held for the user in
    /// `gone`. Without, it waits for the folder's next decision ([`Self::scan_deferred`]). `pre`: files read off the
    /// folder's lock already ([`ScanJob::with_hashed`]).
    fn scan_reusing(&mut self, scope: &str, host_write: bool, reuse: Option<[u8; 16]>, settle: bool, pre: Vec<crate::scan::Hashed>) -> Result<ScanReport, ScanError> {
        self.refresh_ignore()?;
        let mut job = self.with_scanner_reusing(host_write, reuse, |s, store| s.scan_prepared(store, ScanJob::with_hashed(scope, pre)))?;
        self.gone.extend(job.take_gone());
        self.arrived.extend(job.take_arrived());
        self.scanned.push(scope.to_string());
        self.scanned(scope)?;
        if !settle {
            return Ok(job.into_report());
        }
        let settled = self.settle_deletes()?;
        let mut report = job.into_report();
        report.deleted += settled.recorded;
        report.gone = if settled.holding.is_some() { report.gone } else { 0 };
        Ok(report)
    }

    /// Decides over the deletes the scans found since the last call (SPEC §7G.2, *Mass deletes*; [`crate::guard`]):
    /// - an answer a restart cut off is carried out first, over the paths it was given for (and no others);
    /// - a file gone that this device's own scans found under a new name in the same pass, with the same content, was
    ///   renamed or moved: its old name is recorded deleted at once and never counts;
    /// - while deletes are held for the user, the others join them (and a held path that a scan since found back on
    ///   disk, or whose record changed, is no longer held; none left, the hold ends);
    /// - else, when the files among them and those this device recorded deleted in the last [`crate::guard::WINDOW_S`]
    ///   are more than [`crate::guard::SHARE_PERCENT`] of the folder's files when that window began (and at least
    ///   [`crate::guard::MIN_FILES`]), they are held: nothing is recorded or announced, the hold is kept in the index,
    ///   and [`Settled::began`](crate::guard::Settled::began) says so once;
    /// - else they are recorded as deletes, and counted in the window.
    ///
    /// The driver calls it once the scans of a pass are done, so the deletes of one pass (the watcher sends removes
    /// together) count together however many scans they took; the window catches a slow delete's later passes.
    pub fn settle_deletes(&mut self) -> Result<crate::guard::Settled, ScanError> {
        use crate::guard::{Hold, Settled, Window};
        let mut gone = std::mem::take(&mut self.gone);
        let scopes = std::mem::take(&mut self.scanned);
        let arrived = std::mem::take(&mut self.arrived);
        let mut st = self.store.delete_guard()?;
        let mut out = Settled::default();
        if let Some(a) = st.answer.clone() {
            self.carry_out(&a, &mut out)?;
            let answered: BTreeSet<&String> = a.paths.iter().collect();
            gone.retain(|p| !answered.contains(p));
            self.held.clear();
            self.held_known = true;
            st = crate::guard::GuardState::default();
            self.store.apply(vec![Op::SetDeleteGuard(st.clone())])?;
        }
        // Renamed or moved, not deleted: never counted, never held (Restore Files would bring a second copy back).
        let newly: BTreeSet<String> = gone.iter().filter(|p| !self.held.contains(*p)).cloned().collect();
        let moved = self.moved(&newly, &arrived)?;
        if !moved.is_empty() {
            gone.retain(|p| !moved.contains(p));
            let paths: Vec<String> = moved.into_iter().collect();
            out.recorded += self.with_scanner(false, |s, store| s.record_gone(store, &paths))?.0;
        }
        let before = self.held.len();
        // A held path a scan looked at and did not find gone: back on disk, or its record changed (no longer ours).
        let back: Vec<String> = self.held.iter().filter(|p| !gone.contains(*p) && scopes.iter().any(|s| crate::index::under(p, s))).cloned().collect();
        for p in &back {
            self.held.remove(p);
        }
        self.show_again(&back)?;
        let kept = self.held.len();
        let whole = scopes.iter().any(|s| s.is_empty());
        if let Some(h) = st.holding {
            self.held.extend(gone);
            let known = self.held_known;
            self.held_known |= whole;
            // (The same paths found again, as every full scan finds them: the count kept stands, nothing is read.)
            let same = known && before == kept && kept == self.held.len();
            out.holding = if same { self.deletes_held()? } else { self.hold_counts(h.of)? };
        } else if !gone.is_empty() {
            let files = self.count_files(&gone)?;
            let now = self.now_s();
            let window = st.window.filter(|w| now.saturating_sub(w.start_s) < crate::guard::WINDOW_S);
            // The folder as it was when the window began: a slow delete's later passes are measured against it.
            let of = window.map_or(self.local_totals()?.0, |w| w.of);
            let earlier = window.map_or(0, |w| w.files);
            if self.signer.is_some() && crate::guard::is_mass(earlier + files, of) {
                self.held = gone;
                self.held_known = true;
                st.holding = Some(Hold { files, of });
                st.window = window;
                self.store.apply(vec![Op::SetDeleteGuard(st)])?;
                out.holding = Some((files, of));
                out.began = true;
            } else {
                let paths: Vec<String> = gone.into_iter().collect();
                let (records, recorded_files) = self.with_scanner(false, |s, store| s.record_gone(store, &paths))?;
                out.recorded += records;
                if recorded_files > 0 && self.signer.is_some() {
                    st.window = Some(window.map_or(Window { start_s: now, of, files: recorded_files }, |w| Window { files: w.files + recorded_files, ..w }));
                    self.store.apply(vec![Op::SetDeleteGuard(st)])?;
                }
            }
        }
        Ok(out)
    }

    /// Of `gone` (paths newly gone this pass), the files this device's own scans found under a new name in the same pass
    /// (`arrived`): same size and modification time, and the same first chunk (both read; an empty file has none). A
    /// directory whose every gone path below moved moved too. Anything else is a delete.
    fn moved(&self, gone: &BTreeSet<String>, arrived: &[crate::scan::Arrival]) -> io::Result<BTreeSet<String>> {
        let mut out = BTreeSet::new();
        if gone.is_empty() || arrived.is_empty() {
            return Ok(out);
        }
        let mut by_key: std::collections::HashMap<(u64, i64), Vec<Option<[u8; 32]>>> = std::collections::HashMap::new();
        for (size, mtime, first) in arrived {
            by_key.entry((*size, *mtime)).or_default().push(*first);
        }
        for p in gone {
            let Some(r) = self.store.local(p)? else { continue };
            let i = &r.file.info;
            if i.kind != FileKind::File || i.deleted {
                continue;
            }
            let first = i.chunks.first().map(|c| c.hash);
            let same = |h: &Option<[u8; 32]>| if i.size == 0 { true } else { first.is_some() && *h == first };
            if by_key.get(&(i.size, i.mtime_ns)).is_some_and(|v| v.iter().any(same)) {
                out.insert(p.clone());
            }
        }
        // A directory goes with them when everything gone below it moved (a renamed folder), deepest first.
        for d in gone.iter().rev() {
            if out.contains(d) || !self.store.local(d)?.is_some_and(|r| r.file.info.kind == FileKind::Dir) {
                continue;
            }
            let mut below = gone.range::<String, _>(format!("{d}/")..).take_while(|q| crate::index::under(q, d));
            let mut any = false;
            if below.all(|q| {
                any = true;
                out.contains(q)
            }) && any
            {
                out.insert(d.clone());
            }
        }
        Ok(out)
    }

    /// The host's feed names `paths` again (SPEC §7G.11): a held file put back, unchanged in the index, so a host that
    /// let go of it (a File Provider showing the folder) shows it again.
    fn show_again(&mut self, paths: &[String]) -> io::Result<()> {
        for chunk in paths.chunks(1000) {
            let mut batch = Batch::new(&*self.store, self.me)?;
            for p in chunk {
                batch.shown(p);
            }
            let ops = batch.finish()?;
            self.store.apply(ops)?;
        }
        Ok(())
    }

    /// Carries out `answer` over the paths it was given for, still gone: records them as deletes, or makes them wanted
    /// so they are fetched again (one no other device has is recorded deleted).
    fn carry_out(&mut self, answer: &crate::guard::Answer, out: &mut crate::guard::Settled) -> Result<(), ScanError> {
        let paths = &answer.paths;
        if answer.delete {
            let (records, files) = self.with_scanner(false, |s, store| s.record_gone(store, paths))?;
            out.recorded += records;
            out.files += files;
        } else {
            let (changed, files, only_here) = self.with_scanner(false, |s, store| s.restore_gone(store, paths))?;
            out.restored += changed;
            out.files += files;
            out.only_here += only_here;
        }
        Ok(())
    }

    /// The hold as it is now, kept in the index: (files deleted here, of the folder's `of`). The hold ends (`None`)
    /// once no path is held any more (all back on disk, or other devices' deletes taken). Until every held path is known
    /// again after a restart, the count the index keeps stands.
    fn hold_counts(&mut self, of: u64) -> io::Result<Option<(u64, u64)>> {
        if !self.held_known {
            return self.deletes_held();
        }
        let files = self.count_files(&self.held)?;
        let mut st = self.store.delete_guard()?;
        let holding = (!self.held.is_empty()).then_some(crate::guard::Hold { files, of });
        if st.holding != holding {
            st.holding = holding;
            self.store.apply(vec![Op::SetDeleteGuard(st)])?;
        }
        Ok(holding.map(|h| (h.files, h.of)))
    }

    /// The live files among `paths` (as their records say).
    fn count_files<'a>(&self, paths: impl IntoIterator<Item = &'a String>) -> io::Result<u64> {
        let mut files = 0;
        for p in paths {
            if self.store.local(p)?.is_some_and(|r| r.file.info.kind == FileKind::File && !r.file.info.deleted && !r.invalid && !r.dataless) {
                files += 1;
            }
        }
        Ok(files)
    }

    /// The deletes held for the user (SPEC §7G.2, *Mass deletes*): (files deleted here, of the folder's files), as the
    /// index keeps them. One read of the index's state.
    pub fn deletes_held(&self) -> io::Result<Option<(u64, u64)>> {
        Ok(self.store.delete_guard()?.holding.map(|h| (h.files, h.of)))
    }

    /// The user's *Delete Everywhere* for the deletes held: they are recorded and go to every device. The answer, with
    /// the paths it covers, is kept in the index first, so a restart before every delete is recorded records the rest
    /// at the first decision after it, and nothing else. [`Decided::Busy`](crate::guard::Decided::Busy) while the
    /// scan after a start has not found which paths are held yet.
    pub fn confirm_deletes(&mut self) -> Result<crate::guard::Decided, ScanError> {
        self.decide(true)
    }

    /// The user's *Restore Files* for the deletes held: this device records them as wanted and not here (as an
    /// online-only file asked for, announced as not served from here), so it fetches them again from the devices that
    /// have them, as it fetches any file it lacks. A held file no other device has a version of can come from nowhere:
    /// it is recorded as deleted (no device loses anything by it), and counted apart so the user is told. Nothing
    /// changes on the other devices. Kept in the index first, as [`Self::confirm_deletes`] is.
    pub fn restore_deleted(&mut self) -> Result<crate::guard::Decided, ScanError> {
        self.decide(false)
    }

    fn decide(&mut self, delete: bool) -> Result<crate::guard::Decided, ScanError> {
        use crate::guard::{Answer, Decided, GuardState};
        let mut st = self.store.delete_guard()?;
        if st.holding.is_none() {
            return Ok(Decided::NotHeld);
        }
        if !self.held_known {
            return Ok(Decided::Busy);
        }
        let answer = Answer { delete, paths: self.held.iter().cloned().collect() };
        st.answer = Some(answer.clone());
        self.store.apply(vec![Op::SetDeleteGuard(st)])?;
        let mut out = crate::guard::Settled::default();
        self.carry_out(&answer, &mut out)?;
        self.held.clear();
        // Answered: what goes from now on is judged afresh.
        self.store.apply(vec![Op::SetDeleteGuard(GuardState::default())])?;
        Ok(Decided::Done { files: out.files, only_here: out.only_here })
    }

    fn with_scanner<T>(&mut self, host_write: bool, f: impl FnOnce(&Scanner<'_>, &mut dyn IndexStore) -> T) -> T {
        self.with_scanner_reusing(host_write, None, f)
    }

    fn with_scanner_reusing<T>(&mut self, host_write: bool, reuse: Option<[u8; 16]>, f: impl FnOnce(&Scanner<'_>, &mut dyn IndexStore) -> T) -> T {
        let made = self.new_file_id.clone();
        let reuse = std::cell::Cell::new(reuse);
        let new_id = move || reuse.take().unwrap_or_else(|| made());
        let pins = &self.pins;
        let pinned = |p: &str| ondemand::pinned(pins, p);
        let ignore = self.ignore.get();
        let scanner = Scanner {
            fs: &*self.fs,
            me: self.me,
            signer: self.signer.as_ref().map(|s| s as &dyn Signer),
            ignore: &ignore,
            byte_exact_names: self.cfg.byte_exact_names,
            case_insensitive: self.cfg.case_insensitive,
            exec_bits: self.cfg.exec_bits,
            now_s: (self.clock.now_ns() / 1_000_000_000).max(0) as u64,
            new_file_id: &new_id,
            batch_size: 1000,
            on_demand: self.cfg.on_demand.then_some(&pinned as &dyn Fn(&str) -> bool),
            list_first: self.list_first || self.cfg.on_demand,
            host_write,
            defer_deletes: true,
        };
        f(&scanner, &mut *self.store)
    }

    /// The puller over this folder, for `f`.
    fn with_puller<T>(
        &mut self,
        source: &dyn ChunkSource,
        device_name: &dyn Fn(ShortId) -> String,
        window: u64,
        f: impl FnOnce(&Puller<'_>, &mut dyn IndexStore) -> io::Result<T>,
    ) -> io::Result<T> {
        let pins = &self.pins;
        let wanted = |p: &str| ondemand::pinned(pins, p);
        let ignore = self.ignore.get();
        let writers = &self.writers;
        let verify = |f: &SignedFile| writers.verify(f);
        let puller = Puller {
            fs: &*self.fs,
            me: self.me,
            signer: self.signer.as_ref().map(|s| s as &dyn Signer),
            source,
            verify: &verify,
            clock: &*self.clock,
            device_name,
            case_insensitive: self.cfg.case_insensitive,
            exec_bits: self.cfg.exec_bits,
            archive: self.cfg.archive,
            window,
            unsupported: &self.unsupported,
            retrying: &self.retrying,
            awaiting_write: self.awaiting_write && self.signer.is_none(),
            on_demand: self.cfg.on_demand.then_some(&wanted as &dyn Fn(&str) -> bool),
            online_only: Some(&self.online_only),
            streams: Some(&*self.streams),
            fetch_apart: self.fetch_apart,
            not_members: &self.not_members,
            ignore: &ignore,
            held: &self.held,
            gone: &self.gone,
            end_early: self.round_end.as_deref(),
            round: Default::default(),
        };
        let r = f(&puller, &mut *self.store);
        drop(puller);
        // What the round took to place is recorded now (or the round failed, and a later one places it again); what it
        // placed no longer counts as here for the time left (its bytes are not needed any more either).
        let store = &*self.store;
        crate::lazy::lock(&self.streams).placed(|p, v| store.need(p).ok().flatten().is_some_and(|n| n.file.info.version == *v));
        r
    }

    /// One pull round. `device_name` names devices in conflict copies.
    pub fn pull(&mut self, source: &dyn ChunkSource, device_name: &dyn Fn(ShortId) -> String, window: u64) -> io::Result<PullReport> {
        self.durable_before_placing()?;
        let report = self.with_puller(source, device_name, window, |p, store| p.pull(store))?;
        self.released(&report.released)?;
        self.follow_availability(&report.holderless)?;
        self.prune_feed()?;
        // A round that went through every need says what is unsupported now. One that ended early saw only some: what
        // it found is added, and what it did not reach stays as it was (else those paths count as needed again).
        let found = report.unsupported.iter().map(|u| (u.path.clone(), u.clone()));
        if report.ended_early {
            self.unsupported.extend(found);
            // Those it tried again are tried (unsupported again, they are in `unsupported` now).
            for p in &report.tried_again {
                self.retrying.remove(p);
            }
        } else {
            self.unsupported = found.collect();
            self.retrying.clear();
        }
        // A `.seedwellignore` that arrived (the round ends after it) applies to the next round.
        self.refresh_ignore()?;
        Ok(report)
    }

    /// Before a round changes the disk: a peer's batches committed without waiting for the disk (a full send in
    /// progress, [`IndexStore::apply_eventual`]) are made durable. A file the round places from one of them, renamed
    /// into place before the round's commit, would otherwise outlive a crash that took the batch: no need points at
    /// its version any more, and the next scan takes it for this device's own new version (a pulled delete there comes
    /// back as this device's delete). One flush, only when something waits for it.
    fn durable_before_placing(&mut self) -> io::Result<()> {
        self.store.flush()
    }

    /// A placing round ([`Puller::place`]): what [`Self::pull`] does with the files whose downloads finished with the
    /// core let go ([`Self::take_jobs`], [`Self::job_ended`]), and with the failures and lost temp files of those jobs,
    /// reading only those paths, not every need: run it when jobs ended and nothing else changed. The same checks, the
    /// same report, the same records; an empty report when no job ended. While the folder's `.seedwellignore` is needed
    /// this is a full round: that file goes first and ends the round, so what it ignores is never placed.
    pub fn place(&mut self, source: &dyn ChunkSource, device_name: &dyn Fn(ShortId) -> String, window: u64) -> io::Result<PullReport> {
        if self.store.need(crate::ignore::FILE)?.is_some_and(|n| n.need != crate::global::Need::Nothing) {
            return self.pull(source, device_name, window);
        }
        let paths = crate::lazy::lock(&self.streams).ready();
        if paths.is_empty() {
            return Ok(PullReport::default());
        }
        self.durable_before_placing()?;
        let report = self.with_puller(source, device_name, window, |p, store| p.place(store, &paths))?;
        self.released(&report.released)?;
        self.follow_availability(&report.holderless)?;
        self.prune_feed()?;
        // What a full round says of the paths it looked at, said of these (the others' stays as it was).
        for p in &paths {
            self.unsupported.remove(p);
            self.retrying.remove(p);
        }
        self.unsupported.extend(report.unsupported.iter().map(|u| (u.path.clone(), u.clone())));
        self.refresh_ignore()?;
        Ok(report)
    }

    /// Held deletes that another device's delete took over ([`PullReport::released`]): held no more; none left, the
    /// hold ends.
    fn released(&mut self, paths: &[String]) -> io::Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        for p in paths {
            self.held.remove(p);
            self.gone.remove(p);
        }
        if let Some(h) = self.store.delete_guard()?.holding {
            self.hold_counts(h.of)?;
        }
        Ok(())
    }

    /// The next pull tries the unsupported paths again (a rescan was asked for).
    pub fn retry_unsupported(&mut self) {
        self.unsupported.clear();
        self.retrying.clear();
    }

    /// The need at `path` is one this system cannot make (it is not waited for).
    pub fn is_unsupported(&self, path: &str, need: &NeedRecord) -> bool {
        self.unsupported.get(path).or_else(|| self.retrying.get(path)).is_some_and(|u| u.version == need.file.info.version)
    }

    /// Our entries with a sequence above `after`, at most `limit`, for a peer. A read-only device's
    /// own new files (never signed) are left out; its changed copies, and what this device ignores, go out marked
    /// invalid.
    pub fn announce_since(&self, after: u64, limit: usize) -> io::Result<Vec<IndexEntry>> {
        announce_since(&*self.store, self.cfg.on_demand, &self.ignore, after, limit)
    }

    /// Our index id and the last sequence we gave out.
    pub fn index_state(&self) -> io::Result<(u64, u64)> {
        let m = self.store.meta()?;
        Ok((m.index_id, m.sequence))
    }

    /// What we hold of a peer's index (sent in `Join`, so it sends only what is newer).
    pub fn peer_state(&self, peer: ShortId) -> io::Result<PeerState> {
        Ok(self.store.peer(peer)?.unwrap_or_default())
    }

    /// Every writer.
    pub fn writers(&self) -> Vec<Writer> {
        self.writers.iter().copied().collect()
    }

    /// The folder's membership changed: these devices write (every other device's versions are refused from
    /// now on; those already stored stay), and this device has `access` (Write: it signs its versions; Read: its
    /// changes stay local). True when anything changed.
    pub fn set_membership(&mut self, writer_keys: &[[u8; 32]], access: Access) -> Result<bool, RemoteError> {
        let want: BTreeMap<ShortId, Writer> =
            writer_keys.iter().map(|pk| (DeviceId::of_public_key(pk).short(), Writer { device_pk: *pk })).collect();
        let mut table = WriterTable::new(self.cfg.folder_pk);
        for w in want.values() {
            table.insert(*w).map_err(RemoteError::BadWriter)?;
        }
        let have: BTreeMap<ShortId, Writer> = self.writers.iter().map(|w| (DeviceId::of_public_key(&w.device_pk).short(), *w)).collect();
        let mut batch = Batch::new(&*self.store, self.me)?;
        let mut changed = false;
        for (id, w) in &want {
            if have.get(id) != Some(w) {
                batch.put_writer(*id, *w);
                changed = true;
            }
        }
        for id in have.keys().filter(|id| !want.contains_key(id)) {
            batch.drop_writer(*id);
            changed = true;
        }
        if changed {
            let ops = batch.finish()?;
            self.store.apply(ops)?;
            self.writers = table;
        }
        let signs = access == Access::Write && want.contains_key(&self.me);
        if access != self.cfg.access || signs != self.signer.is_some() {
            let could_sign = self.signer.is_some();
            self.cfg.access = access;
            self.signer = signs.then(|| self.device_key.clone()).flatten().map(|k| DeviceSigner::new(k, self.writers.folder_id()));
            if !could_sign && self.signer.is_some() {
                // Held back while the folder was Read only (also before a restart): what it changed meanwhile, to
                // files it had received too, becomes its own now, as for a device that waited to be admitted.
                let held = self.store.held()?;
                self.claim_local_only(self.awaiting_write || held)?;
                if held {
                    self.store.apply(vec![Op::SetHeld(false)])?;
                }
            }
            changed = true;
        }
        Ok(changed)
    }

    /// This device holds its changes back while the folder is *Read only* (SPEC §7G.1): it may write by its role but
    /// does not sign now (the driver gives it read access meanwhile). Kept in the index, so once it signs again (the
    /// next [`Self::set_membership`] with write access, also after a restart) what it changed meanwhile, to files it had
    /// received too, becomes its own versions; then it is cleared. The driver clears it itself only where the device
    /// will not sign (its role reads only, or it was removed): a reader's changes stay local differences.
    pub fn set_held(&mut self, on: bool) -> io::Result<()> {
        if self.store.held()? != on {
            self.store.apply(vec![Op::SetHeld(on)])?;
        }
        Ok(())
    }

    /// This device joined with an invitation that gives it write access and waits to be admitted: until it is, it
    /// cannot sign, so what it scans is recorded as local differences. Those are its user's changes as a writer: the
    /// puller leaves them alone meanwhile (it does not keep them as a read-only device's conflict copies), and once
    /// admitted they all become this device's versions ([`FolderCore::set_membership`]). The driver sets it while the
    /// invitation is pending.
    pub fn set_awaiting_write(&mut self, on: bool) {
        self.awaiting_write = on;
    }

    /// A full folder whose files are on demand for the devices that do not hold them (SPEC §7G.11, *Modes*, *Listed
    /// first, hashed when first fetched*): its scans list what they find and read nothing, as an on-demand folder's do,
    /// and the first device that fetches a file hashes it as it streams. The host's own writes are still hashed. Off: a
    /// change found from then on is hashed again before it is announced (what is recorded unhashed stays so until it
    /// changes or is fetched). The driver sets it from the folder's configuration before each scan step.
    pub fn set_list_first(&mut self, on: bool) {
        self.list_first = on;
    }

    /// What the last pull rounds want done with the core let go ([`crate::lazy::Streams`]): streams of unhashed files
    /// (SPEC §7G.11), each with where an earlier one of the same version stopped, and, with
    /// [`Self::set_fetch_apart`], peers' chunks of hashed files. Run each ([`crate::lazy::run_job`]) and hand its end
    /// back ([`Self::job_ended`]); until then a round leaves its path alone. What was cut off longer than
    /// [`crate::lazy::STREAM_IDLE`] ago (the maker has let its read go) is forgotten.
    pub fn take_jobs(&mut self) -> Vec<crate::lazy::Job> {
        {
            // What was done or failed for paths that need nothing any more (the fetch was cancelled, another version
            // came): a lookup each, so after full rounds only (their needs changed); placing rounds leave none behind.
            let mut s = crate::lazy::lock(&self.streams);
            let store = &self.store;
            s.prepared.retain(|p, _| store.need(p).ok().flatten().is_some());
            s.failed.retain(|p, (v, _)| store.need(p).ok().flatten().is_some_and(|n| n.file.info.version == *v));
            s.chunks.retain(|p, _| store.need(p).ok().flatten().is_some());
        }
        self.take_noted_jobs()
    }

    /// [`Self::take_jobs`] without the look at every download kept between rounds: what a placing round
    /// ([`Self::place`]) noted. Those it kept stay for the next full round to clear: a placing round changes no need but
    /// its own paths' (placed, they are taken off), and one whose need changed started a full round. Costs the jobs
    /// noted, not the downloads kept (thousands of partial ones while their device is away).
    pub fn take_noted_jobs(&mut self) -> Vec<crate::lazy::Job> {
        let now = self.clock.now_ns();
        let idle = i64::try_from(crate::lazy::STREAM_IDLE.as_nanos()).unwrap_or(i64::MAX);
        let mut s = crate::lazy::lock(&self.streams);
        s.resume.retain(|_, (_, at)| now.saturating_sub(*at) < idle);
        let jobs = std::mem::take(&mut s.jobs);
        let mut out = Vec::with_capacity(jobs.len());
        for (path, wanted) in jobs {
            match wanted {
                crate::lazy::Wanted::Stream(want) => {
                    s.taken(&path, &want.info.version);
                    let resume = s.resume.remove(&path).map(|(r, _)| r).filter(|r| r.version == want.info.version);
                    out.push(crate::lazy::Job::Stream(Box::new(crate::lazy::StreamJob { path, want, resume })));
                }
                crate::lazy::Wanted::Chunks(job) => {
                    s.taken(&path, &job.version);
                    out.push(crate::lazy::Job::Chunks(Box::new(job)));
                }
            }
        }
        out
    }

    /// How a job for `path` ended ([`Self::take_jobs`]). A stream: done, it is placed and recorded by the next pull
    /// round (if that version is still wanted there); cut off, the next one goes on from there; failed, the next round
    /// says why. A fetch of chunks: the next round asks for what is still missing, or places the file; failed, it says
    /// why.
    pub fn job_ended(&mut self, path: &str, end: crate::lazy::JobEnd) {
        crate::lazy::lock(&self.streams).job_ended(path, end, self.clock.now_ns());
    }

    /// The jobs' state, for whoever runs them to hand each end back without the core
    /// ([`crate::lazy::Streams::job_ended`], with the time now): a job's end never waits for a round.
    pub fn streams(&self) -> Arc<std::sync::Mutex<crate::lazy::Streams>> {
        self.streams.clone()
    }

    /// Peers' chunks of hashed files are fetched with the core let go ([`Self::take_jobs`]): a pull round reuses what
    /// is here, notes what must come from peers and goes on, and a later round places the file. The driver that runs
    /// the jobs turns it on (the hosts' calls and the scan never wait for a network); off (the default), a round fetches
    /// them itself.
    pub fn set_fetch_apart(&mut self, on: bool) {
        self.fetch_apart = on;
    }

    /// Asked by a pull round after every [`crate::pull::END_EARLY_EVERY`] steps it ran: true ends the round there
    /// ([`PullReport::ended_early`]), everything it did recorded, the rest a later round's. The driver ends a round so
    /// for a peer's index batch waiting for the core: a round that places tens of thousands of files holds the core for
    /// many seconds.
    pub fn set_round_end(&mut self, f: Option<Arc<dyn Fn() -> bool + Send + Sync>>) {
        self.round_end = f;
    }

    /// Its scans list and do not read ([`Self::set_list_first`], or an on-demand folder).
    pub fn lists_first(&self) -> bool {
        self.list_first || self.cfg.on_demand
    }

    /// This device signs its versions (it may write and is admitted).
    pub fn signs(&self) -> bool {
        self.signer.is_some()
    }

    /// Files this device recorded while it could not write and that no device has a version of: a joining device
    /// scans the folder it joins into before it is admitted, so the files already there were kept as local
    /// differences. Now that it may write they become its own: they are sent, and one with the content another device
    /// has is merged when that version arrives, not made a conflict copy. With `all` (it waited to be admitted with
    /// write access) its changes to files it had received become its own too: the received version is kept as the
    /// base without a stamp, so the next scan reads the disk into this device's version (or only restamps it, when
    /// nothing changed). Otherwise what a read-only member recorded of files it had received stays a local difference.
    fn claim_local_only(&mut self, all: bool) -> io::Result<()> {
        let Some(signer) = self.signer.as_ref() else { return Ok(()) };
        let now_s = (self.clock.now_ns() / 1_000_000_000).max(0) as u64;
        let mut after: Option<String> = None;
        loop {
            let paths = self.store.local_paths("", after.as_deref(), 1000)?;
            let Some(last) = paths.last().cloned() else { break };
            let mut batch = Batch::new(&*self.store, self.me)?;
            for p in &paths {
                let Some(rec) = self.store.local(p)? else { continue };
                // (An online-only file is no change of ours: it stays as it is.)
                if !rec.invalid || rec.dataless {
                    continue;
                }
                if !rec.file.info.version.is_empty() {
                    if all {
                        batch.put_local(crate::index::LocalRecord { invalid: false, stamp: None, ..rec });
                    }
                    continue;
                }
                if rec.file.info.deleted {
                    continue;
                }
                let mut info = rec.file.info.clone();
                info.version = seedwell_sync_proto::model::Version::new().bump(self.me, now_s);
                info.modified_by = self.me;
                batch.put_local(crate::index::LocalRecord { file: signer.sign(info), sequence: 0, invalid: false, ..rec });
            }
            let ops = batch.finish()?;
            self.store.apply(ops)?;
            after = Some(last);
        }
        Ok(())
    }

    /// A peer's index batch. Every entry is checked before any is stored. An entry whose path this version does
    /// not accept is skipped (a later version may send names this one refuses; the rest of the batch and the
    /// session go on, as the protocol promises: `seedwell_sync_proto::msg`). An entry not signed by a writer refuses
    /// the whole batch: the peer is misbehaving.
    pub fn apply_remote(&mut self, peer: ShortId, idx: RemoteIndex) -> Result<usize, RemoteError> {
        let path_ok = |p: &str| validate_path(p).is_ok() && crate::path::check_wire_path(p).is_ok();
        if let Some(bad) = first_unsigned(&self.writers, &idx.entries, &path_ok) {
            return Err(RemoteError::BadSignature(bad.to_string()));
        }
        let mut dropped = false;
        let known = self.store.peer(peer)?.unwrap_or_default();
        let mut batch = Batch::new(&*self.store, self.me)?;
        let mut state = known;
        // A full send of another index than the one in progress (the peer reset its database while a
        // full send was cut off) starts over too: else the old index's entries and highest sequence
        // stay, and the new index's changes below that sequence are skipped as already held.
        if idx.full && self.receiving_full.get(&peer) != Some(&idx.index_id) {
            // A full send replaces what we had. Until it is done, we hold none of its index (so a
            // crash midway asks for a full send again).
            batch.drop_peer(peer)?;
            dropped = true;
            self.receiving_full.insert(peer, idx.index_id);
            state = PeerState { index_id: 0, max_seq: 0 };
        } else if !idx.full && known.index_id != idx.index_id {
            // Changes against an index we do not hold: ignore them (the peer sends a full index next).
            return Ok(0);
        }
        let mut stored = 0;
        let mut touched = Vec::new();
        let mut max_seq = state.max_seq;
        for e in idx.entries {
            if !idx.full && e.sequence <= known.max_seq {
                continue;
            }
            max_seq = max_seq.max(e.sequence);
            if !path_ok(&e.file.info.path) {
                continue;
            }
            touched.push(e.file.info.path.clone());
            batch.put_remote(peer, e);
            stored += 1;
        }
        let complete = !idx.full || idx.done;
        if complete {
            self.receiving_full.remove(&peer);
            batch.set_peer(peer, PeerState { index_id: idx.index_id, max_seq });
        } else {
            batch.set_peer(peer, PeerState { index_id: 0, max_seq });
        }
        let ops = batch.finish()?;
        // A full send in progress: none of its index counts as held until its end (its state says index 0), so a crash
        // before that asks for the whole send again, and its batches need not reach the disk one by one (an fsync
        // each, a third of applying one); its end makes them all durable.
        if complete {
            self.store.apply(ops)?;
        } else {
            self.store.apply_eventual(ops)?;
        }
        // A device's entries went away (a full send starts over): an on-demand folder works its versions out anew.
        if dropped && self.cfg.on_demand {
            self.availability_from_scratch(false)?;
        }
        self.follow_availability(&touched)?;
        Ok(stored)
    }

    /// The folder's members now (`members`: every device that counts, any role). A device whose index is stored here
    /// and that is no member any more (removed, or its access ended with the folder's sharing) is no source or holder
    /// from then on (no rename holder, no device to ask before freeing, no copy for the availability report or the
    /// removal question); its entries stay, so which version is current never changes because of it, and nothing is
    /// deleted or versioned. A member that is merely offline is unchanged. Returns the devices that are no members.
    pub fn set_members(&mut self, members: &BTreeSet<ShortId>) -> io::Result<Vec<ShortId>> {
        let gone: BTreeSet<ShortId> = self.store.peer_ids()?.into_iter().filter(|d| *d != self.me && !members.contains(d)).collect();
        if gone != self.not_members {
            self.not_members = gone;
            // What they alone held is no device's now (or, let back in, theirs again). A full folder reads no records
            // for it: what is unavailable now is looked at again, and its next pull reports what only they hold.
            if self.cfg.on_demand {
                self.availability_from_scratch(false)?;
            } else {
                let now = self.store.unavailable()?.into_iter().map(|(p, _)| p).collect();
                self.evaluate_availability(now, false)?;
            }
        }
        Ok(self.not_members.iter().copied().collect())
    }

    /// Devices whose index is stored but that are no members ([`Self::set_members`]).
    pub fn not_members(&self) -> &BTreeSet<ShortId> {
        &self.not_members
    }

    /// A peer left the folder (or its key was rotated out): forget what it announced.
    pub fn forget_peer(&mut self, peer: ShortId) -> io::Result<()> {
        let mut batch = Batch::new(&*self.store, self.me)?;
        batch.drop_peer(peer)?;
        let ops = batch.finish()?;
        self.receiving_full.remove(&peer);
        self.store.apply(ops)?;
        // What it announced held holds nothing now.
        if self.cfg.on_demand {
            self.availability_from_scratch(false)?;
        }
        Ok(())
    }

    /// Whether `path` still needs pulling, so an issue about pulling it is still current.
    pub fn still_needed(&self, path: &str) -> io::Result<bool> {
        Ok(self.store.need(path)?.is_some_and(|n| n.need != crate::global::Need::Nothing))
    }

    /// How much is still needed: (paths, bytes), without the needs this system cannot make, nor the versions no device
    /// can give (counted apart: [`Self::unavailable`], worked out once it was asked for).
    pub fn need_totals(&self) -> io::Result<(u64, u64)> {
        let (mut paths, mut bytes) = self.store.need_totals()?;
        for p in self.unsupported.keys().chain(self.retrying.keys()) {
            if let Some(n) = self.store.need(p)?
                && self.is_unsupported(p, &n)
            {
                paths = paths.saturating_sub(1);
                bytes = bytes.saturating_sub(n.file.info.size);
            }
        }
        for (p, _) in self.store.unavailable()? {
            if let Some(n) = self.store.need(&p)?.filter(|n| n.need != crate::global::Need::Nothing && !self.unsupported.contains_key(&p) && !self.retrying.contains_key(&p)) {
                paths = paths.saturating_sub(1);
                bytes = bytes.saturating_sub(n.file.info.size);
            }
        }
        Ok((paths, bytes))
    }

    /// The live files this device holds and syncs: (files, bytes), ignored ones left out. O(1).
    pub fn local_totals(&self) -> io::Result<(u64, u64)> {
        let (files, bytes) = self.store.local_totals()?;
        Ok((files.saturating_sub(self.ignored_totals.0), bytes.saturating_sub(self.ignored_totals.1)))
    }

    /// Deletes the archived versions that [`archive::prune`] says go (age, staggering, and the size
    /// cap against the folder's [`Self::local_totals`]). Names the archive did not make are left
    /// alone. Returns how many went.
    pub fn prune_archive(&mut self, now_ns: i64, retention: Retention) -> io::Result<usize> {
        match self.fs.lstat(STATE_DIR)? {
            Some(m) if m.kind == FileKind::Dir => {}
            _ => return Err(io::Error::new(io::ErrorKind::NotFound, "folder missing: no .seedwell marker")),
        }
        let root = format!("{STATE_DIR}/Archive");
        if self.fs.lstat(&root)?.is_none() {
            return Ok(0);
        }
        let mut items = Vec::new();
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            for e in self.fs.read_dir(&dir)?.entries {
                let at = format!("{dir}/{}", e.name);
                let Some(m) = self.fs.lstat(&at)? else { continue };
                if m.kind == FileKind::Dir {
                    stack.push(at);
                } else if let Some((of, at_ns)) = crate::conflict::archived_of(&at[root.len() + 1..]) {
                    items.push(Archived { of, at_ns, size: m.size, stored_at: at });
                }
            }
        }
        let (_, folder_bytes) = self.local_totals()?;
        let gone = archive::prune(&items, folder_bytes, now_ns, retention);
        for p in &gone {
            self.fs.remove_file(p)?;
        }
        Ok(gone.len())
    }

    /// The conflict copies this device holds: (copy, the path it is a conflict of). Pages through
    /// every record, so it is for a folder page that is open, not for a status line.
    pub fn conflicts(&self) -> io::Result<Vec<(String, String)>> {
        let mut out = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let page = self.store.local_paths("", after.as_deref(), 1000)?;
            let Some(last) = page.last().cloned() else { break };
            for p in page {
                if let Some(r) = self.store.local(&p)?
                    && !r.file.info.deleted
                    && let Some(of) = r.file.info.conflict_of
                {
                    out.push((p, of));
                }
            }
            after = Some(last);
        }
        Ok(out)
    }
}

/// Entries of a batch at least this many are checked on several threads ([`first_unsigned`]).
const VERIFY_APART: usize = 128;

/// The path of the first entry of `entries`, in their order, that `path_ok` takes and that is not signed by the writer
/// it names; `None` when every one is. A batch of [`seedwell_sync_proto::msg::MAX_INDEX_ENTRIES`] costs about 20 ms of
/// signature checks on one thread, two thirds of applying it (a device's first sync of 100 000 files: 2 s with the
/// core held), so a big batch is checked in parts on up to four threads, the answer the same as one thread's.
fn first_unsigned<'e>(writers: &WriterTable, entries: &'e [IndexEntry], path_ok: &(dyn Fn(&str) -> bool + Sync)) -> Option<&'e str> {
    let first = |part: &'e [IndexEntry]| {
        part.iter().find(|e| path_ok(&e.file.info.path) && !writers.verify(&e.file)).map(|e| e.file.info.path.as_str())
    };
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(4);
    if entries.len() < VERIFY_APART || threads < 2 {
        return first(entries);
    }
    let size = entries.len().div_ceil(threads);
    std::thread::scope(|s| {
        let parts: Vec<_> =
            entries.chunks(size).map(|part| (part, std::thread::Builder::new().spawn_scoped(s, move || first(part)).ok())).collect();
        // In order: the first part with a bad entry names it, as one thread going through them all would. (A part no
        // thread could be started for is checked here.)
        parts
            .into_iter()
            .map(|(part, h)| match h {
                Some(h) => h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)),
                None => first(part),
            })
            .find(Option::is_some)
            .flatten()
    })
}

/// [`FolderCore::announce_since`] from any handle on the folder's index (a read-only view, so a peer's index is sent
/// without waiting for the core): `on_demand` is the folder's mode, `ignore` its patterns now. A path this device
/// ignores goes out invalid (SPEC §7G.2, *newly ignored*): it has the path but does not sync it, so no device fetches
/// it from here or waits for it. Its own delete there goes out as it is.
pub fn announce_since(
    store: &dyn IndexStore,
    on_demand: bool,
    ignore: &crate::ignore::Current,
    after: u64,
    limit: usize,
) -> io::Result<Vec<IndexEntry>> {
    let records = store.local_since(after, limit)?;
    // Read after the records: one announced again because the patterns changed was written after they changed.
    let ignore = ignore.get();
    Ok(records
        .into_iter()
        .filter(|r| !(r.invalid && r.file.info.version.is_empty()))
        .map(|r| {
            let i = &r.file.info;
            let ignored = !i.deleted && ignore.is_ignored(&i.path, i.kind == FileKind::Dir);
            IndexEntry { sequence: r.sequence, invalid: r.invalid || ignored, dataless: r.dataless, on_demand: on_demand && !r.dataless, file: r.file }
        })
        .collect())
}

/// Why a change from the host was refused.
#[derive(Debug)]
pub enum HostError {
    /// The folder is not on demand.
    NotOnDemand,
    /// This device may not write here (a read-only member, or one not admitted yet).
    ReadOnly,
    /// No such item.
    NotFound(String),
    /// Something is there already.
    Exists(String),
    /// A name this folder cannot sync.
    BadName(String),
    /// The index or the cache could not be read or written.
    Io(io::Error),
    /// This device does not hold every file there (it records a version only with its bytes): a device that does is
    /// asked to do it.
    NeedsHolder,
    /// The files changed since the request was made: refused.
    Changed(String),
    /// A name this folder does not sync (SPEC §7G.2: the built-in list, `.seedwellignore`, this device's own
    /// patterns): nothing at it is recorded. For a rename onto it, the item left the folder (deleted, on every device,
    /// as a full folder sees a file renamed to such a name). The words say which line.
    Ignored(String),
    /// A rename onto a name this folder does not sync of content not on this device: nothing changed (the file would
    /// be this device's alone, so its content must be here first).
    IgnoredNotHere(String),
}

impl From<io::Error> for HostError {
    fn from(e: io::Error) -> Self {
        HostError::Io(e)
    }
}

impl From<ScanError> for HostError {
    fn from(e: ScanError) -> Self {
        match e {
            ScanError::FolderMissing => HostError::Io(io::Error::new(io::ErrorKind::NotFound, "folder missing: no .seedwell marker")),
            ScanError::Io(e) => HostError::Io(e),
        }
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HostError::NotOnDemand => write!(f, "the folder is not on demand"),
            HostError::ReadOnly => write!(f, "this device may only read this folder"),
            HostError::NotFound(p) => write!(f, "{p}: no such item"),
            HostError::Exists(p) => write!(f, "{p}: something is there already"),
            HostError::BadName(p) => write!(f, "{p}: a name this folder cannot sync"),
            HostError::Io(e) => write!(f, "{e}"),
            HostError::NeedsHolder => write!(f, "{}", RENAME_NEEDS_HOLDER),
            HostError::Changed(p) => write!(f, "{p}: changed meanwhile on the device that has it; try again"),
            HostError::Ignored(why) | HostError::IgnoredNotHere(why) => write!(f, "{why}"),
        }
    }
}

/// A directory another device deleted that the host keeps ([`FolderCore::host_kept_dir`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeptDir {
    /// The first file in it that keeps it: ignored on this device and not deletable (`None`: nothing in it is synced,
    /// and nothing keeps it either).
    pub by: Option<String>,
    /// Why, for the host's log; with `by`, the issue a full folder shows on such a directory.
    pub words: String,
}

/// What a fetch request found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Requested {
    /// The content is here already.
    Here,
    /// Asked for: the next pull fetches it (this many files, for a directory).
    Fetching(u64),
}

/// On-demand folders (SPEC §7G.11).
impl FolderCore {
    /// The folder is on demand.
    pub fn on_demand(&self) -> bool {
        self.cfg.on_demand
    }

    /// Switches the folder between full and on demand. To full: every online-only file is asked for, so the pulls that
    /// follow fetch the whole folder (nothing is lost meanwhile: an online-only file is never a delete). To on demand:
    /// what is here stays, downloaded, and new files arrive online only. The driver moves the root (the user's folder
    /// and the cache are different places) and saves the setting.
    pub fn set_on_demand(&mut self, on: bool) -> io::Result<u64> {
        self.cfg.on_demand = on;
        if !on {
            // Only an on-demand folder's pulls look up online-only files by content.
            self.online_only.take();
        }
        if on {
            // What is here is announced again, now as an on-demand device's (one that may let go of it), so no device
            // relies on it as on a full one's.
            let mut after: Option<String> = None;
            loop {
                let (page, next) = self.records_page("", after.as_deref())?;
                let mut batch = Batch::new(&*self.store, self.me)?;
                for r in page.into_iter().filter(|r| r.file.info.kind == FileKind::File && crate::pull::holds(r) && !r.invalid) {
                    batch.put_local(r);
                }
                let ops = batch.finish()?;
                self.store.apply(ops)?;
                match next {
                    Some(p) => after = Some(p),
                    None => return Ok(0),
                }
            }
        }
        // A version taken without its content is forgotten: the need is that version again, fetched as in any full
        // folder, and the record an earlier Seedwell reads is the one it gets then (no on-demand flags).
        self.pins.clear();
        let mut n = 0u64;
        let mut after: Option<String> = None;
        loop {
            let (page, next) = self.records_page("", after.as_deref())?;
            let mut batch = Batch::new(&*self.store, self.me)?;
            for r in page.iter().filter(|r| r.dataless) {
                batch.forget_local(&r.file.info.path);
                n += 1;
            }
            let ops = batch.finish()?;
            self.store.apply(ops)?;
            match next {
                Some(p) => after = Some(p),
                None => break,
            }
        }
        Ok(n + self.reflag("", &|_| true, &BTreeSet::new())?)
    }

    /// The version at `path` that could be one no device can give: the one needed (a newer one than held here, too),
    /// or else a dataless record's.
    fn version_at(&self, path: &str) -> io::Result<Option<FileInfo>> {
        if let Some(n) = self.store.need(path)?.filter(|n| n.need != crate::global::Need::Nothing) {
            return Ok((n.file.info.kind == FileKind::File && !n.file.info.deleted).then_some(n.file.info));
        }
        Ok(self.store.local(path)?.filter(|r| r.dataless && ondemand::live(r)).map(|r| r.file.info))
    }

    /// Whether `i` is a version no device can give right now (SPEC §7G.11), conservatively: not when any device
    /// announces it (or a later one) held at its path, nor when this device holds its bytes anywhere. (A device records
    /// a version only with its bytes, so a version is held at its own path by the device that made it until a later one
    /// replaces it there.)
    fn version_unavailable(&self, i: &FileInfo) -> io::Result<bool> {
        let store = &*self.store;
        Ok(!(i.kind != FileKind::File || i.deleted || i.size == 0 || ondemand::held_at_path(store, i, &self.not_members)? || ondemand::bytes_here(store, i)?))
    }

    /// Works out again whether each of `paths` is a version no device can give, and records it with the index (the
    /// host's items read it from there). In an on-demand folder each change, either way, goes to the host's feed.
    fn evaluate_availability(&mut self, paths: BTreeSet<String>, initial: bool) -> io::Result<()> {
        let mut ops = Vec::new();
        let mut flips = Vec::new();
        for p in paths {
            let was = self.store.unavailable_at(&p)?;
            let now = match self.version_at(&p)? {
                Some(i) if self.version_unavailable(&i)? => Some(i.size),
                _ => None,
            };
            if was != now {
                ops.push(crate::index::Op::Unavailable(p.clone(), now));
                if !initial && was.is_some() != now.is_some() {
                    flips.push(p);
                }
            }
        }
        if ops.is_empty() {
            return Ok(());
        }
        let mut batch = Batch::new(&*self.store, self.me)?;
        if self.cfg.on_demand {
            for p in &flips {
                if self.store.local(p)?.is_some_and(|r| r.dataless && ondemand::live(&r)) {
                    batch.shown(p);
                }
            }
        }
        let mut all = batch.finish()?;
        all.extend(ops);
        self.store.apply(all)
    }

    /// After a change: the versions no device can give are worked out again where the change can have moved them,
    /// either way: at `touched` (paths announced by a peer, or needed with no device announcing them held) and at this
    /// device's records changed since the last look (an on-demand folder: every one; a full folder: only those that
    /// are unavailable now, and none read at all while nothing is). Each path costs a few lookups: linear in the
    /// change.
    fn follow_availability(&mut self, touched: &[String]) -> io::Result<()> {
        if !self.cfg.on_demand {
            return self.follow_availability_full(touched);
        }
        let mut paths: BTreeSet<String> = touched.iter().cloned().collect();
        paths.extend(self.records_since_avail()?);
        self.evaluate_availability(paths, false)
    }

    /// The paths of our records that changed since [`Self::follow_availability`] last looked. Read only when our
    /// sequence moved on since: reading them makes the store durable first (what peers are sent from), and a peer's
    /// batch, which changes no record of ours, would so wait for the disk each time (a full send's batches are
    /// committed without it: [`IndexStore::apply_eventual`]).
    fn records_since_avail(&mut self) -> io::Result<Vec<String>> {
        let upto = self.store.meta()?.sequence;
        let mut out = Vec::new();
        while self.avail_seq < upto {
            let page = self.store.local_since(self.avail_seq, 1000)?;
            let Some(last) = page.last().map(|r| r.sequence) else { break };
            out.extend(page.into_iter().map(|r| r.file.info.path));
            self.avail_seq = last;
        }
        // (Sequences without a record, the host's feed log's, are past too.)
        self.avail_seq = self.avail_seq.max(upto);
        Ok(out)
    }

    /// [`Self::follow_availability`] of a full folder, from what is cheap: the touched paths' needs and marks, read in
    /// one go, keep only those that may be or may have been unavailable (a need no member holds, or marked now); its
    /// own records are read only while something is marked.
    fn follow_availability_full(&mut self, touched: &[String]) -> io::Result<()> {
        let any = self.store.any_unavailable()?;
        let mut paths = BTreeSet::new();
        for chunk in touched.chunks(1000) {
            for (p, (need, marked)) in chunk.iter().zip(self.store.needs_at(chunk)?) {
                let lone = need.is_some_and(|n| {
                    n.need != crate::global::Need::Nothing && n.file.info.kind == FileKind::File && !n.file.info.deleted && n.holders.iter().all(|d| self.not_members.contains(d))
                });
                if lone || marked {
                    paths.insert(p.clone());
                }
            }
        }
        if !any {
            self.avail_seq = self.store.meta()?.sequence;
        } else {
            let changed = self.records_since_avail()?;
            for chunk in changed.chunks(1000) {
                for (p, (_, marked)) in chunk.iter().zip(self.store.needs_at(chunk)?) {
                    if marked {
                        paths.insert(p.clone());
                    }
                }
            }
        }
        self.evaluate_availability(paths, false)
    }

    /// Every need no member announces held, and in an on-demand folder every online-only file, worked out anew (at open,
    /// when a device's entries went away, when the members changed).
    fn availability_from_scratch(&mut self, at_open: bool) -> io::Result<()> {
        // A page at a time: what is unavailable now, the online-only files, the needs no device announces held.
        self.avail_seq = self.store.meta()?.sequence;
        let now: BTreeSet<String> = self.store.unavailable()?.into_iter().map(|(p, _)| p).collect();
        self.evaluate_availability(now, at_open)?;
        let mut after: Option<String> = None;
        while self.cfg.on_demand {
            let (page, next) = self.records_page("", after.as_deref())?;
            let paths = page.into_iter().filter(|r| r.dataless && ondemand::live(r)).map(|r| r.file.info.path).collect();
            self.evaluate_availability(paths, at_open)?;
            match next {
                Some(p) => after = Some(p),
                None => break,
            }
        }
        let mut after: Option<String> = None;
        loop {
            let page = self.store.needs(after.as_deref(), 1000)?;
            let Some((last, _)) = page.last().cloned() else { break };
            let paths = page
                .into_iter()
                .filter(|(_, n)| {
                    n.holders.iter().all(|d| self.not_members.contains(d))
                        && n.need != crate::global::Need::Nothing
                        && n.file.info.kind == FileKind::File
                        && !n.file.info.deleted
                })
                .map(|(p, _)| p)
                .collect();
            self.evaluate_availability(paths, at_open)?;
            after = Some(last);
        }
        Ok(())
    }

    /// The versions no device can give here right now (SPEC §7G.11), with their sizes: counted apart from what is
    /// needed, shown, never removed on their own (only a user's delete of the item removes one).
    pub fn unavailable(&self) -> io::Result<Vec<(String, u64)>> {
        self.store.unavailable()
    }

    /// Retired file ids are kept for the host's feed for the last [`FEED_KEPT`] sequences; older ones go, and an anchor
    /// from before them has expired (the host lists again).
    fn prune_feed(&mut self) -> io::Result<()> {
        let (floor, now) = (self.store.feed_floor()?, self.store.meta()?.sequence);
        if now > floor.saturating_add(2 * FEED_KEPT) {
            self.store.apply(vec![crate::index::Op::PruneRetired(now - FEED_KEPT)])?;
        }
        Ok(())
    }

    /// The paths kept on this device (pinned).
    pub fn pins(&self) -> &BTreeSet<String> {
        &self.pins
    }

    /// Sets the pins at open (from the folder's settings), without touching the records (they kept their flags).
    pub fn set_pins(&mut self, pins: impl IntoIterator<Item = String>) {
        self.pins = pins.into_iter().collect();
    }

    fn now_s(&self) -> u64 {
        (self.clock.now_ns() / 1_000_000_000).max(0) as u64
    }

    /// Every record at or below `path`, in path order (for what needs them all: a delete or a rename of them).
    fn records_under(&self, path: &str) -> io::Result<Vec<LocalRecord>> {
        let mut out = Vec::new();
        self.each_under(path, |r| {
            out.push(r);
            Ok(())
        })?;
        Ok(out)
    }

    /// The records at or below `path` after `after`, a page (at most 1000) in path order, and the path the next page
    /// starts after (`None`: none follows). A walk of a whole folder holds one page at a time.
    fn records_page(&self, path: &str, after: Option<&str>) -> io::Result<(Vec<LocalRecord>, Option<String>)> {
        let page = self.store.local_paths(path, after, 1000)?;
        let mut out = Vec::with_capacity(page.len());
        for p in &page {
            if let Some(r) = self.store.local(p)? {
                out.push(r);
            }
        }
        Ok((out, page.last().cloned()))
    }

    /// Calls `f` with every record at or below `path`, in path order, a page at a time.
    fn each_under(&self, path: &str, mut f: impl FnMut(LocalRecord) -> io::Result<()>) -> io::Result<()> {
        let mut after: Option<String> = None;
        loop {
            let (page, next) = self.records_page(path, after.as_deref())?;
            for r in page {
                f(r)?;
            }
            match next {
                Some(n) => after = Some(n),
                None => return Ok(()),
            }
        }
    }

    /// Sets `want` on every online-only file at or below `path` to what `want` says (so their needs are computed
    /// again), and gives every item there that shows something else now (on its way, kept on this device: `before` is
    /// the pins as they were) a new sequence, so the host hears of it. Returns how many online-only files changed.
    fn reflag(&mut self, path: &str, want: &dyn Fn(&str) -> bool, before: &BTreeSet<String>) -> io::Result<u64> {
        let mut n = 0;
        let mut after: Option<String> = None;
        loop {
            let (page, next) = self.records_page(path, after.as_deref())?;
            let mut batch = Batch::new(&*self.store, self.me)?;
            for r in page.into_iter().filter(ondemand::live) {
                let p = &r.file.info.path;
                let w = if r.dataless { want(p) } else { r.want };
                if w != r.want || ondemand::pinned(before, p) != ondemand::pinned(&self.pins, p) {
                    n += u64::from(w != r.want);
                    batch.reflag_local(LocalRecord { want: w, ..r });
                }
            }
            let ops = batch.finish()?;
            self.store.apply(ops)?;
            match next {
                Some(p) => after = Some(p),
                None => return Ok(n),
            }
        }
    }

    /// Keeps `path` (a file or a folder, `""` for all) on this device: its online-only files are fetched, and so is
    /// every file that arrives below it later. The driver saves the pins with the folder's settings.
    pub fn pin(&mut self, path: &str) -> Result<u64, HostError> {
        if !self.cfg.on_demand {
            return Err(HostError::NotOnDemand);
        }
        let before = self.pins.clone();
        self.pins.insert(path.to_string());
        Ok(self.reflag(path, &|_| true, &before)?)
    }

    /// No longer keeps `path` on this device. What is here stays (it can be removed with [`Self::evict`]); online-only
    /// files below it that were on their way are not fetched any more, unless another pin covers them.
    pub fn unpin(&mut self, path: &str) -> Result<u64, HostError> {
        if !self.cfg.on_demand {
            return Err(HostError::NotOnDemand);
        }
        let before = self.pins.clone();
        self.pins.remove(path);
        let pins = self.pins.clone();
        Ok(self.reflag(path, &|p| ondemand::pinned(&pins, p), &before)?)
    }

    /// Asks for the content of `path` (a file, or every file below a folder): the next pull fetches it, ahead of
    /// nothing else (an on-demand folder pulls only what is wanted). [`Self::cancel_request`] takes it back.
    pub fn request(&mut self, path: &str) -> Result<Requested, HostError> {
        if !self.cfg.on_demand {
            return Err(HostError::NotOnDemand);
        }
        let Some(rec) = self.store.local(path)?.filter(ondemand::live) else {
            return Err(HostError::NotFound(path.to_string()));
        };
        if rec.file.info.kind != FileKind::Dir && !rec.dataless {
            return Ok(Requested::Here);
        }
        let pins = self.pins.clone();
        let n = self.reflag(path, &|_| true, &pins)?;
        let mut fetching = 0u64;
        self.each_under(path, |r| {
            fetching += u64::from(r.dataless && r.want);
            Ok(())
        })?;
        Ok(if n == 0 && fetching == 0 { Requested::Here } else { Requested::Fetching(fetching) })
    }

    /// Takes back a request for `path` (a fetch the host cancelled): not fetched any more unless pinned.
    pub fn cancel_request(&mut self, path: &str) -> Result<u64, HostError> {
        if !self.cfg.on_demand {
            return Err(HostError::NotOnDemand);
        }
        let pins = self.pins.clone();
        Ok(self.reflag(path, &|p| ondemand::pinned(&pins, p), &pins)?)
    }

    /// The live children of the directory `dir` (`""`: the top), in path order.
    fn children_of(&self, dir: &str) -> io::Result<Vec<String>> {
        let prefix = if dir.is_empty() { String::new() } else { format!("{dir}/") };
        let mut out = Vec::new();
        let mut after: Option<String> = None;
        'pages: loop {
            let page = self.store.local_paths(dir, after.as_deref(), 1000)?;
            if page.is_empty() {
                return Ok(out);
            }
            for p in page {
                let Some(rest) = p.strip_prefix(&prefix).filter(|r| !r.is_empty()) else {
                    after = Some(p);
                    continue;
                };
                if let Some(slash) = rest.find('/') {
                    // A grandchild: everything below that child is skipped at once.
                    after = Some(format!("{}/\u{10FFFF}", &p[..prefix.len() + slash]));
                    continue 'pages;
                }
                if self.store.local(&p)?.is_some_and(|r| ondemand::live(&r)) {
                    out.push(p.clone());
                }
                after = Some(p);
            }
        }
    }

    /// Lets `path` go from the folders kept on this device above it (OneDrive's rule): each such pin is split, i.e.
    /// every pinned folder from the outermost one down to `path` is unpinned, and its other children (files and
    /// folders, at each level) are pinned on their own, so everything else stays kept and `path` is not. Files added
    /// to those folders later are not kept any more. A pin of `path` itself stays. Items whose flags change get a new
    /// sequence (the host hears of them). Returns whether anything changed.
    fn split_pins_above(&mut self, path: &str) -> io::Result<bool> {
        let above: Vec<String> = self.pins.iter().filter(|p| p.as_str() != path && ondemand::under(path, p)).cloned().collect();
        let Some(top) = above.iter().min_by_key(|p| p.len()).cloned() else { return Ok(false) };
        let before = self.pins.clone();
        for p in &above {
            self.pins.remove(p);
        }
        let mut dir = top.clone();
        loop {
            let rest = if dir.is_empty() { path } else { &path[dir.len() + 1..] };
            let next = match rest.find('/') {
                Some(n) => path[..path.len() - rest.len() + n].to_string(),
                None => path.to_string(),
            };
            for c in self.children_of(&dir)? {
                if c != next {
                    self.pins.insert(c);
                }
            }
            if next == path {
                break;
            }
            dir = next;
        }
        let pins = self.pins.clone();
        self.reflag(&top, &|p| ondemand::pinned(&pins, p), &before)?;
        Ok(true)
    }

    /// Removes the content of `path` (a file, or the files below a folder) from this device; the files stay, online
    /// only. A pin of a folder above `path` is split ([`Self::split_pins_above`]), so `path` can go and the rest stays
    /// kept (not when nothing below `path` can go). Kept, with the reason: files pinned themselves (the user unpins them
    /// first), and files no other device that has them is connected for: `live` are the devices connected now whose
    /// index this session brought up to date ([`ondemand::held_elsewhere`]). A file that cannot be removed (open
    /// elsewhere) stays downloaded and is reported; the others go all the same. The driver saves the pins with the
    /// folder's settings.
    pub fn evict(&mut self, path: &str, confirmed: &[HeldFile]) -> Result<Evicted, HostError> {
        self.free(path, false, confirmed)
    }

    /// What [`Self::evict`] (`unpinning`: a read-only member's delete, [`Self::host_delete`]) at `path` could free
    /// once another device confirms it holds them: the files (as recorded here), and what is kept now and why. The
    /// driver asks the devices that announce them held ([`Self::holders_of`], [`Self::holds`] on their side) and passes
    /// what they confirmed.
    ///
    /// From here until the free is over the driver answers no for them ([`Self::holds`]'s `freeing`), so two devices
    /// freeing at once never both rely on the other, whatever their ranks were when they were asked.
    pub fn free_candidates(&self, path: &str, unpinning: bool) -> Result<(Vec<HeldFile>, Evicted), HostError> {
        if !self.cfg.on_demand {
            return Err(HostError::NotOnDemand);
        }
        if !path.is_empty() && self.store.local(path)?.filter(ondemand::live).is_none() {
            return Err(HostError::NotFound(path.to_string()));
        }
        // Each as a question asks about it (its version and a digest of its content): not its chunk list.
        let (free, out) = self.evict_plan(path, unpinning, None)?;
        let held = free.into_iter().map(|r| HeldFile { content: r.file.info.content_digest(), version: r.file.info.version, path: r.file.info.path }).collect();
        Ok((held, out))
    }

    /// The devices that announce `f` held (valid, with its content, this version or a later one): the ones to ask.
    pub fn holders_of(&self, f: &HeldFile) -> io::Result<Vec<ShortId>> {
        // Ours hashed, theirs the same version unhashed (its maker's, SPEC §7G.11): its digest is our unhashed form's.
        let ours_unhashed = self.store.local(&f.path)?.filter(|l| l.file.info.content_digest() == f.content).map(|l| l.file.info.unhashed_digest());
        Ok(self
            .store
            .remote(&f.path)?
            .into_iter()
            .filter(|(d, e)| {
                let i = &e.file.info;
                !self.not_members.contains(d)
                    && !e.invalid
                    && !e.dataless
                    && !i.deleted
                    && match i.version.compare(&f.version) {
                        seedwell_sync_proto::model::Causality::Equal => {
                            ondemand::same_form(i, &f.content, None) || (i.is_unhashed() && ours_unhashed == Some(i.content_digest()))
                        }
                        seedwell_sync_proto::model::Causality::Greater => true,
                        _ => false,
                    }
            })
            .map(|(d, _)| d)
            .collect())
    }

    /// A device about to let go of its copies asks whether this one holds them now (SPEC §7G.11): yes for a file whose
    /// content this device holds (valid, not dataless) at this version or a later one, and, when this folder is on
    /// demand too, only if this device's id sorts above the asker's (so of two on-demand holders the higher never
    /// relies on the lower; a chain ends at a full device or the top on-demand one).
    ///
    /// Never from a read-only member (a change it makes is its own, never sent: the version would be held nowhere),
    /// from a folder whose marker is gone (moved to the Trash, a disk unmounted), for a file whose disk differs from
    /// its record (as the scanner reads it), or for a file this device is letting go of itself right now. The driver
    /// answers no for a folder that is not running (paused, missing).
    pub fn holds(&self, asker: ShortId, files: &[HeldFile], freeing: &dyn Fn(&str) -> bool) -> Vec<bool> {
        let ignore = self.ignore.get();
        let holder = ondemand::Holder {
            store: &*self.store,
            fs: &*self.fs,
            me: self.me,
            writer: self.signer.is_some(),
            on_demand: self.cfg.on_demand,
            freeing,
            ignore: &ignore,
        };
        holder.answer(asker, files)
    }

    /// Frees what [`Self::free_candidates`] found at `path` and another device `confirmed` it holds (asked right
    /// before); everything else is kept with the reason. A pin of a folder above `path` is split when something goes
    /// ([`Self::split_pins_above`]); `unpinning` drops the pins at or below `path` too.
    pub fn free(&mut self, path: &str, unpinning: bool, confirmed: &[HeldFile]) -> Result<Evicted, HostError> {
        if !self.cfg.on_demand {
            return Err(HostError::NotOnDemand);
        }
        if !path.is_empty() && self.store.local(path)?.filter(ondemand::live).is_none() {
            return Err(HostError::NotFound(path.to_string()));
        }
        // What can go is judged first, pins above `path` left out (they are split for it): when nothing can, the pins
        // stay as they are.
        let (free, mut out) = self.evict_plan(path, unpinning, Some(confirmed))?;
        if !free.is_empty() {
            if !self.pins.contains(path) || unpinning {
                self.split_pins_above(path)?;
            }
            if unpinning {
                let before = self.pins.clone();
                self.pins.retain(|p| !ondemand::under(p, path));
                let pins = self.pins.clone();
                self.reflag(path, &|p| ondemand::pinned(&pins, p), &before)?;
            }
        }
        self.evict_apply(free, &mut out)?;
        Ok(out)
    }

    /// The files at or below `path` whose content may go, and what is kept and why. Kept: files pinned at or below
    /// `path` (a pin above it is split instead; `unpinning`: those count for nothing either), files changed in the
    /// cache since they were recorded, and (with `confirmed`) files no other device confirmed it holds.
    fn evict_plan(&self, path: &str, unpinning: bool, confirmed: Option<&[HeldFile]>) -> io::Result<(Vec<LocalRecord>, Evicted)> {
        let mut out = Evicted::default();
        let mut free = Vec::new();
        let pins_here: BTreeSet<String> = self.pins.iter().filter(|p| !unpinning && ondemand::under(p, path)).cloned().collect();
        let confirmed: Option<std::collections::HashMap<&str, &HeldFile>> = confirmed.map(|c| c.iter().map(|h| (h.path.as_str(), h)).collect());
        self.each_under(path, |r| {
            let i = &r.file.info;
            if i.kind != FileKind::File || i.deleted || r.dataless || r.own_change() || !crate::pull::holds(&r) {
                return Ok(());
            }
            let why = if ondemand::pinned(&pins_here, &i.path) {
                Some(ondemand::KEPT_PINNED)
            } else if confirmed.as_ref().is_some_and(|c| !c.get(i.path.as_str()).is_some_and(|h| h.version == i.version && h.content == i.content_digest())) {
                Some(ondemand::NOT_HELD_ELSEWHERE)
            } else if let Ok(Some(m)) = self.fs.lstat(&i.path)
                && r.stamp != Some(crate::index::Stamp { size: m.size, mtime_ns: m.mtime_ns, ctime_ns: m.ctime_ns, inode: m.inode })
            {
                // Only the file we recorded: one changed since (not scanned yet) is a change. (A disk that cannot be
                // read now is reported when the file is removed.)
                Some(ondemand::KEPT_CHANGED)
            } else {
                None
            };
            match why {
                Some(why) => {
                    out.kept += 1;
                    out.kept_why.push((i.path.clone(), why.to_string()));
                }
                None => free.push(r),
            }
            Ok(())
        })?;
        Ok((free, out))
    }

    /// Removes the content of `free` from the cache; each record follows what happened on disk.
    fn evict_apply(&mut self, free: Vec<LocalRecord>, out: &mut Evicted) -> io::Result<()> {
        let mut gone = Vec::new();
        for r in free {
            let i = &r.file.info;
            let removed = match self.fs.lstat(&i.path) {
                Ok(Some(_)) => self.fs.remove_file(&i.path),
                Ok(None) => Ok(()),
                Err(e) => Err(e),
            };
            match removed {
                Ok(()) => {
                    out.files += 1;
                    out.bytes += i.size;
                    gone.push(LocalRecord { invalid: true, stamp: None, tier: None, dataless: true, want: false, ..r });
                }
                Err(e) => out.failed.push((i.path.clone(), e.to_string())),
            }
        }
        for chunk in gone.chunks(1000) {
            let mut batch = Batch::new(&*self.store, self.me)?;
            for r in chunk {
                batch.put_local(r.clone());
            }
            let ops = batch.finish()?;
            self.store.apply(ops)?;
        }
        Ok(())
    }

    /// A delete from the host frees the content instead (a read-only member's, [`Self::host_delete`]): the driver asks
    /// the holders first, as for an evict ([`Self::free_candidates`] with `unpinning`).
    pub fn frees_on_delete(&self) -> bool {
        self.cfg.on_demand && self.signer.is_none()
    }

    /// A host's change may be made here: a writer, a name the folder can sync. Any folder, on demand or full: the
    /// driver decides which folders a host serves (the Mac's hub serves full folders too, their place being the
    /// folder's root, SPEC §7G.11). A full folder's deletes never come this way: the hub puts them in the Trash and
    /// its scan records them, as any delete in the folder.
    fn host_check(&self, path: &str) -> Result<(), HostError> {
        if self.signer.is_none() {
            return Err(HostError::ReadOnly);
        }
        if !path.is_empty() && (validate_path(path).is_err() || crate::path::check_wire_path(path).is_err()) {
            return Err(HostError::BadName(path.to_string()));
        }
        Ok(())
    }

    /// The folders above `path` are folders or not there yet (the host makes them first), never files.
    fn host_check_parents(&self, path: &str) -> Result<(), HostError> {
        let mut at = path;
        while let Some(n) = at.rfind('/') {
            at = &at[..n];
            if self.store.local(at)?.filter(ondemand::live).is_some_and(|r| r.file.info.kind != FileKind::Dir) {
                return Err(HostError::Exists(at.to_string()));
            }
        }
        Ok(())
    }

    /// The deletes this device made through the host a moment ago (SPEC §7G.11, *Save by replace*), shared with the
    /// driver: its index sessions and the host's change feed wait for them ([`ondemand::Replacing::hold`]).
    pub fn replacing(&self) -> ondemand::Replacing {
        self.replacing.clone()
    }

    /// Why the host's change at `path` (a directory with `dir`) is one this folder does not sync, if it is: the very
    /// patterns a scan applies (the built-in list, the `.seedwellignore`, read again if it changed, this device's own).
    pub fn host_ignored(&mut self, path: &str, dir: bool) -> io::Result<Option<crate::ignore::Why>> {
        self.refresh_ignore()?;
        Ok(self.ignore.get().why(path, dir))
    }

    /// Refuses a new item or new content at a path this folder does not sync ([`HostError::Ignored`]): nothing is
    /// recorded or touched, and the host keeps it as an ordinary file of this device (SPEC §7G.11).
    pub fn host_refuse_ignored(&mut self, path: &str, dir: bool) -> Result<(), HostError> {
        match self.host_ignored(path, dir)? {
            Some(why) => Err(HostError::Ignored(format!("“{}” is not synced: {}", ondemand::name_of(path), why.words()))),
            None => Ok(()),
        }
    }

    /// Would [`Self::host_written`] take `path` (a directory with `dir`)? The driver asks before it touches the cache,
    /// so a refused change leaves nothing behind. A name the folder does not sync is [`HostError::Ignored`] (also on a
    /// read-only member: it is the host's own file either way).
    pub fn host_check_write(&mut self, path: &str, dir: bool) -> Result<(), HostError> {
        self.host_refuse_ignored(path, dir)?;
        self.host_check(path)?;
        if path.is_empty() || path.split('/').next() == Some(STATE_DIR) {
            return Err(HostError::BadName(path.to_string()));
        }
        self.host_check_parents(path)?;
        match self.store.local(path)?.filter(ondemand::live) {
            Some(r) if (r.file.info.kind == FileKind::Dir) != dir => Err(HostError::Exists(path.to_string())),
            _ => Ok(()),
        }
    }

    /// The host wrote `path` in the cache (a new file or directory, or new content): it becomes this device's
    /// version, as a scan of it would make. The driver puts the content in place first (written aside and renamed).
    pub fn host_written(&mut self, path: &str) -> Result<(), HostError> {
        self.host_written_hashed(path, None)
    }

    /// [`Self::host_written`] of a file read off the folder's lock already (`pre`, [`crate::scan::Hashed::renamed`]): a
    /// big file's content is recorded from what was read, not read again with the core held.
    pub fn host_written_hashed(&mut self, path: &str, pre: Option<crate::scan::Hashed>) -> Result<(), HostError> {
        self.host_check(path)?;
        let kind = self.fs.lstat(path)?.map(|m| m.kind);
        let reuse = match kind {
            Some(k) => self.replaced_at(path, k)?,
            None => None,
        };
        // A full folder's (the Mac's hub) waits for the folder's loop to decide over anything found gone, as
        // [`Self::scan_deferred`]; an on-demand folder's cache has no watcher whose pass would, so it decides now.
        let settle = self.cfg.on_demand;
        let scanned = self.scan_reusing(path, true, reuse, settle, pre.into_iter().collect());
        // The name is taken now (stored above): a delete there no longer waits to be announced. Not before: an
        // announcement made between would find the delete as the record there, and send it.
        self.replacing.forget(path);
        scanned?;
        self.follow_availability(&[])?;
        Ok(())
    }

    /// The file id of the item of `kind` the host deleted at `path` a moment ago, while that delete is still the record
    /// there: a new item there is that one, changed (SPEC §7G.11, *Save by replace*: same identifier, its version
    /// following the delete's, so following the deleted version too). The caller forgets the delete once the new
    /// record is stored ([`ondemand::Replacing::forget`]).
    fn replaced_at(&mut self, path: &str, kind: FileKind) -> io::Result<Option<[u8; 16]>> {
        let Some(r) = self.replacing.get(path) else { return Ok(None) };
        let still = self.store.local(path)?.is_some_and(|rec| {
            let i = &rec.file.info;
            i.deleted && i.version == r.version && i.file_id == r.file_id && i.modified_by == self.me
        });
        Ok((still && r.kind == kind).then_some(r.file_id))
    }

    /// The host made the directory `path` in the cache: it becomes this device's version. Only the directory itself is the
    /// host's: anything found below it is scanned as any scan does (content at an online-only path goes to the
    /// archive), never taken as the host's write.
    pub fn host_made_dir(&mut self, path: &str) -> Result<(), HostError> {
        self.host_check(path)?;
        self.record_dir(path)
    }

    /// Whether the directory the host adds at `path` is one another device deleted that the host kept (SPEC §7G.11,
    /// *Kept folders*): the record there is that device's delete of a directory, and the host's directory (in `place`,
    /// the host's tree, only read) holds no file this folder syncs at any depth, only names it does not sync (or
    /// nothing; a directory below counts as the same kept directory when its record is such a delete too). Then it is
    /// left as it is, as a full folder keeps such a directory: not recorded, and the delete stays the record. `None`
    /// takes it up: no such delete there (a new directory, or this device's own delete), or a synced file is in it.
    ///
    /// A kept directory is the one that was there when the delete was made: `born` gives a directory's creation time
    /// (Unix ns) in `place`, and one made after the second of the delete (its deleting device's counter, a time) is
    /// new, so it is recorded, also empty (the user's "New folder" at a name deleted long ago). Without a creation
    /// time it is taken for new as well: the user's intent wins over an empty leftover.
    pub fn host_kept_dir(&mut self, path: &str, place: &dyn Fs, born: &dyn Fn(&str) -> Option<i64>) -> Result<Option<KeptDir>, HostError> {
        let me = self.me;
        let peers_delete = move |store: &dyn IndexStore, p: &str| -> io::Result<bool> {
            let Some(r) = store.local(p)? else { return Ok(false) };
            let i = &r.file.info;
            if !(i.deleted && i.kind == FileKind::Dir && i.modified_by != me) {
                return Ok(false);
            }
            // The delete's second, by the clock of the device that made it (a version counter is a time).
            let at = i.version.get(i.modified_by);
            let before = i64::try_from(at.saturating_add(1)).unwrap_or(i64::MAX / 1_000_000_000).saturating_mul(1_000_000_000);
            Ok(born(p).is_some_and(|b| b < before))
        };
        if path.is_empty() || !peers_delete(&*self.store, path)? {
            return Ok(None);
        }
        if !place.lstat(path)?.is_some_and(|m| m.kind == FileKind::Dir && !m.other) {
            return Ok(None);
        }
        self.refresh_ignore()?;
        let ignore = self.ignore.get();
        let mut by = None;
        let mut dirs = vec![path.to_string()];
        while let Some(d) = dirs.pop() {
            for e in place.read_dir(&d)?.entries {
                let q = format!("{d}/{}", crate::path::wire_name(&e.name));
                let Some(m) = place.lstat(&q)? else { continue };
                if m.other {
                    continue;
                }
                let dir = m.kind == FileKind::Dir;
                match ignore.matches(&q, dir) {
                    Some(crate::ignore::Match { ignored: true, deletable }) => {
                        if !deletable {
                            by.get_or_insert(q);
                        }
                    }
                    _ if dir && peers_delete(&*self.store, &q)? => dirs.push(q),
                    // A synced file, or a directory new here: the directory is taken up with it.
                    _ => return Ok(None),
                }
            }
        }
        let words = match &by {
            Some(q) => crate::pull::kept_words(q),
            None => format!("\"{path}\" was deleted on another device and holds nothing that is synced; it stays on this device only"),
        };
        Ok(Some(KeptDir { by, words }))
    }

    /// Records the directory at `path` (it is on disk) as this device's version, itself only.
    fn record_dir(&mut self, path: &str) -> Result<(), HostError> {
        let Some(m) = self.fs.lstat(path)?.filter(|m| m.kind == FileKind::Dir) else {
            return Err(HostError::NotFound(path.to_string()));
        };
        let base = self.store.local(path)?.map(|r| r.file.info).filter(|b| !b.deleted || b.kind == FileKind::Dir);
        if base.as_ref().is_some_and(|b| !b.deleted && b.kind == FileKind::Dir) {
            return Ok(());
        }
        let reuse = self.replaced_at(path, FileKind::Dir)?;
        let signer = self.signer.as_ref().ok_or(HostError::ReadOnly)?;
        let info = FileInfo {
            path: path.to_string(),
            kind: FileKind::Dir,
            size: 0,
            mtime_ns: 0,
            exec: false,
            deleted: false,
            version: base.as_ref().map(|b| b.version.clone()).unwrap_or_default().bump(self.me, self.now_s()),
            modified_by: self.me,
            file_id: reuse.unwrap_or_else(|| (self.new_file_id)()),
            symlink_target: String::new(),
            conflict_of: None,
            chunks: Vec::new(),
        };
        let stamp = crate::index::Stamp { size: m.size, mtime_ns: m.mtime_ns, ctime_ns: m.ctime_ns, inode: m.inode };
        let mut batch = Batch::new(&*self.store, self.me)?;
        batch.put_local(LocalRecord { file: signer.sign(info), sequence: 0, invalid: false, stamp: Some(stamp), tier: None, dataless: false, want: false });
        let ops = batch.finish()?;
        self.store.apply(ops)?;
        // The name is taken now that the record is stored: a delete there no longer waits to be announced.
        self.replacing.forget(path);
        Ok(())
    }

    /// The user deleted `path` (and everything below it): every record there becomes a delete of this device, and
    /// the cache lets go of their content. What cannot be removed from the cache (open elsewhere) stays, with the
    /// folders above it, and is reported. On a read-only member (it cannot delete for everyone) the delete frees the
    /// content instead, as [`Self::evict`] does, after unpinning what is pinned there: [`Deleted::Freed`].
    ///
    /// On demand only: a full folder's files are the user's own, and a delete of them goes through its scan (the
    /// path a guard against mass deletes watches), never straight to the records.
    pub fn host_delete(&mut self, path: &str, confirmed: &[HeldFile]) -> Result<Deleted, HostError> {
        if !self.cfg.on_demand {
            return Err(HostError::NotOnDemand);
        }
        if self.frees_on_delete() && !path.is_empty() {
            // Pinned itself or below: unpinned; pinned by a folder above: that pin is split. Only when something can
            // go: otherwise every pin stays.
            return Ok(Deleted::Freed(self.free(path, true, confirmed)?));
        }
        self.host_check(path)?;
        if path.is_empty() {
            return Err(HostError::BadName(path.to_string()));
        }
        let recs: Vec<LocalRecord> = self.records_under(path)?.into_iter().filter(ondemand::live).collect();
        if recs.is_empty() {
            return Err(HostError::NotFound(path.to_string()));
        }
        // The cache first, deepest first: a crash after this only leaves files online only (the scan's rule).
        let mut failed: Vec<(String, String)> = Vec::new();
        let mut gone = Vec::with_capacity(recs.len());
        for r in recs.iter().rev() {
            let p = &r.file.info.path;
            // A folder with something below it that stayed stays too.
            if failed.iter().any(|(f, _)| ondemand::under(f, p)) {
                continue;
            }
            let removed = (|| -> io::Result<()> {
                match self.fs.lstat(p)? {
                    Some(m) if m.kind == FileKind::Dir => {
                        // What is left in it the host never saw (ignored, unknown, a temp): kept in the archive, never
                        // deleted for good. (What it saw went before, deepest first.)
                        for e in self.fs.read_dir(p)?.entries {
                            self.archive_untracked(&format!("{p}/{}", e.name))?;
                        }
                        self.fs.remove_dir(p)
                    }
                    Some(_) => self.fs.remove_file(p),
                    None => Ok(()),
                }
            })();
            match removed {
                Ok(()) => gone.push(r.clone()),
                Err(e) => failed.push((p.clone(), e.to_string())),
            }
        }
        let (now_s, me) = (self.now_s(), self.me);
        let signer = self.signer.as_ref().map(|s| s as &dyn crate::scan::Signer);
        let items = gone.len() as u64;
        let at = std::time::Instant::now();
        let mut recent = Vec::with_capacity(gone.len());
        for chunk in gone.chunks(1000) {
            let mut batch = Batch::new(&*self.store, self.me)?;
            for r in chunk {
                let t = crate::scan::tombstone(signer, me, now_s, r.clone());
                let i = &t.file.info;
                recent.push((i.path.clone(), ondemand::Recent { file_id: i.file_id, kind: r.file.info.kind, version: i.version.clone(), at }));
                batch.put_local(t);
            }
            let ops = batch.finish()?;
            self.store.apply(ops)?;
        }
        // A new item at one of these paths a moment from now is the deleted one, changed (a save by replace).
        self.replacing.note_all(recent);
        // A pin of what went goes with it.
        let deleted: BTreeSet<&str> = gone.iter().map(|r| r.file.info.path.as_str()).collect();
        self.pins.retain(|p| !deleted.contains(p.as_str()));
        self.follow_availability(&[])?;
        Ok(Deleted::Deleted { items, failed })
    }

    /// Moves `at` (a file, link or folder the index does not know) into the archive, as a replaced file is kept.
    fn archive_untracked(&self, at: &str) -> io::Result<()> {
        let stamp = crate::clock::compact_stamp(self.clock.now_ns());
        let mut to = crate::conflict::archive_path(at, &stamp);
        let mut n = 2;
        while self.fs.lstat(&to)?.is_some() {
            to = crate::conflict::archive_path(at, &format!("{stamp}-{n}"));
            n += 1;
        }
        let mut dir = String::new();
        for c in to.split('/').collect::<Vec<_>>().split_last().map_or(&[][..], |(_, d)| d) {
            if !dir.is_empty() {
                dir.push('/');
            }
            dir.push_str(c);
            if self.fs.lstat(&dir)?.is_none() {
                self.fs.create_dir(&dir)?;
            }
        }
        self.fs.rename(at, &to)
    }

    /// Where the host's new content for `path` goes (`base`: the item's `content_version` the user's edit started
    /// from; `None`: a new file). Content, not metadata: a rename or a new version with the same content (a merge, an
    /// absorbed delete) is no conflict. `path` itself, unless the item moved on since (another device's
    /// version arrived first) or a new file's path is taken now: then a conflict copy, named as a full folder names
    /// one (`device`: this device's name), and the version there stays. Checked as [`Self::host_check_write`].
    pub fn host_target(&mut self, path: &str, base: Option<&str>, device: &str) -> Result<String, HostError> {
        self.host_check_write(path, false)?;
        let Some(r) = self.store.local(path)?.filter(ondemand::live) else { return Ok(path.to_string()) };
        if base.is_some_and(|b| b == ondemand::content_version(&r.file.info)) {
            return Ok(path.to_string());
        }
        let stamp = crate::clock::utc_stamp(self.clock.now_ns());
        for n in 1.. {
            let copy = crate::conflict::conflict_path(path, device, &stamp, n);
            if self.store.local(&copy)?.filter(ondemand::live).is_none() && self.fs.lstat(&copy)?.is_none() {
                return Ok(copy);
            }
        }
        unreachable!("a free conflict copy name")
    }

    /// The host's feed names `path` again, without a new version: what the host shows of it is to be looked at anew
    /// (its file there holds content that is recorded elsewhere now, SPEC §7G.11).
    pub fn host_show(&mut self, path: &str) -> io::Result<()> {
        let mut batch = Batch::new(&*self.store, self.me)?;
        batch.shown(path);
        let ops = batch.finish()?;
        self.store.apply(ops)
    }

    /// The host's content for `path` was written at `copy` (a conflict copy, [`Self::host_target`]): recorded as
    /// this device's new file, a conflict copy of `path`. The host's feed names `path` again too: the host's file
    /// there holds the content now at `copy`, so the host lets go of it (it is stale, SPEC §7G.11) and shows the
    /// version at `path`.
    pub fn host_written_copy(&mut self, copy: &str, path: &str) -> Result<(), HostError> {
        self.host_written_copy_hashed(copy, path, None)
    }

    /// [`Self::host_written_copy`] of a file read off the folder's lock already ([`Self::host_written_hashed`]).
    pub fn host_written_copy_hashed(&mut self, copy: &str, path: &str, pre: Option<crate::scan::Hashed>) -> Result<(), HostError> {
        self.host_written_hashed(copy, pre)?;
        let Some(r) = self.store.local(copy)?.filter(|r| ondemand::live(r) && r.file.info.conflict_of.is_none()) else { return Ok(()) };
        let signer = self.signer.as_ref().ok_or(HostError::ReadOnly)?;
        let info = FileInfo { conflict_of: Some(path.to_string()), ..r.file.info.clone() };
        let mut batch = Batch::new(&*self.store, self.me)?;
        batch.put_local(LocalRecord { file: signer.sign(info), ..r });
        if self.cfg.on_demand {
            batch.shown(path);
        }
        let ops = batch.finish()?;
        self.store.apply(ops)?;
        Ok(())
    }

    /// Would [`Self::host_rename`] take `from` → `to`? Returns the records that move. The driver asks before it
    /// touches the cache.
    pub fn host_check_rename(&self, from: &str, to: &str) -> Result<Vec<LocalRecord>, HostError> {
        self.rename_check(from, to)
    }

    /// Where a rename to `to` lands: on a disk that folds case, the folders above it as they are named already (in the
    /// index, else on disk), so the renamed records name them as the disk does; its last name as asked.
    pub fn rename_target(&self, to: &str) -> io::Result<String> {
        let Some((dirs, leaf)) = to.rsplit_once('/').filter(|_| self.cfg.case_insensitive) else { return Ok(to.to_string()) };
        let mut at = String::new();
        for c in dirs.split('/') {
            let lower = c.to_lowercase();
            let recorded = self.children_of(&at)?.into_iter().find(|p| p.rsplit('/').next().is_some_and(|n| n.to_lowercase() == lower));
            let name = match recorded {
                Some(p) => p.rsplit('/').next().unwrap_or(c).to_string(),
                None => match self.fs.read_dir(&at) {
                    Ok(l) => l.entries.into_iter().map(|e| e.name).find(|n| n.to_lowercase() == lower).unwrap_or_else(|| c.to_string()),
                    Err(_) => c.to_string(),
                },
            };
            if !at.is_empty() {
                at.push('/');
            }
            at.push_str(&name);
        }
        Ok(format!("{at}/{leaf}"))
    }

    /// The checks of a rename (here or for a peer): a writer, names this folder can sync, `to` not inside `from` nor
    /// taken, the folders above `to` folders. Returns the records that move.
    fn rename_check(&self, from: &str, to: &str) -> Result<Vec<LocalRecord>, HostError> {
        self.rename_check_onto(from, to, false)
    }

    /// [`Self::rename_check`]; `replacing`: what is at `to` is about to go (checked by the caller).
    fn rename_check_onto(&self, from: &str, to: &str, replacing: bool) -> Result<Vec<LocalRecord>, HostError> {
        if self.signer.is_none() {
            return Err(HostError::ReadOnly);
        }
        for p in [from, to] {
            if p.is_empty() || validate_path(p).is_err() || crate::path::check_wire_path(p).is_err() || p.split('/').next() == Some(STATE_DIR) {
                return Err(HostError::BadName(p.to_string()));
            }
        }
        if ondemand::under(to, from) {
            return Err(HostError::BadName(to.to_string()));
        }
        let recs: Vec<LocalRecord> = self.records_under(from)?.into_iter().filter(ondemand::live).collect();
        if recs.is_empty() {
            return Err(HostError::NotFound(from.to_string()));
        }
        self.host_check_parents(to)?;
        if replacing {
            return Ok(recs);
        }
        if self.store.local(to)?.is_some_and(|r| ondemand::live(&r)) {
            return Err(HostError::Exists(to.to_string()));
        }
        // A case-only rename on a case-insensitive disk finds `from` at `to`: the same file, which is fine.
        if let Some(t) = self.fs.lstat(to)?
            && !self.fs.lstat(from)?.is_some_and(|f| f.inode == t.inode)
        {
            return Err(HostError::Exists(to.to_string()));
        }
        Ok(recs)
    }

    /// This device holds every one of `recs` (SPEC §7G.11: a device records a version only if it holds its bytes): valid,
    /// its content on disk as recorded (a folder: there).
    fn holds_all(&self, recs: &[LocalRecord]) -> io::Result<bool> {
        for r in recs {
            let i = &r.file.info;
            let Some(m) = self.fs.lstat(&i.path)? else { return Ok(false) };
            let held = match i.kind {
                FileKind::Dir => m.kind == FileKind::Dir,
                _ => {
                    !r.dataless
                        && !r.invalid
                        && crate::pull::holds(r)
                        && r.stamp == Some(crate::index::Stamp { size: m.size, mtime_ns: m.mtime_ns, ctime_ns: m.ctime_ns, inode: m.inode })
                }
            };
            if !held {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// What a rename of `from` is of here: a digest of every live record's path and version there, for the device that
    /// holds them to check it renames what this one saw ([`Self::rename_for_peer`]).
    pub fn rename_seen(&self, from: &str) -> io::Result<[u8; 32]> {
        let mut h = Seen::default();
        self.each_under(from, |r| {
            if ondemand::live(&r) {
                h.add(&r);
            }
            Ok(())
        })?;
        Ok(h.finish())
    }

    /// The devices that announce every live record at or below `from` held, at the version this device has (valid,
    /// with the content, not deleted): those that can rename it ([`Self::rename_for_peer`]). Full devices first.
    pub fn rename_holders(&self, from: &str) -> io::Result<Vec<ShortId>> {
        let mut holders: Option<BTreeMap<ShortId, bool>> = None;
        self.each_under(from, |r| {
            let i = &r.file.info;
            if !ondemand::live(&r) || holders.as_ref().is_some_and(BTreeMap::is_empty) {
                return Ok(());
            }
            let here: BTreeMap<ShortId, bool> = self
                .store
                .remote(&i.path)?
                .into_iter()
                .filter(|(d, e)| !self.not_members.contains(d) && !e.invalid && !e.dataless && !e.file.info.deleted && e.file.info.version == i.version)
                .map(|(d, e)| (d, e.on_demand))
                .collect();
            holders = Some(match holders.take() {
                None => here,
                Some(h) => h.into_iter().filter(|(d, _)| here.contains_key(d)).collect(),
            });
            Ok(())
        })?;
        let mut out: Vec<(ShortId, bool)> = holders.unwrap_or_default().into_iter().collect();
        out.sort_by_key(|(d, on_demand)| (*on_demand, *d));
        Ok(out.into_iter().map(|(d, _)| d).collect())
    }

    /// The user renamed or moved `from` to `to` (and everything below it): the same files under their new names, as
    /// versions of this device (their file ids kept, so the host's items keep their identifiers), and deletes of the
    /// old names. Only when this device holds every file there (a version is recorded only by a device that holds its
    /// bytes): otherwise [`HostError::NeedsHolder`], and the driver asks a device that holds them to rename them
    /// ([`Self::rename_for_peer`] there).
    pub fn host_rename(&mut self, from: &str, to: &str) -> Result<u64, HostError> {
        let to = &self.rename_target(to)?;
        let recs = self.host_check_rename(from, to)?;
        let dir = recs.first().is_some_and(|r| r.file.info.kind == FileKind::Dir);
        if let Some(why) = self.host_ignored(to, dir)? {
            // Never a record at a name this folder does not sync: a rename onto one leaves the folder
            // ([`Self::host_leave`], asked first). Refused as a name, never "ignored", which tells the host the item left.
            return Err(HostError::BadName(format!("{to} ({})", why.words())));
        }
        if !self.holds_all(&recs)? {
            return Err(HostError::NeedsHolder);
        }
        self.rename_held(from, to, recs, true)
    }

    /// [`Self::host_rename`] onto `to`, whose file left the folder's place a moment ago while its record still says it is
    /// there (the Finder's *Replace* through the hub: the old file went to the Trash, and the folder's decision over that
    /// delete is still to come): the moved item takes the name, as an edit of it (the record there follows the old one's
    /// version), so no delete is recorded here. Refused when `to` is a delete held for the user (its record is the user's
    /// to decide on), a directory, or anything is at `to` on disk.
    pub fn host_rename_onto_gone(&mut self, from: &str, to: &str) -> Result<u64, HostError> {
        let to = &self.rename_target(to)?;
        if self.held.iter().any(|h| crate::index::under(to, h)) || self.fs.lstat(to)?.is_some() {
            return Err(HostError::Exists(to.to_string()));
        }
        if self.store.local(to)?.is_some_and(|r| r.file.info.kind == FileKind::Dir) {
            return Err(HostError::Exists(to.to_string()));
        }
        let recs = self.rename_check_onto(from, to, true)?;
        let dir = recs.first().is_some_and(|r| r.file.info.kind == FileKind::Dir);
        if dir || recs.len() != 1 {
            return Err(HostError::Exists(to.to_string()));
        }
        if let Some(why) = self.host_ignored(to, false)? {
            return Err(HostError::BadName(format!("{to} ({})", why.words())));
        }
        if !self.holds_all(&recs)? {
            return Err(HostError::NeedsHolder);
        }
        self.rename_held(from, to, recs, true)
    }

    /// The host renamed or moved `from` onto `to`, a name this folder does not sync, if it is (`Ok(None)` when it is
    /// not: an ordinary rename, [`Self::host_rename`]). The item leaves the folder as a full folder sees a file renamed to
    /// such a name: it is deleted, on every device ([`Self::host_delete`]), and its content stays the host's, an
    /// ordinary file of this device (SPEC §7G.11). Only when that content is here: every file there held, as recorded
    /// (`held`, for a folder whose content is in the host's placeholders: in its placeholder); otherwise nothing changes
    /// ([`HostError::IgnoredNotHere`]). Returns the words for the host's log. The delete counts as one of the host's
    /// a moment ago (a new file at `from` is that item, changed), and a later delete of the file that left, as the
    /// host saw it then, is the host letting go of it ([`Self::host_left`]).
    pub fn host_leave(&mut self, from: &str, to: &str, held: Option<&dyn Fn(&str) -> bool>) -> Result<Option<String>, HostError> {
        if !self.cfg.on_demand {
            return Err(HostError::NotOnDemand);
        }
        // The new name first, as the rename would land (on a disk that folds case, the folders above it as recorded):
        // an ordinary rename reads nothing more here.
        let to = &self.rename_target(to)?;
        let dir = self.store.local(from)?.filter(ondemand::live).is_some_and(|r| r.file.info.kind == FileKind::Dir);
        let Some(why) = self.host_ignored(to, dir)? else { return Ok(None) };
        self.host_check(from)?;
        let recs: Vec<LocalRecord> = self.records_under(from)?.into_iter().filter(ondemand::live).collect();
        if from.is_empty() || recs.is_empty() {
            return Err(HostError::NotFound(from.to_string()));
        }
        let (from_name, to_name) = (ondemand::name_of(from), ondemand::name_of(to));
        let in_place = |r: &LocalRecord| r.file.info.kind != FileKind::File || held.is_none_or(|h| h(&r.file.info.path));
        if !self.holds_all(&recs)? || !recs.iter().all(in_place) {
            return Err(HostError::IgnoredNotHere(format!(
                "“{to_name}” is not synced ({}), so “{from_name}” would stay on this device only, and it is not on this device yet: download it first",
                why.words()
            )));
        }
        let files: Vec<(String, [u8; 16], String)> = recs
            .iter()
            .filter(|r| r.file.info.kind == FileKind::File)
            .map(|r| (r.file.info.path.clone(), r.file.info.file_id, ondemand::content_version(&r.file.info)))
            .collect();
        match self.host_delete(from, &[])? {
            Deleted::Deleted { failed, .. } if !failed.is_empty() => {
                let (p, e) = &failed[0];
                return Err(HostError::Io(io::Error::other(format!("{p}: {e}"))));
            }
            _ => {}
        }
        let mut left = Vec::with_capacity(files.len());
        for (p, fid, cv) in files {
            if let Some(t) = self.store.local(&p)?.filter(|t| t.file.info.deleted && t.file.info.file_id == fid) {
                left.push((fid, t.file.info.version, cv));
            }
        }
        self.replacing.note_left(left);
        Ok(Some(format!(
            "“{to_name}” is not synced ({}): “{from_name}” left the folder, deleted on every device, and stays on this device as an ordinary file",
            why.words()
        )))
    }

    /// Whether the host's delete of the live file at `path`, as it saw it (`content_version`), is of a file that left the
    /// folder under a name it does not sync ([`Self::host_leave`]) and whose place a new file has taken since (a save
    /// by replace): the host letting go of that file, not a delete of the item there now. Taken once.
    pub fn host_left(&self, path: &str, content_version: &str) -> io::Result<bool> {
        let Some(r) = self.store.local(path)?.filter(ondemand::live) else { return Ok(false) };
        Ok(self.replacing.take_left(r.file.info.file_id, &r.file.info.version, content_version))
    }

    /// The user keeps the file `from` in place of the file `to` (a conflict resolved for its copy): `to` goes to the
    /// archive and is deleted, then `from` takes its name. Both must be files held here; everything is checked before
    /// anything changes, so a refusal leaves both as they were.
    pub fn host_replace(&mut self, from: &str, to: &str) -> Result<u64, HostError> {
        self.host_check(to)?;
        let target = self.store.local(to)?.filter(ondemand::live).ok_or_else(|| HostError::NotFound(to.to_string()))?;
        let recs = self.rename_check_onto(from, to, true)?;
        if target.file.info.kind != FileKind::File || recs.len() != 1 || recs[0].file.info.kind != FileKind::File {
            return Err(HostError::Exists(to.to_string()));
        }
        if !self.holds_all(&recs)? || !self.holds_all(std::slice::from_ref(&target))? {
            return Err(HostError::NeedsHolder);
        }
        self.archive_untracked(to)?;
        let signer = self.signer.as_ref().map(|s| s as &dyn crate::scan::Signer);
        let gone = crate::scan::tombstone(signer, self.me, self.now_s(), target);
        let mut batch = Batch::new(&*self.store, self.me)?;
        batch.put_local(gone);
        let ops = batch.finish()?;
        self.store.apply(ops)?;
        self.rename_held(from, to, recs, true)
    }

    /// Another device (a writer, checked by the driver) asks this one, which holds the files, to rename `from` to `to`,
    /// as it saw them (`seen`, its [`Self::rename_seen`]): done here as an ordinary rename under this device's key, when
    /// its records are still those versions and it holds every file; refused otherwise ([`HostError::Changed`],
    /// [`HostError::NeedsHolder`]). Its pins stay as they are, as with any other device's rename.
    pub fn rename_for_peer(&mut self, from: &str, to: &str, seen: &[u8; 32]) -> Result<u64, HostError> {
        let to = &self.rename_target(to)?;
        let recs = self.rename_check(from, to)?;
        let mut h = Seen::default();
        recs.iter().for_each(|r| h.add(r));
        if h.finish() != *seen {
            return Err(HostError::Changed(from.to_string()));
        }
        if !self.holds_all(&recs)? {
            return Err(HostError::NeedsHolder);
        }
        self.rename_held(from, to, recs, false)
    }

    /// Renames what this device holds (checked): on disk, the folders above `to` made and recorded where missing, then
    /// each new name stored with its old name's delete, so nothing ever reads both live.
    fn rename_held(&mut self, from: &str, to: &str, recs: Vec<LocalRecord>, pins: bool) -> Result<u64, HostError> {
        let mut at = String::new();
        let parents: Vec<&str> = to.split('/').collect();
        for c in &parents[..parents.len() - 1] {
            if !at.is_empty() {
                at.push('/');
            }
            at.push_str(c);
            if self.fs.lstat(&at)?.is_none() {
                self.fs.create_dir(&at)?;
            }
            if self.store.local(&at)?.filter(ondemand::live).is_none() {
                self.record_dir(&at)?;
            }
        }
        self.fs.rename(from, to)?;
        let (now_s, me) = (self.now_s(), self.me);
        let signer = self.signer.as_ref().ok_or(HostError::ReadOnly)?;
        let mut pairs = Vec::with_capacity(recs.len());
        for r in &recs {
            let i = &r.file.info;
            let path = format!("{to}{}", &i.path[from.len()..]);
            let base = self.store.local(&path)?.map(|b| b.file.info.version);
            let version = base.unwrap_or_default().bump(me, now_s);
            // Still a conflict copy only under a conflict copy's name of the same original (moved along with it, when
            // its folder is); renamed to anything else it is an ordinary file. (A full folder's scanner keeps no
            // conflict across a rename at all: the new path is a new file to it.)
            let conflict_of = i.conflict_of.as_ref().map(|o| if ondemand::under(o, from) { format!("{to}{}", &o[from.len()..]) } else { o.clone() });
            let conflict_of = conflict_of.filter(|o| crate::conflict::parse_conflict(&path).is_some_and(|c| c.original == *o));
            let info = FileInfo { path: path.clone(), version, modified_by: me, conflict_of, ..i.clone() };
            let stamp = if i.kind == FileKind::Dir { None } else { self.fs.lstat(&path)?.and_then(|m| restamped(r.stamp, &m)) };
            let new = LocalRecord { file: signer.sign(info), sequence: 0, invalid: false, stamp, tier: r.tier, dataless: false, want: false };
            pairs.push((new, crate::scan::tombstone(Some(signer), me, now_s, r.clone())));
        }
        let n = pairs.len() as u64;
        for chunk in pairs.chunks(500) {
            let mut batch = Batch::new(&*self.store, self.me)?;
            for (new, old) in chunk {
                batch.put_local(new.clone());
                batch.put_local(old.clone());
            }
            let ops = batch.finish()?;
            self.store.apply(ops)?;
        }
        // A name a delete made through the host freed a moment ago is this item's now (its file id stays the renamed
        // item's: the host names it so; its version follows the delete's, so the history there goes on). Forgotten
        // once stored, so the delete is never announced before the record that replaces it.
        for (new, _) in &pairs {
            self.replacing.forget(&new.file.info.path);
        }
        self.follow_availability(&[])?;
        if pins {
            self.move_pins(from, to);
        }
        Ok(n)
    }

    /// Pins move with a rename the user made here: what was kept is kept under its new name. (The driver saves them.)
    pub fn move_pins(&mut self, from: &str, to: &str) {
        let moved: Vec<String> = self.pins.iter().filter(|p| ondemand::under(p, from)).cloned().collect();
        for p in moved {
            self.pins.remove(&p);
            self.pins.insert(format!("{to}{}", &p[from.len()..]));
        }
    }

    /// The path of an item identifier, if it names a live item.
    pub fn item_path(&mut self, id: &str) -> io::Result<Option<String>> {
        let items = self.items.get_or_insert_with(Items::default);
        items.set_not_members(&self.not_members);
        items.path_of(&*self.store, id)
    }

    /// The item at `path` (`""` is the root, a directory).
    pub fn item_at(&mut self, path: &str) -> io::Result<Option<Item>> {
        let items = self.items.get_or_insert_with(Items::default);
        items.set_not_members(&self.not_members);
        items.item_at(&*self.store, &self.pins, path)
    }

    /// The item with this identifier.
    pub fn item(&mut self, id: &str) -> io::Result<Option<Item>> {
        let items = self.items.get_or_insert_with(Items::default);
        items.set_not_members(&self.not_members);
        items.item(&*self.store, &self.pins, id)
    }

    /// A page of the children of the directory item `id` ([`Items::children`]).
    pub fn children(&mut self, id: &str, cursor: Option<&str>, limit: usize) -> io::Result<Option<Page>> {
        let items = self.items.get_or_insert_with(Items::default);
        items.set_not_members(&self.not_members);
        items.children(&*self.store, &self.pins, id, cursor, limit)
    }

    /// What changed since `anchor` ([`Items::changes`]).
    pub fn changes(&mut self, anchor: u64, limit: usize) -> io::Result<ChangePage> {
        let items = self.items.get_or_insert_with(Items::default);
        items.set_not_members(&self.not_members);
        items.changes(&*self.store, &self.pins, anchor, limit)
    }

    /// The anchor that stands for "now": [`Self::changes`] from it reports only what comes after.
    pub fn anchor(&self) -> io::Result<u64> {
        let m = self.store.meta()?;
        Ok(ondemand::anchor_of(m.index_id, m.sequence))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_renamed_file_keeps_a_stamp_only_while_it_is_the_one_recorded() {
        let old = crate::index::Stamp { size: 5, mtime_ns: 10, ctime_ns: 20, inode: 7 };
        let meta = |size, mtime_ns, inode| crate::fs::Meta { kind: FileKind::File, size, mtime_ns, ctime_ns: 30, inode, exec: false, dataless: false, other: false };
        assert_eq!(restamped(Some(old), &meta(5, 10, 7)), Some(crate::index::Stamp { ctime_ns: 30, ..old }), "renamed: new ctime");
        assert_eq!(restamped(Some(old), &meta(6, 10, 7)), None, "written meanwhile");
        assert_eq!(restamped(Some(old), &meta(5, 11, 7)), None, "touched meanwhile");
        assert_eq!(restamped(Some(old), &meta(5, 10, 8)), None, "replaced meanwhile");
        assert_eq!(restamped(None, &meta(5, 10, 7)), None);
    }
}
