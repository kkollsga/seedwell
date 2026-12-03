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
/// stream). Each scan step is made slow here (as on a loaded runner, where a status sees the scan) and the folder's
/// state is looked at every few milliseconds while the file comes, until it is placed (the scan its placing starts is
/// a real one): it never says Scanning.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_downloads_own_writes_start_no_scan() {
    // Four pieces of 8 MiB over 4 MiB/s: three written after the first, two seconds apart.
    const LEN: usize = 32 << 20;
    let temp = tempfile::tempdir().unwrap();
    let a = crate::chat::start_at(&temp.path().join("a"), "Alpha", |_| {}).await;
    let b = crate::chat::start_at(&temp.path().join("b"), "Beta", |_| {}).await;
    b.test_limit_lan(true);
    b.set_settings(seedwell_sync_net::config::Settings { down_kib: 4096, ..b.settings() }).unwrap();
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("film.bin"), noise(LEN, 5)).unwrap();
    // Listed first: streamed to B piece by piece, each written to its temp file in the folder as it comes.
    let st = a.add_folder_with(fa.path().to_path_buf(), true).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let link = a.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let to = fb.path().join("Shared");
    b.join_folder(&link, to.clone()).await.unwrap();
    b.add_address(&id, SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), a.port())).unwrap();
    b.test_scan_hold(Duration::from_millis(300));

    let state = || b.snapshot().folders.into_iter().find(|f| f.id == st.id).map(|f| f.state);
    let streamed = to.join(seedwell_sync::pull::stream_temp_path("film.bin"));
    let placed = to.join("film.bin");
    let end = Instant::now() + Duration::from_secs(120);
    // From its first piece written here, once the folder's watcher runs (its start's own scan, which catches up with
    // what changed before it watched, is over).
    while !(std::fs::metadata(&streamed).is_ok_and(|m| m.len() > 0) && b.test_watching(&id) && state() != Some(FolderState::Scanning)) {
        assert!(Instant::now() < end, "no piece came, or the watcher did not start, in 120 s");
        assert!(!placed.exists(), "placed before its first piece was seen");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let start = Instant::now();
    // When each scan was first seen (seconds after the first piece).
    let mut scans: Vec<f64> = Vec::new();
    let mut was = false;
    loop {
        assert!(Instant::now() < end, "not placed in 120 s");
        let scanning = state() == Some(FolderState::Scanning);
        // (Looked at after the state: a scan seen while the file is not placed yet was not its placing's.)
        if placed.exists() {
            break;
        }
        if scanning && !was {
            scans.push(start.elapsed().as_secs_f64());
        }
        was = scanning;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let came = start.elapsed().as_secs_f64();
    assert!(came >= 2.0, "the rest came in {came:.1} s, too soon for the pieces after the first to be looked at");
    assert!(scans.is_empty(), "the folder said Scanning while only its download wrote (at these seconds after its first piece, {came:.1} s in all): {scans:?}");
    shut(a, b).await;
}
