//! One folder's loop: the watcher feeds scans, peers' changes start pulls, and every local change wakes
//! the sessions that announce it.
//!
//! At start the watcher is started *before* the full scan, so nothing changes unseen between the two.
//! The full scan is a stat of every file (unchanged files are not read), so starting with it costs little
//! and needs no saved watcher state. A jittered full scan every hour is the safety net under the watcher.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};
use seedwell_fswatch::aggregate::{Aggregator, Batch};
use seedwell_fswatch::{RawEvent, WatchOptions};
use seedwell_sync::clock::SystemClock;
use seedwell_sync::folder::FolderCore;
use seedwell_sync::global::Need;
use seedwell_sync::pull::PullReport;
use seedwell_sync::scan::{ScanError, ScanJob, ScanReport};
use seedwell_sync_proto::ids::ShortId;

use crate::shared::{Ctx, FolderShared, PENDING_SAMPLE, PullKind, lock};
use crate::source::NetSource;
use crate::status::FolderState;

/// Full scan this often (± a quarter, so many folders do not scan at once).
const FULL_SCAN: Duration = Duration::from_secs(3600);
/// How often a folder looks for changes itself while its watcher is still starting (FSEvents can take many seconds
/// when many streams start at once).
const WATCHER_POLL: Duration = Duration::from_secs(3);
/// After a pull that is waiting for data or failed, try again after this (doubling to 5 minutes).
const RETRY_FIRST: Duration = Duration::from_secs(10);
const RETRY_MAX: Duration = Duration::from_secs(300);
/// Bytes asked of peers in one call by the puller.
const PULL_WINDOW: u64 = 64 << 20;
/// Pull rounds in one go (each round re-plans; a round that does nothing ends it).
const MAX_ROUNDS: usize = 64;
/// A scan step holds the folder's core about this long at most (plus the one file it is on), then commits and lets go.
const SCAN_STEP: Duration = Duration::from_millis(100);
/// The longest a folder's deletes wait to be decided over while the watcher keeps holding removes back.
const SETTLE_WAIT: Duration = Duration::from_secs(600);
/// Files this big and bigger are hashed with the core let go (a few ms of reading and more).
const HASH_APART: u64 = 4 << 20;

fn now_s() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn jitter(base: Duration, seed: u64) -> Duration {
    // A spread of ±25 % from the folder id: stable per folder, different between folders.
    let quarter = base.as_secs() / 4;
    let off = if quarter == 0 { 0 } else { seed % (2 * quarter) };
    Duration::from_secs(base.as_secs() - quarter + off)
}

/// Turns a watcher path (relative, as on disk, with this system's separators) into the wire path the
/// index uses: its parts joined with "/". A path with anything but plain names in it (a drive or
/// root, "." or ".."), or one that is not UTF-8, has no wire path.
fn wire(rel: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            std::path::Component::Normal(n) => parts.push(seedwell_sync::path::wire_name(n.to_str()?)),
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

/// The watcher saw the folder's own work: a path in or below its state directory or a download's temp file
/// (`.seedwell.<name>.tmp`, a stream's too), which no scan looks at. Such an event starts no scan: each write of a
/// download's next piece would otherwise make the folder say Scanning for a moment, and every time it says something
/// else than Syncing its time left starts over ([`crate::eta::Eta`]: none for the next five seconds of arrivals), so
/// over a slow link no time left was shown at all (Windows CI, where the watcher reports each write and the scan is
/// slow enough for a status to see it).
fn own_event(ev: &RawEvent) -> bool {
    let rel = match ev {
        RawEvent::Path { rel, .. } | RawEvent::Rescan { rel: Some(rel), .. } => rel,
        _ => return false,
    };
    rel.components().any(|c| matches!(c, std::path::Component::Normal(n) if n.to_str().is_some_and(seedwell_sync::scan::is_ours)))
}

/// Runs until `stop` turns true.
pub async fn run(ctx: Arc<Ctx>, f: Arc<FolderShared>, mut stop: watch::Receiver<bool>) {
    let (tx, rx) = mpsc::channel::<RawEvent>(1024);
    let mut events = Some(rx);
    // Starting FSEvents takes a second, and far longer when many streams start at once (a Mac with many folders, at
    // login): it starts on its own thread (holding only the path) while the folder scans and syncs, and once it runs
    // one more scan catches what changed before it was watching. Not on the blocking pool: shutting the runtime down
    // (quitting) waits for that pool, and must not wait for FSEvents.
    let root = f.root.clone();
    let (started, watcher_rx) = tokio::sync::oneshot::channel();
    // An on-demand folder's root is this device's content cache: only the core writes it (the host's changes come as
    // calls), so there is nothing to watch.
    if !f.on_demand {
        let _ = std::thread::Builder::new().name("seedwell-sync-watch-start".into()).spawn(move || {
            let _ = started.send(start_watcher(&root, tx));
        });
    }
    let mut watcher = (!f.on_demand).then_some(watcher_rx);
    if f.on_demand {
        events = None;
    }
    let mut catch_up = false;
    let mut agg = Aggregator::new();
    let started = Instant::now();
    let ms = |at: Instant| at.duration_since(started).as_millis() as u64;
    let seed = u64::from_be_bytes(f.id.0[..8].try_into().unwrap_or([0; 8]));
    let mut next_full = Instant::now() + jitter(FULL_SCAN, seed);
    let mut retry: Option<(Instant, Duration)> = None;
    let mut last_settle = Instant::now();

    let f2 = f.clone();
    let _ = tokio::task::spawn_blocking(move || lock(&f2.live).ignore_file = has_ignore_file(&f2)).await;
    // A stop while starting (a folder renamed right after it was added) is noticed between the steps.
    scan(&ctx, &f, "").await;
    settle_deletes(&f).await;
    if *stop.borrow() {
        return;
    }
    pull(&ctx, &f, &mut retry, PullKind::Full).await;
    if *stop.borrow() {
        return;
    }
    housekeeping(&f).await;

    loop {
        if *stop.borrow() {
            break;
        }
        let deadline = agg.next_deadline().map(|d| started + Duration::from_millis(d));
        // Until the watcher runs, the folder looks for changes itself every few seconds.
        let poll = watcher.is_some().then(|| Instant::now() + WATCHER_POLL);
        let wake = [Some(next_full), deadline, retry.map(|(t, _)| t), poll].into_iter().flatten().min().unwrap_or(next_full);
        tokio::select! {
            _ = stop.changed() => {}
            w = async { watcher.as_mut().expect("guarded").await }, if watcher.is_some() => {
                watcher = None;
                if w.unwrap_or(false) {
                    catch_up = true;
                } else {
                    lock(&f.live).issues.push((String::new(), "changes are noticed only by the hourly scan (the watcher did not start)".into()));
                }
            }
            ev = next_event(&mut events), if events.is_some() => match ev {
                // (The folder's own writes, a download's temp file growing, start no scan: see `own_event`.)
                Some(ev) if own_event(&ev) => {}
                Some(ev) => agg.push(ev, ms(Instant::now())),
                // The watcher thread ended (an error): the hourly scan still keeps the folder right.
                None => events = None,
            },
            _ = f.remote_changed.notified() => match f.remote_changed.take() {
                Some(PullKind::Full) => {
                    retry = None;
                    pull(&ctx, &f, &mut retry, PullKind::Full).await;
                }
                // Only jobs ended since: their files are placed, nothing else is read (the retry stays as it was).
                Some(PullKind::Placing) => pull(&ctx, &f, &mut retry, PullKind::Placing).await,
                // A pass that began since took it.
                None => {}
            },
            _ = f.rescan.notified() => {
                // (Off the async workers: a pull or a scan step may hold the core.)
                let f2 = f.clone();
                let _ = tokio::task::spawn_blocking(move || lock(&f2.core).retry_unsupported()).await;
                scan(&ctx, &f, "").await;
                settle_deletes(&f).await;
                pull(&ctx, &f, &mut retry, PullKind::Full).await;
            }
            _ = tokio::time::sleep_until(wake.into()) => {}
        }
        if f.paused.load(Ordering::Relaxed) {
            set_state(&f, FolderState::Paused);
            continue;
        }
        let now = Instant::now();
        let mut changed = false;
        let mut scanned = false;
        let caught_up = std::mem::take(&mut catch_up);
        if caught_up || watcher.is_some() {
            changed |= scan(&ctx, &f, "").await;
            scanned = true;
        }
        for batch in agg.poll(ms(now)) {
            let scopes: Vec<String> = match batch {
                Batch::All => vec![String::new()],
                Batch::Dir(d) => wire(&d).into_iter().collect(),
                Batch::Paths(ps) => ps.iter().filter_map(|p| wire(p)).collect(),
            };
            for s in scopes {
                changed |= scan(&ctx, &f, &s).await;
                scanned = true;
            }
        }
        if now >= next_full {
            next_full = now + jitter(FULL_SCAN, seed ^ now_s());
            changed |= scan(&ctx, &f, "").await;
            scanned = true;
            housekeeping(&f).await;
        }
        // The deletes this pass's scans found are decided over together (the watcher hands removes over at once,
        // however many scans they take): recorded, or held for the user when they are most of the folder.
        // (Not while the watcher still holds removes back: they belong to the same delete. Never longer than
        // SETTLE_WAIT, though: a folder whose removes never stop is decided over anyway, and the window counts on.)
        if scanned && (!agg.holds_removes() || last_settle.elapsed() >= SETTLE_WAIT) {
            changed |= settle_deletes(&f).await;
            last_settle = Instant::now();
        }
        if caught_up {
            lock(&f.live).watching = true;
        }
        if changed || retry.is_some_and(|(t, _)| now >= t) {
            pull(&ctx, &f, &mut retry, PullKind::Full).await;
        }
    }
}

async fn next_event(rx: &mut Option<mpsc::Receiver<RawEvent>>) -> Option<RawEvent> {
    rx.as_mut()?.recv().await
}

/// Starts the watcher on a thread that moves its events onto the async channel. The thread owns the
/// watcher and stops it when the runtime drops the receiving end. False when the watcher could not start
/// (the hourly scan then keeps the folder right on its own).
fn start_watcher(root: &Path, tx: mpsc::Sender<RawEvent>) -> bool {
    let Ok(w) = seedwell_fswatch::watch(root, WatchOptions::default()) else { return false };
    std::thread::Builder::new()
        .name("seedwell-sync-watch".into())
        .spawn(move || {
            while !tx.is_closed() {
                match w.events().recv_timeout(Duration::from_millis(500)) {
                    Ok(ev) => {
                        if tx.blocking_send(ev).is_err() {
                            break;
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            w.stop();
        })
        .is_ok()
}

/// Scans `scope` on a blocking thread. True when the index changed (peers are then told).
async fn scan(ctx: &Arc<Ctx>, f: &Arc<FolderShared>, scope: &str) -> bool {
    if f.paused.load(Ordering::Relaxed) {
        return false;
    }
    set_state(f, FolderState::Scanning);
    // In steps, the core let go between them (SPEC §7G.2, *Scanning in steps*): the app, the file provider and pulls
    // never wait for a whole scan of a big folder, and each step's records go to the peers at once, so a sibling sees
    // the list grow while the first scan still hashes.
    let mut job = ScanJob::stepped(scope, SCAN_STEP, HASH_APART);
    let mut announced = *f.local_seq.borrow();
    let res = loop {
        // Stopping (a move, a removal, a switch) or paused: the core is let go at once; what was recorded stays, and
        // the next scan goes on from there (unchanged files are not read again).
        if *f.stopped.borrow() || f.paused.load(Ordering::Relaxed) {
            lock(&f.live).scan = None;
            return false;
        }
        let f2 = f.clone();
        let hold = *lock(&ctx.scan_hold);
        let step = tokio::task::spawn_blocking(move || {
            let mut core = lock(&f2.core);
            // Marked on demand for the other devices (or not) since the last step: listed, or read (SPEC §7G.11).
            core.set_list_first(f2.list_first.load(Ordering::SeqCst));
            if !hold.is_zero() {
                std::thread::sleep(hold);
            }
            let r = core.scan_step(&mut job);
            lock(&f2.live).scan = Some(job.progress());
            // New ignore patterns: what they no longer ignore was never scanned (a whole scan follows).
            if core.take_ignore_changed() {
                f2.rescan.notify_one();
            }
            // Something changed where a step could not be done (a directory kept by ignored files): try it again.
            if core.take_retry_due() {
                f2.remote_changed.notify_one();
            }
            let seq = core.index_state().map(|(_, s)| s).unwrap_or(0);
            let local = core.local_totals().ok();
            let fs = core.fs();
            drop(core);
            if let Some(local) = local {
                lock(&f2.live).local = local;
            }
            // Big files are read with the core free; the next step records them.
            if matches!(r, Ok(false)) {
                let mut hashed = Vec::new();
                // How far, file by file (a share can be a gigabyte: seconds of reading).
                let mut p = job.progress();
                for t in job.take_to_hash() {
                    if *f2.stopped.borrow() {
                        break;
                    }
                    hashed.push(t.run(&*fs));
                    p.checked_files += 1;
                    p.checked_bytes += t.size();
                    lock(&f2.live).scan = Some(p);
                }
                job.hashed(hashed);
            }
            (r, seq, job)
        })
        .await;
        let (r, seq, back) = match step {
            Ok(x) => x,
            Err(e) => {
                lock(&f.live).scan = None;
                set_error(f, format!("scan: {e}"));
                return false;
            }
        };
        job = back;
        if seq != announced {
            announced = seq;
            f.local_seq.send_replace(seq);
        }
        match r {
            Ok(true) => break Ok(job.into_report()),
            Ok(false) => {}
            Err(e) => break Err(e),
        }
        let wait = *lock(&ctx.scan_step_wait);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    };
    lock(&f.live).scan = None;
    match res {
        Ok(report) => {
            record_issues(f, &report);
            // (Deletes found are not recorded yet: they are decided over after the pass, `settle_deletes`.)
            let changed = report.changed + report.deleted + report.gone > 0;
            settle(f).await;
            changed
        }
        Err(ScanError::FolderMissing) => {
            set_state(f, FolderState::Missing);
            false
        }
        Err(ScanError::Io(e)) => {
            set_error(f, format!("scan: {e}"));
            false
        }
    }
}

/// Decides over the deletes the scans found since it was last asked ([`FolderCore::settle_deletes`], SPEC §7G.2,
/// *Mass deletes*): records them, or holds them for the user. Called after a pass's scans, never after the scans a pull
/// asks for (a path the puller found missing is decided over with the watcher's pass that reports its delete, not
/// alone). True when the index changed.
async fn settle_deletes(f: &Arc<FolderShared>) -> bool {
    let f2 = f.clone();
    let done = tokio::task::spawn_blocking(move || {
        let mut core = lock(&f2.core);
        let r = core.settle_deletes();
        // (Written while the core is held: a status between the decision and here would show the old hold.)
        let held = core.deletes_held().ok().flatten();
        let local = core.local_totals().ok();
        {
            let mut live = lock(&f2.live);
            live.deletes = held;
            if let Some(local) = local {
                live.local = local;
            }
        }
        let seq = core.index_state().map(|(_, s)| s).unwrap_or(0);
        (r, seq)
    })
    .await;
    let Ok((r, seq)) = done else { return false };
    match r {
        Ok(s) => {
            // What was recorded, or made wanted again (a restore a restart cut off), goes out now.
            let changed = s.recorded + s.restored > 0;
            if changed {
                f.local_seq.send_replace(seq);
            }
            changed
        }
        Err(ScanError::FolderMissing) => {
            set_state(f, FolderState::Missing);
            false
        }
        Err(ScanError::Io(e)) => {
            set_error(f, format!("scan: {e}"));
            false
        }
    }
}

/// Pull rounds until nothing more can be done now; paths that changed under the puller are scanned and
/// pulled again. `kind`: full rounds over every need, or placing rounds over the downloads that finished
/// ([`seedwell_sync::folder::FolderCore::place`]: asked for only when jobs ended and nothing else changed, see
/// [`crate::shared::PullWake`]). A full pass takes what was asked for before it began: it covers both. After a rescan
/// the next pass is a full one (the scan may have changed any need).
async fn pull(ctx: &Arc<Ctx>, f: &Arc<FolderShared>, retry: &mut Option<(Instant, Duration)>, kind: PullKind) {
    // Counted however the pass ends (a fetch's wait for one begun after its request ends with it).
    struct Over<'a>(&'a FolderShared);
    impl Drop for Over<'_> {
        fn drop(&mut self) {
            self.0.pulls_over.fetch_add(1, Ordering::SeqCst);
        }
    }
    f.pulls_begun.fetch_add(1, Ordering::SeqCst);
    let _over = Over(f);
    if f.paused.load(Ordering::Relaxed) || lock(&f.live).state == FolderState::Missing {
        return;
    }
    let mut kind = kind;
    for _ in 0..3 {
        if kind == PullKind::Full {
            f.remote_changed.take();
        }
        let full = kind == PullKind::Full;
        set_state(f, FolderState::Syncing);
        let (ctx2, f2) = (ctx.clone(), f.clone());
        let rt = tokio::runtime::Handle::current();
        let res = tokio::task::spawn_blocking(move || {
            let source = NetSource::new(ctx2.clone(), f2.id, rt.clone());
            // The losing device's own signed name in this folder first, so every member names a conflict copy the same.
            let profiles = ctx2.registry.space(&f2.id).map(|s| s.profile_names()).unwrap_or_default();
            let names = |id: ShortId| {
                profiles
                    .iter()
                    .find(|(d, _)| d.short() == id)
                    .map(|(_, n)| n.device.clone())
                    .or_else(|| ctx2.registry.peers().into_iter().find(|p| p.device.short() == id).map(|p| p.name.clone()))
                    .unwrap_or_else(|| if id == ctx2.me.short() { lock(&ctx2.device_name).clone() } else { "another device".into() })
            };
            // (A placing pass changes nothing it would show before its first round.)
            if full {
                lock(&f2.live).pending = sample_pending(&lock(&f2.core));
            }
            let mut total = PullReport::default();
            for _ in 0..MAX_ROUNDS {
                // (Tests: a round late under load, a finished download waiting for it.)
                let late = *lock(&ctx2.place_wait);
                if !late.is_zero() && seedwell_sync::lazy::lock(&f2.jobs).any_finished() {
                    std::thread::sleep(late);
                }
                // The core is held for one round at a time (each round's records are committed at its end): a peer's
                // index batches, the file provider's changes and a scan step get their turn between rounds.
                let mut core = lock(&f2.core);
                let r = if full { core.pull(&source, &names, PULL_WINDOW)? } else { core.place(&source, &names, PULL_WINDOW)? };
                // A `.seedwellignore` arrived: what it no longer ignores was never scanned (a whole scan follows).
                if core.take_ignore_changed() {
                    f2.rescan.notify_one();
                }
                let done = r.done;
                merge(&mut total, r);
                // After each round, so the other devices hear "receiving" while big files still come.
                if done > 0 {
                    pass_status(&ctx2, &f2.root, &core);
                    // And what arrived is announced as it arrives.
                    if let Ok((_, seq)) = core.index_state() {
                        f2.local_seq.send_replace(seq);
                    }
                    // The counts the app shows move as files arrive, not only when the pull settles: the store's own
                    // counters, less what the folder leaves out of what is needed (unsupported steps, versions no
                    // device can give) as of when it last settled, which works that out exactly. Two counters read.
                    // The bytes of the files placed leave what is needed here, and their downloads' bytes left what
                    // counts as here already with the round (`FolderCore::pull`), so the time left (needed less here)
                    // counts them neither twice nor not at all.
                    let now = core.store().need_totals().ok();
                    let local = core.local_totals().ok();
                    let mut live = lock(&f2.live);
                    if let Some(local) = local {
                        live.local = local;
                    }
                    if let Some(now) = now {
                        live.need = (now.0.saturating_sub(live.need_left_out.0), now.1.saturating_sub(live.need_left_out.1));
                    }
                }
                // (A placing pass leaves it to settling: its rounds are many and each places a few files.)
                if full {
                    lock(&f2.live).pending = sample_pending(&core);
                }
                drop(core);
                if done == 0 || *f2.stopped.borrow() {
                    break;
                }
            }
            let mut core = lock(&f2.core);
            // A hold that other devices' deletes released (or that a round changed) shows as it is now.
            lock(&f2.live).deletes = core.deletes_held().ok().flatten();
            // The streams and the peers' chunks the rounds want, fetched with the core let go (below).
            // (After placing rounds, without the look at every download kept: see `take_noted_jobs`.)
            let jobs = if full { core.take_jobs() } else { core.take_noted_jobs() };
            if !jobs.is_empty() {
                enqueue_jobs(&ctx2, &f2, jobs, &rt);
            }
            let seq = core.index_state().map(|(_, s)| s).unwrap_or(0);
            // Issues of earlier pulls whose paths need nothing any more: they are settled.
            let earlier: Vec<String> = lock(&f2.live).pull_issues.keys().cloned().collect();
            let settled: Vec<String> = earlier.into_iter().filter(|p| !core.still_needed(p).unwrap_or(true)).collect();
            Ok::<_, std::io::Error>((total, seq, settled))
        })
        .await;
        let (report, seq, settled) = match res {
            Ok(Ok(x)) => x,
            Ok(Err(e)) => return set_error(f, format!("pull: {e}")),
            Err(e) => return set_error(f, format!("pull: {e}")),
        };
        if report.done > 0 {
            f.local_seq.send_replace(seq);
        }
        {
            let mut live = lock(&f.live);
            live.fetched += report.fetched_bytes;
            for copy in &report.conflicts {
                if let Some(c) = seedwell_sync::conflict::parse_conflict(copy) {
                    live.conflicts.insert(copy.clone(), c.original);
                }
            }
            let now: Vec<(String, String)> =
                report.failed.iter().cloned().chain(report.unsupported.iter().map(|u| (u.path.clone(), u.why.clone()))).collect();
            let gone: Vec<(String, String)> = settled.iter().filter_map(|p| live.pull_issues.remove_entry(p)).collect();
            live.issues.retain(|i| !gone.contains(i) && !now.iter().any(|(q, _)| q == &i.0));
            for (p, why) in &now {
                live.pull_issues.insert(p.clone(), why.clone());
            }
            live.issues.extend(now);
        }
        // An unsupported path is not retried on a timer: it would fail the same way until its version
        // changes (a pull follows that) or a rescan is asked for.
        let stuck = report.waiting > 0 || !report.failed.is_empty();
        if full {
            *retry = if stuck {
                let next = retry.map_or(RETRY_FIRST, |(_, d)| (d * 2).min(RETRY_MAX));
                Some((Instant::now() + next, next))
            } else {
                None
            };
        } else if stuck && retry.is_none() {
            // A placing pass saw only its own paths: it never clears a retry the last full pass set for the others,
            // and makes sure one comes for what it left waiting or failed.
            *retry = Some((Instant::now() + RETRY_FIRST, RETRY_FIRST));
        }
        if report.rescan.is_empty() {
            break;
        }
        for p in &report.rescan {
            scan(ctx, f, p).await;
        }
        kind = PullKind::Full;
    }
    settle(f).await;
}

/// Queues the jobs the pull rounds want done with the folder's core let go ([`seedwell_sync::lazy::Job`]: streams of
/// unhashed files, SPEC §7G.11, and the builds of hashed files, §7G.2) in the folder's two lanes ([`run_lane`]): a
/// piece or a chunk can take minutes on a slow link, and nothing (the hosts' calls, a scan step, a peer's index) may
/// wait for it. A later job for a path replaces a queued one. Returns at once.
fn enqueue_jobs(ctx: &Arc<Ctx>, f: &Arc<FolderShared>, jobs: Vec<seedwell_sync::lazy::Job>, rt: &tokio::runtime::Handle) {
    // The folder's ignore file waits behind no lane: while its job runs, the rounds place nothing (what it ignores is
    // never placed), and a lane can be minutes into a film. It runs at once, alone (a small file: one request).
    let (rules, jobs): (Vec<_>, Vec<_>) = jobs.into_iter().partition(|j| j.path() == seedwell_sync::ignore::FILE);
    for job in rules {
        let (ctx, f) = (ctx.clone(), Arc::downgrade(f));
        let (stream, paths) = (matches!(job, seedwell_sync::lazy::Job::Stream(_)), vec![job.path().to_string()]);
        rt.spawn(async move { run_batch(&ctx, &f, vec![job], paths, stream, false).await });
    }
    let (streams, builds): (Vec<_>, Vec<_>) = jobs.into_iter().partition(|j| matches!(j, seedwell_sync::lazy::Job::Stream(_)));
    for (stream, jobs) in [(true, streams), (false, builds)] {
        if jobs.is_empty() {
            continue;
        }
        // All of them at once: a lane that starts meanwhile finds a whole batch, not the first job alone.
        let start = {
            let mut s = lock(lane(f, stream));
            let replaced: Vec<_> = jobs.into_iter().filter_map(|j| s.push(j)).collect();
            if !replaced.is_empty() {
                let mut core = seedwell_sync::lazy::lock(&f.jobs);
                for r in &replaced {
                    core.cancelled(r.path());
                }
            }
            !std::mem::replace(&mut s.running, true)
        };
        if start {
            let (ctx, f) = (ctx.clone(), Arc::downgrade(f));
            // (Started from a blocking thread: on the runtime the source runs on.)
            rt.spawn(run_lane(ctx, f, stream));
        }
    }
}

/// A folder's lane of jobs: streams of unhashed files, or the builds of hashed ones (each its own, so a stream that
/// takes minutes holds up no hashed file).
fn lane(f: &FolderShared, stream: bool) -> &std::sync::Mutex<crate::shared::Streamer> {
    if stream { &f.streamer } else { &f.fetcher }
}

/// One lane of the folder's jobs, on a blocking thread, holding nothing of the folder but its files and a read-only
/// view of its index (only a weak handle between jobs, so a folder that stops is let go of): in the hashed files' lane
/// the jobs waiting are taken in batches ([`crate::shared::Streamer::take_batch`], at most
/// [`seedwell_sync::lazy::BATCH_FILES`] files and [`seedwell_sync::lazy::BATCH_BYTES`]) and run together, their chunks
/// asked in one stream of requests ([`seedwell_sync::lazy::build_chunks_many`]: many small files cost no round trip
/// each), each file ending alone; in the streams' lane one at a time. Each end is handed to the core's job state (never
/// the core), and a pull asked for, once per batch, when one came to its end (it places the file) or failed (it says
/// why). A running batch keeps the folder's `closed` flag down ([`crate::shared::Closed::hold`]): whoever waits for the
/// folder to close (a stop, a move, a switch) waits until its index is let go here too, and opening it again finds it
/// free.
async fn run_lane(ctx: Arc<Ctx>, f: std::sync::Weak<FolderShared>, stream: bool) {
    use seedwell_sync::lazy::{BATCH_BYTES, BATCH_FILES};
    loop {
        let Some(sh) = f.upgrade() else { return };
        let (batch, paths) = {
            let mut s = lock(lane(&sh, stream));
            let batch = s.take_batch(BATCH_FILES, BATCH_BYTES);
            if batch.is_empty() {
                s.running = false;
                s.current.clear();
                return;
            }
            let paths: Vec<String> = batch.iter().map(|j| j.path().to_string()).collect();
            s.current = paths.clone();
            (batch, paths)
        };
        drop(sh);
        if !run_batch(&ctx, &f, batch, paths, stream, true).await {
            return;
        }
    }
}

/// Runs `batch` (jobs of one kind: streams when `stream`) with the folder's core let go, hands each end to the core's
/// job state and asks for a placing pass when one settled. `in_lane`: the jobs came from the folder's lane, which
/// names them as its current ones until their ends are handed in. False when the folder is gone.
async fn run_batch(
    ctx: &Arc<Ctx>,
    f: &std::sync::Weak<FolderShared>,
    batch: Vec<seedwell_sync::lazy::Job>,
    paths: Vec<String>,
    stream: bool,
    in_lane: bool,
) -> bool {
    use seedwell_sync::lazy::{ChunksEnd, JobEnd, StreamEnd};
    let Some(sh) = f.upgrade() else { return false };
    let (fs, id, stop, index) = (sh.fs(), sh.id, sh.stopped.subscribe(), sh.index.view());
    let paused = sh.space.clone();
    let open = sh.closed.hold();
    // (The jobs' state alone, for a job to say how far it is: never the folder's core.)
    let jobs = sh.jobs.clone();
    drop(sh);
    let (ctx2, rt) = (ctx.clone(), tokio::runtime::Handle::current());
    let pause = *lock(&ctx.job_hold);
    let ran = tokio::task::spawn_blocking(move || {
        let tests = ctx2.clone();
        let source = NetSource::new(ctx2, id, rt);
        let stop = || *stop.borrow() || paused.paused.load(Ordering::Relaxed);
        let mut fetched = 0;
        // How far each file is, and when all of one is here (finished from then on, while its last flush runs: a
        // fetch waiting on it says coming), straight to the jobs' state.
        // (A job out of the lanes, the ignore file's, says how far it is, but its local part is no lane's progress.)
        let out_of_lane = OutOfLane(&jobs);
        let report: &dyn seedwell_sync::lazy::Report = if in_lane { &*jobs } else { &out_of_lane };
        let ends = seedwell_sync::lazy::run_jobs(&*fs, &source, &index, batch, &stop, PULL_WINDOW, &mut fetched, report);
        if !pause.is_zero() {
            tests.jobs_held.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(pause);
            tests.jobs_held.fetch_sub(1, Ordering::SeqCst);
        }
        // The index and the files let go of, then the folder may count as closed.
        drop((index, fs, source));
        drop(open);
        (ends, fetched)
    })
    .await;
    let Some(sh) = f.upgrade() else { return false };
    let failed = |why: String| if stream { JobEnd::Stream(StreamEnd::Failed(why)) } else { JobEnd::Chunks(ChunksEnd::Failed(why)) };
    let ends: Vec<(String, JobEnd)> = match ran {
        Ok((ends, n)) => {
            lock(&sh.live).fetched += n;
            ends.into_iter().map(|(p, e)| (p, e.unwrap_or_else(|e| failed(format!("the download could not be written: {e}"))))).collect()
        }
        Err(e) => paths.into_iter().map(|p| (p, failed(format!("the download stopped: {e}")))).collect(),
    };
    let settled = ends.iter().any(|(_, e)| match e {
        JobEnd::Stream(e) => !matches!(e, StreamEnd::Waiting(_)),
        JobEnd::Chunks(ChunksEnd::Fetched(c)) => c.remaining.is_empty(),
        JobEnd::Chunks(_) => true,
    });
    // No longer this lane's current jobs before the core hears of their ends: a job for one of the paths taken right
    // after is queued, never taken for this one.
    if in_lane {
        lock(lane(&sh, stream)).current.clear();
    }
    // (Without the core: a round holding it never holds up a job's end. One lock for the batch.)
    {
        let now = seedwell_sync::clock::Clock::now_ns(&SystemClock);
        let mut jobs = seedwell_sync::lazy::lock(&sh.jobs);
        for (path, end) in ends {
            jobs.job_ended(&path, end, now);
        }
    }
    // Done or failed: a placing pass places them, or says why (it reads only what ended), once for the batch. Cut
    // off: the pull's own retry comes back to them.
    if settled {
        sh.remote_changed.jobs_settled();
    }
    true
}

/// What a job run out of the folder's lanes (the ignore file's) says: how far it is and when it is whole, as a lane's
/// jobs do; not the end of its local part ([`seedwell_sync::lazy::Streams::local_steps`] counts the builds' lane's
/// only: a fetch waiting in that lane gets further by them, not by a job that runs beside it).
struct OutOfLane<'a>(&'a std::sync::Mutex<seedwell_sync::lazy::Streams>);

impl seedwell_sync::lazy::Report for OutOfLane<'_> {
    fn whole(&self, path: &str) {
        seedwell_sync::lazy::Report::whole(self.0, path);
    }
    fn here(&self, path: &str, version: &seedwell_sync_proto::model::Version, bytes: u64) {
        seedwell_sync::lazy::Report::here(self.0, path, version, bytes);
    }
}

/// This device's status in each pass folder (SPEC §7G.10), `.status-<this device>`: `receiving` while something
/// below it is still to fetch, `arrived` when nothing is. Each device writes only its own file, so any number of
/// them report without ever writing the same one; it syncs, so the sender (whose CLI wrote `state: sent`) and every
/// other device see how far each one is.
fn pass_status(ctx: &Ctx, root: &Path, core: &FolderCore) {
    let me = ctx.me.to_string();
    let me = me.split('-').next().unwrap_or_default();
    let Ok(projects) = std::fs::read_dir(root.join(seedwell_sync::PASS_THROUGH)) else { return };
    for to in projects.flatten().filter(|e| e.path().is_dir()) {
        for pass in std::fs::read_dir(to.path()).into_iter().flatten().flatten().filter(|e| e.path().is_dir()) {
            let file = pass.path().join(format!(".status-{me}"));
            let now = std::fs::read_to_string(&file).unwrap_or_default();
            let state = now.lines().find_map(|l| l.strip_prefix("state: ")).unwrap_or_default().trim().to_string();
            if state == "sent" || state == "arrived" {
                continue;
            }
            // Below the pass's own folder (`after` it with the slash, so a sibling such as "… 2/" never counts).
            let rel = format!("{}/{}/{}/", seedwell_sync::PASS_THROUGH, to.file_name().to_string_lossy(), pass.file_name().to_string_lossy());
            // Arrived when nothing below is still needed, a version no device can give left out (it never comes).
            let missing = still_needed(core.store(), &rel).unwrap_or(true);
            let want = if missing { "receiving" } else { "arrived" };
            if want != state {
                let text = format!("computer: {}\nstate: {want}\nat: {}\n", lock(&ctx.device_name), crate::roles::now_s());
                let _ = std::fs::write(&file, text);
            }
        }
    }
}

/// Something below `rel` (a folder's path with its slash) is still needed and can come: every need there is read, a
/// page at a time, so any number of versions no device can give never hide one that is on its way.
fn still_needed(store: &dyn seedwell_sync::index::IndexStore, rel: &str) -> std::io::Result<bool> {
    let mut after = rel.to_string();
    loop {
        let page = store.needs(Some(&after), 1000)?;
        let Some((last, _)) = page.last().cloned() else { return Ok(false) };
        for (p, _) in &page {
            if !p.starts_with(rel) {
                return Ok(false);
            }
            if store.unavailable_at(p)?.is_none() {
                return Ok(true);
            }
        }
        after = last;
    }
}

fn merge(total: &mut PullReport, r: PullReport) {
    total.done += r.done;
    total.fetched_bytes += r.fetched_bytes;
    total.reused_bytes += r.reused_bytes;
    total.rescan = r.rescan;
    total.waiting = r.waiting;
    total.failed = r.failed;
    total.unsupported = r.unsupported;
    total.conflicts.extend(r.conflicts);
}

fn record_issues(f: &FolderShared, r: &ScanReport) {
    let mut live = lock(&f.live);
    live.issues.retain(|(p, _)| !r.issues.iter().any(|i| &i.path == p));
    for i in &r.issues {
        live.issues.push((i.path.clone(), crate::describe::issue(&i.kind)));
    }
    live.issues.truncate(1000);
}

/// Whether the folder has its own `.seedwellignore` (a stat of its disk: on a blocking thread only).
fn has_ignore_file(f: &FolderShared) -> bool {
    f.root.join(".seedwellignore").exists()
}

/// After a scan or a pull: up to date, or waiting for devices, from what is still needed.
async fn settle(f: &Arc<FolderShared>) {
    let f2 = f.clone();
    let copies: Vec<String> = lock(&f.live).conflicts.keys().cloned().collect();
    let totals = tokio::task::spawn_blocking(move || {
        // Copies resolved since (here, or on another device and synced): a few lstats.
        let fs = f2.fs();
        let gone: Vec<String> = copies.into_iter().filter(|c| matches!(fs.lstat(c), Ok(None))).collect();
        let ignore_file = has_ignore_file(&f2);
        // Folders the host kept that a pull made live again, or that are over on the host's disk: their issue goes.
        crate::service::check_kept(&f2);
        let core = lock(&f2.core);
        // Worked out before the needs: what no device can give is not needed (counted apart).
        let unavailable = core.unavailable().map_or(0, |u| u.len() as u64);
        // The downloads' bytes here count for the time left only while their version is still needed (placed, or
        // replaced by another version, they are not): worked out with the need, from the same records.
        let store = core.store();
        seedwell_sync::lazy::lock(&f2.jobs).keep_here(|p, v| store.need(p).ok().flatten().is_some_and(|n| n.file.info.version == *v));
        let need = core.need_totals().unwrap_or((0, 0));
        // What the store counts as needed and the folder leaves out (the rounds move the count from the store's).
        let all = core.store().need_totals().unwrap_or(need);
        let left_out = (all.0.saturating_sub(need.0), all.1.saturating_sub(need.1));
        (need, left_out, core.local_totals().unwrap_or((0, 0)), gone, sample_pending(&core), unavailable, ignore_file)
    })
    .await;
    let Ok((need, left_out, local, gone, pending, unavailable, ignore_file)) = totals else { return };
    // A stream on its way (with the core let go, after the rounds): syncing, not waiting.
    let streaming = lock(&f.streamer).running || lock(&f.fetcher).running;
    let mut live = lock(&f.live);
    live.ignore_file = ignore_file;
    live.need = need;
    live.need_left_out = left_out;
    live.unavailable = unavailable;
    live.pending = pending;
    live.local = local;
    for c in &gone {
        live.conflicts.remove(c);
    }
    if matches!(live.state, FolderState::Missing | FolderState::Paused) {
        return;
    }
    live.error = None;
    if live.deletes.is_some() {
        // The user's answer comes first: the rest still syncs meanwhile.
        live.state = FolderState::DeletesHeld;
    } else if need.0 == 0 {
        live.state = FolderState::UpToDate;
        live.last_synced_s = Some(now_s());
    } else if streaming {
        live.state = FolderState::Syncing;
    } else {
        live.state = FolderState::WaitingForDevices;
    }
}

/// The first needed paths, for [`crate::shared::Live::pending`]. Tombstones of paths this device never
/// had are needs too and are skipped; a few pages at most are read.
fn sample_pending(core: &FolderCore) -> (Vec<String>, bool) {
    let mut out = Vec::new();
    let mut after: Option<String> = None;
    for _ in 0..4 {
        let Ok(page) = core.store().needs(after.as_deref(), PENDING_SAMPLE) else { return (out, true) };
        let full = page.len() == PENDING_SAMPLE;
        after = page.last().map(|(p, _)| p.clone());
        for (path, n) in page {
            // (Nor a version no device can give: it is counted apart, not pending.)
            if n.need == Need::Nothing || core.is_unsupported(&path, &n) || core.store().unavailable_at(&path).ok().flatten().is_some() {
                continue;
            }
            if out.len() == PENDING_SAMPLE {
                return (out, true);
            }
            out.push(path);
        }
        if !full {
            return (out, false);
        }
    }
    (out, true)
}

/// At start and with every full scan: old archived versions go, and the conflict list is read anew.
async fn housekeeping(f: &Arc<FolderShared>) {
    if lock(&f.live).state == FolderState::Missing {
        return;
    }
    let f2 = f.clone();
    let pruned = tokio::task::spawn_blocking(move || {
        lock(&f2.core).prune_archive(seedwell_sync::clock::Clock::now_ns(&SystemClock), f2.retention)
    })
    .await;
    if let Ok(Err(e)) = pruned {
        lock(&f.live).issues.push((String::new(), format!("the archive could not be cleaned up: {e}")));
    }
    let _ = refresh_conflicts(f).await;
}

/// Reads the conflict copies from the index, keeps those made here that are not recorded yet (a
/// read-only device's own losing change), drops those no longer on disk, and stores the list in
/// [`crate::shared::Live`]. Pages through the whole index: not for every status update.
pub(crate) async fn refresh_conflicts(f: &Arc<FolderShared>) -> std::io::Result<Vec<(String, String)>> {
    let f2 = f.clone();
    let made_here = lock(&f.live).conflicts.clone();
    let seen: std::collections::BTreeSet<String> = made_here.keys().cloned().collect();
    let list = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<(String, String)>> {
        let mut all: std::collections::BTreeMap<String, String> = lock(&f2.core).conflicts()?.into_iter().collect();
        all.extend(made_here);
        let fs = f2.fs();
        let mut out = Vec::with_capacity(all.len());
        for (copy, original) in all {
            if fs.lstat(&copy)?.is_some() {
                out.push((copy, original));
            }
        }
        Ok(out)
    })
    .await
    .map_err(std::io::Error::other)??;
    // Copies a pull made meanwhile stay.
    let mut live = lock(&f.live);
    live.conflicts.retain(|copy, _| !seen.contains(copy));
    live.conflicts.extend(list.iter().cloned());
    Ok(list)
}

fn set_state(f: &FolderShared, s: FolderState) {
    lock(&f.live).state = s;
}

fn set_error(f: &FolderShared, e: String) {
    let mut live = lock(&f.live);
    live.state = FolderState::Error;
    live.error = Some(e);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use seedwell_sync::folder::{FolderConfig, FolderCore, RemoteIndex};
    use seedwell_sync::fs::{Fs, MemFs, write_all};
    use seedwell_sync::ignore::Ignore;
    use seedwell_sync::index::MemStore;
    use seedwell_sync_proto::device::DeviceKey;
    use seedwell_sync_proto::keys::{Access, FolderSecret};

    use super::{PENDING_SAMPLE, sample_pending, wire};

    #[test]
    fn a_pass_is_still_receiving_while_a_need_below_it_can_come_however_many_cannot() {
        use seedwell_sync::index::{IndexStore, NeedRecord, Op};
        use seedwell_sync_proto::model::{FileInfo, FileKind, SignedFile, Version};
        let mut store = MemStore::new(1);
        let need = |p: &str| {
            let info = FileInfo {
                path: p.to_string(),
                kind: FileKind::File,
                size: 1,
                mtime_ns: 0,
                exec: false,
                deleted: false,
                version: Version::new(),
                modified_by: seedwell_sync_proto::ids::ShortId(1),
                file_id: [0; 16],
                symlink_target: String::new(),
                conflict_of: None,
                chunks: Vec::new(),
            };
            Op::SetNeed(p.to_string(), Some(NeedRecord { need: seedwell_sync::global::Need::Take, file: SignedFile { info, sig: [0; 64] }, holders: Vec::new() }))
        };
        let rel = "P/web/x/";
        // 1500 that no device can give, then one that can come.
        let mut ops: Vec<Op> = (0..1500).flat_map(|n| {
            let p = format!("{rel}a{n:05}");
            [need(&p), Op::Unavailable(p, Some(1))]
        }).collect();
        ops.push(need(&format!("{rel}b")));
        ops.push(need("P/web/y/other"));
        store.apply(ops).unwrap();
        assert!(super::still_needed(&store, rel).unwrap());
        store.apply(vec![Op::SetNeed(format!("{rel}b"), None)]).unwrap();
        assert!(!super::still_needed(&store, rel).unwrap(), "only what cannot come, and another pass's need");
    }

    #[test]
    fn a_watcher_path_becomes_the_wire_path_on_every_system() {
        use std::path::Path;
        assert_eq!(wire(Path::new("")).as_deref(), Some(""));
        assert_eq!(wire(Path::new("a")).as_deref(), Some("a"));
        assert_eq!(wire(&Path::new("a").join("b c").join("d.txt")).as_deref(), Some("a/b c/d.txt"));
        #[cfg(windows)]
        assert_eq!(wire(Path::new(r"Pass\web\x.bin")).as_deref(), Some("Pass/web/x.bin"), "the watcher's own separators");
        // What the folder's patterns are matched against: the same path the scanner finds, separators and all.
        let ig = Ignore::parse("/synced/\n__pycache__/\n").0;
        assert!(ig.is_ignored(&wire(&Path::new("synced").join("u1_u2").join("a.md")).unwrap(), false));
        assert!(ig.is_ignored(&wire(&Path::new("tool").join("__pycache__").join("m.pyc")).unwrap(), false));
        #[cfg(windows)]
        {
            assert!(ig.is_ignored(&wire(Path::new(r"synced\u1_u2\a.md")).unwrap(), false), "a path as ReadDirectoryChangesW gives it");
            assert!(ig.is_ignored(&wire(Path::new(r"synced")).unwrap(), true));
            assert!(!ig.is_ignored(&wire(Path::new(r"other\synced\a.md")).unwrap(), false), "anchored at the root");
        }
        assert_eq!(wire(Path::new("a/../b")), None);
        assert_eq!(wire(Path::new("./a")), None);
        assert_eq!(wire(&std::env::temp_dir()), None, "absolute");
    }

    fn core(seed: u8, key: &FolderSecret) -> (MemFs, FolderCore) {
        let fs = MemFs::new();
        fs.create_dir(".seedwell").unwrap();
        let dk = Arc::new(DeviceKey::from_seed(&[seed; 32]));
        let cfg = FolderConfig {
            me: dk.device_id(),
            folder_pk: *key.public_key(),
            access: Access::Write,
            case_insensitive: false,
            byte_exact_names: false,
            exec_bits: true,
            archive: true,
            on_demand: false,
        };
        let ids = Arc::new(AtomicU64::new(u64::from(seed) << 32));
        let new_id = Arc::new(move || {
            let mut id = [0u8; 16];
            id[..8].copy_from_slice(&ids.fetch_add(1, Ordering::SeqCst).to_be_bytes());
            id
        });
        let core = FolderCore::new(
            cfg,
            Box::new(MemStore::new(u64::from(seed))),
            Arc::new(fs.clone()),
            Some(dk),
            Arc::new(seedwell_sync::clock::SystemClock),
            new_id,
            Ignore::defaults(),
        )
        .unwrap();
        (fs, core)
    }

    /// `n` files on A, then A's index on B: what B samples as pending.
    fn pending_after(n: usize) -> (Vec<String>, bool) {
        let key = FolderSecret::from_bytes([7; 32]);
        let ((afs, mut a), (_, mut b)) = (core(1, &key), core(2, &key));
        for i in 0..n {
            write_all(&afs, &format!("f{i:05}"), b"x").unwrap();
        }
        a.scan("").unwrap();
        let writers: Vec<[u8; 32]> = a.writers().iter().chain(b.writers().iter()).map(|w| w.device_pk).collect();
        b.set_membership(&writers, Access::Write).unwrap();
        let (index_id, _) = a.index_state().unwrap();
        let entries = a.announce_since(0, usize::MAX).unwrap();
        b.apply_remote(a.me(), RemoteIndex { index_id, full: true, done: true, entries }).unwrap();
        sample_pending(&b)
    }

    #[test]
    fn pending_lists_the_first_needed_paths_and_says_when_there_are_more() {
        assert_eq!(pending_after(3), (vec!["f00000".to_string(), "f00001".into(), "f00002".into()], false));
        let (paths, more) = pending_after(PENDING_SAMPLE + 5);
        assert_eq!((paths.len(), more), (PENDING_SAMPLE, true));
        assert_eq!(paths.first().map(String::as_str), Some("f00000"));
        // Nothing needed: nothing listed.
        let key = FolderSecret::from_bytes([7; 32]);
        assert_eq!(sample_pending(&core(3, &key).1), (Vec::new(), false));
    }
}
