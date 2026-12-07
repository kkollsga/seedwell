//! The calls the app makes on its main thread never wait for long work: a first scan of a big folder, a folder's core
//! held (as a long pull holds it), a rescan, a move, a chat message whose big file is being read, an engine whose
//! actor is busy, saves of folder sync's state to a slow disk. The FFI's `async` calls (`async_calls`) are timed to their
//! first poll, which is what a host's UI thread waits for: they must say "pending" at once.
//!
//! Where the work can be held at a gate (chat's saves, the engine's actor), the calls must answer while it is still
//! held: a call that waits for it never does, however fast or slow the machine is, and nothing is timed. Elsewhere
//! each call is timed, round by round, against a bound that allows for how late the machine ran timers in that round;
//! a round whose timers were too late to tell a wait from a busy machine counts for nothing ([`Calls::settle`]).

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use crate::calls::testing::{first_poll, wait};
use crate::chat_images::{ChatImageInput, SAMPLE_SVG};
use crate::chat_page::{ChatPageInput, chat_page_model};
use crate::settings::SettingsStore;
use crate::tracker_page::TrackerInfoCommand;
use crate::*;

/// What one call may take, measured around the call alone. A call waits at most `UI_WAIT` (40 ms) for a fresh read
/// and then shows the last one. The work a call must not wait for lasts [`SLOW_SAVE`] (a save) or longer (a held
/// core, a busy engine, a scan, a move or a message with its saves), and the calls come every few milliseconds while
/// it runs, so a call that waits for it takes about that long: twice this bound or more. The rest is room for a loaded machine: a runner busy
/// with the rest of the suite runs a call that waits for nothing up to about 200 ms late (Windows, 2026-11-05: 202 ms
/// with no wait for a lock), which a bound of 100 ms failed on.
const BOUND: Duration = Duration::from_millis(250);

/// How long each save of folder sync's and chat's state takes in these tests (`SEEDWELL_QA_SLOW_SAVES` does the same
/// in a QA run), as on a disk whose virus scanner reads each new file first: twice [`BOUND`], so a read that waited
/// for one save shows.
const SLOW_SAVE: Duration = Duration::from_millis(500);
const _: () = assert!(SLOW_SAVE.as_millis() >= 2 * BOUND.as_millis(), "a call that waited for a save must show");

/// Calls the hosts make off their UI thread because they read settings files from disk, where a read of a file just
/// written can wait for the virus scanner (Windows: `rule_preview` took 290 ms under a full test run with no wait for
/// a lock). They are held to a little under [`SLOW_SAVE`] instead of [`BOUND`]: a disk read may be slow, but a call
/// that waited for one of folder sync's saves (or a held core, a scan, a busy engine) still fails.
const OFF_UI_THREAD: &[&str] = &["rule_preview", "rule_counts"];

struct Clock;

impl LocalClock for Clock {
    fn time_of_day(&self, s: u64) -> String {
        s.to_string()
    }
    fn weekday_time(&self, s: u64) -> String {
        s.to_string()
    }
    fn day(&self, s: u64, _: bool) -> String {
        s.to_string()
    }
    fn date_time(&self, s: u64) -> String {
        s.to_string()
    }
    fn utc_offset_s(&self, _: u64) -> i32 {
        0
    }
}

/// A real core (engine and folder sync) in temporary folders.
fn real_core() -> (Arc<Core>, PathBuf, [tempfile::TempDir; 2]) {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    // SAFETY: set before the core starts any thread; nextest runs every test in its own process.
    unsafe { std::env::set_var("HOME", home.path()) };
    let dir = work.path().join("state");
    let store = SettingsStore::new(&dir);
    let mut st = store.load_settings();
    st.folders.download_dir = work.path().join("done").display().to_string();
    st.folders.incomplete_dir = work.path().join("incomplete").display().to_string();
    st.folders.watch.clear();
    st.network.port_mapping = false;
    store.save_settings_since(&store.load_settings(), &st).unwrap();
    let options = CoreOptions { config_dir: dir.display().to_string(), mock: false, allow_loopback_trackers: false, forbidden_root: None };
    let core = Core::new(options).unwrap();
    let end = Instant::now() + Duration::from_secs(30);
    while !core.sync_snapshot().running {
        assert!(Instant::now() < end, "folder sync did not start: {:?}", core.sync_snapshot().problem);
        std::thread::sleep(Duration::from_millis(50));
    }
    let work_dir = work.path().to_path_buf();
    (core, work_dir, [home, work])
}

/// A folder of `small` small files and `big` files of 6 MiB (hashed apart from the core).
fn tree(at: &Path, small: usize, big: usize) {
    for d in 0..small.div_ceil(100) {
        let dir = at.join(format!("d{d:03}"));
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..100.min(small - d * 100) {
            std::fs::write(dir.join(format!("f{i:03}.txt")), format!("file {d} {i}\n").repeat(50)).unwrap();
        }
    }
    for i in 0..big {
        let bytes: Vec<u8> = (0..6u32 << 20).map(|n| (n.wrapping_mul(2_654_435_761).wrapping_add(i as u32) >> 13) as u8).collect();
        std::fs::write(at.join(format!("big{i}.bin")), bytes).unwrap();
    }
}

/// Every call the app makes on its main thread while a window, the menu or Settings is open, timed: the slowest of each.
struct Calls {
    core: Arc<Core>,
    library: Arc<Library>,
    favorites: Arc<FavoriteEditor>,
    /// The slowest of each call in the rounds that counted (said when one was too slow).
    slowest: BTreeMap<&'static str, Duration>,
    /// For a call slower than [`BOUND`]: the longest it waited for one of folder sync's locks, and where (debug
    /// builds). None there means it waited for something else, or was not run (a busy machine).
    waits: BTreeMap<&'static str, String>,
    rounds: u32,
    /// How late this process's timers fired while the calls ran ([`Lateness`]).
    late: Lateness,
    /// The calls of the round under way, timed: judged together when it ends ([`Self::settle`]).
    this_round: Vec<(&'static str, Duration)>,
    /// Rounds that counted, and rounds whose timers were too late to tell.
    conclusive: u32,
    inconclusive: u32,
    /// The calls that took longer than their round allowed.
    slow: Vec<String>,
    /// The call under way (said when a call never answers while work is held at its gate).
    current: Arc<std::sync::Mutex<&'static str>>,
}

/// How late this process runs a thread, measured all the while the calls run: a thread that waits 40 ms again and
/// again, and the latest it woke. A call starved by a busy machine (a load average of 125: calls that waited for
/// nothing took 415 ms) is that late at the same time; measured only after the calls, the machine had calmed down.
struct Lateness {
    /// The latest it woke since the last [`Self::take`].
    max_us: Arc<std::sync::atomic::AtomicU64>,
    /// When its wait under way began (from `base`).
    began_us: Arc<std::sync::atomic::AtomicU64>,
    base: Instant,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// The wait [`Lateness`] makes again and again.
const LATENESS_WAIT: Duration = Duration::from_millis(40);

impl Lateness {
    fn start() -> Self {
        let (max_us, stop) = (Arc::new(std::sync::atomic::AtomicU64::new(0)), Arc::new(AtomicBool::new(false)));
        let began_us = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let base = Instant::now();
        let (m, b, st) = (max_us.clone(), began_us.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            let (lock, cv) = (std::sync::Mutex::new(()), std::sync::Condvar::new());
            while !st.load(Ordering::Relaxed) {
                let at = Instant::now();
                b.store(at.duration_since(base).as_micros() as u64, Ordering::SeqCst);
                drop(cv.wait_timeout(lock.lock().unwrap(), LATENESS_WAIT).unwrap());
                m.fetch_max(at.elapsed().saturating_sub(LATENESS_WAIT).as_micros() as u64, Ordering::SeqCst);
            }
        });
        Lateness { max_us, began_us, base, stop, thread: Some(thread) }
    }

    /// The latest a timer fired since the last take, the wait under way included (a thread not woken at all while a
    /// round ran is as late as that).
    fn take(&self) -> Duration {
        let woke = Duration::from_micros(self.max_us.swap(0, Ordering::SeqCst));
        let began = Duration::from_micros(self.began_us.load(Ordering::SeqCst));
        let waiting = self.base.elapsed().saturating_sub(began).saturating_sub(LATENESS_WAIT);
        woke.max(waiting)
    }
}

impl Drop for Lateness {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Calls {
    fn new(core: &Arc<Core>) -> Self {
        let library = Library::new(core.clone(), Vec::new(), Arc::new(Clock));
        Calls {
            core: core.clone(),
            library,
            favorites: FavoriteEditor::new(core.clone()),
            slowest: BTreeMap::new(),
            waits: BTreeMap::new(),
            rounds: 0,
            late: Lateness::start(),
            this_round: Vec::new(),
            conclusive: 0,
            inconclusive: 0,
            slow: Vec::new(),
            current: Arc::new(std::sync::Mutex::new("")),
        }
    }

    fn time<T>(&mut self, name: &'static str, f: impl FnOnce(&Core) -> T) -> T {
        *self.current.lock().unwrap() = name;
        seedwell_sync_net::shared::take_longest_lock_wait();
        let at = Instant::now();
        let out = f(&self.core);
        let took = at.elapsed();
        if took > BOUND {
            let wait = seedwell_sync_net::shared::take_longest_lock_wait();
            let said = wait.map_or_else(|| "no wait for a lock of folder sync".into(), |(d, at)| format!("waited {d:?} for a lock at {at}"));
            self.waits.insert(name, format!("{took:?}: {said}"));
        }
        self.note(name, took);
        out
    }

    fn note(&mut self, name: &'static str, took: Duration) {
        self.this_round.push((name, took));
    }

    /// Judges the round that just ended: each call against [`BOUND`] plus how late this machine ran a thread in that
    /// round ([`Lateness`]: a starved test thread ran the pure `chat_page_model` in 451 ms while timers fired 546 ms
    /// late), the calls of [`OFF_UI_THREAD`] against a little under [`SLOW_SAVE`]. A round whose timers were so late
    /// that its bound would reach that (where a call that waited for a save, a held core, a scan or a busy engine could
    /// no longer be told from one starved) counts for nothing: it is neither passed nor failed, and more rounds are
    /// made ([`Self::assert_quick`] wants 5 that count).
    fn settle(&mut self) {
        let late = self.late.take();
        let calls = std::mem::take(&mut self.this_round);
        if calls.is_empty() {
            return;
        }
        let most = SLOW_SAVE - Duration::from_millis(50);
        if BOUND + late > most {
            self.inconclusive += 1;
            return;
        }
        self.conclusive += 1;
        let bound = BOUND + late;
        for (name, took) in calls {
            let e = self.slowest.entry(name).or_default();
            *e = (*e).max(took);
            if took > if OFF_UI_THREAD.contains(&name) { most } else { bound } {
                self.slow.push(format!("{name}: {took:?} in a round whose timers fired up to {late:?} late"));
            }
        }
    }

    /// Runs `round` up to `n` times (until `enough`) while long work is held at a gate that `release` opens. A call that waits for that work
    /// never answers while it is held; after 20 s a watchdog opens the gate (so the test ends) and the call under way
    /// then is the error. Nothing is timed: this holds however fast or slow the machine is.
    fn rounds_held(
        &mut self,
        n: u32,
        enough: impl Fn(&Self) -> bool,
        mut round: impl FnMut(&mut Self),
        release: impl Fn() + Send + 'static,
    ) -> Result<(), &'static str> {
        let (done, stuck) = (Arc::new(AtomicBool::new(false)), Arc::new(std::sync::Mutex::new(None)));
        let watchdog = {
            let (done, stuck, current) = (done.clone(), stuck.clone(), self.current.clone());
            std::thread::spawn(move || {
                let end = Instant::now() + Duration::from_secs(20);
                while !done.load(Ordering::SeqCst) {
                    if Instant::now() > end {
                        *stuck.lock().unwrap() = Some(*current.lock().unwrap());
                        release();
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };
        for _ in 0..n {
            if enough(self) {
                break;
            }
            round(self);
        }
        done.store(true, Ordering::SeqCst);
        watchdog.join().unwrap();
        self.this_round.clear();
        match stuck.lock().unwrap().take() {
            Some(call) => Err(call),
            None => Ok(()),
        }
    }

    /// An `async` call, timed to its first poll (what the host's UI thread waits for). It runs on and its result is
    /// dropped.
    fn time_async<F: Future>(&mut self, name: &'static str, f: impl FnOnce(Arc<Core>) -> F) {
        *self.current.lock().unwrap() = name;
        let fut = f(self.core.clone());
        let mut fut = std::pin::pin!(fut);
        let (took, _) = first_poll(fut.as_mut());
        self.note(name, took);
    }

    /// The polls of a tracker's page, Settings and the starting notifier, and a row's menu, for the held torrent `id`.
    fn held_round(&mut self, id: &str, choices: &Arc<Choices>, starting: &Arc<Starting>) {
        let id = id.to_string();
        self.time("info", |c| c.info(id.clone()).ok());
        let row = self.core.snapshot().downloading.into_iter().find(|r| r.id == id);
        if let Some(row) = row {
            self.time("play_offer", |c| c.play_offer(row.clone()));
            self.time("play_main_video", |c| c.play_main_video(row));
        }
        self.time("play_players", |c| c.play_players());
        self.time("play_with_choices", |c| c.play_with_choices("auto".into()));
        let (ch, st) = (choices.clone(), starting.clone());
        let i = id.clone();
        self.time("Choices.chooser", move |_| ch.chooser(i, false));
        let (ch, i) = (choices.clone(), id.clone());
        self.time("Choices.has_source", move |_| ch.has_source(i));
        self.time("Starting.refresh", move |c| st.refresh(c.snapshot().downloading, 1_792_938_725_000, false));
        let i = id.clone();
        self.time_async("async tracker_stats", |c| c.tracker_stats_async("public".into()));
        self.time_async("async tracker_daily", |c| c.tracker_daily_async("public".into(), 30));
        self.time_async("async volume_warnings", |c| c.volume_warnings_async());
        self.time_async("async has_held_source_file", |c| c.has_held_source_file_async(i.clone()));
        self.time_async("async choice", |c| c.choice_async(i.clone(), false));
        self.time_async("async files", |c| c.files_async(i.clone()));
        // The settings of folder sync and chat, and a favorite's saves: the host awaits them too.
        let settings = self.core.sync_settings();
        let port = settings.port;
        self.time_async("async set_sync_settings", |c| c.set_sync_settings_async(settings));
        self.time_async("async set_sync_port", |c| c.set_sync_port_async(port));
        self.time_async("async chat_set_muted", |c| c.chat_set_muted_async("00".repeat(16), true));
        self.time_async("async chat_rename", |c| c.chat_rename_async("00".repeat(16), "Renamed".into()));
        // The sidebar's group commands (a click in a menu): each answers at once, its save on the settings' lane.
        self.time_async("async chat_group_new", |c| c.chat_group_new_async("Group".into(), None, None));
        self.time_async("async chat_set_group", |c| c.chat_set_group_async("00".repeat(16), None));
        self.time_async("async chat_group_rename", |c| c.chat_group_rename_async("nope".into(), "Renamed".into()));
        self.time_async("async chat_group_set_icon", |c| c.chat_group_set_icon_async("nope".into(), ChatGroupIcon::Star));
        self.time_async("async chat_group_move", |c| c.chat_group_move_async("nope".into(), true));
        self.time_async("async chat_group_delete", |c| c.chat_group_delete_async("nope".into()));
        let f = self.favorites.clone();
        self.time_async("async FavoriteEditor.set_limits", |_| f.set_limits_async("public".into(), 1_000_000, 0));
        let f = self.favorites.clone();
        self.time_async("async FavoriteEditor.tracker_info_run", |_| f.tracker_info_run_async("public".into(), TrackerInfoCommand::SaveFolders));
        let f = self.favorites.clone();
        self.time("FavoriteEditor.view", move |_| f.view());
        self.settle();
    }

    /// One round of the app's polls (the menu, the library window, Finder's badges, the chat tick, Settings).
    fn round(&mut self, folder: Option<&str>, place: Option<&str>) {
        self.rounds += 1;
        self.time("snapshot", |c| c.snapshot());
        self.time("sync_snapshot", |c| c.sync_snapshot());
        let q = RowQuery { group: None, tracker_id: None, text: String::new(), category: None, offset: 0, limit: 200 };
        self.time("sharing_rows", |c| c.sharing_rows(q));
        self.time("sharing_counts", |c| c.sharing_counts(None, None, String::new()));
        self.time("chat_channels", |c| c.chat_channels());
        // The sidebar's groups: read with the channels on each refresh, and by the hosts' group menus.
        self.time("chat_groups", |c| c.chat_groups());
        self.time("chat_directs", |c| c.chat_directs());
        self.time("devices_view", |c| c.devices_view());
        self.time("sync_settings", |c| c.sync_settings());
        self.time("sync_reachability", |c| c.sync_reachability());
        // Windows' host may look at its sidebar entry on the UI thread at start.
        self.time("sync_nav_pane", |c| c.sync_nav_pane());
        self.time("agents_awake", |c| c.agents_awake());
        self.time("listen_port", |c| c.listen_port());
        // Settings › Rules: the preview of the entry shown and every entry's count. The hosts call these two off their
        // UI thread (they read two settings files: [`OFF_UI_THREAD`]); they still never wait for folder sync.
        self.time("rule_preview", |c| c.rule_preview(c.rules_load(), "*".into()));
        self.time("rule_counts", |c| c.rule_counts(c.rules_load()));
        // The Add Folder dialog as it opens and is drawn, and its link's places read apart.
        let add = self.time("sync_add_form", |c| c.sync_add_form(None));
        self.time("sync_add_window", |c| c.sync_add_window(add, crate::host::host_features_all()));
        self.time_async("async sync_add_places", |c| c.sync_add_places_async(String::new()));
        let lib = self.library.clone();
        *self.current.lock().unwrap() = "Library.model";
        let at = Instant::now();
        lib.model(1_792_938_725_000);
        self.note("Library.model", at.elapsed());
        if let Some(id) = folder {
            let id = id.to_string();
            self.time("sync_activity", |c| c.sync_activity(id.clone()));
            self.time("sync_members", |c| c.sync_members(id.clone()));
            self.time("sync_invites", |c| c.sync_invites(id.clone()));
            // The folder's dialogs as the hosts draw them on their UI thread: Share (also opened by itself after Add
            // Folder), Edit, and their switches; and where the Finder's hub shows the folder.
            let form = self.time("sync_share_form", |c| c.sync_share_form(id.clone()));
            self.time("sync_share_window", |c| c.sync_share_window(form.clone(), Vec::new(), 1_792_938_725, Arc::new(Clock)));
            // The Share dialog as a host opens and draws it, all in one: its form, its links, its drawing.
            self.time("Share dialog opened and drawn", |c| {
                let form = c.sync_share_form(id.clone());
                let invites = c.sync_invites(id.clone());
                c.sync_share_window(form, invites, 1_792_938_725, Arc::new(Clock))
            });
            // Its Extend (a save: once a run of rounds, as a user clicks it).
            if !self.slowest.contains_key("async sync_share_extend") {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
                self.time_async("async sync_share_extend", |c| c.sync_share_extend_async(id.clone(), 1, now));
            }
            self.time("sync_follow_line", |c| c.sync_follow_line(id.clone()));
            self.time("sync_read_only_line", |c| c.sync_read_only_line(id.clone()));
            let edit = self.time("sync_edit_form", |c| c.sync_edit_form(id.clone()));
            self.time("sync_edit_window", |_| sync_edit_window(edit, crate::host::host_windows_all(), crate::host::host_features_all()));
            self.time("sync_host_hub_item", |c| c.sync_host_hub_item(id.clone()));
        }
        if let Some(p) = place {
            let p = p.to_string();
            let channel = self.time("chat_channels", |c| c.chat_channels()).into_iter().find(|c| c.id == p);
            self.time("chat_topics", |c| c.chat_topics(p.clone()));
            self.time("chat_messages", |c| c.chat_messages(p.clone(), None, None, 50));
            self.time("chat_pending_sends", |c| c.chat_pending_sends(p.clone()));
            // The page on screen: what it shows is read (an unread channel is marked read).
            let place = LibraryPlace::Chat { channel_id: p.clone(), topic_id: None };
            let read = self.time("chat_page_read", |c| c.chat_page_read(place.clone()));
            let input = ChatPageInput { place, title: String::new(), channel, topic: None, direct: None, read, members: Vec::new(), now_unix_s: 1_792_938_725 };
            *self.current.lock().unwrap() = "chat_page_model";
            let at = Instant::now();
            chat_page_model(input, Arc::new(Clock), Vec::new());
            self.note("chat_page_model", at.elapsed());
        }
        self.settle();
    }

    /// Rounds for `d`, or until `done` says the work ended (after 5 rounds that count at least: [`Self::settle`]).
    fn rounds_while(&mut self, d: Duration, folder: Option<&str>, place: Option<&str>, done: impl Fn(&Core) -> bool) {
        let end = Instant::now() + d;
        while Instant::now() < end && !(self.conclusive >= 5 && done(&self.core)) {
            self.round(folder, place);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// No call waited: in every round that counted ([`Self::settle`]), none took longer than its round allowed, and 5
    /// rounds or more counted. A machine so busy that fewer did fails as such, never as passed.
    fn assert_quick(&self, what: &str) {
        assert!(
            self.conclusive >= 5,
            "{what}: only {} of {} rounds could tell a wait from a busy machine (in the others, timers fired more than {:?} late)",
            self.conclusive,
            self.conclusive + self.inconclusive,
            SLOW_SAVE - Duration::from_millis(50) - BOUND,
        );
        assert!(
            self.slow.is_empty(),
            "{what}: calls of the app's main thread waited: {:?} ({:?}; slowest in the rounds that counted: {:?})",
            self.slow,
            self.waits,
            self.slowest,
        );
    }
}

fn folder_state(core: &Core, id: &str) -> Option<SyncFolder> {
    core.sync_snapshot().folders.into_iter().find(|f| f.id == id)
}

#[test]
fn the_apps_calls_never_wait_for_a_first_scan_a_held_folder_a_rescan_or_a_busy_engine() {
    let (core, work, _tmp) = real_core();
    let place = work.join("Big");
    tree(&place, 3000, 6);
    // Primed as the app is, then the folder is added: its first scan hashes everything.
    Calls::new(&core).round(None, None);
    let f = core.sync_add_folder(place.display().to_string()).unwrap();
    let id = f.id.clone();

    // The first scan, and meanwhile the engine's actor busy for seconds, and the device renamed again and again (each
    // rename saves folder sync's configuration and the folder's membership, as a device that connects or a member
    // admitted elsewhere does) on a disk that is slow to save (as one whose virus scanner reads each new file:
    // Windows' Defender).
    core.backend.test_stall_engine(Duration::from_secs(3));
    seedwell_sync_net::shared::test_slow_saves(SLOW_SAVE);
    let renaming = Arc::new(AtomicBool::new(true));
    let renames = Arc::new(AtomicU32::new(0));
    let renamer = {
        let (core, renaming, renames) = (core.clone(), renaming.clone(), renames.clone());
        std::thread::spawn(move || {
            while renaming.load(Ordering::SeqCst) {
                let mut s = core.sync_settings();
                s.device_name = format!("Renamed {}", renames.load(Ordering::SeqCst));
                core.set_sync_settings(s).unwrap();
                renames.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(50));
            }
        })
    };
    let mut calls = Calls::new(&core);
    let mut grew = Vec::new();
    let end = Instant::now() + Duration::from_secs(60);
    while Instant::now() < end {
        calls.round(Some(&id), None);
        let s = folder_state(&core, &id).unwrap();
        if s.state == SyncState::Scanning || grew.is_empty() {
            grew.push(s.files);
        } else if renames.load(Ordering::SeqCst) >= 3 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    renaming.store(false, Ordering::SeqCst);
    renamer.join().unwrap();
    seedwell_sync_net::shared::test_slow_saves(Duration::ZERO);
    calls.assert_quick("during the first scan, a busy engine and slow saves");
    let renamed = renames.load(Ordering::SeqCst);
    assert!(renamed >= 3, "the device was renamed {renamed} times");
    // The count of files grows while the scan runs (each step is committed and shown).
    let mid: Vec<u64> = grew.iter().copied().filter(|n| *n > 0 && *n < 3006).collect();
    assert!(!mid.is_empty() || grew.len() < 3, "the files are counted as the scan goes: {grew:?}");

    // The folder's core held (as a long pull holds it) for three seconds.
    let (h, _) = core.backend.sync().service().unwrap();
    let fid: seedwell_sync_proto::ids::FolderId = id.parse().unwrap();
    let mut calls = Calls::new(&core);
    for _ in 0..4 {
        if calls.conclusive >= 5 {
            break;
        }
        h.test_lock_core(&fid, Duration::from_secs(3));
        calls.rounds_while(Duration::from_millis(2500), Some(&id), None, |_| false);
        // (Let go before it is held again.)
        std::thread::sleep(Duration::from_millis(600));
    }
    calls.assert_quick("while the folder's core is held");

    // A rescan with new files to hash.
    tree(&place.join("more"), 1000, 2);
    let mut calls = Calls::new(&core);
    core.sync_rescan(id.clone()).unwrap();
    calls.rounds_while(Duration::from_secs(20), Some(&id), None, |c| folder_state(c, &id).is_some_and(|f| f.state != SyncState::Scanning && f.files >= 4000));
    calls.assert_quick("during a rescan");
    core.shutdown(5);
}

/// The engine held busy (at a gate) from the start, as a commit or a stat of a hung disk holds it.
fn engine_held(core: &Core) -> Arc<AtomicBool> {
    let (held, reached) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicBool::new(false)));
    core.backend.test_hold_engine(held.clone(), reached.clone());
    let end = Instant::now() + Duration::from_secs(20);
    while !reached.load(Ordering::SeqCst) {
        assert!(Instant::now() < end, "the engine's actor did not take the hold");
        std::thread::sleep(Duration::from_millis(5));
    }
    held
}

/// The failure: **the calls after a first library read that ran out wait for it again** (each its own wait of a
/// second or more for the busy engine). The engine busy from the start: the app's first library read waits for it
/// (there is nothing to show meanwhile), but once that wait ran out, the calls after it do not wait again while that
/// read is still under way. The engine is held at a gate until the rounds are done, however long a busy machine takes.
#[test]
fn a_first_library_read_that_ran_out_is_not_waited_for_again() {
    let (core, _work, _tmp) = real_core();
    let held = engine_held(&core);
    let at = Instant::now();
    core.snapshot();
    let first = at.elapsed();
    assert!(first >= Duration::from_secs(1), "the first read waited {first:?}: a read was made before it (this test needs none)");
    let mut calls = Calls::new(&core);
    let h = held.clone();
    let r = calls.rounds_held(60, |c| c.conclusive >= 5, |c| c.round(None, None), move || h.store(false, Ordering::SeqCst));
    held.store(false, Ordering::SeqCst);
    r.unwrap_or_else(|call| panic!("after a first read that ran out: `{call}` waited for the busy engine (under way when its rounds ran 20 s)"));
    calls.assert_quick("after a first read that ran out");
    core.shutdown(5);
}

/// The failure: **a menu or window opened at start waits for the first library read**. The host makes that read off
/// its UI thread at start (it may wait for a busy engine). A menu or a window opened while that read is still awaited
/// never waits for it: it is bounded as every later read is (an empty library meanwhile), and only the start's read
/// waits. The engine is held at a gate until the rounds are done, however long a busy machine takes.
#[test]
fn calls_made_while_the_first_library_read_is_awaited_do_not_wait_for_it() {
    let (core, _work, _tmp) = real_core();
    let held = engine_held(&core);
    let c = core.clone();
    let first = std::thread::spawn(move || {
        let at = Instant::now();
        c.snapshot();
        at.elapsed()
    });
    std::thread::sleep(Duration::from_millis(100));
    assert!(!first.is_finished(), "the start's first read waits for the busy engine");
    let mut calls = Calls::new(&core);
    let h = held.clone();
    let r = calls.rounds_held(60, |c| c.conclusive >= 5, |c| c.round(None, None), move || h.store(false, Ordering::SeqCst));
    let empty = core.snapshot().downloading.is_empty();
    // The engine stays busy until the start's read has given up on it (its own wait runs out).
    let end = Instant::now() + Duration::from_secs(20);
    while !first.is_finished() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    held.store(false, Ordering::SeqCst);
    r.unwrap_or_else(|call| panic!("while the first read is awaited: `{call}` waited for the busy engine (under way when its rounds ran 20 s)"));
    calls.assert_quick("while the first read is awaited");
    assert!(empty, "nothing read yet: an empty library");
    let waited = first.join().unwrap();
    assert!(waited >= Duration::from_secs(1), "the start's read waited {waited:?}");
    core.shutdown(5);
}

#[test]
fn the_apps_calls_never_wait_for_a_folder_move_or_a_big_file_being_sent() {
    let (core, work, _tmp) = real_core();
    let place = work.join("Moving");
    tree(&place, 2000, 4);
    let f = core.sync_add_folder(place.display().to_string()).unwrap();
    let id = f.id.clone();

    // Saves are slow (as on a disk whose virus scanner reads each new file first), so that the move and the message
    // below last long enough for a call that waited for them to show: on a fast disk each takes less than `BOUND`.
    seedwell_sync_net::shared::test_slow_saves(SLOW_SAVE);

    // A move while the first scan runs (it stops the folder, moves the files, opens it again), from another thread as
    // the app's Edit Folder does.
    let to = work.join("Moved");
    let (c2, id2, to2) = (core.clone(), id.clone(), to.display().to_string());
    let mover = std::thread::spawn(move || {
        let at = Instant::now();
        (c2.sync_move(id2, to2), at.elapsed())
    });
    let mut calls = Calls::new(&core);
    calls.rounds_while(Duration::from_secs(30), Some(&id), None, |_| mover.is_finished());
    let (moved, took) = mover.join().unwrap();
    calls.assert_quick("during a move");
    assert!(took >= 2 * BOUND, "the move took {took:?}: too short for a call that waited for it to show");
    // (The first scan, still running, ends at its next step: the folder is free to move at once.)
    assert!(moved.is_ok(), "{moved:?}");
    assert!(to.join("big0.bin").exists() && !place.exists());

    // A chat message with a big file: the file is read (hashed) before the message goes.
    let (h, rt) = core.backend.sync().service().unwrap();
    let channel = rt.block_on(h.chat_new("Files", false)).unwrap();
    let channel = channel.id;
    let big = work.join("film.bin");
    let bytes: Vec<u8> = (0..96u32 << 20).map(|n| (n.wrapping_mul(2_654_435_761) >> 11) as u8).collect();
    std::fs::write(&big, bytes).unwrap();
    let input = ChatImageInput { name: "film.bin".into(), path: Some(big.display().to_string()), bytes: None };
    let mut calls = Calls::new(&core);
    core.chat_send_attachments(channel.clone(), None, "the film".into(), None, vec![input]).unwrap();
    let ch = channel.clone();
    let at = Instant::now();
    calls.rounds_while(Duration::from_secs(30), None, Some(&channel), move |c| c.chat_pending_sends(ch.clone()).is_empty());
    let took = at.elapsed();
    seedwell_sync_net::shared::test_slow_saves(Duration::ZERO);
    calls.assert_quick("while a big file is prepared for a chat message");
    assert!(took >= 2 * BOUND, "the message was prepared in {took:?}: too short for a call that waited for it to show");
    core.shutdown(5);
}

/// The failure these target: **a read the app makes on its UI thread waits for a disk write** of chat (a channel's
/// messages file, a room's files and images, the configuration with a read mark). On Windows CI the UI thread hung
/// 2 s in `qa chatpage send`: Defender slows each new file, and the reads waited for a lock held across the write.
/// `act` (the `n`th time) runs `times` times on a thread of its own. Each save it makes is held at a gate
/// (`test_hold_saves`) while rounds of every read of the app's main thread run (the chat page's included, as on screen:
/// it marks what it shows read); then it goes, and the next is held. A read that waits for a save never answers while
/// it is held: nothing is timed, so a busy machine neither fails nor passes it. Returns the core, the channel's id and
/// the temporary folders.
fn chat_reads_while(what: &str, times: u32, act: impl Fn(&Core, &str, &Path, u32) + Send + 'static) -> (Arc<Core>, String, [tempfile::TempDir; 2]) {
    use seedwell_sync_net::shared::{test_hold_saves, test_saves_at_gate};
    let (core, work, tmp) = real_core();
    let (h, rt) = core.backend.sync().service().unwrap();
    let channel = rt.block_on(h.chat_new("Saves", false)).unwrap().id;
    // Primed as the app is.
    Calls::new(&core).round(None, Some(&channel));
    test_hold_saves(true);
    let worker = {
        let (core, channel) = (core.clone(), channel.clone());
        std::thread::spawn(move || {
            for n in 0..times {
                act(&core, &channel, &work, n);
            }
        })
    };
    let mut calls = Calls::new(&core);
    let mut held = 0;
    let end = Instant::now() + Duration::from_secs(90);
    while !worker.is_finished() {
        assert!(Instant::now() < end, "{what}: not done in 90 s");
        if test_saves_at_gate().0 == 0 {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        let r = calls.rounds_held(2, |_| false, |c| c.round(None, Some(&channel)), || test_hold_saves(false));
        if let Err(call) = r {
            test_hold_saves(false);
            panic!("{what}: `{call}` waited for a save held at the gate (under way when its rounds ran 20 s)");
        }
        held += 1;
        // The saves held go on; the next ones are held.
        test_hold_saves(false);
        test_hold_saves(true);
    }
    test_hold_saves(false);
    worker.join().unwrap();
    assert!(held >= 2, "{what}: the reads ran while {held} saves were held");
    (core, channel, tmp)
}

/// Waits until the channel holds `n` messages and its send is done (no longer pending: the message is kept before
/// the send's last save); a send that failed fails the test.
fn until_messages(core: &Core, channel: &str, n: usize) {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let pending = core.chat_pending_sends(channel.into());
        let failed: Vec<_> = pending.iter().filter(|p| p.failed).map(|p| p.problem.clone()).collect();
        assert!(failed.is_empty(), "the send failed: {failed:?}");
        if pending.is_empty() && core.chat_messages(channel.into(), None, None, 200).len() >= n {
            return;
        }
        assert!(Instant::now() < end, "message {n} was not posted in 30 s");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_chat_reads_never_wait_for_a_text_message_being_saved() {
    let (core, channel, _tmp) = chat_reads_while("while text messages are saved", 3, |core, ch, _, n| {
        core.chat_send(ch.into(), None, format!("text {n}"), None).unwrap();
    });
    assert_eq!(core.chat_messages(channel, None, None, 200).len(), 3);
    core.shutdown(5);
}

#[test]
fn the_chat_reads_never_wait_for_a_message_with_a_picture_being_saved() {
    let (core, channel, _tmp) = chat_reads_while("while messages with a picture are saved", 3, |core, ch, _, n| {
        let picture = ChatImageInput { name: "Fjord.svg".into(), path: None, bytes: Some(SAMPLE_SVG.as_bytes().to_vec()) };
        core.chat_send_attachments(ch.into(), None, format!("picture {n}"), None, vec![picture]).unwrap();
        until_messages(core, ch, n as usize + 1);
    });
    let last = core.chat_messages(channel, None, None, 200).pop().unwrap();
    assert_eq!(last.images.len(), 1, "{last:?}");
    core.shutdown(5);
}

#[test]
fn the_chat_reads_never_wait_for_a_message_with_a_file_being_saved() {
    let (core, channel, _tmp) = chat_reads_while("while messages with a file are saved", 2, |core, ch, work, n| {
        let file = work.join(format!("report {n}.bin"));
        std::fs::write(&file, vec![n as u8; 300 << 10]).unwrap();
        let input = ChatImageInput { name: format!("report {n}.bin"), path: Some(file.display().to_string()), bytes: None };
        core.chat_send_attachments(ch.into(), None, format!("file {n}"), None, vec![input]).unwrap();
        until_messages(core, ch, n as usize + 1);
    });
    assert_eq!(core.chat_messages(channel.clone(), None, None, 200).len(), 2);
    let pending = core.chat_pending_sends(channel);
    assert!(pending.is_empty(), "{pending:?}");
    core.shutdown(5);
}

/// Messages from another device keep coming; the page on screen marks each read (`chat_page_read`), and the mark is
/// still saved (by the core's threads, not the caller's).
#[test]
fn the_chat_page_never_waits_for_its_read_mark_being_saved() {
    let (core, channel, tmp) = chat_reads_while("while the page marks new messages read", 4, |core, ch, _, n| {
        let (h, _) = core.backend.sync().service().unwrap();
        assert!(h.test_keep_from(&ch.parse().unwrap(), [7; 32], u64::from(n) + 1, "news").unwrap());
        // Shown (and so read) before the next one comes.
        let end = Instant::now() + Duration::from_secs(10);
        while core.chat_channels().iter().any(|c| c.id == ch && c.unread > 0) {
            assert!(Instant::now() < end, "the page did not mark message {n} read");
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    // The mark is in the configuration's file.
    let saved = || {
        find_file(tmp[1].path(), "sync.toml")
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default()
            .lines()
            .any(|l| l.strip_prefix("read_at = ").is_some_and(|v| v.trim() != "0"))
    };
    let end = Instant::now() + Duration::from_secs(10);
    while !saved() {
        assert!(Instant::now() < end, "the read mark was not saved");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(core.chat_channels().iter().find(|c| c.id == channel).unwrap().unread, 0);
    core.shutdown(5);
}

/// The first file called `name` below `dir`.
fn find_file(dir: &Path, name: &str) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.is_dir() {
            if let Some(f) = find_file(&p, name) {
                return Some(f);
            }
        } else if p.file_name().is_some_and(|f| f == name) {
            return Some(p);
        }
    }
    None
}

/// A `.torrent` file of one 40 kB file named `name`, nobody serving it.
fn torrent_file(dir: &Path, name: &str, seed: u8) -> String {
    let mut t = format!("d4:infod6:lengthi40000e4:name{}:{name}12:piece lengthi65536e6:pieces20:", name.len()).into_bytes();
    t.extend_from_slice(&[seed; 20]);
    t.extend_from_slice(b"ee");
    let f = dir.join(format!("{name}.torrent"));
    std::fs::write(&f, &t).unwrap();
    f.display().to_string()
}

/// The failure: **a poll of the notifier, a menu or a page waits for the engine's actor** while it is busy (a commit,
/// a stat of a hung disk): the host's UI thread hangs as long. Each call must answer while the actor is held.
#[test]
fn the_notifier_the_menus_and_the_pages_never_wait_for_a_busy_engine() {
    let (core, work, _tmp) = real_core();
    // A torrent held in its countdown (the default grace period), its `.torrent` file still in place.
    let id = core.add_source(torrent_file(&work, "Sintel.2010.1080p.BluRay.x264-GRP.mkv", 3)).unwrap();
    let choices = Choices::new(core.clone());
    let starting = Starting::new(core.clone(), choices.clone());
    // Primed as the app is (a library read made, the add's command answered).
    let mut calls = Calls::new(&core);
    calls.round(None, None);
    calls.held_round(&id, &choices, &starting);
    calls.round(None, None);

    // The engine's actor busy (a commit, a stat of a hung disk), held at a gate until the rounds are done: a call that
    // waits for it never answers meanwhile, however fast or slow the machine is.
    let held = engine_held(&core);
    let mut calls = Calls::new(&core);
    let h = held.clone();
    let r = calls.rounds_held(
        5,
        |_| false,
        |c| {
            c.round(None, None);
            c.held_round(&id, &choices, &starting);
        },
        move || h.store(false, Ordering::SeqCst),
    );
    held.store(false, Ordering::SeqCst);
    r.unwrap_or_else(|call| panic!("while the engine is busy: `{call}` waited for it (under way when its rounds ran 20 s)"));
    core.shutdown(5);
}

/// Start on a held torrent that could never fit, every file ticked (the starting notifier's and the chooser's Start)
/// answers the host's UI thread at once (its first poll, which is what the host waits for) and then says why, in the
/// engine's words, instead of starting; the torrent stays held. Fails when Start holds up the UI thread, starts a
/// download that cannot fit, or comes back without the reason.
#[test]
fn start_on_a_torrent_that_could_never_fit_answers_at_once_and_says_why() {
    let (core, work, _tmp) = real_core();
    // Room for 10 kB beyond the 1 GB kept free; the torrent is 40 kB.
    core.backend.test_free_space(Some(seedwell_engine::space::RESERVE + 10_000));
    let id = core.add_source(torrent_file(&work, "Sintel.2010.1080p.BluRay.x264-GRP.mkv", 5)).unwrap();
    let held = |core: &Core| {
        let s = core.snapshot();
        s.downloading.iter().chain(&s.queued).find(|r| r.id == id).map(|r| (r.awaiting_choice, r.pending.is_some()))
    };
    let end = Instant::now() + Duration::from_secs(10);
    let (awaiting, pending) = loop {
        if let Some(h) = held(&core).filter(|h| h.0 || h.1) {
            break h;
        }
        assert!(Instant::now() < end, "the add was not held");
        std::thread::sleep(Duration::from_millis(20));
    };
    if pending && !awaiting {
        // A countdown: Choose Files makes it a choice.
        assert!(core.pending_choose(id.clone()).unwrap());
    }
    let choices = Choices::new(core.clone());
    let c = wait(choices.clone().load_async(id.clone(), false)).expect("the chooser");
    c.select_all(true);
    for (name, mut f) in [
        ("Choices.confirm", Box::pin(choices.clone().confirm_async(id.clone())) as std::pin::Pin<Box<dyn Future<Output = Result<(), CoreError>> + Send>>),
        ("Starting.confirm", Box::pin(Starting::new(core.clone(), choices.clone()).confirm_async(id.clone()))),
    ] {
        let (took, first) = first_poll(f.as_mut());
        assert!(took < BOUND, "{name} held up the UI thread for {took:?}");
        let r = match first {
            std::task::Poll::Ready(r) => r,
            std::task::Poll::Pending => wait(f),
        };
        let e = r.expect_err("a choice that could never fit is refused").to_string();
        assert!(e.contains("Not enough space:") && e.contains("still to download"), "{name}: {e}");
        assert_eq!(held(&core), Some((true, false)), "{name}: still held for a choice");
        // The chooser is shown again: tick everything once more for the next Start.
        if let Some(c) = choices.chooser(id.clone(), false) {
            c.select_all(true);
        }
    }
    core.shutdown(5);
}

#[test]
fn the_users_commands_return_at_once_and_reach_a_busy_engine_in_order() {
    let (core, work, _tmp) = real_core();
    let id = core.add_source(torrent_file(&work, "Big.Buck.Bunny.2008.1080p.BluRay.x264-GRP.mkv", 4)).unwrap();
    core.pending_start_now(id.clone()).unwrap();
    core.backend.test_stall_engine(Duration::from_secs(2));
    std::thread::sleep(Duration::from_millis(50));
    // Pause, resume and pause again, then commands that wait for the engine's answer, while the engine cannot answer:
    // each call returns at once (its first poll; one whose work is done by then is ready).
    let ids = vec![id.clone()];
    let mut pending: Vec<std::pin::Pin<Box<dyn Future<Output = ()> + Send>>> = Vec::new();
    let mut give = |name: &str, mut f: std::pin::Pin<Box<dyn Future<Output = ()> + Send>>| {
        let (took, p) = first_poll(f.as_mut());
        assert!(took < BOUND, "{name} waited {took:?}");
        if p.is_pending() {
            pending.push(f);
        }
    };
    let c = core.clone();
    give("pause", Box::pin(c.clone().pause_async(ids.clone())));
    give("resume", Box::pin(c.clone().resume_async(ids.clone())));
    give("pause again", Box::pin(c.clone().pause_async(ids.clone())));
    give("set_limits", Box::pin(c.clone().set_limits_async(None, None)));
    give("ask_tracker_again", Box::pin(async move { c.ask_tracker_again_async(vec![]).await; }));
    let c = core.clone();
    give("tracker_stats", Box::pin(async move { c.tracker_stats_async("public".into()).await; }));
    // They all finish, in the order they were given: the torrent ends paused.
    for f in pending {
        wait(f);
    }
    let paused = (0..100).any(|_| {
        std::thread::sleep(Duration::from_millis(50));
        let s = core.snapshot();
        s.downloading.iter().chain(&s.queued).any(|r| r.id == id && r.state == TransferState::Paused)
    });
    assert!(paused, "the last command (pause) is the one in force");
    // A result comes back through the future: a move of a torrent that does not exist is refused.
    let moved = wait(core.clone().move_to_async(vec!["00".repeat(20)], work.join("x").display().to_string()));
    assert!(moved.as_ref().map_or(true, |m| m.queued == 0), "{moved:?}");
    core.shutdown(5);
}

/// The shield icon's model (polled every `refresh_ms`) and the proxy window's model never wait for a key being tested
/// (a proxy that takes seconds to answer) or for a busy engine; the key test itself returns at once to the host (its
/// first poll) and finishes later. Hosts: the Mac polls on its main thread, Windows on the dispatcher.
#[test]
fn the_proxy_icon_never_waits_for_a_key_test_or_a_busy_engine() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let fake = rt.block_on(seedwell_socks::testkit::FakeProxy::start("svc-user", "svc-pass"));
    fake.set_delay(Duration::from_millis(1500));
    let (core, _work, _tmp) = real_core();
    core.set_proxy_preset_for_tests(vec![fake.addr().ip().to_string()], fake.addr().port());
    let _ = core.proxy_model();
    let mut test = Box::pin(core.clone().proxy_set_nordvpn_key_async("svc-user".into(), "svc-pass".into()));
    let (took, p) = first_poll(test.as_mut());
    assert!(took < BOUND && p.is_pending(), "the key test held the host for {took:?}");
    let mut calls = Calls::new(&core);
    let mut saw_progress = false;
    // Repeated (the engine busy again) until 5 rounds could tell a wait from a busy machine; the key is tested in the
    // first.
    for _ in 0..4 {
        if calls.conclusive >= 5 && saw_progress {
            break;
        }
        core.backend.test_stall_engine(Duration::from_secs(2));
        let end = Instant::now() + Duration::from_millis(2000);
        while Instant::now() < end {
            let m = calls.time("proxy_model", |c| c.proxy_model());
            let w = calls.time("proxy_open_modal_model", |c| c.proxy_open_modal_model());
            calls.settle();
            saw_progress |= !w.progress.is_empty() && m.refresh_ms <= crate::torrent_proxy::REFRESH_BUSY_MS;
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    calls.assert_quick("the proxy's models while a key is tested and the engine is busy");
    assert!(saw_progress, "the window says the key is being tested, and the icon asks again soon");
    assert!(wait(test).is_ok());
    core.shutdown(5);
}

/// The failure this targets: **adding a big folder "On all my devices", files on demand for the other devices, holds up
/// the app's UI thread** while the folder is added, its first scan runs and its statement goes to the user's devices (a
/// 914 GB, 407-file folder of films, 2026-11-06). Add Folder's Start runs on a thread of its own, as the hosts run it
/// (`sync_add_start_async`); meanwhile and after it, every call the hosts make on their UI thread is timed (the menu,
/// the window, Finder's badges, and the folder's Share and Edit dialogs with their switches), every save slow.
#[test]
fn the_apps_calls_never_wait_for_a_big_folder_added_on_all_my_devices() {
    /// Films of 64 MiB: only their size is set (sparse where the disk allows it), so a scan that reads them is slow.
    const FILMS: usize = 40;
    const FILM: u64 = 64 << 20;
    let (core, work, _tmp) = real_core();
    let place = work.join("Movies");
    std::fs::create_dir_all(&place).unwrap();
    for i in 0..FILMS {
        std::fs::File::create(place.join(format!("Film {i:03}.mkv"))).unwrap().set_len(FILM).unwrap();
    }
    // A group of this computer's own devices (the "On all my devices" statement is said in it).
    core.devices_pair_link().unwrap();
    Calls::new(&core).round(None, None);
    let shown = crate::devices_text::FollowLine { shown: true, ..core.sync_follow_line_new(false) };
    let form = SyncAddForm { folder: place.display().to_string(), on_demand: true, all_devices: true, follow: shown, ..core.sync_add_form(None) };

    seedwell_sync_net::shared::test_slow_saves(SLOW_SAVE);
    let adder = {
        let core = core.clone();
        std::thread::spawn(move || core.sync_add_start(form))
    };
    let mut calls = Calls::new(&core);
    calls.rounds_while(Duration::from_secs(30), None, None, |_| adder.is_finished());
    let f = adder.join().unwrap().unwrap();
    let id = f.id.clone();
    // Its first scan (it lists the films, reading none of them) and the statement's saves, and a while after.
    let end = Instant::now() + Duration::from_secs(30);
    let mut listed = Instant::now() + Duration::from_secs(30);
    while Instant::now() < end && Instant::now() < listed + Duration::from_secs(2) {
        calls.round(Some(&id), None);
        if listed > Instant::now() && folder_state(&core, &id).is_some_and(|s| s.state != SyncState::Scanning && s.files >= FILMS as u64) {
            listed = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    seedwell_sync_net::shared::test_slow_saves(Duration::ZERO);
    calls.assert_quick("while a big folder is added on all my devices");
    let s = folder_state(&core, &id).unwrap();
    // Listed once is what counts: a later scan may have begun since (the watcher's events for the films written just
    // before the folder was added arrive after the first scan), and its Scanning is no failure.
    assert!(listed <= Instant::now() && s.files >= FILMS as u64, "the films were not listed in 30 s: {s:?}");
    assert!(core.sync_follow_line(id.clone()).on, "the folder is not on all my devices");
    assert!(s.on_demand_others && !s.on_demand, "on demand for the other devices, its files in place here: {s:?}");
    core.shutdown(5);
}

/// The failure this targets: **the Share dialog's draw makes the status of every folder and channel** on the hosts'
/// UI thread (a snapshot: each folder's members, absences and index; every channel's messages counted for its unread
/// count), each time it is drawn, for one folder's name, role, sharing end and chat and the channels' names. Measured
/// while a 407-film folder was added on all my devices next to six folders and 6000 chat messages (debug build): 1.1 ms
/// a draw (p99 2.8 ms), growing with every folder and message; reading that folder alone, 0.12 ms (p99 0.3 ms). Fails
/// when a call the dialog makes as it opens or is drawn makes a status, or when what it reads says another name, role,
/// sharing end or chat than the snapshot and the channel list do.
#[test]
fn the_share_dialog_reads_its_folder_alone_and_says_what_the_snapshot_says() {
    let (core, work, _tmp) = real_core();
    let place = work.join("Films");
    tree(&place, 10, 0);
    let f = core.sync_add_folder(place.display().to_string()).unwrap();
    // The folder's link joins a new channel, and its sharing ends in a day; a channel of its own besides.
    let with_chat = SyncShareForm { with_chat: true, ..core.sync_share_form(f.id.clone()) };
    let chat = core.sync_share_copy_link(with_chat).unwrap().form.chat;
    core.sync_set_share_until(f.id.clone(), 1_900_000_000).unwrap();
    let other = core.backend.sync().chat_new("Notes", false).unwrap().id;
    core.sync_set_share_until(other.clone(), 1_900_000_100).unwrap();

    let before = seedwell_sync_net::shared::statuses_made_here();
    for id in [&f.id, &other] {
        let form = core.sync_share_form(id.clone());
        let invites = core.sync_invites(id.clone());
        let w = core.sync_share_window(form.clone(), invites, 1_792_938_725, Arc::new(Clock));
        assert!(w.gone.is_none() && w.copy_title.is_some(), "{w:?}");
        core.sync_share_window(SyncShareForm { role: SyncRole::ReadOnly, ..form }, Vec::new(), 1_792_938_725, Arc::new(Clock));
    }
    core.sync_share_window(sync_share_form_opening("0".repeat(32)), Vec::new(), 1_792_938_725, Arc::new(Clock));
    let made = seedwell_sync_net::shared::statuses_made_here() - before;
    assert_eq!(made, 0, "the Share dialog made {made} folder or channel statuses");
    // (The count counts: a snapshot makes one per folder.)
    core.sync_snapshot();
    assert!(seedwell_sync_net::shared::statuses_made_here() > before);

    // What the dialog reads is what the snapshot and the channel list say.
    let sync = core.backend.sync();
    let s = folder_state(&core, &f.id).unwrap();
    let t = sync.share_target(&f.id).unwrap();
    assert_eq!((t.name, t.role, t.share_until_s, t.is_channel, t.channel_id), (s.name, s.role, s.share_until_s, false, s.channel_id.clone()));
    assert_eq!(s.channel_id.as_deref(), Some(chat.as_str()), "the folder's chat");
    let channels = core.chat_channels();
    let c = channels.iter().find(|c| c.id == other).unwrap();
    let t = sync.share_target(&other).unwrap();
    assert_eq!((t.name.as_str(), t.role, t.share_until_s, t.is_channel, t.channel_id), (c.name.as_str(), c.role, c.share_until_s, true, None));
    let listed: Vec<(String, String, SyncRole)> = sync.share_channels().into_iter().map(|c| (c.id, c.name, c.role)).collect();
    let all: Vec<(String, String, SyncRole)> = channels.into_iter().map(|c| (c.id, c.name, c.role)).collect();
    assert_eq!(listed, all, "the channels, in the channel list's order");
    assert!(sync.share_target(&"0".repeat(32)).is_none() && sync.share_target("not an id").is_none());
    core.shutdown(5);
}


/// The failure this targets: **the Add Folder and Edit dialogs look at the disk on the hosts' UI thread**, where a
/// network drive that does not answer (a NAS asleep, a share gone) holds the dialog, and the app with it, for as long
/// as it likes. The Add dialog asked whether its location's folder is there on every render, and numbered a pasted
/// link's default place and looked for a folder of its name there (resolving the path of every synced folder) on every
/// keystroke; the Edit dialog asked whether the folder's parent is there on every render. A test cannot make a drive
/// stop answering, so it changes what those questions would find between two runs of the calls the hosts make on their
/// UI thread: the default location with a folder of the link's name in it, the folder a place was chosen in and the
/// edited folder's parent are there, then gone. Calls that never look answer the same both times. The places the
/// dialog needs from the disk come from `sync_add_places` (run apart, off the UI thread), which does see the change.
#[test]
fn the_add_and_edit_dialogs_never_look_at_the_disk_so_a_drive_that_does_not_answer_cannot_hold_up_the_ui() {
    let (core, work, _tmp) = real_core();
    let places = work.join("Places");
    let mut s = core.sync_settings();
    s.default_location = places.display().to_string();
    core.set_sync_settings(s).unwrap();
    // A link to a folder named Team not synced here (made, shared, then removed).
    let team = work.join("Mine").join("Team");
    tree(&team, 3, 0);
    let f = core.sync_add_folder(team.display().to_string()).unwrap();
    let link = core.sync_create_invite(f.id.clone(), SyncRole::ReadWrite, 1, 7, None).unwrap().link;
    core.sync_remove(f.id, false).unwrap();
    // A folder in the Edit dialog, and a folder picked in the pickers.
    let notes = work.join("Edit").join("Notes");
    tree(&notes, 3, 0);
    let edited = core.sync_add_folder(notes.display().to_string()).unwrap();
    let chosen = work.join("Chosen");
    // Windows refuses to rename a folder while a handle is open beneath it, and the core watches the edited folder in
    // `Edit`: there the edited folder's parent stays (the Mac and Linux runs take it away).
    let mut gone = vec![(places.clone(), "Places away"), (chosen.clone(), "Chosen away")];
    if !cfg!(windows) {
        gone.push((work.join("Edit"), "Edit away"));
    }
    let there = |on: bool| {
        for (dir, away) in &gone {
            let away = work.join(away);
            if on && !dir.exists() {
                std::fs::create_dir_all(&away).unwrap();
                std::fs::rename(&away, dir).unwrap();
            } else if !on && dir.exists() {
                std::fs::rename(dir, &away).unwrap();
            }
        }
        if on {
            std::fs::create_dir_all(places.join("Team")).unwrap();
        }
    };
    there(true);
    // The forms the host holds (values: the same both times), with the places as read while everything is there.
    let read = core.sync_add_places(link.clone());
    assert!(read.default_location.as_deref().is_some_and(|p| p.ends_with("Team 2")) && read.existing_folder.is_some() && read.default_parent_there, "{read:?}");
    let opening = core.sync_add_form(Some(link.clone()));
    let placed = sync_add_set_places(opening.clone(), read.clone());
    let edit = core.sync_edit_form(edited.id.clone());
    let (mac, windows) = (crate::host::host_features_all(), Vec::new());
    // Every call the hosts make on their UI thread while the dialogs are open, and what each answers.
    let calls = |core: &Core| -> Vec<String> {
        let mut out = Vec::new();
        let local = core.sync_add_form(None);
        let typed = core.sync_add_set_link(local.clone(), link.clone());
        let existing = sync_add_set_location(placed.clone(), read.existing_folder.clone().unwrap());
        let picked = sync_add_choose_parent(placed.clone(), chosen.display().to_string());
        let not_a_link = core.sync_add_set_link(placed.clone(), "hello".into());
        for form in [&local, &opening, &typed, &placed, &existing, &picked, &not_a_link] {
            out.push(format!("{form:?}"));
            for features in [&mac, &windows] {
                out.push(format!("{:?}", core.sync_add_window(form.clone(), features.clone())));
            }
        }
        out.push(format!("{:?}", core.sync_add_form(Some(link.clone()))));
        out.push(format!("{:?}", sync_add_set_places(typed, read.clone())));
        let moved = sync_edit_choose_parent(edit.clone(), chosen.display().to_string());
        for form in [&edit, &moved] {
            out.push(format!("{:?}", sync_edit_window(form.clone(), crate::host::host_windows_all(), mac.clone())));
        }
        out
    };
    let with_disk = calls(&core);
    there(false);
    let without = calls(&core);
    for (a, b) in with_disk.iter().zip(&without) {
        assert_eq!(a, b, "a call of the dialogs answered after looking at the disk");
    }
    assert_eq!(with_disk.len(), without.len());
    // What was read then is what the dialog shows: the picker opens in the folders known to be there.
    let w = core.sync_add_window(placed.clone(), mac.clone());
    assert_eq!(w.location_picker.start.as_deref(), Some(places.display().to_string().as_str()));
    assert_eq!(w.locations.len(), 2, "the numbered place and the folder of that name there: {w:?}");
    assert_eq!(sync_edit_window(edit.clone(), crate::host::host_windows_all(), mac.clone()).move_picker.start, Some(work.join("Edit").display().to_string()));
    // The disk did change under the calls: read now, the places say so.
    let gone = core.sync_add_places(link.clone());
    assert_eq!(
        (gone.default_location.as_deref(), gone.existing_folder.as_deref(), gone.default_parent_there),
        (Some(places.join("Team").display().to_string().as_str()), None, false)
    );
    let w = core.sync_add_window(sync_add_set_places(opening, gone), mac);
    assert_eq!(w.location_picker.start, None, "the default location's folder is not there: the system's choice");
    core.shutdown(5);
}

/// Hears the core's `on_space_low`.
#[derive(Default)]
struct SpaceHeard(std::sync::Mutex<Vec<(String, u64, u32)>>);
impl CoreListener for SpaceHeard {
    fn on_transfer_finished(&self, _: TransferRow) {}
    fn on_error(&self, _: Option<String>, _: String) {}
    fn on_goal_reached(&self, _: TransferRow) {}
    fn on_needs_choice(&self, _: TransferRow) {}
    fn on_auto_added(&self, _: AutoAdded) {}
    fn on_duplicate(&self, _: String, _: String, _: u32) {}
    fn on_space_low(&self, volume: String, free: u64, waiting: u32) {
        self.0.lock().unwrap().push((volume, free, waiting));
    }
    fn on_add_request(&self, _: AddRequestInfo) {}
    fn on_agent_activity(&self, _: AgentActivity) {}
    fn on_settings_changed(&self, _: String, _: Vec<String>, _: Vec<String>) {}
    fn on_settings_rejected(&self, _: String, _: String) {}
    fn on_locations_changed(&self, _: u32, _: u64) {}
    fn on_attention_changed(&self) {}
    fn on_pending_changed(&self) {}
}

/// A download that stops because the disk ran down to the reserve reaches the host's listener (`on_space_low`) once,
/// and the notifier turns it into the engine's notice that opens Downloads: the path the app and the Windows app post
/// from. Fails when the engine's event is not forwarded to the listener, or comes out as another notice.
#[test]
fn a_download_stopped_for_room_reaches_the_listener_and_becomes_a_notice() {
    let (core, work, _tmp) = real_core();
    let heard = Arc::new(SpaceHeard::default());
    core.set_listener(heard.clone());
    let id = core.add_source(torrent_file(&work, "Sintel.2010.1080p.BluRay.x264-GRP.mkv", 6)).unwrap();
    core.pending_start_now(id.clone()).unwrap();
    // It runs (checked and admitted: nothing is on disk, so it fits), then the disk runs down to the reserve. A row says
    // Downloading before the session admits it, and room that goes then holds it at its start, which its row says and
    // no event does (by design; the engine's `space.rs` tests wait for blocks for that reason, and a full check's load
    // once made this test wait 30 s for an event that was never to come). This one has no peer to get blocks from: held
    // at its start (its row says why, and no event came), the room comes back and it goes again once it runs.
    // A download held at its start is queued (`snapshot.queued`), not in `snapshot.downloading`, so look in both.
    let row = || {
        let s = core.snapshot();
        s.downloading.iter().chain(&s.queued).find(|r| r.id == id).cloned()
    };
    // (Held for room: the engine's words on its row. Without a peer it also says it stalls, which is no hold.)
    let held = |r: &crate::types::TransferRow| r.waiting_note.as_deref().is_some_and(|n| n.starts_with("Not enough space"));
    let end = Instant::now() + Duration::from_secs(90);
    let mut attempt = 0u32;
    'told: loop {
        while !row().is_some_and(|r| r.state == TransferState::Downloading && !held(&r)) {
            assert!(Instant::now() < end, "the download did not start: {:?}", row().map(|r| (r.state, r.waiting_note)));
            std::thread::sleep(Duration::from_millis(50));
        }
        if attempt > 0 {
            // Under heavy load (utility priority), let the actor finish startup and reach `Ready` + admission before
            // dropping free space again, so we don't repeatedly race before admission.
            std::thread::sleep(Duration::from_millis(u64::from(attempt.min(5)) * 400));
        }
        attempt += 1;
        core.backend.test_free_space(Some(seedwell_engine::space::RESERVE));
        // The engine looks every 5 s; the event comes with the stop that its row shows.
        let mut held_since = None;
        loop {
            if !heard.0.lock().unwrap().is_empty() {
                break 'told;
            }
            assert!(Instant::now() < end, "the listener was not told: {:?}", row().map(|r| (r.state, r.waiting_note)));
            if row().is_some_and(|r| held(&r)) {
                let since = *held_since.get_or_insert_with(Instant::now);
                if since.elapsed() > Duration::from_secs(6) {
                    // Held at its start: no event is said for that.
                    core.backend.test_free_space(None);
                    continue 'told;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let (volume, free, waiting) = heard.0.lock().unwrap()[0].clone();
    assert_eq!((free, waiting), (seedwell_engine::space::RESERVE, 1));
    let NoticeOutcome::Post { notice } = Notices::new(core.clone()).event(NoticeEvent::SpaceLow { volume, free, waiting }) else {
        panic!("a notice")
    };
    assert_eq!((notice.kind, notice.title.as_str()), (NoticeKind::SpaceLow, "Downloads paused: disk almost full"));
    assert!(notice.body.starts_with("1 download waits for room on "), "{}", notice.body);
    assert_eq!(notice.route, NoticeRoute::Place { place: LibraryPlace::Downloads });
    core.shutdown(5);
}

/// The Rules tab's two reads on a host's UI thread (Windows calls them there): **each reads a settings file once**.
/// A settings file written in the last 2 s is not kept by the cache, so every read of it is a disk read and parse; the
/// preview read `rules.toml` twice (once for the saved set, again to build the edited one) and a Windows runner's
/// disk made that call take 462 ms while `rule_counts` took 1-4 ms. Fails when either call reads a file more than once.
#[test]
fn the_rules_tab_reads_each_settings_file_once_per_call() {
    let (core, _work, _g) = real_core();
    let doc = core.rules_load();
    let before = core.settings.rules_reads();
    let _ = core.rule_preview(doc.clone(), "*".into());
    let after_preview = core.settings.rules_reads();
    let _ = core.rule_counts(doc);
    let after_counts = core.settings.rules_reads();
    let (p, c) = ((after_preview.0 - before.0, after_preview.1 - before.1), (after_counts.0 - after_preview.0, after_counts.1 - after_preview.1));
    assert!(p.0 <= 1 && p.1 <= 1, "rule_preview read (rules.toml, trackers.toml) {p:?} times");
    assert!(c.0 <= 1 && c.1 <= 1, "rule_counts read (rules.toml, trackers.toml) {c:?} times");
    core.shutdown(5);
}
