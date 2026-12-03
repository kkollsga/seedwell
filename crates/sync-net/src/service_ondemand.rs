//! On-demand folders in the service (SPEC §7G.11): what a host (File Provider on the Mac, Cloud Files on Windows) and
//! the CLI call. Item queries read the index through the read-only handle, so a host listing a folder never waits for
//! a pull that holds the folder's core; changes go through the core like a scan's.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use seedwell_sync::folder::{FolderCore, HostError, RENAME_NEEDS_HOLDER, Requested};
use seedwell_sync::fs::Fs;
use seedwell_sync::index::IndexStore;
use seedwell_sync::ondemand::{ChangePage, Deleted, Evicted, Item, Page};
use seedwell_sync_proto::ids::{FolderId, ShortId};
use seedwell_sync_proto::model::STATE_DIR;
use seedwell_sync_proto::msg::{HeldFile, MAX_HOLD_FILES};

use super::{OnDemandError, SyncError, SyncHandle, invalid, lock};

/// How long a rename another device made for this one may take to arrive here.
const RENAME_ARRIVAL: Duration = Duration::from_secs(60);
/// How long past its time to live a rename request's answer may take (the rename itself, and the way back).
const RENAME_ANSWER_MARGIN: Duration = Duration::from_secs(10);
/// How long a rename whose outcome is not known is watched for, so the pins follow it if it arrives.
const RENAME_LATE_WATCH: Duration = Duration::from_secs(600);
use crate::shared::{FetchWatch, FolderShared, Freeing};
use crate::status::FolderStatus;

/// What a fetch brought: where the content is in the cache (the host copies it into place), and, for a folder, its
/// files no device can give (not waited for).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fetched {
    /// The content in the cache.
    pub path: PathBuf,
    /// Files below a folder no device can give right now.
    pub unavailable: Vec<String>,
}

/// What a fetch that waited found ([`SyncHandle::od_fetch_wait`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchWait {
    /// It is here.
    Here(Fetched),
    /// Still on its way.
    Coming {
        /// The connected devices it comes from (their names; none while devices may still be coming up, or while its
        /// request is still on its way to the folder's busy core: a pull round holds it, and on a slow disk the
        /// request's own commit can outlast a short wait).
        from: Vec<String>,
        /// A folder's files no device can give right now (not waited for).
        unavailable: Vec<String>,
    },
}

/// How long sessions may take to come up (after the service starts, the network changes or a session begins) before a
/// fetch whose content no connected device has gives up (SPEC §7G.11).
pub const FETCH_GRACE: Duration = Duration::from_secs(3);
/// How long a fetch may get none of the content from the connected devices that have it before it gives up.
pub const FETCH_STALL: Duration = Duration::from_secs(30);
/// A fetch nobody waited on for this long counts its [`FETCH_STALL`] anew when it is waited on again.
const FETCH_FORGOTTEN: Duration = Duration::from_secs(2);

/// Where a fetch stands ([`SyncHandle::fetch_state`]).
#[derive(Default)]
struct FetchState {
    /// Everything is here (but the files no device can give).
    here: bool,
    /// Something not here is still asked for.
    wanted: bool,
    /// Files here (below a folder): one more counts as getting further.
    here_count: u64,
    /// Every file asked for and not here has all its bytes here already, waiting for the pull round that places and
    /// records it (none from the devices that have it is to come any more).
    recording: bool,
    /// This device, not the devices that have it, holds the whole fetch up now ([`Waits::held_here`]): no stall is
    /// counted meanwhile.
    held_here: bool,
    /// How far the lanes the fetch's files are in got: for a lane its files wait their turn in, the batches it took
    /// and the bytes of the batch it runs (from whichever devices); for the builds' lane, with a file of it queued or
    /// running there, the local parts its builds got through ([`seedwell_sync::lazy::Streams::local_steps`]). A lane
    /// that gets nowhere does not change it.
    queue_mark: (u64, u64, u64),
    /// The devices that hold what is asked for and is not here.
    holders: std::collections::BTreeSet<ShortId>,
    /// Files no device can give right now.
    unavailable: Vec<String>,
    /// What its files wait on.
    waits: Waits,
    /// Where its files not here are, for a give-up to say.
    places: Places,
    /// The pass owed to its request when read: how many pull passes had begun when the core took it, and how many were
    /// over then.
    pass: Option<(u64, u64)>,
}

/// The kinds of place a file a fetch waits for can be in ([`Places`]).
const PLACES: [&str; 8] = [
    "coming in the builds' batch",
    "coming in the streams' batch",
    "whole in a running batch",
    "whole, to place",
    "queued in the builds' lane",
    "queued in the streams' lane",
    "in no lane",
    "placed since its record was read",
];

/// Where the files a fetch waits for are, by kind ([`PLACES`]): how many, and the first few.
#[derive(Default)]
struct Places([(u64, Vec<String>); PLACES.len()]);

impl Places {
    fn add(&mut self, kind: usize, path: &str) {
        let (n, first) = &mut self.0[kind];
        *n += 1;
        if first.len() < 3 {
            first.push(path.to_string());
        }
    }
}

/// What the files a fetch waits for wait on ([`SyncHandle::fetch_state`]), by where each is now. Lanes: `[builds, streams]`.
#[derive(Clone, Copy, Debug, Default)]
struct Waits {
    /// A file not finished waits on the devices: its job runs in a lane's batch (its bytes asked), or it is in no lane
    /// and no pass this device owes it is pending (a job cut off, waiting for the pull's retry; or the ignore file's).
    on_devices: bool,
    /// A file not finished is in no lane, and a pull pass begun after the fetch's request is not over yet: the pass
    /// that queues its job is this device's work.
    pass_pending: bool,
    /// A file has all its bytes here, out of every lane's batch: it waits for the round that places it.
    to_place: bool,
    /// Per lane: a file not finished waits its turn there.
    queued: [bool; 2],
    /// Per lane: its batch has every byte and is only ending (its flushes).
    ending: [bool; 2],
    /// The folder is paused: nothing goes on there, nothing is this device's wait.
    paused: bool,
}

impl Waits {
    /// This device alone holds the fetch up: no file of it waits on the devices, and something it waits for is this
    /// device's own work going on (a pass that queues its jobs, a file to place, a batch ending in a lane its files
    /// wait in). A batch ending in a lane none of its files wait in, or a file to place, never hides a file that waits
    /// on a device.
    fn held_here(&self) -> bool {
        !self.paused && !self.on_devices && (self.pass_pending || self.to_place || (0..2).any(|k| self.queued[k] && self.ending[k]))
    }
}

/// How far a fetch of one file is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FetchProgress {
    /// Bytes on this device so far.
    pub done: u64,
    /// The file's size.
    pub total: u64,
    /// The content is here (the fetch is over).
    pub here: bool,
    /// Asked for and on its way (false: online only, not asked for, or here).
    pub fetching: bool,
}

fn host_err(e: HostError) -> SyncError {
    match e {
        HostError::Io(e) => SyncError::Io(e),
        HostError::NotOnDemand => super::on_demand(OnDemandError::NotOnDemand, e.to_string()),
        HostError::NotFound(_) => super::on_demand(OnDemandError::NoItem, e.to_string()),
        HostError::Changed(_) => super::on_demand(OnDemandError::Changed, e.to_string()),
        HostError::Ignored(_) => super::on_demand(OnDemandError::Ignored, e.to_string()),
        HostError::IgnoredNotHere(_) => super::on_demand(OnDemandError::IgnoredNotHere, e.to_string()),
        other => invalid(other.to_string()),
    }
}

/// The same error again (for a second caller): an I/O error keeps its kind and words.
fn copy_err(e: &SyncError) -> SyncError {
    match e {
        SyncError::NotFound => SyncError::NotFound,
        SyncError::OnDemand(k, why) => SyncError::OnDemand(*k, why.clone()),
        SyncError::Invalid(why) => SyncError::Invalid(why.clone()),
        SyncError::Io(e) => SyncError::Io(io::Error::new(e.kind(), e.to_string())),
    }
}

/// The newest sequence of the records at `path` and below it (deleted ones too); with `but`, of the versions another
/// device made (this device's own writes and deletes left out).
fn newest_below(store: &dyn IndexStore, path: &str, but: Option<seedwell_sync_proto::ids::ShortId>) -> io::Result<u64> {
    let mut newest = 0;
    let mut after: Option<String> = None;
    loop {
        let page = store.local_paths(path, after.as_deref(), 1000)?;
        let Some(last) = page.last().cloned() else { return Ok(newest) };
        for p in &page {
            let inside = path.is_empty() || p == path || p.strip_prefix(path).is_some_and(|r| r.starts_with('/'));
            if inside
                && let Some(r) = store.local(p)?
                && Some(r.file.info.modified_by) != but
            {
                newest = newest.max(r.sequence);
            }
        }
        after = Some(last);
    }
}

/// A path in the folder as the host names it (wire form: `/` between components, NFC).
fn check(path: &str) -> Result<(), SyncError> {
    if path.is_empty() {
        return Ok(());
    }
    seedwell_sync_proto::model::validate_path(path).map_err(|_| invalid(format!("{path:?} is not a path in the folder")))?;
    seedwell_sync::path::check_wire_path(path).map_err(|_| invalid(format!("{path:?} is not a path in the folder")))
}

fn abs(root: &Path, path: &str) -> PathBuf {
    path.split('/').filter(|c| !c.is_empty()).fold(root.to_path_buf(), |p, c| p.join(c))
}

impl SyncHandle {
    fn on_demand_folder(&self, id: &FolderId) -> Result<Arc<FolderShared>, SyncError> {
        let f = self.inner.ctx.registry.folder(id).ok_or(SyncError::NotFound)?;
        if !f.on_demand {
            return Err(super::on_demand(OnDemandError::NotOnDemand, "the folder is not on demand"));
        }
        Ok(f)
    }

    /// A folder a host may show, on demand or full (SPEC §7G.11): the Mac's hub shows a full folder as a real folder whose
    /// items are its index's and whose content is at its place (the folder's root), so the host's reads and writes of
    /// one go through the calls an on-demand folder's do. What only an on-demand folder has (fetching from devices,
    /// pins, freeing, kept in place) stays [`Self::on_demand_folder`]'s, and so does the host's delete: a full folder's
    /// files go to the Trash in the host and its scan records them.
    fn hosted_folder(&self, id: &FolderId) -> Result<Arc<FolderShared>, SyncError> {
        self.inner.ctx.registry.folder(id).ok_or(SyncError::NotFound)
    }

    /// Runs `op` on the folder's core (on a blocking thread), then tells the sessions of new local changes.
    pub(crate) async fn with_core<T: Send + 'static>(
        &self,
        f: &Arc<FolderShared>,
        op: impl FnOnce(&mut FolderCore) -> Result<T, HostError> + Send + 'static,
    ) -> Result<T, SyncError> {
        let f2 = f.clone();
        let (r, seq) = tokio::task::spawn_blocking(move || {
            let mut core = lock(&f2.core);
            let r = op(&mut core);
            // A host's change may have ended a held delete (a file put back at a held path, SPEC §7G.2): the status
            // says the hold as it is, as after the folder's own decision.
            if let Ok(held) = core.deletes_held() {
                lock(&f2.live).deletes = held;
            }
            (r, core.index_state().map(|(_, s)| s).unwrap_or(0))
        })
        .await
        .map_err(io::Error::other)?;
        f.local_seq.send_if_modified(|s| std::mem::replace(s, seq) != seq);
        r.map_err(host_err)
    }

    /// The files of a folder no device can give right now, with their sizes (SPEC §7G.11; any folder, full or on demand).
    ///
    /// Read from the index's read-only handle (never waits for the folder's core). A folder that is not running (held
    /// back) has none to say.
    pub fn unavailable(&self, id: &FolderId) -> Result<Vec<(String, u64)>, SyncError> {
        let f = self.inner.ctx.registry.folder(id).ok_or(SyncError::NotFound)?;
        Ok(f.index.view().unavailable()?)
    }

    /// The item with this identifier (`root` is the folder), or `None`.
    pub fn od_item(&self, id: &FolderId, item: &str) -> Result<Option<Item>, SyncError> {
        let f = self.hosted_folder(id)?;
        let pins = lock(&f.pins).clone();
        Ok(lock(&f.items).item(&f.index.view(), &pins, item)?)
    }

    /// The item at `path` (`""` is the folder), or `None`.
    pub fn od_item_at(&self, id: &FolderId, path: &str) -> Result<Option<Item>, SyncError> {
        check(path)?;
        let f = self.hosted_folder(id)?;
        let pins = lock(&f.pins).clone();
        Ok(lock(&f.items).item_at(&f.index.view(), &pins, path)?)
    }

    /// A page of the children of the directory item `item`, after `cursor` (the page before's `next`).
    pub fn od_children(&self, id: &FolderId, item: &str, cursor: Option<&str>, limit: usize) -> Result<Option<Page>, SyncError> {
        let f = self.hosted_folder(id)?;
        let pins = lock(&f.pins).clone();
        Ok(lock(&f.items).children(&f.index.view(), &pins, item, cursor, limit.min(1000))?)
    }

    /// What changed since `anchor`.
    pub fn od_changes(&self, id: &FolderId, anchor: u64, limit: usize) -> Result<ChangePage, SyncError> {
        let f = self.hosted_folder(id)?;
        let pins = lock(&f.pins).clone();
        lock(&f.items).changes(&f.index.view(), &pins, anchor, limit.min(1000)).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound { super::on_demand(OnDemandError::AnchorExpired, format!("anchor expired: {e}")) } else { SyncError::Io(e) }
        })
    }

    /// The anchor for "now": [`Self::od_changes`] from it reports only what comes after.
    pub fn od_anchor(&self, id: &FolderId) -> Result<u64, SyncError> {
        let f = self.hosted_folder(id)?;
        let m = f.index.view().meta()?;
        Ok(seedwell_sync::ondemand::anchor_of(m.index_id, m.sequence))
    }

    /// Where the content of `path` is on this device (in the cache; a full folder's: at its place), whether it is there
    /// or not.
    pub fn od_cache_path(&self, id: &FolderId, path: &str) -> Result<PathBuf, SyncError> {
        check(path)?;
        Ok(abs(&self.hosted_folder(id)?.root, path))
    }

    /// Asks for the content of `path` (a file, or every file below a folder) without waiting for it.
    pub async fn od_request(&self, id: &FolderId, path: &str) -> Result<Requested, SyncError> {
        check(path)?;
        let f = self.hosted_folder(id)?;
        // A full folder holds every file at its place: nothing is asked of any device.
        if !f.on_demand {
            return Self::full_here(&f, path).map(|_| Requested::Here);
        }
        // Kept in place, and asked for again: its placeholder lost the content behind the core's back.
        self.od_lost_in_place(&f, path).await?;
        let p = path.to_string();
        let r = self.with_core(&f, move |c| c.request(&p)).await?;
        if matches!(r, Requested::Fetching(_)) {
            f.remote_changed.notify_one();
        }
        Ok(r)
    }

    /// Takes a request back (the host cancelled the fetch); what is pinned stays wanted.
    pub async fn od_cancel(&self, id: &FolderId, path: &str) -> Result<(), SyncError> {
        check(path)?;
        let f = self.hosted_folder(id)?;
        // A full folder's fetch asked nothing of anyone: nothing to take back.
        if !f.on_demand {
            return Ok(());
        }
        // A request still on its way to the core is not made (the core may run it after this cancel).
        lock(&f.fetches).requesting.remove(path);
        let p = path.to_string();
        self.with_core(&f, move |c| c.cancel_request(&p)).await?;
        Ok(())
    }

    /// Fetches `path` (a file, or every file below a folder) and waits until it is here, at most `timeout`. Returns
    /// where it is in the cache: the host copies it into place (a clone on APFS costs nothing).
    /// A folder's files no device can give are not waited for: they are reported (`unavailable`). Still on its way when
    /// `timeout` ends, or given up ([`Self::od_fetch_wait`]): [`OnDemandError::NotHereYet`].
    pub async fn od_fetch(&self, id: &FolderId, path: &str, timeout: Duration) -> Result<Fetched, SyncError> {
        match self.od_fetch_wait(id, path, timeout).await? {
            FetchWait::Here(f) => Ok(f),
            FetchWait::Coming { .. } => Err(super::on_demand(OnDemandError::NotHereYet, format!("{path}: still on its way"))),
        }
    }

    /// Fetches `path` (a file, or every file below a folder) and waits for it at most `wait` (SPEC §7G.11): here
    /// ([`FetchWait::Here`]), or still coming from the connected devices that have it ([`FetchWait::Coming`]: ask again
    /// to wait on). The caller keeps no timer: the fetch gives up itself, with [`OnDemandError::NotHereYet`], and takes
    /// its request back (what is pinned stays wanted), as soon as
    /// - no connected device has the content and none may be coming up: past [`FETCH_GRACE`] after the service
    ///   started, the network changed or the last session began (sessions come up, link their folders, send their
    ///   index);
    /// - or it got no further for [`FETCH_STALL`] while it was waited on. The stall clock starts again whenever
    ///   - its mark moves: bytes from the connected devices that hold what is left of it; a file of it here; for a lane
    ///     a file of it waits its turn in, the lane taking another batch or bytes of the batch it runs coming (from
    ///     whichever devices); for the builds' lane with a file of it queued or running, a build getting through its
    ///     local part (a virus scanner reading each of hundreds of files);
    ///   - or this device alone holds it up: no file of it not yet whole runs in a lane's batch, nor is in no lane
    ///     while no pass is owed to it; and a pull pass begun after its request is not over (its jobs are not queued
    ///     yet), or a file of it with every byte waits for the round that places it, or a lane a file of it waits its
    ///     turn in runs a batch that has every byte and is only ending (its flushes: seconds for many small files on a
    ///     slow disk or under a virus scanner).
    ///
    ///   None of these hides a device that stopped sending for ever. Bytes, files here and local parts are each
    ///   finite work, done once per job, and the pull's retries of a job come further and further apart (up to 5
    ///   minutes, past [`FETCH_STALL`]). A file that waits on a device (its bytes asked in a running batch, or out of
    ///   every lane and owed no pass, as a job cut off and waiting for the pull's retry) keeps the second rule off,
    ///   so a file to place or a batch ending elsewhere never covers it; a batch ending counts only in a lane the
    ///   fetch's files wait in, and its queue moves on once it ended. A pass owed to a request is one pass, no longer
    ///   owed once a file of the fetch is seen in a lane (its jobs are queued: one cut off later waits on the devices),
    ///   and passes always come (the request wakes one, a file still needed sets the retry). Local parts count only
    ///   the builds' lane's (not the ignore file's job, which runs beside the lanes). A lane whose batch is stuck on a
    ///   device that sends nothing moves neither mark nor ending, so a file queued behind it gives up too; that batch
    ///   itself ends within the requests' timeout.
    ///
    /// The hosts rely on it: Windows' Cloud Files cancels a fetch that reports nothing for 60 s, and Explorer shows a
    /// give-up as an error; a folder of many small files fetched in batches must answer coming while its later batches
    /// wait their turn.
    ///
    /// Never while all of it is here and waits for the pull round that places and records it (a stream that ended, a
    /// build with no chunk left: [`seedwell_sync::lazy::Streams::finished`]): that answers coming until the record is
    /// committed, then here, whether the device it came from is still connected or not. A paused folder places nothing,
    /// so there the usual rules apply.
    ///
    /// A version no device can give at all is [`OnDemandError::Unavailable`] at once.
    ///
    /// Returns within about `wait` whatever the folder's core is doing: the core is needed only to make the request,
    /// and a pull round holds it while it downloads (a whole window of files, minutes on a slow link). A request that
    /// stands already (every file not here is wanted) is not made again; one that has to be made is waited for until
    /// `wait` ends and then left to go in by itself ([`FetchWait::Coming`]; the next call waits on it without giving
    /// up). How far the file is meanwhile: [`Self::od_progress`].
    pub async fn od_fetch_wait(&self, id: &FolderId, path: &str, wait: Duration) -> Result<FetchWait, SyncError> {
        let end = Instant::now() + wait;
        // A full folder: here at its place, at once; never asked of a device, never waited for.
        if let Some(f) = self.inner.ctx.registry.folder(id).filter(|f| !f.on_demand) {
            check(path)?;
            return Ok(FetchWait::Here(Fetched { path: Self::full_here(&f, path)?, unavailable: Vec::new() }));
        }
        // A version no device can give is not waited for.
        if self.od_item_at(id, path)?.is_some_and(|i| i.state == seedwell_sync::ondemand::ItemState::Unavailable) {
            return Err(super::on_demand(OnDemandError::Unavailable, format!("{path}: {}", seedwell_sync::ondemand::UNAVAILABLE)));
        }
        let f = self.on_demand_folder(id)?;
        let (ask, requesting, stands) = {
            let mut x = lock(&f.fetches);
            x.asked += 1;
            let n = x.asked;
            x.asks.insert(path.to_string(), n);
            let requesting = x.requesting.contains_key(path);
            if !requesting {
                // (A failure nobody waited on: this call makes the request again and finds out itself.)
                x.request_failed.remove(path);
            }
            // Read with this ask noted, under the same lock a give-up's take-back holds while it takes the request back:
            // a request seen standing here is never taken back for an earlier ask after all.
            let stands = requesting || self.request_stands(&f, path)?;
            (n, requesting, stands)
        };
        if !requesting && !stands {
            lock(&f.fetches).requesting.insert(path.to_string(), ask);
            let (h, f2, p) = (self.clone(), f.clone(), path.to_string());
            let made = tokio::spawn(async move {
                let r = h.od_request_for(&f2, &p, ask).await;
                let mut x = lock(&f2.fetches);
                if x.requesting.get(&p) == Some(&ask) {
                    x.requesting.remove(&p);
                    // For a later call waiting on it, should this one have answered already.
                    if let Err(e) = &r {
                        x.request_failed.insert(p.clone(), copy_err(e));
                    }
                }
                r
            });
            match tokio::time::timeout_at(end.into(), made).await {
                Ok(r) => match r.map_err(io::Error::other)?.inspect_err(|_| {
                    let mut x = lock(&f.fetches);
                    x.request_failed.remove(path);
                    Self::fetch_left(&mut x, path, ask);
                })? {
                    Some(Requested::Here) => {
                        Self::fetch_over(&f, path);
                        return Ok(FetchWait::Here(Fetched { path: abs(&f.root, path), unavailable: Vec::new() }));
                    }
                    Some(Requested::Fetching(_)) => {}
                    None => {
                        Self::fetch_left(&mut lock(&f.fetches), path, ask);
                        return Err(invalid(format!("{path}: the fetch was cancelled")));
                    }
                },
                // The core is busy (a pull round): the request goes in when it is free.
                Err(_) => return Ok(FetchWait::Coming { from: Vec::new(), unavailable: Vec::new() }),
            }
        }
        loop {
            let st = self.fetch_state(&f, path)?;
            // A file that became one no device can give meanwhile says so at once.
            if st.unavailable.iter().any(|p| p == path) {
                Self::fetch_over(&f, path);
                return Err(super::on_demand(OnDemandError::Unavailable, format!("{path}: {}", seedwell_sync::ondemand::UNAVAILABLE)));
            }
            if st.here {
                Self::fetch_over(&f, path);
                return Ok(FetchWait::Here(Fetched { path: abs(&f.root, path), unavailable: st.unavailable }));
            }
            // Its request is still on its way to the core (an earlier call made it): waited for, never given up on; and
            // one that failed says why.
            let pending = {
                let mut x = lock(&f.fetches);
                let pending = x.requesting.contains_key(path);
                if !pending && let Some(e) = x.request_failed.remove(path) {
                    Self::fetch_left(&mut x, path, ask);
                    return Err(e);
                }
                pending
            };
            if pending {
                if Instant::now() >= end {
                    return Ok(FetchWait::Coming { from: Vec::new(), unavailable: st.unavailable });
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            // Who can give it: the connected devices that hold it and share the folder on their session.
            let asked: Vec<Arc<crate::shared::PeerHandle>> =
                self.inner.ctx.registry.peers().into_iter().filter(|p| st.holders.contains(&p.device.short()) && p.access(&f.id).is_some()).collect();
            let data: u64 = asked.iter().map(|p| p.rx_bytes.load(std::sync::atomic::Ordering::Relaxed)).sum();
            let now = Instant::now();
            let mark = (data, st.here_count, st.queue_mark);
            let (stalled, watched) = {
                let stall = *lock(&self.inner.ctx.fetch_stall);
                let mut w = lock(&f.fetches);
                let e = w.watch.entry(path.to_string()).or_insert(FetchWatch { mark, since: now, seen: now, restarted: "the wait began" });
                // Nobody waited on it for a while (a fetch let go of, a host that came back later): counted anew. And all
                // of it is here, waiting for its record: nothing more is to come from the devices, so none is stalling;
                // nor while this device holds it up (a file of it to place, a batch ending ahead of it in its lane).
                let restarted = if now.duration_since(e.seen) > FETCH_FORGOTTEN {
                    Some("nobody waited on it for a while")
                } else if e.mark != mark {
                    Some("it got further")
                } else if st.recording {
                    Some("all of it was here, to record")
                } else if st.held_here {
                    Some("this device held it up")
                } else {
                    None
                };
                if let Some(restarted) = restarted {
                    *e = FetchWatch { mark, since: now, seen: now, restarted };
                }
                e.seen = now;
                (!asked.is_empty() && now.duration_since(e.since) >= stall, *e)
            };
            let settling = now < *lock(&self.inner.ctx.settling);
            // All of it is here and waits for the round that records it (a round late under load, a slow flush): coming,
            // whoever is connected now.
            let why = if st.recording {
                None
            } else if asked.is_empty() && !settling {
                Some("no device that has it is connected")
            } else if stalled {
                Some("the devices that have it sent none of it for a while")
            } else {
                None
            };
            if let Some(why) = why {
                // Where its files were, so a give-up that should not have come explains itself (stderr: a test's output,
                // the app's log).
                let names: Vec<&str> = asked.iter().map(|p| p.name.as_str()).collect();
                eprintln!("seedwell sync: {path}: the fetch gave up ({why}): {}", Self::fetch_explained(&f, &st, &watched, now, mark, &names));
                // Taken back, so nothing is fetched for nobody; off the answer's way (the folder's core may be busy), and
                // not if the path was asked for again meanwhile.
                let (h, f2, p) = (self.clone(), f.clone(), path.to_string());
                tokio::spawn(async move {
                    let f3 = f2.clone();
                    let _ = h
                        .with_core(&f2, move |c| {
                            // Held while it is taken back: a fetch asked meanwhile sees it either standing (and this
                            // leaves it) or gone (and makes it again), never standing and then gone.
                            let mut x = lock(&f3.fetches);
                            if x.asks.get(&p) == Some(&ask) {
                                Self::fetch_left(&mut x, &p, ask);
                                c.cancel_request(&p)?;
                            }
                            Ok(())
                        })
                        .await;
                });
                return Err(super::on_demand(OnDemandError::NotHereYet, format!("{path}: not here yet ({why})")));
            }
            if !st.wanted {
                Self::fetch_over(&f, path);
                return Err(invalid(format!("{path}: the fetch was cancelled")));
            }
            if now >= end {
                let mut from: Vec<String> = asked.iter().map(|p| p.name.clone()).collect();
                from.sort();
                from.dedup();
                return Ok(FetchWait::Coming { from, unavailable: st.unavailable });
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Makes the request ask number `ask` of [`Self::od_fetch_wait`] stands for, unless a cancel took it back
    /// meanwhile (`None`).
    async fn od_request_for(&self, f: &Arc<FolderShared>, path: &str, ask: u64) -> Result<Option<Requested>, SyncError> {
        // Kept in place, and asked for again: its placeholder lost the content behind the core's back.
        self.od_lost_in_place(f, path).await?;
        let (f2, p) = (f.clone(), path.to_string());
        let r = self
            .with_core(f, move |c| {
                if lock(&f2.fetches).requesting.get(&p) != Some(&ask) {
                    return Ok(None);
                }
                let r = c.request(&p)?;
                if matches!(r, Requested::Fetching(_)) {
                    // (With the core held: a pass that begins after this count sees the request.)
                    let begun = f2.pulls_begun.load(std::sync::atomic::Ordering::SeqCst);
                    lock(&f2.fetches).passes.insert(p.clone(), begun);
                }
                Ok(Some(r))
            })
            .await?;
        if matches!(r, Some(Requested::Fetching(_))) {
            f.remote_changed.notify_one();
        }
        Ok(r)
    }

    /// The request for `path` stands already (read from the index, never waiting for the core): every file at or
    /// below it that is not here is wanted, and a file kept in place still has its content in its placeholder. False
    /// also for a path with no item (the request says why).
    fn request_stands(&self, f: &FolderShared, path: &str) -> Result<bool, SyncError> {
        if let Some(placed) = &f.placed
            && let Some(n) = placed.held(path)
            && placed.locate(path, &n)?.is_none()
        {
            return Ok(false);
        }
        let view = f.index.view();
        if !view.local(path)?.is_some_and(|r| seedwell_sync::ondemand::live(&r)) {
            return Ok(false);
        }
        let mut after: Option<String> = None;
        loop {
            let page = view.local_paths(path, after.as_deref(), 1000)?;
            let Some(last) = page.last().cloned() else { return Ok(true) };
            for p in &page {
                if view.local(p)?.is_some_and(|r| seedwell_sync::ondemand::live(&r) && r.dataless && !r.want) {
                    return Ok(false);
                }
            }
            after = Some(last);
        }
    }

    /// Where a full folder's item at `path` is on disk (its place): a live record (a folder: everything below it is
    /// there too, as the folder holds every file), read from the index's read-only handle, never waiting for the core.
    fn full_here(f: &FolderShared, path: &str) -> Result<PathBuf, SyncError> {
        if !path.is_empty() && !f.index.view().local(path)?.is_some_and(|r| seedwell_sync::ondemand::live(&r)) {
            return Err(super::on_demand(OnDemandError::NoItem, format!("{path}: no such item in the folder")));
        }
        Ok(abs(&f.root, path))
    }

    /// The fetch of `path` that ask number `ask` made ended without its content (given up, cancelled, failed): what was
    /// noted of it goes, unless the path was asked for again since (that fetch goes on with it).
    fn fetch_left(x: &mut crate::shared::Fetches, path: &str, ask: u64) {
        if x.asks.get(path) == Some(&ask) {
            x.asks.remove(path);
            x.watch.remove(path);
            x.passes.remove(path);
        }
    }

    /// The fetch of `path` is over (here, or not to be waited for).
    fn fetch_over(f: &FolderShared, path: &str) {
        let mut x = lock(&f.fetches);
        x.watch.remove(path);
        x.asks.remove(path);
        x.passes.remove(path);
    }

    /// Where a fetch of `path` (a file, or every file below a folder) stands: a file no device can give counts as
    /// neither here nor waited for, and is listed. Read from one committed state: a file's record and what it needs
    /// read apart could straddle the commit of the round that places it (its record from before, not here; its need
    /// from after, none), and the fetch would find no device that has it just as it arrives.
    fn fetch_state(&self, f: &FolderShared, path: &str) -> io::Result<FetchState> {
        let view = f.index.snapshot()?;
        let mut st = FetchState { here: true, ..FetchState::default() };
        // The batches the folder's lanes (builds, streams) run now, and how many each took.
        let lanes: [(Vec<String>, u64); 2] = [&f.fetcher, &f.streamer].map(|l| {
            let l = lock(l);
            (l.current.clone(), l.taken)
        });
        let running: [std::collections::HashSet<&str>; 2] = [0, 1].map(|k| lanes[k].0.iter().map(String::as_str).collect());
        let mut w = Waits { paused: f.paused.load(std::sync::atomic::Ordering::Relaxed), ..Waits::default() };
        // Per lane: a file not finished runs in its batch.
        let mut in_batch = [false; 2];
        // Files asked for and not here, how many of those have all their bytes here, and whether one not finished is
        // in no lane.
        let (mut left, mut finished, mut outside) = (0u64, 0u64, false);
        let mut after: Option<String> = None;
        loop {
            let page = view.local_paths(path, after.as_deref(), 1000)?;
            let Some(last) = page.last().cloned() else { break };
            // The page's files asked for and not here.
            let mut asked: Vec<&String> = Vec::new();
            for p in &page {
                let Some(r) = view.local(p)?.filter(|r| !r.file.info.deleted) else { continue };
                if !r.dataless {
                    st.here_count += u64::from(r.file.info.kind == seedwell_sync_proto::model::FileKind::File);
                    continue;
                }
                if r.want && self.inner.ctx.fetch_read_gap.load(std::sync::atomic::Ordering::SeqCst) {
                    test_read_gap(f, p);
                }
                if view.unavailable_at(p)?.is_some() {
                    st.unavailable.push(p.clone());
                    continue;
                }
                st.here = false;
                st.wanted |= r.want;
                if r.want {
                    asked.push(p);
                    if let Some(n) = view.need(p)? {
                        st.holders.extend(n.holders);
                    }
                }
            }
            // Each lock once a page, none held with another: the jobs' state, then each lane's queue.
            let (done, idle): (Vec<bool>, Vec<bool>) = {
                let jobs = seedwell_sync::lazy::lock(&f.jobs);
                asked
                    .iter()
                    .map(|p| {
                        let d = jobs.finished(p);
                        (d, !d && !jobs.job_taken(p))
                    })
                    .unzip()
            };
            // A file the jobs hold nothing of may have been placed since the snapshot: the round that places a finished
            // download commits its record, then lets go of the download. Read as committed now, after the jobs' state,
            // its record says here if so; else, read from the snapshot alone, it is neither here nor coming, it seems
            // to wait on a device, and with the device it came from gone the fetch gives up as it arrives.
            let mut placed = Vec::with_capacity(asked.len());
            for (p, idle) in asked.iter().zip(&idle) {
                placed.push(*idle && f.index.local(p)?.is_some_and(|r| !r.dataless && !r.file.info.deleted));
            }
            let queued: [Vec<bool>; 2] = [&f.fetcher, &f.streamer].map(|l| {
                let l = lock(l);
                asked.iter().zip(&done).map(|(p, d)| !d && l.is_queued(p)).collect()
            });
            for (i, p) in asked.iter().enumerate() {
                left += 1;
                let lane = (0..2).find(|&k| running[k].contains(p.as_str()));
                if done[i] {
                    finished += 1;
                    w.to_place |= lane.is_none();
                    st.places.add(if lane.is_some() { 2 } else { 3 }, p);
                } else if placed[i] {
                    // Here now (the next read finds it so): nothing of it is to come from anyone.
                    finished += 1;
                    st.here_count += 1;
                    st.places.add(7, p);
                } else if let Some(k) = lane {
                    // (Its bytes are asked now, also if a later job of it waits its turn too.)
                    in_batch[k] = true;
                    st.places.add(k, p);
                } else if let Some(k) = (0..2).find(|&k| queued[k][i]) {
                    w.queued[k] = true;
                    st.places.add(4 + k, p);
                } else {
                    outside = true;
                    st.places.add(6, p);
                }
            }
            after = Some(last);
        }
        {
            let jobs = seedwell_sync::lazy::lock(&f.jobs);
            for (k, (batch, taken)) in lanes.iter().enumerate() {
                w.ending[k] = !batch.is_empty() && batch.iter().all(|p| jobs.finished(p));
                if w.queued[k] {
                    st.queue_mark.0 += taken;
                    st.queue_mark.1 += batch.iter().map(|p| jobs.here_of(p)).sum::<u64>();
                }
            }
            if w.queued[0] || in_batch[0] {
                st.queue_mark.2 = jobs.local_steps();
            }
        }
        // In no lane: this device's wait while the pass that queues its job may still come; else the devices'.
        // The pass is owed until one begun after the request is over, or a file of the fetch is seen in a lane (a pass
        // queued its jobs: one cut off later waits on the devices and the pull's retry, not on a pass owed).
        {
            let mut x = lock(&f.fetches);
            if let Some(&s) = x.passes.get(path) {
                let in_lane = w.queued.iter().chain(&in_batch).any(|b| *b);
                let over = f.pulls_over.load(std::sync::atomic::Ordering::SeqCst);
                st.pass = Some((s, over));
                if in_lane || over > s {
                    x.passes.remove(path);
                } else {
                    w.pass_pending = outside;
                }
            }
        }
        w.on_devices = in_batch.iter().any(|b| *b) || (outside && !w.pass_pending);
        // (Not in a paused folder: no round places anything there until it goes on.)
        st.recording = left > 0 && finished == left && !w.paused;
        st.held_here = !st.here && w.held_here();
        st.waits = w;
        Ok(st)
    }

    /// A fetch's state in words, for a give-up to say: where its files not here are (with the jobs' state of those to
    /// place or in no lane), what they wait on, the pass owed to its request, and how far it got and since when.
    fn fetch_explained(f: &FolderShared, st: &FetchState, watched: &FetchWatch, now: Instant, mark: (u64, u64, (u64, u64, u64)), from: &[&str]) -> String {
        let mut places = Vec::new();
        {
            let jobs = seedwell_sync::lazy::lock(&f.jobs);
            for (k, (n, first)) in st.places.0.iter().enumerate() {
                if *n == 0 {
                    continue;
                }
                let first: Vec<String> = first.iter().map(|p| if k >= 3 { format!("{p}: {}", jobs.describe(p)) } else { p.clone() }).collect();
                let more = if *n > first.len() as u64 { ", …" } else { "" };
                places.push(format!("{n} {} ({}{more})", PLACES[k], first.join("; ")));
            }
        }
        let places = if places.is_empty() { "no file of it waits".to_string() } else { places.join(" | ") };
        let pass = match st.pass {
            Some((begun, over)) => format!("owed until a pass begun after the {begun}th is over ({over} over)"),
            None => "none owed".to_string(),
        };
        format!(
            "{places}; waits on {:?}; pass {pass}; recording {}, held here {}; {} here; nothing new for {:?} (counted from when {}); \
             mark {mark:?}; from {from:?}",
            st.waits,
            st.recording,
            st.held_here,
            st.here_count,
            now.duration_since(watched.since),
            watched.restarted,
        )
    }

    /// How far the fetch of the file at `path` is (its partial copy in the cache). Never goes back while it comes: once
    /// whole, the copy is renamed into place and its record says so only when the pull's round is committed (a flush,
    /// long on a slow disk: Windows' CI showed the 0 of a copy that was gone); meanwhile the file in place, of this
    /// version's size, counts as whole (`done == total`, not `here` yet).
    pub fn od_progress(&self, id: &FolderId, path: &str) -> Result<FetchProgress, SyncError> {
        check(path)?;
        let f = self.hosted_folder(id)?;
        let Some(r) = f.index.local(path)? else { return Err(super::on_demand(OnDemandError::NoItem, format!("{path}: no such item in the folder"))) };
        let total = r.file.info.size;
        if !r.dataless {
            return Ok(FetchProgress { done: total, total, here: true, fetching: false });
        }
        // (A stream of a file not hashed yet builds a temp file of its own.)
        let built = [seedwell_sync::pull::temp_path(path), seedwell_sync::pull::stream_temp_path(path)]
            .iter()
            .filter_map(|t| std::fs::metadata(abs(&f.root, t)).ok())
            .map(|m| m.len())
            .max();
        let done = match built {
            Some(n) => n.min(total),
            None if std::fs::metadata(abs(&f.root, path)).is_ok_and(|m| m.is_file() && m.len() == total) => total,
            None => 0,
        };
        Ok(FetchProgress { done, total, here: false, fetching: r.want })
    }

    /// Keeps `path` on this device (`on`), or no longer; saved with the folder's settings.
    pub async fn od_pin(&self, id: &FolderId, path: &str, on: bool) -> Result<(), SyncError> {
        check(path)?;
        let f = self.on_demand_folder(id)?;
        let p = path.to_string();
        let pins = self
            .with_core(&f, move |c| {
                if on { c.pin(&p) } else { c.unpin(&p) }?;
                Ok(c.pins().clone())
            })
            .await?;
        self.save_pins(id, &f, pins)?;
        f.remote_changed.notify_one();
        Ok(())
    }

    /// The core's pins, now: kept for item queries and saved with the folder's settings (when they changed).
    fn save_pins(&self, id: &FolderId, f: &FolderShared, pins: std::collections::BTreeSet<String>) -> Result<(), SyncError> {
        if *lock(&f.pins) == pins {
            return Ok(());
        }
        *lock(&f.pins) = pins.clone();
        if let Some(e) = lock(&self.inner.cfg).folder_mut(&id.to_string()) {
            e.pins = pins.into_iter().collect();
        }
        Ok(self.save_config()?)
    }

    /// Removes the content of `path` from this device (files stay, online only); files pinned themselves and the only
    /// copies are kept. A pin of a folder above it is split (saved with the folder's settings).
    pub async fn od_evict(&self, id: &FolderId, path: &str) -> Result<Evicted, SyncError> {
        check(path)?;
        let f = self.on_demand_folder(id)?;
        // (While `freeing` lives, this device says it does not hold the files it is letting go of: it goes with the
        // blocking work, so it ends when the free does, also if this caller is dropped meanwhile.)
        let (confirmed, freeing) = self.confirmed_held(&f, path, false).await?;
        let p = path.to_string();
        // The pins are saved whatever came of it (a split may have happened before an error).
        let (e, pins) = self
            .with_core(&f, move |c| {
                let _freeing = freeing;
                Ok((c.evict(&p, &confirmed), c.pins().clone()))
            })
            .await?;
        self.save_pins(id, &f, pins)?;
        e.map_err(host_err)
    }

    /// What may be freed at `path` (SPEC §7G.11): the files another device, asked right now over its session, says it
    /// holds. Each device that announces a file held is asked (one query per device, [`MAX_HOLD_FILES`] files at
    /// most); a device not connected, one that does not answer in time (an earlier Seedwell ignores the question) or
    /// says no confirms nothing, and the file stays.
    ///
    /// From before the first question until the returned [`Freeing`] is dropped (after the free), this device answers
    /// no for those files itself.
    async fn confirmed_held(&self, f: &Arc<FolderShared>, path: &str, unpinning: bool) -> Result<(Vec<HeldFile>, Freeing), SyncError> {
        let p = path.to_string();
        let candidates = self
            .with_core(f, move |c| {
                let (files, _) = c.free_candidates(&p, unpinning)?;
                let mut out = Vec::with_capacity(files.len());
                for i in files {
                    let holders = c.holders_of(&i)?;
                    out.push((i, holders));
                }
                Ok(out)
            })
            .await?;
        let freeing = Freeing::new(f.clone(), candidates.iter().map(|(i, _)| i.path.clone()).collect());
        let mut by_peer: BTreeMap<ShortId, Vec<usize>> = BTreeMap::new();
        for (n, (_, holders)) in candidates.iter().enumerate() {
            for d in holders {
                by_peer.entry(*d).or_default().push(n);
            }
        }
        let peers = self.inner.ctx.registry.peers();
        let mut held = vec![false; candidates.len()];
        let mut asks = Vec::new();
        for (d, files) in by_peer {
            let Some(peer) = hold_askee(f, d, &peers) else {
                continue;
            };
            for part in files.chunks(MAX_HOLD_FILES) {
                let q = part.iter().map(|&n| candidates[n].0.clone()).collect();
                if let Some((id, rx)) = peer.ask_holds(f.id, q).await {
                    asks.push((part.to_vec(), peer.clone(), id, rx));
                }
            }
        }
        // Every question is out: the answers are waited for together, at most this long in all.
        let end = Instant::now() + *lock(&self.inner.ctx.hold_wait);
        for (part, peer, id, rx) in asks {
            match tokio::time::timeout_at(end.into(), rx).await {
                // (Its role may have changed while it answered.)
                Ok(Ok(answer)) if f.writes(&peer.device_pk) => {
                    for (n, yes) in part.into_iter().zip(answer) {
                        held[n] |= yes;
                    }
                }
                // No answer in time (an earlier Seedwell), or the session ended: nothing confirmed.
                _ => peer.forget_holds(id),
            }
        }
        Ok((candidates.into_iter().zip(held).filter(|(_, h)| *h).map(|((i, _), _)| i).collect(), freeing))
    }

    /// **Tests only:** the devices a free of `path` here would ask now whether they hold its files (their names, sorted):
    /// the connected writers that announce them held, on a session that answers ([`Self::od_evict`]).
    #[doc(hidden)]
    pub async fn test_hold_askees(&self, id: &FolderId, path: &str) -> Result<Vec<String>, SyncError> {
        let f = self.on_demand_folder(id)?;
        let p = path.to_string();
        let holders = self
            .with_core(&f, move |c| {
                let (files, _) = c.free_candidates(&p, false)?;
                let mut out = std::collections::BTreeSet::new();
                for i in files {
                    out.extend(c.holders_of(&i)?);
                }
                Ok(out)
            })
            .await?;
        let peers = self.inner.ctx.registry.peers();
        let mut names: Vec<String> = holders.into_iter().filter_map(|d| hold_askee(&f, d, &peers)).map(|p| p.name.clone()).collect();
        names.sort();
        Ok(names)
    }

    /// The user's new or changed file at `path`, whose content the host has at `from`: copied into the cache
    /// (written aside, then renamed), with any missing folders above it, and recorded as this device's version.
    ///
    /// `base` is the item's `content_version` the user's edit started from, `None` for a new file. When the item moved on since (another device's version came first), or a new file's path is taken now,
    /// the content becomes a conflict copy named as a full folder names one, and the version there stays: one copy for
    /// one content, so the same content reported again is the copy made already (its path returned, nothing written),
    /// and the item's current content is no conflict (`path`, no new version). An unhashed version (SPEC §7G.11) holds
    /// that content when the file this device has its bytes in is unchanged since it was recorded and holds the same
    /// bytes (or is `from` itself): so this device's own edit, recorded by its scan before the host reported it, is the
    /// version at the name, and a copy recorded unhashed is that copy. Returns the path written. Kept in place,
    /// a new file that is the item's own placeholder there, filled with its content and unchanged since (the host adopting it a second time), is that item: nothing is written, and its path returned.
    pub async fn od_write(&self, id: &FolderId, path: &str, from: &Path, base: Option<&str>) -> Result<String, SyncError> {
        check(path)?;
        if path.is_empty() {
            return Err(invalid("the folder itself is not a file"));
        }
        let f = self.hosted_folder(id)?;
        let (root, p, from, base) = (f.root.clone(), path.to_string(), from.to_path_buf(), base.map(str::to_string));
        let device = lock(&self.inner.ctx.device_name).clone();
        let placed = f.placed.clone();
        // A delete at this name a moment ago (a save by replace) waits for this write however long the file takes to
        // read in (SPEC §7G.11): marked from here, the wait for the core included, until the closure is done or dropped.
        let writing = f.replacing.writing(path);
        let wait = *lock(&f.write_wait);
        let full = !f.on_demand;
        let written = self
            .with_core(&f, move |c| {
                let _writing = writing;
                // A full folder's place is the user's: what is there now decides, not only what its scan recorded so far.
                // The file at the name gone from its place while its record lives (the hub moved it to the Trash a moment
                // ago, a save by replace or the Finder's Replace, or the user deleted it there): the new file takes the
                // name, as an edit of that item. Otherwise the name is scanned first, so an edit made at the place that
                // the scan has not recorded yet is the version a stale edit from the hub becomes a conflict copy of,
                // never written over.
                let mut replaces = false;
                if full {
                    no_link_above(&root, &p)?;
                    let gone = std::fs::symlink_metadata(abs(&root, &p)).is_err_and(|e| e.kind() == io::ErrorKind::NotFound);
                    replaces = gone && c.store().local(&p)?.is_some_and(|r| seedwell_sync::ondemand::live(&r));
                    if !replaces {
                        scan_at(c, &p)?;
                    }
                }
                // The host adopting a new file a second time (Windows: it took the folder above first, and this file
                // with it): its own placeholder, filled with the item's content and unchanged since, is that item.
                if base.is_none()
                    && let Some(pl) = &placed
                    && adopted_already(pl, c.store(), &p, &from)?
                {
                    return Ok(p);
                }
                // Checked first: a refused write leaves the cache as it was.
                let to = if replaces {
                    c.host_check_write(&p, false)?;
                    p.clone()
                } else {
                    c.host_target(&p, base.as_deref(), &device)?
                };
                // An edit from an earlier version: content the folder records already is no new edit, so no host can
                // make copy after copy by reporting one again (Windows 0.1.18 did, at every look). The item's current
                // content is no conflict and no new version; content already written as a conflict copy of the item is
                // that copy. (A new file, without a base, is a file of its own wherever it lands: never folded in.)
                let edit_moved_on = base.is_some() && to != p;
                // An unhashed version (SPEC §7G.11) by the bytes this device has of it: this device's own edit, which
                // its scan recorded before the host reported it (Windows: a placeholder written while the app was not
                // running), is the version at the name, never a conflict with itself.
                let core = c.fs();
                let same_file = |q: &str| {
                    placed.as_ref().and_then(|pl| pl.held(q).map(|n| (pl.place(), n))).is_some_and(|(place, n)| {
                        let from = std::fs::canonicalize(&from).ok();
                        from.is_some() && [q, n.at.as_str()].iter().any(|at| std::fs::canonicalize(abs(&place, at)).ok() == from)
                    })
                };
                if edit_moved_on
                    && let Some(r) = c.store().local(&p)?.filter(|r| seedwell_sync::ondemand::live(r) && r.file.info.kind == seedwell_sync_proto::model::FileKind::File)
                    && host_file_holds_version(&*core, &r, &from, same_file(&p))?
                {
                    return Ok(p);
                }
                let store = c.store();
                let holds_copy = &mut |i: &seedwell_sync_proto::model::FileInfo| match store.local(&i.path)? {
                    Some(r) => host_file_holds_version(&*core, &r, &from, false),
                    None => Ok(false),
                };
                if edit_moved_on && let Some(r) = seedwell_sync::ondemand::copy_holding(c.store(), &p, holds_copy)? {
                    let copy = r.file.info.path.clone();
                    if !r.dataless {
                        return Ok(copy);
                    }
                    // The copy's content is not here any more (freed, or another device's copy): the host's bytes,
                    // checked against its hashes once copied, are its content here again (as `od_local_change` asks:
                    // a copy not here is no record of the host's file), and the host's feed names the item again so
                    // the host lets go of its file. Changed while copied: a new edit, written below.
                    make_parents(c, &root, &copy)?;
                    let tmp_rel = seedwell_sync::pull::temp_path(&copy);
                    let tmp = abs(&root, &tmp_rel);
                    seedwell_platform::fs::copy_shared(&from, &tmp)?;
                    // Seedwell's own copy: whatever fails before it is in place, it is not left in the cache.
                    let placed_copy = (|| -> Result<bool, HostError> {
                        if !host_file_holds(&tmp, &r.file.info)? {
                            return Ok(false);
                        }
                        let cache = seedwell_sync::fs::StdFs::new(root.clone());
                        cache.set_mtime(&tmp_rel, r.file.info.mtime_ns)?;
                        std::fs::rename(&tmp, abs(&root, &copy))?;
                        Ok(true)
                    })();
                    if !matches!(placed_copy, Ok(true)) {
                        let _ = std::fs::remove_file(&tmp);
                    }
                    if placed_copy? {
                        c.scan(&copy)?;
                        c.host_show(&p)?;
                        return Ok(copy);
                    }
                }
                make_parents(c, &root, &to)?;
                let target = abs(&root, &to);
                let tmp = abs(&root, &seedwell_sync::pull::temp_path(&to));
                // The user's file, which another program may be writing: never locked against it (Windows), and a copy
                // that overlapped a write is made again or refused for now, never recorded. On APFS a clone: the
                // host's copy and the cache share their blocks.
                seedwell_platform::fs::copy_shared(&from, &tmp)?;
                // Kept in place: the new content is the cache's until the host fills the placeholder with it
                // (`od_hydrated`), whose note stays as a record of what it held.
                if let Some(pl) = &placed {
                    pl.let_go(&to)?;
                }
                std::fs::rename(&tmp, &target)?;
                if !wait.is_zero() {
                    std::thread::sleep(wait);
                }
                if to == p { c.host_written(&to) } else { c.host_written_copy(&to, &p) }?;
                Ok(to)
            })
            .await?;
        // A kept folder above it is taken up with it (`make_parents`).
        taken_up(&f, &written);
        Ok(written)
    }

    /// The user's new link at `path` in a full folder (the Mac's hub shows it), pointing at `target`: made at the folder's
    /// place, with any missing folders above it, and recorded as its scan records a link (a full folder syncs links; an
    /// on-demand folder does not, [`OnDemandError::NotOnDemand`]). A name taken is refused, as a name the folder does not
    /// sync is ([`OnDemandError::Ignored`]: nothing is made).
    pub async fn od_link(&self, id: &FolderId, path: &str, target: &str) -> Result<(), SyncError> {
        check(path)?;
        if path.is_empty() || target.is_empty() || target.contains('\0') {
            return Err(invalid("a link needs a name and a target"));
        }
        let f = self.hosted_folder(id)?;
        if f.on_demand {
            return Err(super::on_demand(OnDemandError::NotOnDemand, "links are not synced in an on-demand folder"));
        }
        let (root, p, target) = (f.root.clone(), path.to_string(), target.to_string());
        self.with_core(&f, move |c| {
            c.host_check_write(&p, false)?;
            no_link_above(&root, &p)?;
            if c.store().local(&p)?.is_some_and(|r| seedwell_sync::ondemand::live(&r)) || std::fs::symlink_metadata(abs(&root, &p)).is_ok() {
                return Err(HostError::Exists(p.clone()));
            }
            make_parents(c, &root, &p)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, abs(&root, &p))?;
            #[cfg(not(unix))]
            return Err(HostError::Io(io::Error::new(io::ErrorKind::Unsupported, format!("links are made by the Mac's host only ({target})"))));
            #[cfg(unix)]
            {
                c.host_written(&p)?;
                Ok(())
            }
        })
        .await
    }

    /// Why `path` (a directory with `dir`) is a name on-demand folder `id` does not sync, if it is: the line that decides
    /// and whether it is deletable (SPEC §7G.2). From the patterns as the core last read them (never waiting for it).
    pub fn od_ignored(&self, id: &FolderId, path: &str, dir: bool) -> Result<Option<seedwell_sync::ignore::Why>, SyncError> {
        check(path)?;
        let f = self.hosted_folder(id)?;
        Ok(f.ignore.get().why(path, dir))
    }

    /// What announcing folder `id`'s changes waits for (a delete the host made a moment ago may be a save by replace,
    /// SPEC §7G.11): how long still, and whether a new file is being written at a deleted name, which holds it past the
    /// window until that write ends. `None` when nothing waits.
    pub fn od_replace_hold(&self, id: &FolderId) -> Option<seedwell_sync::ondemand::Hold> {
        self.inner.ctx.registry.folder(id)?.replacing.hold()
    }

    /// The user's new folder at `path` (with any missing folders above it).
    ///
    /// Kept in place, a folder another device deleted that the host kept (it holds only names this folder does not
    /// sync, as a full folder keeps it; SPEC §7G.11, *Kept folders*) is refused with [`OnDemandError::Ignored`]: nothing
    /// is recorded or sent, the delete stays the record, and the folder shows the full folder's issue ("kept: …"), once.
    /// The host leaves it as its own plain folder. A synced file in it later takes it up again: this call then records
    /// it, and so does [`Self::od_write`] of a file below it. A folder made after the delete (by its creation time) is
    /// new, and recorded even empty. The issue ends as [`check_kept`] says.
    pub async fn od_mkdir(&self, id: &FolderId, path: &str) -> Result<(), SyncError> {
        check(path)?;
        if path.is_empty() {
            return Ok(());
        }
        let f = self.hosted_folder(id)?;
        let (root, p) = (f.root.clone(), path.to_string());
        // The host's tree, where its folder is (in place only: elsewhere the host's folder is the system's, not seen).
        let place = f.placed.as_ref().map(|pl| (seedwell_sync::fs::StdFs::new(pl.place()), pl.place()));
        let full = !f.on_demand;
        let kept = self
            .with_core(&f, move |c| {
                c.host_check_write(&p, true)?;
                if full {
                    no_link_above(&root, &p)?;
                }
                // A folder that is there already is nothing new (and what is in it is not the host's to record). A full
                // folder's whose directory is gone from its place (a delete held for the user, or one its scan has not
                // seen yet) is made again there and scanned: back on disk, as a folder made again at the place is, so
                // its delete is held no more.
                if c.item_at(&p)?.is_some() {
                    if full && std::fs::symlink_metadata(abs(&root, &p)).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
                        make_parents(c, &root, &p)?;
                        std::fs::create_dir(abs(&root, &p))?;
                        scan_at(c, &p)?;
                    }
                    return Ok(None);
                }
                if let Some((place, at)) = &place
                    && let Some(kept) = c.host_kept_dir(&p, place, &|q: &str| born(&abs(at, q)))?
                {
                    return Ok(Some(kept));
                }
                make_parents(c, &root, &p)?;
                match std::fs::create_dir(abs(&root, &p)) {
                    Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
                    _ => {}
                }
                c.host_made_dir(&p)?;
                Ok(None)
            })
            .await?;
        let Some(kept) = kept else {
            taken_up(&f, path);
            return Ok(());
        };
        {
            let mut live = lock(&f.live);
            match &kept.by {
                Some(by) => live.set_kept(path, by),
                None => live.drop_kept(path),
            }
        }
        Err(super::on_demand(OnDemandError::Ignored, kept.words))
    }

    /// The user deleted `path` (and everything below it). On a read-only member it frees the content instead
    /// ([`Deleted::Freed`]), unpinning what is pinned there (saved with the folder's settings).
    pub async fn od_delete(&self, id: &FolderId, path: &str) -> Result<Deleted, SyncError> {
        self.od_delete_seen(id, path, None).await
    }

    /// The newest sequence of anything at or below `path` (deletes too): a folder's version for the host, which
    /// changes whenever anything below it does. Read from the index's read-only handle.
    pub fn od_newest_below(&self, id: &FolderId, path: &str) -> Result<u64, SyncError> {
        check(path)?;
        let f = self.hosted_folder(id)?;
        Ok(newest_below(&f.index.view(), path, None)?)
    }

    /// [`Self::od_delete`] of what the host saw: `seen` is the folder's version then ([`Self::od_newest_below`]).
    /// When another device's version arrived below since, nothing is deleted (this device's own writes and deletes
    /// below, as `rm -rf` makes them first, never refuse it; a download of a version listed already counts as an
    /// arrival, since the record of it is new): refused as
    /// [`OnDemandError::Changed`], checked on the folder's core, so nothing arrives between the check and the delete.
    pub async fn od_delete_seen(&self, id: &FolderId, path: &str, seen: Option<super::DeleteSeen>) -> Result<Deleted, SyncError> {
        check(path)?;
        let f = self.on_demand_folder(id)?;
        // A read-only member frees instead: asked as an evict is.
        let frees = self.with_core(&f, |c| Ok(c.frees_on_delete())).await?;
        let (confirmed, freeing) = if frees { self.confirmed_held(&f, path, true).await? } else { (Vec::new(), Freeing::new(f.clone(), Vec::new())) };
        let p = path.to_string();
        let (d, pins) = self
            .with_core(&f, move |c| {
                let _freeing = freeing;
                let changed = match &seen {
                    Some(super::DeleteSeen::Folder(seen)) => (newest_below(c.store(), &p, Some(c.me()))? > *seen)
                        .then(|| format!("{p}: something in it changed on another device since; look again before deleting it")),
                    Some(super::DeleteSeen::File(seen)) => c
                        .store()
                        .local(&p)?
                        .filter(seedwell_sync::ondemand::live)
                        .filter(|r| &seedwell_sync::ondemand::content_version_of(&r.file.info) != seen)
                        .map(|_| format!("{p}: a newer version arrived from another device, so it was not deleted")),
                    None => None,
                };
                // The file that left under a name the folder does not sync, as the host saw it then, while a new file
                // took its place (a save by replace): the host lets go of it; the item there now stays.
                // Asked first: a save that changed nothing has the content version the host saw.
                if let Some(super::DeleteSeen::File(seen)) = &seen
                    && c.host_left(&p, seen)?
                {
                    return Ok((Ok(Deleted::Deleted { items: 0, failed: Vec::new() }), c.pins().clone()));
                }
                if let Some(why) = changed {
                    return Ok((Err(HostError::Changed(why)), c.pins().clone()));
                }
                Ok((c.host_delete(&p, &confirmed), c.pins().clone()))
            })
            .await?;
        self.save_pins(id, &f, pins)?;
        d.map_err(host_err)
    }

    /// The user renamed or moved `from` to `to`. Returns how many items moved.
    ///
    /// Made here when this device holds every file there. Otherwise a connected writer that holds them all (a full
    /// device first) is asked to make it, and the call ends when the renamed records arrive here: a device records a
    /// version only if it holds its bytes (SPEC §7G.11). With no such device connected it is refused
    /// ([`RENAME_NEEDS_HOLDER`]).
    pub async fn od_rename(&self, id: &FolderId, from: &str, to: &str) -> Result<u64, SyncError> {
        check(from)?;
        check(to)?;
        let f = self.hosted_folder(id)?;
        if !f.on_demand {
            return self.full_rename(&f, from, to).await;
        }
        let (from2, to2) = (from.to_string(), to.to_string());
        // Kept in place: the user's placeholders move with the rename, and so do the notes of what is in them.
        let placed = f.placed.clone();
        enum Renamed {
            Here(u64),
            /// Onto a name the folder does not sync: the item left the folder (deleted everywhere), its content the host's.
            Left(String),
            ByHolder([u8; 32], Vec<ShortId>, String),
        }
        // One step on the folder's core: the name it lands at is checked against the ignore rules and renamed to, or
        // left by, with nothing in between (the rules cannot change, nor the name land elsewhere).
        let here = self
            .with_core(&f, move |c| {
                let in_place = placed.as_ref().map(|p| move |path: &str| p.is_held(path));
                if let Some(words) = c.host_leave(&from2, &to2, in_place.as_ref().map(|h| h as &dyn Fn(&str) -> bool))? {
                    return Ok((Renamed::Left(words), c.pins().clone()));
                }
                let r = match &placed {
                    Some(p) => p.host_rename(&from2, &to2, || c.host_rename(&from2, &to2)),
                    None => c.host_rename(&from2, &to2),
                };
                match r {
                    Ok(n) => Ok((Renamed::Here(n), c.pins().clone())),
                    Err(HostError::NeedsHolder) => {
                        Ok((Renamed::ByHolder(c.rename_seen(&from2)?, c.rename_holders(&from2)?, c.rename_target(&to2)?), c.pins().clone()))
                    }
                    Err(e) => Err(e),
                }
            })
            .await?;
        match here {
            (Renamed::Here(n), pins) => {
                self.save_pins(id, &f, pins)?;
                Ok(n)
            }
            (Renamed::Left(words), pins) => {
                self.save_pins(id, &f, pins)?;
                Err(super::on_demand(OnDemandError::Ignored, words))
            }
            (Renamed::ByHolder(seen, holders, to), _) => self.rename_by_holder(id, &f, from, &to, seen, holders).await,
        }
    }

    /// [`Self::od_rename`] of a full folder (the Mac's hub shows it): renamed at its place, the records moved with their
    /// file ids, so the host's items keep their identifiers (SPEC §7G.11). The disk is scanned at `from` first, so a
    /// file changed there since it was recorded moves as it is now. Onto a name the folder does not sync it is renamed
    /// at its place all the same and nothing is recorded: the folder's own scan finds that it left (the path every
    /// delete in a full folder takes), and the error ([`OnDemandError::Ignored`]) says why it left the host's view.
    async fn full_rename(&self, f: &Arc<FolderShared>, from: &str, to: &str) -> Result<u64, SyncError> {
        let (root, from2, to2) = (f.root.clone(), from.to_string(), to.to_string());
        let left = self
            .with_core(f, move |c| {
                let to = c.rename_target(&to2)?;
                let dir = c.store().local(&from2)?.filter(seedwell_sync::ondemand::live).is_some_and(|r| r.file.info.kind == seedwell_sync_proto::model::FileKind::Dir);
                no_link_above(&root, &from2)?;
                no_link_above(&root, &to)?;
                if let Some(why) = c.host_ignored(&to, dir)? {
                    c.host_check_rename(&from2, &to)?;
                    // Never onto something that came there since the check.
                    seedwell_platform::fs::rename_no_replace(&abs(&root, &from2), &abs(&root, &to))?;
                    let name = |p: &str| p.rsplit('/').next().unwrap_or(p).to_string();
                    let (a, b) = (name(&from2), name(&to));
                    return Ok(Err(format!("“{b}” is not synced ({}): “{a}” left the folder, and stays at its place as an ordinary file", why.words())));
                }
                // The disk at both names as it is now: what changed at `from` moves as it is, and what arrived at `to`
                // is recorded (so a rename onto it is refused as taken). What either scan finds gone waits for the
                // folder's decision, as every delete at the place does.
                scan_at(c, &from2)?;
                scan_at(c, &to)?;
                // The Finder's Replace: the file at `to` went to the Trash a moment ago, its delete still to be decided.
                let onto_gone = std::fs::symlink_metadata(abs(&root, &to)).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                    && c.store().local(&to)?.is_some_and(|r| seedwell_sync::ondemand::live(&r));
                let renamed = if onto_gone { c.host_rename_onto_gone(&from2, &to) } else { c.host_rename(&from2, &to) };
                match renamed {
                    Ok(n) => Ok(Ok(n)),
                    // Changed again while it was looked at: the host tries again.
                    Err(HostError::NeedsHolder) => Err(HostError::Io(io::Error::new(io::ErrorKind::ResourceBusy, format!("{from2} changed while it was renamed; try again")))),
                    Err(e) => Err(e),
                }
            })
            .await?;
        left.map_err(|words| super::on_demand(OnDemandError::Ignored, words))
    }

    /// Asks the connected writers among `holders` (in their order) to rename `from` to `to` as this device saw it
    /// (`seen`), each to start within [`Ctx::hold_wait`](crate::shared::Ctx) or say it is busy, and waits for each
    /// answer: the next is asked only after a refusal or a busy one. Done, it waits for the renamed records here and
    /// moves the pins with them. No answer (an earlier Seedwell, a session ended) may still mean done: the host is told
    /// it failed, and the pins follow if the renamed records arrive later.
    async fn rename_by_holder(&self, id: &FolderId, f: &Arc<FolderShared>, from: &str, to: &str, seen: [u8; 32], holders: Vec<ShortId>) -> Result<u64, SyncError> {
        use seedwell_sync_proto::msg::RenameOutcome;
        let peers = self.inner.ctx.registry.peers();
        let mut refused = None;
        for d in holders {
            // Only a device that answers is asked: an earlier build (full, so first) would leave every rename unanswered.
            let Some(peer) = peers.iter().find(|p| {
                p.device.short() == d && p.access(&f.id).is_some() && f.writes(&p.device_pk) && p.has(seedwell_sync_proto::msg::FEATURE_RENAMES)
            }) else {
                continue;
            };
            let ttl = *lock(&self.inner.ctx.hold_wait);
            let ttl_ms = u32::try_from(ttl.as_millis()).unwrap_or(u32::MAX);
            let Some((rid, rx)) = peer.ask_rename(f.id, from.to_string(), to.to_string(), seen, ttl_ms).await else { continue };
            match tokio::time::timeout(ttl + RENAME_ANSWER_MARGIN, rx).await {
                Ok(Ok(r)) if r.outcome == RenameOutcome::Done => return self.renamed_here(id, f, from, to).await,
                Ok(Ok(r)) => refused = Some(r.reason),
                _ => {
                    peer.forget_rename(rid);
                    self.follow_rename(id, f, from, to, RENAME_LATE_WATCH);
                    return Err(invalid("The device that has these files did not answer: it may rename them still, and that shows here if it does"));
                }
            }
        }
        Err(invalid(match refused {
            Some(why) => format!("The device that has these files did not rename them: {why}"),
            None => RENAME_NEEDS_HOLDER.to_string(),
        }))
    }

    /// Waits until `to` is here and `from` gone (a rename another device made for this one arrived), then moves the
    /// pins with it. Returns how many records there are under `to`. Not in time: the host is told it failed, and the
    /// pins follow when it arrives.
    async fn renamed_here(&self, id: &FolderId, f: &Arc<FolderShared>, from: &str, to: &str) -> Result<u64, SyncError> {
        match self.wait_renamed(f, from, to, RENAME_ARRIVAL).await? {
            Some(n) => {
                self.move_pins(id, f, from, to).await?;
                Ok(n)
            }
            None => {
                self.follow_rename(id, f, from, to, RENAME_LATE_WATCH);
                Err(invalid("Renamed on the device that has these files; the change shows here when it arrives"))
            }
        }
    }

    /// Moves the pins of `from` to `to` (a rename made for this device arrived), saved with the folder's settings.
    async fn move_pins(&self, id: &FolderId, f: &Arc<FolderShared>, from: &str, to: &str) -> Result<(), SyncError> {
        let (from, to) = (from.to_string(), to.to_string());
        let pins = self
            .with_core(f, move |c| {
                c.move_pins(&from, &to);
                Ok(c.pins().clone())
            })
            .await?;
        self.save_pins(id, f, pins)
    }

    /// In the background, for `watch` at most: once the rename of `from` to `to` arrives, the pins follow it.
    fn follow_rename(&self, id: &FolderId, f: &Arc<FolderShared>, from: &str, to: &str, watch: Duration) {
        let (me, id, f, from, to) = (self.clone(), *id, f.clone(), from.to_string(), to.to_string());
        tokio::spawn(async move {
            if let Ok(Some(_)) = me.wait_renamed(&f, &from, &to, watch).await {
                let _ = me.move_pins(&id, &f, &from, &to).await;
            }
        });
    }

    /// Waits (at most `wait`) until `to` is here and `from` gone. Returns how many records there are under `to`, or
    /// `None` when it did not happen in time.
    async fn wait_renamed(&self, f: &Arc<FolderShared>, from: &str, to: &str, wait: Duration) -> Result<Option<u64>, SyncError> {
        let end = Instant::now() + wait;
        loop {
            let view = f.index.view();
            let live = |p: &str| -> io::Result<bool> { Ok(view.local(p)?.is_some_and(|r| seedwell_sync::ondemand::live(&r))) };
            if live(to)? && !live(from)? {
                let mut n = 0u64;
                let mut after: Option<String> = None;
                loop {
                    let page = view.local_paths(to, after.as_deref(), 1000)?;
                    let Some(last) = page.last().cloned() else { break };
                    n += page.len() as u64;
                    after = Some(last);
                }
                return Ok(Some(n));
            }
            if Instant::now() >= end || f.stopped.borrow().to_owned() {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Switches a folder between full and on demand. To on demand: its files become the content cache (moved, so
    /// nothing is fetched again) and `place` (default: where it was) is where the host shows it. To full: the cache
    /// moves to `place` (default: the folder's place, which must be free), and the folder runs full from there,
    /// fetching every file that was online only. Nothing changes until the folder is stopped and moved: refused
    /// (still busy) or failed, the folder goes on as it was, at its place, with its pins.
    pub async fn set_on_demand(&self, id: &FolderId, on: bool, place: Option<PathBuf>) -> Result<FolderStatus, SyncError> {
        self.refuse_held(id)?;
        let entry = lock(&self.inner.cfg).folder(&id.to_string()).cloned().ok_or(SyncError::NotFound)?;
        if entry.on_demand == on {
            return self.folder_status(id).ok_or(SyncError::NotFound);
        }
        let place = match place {
            Some(p) => super::absolute(&p)?,
            None => entry.path.clone(),
        };
        let cache = self.cache_path(id);
        let (from, to) = if on { (entry.path.clone(), cache.clone()) } else { (cache.clone(), place.clone()) };
        if on && cache.exists() {
            return Err(invalid("an earlier cache of this folder is still there"));
        }
        let not_empty = |place: &Path| place.exists() && std::fs::read_dir(place).map(|mut d| d.next().is_some()).unwrap_or(true);
        // Kept in place at its own place: the host's placeholders are there until it lets go of them, and the content
        // they hold comes back into the cache first (so the place is checked after that).
        let own_place = entry.in_place && place == entry.path;
        if !on {
            // At its own place, kept in place, the folder is Seedwell's own sync root until the host lets go of it below
            // (Windows' Cloud Files; the system's check calls every sync root cloud storage): what counts is the folder
            // it is in. (A Mac's File Provider domain is never a folder's place: it lives in ~/Library/CloudStorage.)
            super::refuse_cloud_root(if own_place { place.parent().unwrap_or(&place) } else { &place })?;
            self.refuse_forbidden(&place)?;
            self.refuse_overlap_other(&place, Some(id))?;
            // The place must be free (an empty folder there, the host's, is taken over).
            if !own_place && not_empty(&place) {
                return Err(invalid(format!("{} is not empty: choose another place for the folder", place.display())));
            }
        }
        // The file manager's host lets go of the folder first (told when the switch is over, done or not).
        let _settle = if on { None } else { self.release_host(id, &entry).await? };
        if !on && entry.in_place {
            self.take_back_placed(id).await?;
            if not_empty(&place) {
                return Err(invalid(format!(
                    "{} is not empty: what is left there is not the folder's (its files are back in Seedwell's storage); choose another place for the folder",
                    place.display()
                )));
            }
        }
        // The journal first, before anything is touched: a crash from here on finishes the switch at the next start
        // (moved, or its copy whole, not saved) or undoes it (a partial copy goes; the original was never touched).
        let (from_shown, to_shown) = (from.clone(), to.clone());
        let j = super::Journal::Switch { on, from, to: to.clone(), place: place.clone(), copied: false, renamed: false, made_to: !to.exists(), done: false };
        super::write_journal_at(&self.journal_path(id), &j).map_err(|e| invalid(format!("the switch could not be noted ({e}); nothing changed")))?;
        let closed = match self.stop_folder(id).await {
            Ok((_, closed)) => closed,
            Err(e) => {
                self.drop_journal(id);
                return Err(e);
            }
        };
        if !closed.load(std::sync::atomic::Ordering::SeqCst) {
            self.drop_journal(id);
            self.reopen_when_closed(closed, entry);
            return Err(invalid("the folder is still busy (a scan or a transfer); it stays as it is, try again in a moment"));
        }
        // Freeing the local copies moves the files from under any torrent there: asked again now that the folder has
        // stopped (which takes up to a minute), right before the move. Refused, the folder goes on as it was.
        if on && let Err(e) = self.refuse_in_use(&entry.path).await {
            self.drop_journal(id);
            self.open_folder(&entry).await?;
            return Err(e);
        }
        // An empty folder at the place (the host's) is taken over, and back if the move fails.
        let empty = !on && to.is_dir();
        let moved = match if empty { std::fs::remove_dir(&to) } else { Ok(()) } {
            Ok(()) => self.noted_move(id, j).await,
            Err(e) => Err(e),
        };
        if let Err(e) = &moved
            && super::unfinished(e)
        {
            return Err(self.hold_unfinished(id, e));
        }
        let leftover = match moved {
            Ok(leftover) => leftover,
            Err(e) => {
                // Nothing moved: the folder goes on as it was, at its place, with its pins.
                if empty {
                    let _ = std::fs::create_dir(&to);
                }
                self.drop_journal(id);
                self.open_folder(&entry).await?;
                return Err(invalid(format!("the files could not be moved to {} ({e}); the folder stays as it was, its files in {}", to_shown.display(), from_shown.display())));
            }
        };
        let mut entry2 = entry.clone();
        entry2.on_demand = on;
        // Full again is full for the devices that join it too: an earlier mark goes (SPEC §7G.11, *Modes*).
        entry2.on_demand_others &= on;
        entry2.pins = Vec::new();
        entry2.mode_switched = true;
        entry2.path = place;
        // Kept in place is the host's choice for each on-demand folder it shows; whatever the host had of it is gone.
        entry2.in_place = false;
        crate::placed::Placed::remove_log(&self.placed_path(id));
        self.drop_host_anchor(id);
        if let Some(e) = lock(&self.inner.cfg).folder_mut(&id.to_string()) {
            *e = entry2.clone();
        }
        // Saved, the journal goes; not saved, it stays and the next start finishes the switch.
        let saved = self.save_config();
        if saved.is_ok() {
            self.drop_journal(id);
        }
        self.open_folder(&entry2).await?;
        saved?;
        if let Some(l) = leftover {
            eprintln!("seedwell sync: the folder's files are in {}; a copy left behind could not be deleted: {}", to_shown.display(), l.display());
        }
        // The *On all my devices* statement says the new mode, for the devices that join it later.
        self.follow_mode_changed(id).await;
        self.folder_status(id).ok_or(SyncError::NotFound)
    }

    /// Joins a folder by link, on demand: nothing is downloaded until asked for; `place` is where the host shows it
    /// (it is not made here).
    pub async fn join_folder_on_demand(&self, key_or_link: &str, place: PathBuf) -> Result<FolderStatus, SyncError> {
        self.join_with(key_or_link, place, true).await
    }
}

/// The kept-folder issues ([`SyncHandle::od_mkdir`]) of `path` and the folders above it go: they are in the folder again.
fn taken_up(f: &FolderShared, path: &str) {
    let mut live = lock(&f.live);
    let over: Vec<String> = live.kept.keys().filter(|q| *q == path || path.strip_prefix(q.as_str()).is_some_and(|r| r.starts_with('/'))).cloned().collect();
    for q in over {
        live.drop_kept(&q);
    }
}

/// When the directory at `at` was made (Unix ns), where the system says.
fn born(at: &Path) -> Option<i64> {
    let t = std::fs::symlink_metadata(at).ok()?.created().ok()?;
    Some(match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Err(e) => -i64::try_from(e.duration().as_nanos()).unwrap_or(i64::MAX),
    })
}

/// The kept folders of `f` (SPEC §7G.11, *Kept folders*) that are over lose their issue: in the folder again (another
/// device made it anew), gone from the host's disk, or no longer kept by the file that kept it (deleted, or its line now
/// `(?d)` or gone). A few stats of the host's disk and index reads, no walk: off the caller's thread only (settling,
/// and a snapshot's background check). A disk that cannot be read now changes nothing.
pub(crate) fn check_kept(f: &FolderShared) {
    let kept: Vec<(String, String)> = lock(&f.live).kept.iter().map(|(d, b)| (d.clone(), b.clone())).collect();
    if kept.is_empty() {
        return;
    }
    let Some(pl) = &f.placed else { return };
    let place = seedwell_sync::fs::StdFs::new(pl.place());
    let ignore = f.ignore.get();
    let view = f.index.view();
    let mut over = Vec::new();
    for (dir, by) in kept {
        let back = view.local(&dir).ok().flatten().is_some_and(|r| seedwell_sync::ondemand::live(&r));
        let (Ok(d), Ok(b)) = (place.lstat(&dir), place.lstat(&by)) else { continue };
        let dir_there = d.is_some_and(|m| m.kind == seedwell_sync_proto::model::FileKind::Dir);
        let keeps = b.is_some_and(|m| {
            ignore.matches(&by, m.kind == seedwell_sync_proto::model::FileKind::Dir).is_some_and(|x| x.ignored && !x.deletable)
        });
        if back || !dir_there || !keeps {
            over.push((dir, by));
        }
    }
    let mut live = lock(&f.live);
    for (d, by) in over {
        // (Unless the host offered it again meanwhile, and something else keeps it now.)
        if live.kept.get(&d) == Some(&by) {
            live.drop_kept(&d);
        }
    }
}

/// Whether `from`, the host's new file at `p`, is `p`'s own placeholder, which holds the content of the item there
/// (the host filled it and said so) and is unchanged since: an item the host adopted already.
fn adopted_already(pl: &crate::placed::Placed, store: &dyn IndexStore, p: &str, from: &Path) -> io::Result<bool> {
    let Some(n) = pl.held(p).filter(|n| n.at == p) else { return Ok(false) };
    let Some(rec) = store.local(p)?.filter(|r| seedwell_sync::ondemand::live(r) && r.file.info.kind == seedwell_sync_proto::model::FileKind::File) else {
        return Ok(false);
    };
    if n.content != seedwell_sync::ondemand::content_version_of(&rec.file.info) {
        return Ok(false);
    }
    let at = abs(&pl.place(), p);
    match (std::fs::canonicalize(&at), std::fs::canonicalize(from)) {
        (Ok(a), Ok(b)) if a == b => {}
        _ => return Ok(false),
    }
    let Some(m) = seedwell_sync::fs::StdFs::new(pl.place()).lstat(p)? else { return Ok(false) };
    Ok(n.real.is_some_and(|r| r.same(&crate::placed::Mark::of(&m))))
}

/// Whether the host's file `from` holds exactly `info`'s content (its size, each chunk's hash; never an unhashed one's).
fn host_file_holds(from: &Path, info: &seedwell_sync_proto::model::FileInfo) -> io::Result<bool> {
    let (Some(dir), Some(name)) = (from.parent(), from.file_name().and_then(|n| n.to_str())) else { return Ok(false) };
    crate::placed::holds_content(&seedwell_sync::fs::StdFs::new(dir.to_path_buf()), name, info)
}

/// Whether the host's file `from` holds the content of `rec`, a version recorded here ([`crate::placed::holds_version`]:
/// an unhashed one by the bytes `core`, the folder's filesystem, has of it; `same_file`: `from` is where the core reads
/// it).
fn host_file_holds_version(core: &dyn Fs, rec: &seedwell_sync::index::LocalRecord, from: &Path, same_file: bool) -> io::Result<bool> {
    let (Some(dir), Some(name)) = (from.parent(), from.file_name().and_then(|n| n.to_str())) else { return Ok(false) };
    crate::placed::holds_version(core, rec, &seedwell_sync::fs::StdFs::new(dir.to_path_buf()), name, same_file)
}

/// The folder's scan of `path`, as any scan of it records what is there (a host's change at a full folder's place); what
/// it finds gone waits for the folder's loop to decide over it with the rest of its pass ([`FolderCore::scan_deferred`]:
/// the mass-delete guard sees the whole of a delete, however many host changes come in the middle).
fn scan_at(c: &mut FolderCore, path: &str) -> Result<(), HostError> {
    c.scan_deferred(path).map(|_| ()).map_err(|e| match e {
        seedwell_sync::scan::ScanError::Io(e) => HostError::Io(e),
        seedwell_sync::scan::ScanError::FolderMissing => HostError::Io(io::Error::new(io::ErrorKind::NotFound, "the folder is not at its place")),
    })
}

/// Refuses `path` in a full folder whose place has a link where a folder above it should be (a folder replaced by a
/// link at the place, not scanned yet): a host's write, rename or new link there would land outside the folder.
pub(crate) fn no_link_above(root: &Path, path: &str) -> Result<(), HostError> {
    let mut at = root.to_path_buf();
    let comps: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
    for c in &comps[..comps.len().saturating_sub(1)] {
        at.push(c);
        match std::fs::symlink_metadata(&at) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(HostError::Io(io::Error::new(io::ErrorKind::InvalidInput, format!("{}: a link is where a folder of the folder was; nothing was changed", at.display()))));
            }
            Ok(_) => {}
            // Not there (yet): made as a folder of the folder, never through anything.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(HostError::Io(e)),
        }
    }
    Ok(())
}

/// Makes the folders above `path` that are missing in the cache, each recorded as the host's new folder.
fn make_parents(c: &mut FolderCore, root: &Path, path: &str) -> Result<(), HostError> {
    let mut at = String::new();
    let comps: Vec<&str> = path.split('/').collect();
    for comp in &comps[..comps.len().saturating_sub(1)] {
        if !at.is_empty() {
            at.push('/');
        }
        at.push_str(comp);
        if at == STATE_DIR {
            return Err(HostError::BadName(path.to_string()));
        }
        let dir = abs(root, &at);
        if !dir.exists() {
            std::fs::create_dir(&dir)?;
        }
        if c.item_at(&at)?.is_none() {
            c.host_made_dir(&at)?;
        }
    }
    Ok(())
}

/// **Tests** ([`SyncHandle::test_fetch_read_gap`]): waits until the record at `path` is committed as here and the round
/// that placed it has let go of its download (the jobs' state holds it as finished no more), at most 30 s.
fn test_read_gap(f: &FolderShared, path: &str) {
    let end = Instant::now() + Duration::from_secs(30);
    while Instant::now() < end
        && (f.index.local(path).ok().flatten().is_some_and(|r| r.dataless) || seedwell_sync::lazy::lock(&f.jobs).finished(path))
    {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The session to ask whether device `d` holds files of `f` ([`SyncHandle::od_evict`]), if it is to be asked: only a
/// writer's answer counts (a read-only member's change is never sent, so its copy is no copy to rely on), and only a
/// device that answers is asked (an earlier build never does).
fn hold_askee(f: &FolderShared, d: ShortId, peers: &[Arc<crate::shared::PeerHandle>]) -> Option<Arc<crate::shared::PeerHandle>> {
    peers
        .iter()
        .find(|p| p.device.short() == d && p.access(&f.id).is_some() && f.writes(&p.device_pk) && p.has(seedwell_sync_proto::msg::FEATURE_HOLDS))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::Waits;

    /// The failures of the rule that keeps a fetch from counting a stall while this device holds it up: a file to
    /// place (whose placing may keep failing) or a batch ending in a lane none of its files wait in covers a file that
    /// waits on a device that stopped sending, so the fetch never gives up; or this device's own work (a pass that
    /// queues the jobs, a batch ending ahead of its queued files) counts as the devices' stall.
    #[test]
    fn only_this_devices_own_work_holds_a_fetch_up_and_never_a_file_that_waits_on_a_device() {
        let base = Waits::default();
        assert!(!base.held_here(), "nothing going on: the devices' wait");
        // A file to place, or a pass to come, with nothing else left: this device's work.
        assert!(Waits { to_place: true, ..base }.held_here());
        assert!(Waits { pass_pending: true, ..base }.held_here());
        // ... never while a file of it waits on a device (asked in a batch, or cut off and waiting for the retry).
        assert!(!Waits { to_place: true, on_devices: true, ..base }.held_here(), "a placing that keeps failing hides a silent device");
        assert!(!Waits { pass_pending: true, on_devices: true, ..base }.held_here());
        // A batch ending holds up only the files queued behind it, in its own lane.
        assert!(Waits { queued: [true, false], ending: [true, false], ..base }.held_here());
        assert!(!Waits { queued: [false, true], ending: [true, false], ..base }.held_here(), "a batch ending in another lane");
        assert!(!Waits { ending: [true, true], on_devices: true, ..base }.held_here(), "batches ending elsewhere hide a silent device");
        // A paused folder does nothing: nothing is this device's wait there.
        assert!(!Waits { to_place: true, paused: true, ..base }.held_here());
    }
}
