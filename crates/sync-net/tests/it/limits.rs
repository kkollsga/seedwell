//! The QA switch that makes the speed limits apply to LAN sessions too (`SEEDWELL_QA_LIMIT_LAN`, SPEC §7G.3): honoured
//! only in an isolated run (a state folder inside a temporary folder); and a syncing folder's time left over a link it
//! limits. Loopback only.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::{Duration, Instant};

use seedwell_sync_net::SyncHandle;
use seedwell_sync_net::limit::QA_LIMIT_LAN;
use seedwell_sync_net::status::FolderState;
use seedwell_sync_proto::ids::FolderId;
use seedwell_sync_proto::members::Role;

const SIZE: usize = 1 << 20;

/// How long a 1 MiB file takes from A to B over loopback, with A's upload and B's download limits (KiB/s, 0: none),
/// each device's state in a folder of `states`. `None`: not there after `secs`.
async fn transfer(states: &Path, up_kib: u32, down_kib: u32, secs: u64) -> Option<Duration> {
    let a = crate::chat::start_at(&states.join("a"), "Alpha", |_| {}).await;
    let b = crate::chat::start_at(&states.join("b"), "Beta", |_| {}).await;
    a.set_settings(seedwell_sync_net::config::Settings { up_kib, ..a.settings() }).unwrap();
    b.set_settings(seedwell_sync_net::config::Settings { down_kib, ..b.settings() }).unwrap();
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("big.bin"), vec![9u8; SIZE]).unwrap();
    let st = a.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let link = a.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let to = fb.path().join("Shared");
    let start = Instant::now();
    b.join_folder(&link, to.clone()).await.unwrap();
    b.add_address(&id, SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), a.port())).unwrap();
    let end = start + Duration::from_secs(secs);
    let mut took = None;
    while Instant::now() < end {
        if std::fs::metadata(to.join("big.bin")).is_ok_and(|m| m.len() == SIZE as u64) {
            took = Some(start.elapsed());
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    shut(a, b).await;
    took
}

async fn shut(a: SyncHandle, b: SyncHandle) {
    a.shutdown().await;
    b.shutdown().await;
}

fn set(on: bool) {
    // SAFETY: the one test that changes it; each test runs in its own process (nextest), and the services read it
    // only when they start, after this.
    unsafe {
        if on {
            std::env::set_var(QA_LIMIT_LAN, "1");
        } else {
            std::env::remove_var(QA_LIMIT_LAN);
        }
    }
}

/// The LAN is never limited, but in an isolated run with the QA switch on; the user's own Seedwell (a state folder
/// outside any temporary folder) ignores the switch. (One test: the switch is the process's environment.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_qa_switch_limits_the_lan_only_in_an_isolated_run() {
    let temp = tempfile::tempdir().unwrap();

    // Without the switch, a limit of 1 KiB/s (1024 s for the file) does not hold up the LAN.
    set(false);
    assert!(transfer(&temp.path().join("off"), 1, 1, 60).await.is_some(), "the LAN is not limited");

    // With it, in an isolated run: 200 KiB/s down (about 5 s for the file), then 200 KiB/s up.
    set(true);
    let down = transfer(&temp.path().join("down"), 0, 200, 60).await.expect("the file came");
    assert!(down >= Duration::from_millis(2500), "the download limit holds on the LAN: {down:?}");
    let up = transfer(&temp.path().join("up"), 200, 0, 60).await.expect("the file came");
    assert!(up >= Duration::from_millis(2500), "the upload limit holds on the LAN: {up:?}");

    // With it, but the state folders outside any temporary folder (as the user's Seedwell's are): ignored.
    let states = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("qa-limit-lan-{}", std::process::id()));
    assert!(!seedwell_platform::dirs::in_temp_folder(&states), "the build's own folder is not a temporary one: {}", states.display());
    let outside = transfer(&states, 1, 1, 60).await;
    let _ = std::fs::remove_dir_all(&states);
    assert!(outside.is_some(), "the switch is ignored outside an isolated run");
    set(false);
}

/// Bytes that differ throughout (so every chunk is its own and is fetched).
fn noise(n: usize, seed: u64) -> Vec<u8> {
    let mut s = seed;
    (0..n)
        .map(|_| {
            s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (s >> 33) as u8
        })
        .collect()
}

/// A member fetching a folder over a slow link, its status polled as the app polls it (every 250 ms): the time left
/// shows while it syncs, in step with the real time left, and goes once it is up to date. Fails if the status never
/// has a time on a real sync (the estimate not fed, the bytes still needed not known while the chunks come), if the
/// time is far off either way (the wait for the first bytes measured as rate, a wrong unit, bytes left undercounted),
/// or if it lingers on a folder that is done. Both as one file and as four: a pull that settles while a job still
/// fetches (its retry, a peer's index) found the same bytes needed and counted what had come so far as still to come,
/// so the time went back to the whole folder's each time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_syncing_folder_says_its_time_left_until_it_is_done() {
    for (files, len) in [(1usize, 8_000_000usize), (4, 2_000_000)] {
        time_left_as_it_syncs(files, len).await;
    }
}

/// [`a_syncing_folder_says_its_time_left_until_it_is_done`] for `files` files of `len` bytes.
async fn time_left_as_it_syncs(files: usize, len: usize) {
    let temp = tempfile::tempdir().unwrap();
    let a = crate::chat::start_at(&temp.path().join("a"), "Alpha", |_| {}).await;
    let b = crate::chat::start_at(&temp.path().join("b"), "Beta", |_| {}).await;
    // 320 KiB/s on the LAN: about 25 s for the 8 MB.
    const CAP: f64 = 320.0 * 1024.0;
    b.test_limit_lan(true);
    b.set_settings(seedwell_sync_net::config::Settings { down_kib: 320, ..b.settings() }).unwrap();
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for i in 0..files {
        std::fs::write(fa.path().join(format!("part{i}.bin")), noise(len, 7 + i as u64)).unwrap();
    }
    let st = a.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let link = a.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let to = fb.path().join("Shared");
    b.join_folder(&link, to.clone()).await.unwrap();
    b.add_address(&id, SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), a.port())).unwrap();

    let status = || b.snapshot().folders.into_iter().find(|f| f.id == st.id).expect("the folder");
    let all_here = || (0..files).all(|i| std::fs::metadata(to.join(format!("part{i}.bin"))).is_ok_and(|m| m.len() == len as u64));
    let start = Instant::now();
    let end = start + Duration::from_secs(180);
    // (seconds since the start, the time left the status said)
    let mut shown: Vec<(f64, u64)> = Vec::new();
    loop {
        assert!(Instant::now() < end, "not synced after 180 s ({files} files); times shown: {shown:?}");
        let f = status();
        if let Some(eta) = f.eta_secs {
            assert_eq!(f.state, FolderState::Syncing, "a time only while it syncs: {f:?}");
            shown.push((start.elapsed().as_secs_f64(), eta));
        }
        if f.state == FolderState::UpToDate && all_here() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let done = start.elapsed().as_secs_f64();
    assert!(!shown.is_empty(), "a time left while it synced ({done:.0} s, {files} files)");
    for &(at, eta) in &shown {
        let real = done - at;
        assert!((eta as f64) <= real * 3.0 + 15.0, "{files} files: {eta} s said at {at:.1} s, done {real:.1} s later: {shown:?}");
        // In its last seconds the time left is a few seconds, never the whole folder's again (what came counted as to
        // come): what is left then came in those seconds at the rate measured, whatever the load.
        let whole = (files * len) as f64 / CAP;
        assert!(real >= 5.0 || (eta as f64) < whole * 0.6, "{files} files: {eta} s said at {at:.1} s, done {real:.1} s later: {shown:?}");
        // Never wildly short. The cap makes the real time left at least the bytes not fetched by then (all of them,
        // less what the cap lets in since the start and its half-second burst) over the cap; load only makes it
        // longer, so this holds on a slow runner too, where a bound from the measured end would not.
        let least = (files * len) as f64 / CAP - at - 0.5;
        assert!((eta as f64) >= least * 0.75 - 2.0, "{files} files: {eta} s said at {at:.1} s, at least {least:.1} s were left: {shown:?}");
    }
    assert_eq!(status().eta_secs, None, "no time once it is up to date");
    shut(a, b).await;
}

/// The failure: a file a pull round placed counts as all still to come until the folder shows the bytes needed that
/// round left. Its download's bytes stop counting as here at the placing, while the bytes needed the folder shows still
/// count the file, so the time left went back to the whole folder's in its last moment (a loaded machine: "25 s" said
/// 27.7 s in, done 0.6 s later). The round pauses here before it works out the bytes needed (a slow disk, the core
/// held), which holds that moment open; the bytes left, worked out as the status does and looked at all the while,
/// never go up once the file has started coming.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_placed_file_never_counts_as_still_to_come() {
    const LEN: usize = 2_000_000;
    let temp = tempfile::tempdir().unwrap();
    let a = crate::chat::start_at(&temp.path().join("a"), "Alpha", |_| {}).await;
    let b = crate::chat::start_at(&temp.path().join("b"), "Beta", |_| {}).await;
    // 512 KiB/s on the LAN: about 4 s for the file.
    b.test_limit_lan(true);
    b.set_settings(seedwell_sync_net::config::Settings { down_kib: 512, ..b.settings() }).unwrap();
    b.test_need_pause(Duration::from_secs(2));
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("part.bin"), noise(LEN, 11)).unwrap();
    let st = a.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let link = a.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let to = fb.path().join("Shared");
    b.join_folder(&link, to.clone()).await.unwrap();
    b.add_address(&id, SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), a.port())).unwrap();

    let state = || b.snapshot().folders.into_iter().find(|f| f.id == st.id).map(|f| f.state);
    let end = Instant::now() + Duration::from_secs(120);
    // Each new value of the bytes left, from the first look that counts any.
    let mut seen: Vec<u64> = Vec::new();
    loop {
        assert!(Instant::now() < end, "not synced in 120 s: {seen:?}");
        let left = b.test_bytes_left(&id).unwrap();
        if (left > 0 || !seen.is_empty()) && seen.last() != Some(&left) {
            seen.push(left);
        }
        if let Some(least) = seen.iter().min() {
            assert!(left <= *least, "{left} bytes left after {least} (the bytes left so far: {seen:?})");
        }
        if state() == Some(FolderState::UpToDate) && std::fs::metadata(to.join("part.bin")).is_ok_and(|m| m.len() == LEN as u64) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(seen.len() > 2, "it was looked at while the file came: {seen:?}");
    shut(a, b).await;
}

/// The failure: a stream of a file not hashed yet starts again from its first byte (its maker let its read go, as a
/// restart does), and the time left still counts what came before as here: the bytes thrown away are taken off the
/// bytes still needed, so the time left is far short and then not shown at all while the whole file is still to come.
/// A 64 MiB file over a 2 MiB/s link, its maker's read let go after half of it came (four pieces: the time left is
/// shown by then): every time shown once the receiver threw its bytes away is at least what the link lets the whole
/// file come in, and one is shown.
///
/// Measured from the throw-away, not from the maker's let-go: the receiver learns of it only when it asks for its
/// next piece and is answered busy, and its own download limit holds that ask back for up to a piece's time (4 s).
/// Until then it rightly counts what it has (half the file left); a check from the let-go failed whenever the time
/// left was already shown in that gap (an earlier status look, under load: "15 s said 0.5 s after the let-go").
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stream_that_starts_again_counts_none_of_what_it_threw_away() {
    const LEN: usize = 64 << 20;
    const CAP: f64 = 2.0 * 1024.0 * 1024.0;
    let temp = tempfile::tempdir().unwrap();
    let a = crate::chat::start_at(&temp.path().join("a"), "Alpha", |_| {}).await;
    let b = crate::chat::start_at(&temp.path().join("b"), "Beta", |_| {}).await;
    b.test_limit_lan(true);
    b.set_settings(seedwell_sync_net::config::Settings { down_kib: 2048, ..b.settings() }).unwrap();
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("film.bin"), noise(LEN, 77)).unwrap();
    // Listed first: the film is hashed as it streams to B.
    let st = a.add_folder_with(fa.path().to_path_buf(), true).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let link = a.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let to = fb.path().join("Shared");
    b.join_folder(&link, to.clone()).await.unwrap();
    b.add_address(&id, SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), a.port())).unwrap();

    let status = || b.snapshot().folders.into_iter().find(|f| f.id == st.id).expect("the folder");
    let streamed = to.join(seedwell_sync::pull::stream_temp_path("film.bin"));
    let start = Instant::now();
    let end = start + Duration::from_secs(240);
    let mut let_go = false;
    // The last look (seconds since the start, taken before it) that found B's temp file still holding half of it
    // after the let-go: B threw its bytes away after that.
    let mut kept = 0.0;
    // That look, and the one that found the temp file cut back (B threw its bytes away in between).
    let mut thrown: Option<(f64, f64)> = None;
    // (seconds since the start, the time left the status said)
    let mut shown: Vec<(f64, u64)> = Vec::new();
    loop {
        assert!(Instant::now() < end, "not synced after 240 s; times shown: {shown:?}");
        let now = start.elapsed().as_secs_f64();
        let len = std::fs::metadata(&streamed).ok().map(|m| m.len());
        // Half of it here (four pieces of 8 MiB): the maker lets its read go, and B starts again from its first byte
        // when it asks for the next piece (that one, or a later one if this look came late).
        if !let_go && len.is_some_and(|l| l >= (LEN / 2) as u64) {
            a.test_forget_streams();
            let_go = true;
            kept = now;
        } else if let_go && thrown.is_none() {
            match len {
                Some(l) if l < (LEN / 2) as u64 => thrown = Some((kept, now)),
                Some(_) => kept = now,
                None => {}
            }
        }
        let f = status();
        if let Some(eta) = f.eta_secs {
            shown.push((start.elapsed().as_secs_f64(), eta));
        }
        if f.state == FolderState::UpToDate && std::fs::metadata(to.join("film.bin")).is_ok_and(|m| m.len() == LEN as u64) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let done = start.elapsed().as_secs_f64();
    assert!(let_go, "half of it came before the end");
    let (before, seen) = thrown.unwrap_or_else(|| panic!("the stream never started again from its first byte: {shown:?}"));
    // (Half a second after the look that saw it: B says it threw its bytes away just after it cuts its file.)
    let after: Vec<(f64, u64)> = shown.iter().copied().filter(|&(at, _)| at > seen + 0.5).collect();
    assert!(
        after.iter().any(|&(at, _)| done - at >= 12.0),
        "no time left shown after the stream started again (between {before:.1} s and {seen:.1} s, done at {done:.1} s): {shown:?}"
    );
    for &(at, eta) in &after {
        // All of it comes again from the start: at least what the link has not let in since (less its burst). From
        // the last look before the throw-away, which can only make this less.
        let least = LEN as f64 / CAP - (at - before) - 0.5;
        assert!((eta as f64) >= least * 0.75 - 2.0, "{eta} s said at {at:.1} s, at least {least:.1} s were left (started again after {before:.1} s): {shown:?}");
    }
    shut(a, b).await;
}

/// The failure: the receiver's own writes reach its folder's watcher (a download's temp file grows by each piece;
/// Windows' watcher reports every write) and each starts a scan, so the folder says Scanning for a moment, again and
/// again, while nothing here changed. Every status that sees it starts the time left over (none for the next five
/// seconds of arrivals), so over a slow link no time left was shown at all (Windows CI: none in 49 s of a 64 MiB
/// stream). The watcher runs before the download starts, and the file comes in pieces (the engine's own count of the
/// bytes here grows by each): no scan the watcher starts meanwhile is of anything but the placed file, or of
/// everything (the watcher lost track of what changed, dropped or coalesced events under load: it then rescans).
///
/// Looked at the folder's state and its temp file before, this failed under load in ways that were the test's own:
/// the watcher started with three pieces in; a rescan for events the system dropped said Scanning; the file was
/// placed before a look at the temp file saw it grow ("placed before its first piece was seen"); and the invite link
/// names A's address, so B fetched the file as it joined, all of it before its watcher ran (no dial until then now).
/// Neither the scans' scopes nor the engine's count of the bytes here depend on when the test looks. (On the Mac the state never caught
/// the failure at all: the folder's loop takes the watcher's events only after the pull that streams the file. The
/// scopes do: with the filter of the folder's own events off, they name the temp file.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_downloads_own_writes_start_no_scan() {
    // Four pieces of 8 MiB over 4 MiB/s: three written after the first, two seconds apart.
    const LEN: usize = 32 << 20;
    let temp = tempfile::tempdir().unwrap();
    let a = crate::chat::start_at(&temp.path().join("a"), "Alpha", |_| {}).await;
    let b = crate::chat::start_at(&temp.path().join("b"), "Beta", |_| {}).await;
    b.test_record_watch_scans(true);
    b.test_limit_lan(true);
    b.set_settings(seedwell_sync_net::config::Settings { down_kib: 4096, ..b.settings() }).unwrap();
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("film.bin"), noise(LEN, 5)).unwrap();
    // Listed first: streamed to B piece by piece, each written to its temp file in the folder as it comes.
    let st = a.add_folder_with(fa.path().to_path_buf(), true).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let link = a.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let to = fb.path().join("Shared");
    // No dial until the folder watches: the link names A's address, and B would fetch the file as it joins (under load,
    // all of it before its watcher ran).
    b.test_dials_left(Some(0));
    b.join_folder(&link, to.clone()).await.unwrap();
    // The folder's watcher runs before anything comes (its start's own scan, which catches up with what changed before
    // it watched, is over): every piece is written while it watches.
    let end = Instant::now() + Duration::from_secs(120);
    while !b.test_watching(&id) {
        assert!(Instant::now() < end, "the watcher did not start in 120 s");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!to.join("film.bin").exists(), "the file came before the folder watched");
    b.test_dials_left(None);
    b.add_address(&id, SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), a.port())).unwrap();

    let placed = to.join("film.bin");
    // Each new count of the bytes here, as the engine said it while the file came; and, should that say nothing, what
    // the test saw meanwhile: how often it looked and its longest gap (a test thread that did not run), and the sizes
    // of the download's temp files (bytes that came without the engine counting them).
    let mut here: Vec<u64> = Vec::new();
    let temps = [seedwell_sync::pull::stream_temp_path("film.bin"), seedwell_sync::pull::temp_path("film.bin")].map(|t| to.join(t));
    let (mut looks, mut gap, mut last, mut sizes) = (0u32, Duration::ZERO, Instant::now(), Vec::<(u64, u64)>::new());
    while !placed.exists() {
        assert!(Instant::now() < end, "not placed in 120 s: {here:?}");
        let now = b.test_here_of(&id, "film.bin");
        if now > 0 && here.last() != Some(&now) {
            here.push(now);
        }
        let size = temps.clone().map(|t| std::fs::metadata(t).map_or(0, |m| m.len()));
        if size != [0, 0] && sizes.last() != Some(&(size[0], size[1])) {
            sizes.push((size[0], size[1]));
        }
        (looks, gap, last) = (looks + 1, gap.max(last.elapsed()), Instant::now());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        here.len() >= 2 && here[0] < LEN as u64,
        "the file came in pieces while the watcher ran: {here:?} (looked {looks} times, longest gap {gap:?}; temp files (stream, chunks) seen at {sizes:?})"
    );
    // The scans the watcher started: of the placed file (a real change), or of everything. One of the download's temp
    // file, or of anything else, is a scan its own writes started. Looked at once the placing's own event has been
    // taken (its scan, or one of everything): the folder's loop takes the watcher's events after the pull that streams
    // the file, so a scan the temp file's writes started comes no later than that one.
    let mut scans = Vec::new();
    while !scans.iter().any(|s: &Option<String>| s.as_deref().is_none_or(|s| s == "film.bin")) {
        assert!(Instant::now() < end, "the watcher took no event of the placed file in 120 s: {scans:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
        scans = b.test_watch_scans(&id);
    }
    assert!(scans.iter().all(|s| s.as_deref().is_none_or(|s| s == "film.bin")), "the watcher started scans of {scans:?} while only the download wrote");
    shut(a, b).await;
}

/// The failure: every folder notes the scope of each scan its watcher's events start, for tests, and a running app
/// never lets go of them: a list that grows with every change a folder sees, as long as the app runs. Off (as in the
/// app), a change the watcher reports is scanned and nothing is noted; on, it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_notes_no_watcher_scan_unless_a_test_asks() {
    let temp = tempfile::tempdir().unwrap();
    let a = crate::chat::start_at(&temp.path().join("a"), "Alpha", |_| {}).await;
    let fa = tempfile::tempdir().unwrap();
    let st = a.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let files = || a.snapshot().folders.into_iter().find(|f| f.id == st.id).map_or(0, |f| f.files);
    let end = Instant::now() + Duration::from_secs(60);
    while !a.test_watching(&id) {
        assert!(Instant::now() < end, "the watcher did not start in 60 s");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    std::fs::write(fa.path().join("one.txt"), b"one").unwrap();
    while files() < 1 {
        assert!(Instant::now() < end, "one.txt not scanned in 60 s");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(a.test_watch_scans(&id), Vec::<Option<String>>::new(), "nothing noted");
    a.test_record_watch_scans(true);
    std::fs::write(fa.path().join("two.txt"), b"two").unwrap();
    while a.test_watch_scans(&id).is_empty() {
        assert!(Instant::now() < end, "two.txt's scan not noted in 60 s");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    a.shutdown().await;
}
