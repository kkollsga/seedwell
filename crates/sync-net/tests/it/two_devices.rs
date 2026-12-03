//! Two or three services on loopback, each with its own state folder and synced folder (temp dirs only):
//! the whole stack, from the watcher to TLS and back.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use seedwell_sync_net::secrets::FileSecrets;
use seedwell_sync_net::status::FolderState;
use seedwell_sync_net::{Keep, Options, SyncHandle};
use seedwell_sync_proto::members::Role;
use seedwell_sync_proto::ids::FolderId;

struct Device {
    h: SyncHandle,
    _state: tempfile::TempDir,
}

async fn device(name: &str) -> Device {
    let state = tempfile::tempdir().unwrap();
    let secrets = Arc::new(FileSecrets::new(state.path().join("secrets")));
    let mut opts = Options::new(state.path().to_path_buf(), "Seedwell test".into(), secrets);
    opts.default_device_name = name.into();
    opts.bind = IpAddr::V4(Ipv4Addr::LOCALHOST);
    opts.lan_discovery = false;
    Device { h: SyncHandle::start(opts).await.unwrap(), _state: state }
}

fn addr(d: &Device) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), d.h.port())
}

/// Waits (polling) until `ok` holds, or fails after `secs`.
async fn until(secs: u64, what: &str, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for: {what}");
}

fn read(p: &Path) -> Option<Vec<u8>> {
    std::fs::read(p).ok()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_syncs_both_ways_over_tls() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("hello.txt"), b"hello from A").unwrap();

    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let dest = fb.path().join("Shared");
    b.h.join_folder(&key, dest.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();

    until(20, "B has A's file", || read(&dest.join("hello.txt")).as_deref() == Some(b"hello from A")).await;

    // A change on B comes back to A (found by B's watcher, announced over the session).
    std::fs::create_dir(dest.join("sub")).unwrap();
    std::fs::write(dest.join("sub/from-b.txt"), vec![7u8; 300_000]).unwrap();
    until(30, "A has B's file", || read(&fa.path().join("sub/from-b.txt")).map(|v| v.len()) == Some(300_000)).await;

    let snap = a.h.snapshot();
    assert_eq!(snap.devices.len(), 1, "one session");
    assert_eq!(snap.devices[0].name, "Beta");
    until(10, "both up to date", || {
        a.h.snapshot().folders[0].state == FolderState::UpToDate && b.h.snapshot().folders[0].state == FolderState::UpToDate
    })
    .await;
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// Fails if a session outlives the service that stopped while it was being set up: A stops while B's session is
/// still in its setup at A (A's answer made, the session not up), the setup goes on after A closed its sessions, and
/// both register it. B then counts A as connected for as long as B runs (CI: "B and C connected, A gone" timed out
/// in `ondemand::a_folder_kept_in_place_stores_each_file_once_in_its_placeholder`, A stopping amid reconnections).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_set_up_while_its_device_stops_never_comes_up() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    a.h.test_setup_wait(Duration::from_secs(3));
    b.h.join_folder(&key, fb.path().join("Shared")).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "B's session waits in its setup at A", || a.h.test_setups_waiting() > 0).await;
    a.h.shutdown().await;
    until(30, "the setup went on", || a.h.test_setups_waiting() == 0).await;
    // What follows the wait is a message each way: either both register the session, or A refuses it.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(a.h.snapshot().devices.is_empty(), "A stopped: it has no session");
    assert!(b.h.snapshot().devices.is_empty(), "B has no session with a stopped device");
    b.h.shutdown().await;
}

/// Fails if a device that turns every session down in its setup is dialed again at once, forever: B holds a link to
/// a folder A removed, each dial connects and A answers "no folders in common". B must wait between dials as after a
/// dial that did not connect (it dialed hundreds of times a second, and dozens of its sessions were in setup at once
/// at a device, which then crossed and refused each other).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_device_that_turns_every_session_down_is_dialed_with_a_backoff() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    a.h.remove_folder(&id).await.unwrap();
    b.h.join_folder(&key, fb.path().join("Shared")).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "B dialed A", || b.h.test_dials_made() > 0).await;
    // The waits are 1 s, then 2 s, then 5 s: three or four dials in the next 4 s, however slow the machine.
    tokio::time::sleep(Duration::from_secs(4)).await;
    let n = b.h.test_dials_made();
    assert!(n <= 6, "{n} dials in about 4 s");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wrong_key_gets_nothing() {
    let (a, b) = (device("Alpha").await, device("Mallory").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("secret.txt"), b"not for Mallory").unwrap();
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();

    // Mallory knows A's address and the folder id, but has another folder's key.
    let other = b.h.add_folder(fb.path().to_path_buf()).await.unwrap();
    let other_id: FolderId = other.id.parse().unwrap();
    b.h.add_address(&other_id, addr(&a)).unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(a.h.snapshot().devices.is_empty(), "no session without a shared folder");
    assert!(!fb.path().join("secret.txt").exists());
    let _ = id;
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_only_device_receives_and_its_changes_stay_local() {
    let (a, r) = (device("Alpha").await, device("Reader").await);
    let (fa, fr) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("doc.txt"), b"v1").unwrap();
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let ro = a.h.create_invite(&id, Role::ReadOnly, 1, 1).unwrap().link;
    let dest = fr.path().join("Docs");
    r.h.join_folder(&ro, dest.clone()).await.unwrap();
    r.h.add_address(&id, addr(&a)).unwrap();
    until(20, "R has the file", || read(&dest.join("doc.txt")).as_deref() == Some(b"v1")).await;
    assert!(r.h.create_invite(&id, Role::ReadOnly, 1, 1).is_err(), "a reader cannot share");

    std::fs::write(dest.join("doc.txt"), b"reader's edit").unwrap();
    std::fs::write(fa.path().join("other.txt"), b"later from A").unwrap();
    until(20, "R still receives", || read(&dest.join("other.txt")).is_some()).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(read(&fa.path().join("doc.txt")).as_deref(), Some(&b"v1"[..]), "A never takes the reader's edit");
    a.h.shutdown().await;
    r.h.shutdown().await;
}

/// Files in a folder's archive, below `.seedwell/Archive`.
fn archived(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.join(".seedwell/Archive")];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            } else {
                out.push(e.file_name().to_string_lossy().into_owned());
            }
        }
    }
    out
}

/// Both devices pull from each other at once. A pull holds its folder's core while it waits for the
/// other's answers; answering, and taking in the other's index, must not wait for that core, or each
/// waits for the other until requests time out (60 s).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_devices_pulling_from_each_other_at_once_do_not_wait_on_each_other() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let dest = fb.path().join("Shared");
    b.h.join_folder(&key, dest.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    std::fs::write(fa.path().join("ready"), b"1").unwrap();
    until(20, "B has the first file", || read(&dest.join("ready")).is_some()).await;

    // Big files on both while paused (distinct chunks: no local copy to reuse), then both go at once.
    for d in [&a, &b] {
        d.h.set_paused(&id, true).await.unwrap();
    }
    let big = |seed: u8| (0..48u32 << 20).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8 ^ seed).collect::<Vec<u8>>();
    std::fs::write(fa.path().join("from-a.bin"), big(1)).unwrap();
    std::fs::write(dest.join("from-b.bin"), big(2)).unwrap();
    let t = Instant::now();
    let (ra, rb) = tokio::join!(a.h.set_paused(&id, false), b.h.set_paused(&id, false));
    ra.unwrap();
    rb.unwrap();
    until(45, "both have both files", || {
        let len = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        len(&fa.path().join("from-b.bin")) == 48 << 20 && len(&dest.join("from-a.bin")) == 48 << 20
    })
    .await;
    assert!(t.elapsed() < Duration::from_secs(30), "took {:?}: the pulls waited on each other", t.elapsed());
    assert_eq!(read(&fa.path().join("from-b.bin")), Some(big(2)));
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_edits_make_one_conflict_copy_that_either_device_resolves() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("plan.txt"), b"v1").unwrap();
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let dest = fb.path().join("Shared");
    b.h.join_folder(&key, dest.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(20, "B has the file", || read(&dest.join("plan.txt")).as_deref() == Some(b"v1")).await;

    // Both edit while B is paused; B's edit is newer (its mtime, set here rather than waited for), so A's becomes the
    // conflict copy. B may not be admitted as a writer yet when it scans its edit (the owner's grant arrives on its own
    // schedule): the edit is B's own version all the same.
    b.h.set_paused(&id, true).await.unwrap();
    let edit = |p: &Path, body: &[u8], age: Duration| {
        std::fs::write(p, body).unwrap();
        std::fs::File::options().write(true).open(p).unwrap().set_modified(std::time::SystemTime::now() - age).unwrap();
    };
    edit(&fa.path().join("plan.txt"), b"from A", Duration::from_secs(60));
    edit(&dest.join("plan.txt"), b"from B", Duration::ZERO);
    b.h.set_paused(&id, false).await.unwrap();

    let copy_on = |root: &Path| -> Option<String> {
        std::fs::read_dir(root).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).find(|n| n.contains("(conflict, Alpha, "))
    };
    until(30, "one copy on both", || {
        copy_on(fa.path()).is_some_and(|c| read(&fa.path().join(&c)).as_deref() == Some(b"from A"))
            && copy_on(&dest) == copy_on(fa.path())
            && read(&fa.path().join("plan.txt")).as_deref() == Some(b"from B")
            && read(&dest.join("plan.txt")).as_deref() == Some(b"from B")
    })
    .await;
    let copy = copy_on(fa.path()).unwrap();
    for d in [&a, &b] {
        assert_eq!(d.h.conflicts(&id).await.unwrap(), vec![(copy.clone(), "plan.txt".to_string())]);
    }

    // B keeps A's version: it replaces the file everywhere, and B's own version is in B's archive.
    b.h.resolve_conflict(&id, &copy, Keep::Copy).await.unwrap();
    until(30, "A's version kept on both", || {
        [fa.path(), dest.as_path()].iter().all(|r| read(&r.join("plan.txt")).as_deref() == Some(b"from A") && copy_on(r).is_none())
    })
    .await;
    assert!(archived(&dest).iter().any(|n| n.starts_with("plan~")), "{:?}", archived(&dest));
    until(10, "no conflicts listed", || a.h.snapshot().folders[0].conflicts == 0 && b.h.snapshot().folders[0].conflicts == 0).await;
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keeping_both_gives_the_copy_a_plain_name_and_keeping_the_original_archives_the_copy() {
    let a = device("Alpha").await;
    let fa = tempfile::tempdir().unwrap();
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    for (name, body) in [
        ("notes.txt", "mine"),
        ("notes (conflict, Beta, 2026-10-25 14.32).txt", "theirs"),
        ("todo", "mine"),
        ("todo (conflict, Beta, 2026-10-25 14.32)", "theirs"),
        ("todo (Beta, 2026-10-25 14.32)", "in the way"),
    ] {
        std::fs::write(fa.path().join(name), body).unwrap();
    }
    a.h.resolve_conflict(&id, "notes (conflict, Beta, 2026-10-25 14.32).txt", Keep::Both).await.unwrap();
    assert_eq!(read(&fa.path().join("notes (Beta, 2026-10-25 14.32).txt")).as_deref(), Some(&b"theirs"[..]));
    assert_eq!(read(&fa.path().join("notes.txt")).as_deref(), Some(&b"mine"[..]));
    a.h.resolve_conflict(&id, "todo (conflict, Beta, 2026-10-25 14.32)", Keep::Both).await.unwrap();
    assert_eq!(read(&fa.path().join("todo (Beta, 2026-10-25 14.32) 2")).as_deref(), Some(&b"theirs"[..]));

    std::fs::write(fa.path().join("plan (conflict, Beta, 2026-10-25 14.32).md"), "theirs").unwrap();
    a.h.resolve_conflict(&id, "plan (conflict, Beta, 2026-10-25 14.32).md", Keep::Original).await.unwrap();
    assert!(!fa.path().join("plan (conflict, Beta, 2026-10-25 14.32).md").exists());
    assert!(archived(fa.path()).iter().any(|n| n.starts_with("plan (conflict, Beta, 2026-10-25 14.32)~")));

    // Not a conflict copy, or not in the folder: refused.
    assert!(a.h.resolve_conflict(&id, "notes.txt", Keep::Copy).await.is_err());
    assert!(a.h.resolve_conflict(&id, "../x (conflict, B, 2026-10-25 14.32)", Keep::Copy).await.is_err());
    a.h.shutdown().await;
}

/// 2000 small files over loopback (SPEC §7G.2: one full flush per commit batch, not per file). Prints how long the
/// pull took; `SEEDWELL_PULL_FILES` changes the count.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_thousand_small_files_pull_without_a_full_flush_each() {
    let n: usize = std::env::var("SEEDWELL_PULL_FILES").ok().and_then(|v| v.parse().ok()).unwrap_or(2000);
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for i in 0..n {
        let dir = fa.path().join(format!("d{}", i % 10));
        std::fs::create_dir_all(&dir).unwrap();
        let body: Vec<u8> = (0..1024).map(|j| ((i * 31 + j) % 251) as u8).collect();
        std::fs::write(dir.join(format!("f{i:05}.txt")), body).unwrap();
    }
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    until(60, "A has scanned", || a.h.snapshot().folders.iter().any(|f| f.files as usize >= n)).await;
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let dest = fb.path().join("Shared");
    b.h.join_folder(&key, dest.clone()).await.unwrap();
    let started = Instant::now();
    b.h.add_address(&id, addr(&a)).unwrap();
    let last = dest.join(format!("d{}", (n - 1) % 10)).join(format!("f{:05}.txt", n - 1));
    until(300, "B has every file", || {
        b.h.snapshot().folders.iter().any(|f| f.state == FolderState::UpToDate && f.files as usize >= n) && last.exists()
    })
    .await;
    let took = started.elapsed();
    eprintln!("pulled {n} files of 1 KB in {:.1} s ({:.1} ms a file)", took.as_secs_f64(), took.as_secs_f64() * 1000.0 / n as f64);
    for i in (0..n).step_by(97) {
        let p = dest.join(format!("d{}", i % 10)).join(format!("f{i:05}.txt"));
        assert_eq!(read(&p).map(|b| b.len()), Some(1024), "{}", p.display());
    }
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: the counts the app shows for a folder (its files, what is still needed) move only when a pull settles,
/// and a pull whose rounds keep placing files as their downloads finish runs for as long as they keep coming, so a
/// long pull shows no progress until its end (100 000 files: many minutes at 0). Each round that placed something moves
/// them. Asked as the app asks (a snapshot every few tens of milliseconds) while one pull places files round after round
/// (each download held a moment at its end, each round a moment before it places, as on a slow disk), the count takes
/// several values between none and all. (Files too big to share a batch of downloads, so they end one by one.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_folders_counts_move_while_a_pull_places_files_not_only_at_its_end() {
    let n = 8usize;
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let each = seedwell_sync::lazy::BATCH_BYTES / 2 + (1 << 20);
    for i in 0..n {
        // Bytes of its own throughout (none found in another file instead of fetched).
        let mut x = (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let body: Vec<u8> = (0..each)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        std::fs::write(fa.path().join(format!("f{i:03}.bin")), body).unwrap();
    }
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    until(60, "A has scanned", || a.h.snapshot().folders.iter().any(|f| f.files as usize >= n)).await;
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let dest = fb.path().join("Shared");
    b.h.join_folder(&key, dest.clone()).await.unwrap();
    // Downloads end one after another; a round that places one waits first, so the next has more to place and the
    // pull goes on, round after round, while they come.
    b.h.test_job_hold(Duration::from_millis(20));
    b.h.test_place_wait(Duration::from_millis(50));
    b.h.add_address(&id, addr(&a)).unwrap();
    let mut seen = std::collections::BTreeSet::new();
    let end = Instant::now() + Duration::from_secs(120);
    loop {
        let f = b.h.snapshot().folders.into_iter().next().unwrap();
        if f.files as usize >= n && f.need_files == 0 {
            break;
        }
        if f.files > 0 {
            seen.insert(f.files);
            assert!(f.files as usize + f.need_files as usize <= n + 1, "{} here and {} still needed of {n}", f.files, f.need_files);
        }
        assert!(Instant::now() < end, "B never had every file: {f:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(seen.len() >= 3, "the files count moved only {} times on the way to {n}: {seen:?}", seen.len());
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// Bytes of their own throughout (none found in another file instead of fetched).
fn own_bytes(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// The failure: a `.seedwellignore` changes on another device while this one's lane of downloads is busy (a film, many
/// files queued behind it), and its job waits its turn at the back of the lane; meanwhile every round ends at the ignore
/// file (it goes first, and nothing is placed while it comes), so nothing is placed, and no new need is noted, until the
/// lane reaches it: hours behind a big folder. Its job runs at once, alone, so it arrives while the lane is still busy,
/// and the files behind it are placed after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ignore_file_that_changes_while_the_lane_is_busy_does_not_wait_behind_it() {
    let n = 4usize;
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let each = (seedwell_sync::lazy::BATCH_BYTES / 2 + (1 << 20)) as usize;
    for i in 0..n {
        std::fs::write(fa.path().join(format!("film{i}.bin")), own_bytes(each, i as u64 + 1)).unwrap();
    }
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    until(60, "A has scanned", || a.h.snapshot().folders.iter().any(|f| f.files as usize >= n)).await;
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let dest = fb.path().join("Shared");
    b.h.join_folder(&key, dest.clone()).await.unwrap();
    // Each film its own batch, each batch's end held 3 s: the lane is busy for 12 s and more.
    b.h.test_job_hold(Duration::from_secs(3));
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "B knows the films", || b.h.snapshot().folders.iter().any(|f| f.need_files as usize >= n)).await;
    std::fs::write(fa.path().join(".seedwellignore"), "*.log\n").unwrap();
    let films = |d: &std::path::Path| (0..n).filter(|i| read(&d.join(format!("film{i}.bin"))).is_some_and(|b| b.len() == each)).count();
    let end = Instant::now() + Duration::from_secs(60);
    let at = loop {
        if read(&dest.join(".seedwellignore")).as_deref() == Some(b"*.log\n") {
            break films(&dest);
        }
        assert!(Instant::now() < end, "the ignore file never came");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(at < n, "the ignore file came only after the lane had brought every film ({at} of {n}): it waited behind them");
    until(60, "B has every film after it", || films(&dest) == n).await;
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// Joining into a folder that has files already (left from an earlier join, say): nothing of it is lost. A file the
/// folder has too, with other contents, ends as both versions; a file only it has is shared; the same file stays one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn joining_into_a_folder_with_files_keeps_them_and_both_versions_of_a_difference() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("plan.txt"), b"the folder's").unwrap();
    std::fs::write(fa.path().join("same.txt"), b"same").unwrap();
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let dest = fb.path().join("Team");
    std::fs::create_dir(&dest).unwrap();
    std::fs::write(dest.join("plan.txt"), b"left here").unwrap();
    std::fs::write(dest.join("same.txt"), b"same").unwrap();
    std::fs::write(dest.join("only-here.txt"), b"mine").unwrap();
    b.h.join_folder(&key, dest.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();

    let names = |root: &Path| -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with('.'))
            .collect();
        v.sort();
        v
    };
    let contents = |root: &Path| -> Vec<Vec<u8>> {
        let mut v: Vec<Vec<u8>> = names(root).iter().filter(|n| n.starts_with("plan")).filter_map(|n| read(&root.join(n))).collect();
        v.sort();
        v
    };
    let done = || {
        read(&fa.path().join("only-here.txt")).as_deref() == Some(b"mine")
            && contents(fa.path()) == vec![b"left here".to_vec(), b"the folder's".to_vec()]
            && names(fa.path()) == names(&dest)
            && contents(&dest) == contents(fa.path())
    };
    // On a loaded machine this can take a while (two scans, a conflict, its copy going back): wait longer, and say
    // what each side has if it never gets there.
    let end = Instant::now() + Duration::from_secs(60);
    while !done() && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let text = |root: &Path| names(root).iter().map(|n| format!("{n}={:?}", read(&root.join(n)).map(|b| String::from_utf8_lossy(&b).into_owned()))).collect::<Vec<_>>();
    assert!(
        done(),
        "both versions of plan.txt and the file only B had, on both\nA: {:?}\nB: {:?}\nA state: {:?}\nB state: {:?}",
        text(fa.path()),
        text(&dest),
        a.h.snapshot().folders.first().map(|f| (f.state.clone(), f.need_files, f.conflicts, f.issues.clone())),
        b.h.snapshot().folders.first().map(|f| (f.state.clone(), f.need_files, f.conflicts, f.issues.clone())),
    );
    assert_eq!(names(&dest).len(), 4, "plan.txt, its conflict copy, same.txt (the same on both: no copy), only-here.txt: {:?}", names(&dest));
    assert_eq!(read(&dest.join("same.txt")).as_deref(), Some(&b"same"[..]));
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// A link at `link` to the folder `target`: a symlink, or on Windows a directory junction, which needs
/// no privilege and is read as a link like a symlink.
fn make_dir_link(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let ok = std::process::Command::new("cmd").arg("/C").arg("mklink").arg("/J").arg(link).arg(target).output().unwrap();
        assert!(ok.status.success(), "mklink /J: {ok:?}");
    }
}

/// A link from another device that this system may not make (Windows without Developer Mode) is an
/// issue on its path; the rest of the folder syncs and the folder settles up to date instead of trying
/// it again. Where links can be made, it simply arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_this_system_cannot_make_is_an_issue_and_the_folder_still_settles() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::create_dir(fa.path().join("sub")).unwrap();
    std::fs::write(fa.path().join("sub/a.txt"), b"next to the link").unwrap();
    make_dir_link(&fa.path().join("sub"), &fa.path().join("link"));

    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let dest = fb.path().join("Shared");
    b.h.join_folder(&key, dest.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(20, "B has the file", || read(&dest.join("sub/a.txt")).as_deref() == Some(b"next to the link")).await;

    let probe = fb.path().join("probe");
    let links = match seedwell_platform::fs::symlink("Shared", &probe) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
            assert_eq!(e.to_string(), seedwell_platform::fs::SYMLINK_UNSUPPORTED);
            false
        }
        Err(e) => panic!("probe link: {e}"),
    };
    if links {
        until(20, "B has the link", || std::fs::symlink_metadata(dest.join("link")).is_ok_and(|m| m.file_type().is_symlink())).await;
    } else {
        eprintln!("this system may not make symbolic links: checking that the link is skipped");
        until(20, "B is up to date with the link as an issue", || {
            let f = &b.h.snapshot().folders[0];
            f.state == FolderState::UpToDate
                && f.issues.iter().any(|(p, why)| p == "link" && why == seedwell_platform::fs::SYMLINK_UNSUPPORTED)
        })
        .await;
        assert!(std::fs::symlink_metadata(dest.join("link")).is_err(), "nothing is made at the link's path");
        // Not tried again on the retry timer (its first step is 10 s): the folder never goes back to
        // waiting for it (a routine scan in between is fine), and settles with the issue kept.
        let t0 = std::time::Instant::now();
        while t0.elapsed() < Duration::from_secs(12) {
            assert_ne!(b.h.snapshot().folders[0].state, FolderState::WaitingForDevices, "the link is waited for again");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        until(10, "settled with the link as an issue", || b.h.snapshot().folders[0].state == FolderState::UpToDate).await;
        let f = &b.h.snapshot().folders[0];
        assert_eq!(f.issues.iter().filter(|(p, _)| p == "link").count(), 1, "{:?}", f.issues);
    }
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// An issue from a pull goes away once its file arrives, without the folder restarting: here the file's
/// folder cannot be written at first.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_issue_goes_away_once_its_file_arrives() {
    use std::os::unix::fs::PermissionsExt;
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::create_dir(fa.path().join("sub")).unwrap();
    std::fs::write(fa.path().join("sub/a.txt"), b"late").unwrap();
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let dest = fb.path().join("Shared");
    let sub = dest.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o555)).unwrap();
    b.h.join_folder(&key, dest.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    let issue = |b: &Device| b.h.snapshot().folders[0].issues.iter().any(|(p, _)| p == "sub/a.txt");
    until(20, "an issue on sub/a.txt", || issue(&b)).await;
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
    until(40, "the file, and its issue gone", || read(&dest.join("sub/a.txt")).as_deref() == Some(b"late") && !issue(&b)).await;
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// Changes below the top level travel by the watcher, not only by the hourly full scan: a deleted
/// folder two levels down and a new file in another one reach the other device within seconds (on
/// Windows the watcher's paths carry "\", which once made them miss the index's "a/b" paths).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nested_deletes_and_creates_travel_by_the_watcher() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for p in ["d/e/f.txt", "d/g/h.txt"] {
        let p = fa.path().join(p);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"nested").unwrap();
    }
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let dest = fb.path().join("Shared");
    b.h.join_folder(&key, dest.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "B has both nested files", || read(&dest.join("d/e/f.txt")).is_some() && read(&dest.join("d/g/h.txt")).is_some()).await;
    until(20, "both up to date", || {
        a.h.snapshot().folders[0].state == FolderState::UpToDate && b.h.snapshot().folders[0].state == FolderState::UpToDate
    })
    .await;

    std::fs::remove_dir_all(fa.path().join("d/e")).unwrap();
    std::fs::write(fa.path().join("d/g/new.txt"), b"new").unwrap();
    // Well under the full scan (an hour): the watcher (or the poller, every 10 s) brings both.
    until(40, "B has the new nested file", || read(&dest.join("d/g/new.txt")).as_deref() == Some(b"new")).await;
    until(40, "the nested folder is gone at B", || !dest.join("d/e").exists()).await;
    assert_eq!(read(&dest.join("d/g/h.txt")).as_deref(), Some(&b"nested"[..]));
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// A burst the folder watcher cannot keep up with (on Windows its reads held back until the system's
/// buffer overflows) becomes a full rescan, and the other device still ends up with every file. The system's buffer
/// is as large as the backend's read (64 KiB) and each file of the burst takes about 256 bytes of it (added, then
/// modified, ~60-character names in UTF-16): 1000 files overflow it about four times over, which the test checks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_burst_that_overflows_the_watcher_still_syncs_every_file() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let dest = fb.path().join("Shared");
    b.h.join_folder(&key, dest.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(20, "both up to date", || {
        a.h.snapshot().folders.first().is_some_and(|f| f.state == FolderState::UpToDate)
            && b.h.snapshot().folders.first().is_some_and(|f| f.state == FolderState::UpToDate)
    })
    .await;

    // The folder first, synced, so nothing but the overflow's rescan can bring what comes next.
    std::fs::create_dir(fa.path().join("burst")).unwrap();
    until(30, "B has the folder", || dest.join("burst").is_dir()).await;
    let n = 1000;
    let overflows = seedwell_fswatch::debug::overflows();
    seedwell_fswatch::debug::hold_reads(true);
    for i in 0..n {
        std::fs::write(fa.path().join("burst").join(format!("file-{i:05}-with-a-name-long-enough-to-fill-the-buffer.txt")), i.to_string()).unwrap();
    }
    seedwell_fswatch::debug::hold_reads(false);
    // (The puller's temp files count for nothing: one of them beside 999 files is not the 1000th.)
    let files = |d: std::fs::ReadDir| d.flatten().filter(|e| !e.file_name().to_string_lossy().starts_with(".seedwell.")).count();
    until(180, "B has every file of the burst", || std::fs::read_dir(dest.join("burst")).is_ok_and(|d| files(d) == n)).await;
    assert_eq!(read(&dest.join("burst").join("file-00999-with-a-name-long-enough-to-fill-the-buffer.txt")).as_deref(), Some(&b"999"[..]));
    if cfg!(windows) {
        assert!(seedwell_fswatch::debug::overflows() > overflows, "the burst overflowed the system's buffer");
    }
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// Moving a folder on one device while the other is connected: the folder stops (its index closes, though the session
/// to the other device stays), starts again at its new place, and both keep syncing, changes made meanwhile included.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_moved_while_the_other_device_is_connected_keeps_syncing() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("first.txt"), b"first").unwrap();
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let dest = fb.path().join("Shared");
    b.h.join_folder(&key, dest.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(20, "B has A's file", || read(&dest.join("first.txt")).is_some()).await;

    let moved = fb.path().join("Moved");
    b.h.move_folder(&id, moved.clone()).await.unwrap();
    assert!(read(&moved.join("first.txt")).is_some() && !dest.exists());
    std::fs::write(fa.path().join("after.txt"), b"made on A after the move").unwrap();
    until(30, "A's new file reaches the moved folder", || read(&moved.join("after.txt")).is_some()).await;
    std::fs::write(moved.join("from-b.txt"), b"made on B after the move").unwrap();
    until(30, "B's new file reaches A", || read(&fa.path().join("from-b.txt")).is_some()).await;
    assert_eq!(a.h.snapshot().devices.len(), 1, "one session all along");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: a device in the middle of a peer's full send (its first sync of a big folder) holds on to the folder
/// until that session ends, waiting for the send's end, which never comes once the folder is moved, removed or switched
/// (its later frames are dropped): the move answers "still busy", a removal leaves the index open. As the user does it:
/// the folder moved on B while A's list is half in (A waits before each batch), and the move goes through; the moved
/// folder gets all of A's files after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_moved_in_the_middle_of_a_full_send_moves() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    // More than one batch of the list (`MAX_INDEX_ENTRIES`).
    let n = seedwell_sync_proto::msg::MAX_INDEX_ENTRIES + 200;
    std::fs::create_dir_all(fa.path().join("d")).unwrap();
    for i in 0..n {
        std::fs::write(fa.path().join(format!("d/f{i:05}.txt")), format!("file {i}")).unwrap();
    }
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    until(60, "A has scanned", || a.h.snapshot().folders.iter().any(|f| f.files as usize >= n)).await;
    // A sends the first batch and holds the rest until the test lets them go: the send is in progress (its end not sent)
    // for as long as the move takes, whatever the machine's speed.
    a.h.test_announce_hold(&id, true);
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let dest = fb.path().join("Shared");
    b.h.join_folder(&key, dest.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    let knows = |h: &SyncHandle| h.snapshot().folders.into_iter().find(|f| f.id == id.to_string()).map_or(0, |f| f.files + f.need_files);
    until(30, "B has the first batch of the list", || knows(&b.h) > 0).await;
    assert!((knows(&b.h) as usize) < n, "the list half in");
    let moved = fb.path().join("Moved");
    b.h.move_folder(&id, moved.clone()).await.expect("the move goes through in the middle of the list");
    a.h.test_announce_hold(&id, false);
    until(120, "the moved folder gets all of A's files", || files_below(&moved) == n).await;
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// Files below `root`, `.seedwell` left out.
fn files_below(root: &Path) -> usize {
    let mut n = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            if e.file_name() == ".seedwell" {
                continue;
            }
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(e.path());
            } else {
                n += 1;
            }
        }
    }
    n
}

/// A big folder's first scan goes in steps, each committed and announced: the other device sees the list grow and
/// fetches files while this one still hashes the rest (it does not wait for the whole scan).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sibling_receives_files_while_the_first_scan_still_runs() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for d in 0..15 {
        let dir = fa.path().join(format!("d{d:02}"));
        std::fs::create_dir(&dir).unwrap();
        for i in 0..100 {
            std::fs::write(dir.join(format!("f{i:02}.txt")), format!("{d} {i}")).unwrap();
        }
    }
    // A long first scan: a pause of two seconds after each step (at most a thousand changes each).
    a.h.test_scan_step_wait(Duration::from_secs(2));
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let dest = fb.path().join("Shared");
    b.h.join_folder(&key, dest.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();

    let scanning = || a.h.snapshot().folders.iter().any(|f| f.state == FolderState::Scanning);
    let mut seen = None;
    until(60, "B has some of A's files while A still scans", || {
        let (n, still) = (files_below(&dest), scanning());
        if n > 0 && still {
            seen = Some(n);
        }
        seen.is_some() || (!still && n == 1500)
    })
    .await;
    let seen = seen.expect("files arrived only after A's whole first scan");
    assert!(seen < 1500, "{seen}");
    // A's own count grows as its scan goes too.
    let mid = a.h.snapshot().folders[0].files;
    assert!(mid > 0, "A counts what it scanned so far");

    a.h.test_scan_step_wait(Duration::ZERO);
    until(180, "B has all of A's files", || files_below(&dest) == 1500).await;
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// A pull holds its folder's core while it waits for a device's answers, and applying that device's index waits for
/// the core. When the index frames pile up behind it, the session stops reading, and the answers (behind those frames
/// on the connection) cannot arrive: the requests to that device are given up at once and asked again once the frames
/// are in. They are not waited for a minute each while the folder stands still (CI on Windows, 0.1.16, where a slow
/// disk made a round long: three minutes).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_never_waits_for_answers_held_up_behind_the_index_it_holds_up() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("first.txt"), b"first").unwrap();
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let dest = fb.path().join("Shared");
    b.h.join_folder(&key, dest.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(20, "B has A's first file", || read(&dest.join("first.txt")).is_some()).await;

    // B's next pull waits three seconds before it asks, its core held (a long round). Meanwhile A changes the folder a
    // dozen times, each change announced in a frame of its own: more than B takes in while its core is held.
    b.h.test_fetch_wait(Duration::from_secs(3));
    std::fs::write(fa.path().join("x00.txt"), "0").unwrap();
    a.h.rescan(&id).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    for i in 1..=12 {
        std::fs::write(fa.path().join(format!("x{i:02}.txt")), format!("{i}")).unwrap();
        a.h.rescan(&id).unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    b.h.test_fetch_wait(Duration::ZERO);
    // Well within the minute a request waits for its answer at most: nothing waited for one that could not come.
    until(30, "B has all of A's files", || (0..=12).all(|i| dest.join(format!("x{i:02}.txt")).exists())).await;
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// Two devices with 20 files (`d0/f0` … in four directories of five); A then deletes three of the directories (15 files,
/// 75 %) and scans: the deletes are held. Returns the devices, the folder, A's and B's places and their temp dirs.
async fn mass_deleted() -> (Device, Device, FolderId, std::path::PathBuf, std::path::PathBuf, [tempfile::TempDir; 2]) {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for i in 0..20 {
        std::fs::create_dir_all(fa.path().join(format!("d{}", i / 5))).unwrap();
        std::fs::write(fa.path().join(format!("d{}/f{i}", i / 5)), format!("file {i}")).unwrap();
    }
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let dest = fb.path().join("Shared");
    b.h.join_folder(&key, dest.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "B has A's 20 files", || (0..20).all(|i| dest.join(format!("d{}/f{i}", i / 5)).exists())).await;
    until(20, "both up to date", || {
        a.h.snapshot().folders[0].state == FolderState::UpToDate && b.h.snapshot().folders[0].state == FolderState::UpToDate
    })
    .await;
    for d in 0..3 {
        std::fs::remove_dir_all(fa.path().join(format!("d{d}"))).unwrap();
    }
    // (A scan now, not after the watcher's ten seconds of holding removes back.)
    a.h.rescan(&id).unwrap();
    until(20, "A holds the deletes", || {
        let f = &a.h.snapshot().folders[0];
        f.deletes_held == Some(seedwell_sync_net::status::DeletesHeld { files: 15, of: 20 }) && f.state == FolderState::DeletesHeld
    })
    .await;
    let pa = fa.path().to_path_buf();
    (a, b, id, pa, dest, [fa, fb])
}

/// While A waits for its user, B must keep all 15 files (nothing announced), A must not get them back (with
/// `edit_held`, B's edit of one of them comes to nothing on A), and the rest syncs both ways.
async fn while_held(a: &Device, pa: &Path, dest: &Path, edit_held: bool) {
    if edit_held {
        std::fs::write(dest.join("d0/f0"), b"B's edit").unwrap();
    }
    std::fs::write(dest.join("from-b.txt"), b"from B").unwrap();
    std::fs::write(pa.join("from-a.txt"), b"from A").unwrap();
    until(30, "the other changes cross", || read(&pa.join("from-b.txt")).is_some() && read(&dest.join("from-a.txt")).is_some()).await;
    // B's edit has reached A by now (it went out before from-b.txt): A did not take it.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!pa.join("d0").join("f0").exists(), "a held delete came back");
    assert!((0..15).all(|i| dest.join(format!("d{}/f{i}", i / 5)).exists()), "B lost a file A only deleted");
    assert_eq!(a.h.snapshot().folders[0].state, FolderState::DeletesHeld);
}

/// The failure: Delete Everywhere leaving the files on the other device, or a delete that reached it before the
/// answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn held_deletes_delete_everywhere_reaches_the_other_device() {
    let (a, b, id, pa, dest, _dirs) = mass_deleted().await;
    while_held(&a, &pa, &dest, false).await;
    assert_eq!(a.h.confirm_deletes(&id).await.unwrap(), 15);
    until(30, "B's copies of the deleted files are gone", || (0..15).all(|i| !dest.join(format!("d{}/f{i}", i / 5)).exists())).await;
    assert!((15..20).all(|i| dest.join(format!("d3/f{i}")).exists()), "only what A deleted");
    until(20, "both up to date, nothing held", || {
        let (fa, fb) = (&a.h.snapshot().folders[0], &b.h.snapshot().folders[0]);
        fa.deletes_held.is_none() && fa.state == FolderState::UpToDate && fb.state == FolderState::UpToDate
    })
    .await;
    assert!(a.h.confirm_deletes(&id).await.is_err(), "nothing left to answer");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: Restore Files deleting anything on the other device, or leaving the files away here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn held_deletes_restore_files_brings_them_back() {
    let (a, b, id, pa, dest, _dirs) = mass_deleted().await;
    while_held(&a, &pa, &dest, true).await;
    assert_eq!(a.h.restore_deleted(&id).await.unwrap(), seedwell_sync_net::status::Restored { fetching: 15, only_here: 0 });
    until(30, "A has every file again, B's edit included", || {
        read(&pa.join("d0/f0")).as_deref() == Some(b"B's edit") && (1..15).all(|i| read(&pa.join(format!("d{}/f{i}", i / 5))) == Some(format!("file {i}").into_bytes()))
    })
    .await;
    until(20, "both up to date", || {
        let (fa, fb) = (&a.h.snapshot().folders[0], &b.h.snapshot().folders[0]);
        fa.deletes_held.is_none() && fa.state == FolderState::UpToDate && fb.state == FolderState::UpToDate
    })
    .await;
    assert!((0..20).all(|i| dest.join(format!("d{}/f{i}", i / 5)).exists()), "nothing deleted on B");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: Stop Syncing a folder whose deletes are held sending them on its way out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn held_deletes_stop_syncing_leaves_the_other_device_its_files() {
    let (a, b, id, pa, dest, _dirs) = mass_deleted().await;
    a.h.remove_folder(&id).await.unwrap();
    std::fs::write(dest.join("after.txt"), b"B goes on").unwrap();
    b.h.rescan(&id).unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!((0..20).all(|i| dest.join(format!("d{}/f{i}", i / 5)).exists()), "B keeps every file");
    assert!(!pa.join("after.txt").exists(), "A syncs it no more");
    assert!(a.h.snapshot().folders.is_empty());
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: a hold that other devices' deletes released (B deleted the same files and chose Delete Everywhere)
/// still showing here, the folder stuck in DeletesHeld and every answer refused with "no deletes are held": the
/// folder's status was only written when it decided over its own deletes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn held_deletes_another_device_also_made_end_the_hold_here() {
    let (a, b, id, _pa, dest, _dirs) = mass_deleted().await;
    for d in 0..3 {
        std::fs::remove_dir_all(dest.join(format!("d{d}"))).unwrap();
    }
    b.h.rescan(&id).unwrap();
    until(20, "B holds the same deletes", || b.h.snapshot().folders[0].deletes_held.is_some()).await;
    assert_eq!(b.h.confirm_deletes(&id).await.unwrap(), 15);
    until(30, "A takes B's deletes and holds nothing", || {
        let f = &a.h.snapshot().folders[0];
        f.deletes_held.is_none() && f.state != FolderState::DeletesHeld
    })
    .await;
    assert!(a.h.confirm_deletes(&id).await.is_err(), "nothing left to answer");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: the ignore file's job, which runs out of the lanes, counts its local part as the builds' lane getting
/// further, so a fetch waiting in that lane counts it as its own progress (a stall covered by a job beside it). The
/// ignore file comes and counts nothing; a file the lane builds counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_builds_lane_counts_its_local_parts() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join(".seedwellignore"), "*.log\n").unwrap();
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let key = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let dest = fb.path().join("Shared");
    b.h.join_folder(&key, dest.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "B has the ignore file", || read(&dest.join(".seedwellignore")).as_deref() == Some(b"*.log\n")).await;
    assert_eq!(b.h.test_local_steps(&id), 0, "the ignore file's job counted as the lane's");
    std::fs::write(fa.path().join("a.txt"), b"built in the lane").unwrap();
    let _ = a.h.rescan(&id);
    until(30, "B has a.txt", || read(&dest.join("a.txt")).is_some()).await;
    assert!(b.h.test_local_steps(&id) >= 1, "a build of the lane is counted");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: a paused folder's loop keeps the deadlines it had (the watcher's events held for a moment of quiet, a
/// retry, the hourly scan) and acts on none of them while paused, so once one has passed it wakes at once, again and
/// again, for as long as the folder stays paused: a core busy for nothing. Paused, it wakes only when something
/// happens; resumed, it finds what changed meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_folder_does_not_wake_again_and_again_and_finds_its_changes_when_resumed() {
    let a = device("Alpha").await;
    let fa = tempfile::tempdir().unwrap();
    std::fs::write(fa.path().join("first.txt"), b"one").unwrap();
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    until(30, "the watcher runs", || a.h.test_watching(&id)).await;
    a.h.set_paused(&id, true).await.unwrap();
    // Changes the watcher reports while it is paused: held for 2 s of quiet, a deadline that then passes.
    let before = a.h.test_loop_turns(&id);
    for i in 0..5 {
        std::fs::write(fa.path().join(format!("paused-{i}.txt")), b"two").unwrap();
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
    let turns = a.h.test_loop_turns(&id) - before;
    // (A few for the events themselves; a loop that wakes at once makes millions in these 5 s.)
    assert!(turns < 200, "{turns} wakes while paused");
    a.h.set_paused(&id, false).await.unwrap();
    until(30, "the changes made while paused are scanned", || {
        a.h.snapshot().folders.first().is_some_and(|f| f.files >= 6 && f.state == FolderState::UpToDate)
    })
    .await;
    a.h.shutdown().await;
}

/// The failure: a folder waits for a file (its retry timer runs, first step 10 s), and its folder goes missing (a drive
/// unplugged). When the retry comes due, the pull returns at once (nothing runs while the folder is missing) and leaves
/// the retry as it was, already past: the loop wakes and pulls again at once, over and over, until the folder is back
/// (perhaps not before the hourly scan). The retry is backed off instead, as a stuck pull's is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_missing_folder_whose_retry_comes_due_does_not_pull_again_and_again() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("a.txt"), vec![5u8; 10_000]).unwrap();
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    // B learns of the file and asks for it, and A takes its time: B's pull waits, and its retry timer runs.
    a.h.test_serve_wait(Duration::from_secs(60));
    let dest = fb.path().join("Shared");
    b.h.join_folder(&a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link, dest.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "B needs the file", || b.h.snapshot().folders.first().is_some_and(|f| f.need_files >= 1)).await;
    // Its folder goes missing (its marker gone, as on a drive that is not there).
    std::fs::remove_dir_all(dest.join(".seedwell")).unwrap();
    b.h.rescan(&id).unwrap();
    until(30, "B's folder is missing", || b.h.snapshot().folders.first().is_some_and(|f| f.state == FolderState::Missing)).await;
    // The retry (10 s after B's pull) comes due meanwhile.
    let before = b.h.test_loop_turns(&id);
    tokio::time::sleep(Duration::from_secs(14)).await;
    let turns = b.h.test_loop_turns(&id) - before;
    // (A few for the watcher and the timers; a loop that pulls again at once makes millions.)
    assert!(turns < 200, "{turns} wakes while missing");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: a folder waits for a file (its retry timer runs) and goes missing; a peer's index batch then asks for a
/// full pull, which drops the retry before it runs (it starts again from its first step after a change) and returns at
/// once (nothing runs while the folder is missing). The retry is gone: when the folder is back unchanged (its scan
/// pulls nothing), the file waits for some other change or the hourly scan. A pull that does not get to run keeps it,
/// and from its first step, however many changes come meanwhile (backed off for each, five batches put it 5 minutes
/// away).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peers_change_while_the_folder_is_missing_keeps_its_retry() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("a.txt"), vec![5u8; 10_000]).unwrap();
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    // B learns of the file and asks for it, and A takes its time: B's pull waits, and its retry timer runs.
    a.h.test_serve_wait(Duration::from_secs(60));
    let dest = fb.path().join("Shared");
    b.h.join_folder(&a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link, dest.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "B waits for the file, its retry set", || b.h.test_pull_retry(&id).1.is_some()).await;
    std::fs::remove_dir_all(dest.join(".seedwell")).unwrap();
    b.h.rescan(&id).unwrap();
    until(30, "B's folder is missing", || b.h.snapshot().folders.first().is_some_and(|f| f.state == FolderState::Missing)).await;
    // Peers' changes while it is missing: each asks for a full pull, which cannot run. (Counted are only the pulls a
    // change asked for: the rescan's own pull, which keeps the retry either way, is not one.)
    for i in 0..4 {
        let (over, _) = b.h.test_pull_retry(&id);
        std::fs::write(fa.path().join(format!("later-{i}.txt")), b"later").unwrap();
        until(30, "B's pull for A's change is over", || b.h.test_pull_retry(&id).0 > over).await;
        assert_eq!(b.h.test_pull_retry(&id).1, Some(Duration::from_secs(10)), "the retry is kept, from its first step (change {i})");
    }
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: a device answers a peer's request for a chunk on a task that holds the folder while it waits (the upload
/// limit, a slow peer taking the answer; here a slow device), and nothing tells it the folder stopped: quitting waits
/// its 10 s for the folder to close and gives up, and the service started again on the same state finds the folder's
/// index still in use. Stopping cuts the answer short, and the folder opens again at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopping_cuts_short_an_answer_that_waits_and_the_folder_opens_again() {
    let start_in = |state: std::path::PathBuf| async move {
        let secrets = Arc::new(FileSecrets::new(state.join("secrets")));
        let mut opts = Options::new(state, "Seedwell test".into(), secrets);
        opts.default_device_name = "Alpha".into();
        opts.bind = IpAddr::V4(Ipv4Addr::LOCALHOST);
        opts.lan_discovery = false;
        SyncHandle::start(opts).await.unwrap()
    };
    let sa = tempfile::tempdir().unwrap();
    let a = start_in(sa.path().to_path_buf()).await;
    let b = device("Beta").await;
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("a.txt"), vec![5u8; 10_000]).unwrap();
    let id: FolderId = a.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    // A answers B's request for the file's chunk only after a minute.
    a.test_serve_wait(Duration::from_secs(60));
    let dest = fb.path().join("Shared");
    b.h.join_folder(&a.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link, dest.clone()).await.unwrap();
    b.h.add_address(&id, SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), a.port())).unwrap();
    until(30, "B asks for the file", || b.h.snapshot().folders.first().is_some_and(|f| f.need_files >= 1)).await;
    until(30, "A's answer waits", || a.test_serves_waiting() >= 1).await;
    a.shutdown().await;
    // (B may ask again while it stops: each answer cut counts.)
    assert!(a.test_serves_cut() >= 1, "the answer that waited is cut short");
    drop(a);
    // Started again on the same state: the folder's index is free, and the folder runs.
    let a = start_in(sa.path().to_path_buf()).await;
    until(30, "A's folder runs again", || {
        a.snapshot().folders.first().is_some_and(|f| matches!(f.state, FolderState::UpToDate | FolderState::Syncing | FolderState::Scanning))
    })
    .await;
    a.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: a device stops a folder while it is connected (the folder removed, or left) with an answer to a peer's
/// request waiting, and cuts the answer short without a word: the peer's request waits out its whole time (60 s), its
/// download then counts as failed and the user sees an issue. Cut short, the answer goes out as busy at once: the
/// peer's request is answered (it asks another device, or again later).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_stopped_mid_answer_answers_the_peer_busy_at_once() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("a.txt"), vec![5u8; 10_000]).unwrap();
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    // A answers B's request for the file's chunk only after a minute.
    a.h.test_serve_wait(Duration::from_secs(60));
    let dest = fb.path().join("Shared");
    b.h.join_folder(&a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link, dest.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "A's answer waits", || a.h.test_serves_waiting() >= 1).await;
    until(30, "B's request waits", || b.h.test_requests_pending() >= 1).await;
    // A stops syncing the folder; the session stays.
    a.h.remove_folder_here(&id, false).await.unwrap();
    assert!(a.h.test_serves_cut() >= 1);
    // (Well inside the request's own 60 s.)
    until(20, "B's request is answered", || b.h.test_requests_pending() == 0).await;
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: the session's reader waits for the serving budget, which answers hold while they wait for room on
/// the data channel, whose writer waits for the peer to read: two devices that serve each other over a slow link, each
/// reader waiting for its budget, never read again (and the reader's quiet time does not run while it waits). With the
/// budget taken and a request waiting for it, the session must still read what the peer sends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_waiting_for_the_serving_budget_does_not_stop_the_session_reading() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    // A has room for one answer at a time, and holds back the answers of the files under "held/".
    a.h.test_serve_budget(1);
    let (f1, f2, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let one: FolderId = a.h.add_folder(f1.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let two: FolderId = a.h.add_folder(f2.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    b.h.join_folder(&a.h.create_invite(&one, Role::ReadWrite, 1, 1).unwrap().link, fb.path().join("One")).await.unwrap();
    b.h.join_folder(&a.h.create_invite(&two, Role::ReadWrite, 1, 1).unwrap().link, fb.path().join("Two")).await.unwrap();
    b.h.add_address(&one, addr(&a)).unwrap();
    b.h.add_address(&two, addr(&a)).unwrap();
    until(30, "both joined", || b.h.snapshot().folders.len() == 2 && b.h.snapshot().folders.iter().all(|f| f.state == FolderState::UpToDate)).await;
    a.h.test_serve_hold(Some("held/"));
    // Folder one's answer takes the whole budget and waits; folder two's request waits for the budget behind it.
    std::fs::create_dir(f1.path().join("held")).unwrap();
    std::fs::write(f1.path().join("held/x.txt"), b"held back").unwrap();
    until(30, "folder one's answer waits", || a.h.test_serves_waiting() >= 1).await;
    std::fs::write(f2.path().join("y.txt"), b"two").unwrap();
    until(30, "folder two's request waits for the budget", || a.h.test_budget_waits() >= 1).await;
    // B's user name, signed into the membership it sends A.
    let mut s = b.h.settings();
    s.user_name = "Beta B".into();
    b.h.set_settings(s).unwrap();
    until(20, "A read B's name", || a.h.members(&one).is_ok_and(|m| m.iter().any(|d| d.user == "Beta B"))).await;
    a.h.test_serve_hold(None);
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: a request waiting for the serving budget outlives its session: after a busy peer is gone, each of
/// up to 1024 of them takes the budget in turn, reads its chunk (up to 16 MiB) from the disk, and only then finds
/// nobody to send it to. A request waiting when the session ends must stop waiting, and never be served.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_waiting_for_the_serving_budget_is_dropped_when_its_session_ends() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    a.h.test_serve_budget(1);
    let (f1, f2, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let one: FolderId = a.h.add_folder(f1.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let two: FolderId = a.h.add_folder(f2.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    b.h.join_folder(&a.h.create_invite(&one, Role::ReadWrite, 1, 1).unwrap().link, fb.path().join("One")).await.unwrap();
    b.h.join_folder(&a.h.create_invite(&two, Role::ReadWrite, 1, 1).unwrap().link, fb.path().join("Two")).await.unwrap();
    b.h.add_address(&one, addr(&a)).unwrap();
    b.h.add_address(&two, addr(&a)).unwrap();
    until(30, "both joined", || b.h.snapshot().folders.len() == 2 && b.h.snapshot().folders.iter().all(|f| f.state == FolderState::UpToDate)).await;
    // Folder one's answer holds the whole budget; folder two's request waits for it.
    a.h.test_serve_hold(Some("held/"));
    std::fs::create_dir(f1.path().join("held")).unwrap();
    std::fs::write(f1.path().join("held/x.txt"), b"held back").unwrap();
    until(30, "folder one's answer waits", || a.h.test_serves_waiting() >= 1).await;
    std::fs::write(f2.path().join("y.txt"), b"two").unwrap();
    until(30, "folder two's request waits for the budget", || a.h.test_budget_waits() >= 1).await;
    // B goes away: the waiting request goes with its session, while the budget is still held.
    b.h.shutdown().await;
    until(20, "the request no longer waits", || a.h.test_budget_waits() == 0).await;
    a.h.test_serve_hold(None);
    until(20, "nothing is served any more", || a.h.test_serves_waiting() == 0).await;
    a.h.shutdown().await;
}

/// The failure: a peer's request for a folder waits for the session's serving budget (taken by answers of another
/// folder, behind the upload limit) on the session's read loop, which holds the folder meanwhile: stopping that folder
/// (a removal, a move, leaving it) waits for it to close until it gives up, and the user is told it is still busy. The
/// wait holds no folder, a stop ends it (the request is answered busy), and the folder closes at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_waiting_for_the_serving_budget_does_not_keep_its_folder_from_stopping() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    // A has room for one answer at a time, and holds back the answers of the files under "held/".
    a.h.test_serve_budget(1);
    a.h.test_stop_wait(Duration::from_secs(3));
    let (f1, f2, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let one: FolderId = a.h.add_folder(f1.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let two: FolderId = a.h.add_folder(f2.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let (d1, d2) = (fb.path().join("One"), fb.path().join("Two"));
    b.h.join_folder(&a.h.create_invite(&one, Role::ReadWrite, 1, 1).unwrap().link, d1.clone()).await.unwrap();
    b.h.join_folder(&a.h.create_invite(&two, Role::ReadWrite, 1, 1).unwrap().link, d2.clone()).await.unwrap();
    b.h.add_address(&one, addr(&a)).unwrap();
    b.h.add_address(&two, addr(&a)).unwrap();
    until(30, "both joined", || b.h.snapshot().folders.len() == 2 && b.h.snapshot().folders.iter().all(|f| f.state == FolderState::UpToDate)).await;
    a.h.test_serve_hold(Some("held/"));
    // Folder one's answer takes the whole budget and waits.
    std::fs::create_dir(f1.path().join("held")).unwrap();
    std::fs::write(f1.path().join("held/x.txt"), b"held back").unwrap();
    until(30, "folder one's answer waits", || a.h.test_serves_waiting() >= 1).await;
    // Folder two's request comes behind it and waits for the budget.
    std::fs::write(f2.path().join("y.txt"), b"two").unwrap();
    until(30, "B asks for both", || b.h.test_requests_pending() >= 2).await;
    until(30, "folder two's request waits for the budget", || a.h.test_budget_waits() >= 1).await;
    // Folder two moves here: it stops, closes (else "still busy" after the stop's wait) and starts again at its new place.
    let moved = tempfile::tempdir().unwrap();
    a.h.move_folder(&two, moved.path().join("Two")).await.expect("folder two stops, closes and moves");
    until(20, "B's request of folder two is answered", || b.h.test_requests_pending() == 1).await;
    a.h.test_serve_hold(None);
    a.h.shutdown().await;
    b.h.shutdown().await;
}
