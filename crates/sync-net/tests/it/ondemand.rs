//! On-demand folders over the network (SPEC §7G.11): a member that lists everything, fetches what is asked for, keeps
//! what is pinned, lets go of what is evicted, and whose host's changes reach the other device. Temp folders and
//! loopback only.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use seedwell_sync::ondemand::{ItemState, ROOT_ID};
use seedwell_sync_net::secrets::FileSecrets;
use seedwell_sync_net::status::FolderState;
use seedwell_sync_net::{Options, SyncHandle};
use seedwell_sync_proto::ids::FolderId;
use seedwell_sync_proto::members::Role;

struct Device {
    h: SyncHandle,
    _state: tempfile::TempDir,
}

/// Holds host's writes before they are read in (`test_write_read_hold`) until dropped: a test that fails while a write
/// is held lets it go, so its runtime (which waits for the held thread) ends and the failure is reported.
struct ReadHeld(SyncHandle);

impl ReadHeld {
    fn new(h: &SyncHandle) -> Self {
        h.test_write_read_hold(true);
        ReadHeld(h.clone())
    }
}

impl Drop for ReadHeld {
    fn drop(&mut self) {
        self.0.test_write_read_hold(false);
    }
}

async fn device(name: &str) -> Device {
    device_with(name, seedwell_sync_proto::msg::FEATURES).await
}

/// The feature bits of Seedwell 0.1.11 (it knows none of the on-demand messages, and ignores a Join for a folder it
/// shares already).
const FEATURES_0_1_11: u64 = seedwell_sync_proto::msg::FEATURE_CHAT | seedwell_sync_proto::msg::FEATURE_DIRECT;

/// [`device`] offering `features` (an earlier build's, to play one).
async fn device_with(name: &str, features: u64) -> Device {
    let state = tempfile::tempdir().unwrap();
    let secrets = Arc::new(FileSecrets::new(state.path().join("secrets")));
    let mut opts = Options::new(state.path().to_path_buf(), "Seedwell test".into(), secrets);
    opts.default_device_name = name.into();
    opts.bind = IpAddr::V4(Ipv4Addr::LOCALHOST);
    opts.lan_discovery = false;
    opts.features = features;
    Device { h: SyncHandle::start(opts).await.unwrap(), _state: state }
}

fn addr(d: &Device) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), d.h.port())
}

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

/// Until `ok` says done, failing only when what it reports as its progress stays the same for `stall_secs`: for a
/// wait whose length depends on the machine (many steps, each a commit to a shared disk), not on the code.
async fn until_moving<P: PartialEq + std::fmt::Debug>(stall_secs: u64, what: &str, mut ok: impl FnMut() -> (bool, P)) {
    let stall = Duration::from_secs(stall_secs);
    let (mut last, mut since) = (None, Instant::now());
    loop {
        let (done, now) = ok();
        if done {
            return;
        }
        if last.as_ref() != Some(&now) {
            (last, since) = (Some(now), Instant::now());
        }
        assert!(since.elapsed() < stall, "{what}: no further for {stall_secs} s, at {last:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Runs `fut` (which must not finish yet) until `ok` holds after a poll of it. For a state only `fut` changes: as
/// nothing else runs it, a state it passes through is never missed between looks, however late they are.
async fn drive_until<F: std::future::Future + Unpin>(fut: &mut F, what: &str, mut ok: impl FnMut() -> bool)
where
    F::Output: std::fmt::Debug,
{
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        tokio::select! {
            biased;
            r = &mut *fut => panic!("finished before {what}: {r:?}"),
            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
        if ok() {
            return;
        }
        assert!(Instant::now() < end, "timed out waiting for: {what}");
    }
}

/// Until a free of `path` on `d` would ask `other` (and only it) whether it holds the files: `other`'s index entries
/// for them have reached `d` over their own session. Connected and linked is not enough.
async fn until_asks(d: &Device, id: &FolderId, path: &str, other: &str) {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let askees = d.h.test_hold_askees(id, path).await.unwrap();
        if askees == [other] {
            return;
        }
        assert!(Instant::now() < end, "a free would ask {askees:?}, not {other}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The value of a future that is ready at once (a call that does not wait on anything).
fn futures_now<T>(f: impl std::future::Future<Output = Result<T, seedwell_sync_net::SyncError>>) -> T {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(f)).unwrap()
}

/// Copies `from` into a new `to` as a move to another volume does (each file's time kept).
fn copy_as_a_move_does(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let (src, dst) = (e.path(), to.join(e.file_name()));
        if e.file_type().unwrap().is_dir() {
            copy_as_a_move_does(&src, &dst);
        } else {
            std::fs::copy(&src, &dst).unwrap();
            let t = std::fs::metadata(&src).unwrap().modified().unwrap();
            std::fs::File::options().write(true).open(&dst).unwrap().set_modified(t).unwrap();
        }
    }
}

/// Marks `to` as a partial copy, as a move to another volume does while it copies.
fn mark(to: &std::path::Path) {
    std::fs::create_dir_all(to.join(".seedwell")).unwrap();
    std::fs::write(to.join(".seedwell/partial-copy"), b"").unwrap();
}

fn read(p: &std::path::Path) -> Option<Vec<u8>> {
    std::fs::read(p).ok()
}

/// A full device sharing a small tree, and an on-demand device that joined it.
async fn pair() -> (Device, Device, tempfile::TempDir, tempfile::TempDir, FolderId) {
    pair_as(Role::ReadWrite).await
}

/// [`pair`], the on-demand device with `role`.
async fn pair_as(role: Role) -> (Device, Device, tempfile::TempDir, tempfile::TempDir, FolderId) {
    pair_with(role, seedwell_sync_proto::msg::FEATURES).await
}

/// [`pair_as`], the full device offering `features`.
async fn pair_with(role: Role, features: u64) -> (Device, Device, tempfile::TempDir, tempfile::TempDir, FolderId) {
    let (a, b) = (device_with("Alpha", features).await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::create_dir_all(fa.path().join("docs/old")).unwrap();
    std::fs::write(fa.path().join("docs/a.txt"), b"alpha").unwrap();
    std::fs::write(fa.path().join("docs/old/c.txt"), b"charlie").unwrap();
    std::fs::write(fa.path().join("big.bin"), vec![5u8; 2_000_000]).unwrap();
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let link = a.h.create_invite(&id, role, 1, 1).unwrap().link;
    b.h.join_folder_on_demand(&link, fb.path().join("Shared")).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "B lists A's files", || b.h.od_item_at(&id, "docs/old/c.txt").ok().flatten().is_some() && b.h.od_item_at(&id, "big.bin").ok().flatten().is_some()).await;
    (a, b, fa, fb, id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_on_demand_member_lists_fetches_keeps_and_lets_go() {
    let (a, b, fa, fb, id) = pair().await;
    // Everything listed, nothing downloaded, and the host's place is not touched.
    let root = b.h.od_children(&id, ROOT_ID, None, 100).unwrap().unwrap();
    let names: Vec<&str> = root.items.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["big.bin", "docs"]);
    assert!(root.items.iter().all(|i| i.state == ItemState::OnlineOnly || i.kind == seedwell_sync_proto::model::FileKind::Dir));
    assert!(!fb.path().join("Shared").exists(), "the place is the host's");
    assert!(!b.h.od_cache_path(&id, "big.bin").unwrap().exists());
    let st = &b.h.snapshot().folders[0];
    assert_eq!((st.path.as_str(), st.bytes), (fb.path().join("Shared").to_str().unwrap(), 0));

    // A fetch brings exactly the file asked for.
    let at = b.h.od_fetch(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap().path;
    assert_eq!(read(&at).as_deref(), Some(&b"alpha"[..]));
    assert_eq!(b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap().state, ItemState::Downloaded);
    assert!(!b.h.od_cache_path(&id, "big.bin").unwrap().exists());
    let p = b.h.od_progress(&id, "docs/a.txt").unwrap();
    assert!(p.here && p.done == 5);

    // Pinned: a folder's files come, and so does one added there later.
    b.h.od_pin(&id, "docs", true).await.unwrap();
    until(30, "the pinned folder is here", || b.h.od_cache_path(&id, "docs/old/c.txt").is_ok_and(|p| p.exists())).await;
    std::fs::write(fa.path().join("docs/new.txt"), b"new").unwrap();
    until(30, "a new file below the pin comes", || b.h.od_cache_path(&id, "docs/new.txt").is_ok_and(|p| read(&p).as_deref() == Some(b"new"))).await;

    // Evicted: the content goes, the item stays; A no longer counts B as holding it.
    b.h.od_pin(&id, "docs", false).await.unwrap();
    let e = b.h.od_evict(&id, "docs").await.unwrap();
    assert_eq!(e.files, 3, "{e:?}");
    assert!(!b.h.od_cache_path(&id, "docs/a.txt").unwrap().exists());
    assert_eq!(b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap().state, ItemState::OnlineOnly);

    // The host's changes reach A: a new folder and file, a rename of an online-only file (made by A, which has it), a
    // delete.
    let anchor = b.h.od_anchor(&id).unwrap();
    let big = b.h.od_item_at(&id, "big.bin").unwrap().unwrap().id;
    let old: Vec<String> = ["docs/old", "docs/old/c.txt"].iter().map(|p| b.h.od_item_at(&id, p).unwrap().unwrap().id).collect();
    let src = fb.path().join("from-host.txt");
    std::fs::write(&src, b"written by the host").unwrap();
    b.h.od_write(&id, "made/here.txt", &src, None).await.unwrap();
    b.h.od_rename(&id, "big.bin", "media/big.bin").await.unwrap();
    // The call returns once the renamed item is here, under its identifier.
    let moved = b.h.od_item_at(&id, "media/big.bin").unwrap().unwrap();
    assert_eq!(moved.id, big);
    assert!(b.h.od_item_at(&id, "big.bin").unwrap().is_none());
    b.h.od_delete(&id, "docs/old").await.unwrap();
    until(30, "A has B's file", || read(&fa.path().join("made/here.txt")).as_deref() == Some(&b"written by the host"[..])).await;
    until(30, "A took the rename", || read(&fa.path().join("media/big.bin")).map(|v| v.len()) == Some(2_000_000) && !fa.path().join("big.bin").exists()).await;
    until(30, "A deleted docs/old", || !fa.path().join("docs/old").exists()).await;
    let ch = b.h.od_changes(&id, anchor, 1000).unwrap();
    assert!(ch.items.iter().any(|i| i.path == "made/here.txt") && ch.items.iter().any(|i| i.path == "media/big.bin"));
    assert!(old.iter().all(|o| ch.deleted.contains(o)), "docs/old and docs/old/c.txt: {:?}", ch.deleted);
    assert!(!ch.deleted.contains(&big), "the renamed item lives on: {:?}", ch.deleted);

    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_switches_to_on_demand_and_back_without_losing_anything() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("one.txt"), b"one").unwrap();
    std::fs::write(fa.path().join("two.txt"), vec![2u8; 100_000]).unwrap();
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let full = fb.path().join("Shared");
    b.h.join_folder(&link, full.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "B has both files", || read(&full.join("two.txt")).map(|v| v.len()) == Some(100_000) && full.join("one.txt").exists()).await;

    // Full → on demand: the files move into the cache, downloaded; then one is let go.
    b.h.set_on_demand(&id, true, None).await.unwrap();
    assert!(!full.exists(), "the folder's files are the cache now");
    assert_eq!(b.h.od_item_at(&id, "one.txt").unwrap().unwrap().state, ItemState::Downloaded);
    // A holds the file: once the session that was linked when the folder closed has started anew, B may let it go.
    until(30, "B lets two.txt go", || futures_now(b.h.od_evict(&id, "two.txt")).files == 1).await;
    assert_eq!(b.h.od_item_at(&id, "two.txt").unwrap().unwrap().state, ItemState::OnlineOnly);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(read(&fa.path().join("two.txt")).map(|v| v.len()), Some(100_000), "A lost nothing");

    // On demand → full, at a new place: everything is there again.
    let back = fb.path().join("Back");
    b.h.set_on_demand(&id, false, Some(back.clone())).await.unwrap();
    until(30, "B has both files again", || read(&back.join("two.txt")).map(|v| v.len()) == Some(100_000) && read(&back.join("one.txt")).as_deref() == Some(b"one")).await;
    // Full again: its items are served from its place now (the Mac's hub shows it as a full folder).
    assert_eq!(b.h.od_cache_path(&id, "one.txt").unwrap(), back.join("one.txt"));
    assert!(b.h.od_item_at(&id, "one.txt").unwrap().is_some_and(|i| i.state != ItemState::OnlineOnly));
    assert!(b.h.od_evict(&id, "one.txt").await.is_err(), "nothing of it is freed: it is not on demand any more");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_an_on_demand_folder_keeps_what_is_held_here() {
    let (a, b, _fa, fb, id) = pair().await;
    b.h.od_fetch(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap();
    let src = fb.path().join("from-host.txt");
    std::fs::write(&src, b"only on B").unwrap();
    b.h.od_write(&id, "mine/only.txt", &src, None).await.unwrap();
    let cache = b.h.od_cache_path(&id, "").unwrap();
    // Something already at the place (the host's leftovers): the files go next to it.
    let place = fb.path().join("Shared");
    std::fs::create_dir_all(&place).unwrap();
    std::fs::write(place.join("leftover"), b"x").unwrap();

    let at = b.h.remove_folder(&id).await.unwrap();
    assert_eq!(at, fb.path().join("Shared 2"));
    assert_eq!(read(&at.join("mine/only.txt")).as_deref(), Some(&b"only on B"[..]), "the only copy is kept");
    assert_eq!(read(&at.join("docs/a.txt")).as_deref(), Some(&b"alpha"[..]));
    assert!(!at.join("big.bin").exists(), "online-only files were never here");
    assert!(!cache.exists());
    assert!(read(&place.join("leftover")).is_some());
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_to_full_that_fails_changes_nothing() {
    let (a, b, _fa, fb, id) = pair().await;
    b.h.od_pin(&id, "docs/a.txt", true).await.unwrap();
    until(30, "the pinned file is here", || b.h.od_cache_path(&id, "docs/a.txt").is_ok_and(|p| p.exists())).await;
    // The new place is below a file: the move fails.
    std::fs::write(fb.path().join("a-file"), b"x").unwrap();
    assert!(b.h.set_on_demand(&id, false, Some(fb.path().join("a-file/Shared"))).await.is_err());
    // Still on demand, still pinned, and nothing else is fetched.
    assert!(b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap().pinned);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(b.h.od_item_at(&id, "big.bin").unwrap().unwrap().state, ItemState::OnlineOnly);
    assert!(!b.h.od_cache_path(&id, "big.bin").unwrap().exists());
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_change_leaves_the_cache_as_it_was_and_a_read_only_delete_frees() {
    let (a, b, _fa, fb, id) = pair_as(Role::ReadOnly).await;
    b.h.od_pin(&id, "docs", true).await.unwrap();
    until(30, "the pinned folder is here", || b.h.od_cache_path(&id, "docs/old/c.txt").is_ok_and(|p| p.exists())).await;
    let cached = b.h.od_cache_path(&id, "docs/a.txt").unwrap();
    let src = fb.path().join("edit.txt");
    std::fs::write(&src, b"not allowed").unwrap();
    assert!(b.h.od_write(&id, "docs/a.txt", &src, None).await.is_err());
    assert_eq!(read(&cached).as_deref(), Some(&b"alpha"[..]), "the cache keeps the received version");
    assert!(b.h.od_write(&id, "new/x.txt", &src, None).await.is_err());
    assert!(!b.h.od_cache_path(&id, "new").unwrap().exists(), "no folder made for a refused write");
    assert!(b.h.od_rename(&id, "nope.txt", "other/x.txt").await.is_err());
    assert!(b.h.od_item_at(&id, "other").unwrap().is_none());

    // Delete on a read-only member: the content is freed, the items stay, the pin is gone (and saved).
    let d = b.h.od_delete(&id, "docs").await.unwrap();
    assert!(matches!(&d, seedwell_sync::ondemand::Deleted::Freed(e) if e.files == 2), "{d:?}");
    assert!(!cached.exists());
    let i = b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap();
    assert_eq!((i.state, i.pinned), (ItemState::OnlineOnly, false));
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_is_freed_only_while_a_device_that_has_it_is_connected() {
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.od_fetch(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap();
    b.h.od_fetch(&id, "docs/old/c.txt", Duration::from_secs(30)).await.unwrap();
    // A has it and is connected, its index current: B may let go.
    until(30, "A is connected", || !b.h.snapshot().devices.is_empty()).await;
    let e = b.h.od_evict(&id, "docs/a.txt").await.unwrap();
    assert_eq!(e.files, 1, "{e:?}");
    // A is gone: what it announced holds nothing now.
    a.h.shutdown().await;
    until(30, "B saw A go", || b.h.snapshot().devices.is_empty()).await;
    let e = b.h.od_evict(&id, "docs/old/c.txt").await.unwrap();
    assert_eq!((e.files, e.kept), (0, 1));
    assert_eq!(e.kept_why[0].1, seedwell_sync::ondemand::NOT_HELD_ELSEWHERE);
    assert!(b.h.od_cache_path(&id, "docs/old/c.txt").unwrap().exists());
    b.h.shutdown().await;
}

/// A device that runs on `state` (to start one again on the same state, as after a crash).
async fn device_at(name: &str, state: &std::path::Path) -> SyncHandle {
    device_retrying(name, state, Duration::from_secs(3600)).await
}

/// [`device_at`], trying a folder held back by an unfinished move again every `every`.
async fn device_retrying(name: &str, state: &std::path::Path, every: Duration) -> SyncHandle {
    let secrets = Arc::new(FileSecrets::new(state.join("secrets")));
    let mut opts = Options::new(state.to_path_buf(), "Seedwell test".into(), secrets);
    opts.default_device_name = name.into();
    opts.bind = IpAddr::V4(Ipv4Addr::LOCALHOST);
    opts.lan_discovery = false;
    opts.held_retry = every;
    SyncHandle::start(opts).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removal_or_switch_cut_off_is_finished_at_the_next_start() {
    let (state, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let docs = work.path().join("Docs");
    let text = |p: &std::path::Path| format!("{:?}", p.display().to_string());
    let journal = |id: &FolderId| state.path().join("sync").join(format!("{id}.journal"));
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("a.txt"), b"held here").unwrap();
    let mut h = device_at("Beta", state.path()).await;
    let on_demand = async |h: &SyncHandle| -> (FolderId, std::path::PathBuf) {
        let id: FolderId = h.add_folder(docs.clone()).await.unwrap().id.parse().unwrap();
        h.set_on_demand(&id, true, None).await.unwrap();
        (id, h.od_cache_path(&id, "").unwrap())
    };

    // A removal cut off after its journal was written, before anything moved: the files end at the place.
    let (id, cache) = on_demand(&h).await;
    h.shutdown().await;
    let j = format!(r#"{{"kind":"remove","from":{},"to":{},"place":{},"copied":false}}"#, text(&cache), text(&docs), text(&docs));
    std::fs::write(journal(&id), j).unwrap();
    h = device_at("Beta", state.path()).await;
    assert!(h.snapshot().folders.is_empty(), "the removal is finished");
    assert_eq!(read(&docs.join("a.txt")).as_deref(), Some(&b"held here"[..]), "the files are at the place");
    assert!(!cache.exists() && !journal(&id).exists());

    // A switch to full whose copy was whole, cut off before the original (the cache) went: finished, the copy kept,
    // the original gone, full at the place.
    let (id, cache) = on_demand(&h).await;
    h.shutdown().await;
    copy_as_a_move_does(&cache, &docs);
    let j = format!(r#"{{"kind":"switch","on":false,"from":{},"to":{},"place":{},"copied":true}}"#, text(&cache), text(&docs), text(&docs));
    std::fs::write(journal(&id), j).unwrap();
    h = device_at("Beta", state.path()).await;
    let f = h.snapshot().folders.into_iter().find(|f| f.id == id.to_string()).unwrap();
    assert!(!f.on_demand && f.path == docs.display().to_string(), "{f:?}");
    assert!(!cache.exists(), "the original went");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(read(&docs.join("a.txt")).as_deref(), Some(&b"held here"[..]), "the copy kept, nothing read as deleted");
    assert!(!journal(&id).exists());

    // A switch to on demand whose copy was cut off halfway: undone (the partial copy goes), full as it was.
    let full_id: FolderId = id;
    h.shutdown().await;
    let cache = state.path().join("sync").join(format!("{full_id}.cache"));
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join("half"), b"partial").unwrap();
    mark(&cache);
    let j = format!(r#"{{"kind":"switch","on":true,"from":{},"to":{},"place":{},"copied":false}}"#, text(&docs), text(&cache), text(&docs));
    std::fs::write(journal(&full_id), j).unwrap();
    h = device_at("Beta", state.path()).await;
    let f = h.snapshot().folders.into_iter().find(|f| f.id == full_id.to_string()).unwrap();
    assert!(!f.on_demand, "{f:?}");
    assert!(!cache.exists(), "the partial copy went");
    assert_eq!(read(&docs.join("a.txt")).as_deref(), Some(&b"held here"[..]));

    // The same switch, moved on one volume and not saved: finished, on demand.
    h.shutdown().await;
    std::fs::rename(&docs, &cache).unwrap();
    std::fs::write(journal(&full_id), format!(r#"{{"kind":"switch","on":true,"from":{},"to":{},"place":{},"copied":false}}"#, text(&docs), text(&cache), text(&docs))).unwrap();
    h = device_at("Beta", state.path()).await;
    let f = h.snapshot().folders.into_iter().find(|f| f.id == full_id.to_string()).unwrap();
    assert!(f.on_demand, "{f:?}");
    assert_eq!(h.od_item_at(&full_id, "a.txt").unwrap().unwrap().state, ItemState::ModifiedHere, "held, not lost");
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_or_switch_done_but_not_saved_never_touches_what_is_at_the_old_place_later() {
    let (state, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (docs, moved) = (work.path().join("Docs"), work.path().join("Moved"));
    let journal = |id: &FolderId| state.path().join("sync").join(format!("{id}.journal"));
    // The configuration cannot be saved (something is in the way of its new copy).
    let in_the_way = state.path().join("sync.toml.tmp");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("a.txt"), b"the folder's").unwrap();
    let h = device_at("Beta", state.path()).await;
    let id: FolderId = h.add_folder(docs.clone()).await.unwrap().id.parse().unwrap();
    std::fs::create_dir_all(&in_the_way).unwrap();
    assert!(h.move_folder(&id, moved.clone()).await.is_err(), "not saved");
    assert_eq!(read(&moved.join("a.txt")).as_deref(), Some(&b"the folder's"[..]));
    assert!(std::fs::read_to_string(journal(&id)).unwrap().contains(r#""done":true"#), "the move is noted over");
    h.shutdown().await;
    // Something new at the old place, then a start: the move is saved, and the new folder there is the user's.
    std::fs::remove_dir(&in_the_way).unwrap();
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("user.txt"), b"made later").unwrap();
    let h = device_at("Beta", state.path()).await;
    let f = h.snapshot().folders.into_iter().find(|f| f.id == id.to_string()).unwrap();
    assert_eq!(f.path, moved.display().to_string());
    assert_eq!(read(&docs.join("user.txt")).as_deref(), Some(&b"made later"[..]), "never touched");
    assert!(!journal(&id).exists());

    // A switch to on demand, the same way.
    std::fs::create_dir_all(&in_the_way).unwrap();
    assert!(h.set_on_demand(&id, true, None).await.is_err(), "not saved");
    h.shutdown().await;
    std::fs::remove_dir(&in_the_way).unwrap();
    std::fs::create_dir_all(&moved).unwrap();
    std::fs::write(moved.join("user.txt"), b"made later too").unwrap();
    let h = device_at("Beta", state.path()).await;
    let f = h.snapshot().folders.into_iter().find(|f| f.id == id.to_string()).unwrap();
    assert!(f.on_demand, "{f:?}");
    assert_eq!(read(&moved.join("user.txt")).as_deref(), Some(&b"made later too"[..]), "never touched");
    assert_eq!(read(&h.od_cache_path(&id, "a.txt").unwrap()).as_deref(), Some(&b"the folder's"[..]));
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_place_never_overlaps_another_folder_and_an_old_cache_is_never_read_in() {
    let (state, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (x, y) = (work.path().join("X"), work.path().join("Y"));
    for d in [&x, &y] {
        std::fs::create_dir_all(d).unwrap();
        std::fs::write(d.join("f.txt"), b"f").unwrap();
    }
    let h = device_at("Beta", state.path()).await;
    let xid: FolderId = h.add_folder(x.clone()).await.unwrap().id.parse().unwrap();
    h.add_folder(y.clone()).await.unwrap();
    let e = h.move_folder(&xid, y.join("inside")).await.unwrap_err();
    assert!(e.to_string().contains("overlaps"), "{e}");
    h.set_on_demand(&xid, true, None).await.unwrap();
    let e = h.set_on_demand(&xid, false, Some(y.join("inside"))).await.unwrap_err();
    assert!(e.to_string().contains("overlaps"), "{e}");
    // Its own place is fine.
    h.set_on_demand(&xid, false, None).await.unwrap();
    assert_eq!(read(&x.join("f.txt")).as_deref(), Some(&b"f"[..]));
    h.shutdown().await;

    // Joining on demand where an earlier cache of the folder is: refused, saying where it is; nothing read in.
    let a = device("Alpha").await;
    let fa = tempfile::tempdir().unwrap();
    std::fs::write(fa.path().join("a.txt"), b"a").unwrap();
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let b = device("Beta").await;
    let cache = b._state.path().join("sync").join(format!("{id}.cache"));
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join("old.txt"), b"from before").unwrap();
    let e = b.h.join_folder_on_demand(&link, work.path().join("Shared")).await.unwrap_err();
    assert!(e.to_string().contains(&cache.display().to_string()), "{e}");
    assert!(b.h.snapshot().folders.is_empty());
    assert_eq!(read(&cache.join("old.txt")).as_deref(), Some(&b"from before"[..]));
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_on_demand_devices_freeing_at_once_keep_a_copy() {
    let (a, b, _fa, fb, id) = pair().await;
    let c = device("Gamma").await;
    let fc = tempfile::tempdir().unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    c.h.join_folder_on_demand(&link, fc.path().join("Shared")).await.unwrap();
    c.h.add_address(&id, addr(&a)).unwrap();
    c.h.add_address(&id, addr(&b)).unwrap();
    // B makes a file; C downloads it; then A (full, the third copy) goes away.
    let src = fb.path().join("x.txt");
    std::fs::write(&src, b"two copies").unwrap();
    b.h.od_write(&id, "x.txt", &src, None).await.unwrap();
    until(30, "C lists it", || c.h.od_item_at(&id, "x.txt").ok().flatten().is_some()).await;
    c.h.od_fetch(&id, "x.txt", Duration::from_secs(30)).await.unwrap();
    a.h.shutdown().await;
    until(30, "B and C connected, A gone", || {
        let (sb, sc) = (b.h.snapshot().devices, c.h.snapshot().devices);
        sb.len() == 1 && sc.len() == 1 && sb[0].name == "Gamma"
    })
    .await;
    // And each knows the other holds it: their indexes reached each other over their own session. Connected and linked
    // is not enough: under load each had listed the file from A's index only, so neither asked the other and both kept
    // their copy, one after the other (rightly: no other copy was known).
    for (d, other) in [(&b, "Gamma"), (&c, "Beta")] {
        until_asks(d, &id, "x.txt", other).await;
    }
    // Both let go at once, each asking the other: a device freeing a file holds nothing for others meanwhile, and the
    // higher id never relies on the lower, so at least one keeps it.
    let (eb, ec) = tokio::join!(b.h.od_evict(&id, "x.txt"), c.h.od_evict(&id, "x.txt"));
    let (eb, ec) = (eb.unwrap(), ec.unwrap());
    assert!(eb.files + ec.files <= 1, "{eb:?} {ec:?}");
    let held = [&b, &c].iter().filter(|d| d.h.od_cache_path(&id, "x.txt").unwrap().exists()).count();
    assert!(held >= 1, "a copy left");
    // One after the other: one frees (relying on the other), the other keeps the last copy.
    let (eb, ec) = (b.h.od_evict(&id, "x.txt").await.unwrap(), c.h.od_evict(&id, "x.txt").await.unwrap());
    let held = [&b, &c].iter().filter(|d| d.h.od_cache_path(&id, "x.txt").unwrap().exists()).count();
    assert_eq!(held, 1, "one copy left: {eb:?} {ec:?}");
    b.h.shutdown().await;
    c.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_holder_that_removed_the_folder_or_does_not_answer_holds_nothing() {
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.od_fetch(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap();
    b.h.od_fetch(&id, "docs/old/c.txt", Duration::from_secs(30)).await.unwrap();
    // A second folder keeps the session up.
    let other = tempfile::tempdir().unwrap();
    let id2: FolderId = a.h.add_folder(other.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let link = a.h.create_invite(&id2, Role::ReadWrite, 1, 1).unwrap().link;
    let other_b = tempfile::tempdir().unwrap();
    b.h.join_folder(&link, other_b.path().join("Other")).await.unwrap();
    until(30, "both folders shared", || b.h.snapshot().devices.first().is_some_and(|d| d.folders.len() == 2)).await;

    // An earlier Seedwell does not answer: kept.
    a.h.test_silent_ondemand(true);
    b.h.test_hold_wait(Duration::from_millis(500));
    let e = b.h.od_evict(&id, "docs/a.txt").await.unwrap();
    assert_eq!((e.files, e.kept), (0, 1), "{e:?}");
    assert_eq!(e.kept_why[0].1, seedwell_sync::ondemand::NOT_HELD_ELSEWHERE);
    a.h.test_silent_ondemand(false);
    assert_eq!(b.h.od_evict(&id, "docs/a.txt").await.unwrap().files, 1, "it answers now");

    // A removes the folder (its files to the Trash), still connected: what it announced holds nothing.
    a.h.remove_folder(&id).await.unwrap();
    assert!(!b.h.snapshot().devices.is_empty(), "still connected");
    let e = b.h.od_evict(&id, "docs/old/c.txt").await.unwrap();
    assert_eq!((e.files, e.kept), (0, 1), "{e:?}");
    assert!(b.h.od_cache_path(&id, "docs/old/c.txt").unwrap().exists());
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_busy_on_demand_folder_is_not_removed_and_its_files_are_found_when_it_is_not_running() {
    let (state, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let docs = work.path().join("Docs");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("a.txt"), b"held here").unwrap();
    let h = device_at("Beta", state.path()).await;
    let id: FolderId = h.add_folder(docs.clone()).await.unwrap().id.parse().unwrap();
    h.set_on_demand(&id, true, None).await.unwrap();
    let cache = h.od_cache_path(&id, "").unwrap();
    // Busy (a scan holds it): the removal is refused, nothing moves, the folder goes on.
    h.test_stop_wait(Duration::from_millis(300));
    let hold = h.test_hold_folder(&id).unwrap();
    let e = h.remove_folder(&id).await.unwrap_err();
    assert!(e.to_string().contains("busy") && e.to_string().contains(&cache.display().to_string()), "{e}");
    assert!(cache.join("a.txt").exists() && !docs.exists());
    drop(hold);
    until(30, "it runs again", || h.od_item_at(&id, "a.txt").ok().flatten().is_some()).await;
    // Where its files are, even when it is not running.
    h.shutdown().await;
    assert_eq!(h.folder_files(&id), Some(cache.clone()));
    assert!(h.od_cache_path(&id, "").is_err(), "not running");
}

/// Catches a free that asks the devices holding a file one after the other (each silent one adding a whole wait), a
/// question left waiting after the free, and a paused device counted as holding the file for the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn holders_are_asked_together_and_a_paused_one_holds_nothing() {
    let (a, b, _fa, _fb, id) = pair().await;
    let c = device("Gamma").await;
    let fc = tempfile::tempdir().unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    c.h.join_folder(&link, fc.path().join("Shared")).await.unwrap();
    c.h.add_address(&id, addr(&a)).unwrap();
    c.h.add_address(&id, addr(&b)).unwrap();
    until(30, "C has the files", || fc.path().join("Shared/docs/a.txt").exists()).await;
    b.h.od_fetch(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap();
    until(30, "B knows both hold it", || b.h.snapshot().devices.len() == 2).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    // Neither answers: both questions are out at once and waited for together, and nothing is left waiting. (Seen as
    // both waiting at the same moment, not timed: a clock bound also counted the waits for the folder's core, which
    // took over a second on a loaded machine. Asked one after the other, never two wait at once.)
    a.h.test_silent_ondemand(true);
    c.h.test_silent_ondemand(true);
    b.h.test_hold_wait(Duration::from_secs(3));
    let mut evict = Box::pin(b.h.od_evict(&id, "docs/a.txt"));
    drive_until(&mut evict, "both holders asked at once", || b.h.test_holds_waiting() == 2).await;
    let e = evict.await.unwrap();
    assert_eq!(e.files, 0);
    assert_eq!(b.h.test_holds_waiting(), 0);
    // A paused holder holds nothing for others.
    a.h.test_silent_ondemand(false);
    c.h.test_silent_ondemand(false);
    a.h.set_paused(&id, true).await.unwrap();
    c.h.set_paused(&id, true).await.unwrap();
    assert_eq!(b.h.od_evict(&id, "docs/a.txt").await.unwrap().files, 0);
    c.h.set_paused(&id, false).await.unwrap();
    // Once C's session runs the folder again (a second on a quiet machine, longer under load), it holds the file.
    until(30, "C answers again", || futures_now(b.h.od_evict(&id, "docs/a.txt")).files == 1).await;
    for d in [a, b, c] {
        d.h.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_on_demand_folder_is_renamed_in_place_and_never_moved() {
    let (a, b, _fa, fb, id) = pair().await;
    let st = b.h.rename_folder(&id, "Papers").await.unwrap();
    assert_eq!((st.name.as_str(), st.path.as_str()), ("Papers", fb.path().join("Papers").to_str().unwrap()));
    assert!(b.h.od_cache_path(&id, "").unwrap().exists(), "the files stay in the cache");
    let e = b.h.move_folder(&id, fb.path().join("Elsewhere")).await.unwrap_err();
    assert!(e.to_string().contains("on-demand"), "{e}");
    assert!(b.h.od_item_at(&id, "docs/a.txt").unwrap().is_some(), "it runs on");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// A switch back to full or a removal whose journal cannot be written must change nothing: catches one that stops
/// the folder (or takes the host's empty place) before it knows the journal is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_or_removal_that_cannot_be_noted_changes_nothing() {
    let (state, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let docs = work.path().join("Docs");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("a.txt"), b"held here").unwrap();
    let h = device_at("Beta", state.path()).await;
    let id: FolderId = h.add_folder(docs.clone()).await.unwrap().id.parse().unwrap();
    h.set_on_demand(&id, true, None).await.unwrap();
    // Listed first (the new folder's first scan), so a switch that stops the folder shows as the item gone below.
    until(30, "it runs on demand", || h.od_item_at(&id, "a.txt").ok().flatten().is_some()).await;
    // The journal cannot be written (something is in its way).
    let journal = state.path().join("sync").join(format!("{id}.journal"));
    std::fs::create_dir_all(journal.join("in the way")).unwrap();
    std::fs::create_dir_all(&docs).unwrap();
    assert!(h.set_on_demand(&id, false, None).await.is_err());
    assert!(docs.is_dir(), "the host's empty place is still there");
    assert!(h.od_item_at(&id, "a.txt").unwrap().is_some(), "still on demand, running");
    assert!(h.remove_folder(&id).await.is_err());
    assert!(h.od_item_at(&id, "a.txt").unwrap().is_some(), "still there, running");
    h.shutdown().await;
}

/// Back to full at its own place, kept in place: until the host lets go of it the place is Seedwell's own sync root,
/// which Windows' cloud-storage check (any Cloud Files sync root) calls cloud storage, and the switch was refused
/// (0.1.18, the Windows QA). What counts is the folder it is in. A place the Mac's check calls cloud storage stands in
/// for the registered root here (on Windows nothing is registered there: a plain folder).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_kept_in_place_goes_back_to_full_at_its_own_place() {
    let (state, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let docs = work.path().join("Docs");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("a.txt"), b"held here").unwrap();
    let h = device_at("Beta", state.path()).await;
    let id: FolderId = h.add_folder(docs.clone()).await.unwrap().id.parse().unwrap();
    let place = work.path().join("Library").join("CloudStorage");
    h.set_on_demand(&id, true, Some(place.clone())).await.unwrap();
    std::fs::create_dir_all(&place).unwrap();
    h.od_set_in_place(&id, true).await.unwrap();
    until(30, "it runs kept in place", || h.od_item_at(&id, "a.txt").ok().flatten().is_some()).await;
    let full = h.set_on_demand(&id, false, None).await.unwrap();
    assert!(!full.on_demand && full.path == place.display().to_string(), "{full:?}");
    assert_eq!(read(&place.join("a.txt")).as_deref(), Some(&b"held here"[..]));
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_cut_off_after_its_copy_was_whole_is_finished_at_the_next_start() {
    let (state, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (docs, moved) = (work.path().join("Docs"), work.path().join("Moved"));
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("a.txt"), b"held here").unwrap();
    let h = device_at("Beta", state.path()).await;
    let id: FolderId = h.add_folder(docs.clone()).await.unwrap().id.parse().unwrap();
    until(30, "scanned", || h.snapshot().folders[0].files == 1).await;
    h.shutdown().await;
    // A copy to another volume, whole and noted; the original not set aside yet.
    std::fs::create_dir_all(&moved).unwrap();
    for e in std::fs::read_dir(&docs).unwrap() {
        let e = e.unwrap();
        let to = moved.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&to).unwrap();
            for f in std::fs::read_dir(e.path()).unwrap() {
                let f = f.unwrap();
                if f.file_type().unwrap().is_file() {
                    std::fs::copy(f.path(), to.join(f.file_name())).unwrap();
                }
            }
        } else {
            std::fs::copy(e.path(), to).unwrap();
        }
    }
    let text = |p: &std::path::Path| format!("{:?}", p.display().to_string());
    let j = format!(r#"{{"kind":"move","from":{},"to":{},"copied":true}}"#, text(&docs), text(&moved));
    std::fs::write(state.path().join("sync").join(format!("{id}.journal")), j).unwrap();
    let h = device_at("Beta", state.path()).await;
    assert_eq!(h.snapshot().folders[0].path, moved.display().to_string());
    assert!(!docs.exists(), "the original went");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(read(&moved.join("a.txt")).as_deref(), Some(&b"held here"[..]));
    h.shutdown().await;
}


#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_holder_busy_with_a_long_pull_still_answers_and_a_dropped_free_ends() {
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.od_fetch(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap();
    b.h.od_fetch(&id, "docs/old/c.txt", Duration::from_secs(30)).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    // A's core is held for 3 s (a long pull); it answers from its index all the same, at once.
    b.h.test_hold_wait(Duration::from_secs(1));
    a.h.test_lock_core(&id, Duration::from_secs(3));
    let e = b.h.od_evict(&id, "docs/a.txt").await.unwrap();
    assert_eq!(e.files, 1, "{e:?}");
    // A free whose future is dropped while it asks ends all the same: B answers for its files again.
    a.h.test_silent_ondemand(true);
    b.h.test_hold_wait(Duration::from_secs(5));
    assert!(tokio::time::timeout(Duration::from_millis(300), b.h.od_evict(&id, "docs/old/c.txt")).await.is_err());
    assert_eq!(b.h.test_freeing(&id), 0);
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_folder_where_one_is_records_nothing_found_in_it() {
    let (a, b, _fa, _fb, id) = pair().await;
    // Something put content at an online-only path behind the host's back; then the host makes the folder that holds
    // it (it is there already).
    std::fs::write(b.h.od_cache_path(&id, "docs/a.txt").unwrap(), b"stray").unwrap();
    b.h.od_mkdir(&id, "docs").await.unwrap();
    assert_eq!(b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap().state, ItemState::OnlineOnly, "not taken as the host's");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_a_writers_word_that_it_holds_a_file_lets_one_go() {
    let (a, b, _fa, _fb, id) = pair().await;
    // R reads only, holds every file, and says it holds anything asked about.
    let r = device("Reader").await;
    let fr = tempfile::tempdir().unwrap();
    let link = a.h.create_invite(&id, Role::ReadOnly, 1, 1).unwrap().link;
    r.h.join_folder(&link, fr.path().join("Shared")).await.unwrap();
    r.h.add_address(&id, addr(&a)).unwrap();
    until(30, "R has the files", || read(&fr.path().join("Shared/docs/a.txt")).as_deref() == Some(&b"alpha"[..])).await;
    b.h.od_fetch(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap();
    b.h.add_address(&id, addr(&r)).unwrap();
    a.h.shutdown().await;
    until(30, "B connected to R only", || b.h.snapshot().devices.len() == 1).await;
    // (R's index reaches B.)
    tokio::time::sleep(Duration::from_secs(1)).await;
    r.h.test_yes_to_holds(true);
    b.h.test_hold_wait(Duration::from_secs(2));
    let e = b.h.od_evict(&id, "docs/a.txt").await.unwrap();
    assert_eq!((e.files, e.kept), (0, 1), "a read-only member's copy is no copy to rely on: {e:?}");
    assert!(b.h.od_cache_path(&id, "docs/a.txt").unwrap().exists());
    r.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_conflict_on_demand_is_resolved_through_the_core_with_both_versions_here() {
    let (a, b, fa, fb, id) = pair().await;
    b.h.od_fetch(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap();
    let base = b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap().content_version;
    std::fs::write(fa.path().join("docs/a.txt"), b"A's edit").unwrap();
    let _ = a.h.rescan(&id);
    until(30, "B has A's edit", || {
        b.h.od_item_at(&id, "docs/a.txt").ok().flatten().is_some_and(|i| i.content_version != base)
            && b.h.od_cache_path(&id, "docs/a.txt").is_ok_and(|p| read(&p).as_deref() == Some(&b"A's edit"[..]))
    })
    .await;
    let src = fb.path().join("edit.txt");
    std::fs::write(&src, b"B's edit").unwrap();
    let copy = b.h.od_write(&id, "docs/a.txt", &src, Some(&base)).await.unwrap();
    assert_ne!(copy, "docs/a.txt", "a conflict copy");
    until(30, "A has the copy", || fa.path().join(&copy).exists()).await;

    // The original online only here: refused, nothing changes.
    assert_eq!(b.h.od_evict(&id, "docs/a.txt").await.unwrap().files, 1);
    let e = b.h.resolve_conflict(&id, &copy, seedwell_sync_net::Keep::Copy).await.unwrap_err();
    assert!(e.to_string().contains("Download both versions first"), "{e}");
    assert!(b.h.od_item_at(&id, &copy).unwrap().is_some());

    // Both here: the copy wins, everywhere; what went is kept in the archive.
    b.h.od_fetch(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap();
    b.h.resolve_conflict(&id, &copy, seedwell_sync_net::Keep::Copy).await.unwrap();
    assert!(b.h.od_item_at(&id, &copy).unwrap().is_none());
    assert_eq!(read(&b.h.od_cache_path(&id, "docs/a.txt").unwrap()).as_deref(), Some(&b"B's edit"[..]));
    until(30, "A took it", || read(&fa.path().join("docs/a.txt")).as_deref() == Some(&b"B's edit"[..]) && !fa.path().join(&copy).exists()).await;
    let archive = b.h.od_cache_path(&id, "").unwrap().join(".seedwell/Archive");
    assert!(std::fs::read_dir(archive.join("docs")).unwrap().next().is_some(), "A's version kept in the archive here");
    // No conflict is left listed, here or on A (the renamed copy is an ordinary file), so nothing can archive it.
    until(30, "no conflict listed on A", || futures_now(a.h.conflicts(&id)).is_empty()).await;
    assert!(b.h.conflicts(&id).await.unwrap().is_empty());

    // Another conflict, both kept: the copy becomes an ordinary file everywhere.
    let base = b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap().content_version;
    std::fs::write(fa.path().join("docs/a.txt"), b"A's second").unwrap();
    let _ = a.h.rescan(&id);
    until(30, "B has A's second", || b.h.od_cache_path(&id, "docs/a.txt").is_ok_and(|p| read(&p).as_deref() == Some(&b"A's second"[..]))).await;
    std::fs::write(&src, b"B's second").unwrap();
    let copy = b.h.od_write(&id, "docs/a.txt", &src, Some(&base)).await.unwrap();
    until(30, "A has the copy", || fa.path().join(&copy).exists()).await;
    b.h.resolve_conflict(&id, &copy, seedwell_sync_net::Keep::Both).await.unwrap();
    until(30, "A took it, no conflict listed", || !fa.path().join(&copy).exists() && futures_now(a.h.conflicts(&id)).is_empty()).await;
    assert!(b.h.conflicts(&id).await.unwrap().is_empty());
    let kept: Vec<String> = std::fs::read_dir(fa.path().join("docs")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| n.contains("a (")).collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
    // A resolve of the old copy name finds nothing to act on: the kept file stays.
    a.h.resolve_conflict(&id, &copy, seedwell_sync_net::Keep::Original).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(read(&fa.path().join("docs").join(&kept[0])).as_deref(), Some(&b"B's second"[..]));
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changes_made_while_a_folder_was_closed_here_still_arrive_from_new_and_earlier_builds() {
    for features in [seedwell_sync_proto::msg::FEATURES, FEATURES_0_1_11] {
        let owner = device_with("Owner", features).await;
        let (files, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(files.path().join("a.txt"), b"a").unwrap();
        let id: FolderId = owner.h.add_folder(files.path().to_path_buf()).await.unwrap().id.parse().unwrap();
        let link = owner.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
        let joiner = device("Joiner").await;
        let (place, moved) = (work.path().join("Joined"), work.path().join("Moved"));
        joiner.h.join_folder(&link, place.clone()).await.unwrap();
        joiner.h.add_address(&id, addr(&owner)).unwrap();
        until(30, "the joiner has a.txt", || place.join("a.txt").exists()).await;
        // The joiner moves the folder; while it is closed, the owner makes two changes.
        joiner.h.test_reopen_wait(Duration::from_secs(3));
        let h = joiner.h.clone();
        let moving = tokio::spawn(async move { h.move_folder(&id, moved.clone()).await });
        tokio::time::sleep(Duration::from_millis(800)).await;
        std::fs::write(files.path().join("b.txt"), b"made while it was closed").unwrap();
        let _ = owner.h.rescan(&id);
        tokio::time::sleep(Duration::from_millis(800)).await;
        std::fs::write(files.path().join("c.txt"), b"this one too").unwrap();
        let _ = owner.h.rescan(&id);
        moving.await.unwrap().unwrap();
        let moved = work.path().join("Moved");
        until(30, "both changes arrived", || read(&moved.join("b.txt")).is_some() && read(&moved.join("c.txt")).is_some()).await;
        // And later ones too.
        std::fs::write(files.path().join("d.txt"), b"later").unwrap();
        let _ = owner.h.rescan(&id);
        until(30, "a later change arrived", || read(&moved.join("d.txt")).is_some()).await;
        owner.h.shutdown().await;
        joiner.h.shutdown().await;
    }
}

/// A full folder of `owner`'s, joined (full) by each of `names`: their handles and places, the owner's folder, its id.
async fn full_group(owner: &Device, names: &[&str], work: &std::path::Path) -> (Vec<Device>, Vec<std::path::PathBuf>, std::path::PathBuf, FolderId) {
    let files = work.join("Owner's");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("a.txt"), b"a").unwrap();
    let id: FolderId = owner.h.add_folder(files.clone()).await.unwrap().id.parse().unwrap();
    let (mut ds, mut places) = (Vec::new(), Vec::new());
    for n in names {
        let link = owner.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
        let d = device(n).await;
        let place = work.join(n);
        d.h.join_folder(&link, place.clone()).await.unwrap();
        d.h.add_address(&id, addr(owner)).unwrap();
        until(30, "a member has a.txt", || place.join("a.txt").exists()).await;
        ds.push(d);
        places.push(place);
    }
    (ds, places, files, id)
}

/// Writes `name` in `dir` and has `h` scan it.
fn change(h: &SyncHandle, id: &FolderId, dir: &std::path::Path, name: &str) {
    std::fs::write(dir.join(name), name.as_bytes()).unwrap();
    let _ = h.rescan(id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pause_on_both_sides_never_stalls_the_folder_nor_skips_a_change() {
    // Once with the device that pauses first being the one dialled (the other dials it again), once with it dialling.
    for first_dials in [false, true] {
        let work = tempfile::tempdir().unwrap();
        let owner = device("Alpha").await;
        let (ds, places, files, id) = full_group(&owner, &["Beta"], work.path()).await;
        let (joiner, jp) = (&ds[0], &places[0]);
        // (The joiner dials the owner.)
        let ((a, ap), (b, bp)) = if first_dials { ((joiner, jp), (&owner, &files)) } else { ((&owner, &files), (joiner, jp)) };
        // A pauses; B changes x (A drops it); B pauses; A resumes; B resumes and changes y.
        a.h.set_paused(&id, true).await.unwrap();
        change(&b.h, &id, bp, "x.txt");
        tokio::time::sleep(Duration::from_millis(800)).await;
        b.h.set_paused(&id, true).await.unwrap();
        a.h.set_paused(&id, false).await.unwrap();
        tokio::time::sleep(Duration::from_millis(800)).await;
        b.h.set_paused(&id, false).await.unwrap();
        change(&b.h, &id, bp, "y.txt");
        until(30, "x and y at A", || ap.join("x.txt").exists() && ap.join("y.txt").exists()).await;
        // Paused and resumed within a round trip, twice, with changes meanwhile: nothing stalls, nothing is skipped.
        for n in 0..2 {
            a.h.set_paused(&id, true).await.unwrap();
            change(&b.h, &id, bp, &format!("p{n}.txt"));
            a.h.set_paused(&id, false).await.unwrap();
        }
        a.h.set_paused(&id, true).await.unwrap();
        a.h.set_paused(&id, false).await.unwrap();
        change(&b.h, &id, bp, "z.txt");
        until(30, "every change at A", || ["p0.txt", "p1.txt", "z.txt"].iter().all(|n| ap.join(n).exists())).await;
        // And A's changes reach B.
        change(&a.h, &id, ap, "from-a.txt");
        until(30, "A's change at B", || bp.join("from-a.txt").exists()).await;
        owner.h.shutdown().await;
        joiner.h.shutdown().await;
    }
}

/// `d` started again on its state (a new session with every peer), offering `features`.
async fn again(d: Device, name: &str, features: u64) -> Device {
    d.h.shutdown().await;
    let state = d._state;
    let secrets = Arc::new(FileSecrets::new(state.path().join("secrets")));
    let mut opts = Options::new(state.path().to_path_buf(), "Seedwell test".into(), secrets);
    opts.default_device_name = name.into();
    opts.bind = IpAddr::V4(Ipv4Addr::LOCALHOST);
    opts.lan_discovery = false;
    opts.features = features;
    Device { h: SyncHandle::start(opts).await.unwrap(), _state: state }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_closed_while_a_session_is_set_up_links_once_it_opens() {
    for features in [seedwell_sync_proto::msg::FEATURES, FEATURES_0_1_11] {
        // Review 12, #1: A's core is held while B dials (A's answer waits on it); A pauses meanwhile, B writes x, A
        // resumes, B writes y. Both arrive.
        let work = tempfile::tempdir().unwrap();
        let a = device("Alpha").await;
        let (mut ds, places, files, id) = full_group(&a, &["Beta"], work.path()).await;
        let bp = places[0].clone();
        let b = ds.remove(0);
        b.h.shutdown().await;
        a.h.test_lock_core(&id, Duration::from_secs(6));
        let b = again(b, "Beta", features).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        a.h.set_paused(&id, true).await.unwrap();
        change(&b.h, &id, &bp, "x.txt");
        tokio::time::sleep(Duration::from_secs(7)).await;
        a.h.set_paused(&id, false).await.unwrap();
        change(&b.h, &id, &bp, "y.txt");
        until(40, "x and y at A", || files.join("x.txt").exists() && files.join("y.txt").exists()).await;
        a.h.shutdown().await;
        b.h.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_closed_when_a_peer_dials_links_once_it_opens() {
    for features in [seedwell_sync_proto::msg::FEATURES, FEATURES_0_1_11] {
        // Review 12, #2: A's folder is paused when B dials (B offers it, A leaves it out); B writes x; A resumes: x
        // arrives, and so do later changes both ways.
        let work = tempfile::tempdir().unwrap();
        let a = device("Alpha").await;
        let (mut ds, places, files, id) = full_group(&a, &["Beta"], work.path()).await;
        let bp = places[0].clone();
        // A second folder they share keeps the session up while the first is closed at A.
        let other = work.path().join("Other");
        std::fs::create_dir_all(&other).unwrap();
        let oid: FolderId = a.h.add_folder(other.clone()).await.unwrap().id.parse().unwrap();
        let link = a.h.create_invite(&oid, Role::ReadWrite, 1, 1).unwrap().link;
        ds[0].h.join_folder(&link, work.path().join("Beta's other")).await.unwrap();
        until(30, "B in both folders", || ds[0].h.snapshot().folders.iter().all(|f| f.role.is_some())).await;
        a.h.set_paused(&id, true).await.unwrap();
        let b = again(ds.remove(0), "Beta", features).await;
        until(30, "B connected again", || b.h.snapshot().devices.len() == 1).await;
        change(&b.h, &id, &bp, "x.txt");
        tokio::time::sleep(Duration::from_secs(1)).await;
        a.h.set_paused(&id, false).await.unwrap();
        until(30, "x at A", || files.join("x.txt").exists()).await;
        change(&a.h, &id, &files, "from-a.txt");
        until(30, "A's change at B", || bp.join("from-a.txt").exists()).await;
        a.h.shutdown().await;
        b.h.shutdown().await;
    }
}

/// The owner's folder F (with a.txt) and a second folder G they both have, which keeps sessions up while F is closed;
/// The owner's folder F (with a.txt) and a second folder G they both have, which keeps sessions up while F is closed;
/// the owner, the joiner, the owner's and the joiner's place of F, F's and G's ids. `g_first`: G's id sorts before F's
/// (each device takes them in that order), or after.
async fn two_folders(work: &std::path::Path, g_first: bool) -> (Device, Device, std::path::PathBuf, std::path::PathBuf, FolderId, FolderId) {
    two_folders_with(work, g_first, seedwell_sync_proto::msg::FEATURES, seedwell_sync_proto::msg::FEATURES).await
}

/// [`two_folders`], the owner and the joiner offering these features. (The joiner dials the owner.)
async fn two_folders_with(
    work: &std::path::Path,
    g_first: bool,
    owner: u64,
    joiner: u64,
) -> (Device, Device, std::path::PathBuf, std::path::PathBuf, FolderId, FolderId) {
    let a = device_with("Alpha", owner).await;
    let files = work.join("Owner's");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("a.txt"), b"a").unwrap();
    let id: FolderId = a.h.add_folder(files.clone()).await.unwrap().id.parse().unwrap();
    // G with an id on the asked side of F's (ids are random: one that is not goes again).
    let gid = loop {
        let other = work.join(format!("Other {}", rand_tag()));
        std::fs::create_dir_all(&other).unwrap();
        let gid: FolderId = a.h.add_folder(other).await.unwrap().id.parse().unwrap();
        if (gid.0 < id.0) == g_first {
            break gid;
        }
        a.h.remove_folder(&gid).await.unwrap();
    };
    let b = device_with("Beta", joiner).await;
    let place = work.join("Beta's");
    for (fid, at) in [(id, place.clone()), (gid, work.join("Beta's other"))] {
        let link = a.h.create_invite(&fid, Role::ReadWrite, 1, 1).unwrap().link;
        b.h.join_folder(&link, at).await.unwrap();
        b.h.add_address(&fid, addr(&a)).unwrap();
    }
    until(30, "B in both folders, with a.txt", || place.join("a.txt").exists() && b.h.snapshot().folders.iter().all(|f| f.role.is_some())).await;
    (a, b, files, place, id, gid)
}

fn rand_tag() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_that_opens_while_a_session_is_set_up_links_on_it() {
    // Both orders of the two folders (each device takes them in id order: F before G, or after).
    for g_first in [true, false] {
        // Review 13, the listener: A's F is paused when B dials; A's answer waits 6 s on G's core; F resumes 2 s into
        // that. Then B's change of F reaches A, and A's reaches B.
        let work = tempfile::tempdir().unwrap();
        let (a, b, af, bf, id, gid) = two_folders(work.path(), g_first).await;
        a.h.set_paused(&id, true).await.unwrap();
        b.h.shutdown().await;
        let b = Device { h: device_at("Beta", b._state.path()).await, _state: b._state };
        let _ = &b;
        a.h.test_lock_core(&gid, Duration::from_secs(6));
        tokio::time::sleep(Duration::from_secs(2)).await;
        a.h.set_paused(&id, false).await.unwrap();
        change(&b.h, &id, &bf, "x.txt");
        until(40, "x at A", || af.join("x.txt").exists()).await;
        change(&a.h, &id, &af, "from-a.txt");
        until(30, "A's change at B", || bf.join("from-a.txt").exists()).await;
        a.h.shutdown().await;
        b.h.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_that_opens_while_its_session_is_dialled_links_on_it() {
    // Both orders of the two folders (each device takes them in id order: F before G, or after).
    for g_first in [true, false] {
        // Review 13, the dialer: B's F is paused; A starts again, B dials it, B's Join waits 6 s on G's core; F resumes
        // at B 2 s into that.
        let work = tempfile::tempdir().unwrap();
        let (a, b, af, bf, id, gid) = two_folders(work.path(), g_first).await;
        b.h.set_paused(&id, true).await.unwrap();
        let a = again(a, "Alpha", seedwell_sync_proto::msg::FEATURES).await;
        b.h.test_lock_core(&gid, Duration::from_secs(6));
        tokio::time::sleep(Duration::from_secs(2)).await;
        b.h.set_paused(&id, false).await.unwrap();
        change(&a.h, &id, &af, "y.txt");
        until(40, "y at B", || bf.join("y.txt").exists()).await;
        change(&b.h, &id, &bf, "from-b.txt");
        until(30, "B's change at A", || af.join("from-b.txt").exists()).await;
        a.h.shutdown().await;
        b.h.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_opened_while_connected_links_without_starting_the_session_anew() {
    // Review 15, #4: a folder opened while connected is offered once per session (a second offer would read as the
    // folder opened again and start the session anew).
    let work = tempfile::tempdir().unwrap();
    let (a, b, _af, _bf, _id, _gid) = two_folders(work.path(), true).await;
    let sessions = (a.h.test_sessions(), b.h.test_sessions());
    let h = work.path().join("Third");
    std::fs::create_dir_all(&h).unwrap();
    std::fs::write(h.join("h.txt"), b"h").unwrap();
    let hid: FolderId = a.h.add_folder(h.clone()).await.unwrap().id.parse().unwrap();
    let link = a.h.create_invite(&hid, Role::ReadWrite, 1, 1).unwrap().link;
    let bh = work.path().join("Beta's third");
    b.h.join_folder(&link, bh.clone()).await.unwrap();
    // Opened again and again meanwhile (each opening offers it where it is not in our Join yet).
    for _ in 0..3 {
        a.h.set_paused(&hid, false).await.unwrap();
        b.h.set_paused(&hid, false).await.unwrap();
    }
    until(30, "the third folder at B", || bh.join("h.txt").exists()).await;
    change(&b.h, &hid, &bh, "from-b.txt");
    until(30, "back at A", || h.join("from-b.txt").exists()).await;
    assert_eq!((a.h.test_sessions(), b.h.test_sessions()), sessions, "no session started anew");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_left_out_of_our_answer_is_never_linked() {
    // Review 14, #1: B dials A; A's answer reaches F only after G (whose core is held 6 s), and F is paused by then:
    // F is not in A's Join. A's session waits 4 s more before it is up; F resumes meanwhile. F must not be linked
    // on that session (B never linked it): the session starts anew, and B's change of F reaches A.
    // One session only while it is set up: B dials once, A not at all (no other attempt can make up for it).
    let work = tempfile::tempdir().unwrap();
    let (a, b, af, bf, id, gid) = two_folders(work.path(), true).await;
    a.h.test_dials_left(Some(0));
    b.h.shutdown().await;
    a.h.test_lock_core(&gid, Duration::from_secs(6));
    a.h.test_setup_wait(Duration::from_secs(4));
    let b = {
        let state = b._state;
        let secrets = Arc::new(FileSecrets::new(state.path().join("secrets")));
        let mut opts = Options::new(state.path().to_path_buf(), "Seedwell test".into(), secrets);
        opts.default_device_name = "Beta".into();
        opts.bind = IpAddr::V4(Ipv4Addr::LOCALHOST);
        opts.lan_discovery = false;
        opts.dials = Some(1);
        Device { h: SyncHandle::start(opts).await.unwrap(), _state: state }
    };
    tokio::time::sleep(Duration::from_secs(1)).await;
    a.h.set_paused(&id, true).await.unwrap();
    tokio::time::sleep(Duration::from_secs(6)).await;
    a.h.set_paused(&id, false).await.unwrap();
    a.h.test_setup_wait(Duration::ZERO);
    tokio::time::sleep(Duration::from_secs(4)).await;
    // That session is up. B may dial again (to start a session anew, if one ends).
    b.h.test_dials_left(None);
    change(&b.h, &id, &bf, "x.txt");
    until(40, "x at A", || af.join("x.txt").exists()).await;
    change(&a.h, &id, &af, "from-a.txt");
    until(30, "A's change at B", || bf.join("from-a.txt").exists()).await;
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_folder_an_earlier_build_named_links_once_it_opens() {
    // Final review, #1: X's F is held back at start (a move cut off, its disk away), so not open and not stopped
    // either; P (0.1.11) dials X and names F. Once X's disk is back and F opens, P's changes of F reach X.
    let work = tempfile::tempdir().unwrap();
    let (p, x, pf, xf, id, _gid) = two_folders_with(work.path(), true, FEATURES_0_1_11, seedwell_sync_proto::msg::FEATURES).await;
    x.h.shutdown().await;
    let to = work.path().join("Moved");
    mark(&to);
    let unmounted = work.path().join("unmounted");
    std::fs::rename(&xf, &unmounted).unwrap();
    let text = |p: &std::path::Path| format!("{:?}", p.display().to_string());
    std::fs::write(x._state.path().join("sync").join(format!("{id}.journal")), format!(r#"{{"kind":"move","from":{},"to":{},"copied":false}}"#, text(&xf), text(&to))).unwrap();
    // X starts again (on a new port) and dials nobody: P dials it.
    let x = {
        let state = x._state;
        let secrets = Arc::new(FileSecrets::new(state.path().join("secrets")));
        let mut opts = Options::new(state.path().to_path_buf(), "Seedwell test".into(), secrets);
        opts.default_device_name = "Beta".into();
        opts.bind = IpAddr::V4(Ipv4Addr::LOCALHOST);
        opts.lan_discovery = false;
        opts.dials = Some(0);
        opts.held_retry = Duration::from_secs(3600);
        Device { h: SyncHandle::start(opts).await.unwrap(), _state: state }
    };
    assert!(x.h.snapshot().folders.iter().any(|f| f.state == FolderState::Missing), "F held back");
    p.h.add_address(&id, addr(&x)).unwrap();
    until(30, "P connected to X", || p.h.snapshot().devices.len() == 1).await;
    // The disk is back: the move is undone and F opens.
    std::fs::rename(&unmounted, &xf).unwrap();
    x.h.volumes_changed().await;
    until(30, "F open at X", || x.h.snapshot().folders.iter().all(|f| f.state != FolderState::Missing)).await;
    change(&p.h, &id, &pf, "x.txt");
    until(40, "P's change at X", || xf.join("x.txt").exists()).await;
    p.h.shutdown().await;
    x.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_an_earlier_build_offers_later_is_answered() {
    // Review 14, #2: P plays 0.1.11 and owns F and G. F is paused at P when A dials: A's Join names F, P's answer
    // does not. P resumes F (an earlier build offers nothing then) and moves it: its Join offers F, and waits for
    // ours. A answers; then A's change of F reaches P.
    let work = tempfile::tempdir().unwrap();
    let (p, a, pf, af, id, _gid) = two_folders_with(work.path(), true, FEATURES_0_1_11, seedwell_sync_proto::msg::FEATURES).await;
    p.h.set_paused(&id, true).await.unwrap();
    // A dials P (P starts again while A is away: its own dial fails and waits).
    a.h.shutdown().await;
    let p = again(p, "Alpha", FEATURES_0_1_11).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let a = again(a, "Beta", seedwell_sync_proto::msg::FEATURES).await;
    // (P listens on a new port now.)
    a.h.add_address(&id, addr(&p)).unwrap();
    until(30, "A connected", || a.h.snapshot().devices.len() == 1).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let sessions = a.h.test_sessions();
    p.h.set_paused(&id, false).await.unwrap();
    let moved = work.path().join("P's moved");
    p.h.move_folder(&id, moved.clone()).await.unwrap();
    let _ = pf;
    change(&a.h, &id, &af, "x.txt");
    until(40, "x at P", || moved.join("x.txt").exists()).await;
    // Its answer to our answer is no reopening: the session never started anew.
    assert_eq!(a.h.test_sessions(), sessions, "a session started anew");
    p.h.shutdown().await;
    a.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_an_earlier_build_opens_again_is_taken_from_the_start_of_its_gap() {
    // Review 13, #2: P plays 0.1.11 and moves F (closed 3 s; its Join comes on the same session after). What A
    // changed meanwhile reaches P.
    let work = tempfile::tempdir().unwrap();
    let a = device("Alpha").await;
    let files = work.path().join("Owner's");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("a.txt"), b"a").unwrap();
    let id: FolderId = a.h.add_folder(files.clone()).await.unwrap().id.parse().unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let p = device_with("Old", FEATURES_0_1_11).await;
    let (place, moved) = (work.path().join("P"), work.path().join("P moved"));
    p.h.join_folder(&link, place.clone()).await.unwrap();
    p.h.add_address(&id, addr(&a)).unwrap();
    until(30, "P has a.txt", || place.join("a.txt").exists()).await;
    p.h.test_reopen_wait(Duration::from_secs(3));
    let h = p.h.clone();
    let moving = tokio::spawn(async move { h.move_folder(&id, moved).await });
    tokio::time::sleep(Duration::from_millis(800)).await;
    change(&a.h, &id, &files, "x.txt");
    moving.await.unwrap().unwrap();
    let moved = work.path().join("P moved");
    until(30, "x at P", || moved.join("x.txt").exists()).await;
    a.h.shutdown().await;
    p.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pause_with_two_peers_takes_both_ones_changes_after() {
    let work = tempfile::tempdir().unwrap();
    let a = device("Alpha").await;
    let (ds, places, files, id) = full_group(&a, &["Beta", "Gamma"], work.path()).await;
    a.h.set_paused(&id, true).await.unwrap();
    change(&ds[0].h, &id, &places[0], "from-b.txt");
    change(&ds[1].h, &id, &places[1], "from-c.txt");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!files.join("from-b.txt").exists() && !files.join("from-c.txt").exists(), "paused: nothing taken");
    a.h.set_paused(&id, false).await.unwrap();
    until(30, "both changes at A", || files.join("from-b.txt").exists() && files.join("from-c.txt").exists()).await;
    a.h.shutdown().await;
    for d in ds {
        d.h.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_sent_between_resume_and_the_new_session_arrives_by_the_new_one() {
    let work = tempfile::tempdir().unwrap();
    let a = device("Alpha").await;
    let (ds, places, files, id) = full_group(&a, &["Beta"], work.path()).await;
    let (b, bp) = (&ds[0], &places[0]);
    a.h.set_paused(&id, true).await.unwrap();
    change(&b.h, &id, bp, "x.txt");
    // Resumed, but the session starts anew only 3 s later: what B sends meanwhile on the old one is not taken.
    a.h.test_reopen_wait(Duration::from_secs(3));
    // The call returns once the folder is resumed: the sessions start anew in the background.
    let t = Instant::now();
    a.h.set_paused(&id, false).await.unwrap();
    assert!(t.elapsed() < Duration::from_secs(1), "resuming waited on the network: {:?}", t.elapsed());
    tokio::time::sleep(Duration::from_millis(500)).await;
    change(&b.h, &id, bp, "y.txt");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!files.join("x.txt").exists() && !files.join("y.txt").exists(), "nothing of the stale session");
    until(30, "both at A by the new session", || files.join("x.txt").exists() && files.join("y.txt").exists()).await;
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_earlier_build_is_never_asked_what_it_cannot_answer() {
    let (a, b, _fa, _fb, id) = pair_with(Role::ReadWrite, FEATURES_0_1_11).await;
    b.h.od_fetch(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap();
    b.h.test_hold_wait(Duration::from_secs(5));
    let t = Instant::now();
    // A is the only holder, and does not know the questions: refused at once, not after waiting.
    let e = b.h.od_rename(&id, "big.bin", "moved.bin").await.unwrap_err();
    assert!(e.to_string().contains(seedwell_sync::folder::RENAME_NEEDS_HOLDER), "{e}");
    let ev = b.h.od_evict(&id, "docs/a.txt").await.unwrap();
    assert_eq!((ev.files, ev.kept), (0, 1), "{ev:?}");
    assert!(t.elapsed() < Duration::from_secs(3), "nothing waited for an answer: {:?}", t.elapsed());
    assert_eq!(b.h.test_renames_waiting() + b.h.test_holds_waiting(), 0);
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rename_the_holder_cannot_start_in_time_is_refused_and_never_happens() {
    let (a, b, fa, _fb, id) = pair().await;
    b.h.test_hold_wait(Duration::from_secs(1));
    // A's core is held 4 s (a long pull): A says it is busy within the second, and never renames later.
    a.h.test_lock_core(&id, Duration::from_secs(4));
    let e = b.h.od_rename(&id, "big.bin", "moved.bin").await.unwrap_err();
    assert!(e.to_string().contains("busy"), "{e}");
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(fa.path().join("big.bin").exists() && !fa.path().join("moved.bin").exists(), "never renamed later");
    assert!(b.h.od_item_at(&id, "big.bin").unwrap().is_some() && b.h.od_item_at(&id, "moved.bin").unwrap().is_none());
    // Held for less than the time to live: renamed, and B reports it.
    a.h.test_lock_core(&id, Duration::from_millis(300));
    assert_eq!(b.h.od_rename(&id, "big.bin", "moved.bin").await.unwrap(), 1);
    assert!(fa.path().join("moved.bin").exists() && !fa.path().join("big.bin").exists());
    assert!(b.h.od_item_at(&id, "moved.bin").unwrap().is_some());
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rename_without_the_files_needs_a_device_that_has_them() {
    let (a, b, fa, _fb, id) = pair().await;
    let renames = |h: &SyncHandle| h.test_renames_waiting();
    // A is an earlier Seedwell (it leaves the request unanswered): refused, nothing renamed.
    a.h.test_silent_ondemand(true);
    b.h.test_hold_wait(Duration::from_secs(1));
    let e = b.h.od_rename(&id, "big.bin", "docs/moved.bin").await.unwrap_err();
    assert!(e.to_string().contains("did not answer"), "an outcome not known is no refusal: {e}");
    assert_eq!(renames(&b.h), 0, "the request is forgotten");
    a.h.test_silent_ondemand(false);
    assert!(b.h.od_item_at(&id, "big.bin").unwrap().is_some());
    // A away: refused at once.
    let a_state = a._state;
    a.h.shutdown().await;
    until(30, "B sees A gone", || b.h.snapshot().devices.is_empty()).await;
    let e = b.h.od_rename(&id, "big.bin", "docs/moved.bin").await.unwrap_err();
    assert!(e.to_string().contains(seedwell_sync::folder::RENAME_NEEDS_HOLDER), "{e}");
    assert!(b.h.od_item_at(&id, "big.bin").unwrap().is_some() && b.h.od_item_at(&id, "docs/moved.bin").unwrap().is_none());
    // A back: it makes the rename, as its own change, and the call ends when the result is here.
    let secrets = Arc::new(FileSecrets::new(a_state.path().join("secrets")));
    let mut opts = Options::new(a_state.path().to_path_buf(), "Seedwell test".into(), secrets);
    opts.default_device_name = "Alpha".into();
    opts.bind = IpAddr::V4(Ipv4Addr::LOCALHOST);
    opts.lan_discovery = false;
    let a = SyncHandle::start(opts).await.unwrap();
    b.h.add_address(&id, SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), a.port())).unwrap();
    until(30, "B connected to A again", || b.h.snapshot().devices.len() == 1).await;
    let big = b.h.od_item_at(&id, "big.bin").unwrap().unwrap().id;
    assert_eq!(b.h.od_rename(&id, "big.bin", "docs/moved.bin").await.unwrap(), 1);
    assert_eq!(b.h.od_item_at(&id, "docs/moved.bin").unwrap().unwrap().id, big);
    assert_eq!(read(&fa.path().join("docs/moved.bin")).map(|v| v.len()), Some(2_000_000));
    assert!(!fa.path().join("big.bin").exists());
    assert!(b.h.unavailable(&id).unwrap().is_empty());
    a.shutdown().await;
    b.h.shutdown().await;
}

/// The failures: a device freeing a file answers yes when asked whether it holds it (each lets go relying on the other,
/// and no copy is left); and a free whose caller is dropped stops saying no before its work has run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_holder_freeing_a_file_says_no_and_its_free_ends_with_the_work_not_the_caller() {
    let (a, b, _fa, fb, id) = pair().await;
    let c = device("Gamma").await;
    let fc = tempfile::tempdir().unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    c.h.join_folder_on_demand(&link, fc.path().join("Shared")).await.unwrap();
    c.h.add_address(&id, addr(&a)).unwrap();
    c.h.add_address(&id, addr(&b)).unwrap();
    let src = fb.path().join("x.txt");
    std::fs::write(&src, b"two copies").unwrap();
    b.h.od_write(&id, "x.txt", &src, None).await.unwrap();
    until(30, "C lists it", || c.h.od_item_at(&id, "x.txt").ok().flatten().is_some()).await;
    c.h.od_fetch(&id, "x.txt", Duration::from_secs(30)).await.unwrap();
    a.h.shutdown().await;
    until(30, "B and C connected, A gone", || b.h.snapshot().devices.len() == 1 && c.h.snapshot().devices.len() == 1).await;
    // And each knows the other holds it, so a free on either asks the other. Without this wait, a free that knew of no
    // other copy asked nobody and was over at once, and "the higher is freeing it" was never seen (PC 2026-11-06, and
    // here 1 run of 240 under load: its index entry for the file had not come yet).
    until_asks(&b, &id, "x.txt", "Gamma").await;
    until_asks(&c, &id, "x.txt", "Beta").await;
    // The higher is freeing x.txt (it asked the lower, who does not answer); asked meanwhile by the lower, it says no.
    // The higher one: its answer to the lower would be yes, but for its own free in progress.
    let (lo, hi) = if b.h.device_id().short().0 > c.h.device_id().short().0 { (&c, &b) } else { (&b, &c) };
    lo.h.test_silent_ondemand(true);
    hi.h.test_hold_wait(Duration::from_secs(1));
    // Its free is run here, not spawned: once its question is out it is left waiting (not polled) while the lower asks,
    // so it is freeing for as long as that takes, however slow the machine.
    let mut freeing = Box::pin(hi.h.od_evict(&id, "x.txt"));
    drive_until(&mut freeing, "the higher asked the lower", || hi.h.test_holds_waiting() == 1).await;
    assert_eq!(hi.h.test_freeing(&id), 1, "freeing from before its question");
    // (Ends with the higher's answer: the wait is only the limit.)
    lo.h.test_hold_wait(Duration::from_secs(30));
    let e = lo.h.od_evict(&id, "x.txt").await.unwrap();
    assert_eq!(e.files, 0, "the other is freeing it: no: {e:?}");
    let e = freeing.await.unwrap();
    assert_eq!(e.files, 0, "the lower did not answer: the higher keeps its copy: {e:?}");
    assert_eq!(hi.h.test_freeing(&id), 0);
    // A caller dropped while the free waits for the core (after asking): the free still runs, and ends with it.
    // (Boxed, so that dropping it drops the call itself, and what it held: `pin!` would keep it until the test ends.)
    let mut evict = Box::pin(hi.h.od_evict(&id, "x.txt"));
    drive_until(&mut evict, "the higher asked again", || hi.h.test_holds_waiting() == 1).await;
    // The core held (as a long pull does) from before its wait ends: the free then waits for it.
    let core = hi.h.test_hold_core(&id).unwrap();
    drive_until(&mut evict, "the wait for an answer is over", || hi.h.test_holds_waiting() == 0).await;
    drop(evict);
    assert_eq!(hi.h.test_freeing(&id), 1, "still freeing: the blocking work has not run yet");
    drop(core);
    until(10, "the free ended with its work", || hi.h.test_freeing(&id) == 0).await;
    b.h.shutdown().await;
    c.h.shutdown().await;
}


#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_whose_original_is_not_there_waits_stopped_never_at_the_partial_copy() {
    for by_timer in [false, true] {
        let (state, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (docs, moved) = (work.path().join("Docs"), work.path().join("Moved"));
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("a.txt"), b"held here").unwrap();
        std::fs::write(docs.join("b.txt"), b"not copied yet").unwrap();
        let h = device_at("Beta", state.path()).await;
        let id: FolderId = h.add_folder(docs.clone()).await.unwrap().id.parse().unwrap();
        until(30, "scanned", || h.snapshot().folders[0].files == 2).await;
        h.shutdown().await;
        // Cut off while copying to another volume; then the original's disk is not mounted at the start.
        std::fs::create_dir_all(&moved).unwrap();
        mark(&moved);
        std::fs::copy(docs.join("a.txt"), moved.join("a.txt")).unwrap();
        let unmounted = work.path().join("unmounted");
        std::fs::rename(&docs, &unmounted).unwrap();
        let text = |p: &std::path::Path| format!("{:?}", p.display().to_string());
        let journal = state.path().join("sync").join(format!("{id}.journal"));
        std::fs::write(&journal, format!(r#"{{"kind":"move","from":{},"to":{},"copied":false}}"#, text(&docs), text(&moved))).unwrap();
        let every = if by_timer { Duration::from_millis(300) } else { Duration::from_secs(3600) };
        let h = device_retrying("Beta", state.path(), every).await;
        // Held back: not opened at either end, and shown as missing, with why.
        let f = h.snapshot().folders[0].clone();
        assert_eq!((f.state.clone(), f.path.as_str()), (FolderState::Missing, docs.to_str().unwrap()));
        assert!(f.error.as_deref().is_some_and(|e| e.starts_with("Waiting for the disk with its original files")), "{f:?}");
        assert!(journal.exists() && moved.join(".seedwell/partial-copy").exists());
        h.volumes_changed().await;
        assert_eq!(h.snapshot().folders[0].state, FolderState::Missing, "still not there");
        // The disk is back: undone without a restart (the app says a disk was mounted; a daemon tries on its timer),
        // the folder where it was, whole.
        std::fs::rename(&unmounted, &docs).unwrap();
        if !by_timer {
            h.volumes_changed().await;
        }
        until(10, "the folder runs again", || h.snapshot().folders.first().is_some_and(|f| f.state != FolderState::Missing)).await;
        assert_eq!(h.snapshot().folders[0].path, docs.display().to_string());
        assert!(!moved.exists() && !journal.exists());
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(read(&docs.join("b.txt")).as_deref(), Some(&b"not copied yet"[..]));
        h.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removed_device_holds_nothing_for_the_others_and_an_offline_one_still_does() {
    let owner = device("Owner").await;
    let (files, joiner_state, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(files.path().join("a.txt"), b"a").unwrap();
    std::fs::write(files.path().join("b.txt"), b"b").unwrap();
    let place = work.path().join("Joined");
    let (j, id) = joined_full(&owner, files.path(), joiner_state.path(), &place).await;
    let only = |h: &SyncHandle| h.only_here(&id).unwrap();
    until(30, "the owner knows the joiner holds them", || only(&owner.h) == 0).await;
    let joiner = j.device_id();
    // Offline: still a holder.
    j.shutdown().await;
    until(30, "the joiner gone", || owner.h.snapshot().devices.is_empty()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(only(&owner.h), 0, "an offline member still holds them");
    // Removed: no holder any more; the owner's files and versions as they were.
    let before = owner.h.snapshot().folders[0].files;
    owner.h.remove_device(&id, &joiner).unwrap();
    until(30, "the removed device no holder", || only(&owner.h) == 2).await;
    assert_eq!(owner.h.snapshot().folders[0].files, before);
    assert_eq!(read(&files.path().join("a.txt")).as_deref(), Some(&b"a"[..]));
    owner.h.shutdown().await;
}

/// A full folder joined by `name` from `owner`, at `place`, with the owner's files there; the joining device runs on
/// `state` (to start it again on it). Returns the joiner, the folder id.
async fn joined_full(owner: &Device, files: &std::path::Path, state: &std::path::Path, place: &std::path::Path) -> (SyncHandle, FolderId) {
    let st = owner.h.add_folder(files.to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    let link = owner.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let h = device_at("Alpha", state).await;
    h.join_folder(&link, place.to_path_buf()).await.unwrap();
    h.add_address(&id, addr(owner)).unwrap();
    until(30, "the joiner has the files", || place.join("b.txt").exists()).await;
    (h, id)
}

/// The joiner's folder held back: a move cut off while copying to another volume, its original's disk unmounted.
async fn held_back(h: SyncHandle, id: &FolderId, state: &std::path::Path, place: &std::path::Path, to: &std::path::Path) -> (SyncHandle, std::path::PathBuf) {
    h.shutdown().await;
    std::fs::create_dir_all(to).unwrap();
    mark(to);
    let unmounted = place.with_file_name("unmounted");
    std::fs::rename(place, &unmounted).unwrap();
    let text = |p: &std::path::Path| format!("{:?}", p.display().to_string());
    std::fs::write(state.join("sync").join(format!("{id}.journal")), format!(r#"{{"kind":"move","from":{},"to":{},"copied":false}}"#, text(place), text(to))).unwrap();
    let h = device_at("Alpha", state).await;
    assert_eq!(h.snapshot().folders[0].state, FolderState::Missing);
    (h, unmounted)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_folder_is_never_joined_again_changed_or_resurrected_and_its_removal_deletes_nothing() {
    let owner = device("Owner").await;
    let (files, work, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(files.path().join("a.txt"), b"a").unwrap();
    std::fs::write(files.path().join("b.txt"), b"b").unwrap();
    let (place, to) = (work.path().join("Docs"), work.path().join("Moved"));
    let (h, id) = joined_full(&owner, files.path(), state.path(), &place).await;
    let (h, unmounted) = held_back(h, &id, state.path(), &place, &to).await;
    // Joined again at another place: refused (it would reuse the index there, and the scan delete everything).
    let link = owner.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let e = h.join_folder(&link, work.path().join("Docs 2")).await.unwrap_err();
    assert!(e.to_string().contains("already synced"), "{e}");
    // Moved, renamed, switched: refused while it waits.
    assert!(h.move_folder(&id, work.path().join("Else")).await.unwrap_err().to_string().contains("waiting for the disk"));
    assert!(h.rename_folder(&id, "Papers").await.is_err());
    assert!(h.set_on_demand(&id, true, None).await.is_err());
    // Removed: forgotten, its journal gone, nothing on disk touched, never started again by a retry.
    let at = h.remove_folder(&id).await.unwrap();
    assert_eq!(at, place);
    assert!(h.snapshot().folders.is_empty());
    assert!(!state.path().join("sync").join(format!("{id}.journal")).exists());
    assert!(to.join(".seedwell/partial-copy").exists() && read(&unmounted.join("a.txt")).as_deref() == Some(&b"a"[..]));
    std::fs::rename(&unmounted, &place).unwrap();
    h.volumes_changed().await;
    assert!(h.snapshot().folders.is_empty(), "not started again");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(read(&files.path().join("a.txt")).as_deref(), Some(&b"a"[..]), "nothing deleted at the owner");
    assert_eq!(read(&files.path().join("b.txt")).as_deref(), Some(&b"b"[..]));
    h.shutdown().await;
    owner.h.shutdown().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_that_fails_for_another_reason_is_shown_in_error_and_not_retried() {
    use std::os::unix::fs::PermissionsExt;
    let (state, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (docs, moved) = (work.path().join("Docs"), work.path().join("Moved"));
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("a.txt"), b"held here").unwrap();
    let h = device_at("Beta", state.path()).await;
    let id: FolderId = h.add_folder(docs.clone()).await.unwrap().id.parse().unwrap();
    h.shutdown().await;
    // A partial copy that cannot be removed (a folder in it that cannot be written), the original there.
    std::fs::create_dir_all(moved.join("sub")).unwrap();
    mark(&moved);
    std::fs::write(moved.join("sub/x"), b"x").unwrap();
    std::fs::set_permissions(moved.join("sub"), std::fs::Permissions::from_mode(0o555)).unwrap();
    let text = |p: &std::path::Path| format!("{:?}", p.display().to_string());
    let journal = state.path().join("sync").join(format!("{id}.journal"));
    std::fs::write(&journal, format!(r#"{{"kind":"move","from":{},"to":{},"copied":false}}"#, text(&docs), text(&moved))).unwrap();
    let h = device_retrying("Beta", state.path(), Duration::from_millis(200)).await;
    let f = h.snapshot().folders[0].clone();
    assert_eq!(f.state, FolderState::Error, "{f:?}");
    assert!(f.error.as_deref().is_some_and(|e| e.contains("could not be finished")), "{f:?}");
    // Fixed by hand meanwhile: the timer does not retry it (no copy-and-discard loop); the next start does.
    std::fs::set_permissions(moved.join("sub"), std::fs::Permissions::from_mode(0o755)).unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(h.snapshot().folders[0].state, FolderState::Error);
    assert!(journal.exists());
    h.shutdown().await;
    let h = device_at("Beta", state.path()).await;
    assert_ne!(h.snapshot().folders[0].state, FolderState::Error);
    assert!(!moved.exists() && !journal.exists());
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_unavailable_list_never_waits_for_a_folders_core() {
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.test_lock_core(&id, Duration::from_secs(2));
    let t = Instant::now();
    assert!(b.h.unavailable(&id).unwrap().is_empty());
    assert!(t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// Detaches a disk image mounted for a test, also when the test fails.
#[cfg(target_os = "macos")]
struct Mounted(std::path::PathBuf);

#[cfg(target_os = "macos")]
impl Drop for Mounted {
    fn drop(&mut self) {
        let _ = std::process::Command::new("hdiutil").arg("detach").arg(&self.0).arg("-force").output();
    }
}

/// A case-sensitive APFS volume under `work` (a sparse image, mounted there), or `None` where this system cannot make
/// one (a sandbox without hdiutil).
#[cfg(target_os = "macos")]
fn case_sensitive_volume(work: &std::path::Path) -> Option<Mounted> {
    volume(work, "Case-sensitive APFS", "cs")
}

/// A volume of the file system `fs` (as `hdiutil create -fs` names it) under `work`, mounted at `work/<name>`.
#[cfg(target_os = "macos")]
fn volume(work: &std::path::Path, fs: &str, name: &str) -> Option<Mounted> {
    let (img, at) = (work.join(format!("{name}-image")), work.join(name));
    let Ok(made) = std::process::Command::new("hdiutil")
        .args(["create", "-size", "64m", "-fs", fs, "-type", "SPARSE", "-volname", "SeedwellTest"])
        .arg(&img)
        .output()
    else {
        eprintln!("SKIPPED (no disk image here): hdiutil cannot run");
        return None;
    };
    if !made.status.success() {
        eprintln!("SKIPPED (no disk image here): hdiutil create failed: {}", String::from_utf8_lossy(&made.stderr));
        return None;
    }
    std::fs::create_dir_all(&at).ok()?;
    let attached = std::process::Command::new("hdiutil")
        .args(["attach", "-nobrowse", "-mountpoint"])
        .arg(&at)
        .arg(img.with_extension("sparseimage"))
        .output()
        .ok()?;
    if !attached.status.success() {
        eprintln!("SKIPPED (no disk image here): hdiutil attach failed: {}", String::from_utf8_lossy(&attached.stderr));
        return None;
    }
    Some(Mounted(at))
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_onto_a_volume_that_folds_case_never_merges_two_files_into_one() {
    // Review 14, #7 (data loss on master): a folder on a case-sensitive volume holding Notes.txt and notes.txt, moved
    // to this Mac's case-insensitive volume, would copy one over the other and delete the original.
    let work = tempfile::tempdir().unwrap();
    let Some(cs) = case_sensitive_volume(work.path()) else { return };
    let src = cs.0.join("Notes folder");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("Notes.txt"), b"upper").unwrap();
    std::fs::write(src.join("notes.txt"), b"lower").unwrap();
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let id: FolderId = a.h.add_folder(src.clone()).await.unwrap().id.parse().unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let bp = cs.0.join("Beta's");
    b.h.join_folder(&link, bp.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "B has both", || bp.join("Notes.txt").exists() && bp.join("notes.txt").exists()).await;

    // Refused, naming both; nothing deleted, nothing left at the target.
    let to = work.path().join("Moved");
    let e = a.h.move_folder(&id, to.clone()).await.unwrap_err().to_string();
    assert!(e.contains("Notes.txt") && e.contains("notes.txt"), "{e}");
    assert_eq!(read(&src.join("Notes.txt")).as_deref(), Some(&b"upper"[..]));
    assert_eq!(read(&src.join("notes.txt")).as_deref(), Some(&b"lower"[..]));
    assert!(!to.exists());
    // And the folder syncs on where it is.
    change(&a.h, &id, &src, "after.txt");
    until(30, "a change after it reaches B", || bp.join("after.txt").exists()).await;

    // The other way (onto the case-sensitive volume) is fine.
    let plain = work.path().join("Plain");
    std::fs::create_dir_all(&plain).unwrap();
    std::fs::write(plain.join("a.txt"), b"a").unwrap();
    let pid: FolderId = a.h.add_folder(plain.clone()).await.unwrap().id.parse().unwrap();
    let there = cs.0.join("Plain moved");
    a.h.move_folder(&pid, there.clone()).await.unwrap();
    assert_eq!(read(&there.join("a.txt")).as_deref(), Some(&b"a"[..]));
    assert!(!plain.exists());
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_onto_a_volume_that_stores_names_in_another_form_works() {
    // Review 15, #1: HFS+ keeps names in NFD; a folder with "Måke.txt" (NFC) moved there is copied whole and moves.
    let work = tempfile::tempdir().unwrap();
    let Some(hfs) = volume(work.path(), "HFS+", "hfs") else { return };
    let src = work.path().join("Forms");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("M\u{e5}ke.txt"), b"form").unwrap();
    let a = device("Alpha").await;
    let id: FolderId = a.h.add_folder(src.clone()).await.unwrap().id.parse().unwrap();
    let to = hfs.0.join("Forms moved");
    a.h.move_folder(&id, to.clone()).await.unwrap();
    let names: Vec<String> = std::fs::read_dir(&to).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| !n.starts_with('.')).collect();
    assert_eq!(names.len(), 1, "{names:?}");
    assert_eq!(std::fs::read(to.join(&names[0])).unwrap(), b"form");
    assert!(!src.exists());
    a.h.shutdown().await;
}

/// What the host was asked (the Mac's File Provider: its domain goes before a folder is removed or switched to full).
#[derive(Default)]
struct Hook {
    calls: std::sync::Mutex<Vec<String>>,
    refuse: std::sync::atomic::AtomicBool,
}

impl seedwell_sync_net::OnDemandHost for Hook {
    fn release(&self, folder: &str, name: &str, place: &std::path::Path) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("release {folder} {name} {}", place.display()));
        if self.refuse.load(std::sync::atomic::Ordering::Relaxed) { Err("the Finder said no".into()) } else { Ok(()) }
    }
    fn settled(&self, folder: &str) {
        self.calls.lock().unwrap().push(format!("settled {folder}"));
    }
}

/// Whoever asks (the app, the control socket, an agent), an on-demand folder is let go of by its host before it is
/// removed or switched to full, after the checks that need no host; a host that cannot refuses it, and nothing
/// changes. Once over, the host hears so. With no host (a headless daemon), it goes on as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_host_lets_go_of_a_folder_before_it_is_removed_or_switched() {
    let (a, b, _fa, fb, id) = pair().await;
    let hook = Arc::new(Hook::default());
    b.h.set_on_demand_host(Some(hook.clone()));
    let place = fb.path().join("Shared");
    // A switch the core refuses by itself (its place is not free) never asks the host.
    std::fs::create_dir_all(fb.path().join("Taken")).unwrap();
    std::fs::write(fb.path().join("Taken/x"), b"x").unwrap();
    assert!(b.h.set_on_demand(&id, false, Some(fb.path().join("Taken"))).await.is_err());
    assert!(hook.calls.lock().unwrap().is_empty(), "checked first");
    // The host cannot: nothing changes.
    hook.refuse.store(true, std::sync::atomic::Ordering::Relaxed);
    let e = b.h.remove_folder(&id).await.unwrap_err().to_string();
    assert!(e.contains("the Finder said no"), "{e}");
    assert!(b.h.od_item_at(&id, "docs/a.txt").unwrap().is_some(), "still on demand");
    assert!(b.h.set_on_demand(&id, false, None).await.is_err());
    assert_eq!(hook.calls.lock().unwrap().len(), 2);
    // It can: released first, settled after.
    hook.refuse.store(false, std::sync::atomic::Ordering::Relaxed);
    hook.calls.lock().unwrap().clear();
    let back = fb.path().join("Back");
    b.h.set_on_demand(&id, false, Some(back.clone())).await.unwrap();
    let calls = hook.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls[0].starts_with(&format!("release {id} Shared {}", place.display())), "{calls:?}");
    assert_eq!(calls[1], format!("settled {id}"));
    // A full folder is removed without asking.
    hook.calls.lock().unwrap().clear();
    b.h.remove_folder(&id).await.unwrap();
    assert!(hook.calls.lock().unwrap().is_empty());
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// A folder's version for the host changes whenever anything below it does, and a delete of the folder carrying the
/// version the host saw is refused when something below changed since (on another device): nothing is deleted then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_changed_below_since_it_was_seen_is_not_deleted() {
    let (a, b, fa, _fb, id) = pair().await;
    let seen = b.h.od_newest_below(&id, "docs").unwrap();
    let before = b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap().content_version;
    // Another device changes a file below.
    std::fs::write(fa.path().join("docs/a.txt"), b"alpha, changed").unwrap();
    a.h.rescan(&id).unwrap();
    until(30, "B has the new version", || b.h.od_item_at(&id, "docs/a.txt").ok().flatten().is_some_and(|i| i.content_version != before)).await;
    let now = b.h.od_newest_below(&id, "docs").unwrap();
    assert!(now > seen, "the folder's version moved");
    let e = b.h.od_delete_seen(&id, "docs", Some(seedwell_sync_net::DeleteSeen::Folder(seen))).await.unwrap_err();
    assert!(matches!(e, seedwell_sync_net::SyncError::OnDemand(seedwell_sync_net::OnDemandError::Changed, _)), "{e}");
    assert!(b.h.od_item_at(&id, "docs/a.txt").unwrap().is_some(), "nothing deleted");
    // Seen as it is now: deleted.
    b.h.od_delete_seen(&id, "docs", Some(seedwell_sync_net::DeleteSeen::Folder(now))).await.unwrap();
    assert!(b.h.od_item_at(&id, "docs").unwrap().is_none());
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// Whether a folder is configured (and on demand) is read from the configuration, whether it runs or not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_is_configured_until_it_is_removed() {
    let (a, b, _fa, _fb, id) = pair().await;
    assert_eq!(b.h.configured(&id), Some(true));
    b.h.remove_folder(&id).await.unwrap();
    assert_eq!(b.h.configured(&id), None);
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// A folder of this device added on demand is never opened full first: its files go into the cache before it opens
/// (so no scan holds it busy), and when they cannot, nothing is added and nothing is left behind.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_added_on_demand_is_added_whole_or_not_at_all() {
    use std::os::unix::fs::PermissionsExt;
    let a = device("Alpha").await;
    let work = tempfile::tempdir().unwrap();
    let locked = work.path().join("Locked");
    let docs = locked.join("Docs");
    std::fs::create_dir_all(docs.join("sub")).unwrap();
    std::fs::write(docs.join("sub/a.txt"), b"mine").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let r = a.h.add_folder_on_demand(docs.clone()).await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(r.is_err());
    assert!(a.h.snapshot().folders.is_empty(), "nothing added");
    assert_eq!(read(&docs.join("sub/a.txt")).as_deref(), Some(&b"mine"[..]));
    assert!(!docs.join(".seedwell").exists(), "nothing left behind");
    // Tried again: on demand at once, every file here.
    let st = a.h.add_folder_on_demand(docs.clone()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    assert_eq!(a.h.configured(&id), Some(true));
    assert!(!docs.exists(), "the files are the cache now");
    until(10, "listed", || a.h.od_item_at(&id, "sub/a.txt").ok().flatten().is_some_and(|i| i.state != ItemState::OnlineOnly)).await;
    a.h.shutdown().await;
}

/// Only another device's change below a folder refuses its delete: this device's own (a file deleted first, as
/// `rm -rf` does, a temporary folder made, filled and deleted) never does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn this_devices_own_changes_below_a_folder_do_not_refuse_its_delete() {
    let (a, b, _fa, fb, id) = pair().await;
    let seen = b.h.od_newest_below(&id, "docs").unwrap();
    b.h.od_delete(&id, "docs/a.txt").await.unwrap();
    b.h.od_mkdir(&id, "docs/tmp").await.unwrap();
    let src = fb.path().join("t.bin");
    std::fs::write(&src, b"temp").unwrap();
    b.h.od_write(&id, "docs/tmp/t.bin", &src, None).await.unwrap();
    b.h.od_delete(&id, "docs/tmp").await.unwrap();
    assert!(b.h.od_newest_below(&id, "docs").unwrap() > seen, "the folder changed, by this device");
    b.h.od_delete_seen(&id, "docs", Some(seedwell_sync_net::DeleteSeen::Folder(seen))).await.unwrap();
    assert!(b.h.od_item_at(&id, "docs").unwrap().is_none());
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// A file's delete carries the content version the user saw, checked on the folder's core with the delete: a newer
/// version from another device is not deleted unseen, and nothing can land between the check and the delete.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_changed_since_it_was_seen_is_not_deleted() {
    let (a, b, fa, _fb, id) = pair().await;
    let before = b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap().content_version;
    std::fs::write(fa.path().join("docs/a.txt"), b"alpha, changed").unwrap();
    a.h.rescan(&id).unwrap();
    until(30, "B has the new version", || b.h.od_item_at(&id, "docs/a.txt").ok().flatten().is_some_and(|i| i.content_version != before)).await;
    let e = b.h.od_delete_seen(&id, "docs/a.txt", Some(seedwell_sync_net::DeleteSeen::File(before))).await.unwrap_err();
    assert!(matches!(e, seedwell_sync_net::SyncError::OnDemand(seedwell_sync_net::OnDemandError::Changed, _)), "{e}");
    let now = b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap().content_version;
    b.h.od_delete_seen(&id, "docs/a.txt", Some(seedwell_sync_net::DeleteSeen::File(now))).await.unwrap();
    assert!(b.h.od_item_at(&id, "docs/a.txt").unwrap().is_none());
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The host's stand-in for Cloud Files filling a placeholder (`CfExecute` TRANSFER_DATA): the fetched content copied
/// into the file at the folder's place, then the core told (as the Windows host does after the last transfer).
async fn fill_placeholder(h: &SyncHandle, id: &FolderId, place: &std::path::Path, path: &str) -> String {
    let cache = h.od_fetch(id, path, Duration::from_secs(30)).await.unwrap().path;
    h.od_hand(id, path);
    let to = place.join(path);
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::fs::copy(&cache, &to).unwrap();
    let cv = h.od_item_at(id, path).unwrap().unwrap().content_version;
    h.od_hydrated(id, path, &cv).await.unwrap();
    cv
}

/// A folder kept in place (Windows' Cloud Files): a file's content is stored once, in its placeholder. Fetched, it
/// moves from the cache into the placeholder; another device is served from there; freed, it goes; fetched again, it
/// comes back; the user's edit in the placeholder is told from an earlier version, reported and filled in again; and
/// switched to full, the folder takes everything back without losing a byte.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_kept_in_place_stores_each_file_once_in_its_placeholder() {
    let (a, b, fa, fb, id) = pair().await;
    // A third device, on demand too, joins while the owner is there.
    let c = device("Gamma").await;
    let fc = tempfile::tempdir().unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    c.h.join_folder_on_demand(&link, fc.path().join("Shared")).await.unwrap();
    c.h.add_address(&id, addr(&a)).unwrap();
    c.h.add_address(&id, addr(&b)).unwrap();
    until(30, "C lists the files", || c.h.od_item_at(&id, "docs/a.txt").ok().flatten().is_some()).await;

    // The host keeps B's content in place: its sync root is the folder's place.
    let place = fb.path().join("Shared");
    std::fs::create_dir_all(&place).unwrap();
    assert!(!b.h.od_in_place(&id).unwrap());
    b.h.od_set_in_place(&id, true).await.unwrap();
    assert!(b.h.od_in_place(&id).unwrap());
    until(30, "B runs again", || b.h.od_item_at(&id, "docs/a.txt").is_ok()).await;

    // Fetched and filled: the placeholder holds it, the cache does not.
    let cv = fill_placeholder(&b.h, &id, &place, "docs/a.txt").await;
    let cached = b.h.od_cache_path(&id, "docs/a.txt").unwrap();
    assert!(!cached.exists(), "stored once");
    assert!(b.h.od_held_in_place(&id, "docs/a.txt"));
    assert_eq!(read(&place.join("docs/a.txt")).as_deref(), Some(&b"alpha"[..]));
    assert_eq!(b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap().state, ItemState::Downloaded);
    assert_eq!(b.h.od_local_change(&id, "docs/a.txt").await.unwrap(), seedwell_sync_net::LocalChange::Unchanged);
    // Told again: nothing more to do.
    b.h.od_hydrated(&id, "docs/a.txt", &cv).await.unwrap();

    // Served from the placeholder: with A gone, B is the only device that has it.
    a.h.shutdown().await;
    until(30, "B and C connected, A gone", || b.h.snapshot().devices.len() == 1 && c.h.snapshot().devices.len() == 1).await;
    let at = c.h.od_fetch(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap().path;
    assert_eq!(read(&at).as_deref(), Some(&b"alpha"[..]));
    assert!(!cached.exists(), "B served it from its placeholder");
    c.h.shutdown().await;

    // A back: B may free it. The note stays (the host dehydrates the placeholder: here it goes).
    let ha = device_at("Alpha", a._state.path()).await;
    b.h.add_address(&id, SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), ha.port())).unwrap();
    until(60, "B frees it", || futures_now(b.h.od_evict(&id, "docs/a.txt")).files == 1).await;
    assert!(!b.h.od_held_in_place(&id, "docs/a.txt"));
    assert_eq!(b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap().state, ItemState::OnlineOnly);
    assert_eq!(b.h.od_local_change(&id, "docs/a.txt").await.unwrap(), seedwell_sync_net::LocalChange::Stale, "let go of: the host may dehydrate it");
    std::fs::remove_file(place.join("docs/a.txt")).unwrap();

    // Fetched again, filled again.
    fill_placeholder(&b.h, &id, &place, "docs/a.txt").await;
    assert!(b.h.od_held_in_place(&id, "docs/a.txt") && !cached.exists());

    // The user edits the placeholder: a change, from the version it held, reported and filled in again.
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(place.join("docs/a.txt"), b"alpha, edited on B").unwrap();
    let base = b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap().content_version;
    let change = b.h.od_local_change(&id, "docs/a.txt").await.unwrap();
    assert_eq!(change, seedwell_sync_net::LocalChange::Modified { base: Some(base.clone()) });
    b.h.od_write(&id, "docs/a.txt", &place.join("docs/a.txt"), Some(&base)).await.unwrap();
    let edited = b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap();
    assert!(edited.content_version != base && edited.state == ItemState::ModifiedHere, "{edited:?}");
    assert!(cached.exists(), "the change is the cache's until the placeholder is filled with it");
    b.h.od_hydrated(&id, "docs/a.txt", &edited.content_version).await.unwrap();
    assert!(!cached.exists() && b.h.od_held_in_place(&id, "docs/a.txt"));
    until(30, "A has B's edit", || read(&fa.path().join("docs/a.txt")).as_deref() == Some(&b"alpha, edited on B"[..])).await;

    // A newer version from A: B fetches it (a downloaded file stays current) into its cache; the placeholder holds an
    // earlier one, unchanged since: stale, for the host to fill anew.
    std::fs::write(fa.path().join("docs/a.txt"), b"alpha, then A again").unwrap();
    ha.rescan(&id).unwrap();
    // (The file is in the cache a moment before its version is recorded: until then the placeholder still holds the
    // current content.)
    until(30, "B has A's version, recorded", || {
        b.h.od_cache_path(&id, "docs/a.txt").is_ok_and(|p| read(&p).as_deref() == Some(&b"alpha, then A again"[..]))
            && b.h.od_item_at(&id, "docs/a.txt").ok().flatten().is_some_and(|i| i.content_version != edited.content_version)
    })
    .await;
    assert!(!b.h.od_held_in_place(&id, "docs/a.txt"));
    assert_eq!(b.h.od_local_change(&id, "docs/a.txt").await.unwrap(), seedwell_sync_net::LocalChange::Stale);
    std::fs::remove_file(place.join("docs/a.txt")).unwrap();
    fill_placeholder(&b.h, &id, &place, "docs/a.txt").await;

    // The user renames it: the host reports it before the placeholder moves; the content stays where it is, once.
    b.h.od_rename(&id, "docs/a.txt", "docs/b.txt").await.unwrap();
    assert!(b.h.od_held_in_place(&id, "docs/b.txt") && !b.h.od_cache_path(&id, "docs/b.txt").unwrap().exists());
    std::fs::rename(place.join("docs/a.txt"), place.join("docs/b.txt")).unwrap();
    assert_eq!(b.h.od_local_change(&id, "docs/b.txt").await.unwrap(), seedwell_sync_net::LocalChange::Unchanged);
    until(30, "A took the rename", || read(&fa.path().join("docs/b.txt")).as_deref() == Some(&b"alpha, then A again"[..])).await;

    // Switched to full: the content comes back from the placeholders (the host let go of them), and the place is the
    // folder's.
    b.h.set_on_demand(&id, false, None).await.unwrap();
    until(30, "B is full at its place", || read(&place.join("docs/b.txt")).as_deref() == Some(&b"alpha, then A again"[..]) && place.join("big.bin").exists()).await;
    assert!(!place.join("docs/a.txt").exists());
    assert!(b.h.od_in_place(&id).is_err(), "not on demand any more");
    ha.shutdown().await;
    b.h.shutdown().await;
}

/// The Windows host's 10 s look again at a file (its retry, the watcher, the feed), replayed this much faster.
const HOST_RETRY: Duration = Duration::from_millis(100);

/// What the Windows host (app-windows/CloudHost.cs) does when it looks at a filled placeholder: `LookAt` (a close
/// notification, the watcher, its retry) reports a change `sync_local_change` calls Modified (`Report`: the write, then
/// `sync_hydrated` when it is the item's own version); `Update` (the feed named the item) does that too, and lets go of
/// a stale placeholder (dehydrated, here deleted as in the tests above) and fills it again when the item is wanted
/// here. Returns the conflict copies its reports made.
async fn host_looks(h: &SyncHandle, id: &FolderId, place: &std::path::Path, path: &str, from_feed: bool) -> Vec<String> {
    let mut copies = Vec::new();
    match h.od_local_change(id, path).await.unwrap() {
        seedwell_sync_net::LocalChange::Modified { base } => {
            let at = h.od_write(id, path, &place.join(path), base.as_deref()).await.unwrap();
            if at == path {
                let cv = h.od_item_at(id, path).unwrap().unwrap().content_version;
                h.od_hydrated(id, path, &cv).await.unwrap();
            } else {
                copies.push(at);
            }
        }
        seedwell_sync_net::LocalChange::Stale if from_feed => {
            std::fs::remove_file(place.join(path)).unwrap();
            let state = h.od_item_at(id, path).unwrap().unwrap().state;
            if matches!(state, ItemState::Downloaded | ItemState::ModifiedHere | ItemState::Downloading) {
                fill_placeholder(h, id, place, path).await;
            }
        }
        _ => {}
    }
    copies
}

/// The paths the host's feed names after `anchor` (it then asks from the anchor returned).
fn feed_names(h: &SyncHandle, id: &FolderId, anchor: &mut u64) -> Vec<String> {
    let page = h.od_changes(id, *anchor, 1000).unwrap();
    *anchor = page.anchor;
    page.items.into_iter().map(|i| i.path).collect()
}

/// Two devices and B on demand, kept in place, its file `docs/a.txt` filled; A's version ("from A") reaches B, the
/// host's update asks the core (Stale), and a program's write (`write`) lands before the update, which Cloud Files
/// refuses (not in sync): the placeholder holds the write, the item A's version.
struct Met {
    a: Device,
    b: Device,
    fa: tempfile::TempDir,
    _fb: tempfile::TempDir,
    id: FolderId,
    place: std::path::PathBuf,
    first: String,
    /// The host's feed anchor: applied up to the update.
    anchor: u64,
}

const P: &str = "docs/a.txt";

async fn met_in_place(write: &[u8]) -> Met {
    let (a, b, fa, fb, id) = pair().await;
    let place = fb.path().join("Shared");
    std::fs::create_dir_all(&place).unwrap();
    b.h.od_set_in_place(&id, true).await.unwrap();
    until(30, "B runs again", || b.h.od_item_at(&id, P).is_ok()).await;
    let first = fill_placeholder(&b.h, &id, &place, P).await;
    // A's version arrives; B, which has the file, fetches it into its cache.
    std::fs::write(fa.path().join(P), b"from A").unwrap();
    a.h.rescan(&id).unwrap();
    until(30, "B has A's version, recorded", || {
        b.h.od_cache_path(&id, P).is_ok_and(|c| read(&c).as_deref() == Some(&b"from A"[..]))
            && b.h.od_item_at(&id, P).ok().flatten().is_some_and(|i| i.content_version != first)
    })
    .await;
    // The host applies the feed up to here: its update of the item asks the core, which says the placeholder is stale ...
    let anchor = b.h.od_anchor(&id).unwrap();
    assert_eq!(b.h.od_local_change(&id, P).await.unwrap(), seedwell_sync_net::LocalChange::Stale);
    // ... a program's write lands before the host's update, which Cloud Files refuses: the write stays.
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(place.join(P), write).unwrap();
    Met { a, b, fa, _fb: fb, id, place, first, anchor }
}

/// What 30 rounds of the host's looks did (its 10 s retry, the watcher, the feed naming what changed, sped up).
struct Looked {
    /// The paths its reports returned that are not the item (a conflict copy each, or one made already).
    copies: Vec<String>,
    /// `sync_local_change`'s last answer.
    last: Option<seedwell_sync_net::LocalChange>,
    /// How often the feed named each path.
    fed: std::collections::BTreeMap<String, usize>,
}

async fn host_rounds(m: &mut Met) -> Looked {
    let (h, id, place) = (&m.b.h, &m.id, &m.place);
    let mut l = Looked { copies: Vec::new(), last: None, fed: std::collections::BTreeMap::new() };
    for _ in 0..30 {
        let named = feed_names(h, id, &mut m.anchor);
        if named.iter().any(|n| n == P) {
            l.copies.extend(host_looks(h, id, place, P, true).await);
        }
        l.copies.extend(host_looks(h, id, place, P, false).await);
        l.last = Some(h.od_local_change(id, P).await.unwrap());
        for n in named {
            *l.fed.entry(n).or_default() += 1;
        }
        tokio::time::sleep(HOST_RETRY).await;
    }
    l
}

/// The conflict copies of the item a device has.
async fn copies_of(h: &SyncHandle, id: &FolderId) -> Vec<String> {
    h.conflicts(id).await.unwrap().into_iter().filter(|(_, of)| of == P).map(|(c, _)| c).collect()
}

/// A program writes to a filled placeholder just as another device's version of it arrives: on Windows the write
/// lands between `sync_local_change` answering Stale and the host's update, which Cloud Files then refuses (not in
/// sync), so the placeholder holds the write and the item the other version. Fails when the core goes on answering
/// Modified for the write once it is recorded as the conflict copy (0.1.18: a new conflict copy at every look of the
/// host, four in the first second and one every 10 s after, without end), when a repeat of the same content makes a
/// second copy, when the name holds different versions on the two devices (the host is never told to let go of the
/// placeholder), or when anything goes on changing after.
///
/// The rule (SPEC §7G.11): the version that reached this device first (A's) stays at the name everywhere; the write
/// made from an earlier one is the conflict copy, everywhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_meeting_another_devices_version_in_place_makes_one_conflict_copy_and_settles() {
    let mut m = met_in_place(b"from B").await;
    let (p, place, id, first) = (P, m.place.clone(), m.id, m.first.clone());

    // The host's looks right after: Update's own look, the close notification, the watcher, an overwrite's second look.
    let mut copies = Vec::new();
    for _ in 0..4 {
        copies.extend(host_looks(&m.b.h, &id, &place, p, false).await);
    }
    assert_eq!(copies.len(), 1, "one write, one conflict copy: {copies:?}");
    let copy = copies[0].clone();
    // A report of the same content again (a host that looked twice before it reported) is that copy, not another.
    let base = Some(first.as_str());
    assert_eq!(m.b.h.od_write(&id, p, &place.join(p), base).await.unwrap(), copy, "the same content reported again");

    // Then 30 s of the host's looks, sped up.
    let Looked { copies: more, last, fed } = host_rounds(&mut m).await;
    copies.extend(more);
    assert_eq!(copies, std::slice::from_ref(&copy), "no copy after the first");
    assert_eq!(last, Some(seedwell_sync_net::LocalChange::Unchanged), "the name holds the recorded version again");
    // The feed named the item once (let go of the placeholder), the copy at most twice (new, then held elsewhere).
    assert_eq!(fed.get(p), Some(&1), "nothing repeats: {fed:?}");
    assert!(fed.values().all(|&n| n <= 2), "nothing repeats: {fed:?}");
    assert_eq!(read(&place.join(p)).as_deref(), Some(&b"from A"[..]), "B's name holds A's version");
    assert!(m.b.h.od_held_in_place(&id, p));

    // Both devices agree: A's version at the name, the write in the one conflict copy.
    until(30, "A has the conflict copy", || read(&m.fa.path().join(&copy)).as_deref() == Some(&b"from B"[..])).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(read(&m.fa.path().join(p)).as_deref(), Some(&b"from A"[..]), "A's name holds A's version");
    for d in [&m.a.h, &m.b.h] {
        assert_eq!(copies_of(d, &id).await, std::slice::from_ref(&copy), "one conflict copy on each device");
    }
    let at = m.b.h.od_fetch(&id, &copy, Duration::from_secs(30)).await.unwrap().path;
    assert_eq!(read(&at).as_deref(), Some(&b"from B"[..]));
    m.a.h.shutdown().await;
    m.b.h.shutdown().await;
}

/// The user edits the placeholder again after its first edit became a conflict copy, before the host let go of it:
/// "from B", then "from C" of the same size. Fails when the later edit is taken for the copy made already (it is new
/// content: reported, a second copy) and so lost when the host lets go of the placeholder.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_later_different_edit_after_the_copy_is_reported_and_copied_again() {
    let mut m = met_in_place(b"from B").await;
    let first = host_looks(&m.b.h, &m.id, &m.place, P, false).await;
    assert_eq!(first.len(), 1);
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(m.place.join(P), b"from C").unwrap();
    assert!(matches!(m.b.h.od_local_change(&m.id, P).await.unwrap(), seedwell_sync_net::LocalChange::Modified { .. }), "a new edit");
    let second = host_looks(&m.b.h, &m.id, &m.place, P, false).await;
    assert_eq!(second.len(), 1);
    assert_ne!(first, second, "a copy of its own");
    let l = host_rounds(&mut m).await;
    assert_eq!(l.last, Some(seedwell_sync_net::LocalChange::Unchanged), "{:?}", l.copies);
    let mut copies = copies_of(&m.b.h, &m.id).await;
    copies.sort();
    let mut want = vec![first[0].clone(), second[0].clone()];
    want.sort();
    assert_eq!(copies, want);
    for (c, text) in [(&first[0], &b"from B"[..]), (&second[0], &b"from C"[..])] {
        let at = m.b.h.od_fetch(&m.id, c, Duration::from_secs(30)).await.unwrap().path;
        assert_eq!(read(&at).as_deref(), Some(text));
    }
    m.a.h.shutdown().await;
    m.b.h.shutdown().await;
}

/// Once settled, the user puts the conflict copy's content back at the name (an edit from the current version).
/// Fails when that edit is taken for the copy and let go of (answered Stale: the host would throw it away) instead of
/// reported as the new version at the name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_edit_from_the_current_version_that_equals_a_copy_is_the_new_version_at_the_name() {
    let mut m = met_in_place(b"from B").await;
    host_rounds(&mut m).await;
    assert_eq!(read(&m.place.join(P)).as_deref(), Some(&b"from A"[..]), "settled");
    let now = m.b.h.od_item_at(&m.id, P).unwrap().unwrap().content_version;
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(m.place.join(P), b"from B").unwrap();
    assert_eq!(m.b.h.od_local_change(&m.id, P).await.unwrap(), seedwell_sync_net::LocalChange::Modified { base: Some(now) });
    assert!(host_looks(&m.b.h, &m.id, &m.place, P, false).await.is_empty(), "written at the name");
    until(30, "A has it at the name", || read(&m.fa.path().join(P)).as_deref() == Some(&b"from B"[..])).await;
    assert_eq!(copies_of(&m.b.h, &m.id).await.len(), 1);
    m.a.h.shutdown().await;
    m.b.h.shutdown().await;
}

/// The conflict copy is not here any more when the host looks again (freed: another device holds it). Fails when the
/// look answers Modified and the report returns the copy without taking the bytes the placeholder has for it, or
/// without telling the host to let go of the placeholder: every look then reports it again, and it never settles.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_this_device_let_go_of_is_taken_from_the_report_and_settles() {
    let mut m = met_in_place(b"from B").await;
    let copy = host_looks(&m.b.h, &m.id, &m.place, P, false).await.remove(0);
    until(30, "A has the copy", || read(&m.fa.path().join(&copy)).as_deref() == Some(&b"from B"[..])).await;
    until(60, "B frees the copy", || futures_now(m.b.h.od_evict(&m.id, &copy)).files == 1).await;
    assert_eq!(m.b.h.od_item_at(&m.id, &copy).unwrap().unwrap().state, ItemState::OnlineOnly);
    let l = host_rounds(&mut m).await;
    assert_eq!(l.last, Some(seedwell_sync_net::LocalChange::Unchanged), "settled: {:?}", l.copies);
    assert!(l.copies.iter().all(|c| *c == copy), "{:?}", l.copies);
    assert!(l.copies.len() <= 1, "reported once: {:?}", l.copies);
    assert_eq!(read(&m.place.join(P)).as_deref(), Some(&b"from A"[..]));
    assert_eq!(copies_of(&m.b.h, &m.id).await, std::slice::from_ref(&copy));
    assert_eq!(m.b.h.od_item_at(&m.id, &copy).unwrap().unwrap().state, ItemState::Downloaded, "held here again");
    m.a.h.shutdown().await;
    m.b.h.shutdown().await;
}

/// A program writes to the placeholder while the core reads it to find its content in the conflict copy. Fails when
/// the look answers Stale for what it read (the file as noted before the write): the host would then throw the new
/// write away.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_while_the_core_reads_the_placeholder_is_never_taken_for_the_copy() {
    let m = met_in_place(b"from B").await;
    host_looks(&m.b.h, &m.id, &m.place, P, false).await;
    // Changed since it was noted (same content), so the next look reads it to find the copy.
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(m.place.join(P), b"from B").unwrap();
    let at = m.place.join(P);
    let w = at.clone();
    seedwell_sync_net::placed::test_after_reading(
        &at,
        Some(Box::new(move || {
            std::thread::sleep(Duration::from_millis(20));
            std::fs::write(&w, b"from D").unwrap();
        })),
    );
    let answer = m.b.h.od_local_change(&m.id, P).await.unwrap();
    seedwell_sync_net::placed::test_after_reading(&at, None);
    assert!(matches!(answer, seedwell_sync_net::LocalChange::Modified { .. }), "{answer:?}");
    assert!(matches!(m.b.h.od_local_change(&m.id, P).await.unwrap(), seedwell_sync_net::LocalChange::Modified { .. }), "a new edit");
    m.a.h.shutdown().await;
    m.b.h.shutdown().await;
}

/// A host that reports the same edit again and again from the base it started from (Windows 0.1.18 after an ordinary
/// conflict: every look reported the placeholder anew, every 10 s, on every device), and one whose edit is the content
/// the item has now. Fails when a repeat makes a second conflict copy, or an edit equal to the current version makes a
/// copy or a new version: the core's own guard, so no host can loop.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_content_reported_again_makes_no_second_copy_and_the_current_content_no_copy() {
    let (a, b, fa, fb, id) = pair().await;
    let place = fb.path().join("Shared");
    std::fs::create_dir_all(&place).unwrap();
    b.h.od_set_in_place(&id, true).await.unwrap();
    until(30, "B runs again", || b.h.od_item_at(&id, "docs/a.txt").is_ok()).await;
    let p = "docs/a.txt";
    let first = fill_placeholder(&b.h, &id, &place, p).await;
    // Edited on both devices: A's version reaches B first.
    std::fs::write(fa.path().join(p), b"from A").unwrap();
    a.h.rescan(&id).unwrap();
    until(30, "B has A's version, recorded", || b.h.od_item_at(&id, p).ok().flatten().is_some_and(|i| i.content_version != first)).await;
    std::fs::write(place.join(p), b"from B").unwrap();

    // The host reports it every look, always from the version it started from, for 30 s of its 10 s retry.
    let mut made = std::collections::BTreeSet::new();
    for _ in 0..30 {
        made.insert(b.h.od_write(&id, p, &place.join(p), Some(&first)).await.unwrap());
        tokio::time::sleep(HOST_RETRY).await;
    }
    assert_eq!(made.len(), 1, "one copy: {made:?}");
    let copy = made.into_iter().next().unwrap();
    assert_ne!(copy, p);
    let copies: Vec<_> = b.h.conflicts(&id).await.unwrap().into_iter().filter(|(_, of)| of == p).collect();
    assert_eq!(copies.len(), 1, "{copies:?}");

    // An edit from an earlier version whose content is the current one: no conflict, no new version.
    let now = b.h.od_item_at(&id, p).unwrap().unwrap();
    let same = fb.path().join("same.txt");
    std::fs::write(&same, b"from A").unwrap();
    assert_eq!(b.h.od_write(&id, p, &same, Some(&first)).await.unwrap(), p);
    assert_eq!(b.h.od_item_at(&id, p).unwrap().unwrap().metadata_version, now.metadata_version, "no new version");
    let copies: Vec<_> = b.h.conflicts(&id).await.unwrap().into_iter().filter(|(_, of)| of == p).collect();
    assert_eq!(copies.len(), 1, "{copies:?}");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// B (on demand, kept in place) with `docs/a.txt` filled, stopped; `while_stopped` runs (a program overwriting the
/// placeholder, another device's edit), then B starts again on its state and dials A. Returns B and the host's feed
/// anchor from before the stop (it applied the feed up to there).
struct Stopped {
    a: Device,
    b: Device,
    fa: tempfile::TempDir,
    _fb: tempfile::TempDir,
    id: FolderId,
    place: std::path::PathBuf,
    first: String,
    anchor: u64,
}

async fn stopped_in_place(while_stopped: impl FnOnce(&std::path::Path, &std::path::Path, &SyncHandle)) -> Stopped {
    let (a, b, fa, fb, id) = pair().await;
    let place = fb.path().join("Shared");
    std::fs::create_dir_all(&place).unwrap();
    b.h.od_set_in_place(&id, true).await.unwrap();
    until(30, "B runs again", || b.h.od_item_at(&id, P).is_ok()).await;
    let first = fill_placeholder(&b.h, &id, &place, P).await;
    let anchor = b.h.od_anchor(&id).unwrap();
    b.h.shutdown().await;
    std::thread::sleep(Duration::from_millis(20));
    while_stopped(&place, fa.path(), &a.h);
    let state = b._state;
    let h = device_at("Beta", state.path()).await;
    h.add_address(&id, addr(&a)).unwrap();
    Stopped { a, b: Device { h, _state: state }, fa, _fb: fb, id, place, first, anchor }
}

/// [`host_rounds`] for a device started again: the host's start (each filled file looked at, as it does for saves made
/// while the app was not running, an overwritten one's second look after it is a placeholder again), then 30 rounds.
async fn host_start_and_rounds(s: &mut Stopped) -> Looked {
    let (h, id, place) = (&s.b.h, &s.id, &s.place);
    let mut l = Looked { copies: Vec::new(), last: None, fed: std::collections::BTreeMap::new() };
    for _ in 0..2 {
        l.copies.extend(host_looks(h, id, place, P, false).await);
    }
    for _ in 0..30 {
        let named = feed_names(h, id, &mut s.anchor);
        if named.iter().any(|n| n == P) {
            l.copies.extend(host_looks(h, id, place, P, true).await);
        }
        l.copies.extend(host_looks(h, id, place, P, false).await);
        l.last = Some(h.od_local_change(id, P).await.unwrap());
        for n in named {
            *l.fed.entry(n).or_default() += 1;
        }
        tokio::time::sleep(HOST_RETRY).await;
    }
    l
}

/// The conflict copies of the item a full device has.
fn full_copies(h: &SyncHandle, id: &FolderId) -> Vec<String> {
    futures_now(h.conflicts(id)).into_iter().filter(|(_, of)| of == P).map(|(c, _)| c).collect()
}

/// The conflict copies of the item an on-demand device records, here or not (`conflicts` lists those here only).
fn copy_items(h: &SyncHandle, id: &FolderId) -> Vec<String> {
    let docs = h.od_item_at(id, "docs").unwrap().unwrap().id;
    let page = h.od_children(id, &docs, None, 1000).unwrap().unwrap();
    page.items.into_iter().map(|i| i.path).filter(|p| p.starts_with("docs/a (conflict")).collect()
}

/// What B's name reads as the host would read it: the placeholder's content when it holds any, else a fetch (Cloud
/// Files' FETCH_DATA: the host's fill). `None` when neither works (Explorer's "The cloud operation was unsuccessful").
async fn read_on_host(h: &SyncHandle, id: &FolderId, place: &std::path::Path, path: &str) -> Option<Vec<u8>> {
    if let Some(b) = read(&place.join(path)) {
        return Some(b);
    }
    let fetched = h.od_fetch(id, path, Duration::from_secs(10)).await.ok()?;
    read(&fetched.path)
}

/// The Windows agent's `ondemandwrites` (master after build 69): B is stopped, a program overwrites its filled
/// placeholder, B starts. Its core's scan finds the change before the host looks and records it, unhashed (an on-demand
/// folder's scan reads no file), so A gets the edit; then the host reports the same edit from the version it started
/// from. Fails when that report is taken for a conflict (an unhashed version holds no content by its hashes: a copy of
/// B's own edit, "kept as … (conflict …)"), when the core then answers Stale and the host lets go of the only copy here
/// of the version at the name (the refill fails, 0x80070185, and the name is unreadable on B), or when A lacks the edit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_edit_made_while_stopped_that_the_scan_records_first_is_no_conflict_and_stays_readable() {
    let edit = &b"overwritten while Seedwell was not running"[..];
    let mut s = stopped_in_place(|place, _, _| std::fs::write(place.join(P), edit).unwrap()).await;
    // The core's own scan at start, before the host looks (the Windows order).
    until(30, "B's scan recorded the edit", || s.b.h.od_item_at(&s.id, P).ok().flatten().is_some_and(|i| i.content_version != s.first)).await;
    until(30, "A has the edit", || read(&s.fa.path().join(P)).as_deref() == Some(edit)).await;
    // The host's report of it from the version it started from (it asked before the scan recorded it, or reports
    // without asking): the version at the name, no copy and no new version.
    let recorded = s.b.h.od_item_at(&s.id, P).unwrap().unwrap();
    assert_eq!(s.b.h.od_write(&s.id, P, &s.place.join(P), Some(&s.first)).await.unwrap(), P, "B's own edit is no conflict");
    s.b.h.od_hydrated(&s.id, P, &recorded.content_version).await.unwrap();
    assert_eq!(s.b.h.od_item_at(&s.id, P).unwrap().unwrap().metadata_version, recorded.metadata_version, "no new version");

    let l = host_start_and_rounds(&mut s).await;
    assert!(l.copies.is_empty(), "B's own edit is no conflict: {:?}", l.copies);
    assert_eq!(l.last, Some(seedwell_sync_net::LocalChange::Unchanged), "the placeholder holds the version at the name");
    assert_eq!(read(&s.place.join(P)).as_deref(), Some(edit), "never let go of: it is the only copy here");
    assert_eq!(read_on_host(&s.b.h, &s.id, &s.place, P).await.as_deref(), Some(edit), "readable on B");
    let item = s.b.h.od_item_at(&s.id, P).unwrap().unwrap();
    assert!(matches!(item.state, ItemState::Downloaded | ItemState::ModifiedHere), "{item:?}");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(read(&s.fa.path().join(P)).as_deref(), Some(edit), "A's name holds B's edit");
    for d in [&s.a.h, &s.b.h] {
        assert!(copies_of(d, &s.id).await.is_empty(), "no conflict copy anywhere");
    }
    s.a.h.shutdown().await;
    s.b.h.shutdown().await;
}

/// After a conflict settled (A's version at the name, B's edit in the one copy), the user edits B's placeholder; the
/// core's scan records that edit (unhashed: the version at the name is now B's, read from this placeholder only); then
/// the user puts the copy's content back at the name, an edit from that version. Fails when the core answers Stale for
/// it (taken for the copy, from the version the placeholder was filled with): the host would let go of the
/// placeholder, the only copy here of what the name holds, and refill it from nowhere; or when the edit does not reach A.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_edit_of_a_version_the_scan_recorded_from_the_placeholder_is_never_let_go_of() {
    let mut m = met_in_place(b"from B").await;
    host_rounds(&mut m).await;
    assert_eq!(read(&m.place.join(P)).as_deref(), Some(&b"from A"[..]), "settled");
    let settled = m.b.h.od_item_at(&m.id, P).unwrap().unwrap().content_version;
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(m.place.join(P), b"edited on B, found by the scan").unwrap();
    m.b.h.rescan(&m.id).unwrap();
    until(30, "B's scan recorded the edit", || m.b.h.od_item_at(&m.id, P).ok().flatten().is_some_and(|i| i.content_version != settled)).await;
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(m.place.join(P), b"from B").unwrap();

    let l = host_rounds(&mut m).await;
    assert_eq!(l.last, Some(seedwell_sync_net::LocalChange::Unchanged), "{:?}", l.copies);
    assert!(l.copies.is_empty(), "an edit at the name: {:?}", l.copies);
    assert_eq!(read(&m.place.join(P)).as_deref(), Some(&b"from B"[..]), "never let go of");
    until(30, "A has it at the name", || read(&m.fa.path().join(P)).as_deref() == Some(&b"from B"[..])).await;
    assert_eq!(copies_of(&m.b.h, &m.id).await.len(), 1);
    m.a.h.shutdown().await;
    m.b.h.shutdown().await;
}

/// The Windows agent's `ondemandstale` (master after build 69): while B is stopped the file is edited on B (its filled
/// placeholder, in place) and on A; B starts. B's core finds its edit first (the scan, unhashed) and meets A's edit:
/// the core's own conflict copy, before the host looks; then the host reports B's edit from the version it started
/// from. Either edit may win (the later one): A's (B's edit becomes the copy, unhashed) or B's (the placeholder holds
/// the version at the name). Fails when the report makes a second copy of the same content (an unhashed version holds
/// no content by its hashes), when the devices end with different versions at the name, or when the name or the copy
/// cannot be read on either device (let go of as stale while it was the only copy here).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_edit_on_both_devices_while_one_was_stopped_makes_one_copy_readable_everywhere() {
    for b_wins in [false, true] {
        let (on_b, on_a) = (&b"edited on B while it was stopped"[..], &b"edited on A meanwhile"[..]);
        let mut s = stopped_in_place(|place, fa, ha| {
            let (first, then) = if b_wins { (fa.join(P), place.join(P)) } else { (place.join(P), fa.join(P)) };
            std::fs::write(first, if b_wins { on_a } else { on_b }).unwrap();
            std::thread::sleep(Duration::from_millis(20));
            std::fs::write(then, if b_wins { on_b } else { on_a }).unwrap();
            let id: FolderId = ha.snapshot().folders[0].id.parse().unwrap();
            ha.rescan(&id).unwrap();
        })
        .await;
        // B's core on its own after start: its edit recorded and met with A's (a copy on both devices), before the host
        // looks.
        until(30, "the core's conflict copy on both devices", || !full_copies(&s.a.h, &s.id).is_empty() && !copy_items(&s.b.h, &s.id).is_empty()).await;

        let l = host_start_and_rounds(&mut s).await;
        assert_eq!(l.last, Some(seedwell_sync_net::LocalChange::Unchanged), "B wins: {b_wins}; settled: {:?}", l.copies);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let copies = copy_items(&s.b.h, &s.id);
        assert_eq!(copies.len(), 1, "B wins: {b_wins}; one edit, one copy: {copies:?} (the host's reports returned {:?})", l.copies);
        let copy = copies[0].clone();
        until(30, "A has the one copy", || full_copies(&s.a.h, &s.id) == copies).await;
        // The same at the name on both devices, and each version readable on each.
        let at_a = read(&s.fa.path().join(P)).expect("A's name reads");
        let copy_a = read(&s.fa.path().join(&copy)).expect("A's copy reads");
        assert_eq!(at_a, if b_wins { on_b } else { on_a }, "the later edit at the name");
        assert_eq!(read_on_host(&s.b.h, &s.id, &s.place, P).await.as_deref(), Some(&at_a[..]), "B wins: {b_wins}; B's name reads as A's");
        assert_eq!(read_on_host(&s.b.h, &s.id, &s.place, &copy).await.as_deref(), Some(&copy_a[..]), "B wins: {b_wins}; B's copy reads as A's");
        assert_eq!(copy_a, if b_wins { on_a } else { on_b }, "the other edit in the copy");
        s.a.h.shutdown().await;
        s.b.h.shutdown().await;
    }
}

/// The host's change-feed anchor is kept with the folder and goes with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_hosts_anchor_is_kept_with_the_folder() {
    let (a, b, _fa, _fb, id) = pair().await;
    assert_eq!(b.h.od_host_anchor(&id).unwrap(), None);
    let now = b.h.od_anchor(&id).unwrap();
    b.h.od_set_host_anchor(&id, now).unwrap();
    assert_eq!(b.h.od_host_anchor(&id).unwrap(), Some(now));
    b.h.od_set_host_anchor(&id, u64::MAX).unwrap();
    assert_eq!(b.h.od_host_anchor(&id).unwrap(), Some(u64::MAX), "all 64 bits");
    // Only an on-demand folder's.
    let full: FolderId = a.h.snapshot().folders[0].id.parse().unwrap();
    assert!(a.h.od_set_host_anchor(&full, 1).is_err());
    b.h.remove_folder(&id).await.unwrap();
    assert!(b.h.od_host_anchor(&id).is_err(), "gone with the folder");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

fn not_here_yet(e: &seedwell_sync_net::SyncError) -> bool {
    matches!(e, seedwell_sync_net::SyncError::OnDemand(seedwell_sync_net::OnDemandError::NotHereYet, _))
}

/// A fetch says itself when it cannot get further (SPEC §7G.11): a file only an offline device has fails at once past
/// the grace, its request taken back; one asked for while sessions may be coming up waits, and comes when the device
/// that has it connects.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_only_an_offline_device_can_serve_fails_at_once_and_one_waits_while_it_connects() {
    let (a, b, _fa, _fb, id) = pair().await;
    let Device { h: ha, _state: state_a } = a;
    ha.shutdown().await;
    until(30, "B sees A gone", || b.h.transports().is_empty()).await;
    b.h.test_fetch_times(Duration::from_millis(300), Duration::from_secs(30));
    tokio::time::sleep(Duration::from_millis(400)).await;

    let t = Instant::now();
    let e = b.h.od_fetch_wait(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap_err();
    assert!(not_here_yet(&e), "{e}");
    assert!(t.elapsed() < Duration::from_secs(3), "at once, not after the wait: {:?}", t.elapsed());
    until(10, "the request is taken back", || b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap().state == ItemState::OnlineOnly).await;
    // Asked again (as a file manager does): the same at once.
    let t = Instant::now();
    assert!(not_here_yet(&b.h.od_fetch_wait(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap_err()));
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());

    // Within the grace (just started, the network changed, a session began) it waits, and A coming up brings it.
    b.h.test_fetch_times(Duration::from_secs(30), Duration::from_secs(30));
    let (bh, fid) = (b.h.clone(), id);
    let fetch = tokio::spawn(async move { bh.od_fetch_wait(&fid, "docs/a.txt", Duration::from_secs(60)).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    if fetch.is_finished() {
        panic!("waits while devices may be coming up: {:?}", fetch.await.unwrap().map(|_| ()));
    }
    let ha = crate::chat::start_at(state_a.path(), "Alpha", |_| {}).await;
    b.h.add_address(&id, SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), ha.port())).unwrap();
    match fetch.await.unwrap().unwrap() {
        seedwell_sync_net::service::FetchWait::Here(f) => assert_eq!(read(&f.path).as_deref(), Some(&b"alpha"[..])),
        other => panic!("not here: {other:?}"),
    }
    ha.shutdown().await;
    b.h.shutdown().await;
}

/// A fetch whose file only `A` has, asked right after `A` quit while `B` dials it as it dials an Internet address (TCP
/// and uTP at once; `refused_after`: how long a refused TCP connect takes to say so). Returns how long the fetch took to
/// give up.
async fn give_up_after_the_holder_quit(refused_after: Duration) -> Duration {
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.test_dial_as_internet(Some(refused_after));
    b.h.test_fetch_times(Duration::from_millis(300), Duration::from_secs(30));
    a.h.shutdown().await;
    until(30, "B sees A gone", || b.h.transports().is_empty()).await;
    let t = Instant::now();
    let e = b.h.od_fetch_wait(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap_err();
    let took = t.elapsed();
    assert!(not_here_yet(&e), "{e}");
    b.h.shutdown().await;
    took
}

/// The failure (the PC's QA on win-110, every run): a device dials an address that is not on its LAN over TCP and uTP
/// at once, and a dial to a device that has just quit waited for uTP's handshake to time out (15 s) after TCP was
/// refused: uTP hears no refusal (macOS gives an unconnected UDP socket no ICMP, and an adapter may send none). All
/// that time the device counts as being connected to, so a read in Finder or Explorer of a file only it had answered
/// "not here yet" after 14 s, not at once. Here a refused TCP connect ends the dial: the fetch gives up within the grace
/// (300 ms) and a margin.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_from_a_device_that_quit_gives_up_without_waiting_for_utp() {
    let took = give_up_after_the_holder_quit(Duration::ZERO).await;
    assert!(took < Duration::from_secs(5), "gave up after {took:?}");
}

/// [`a_fetch_from_a_device_that_quit_gives_up_without_waiting_for_utp`] where a refused TCP connect takes 2 s to say so,
/// as on Windows (it tries a refused SYN again): the fetch gives up within those 2 s, the grace and a margin.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_from_a_device_that_quit_gives_up_when_refusals_take_two_seconds() {
    let took = give_up_after_the_holder_quit(Duration::from_secs(2)).await;
    assert!(took < Duration::from_secs(7), "gave up after {took:?}");
}

/// The failure (this Mac under load; for a user, Finder or Explorer opening a file right after a folder opened, the app
/// started or the network changed): a folder opened again here (kept in place now) starts its sessions anew, and a
/// fetch asked before the session with the device that has the file is up gave up at once, "no device that has it is
/// connected", the grace after the last session's start long over and nothing counted the connection under way. Here
/// the grace is 1 s and the answering side holds each session's setup 3 s: the fetch, asked as Finder asks (a short
/// wait, again and again), answers coming until the session is up and the file here. Once the device that has it is
/// gone (no connection to it can be made), a fetch gives up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_waits_while_the_device_that_has_it_is_being_connected_to() {
    use seedwell_sync_net::service::FetchWait;
    let (a, b, _fa, fb, id) = pair().await;
    b.h.test_fetch_times(Duration::from_secs(1), Duration::from_secs(30));
    // The grace after the last session's start is over.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    for d in [&a.h, &b.h] {
        d.test_setup_wait(Duration::from_secs(3));
    }
    std::fs::create_dir_all(fb.path().join("Shared")).unwrap();
    b.h.od_set_in_place(&id, true).await.unwrap();
    until(30, "B runs again", || b.h.od_item_at(&id, P).is_ok()).await;
    let t = Instant::now();
    let mut coming = 0;
    loop {
        assert!(t.elapsed() < Duration::from_secs(60), "not here in 60 s");
        match b.h.od_fetch_wait(&id, P, Duration::from_millis(300)).await {
            Ok(FetchWait::Here(_)) => break,
            Ok(FetchWait::Coming { .. }) => coming += 1,
            Err(e) => panic!("gave up while the session with the device that has it came up ({:?} in): {e}", t.elapsed()),
        }
    }
    assert!(coming > 0, "it waited");
    for d in [&a.h, &b.h] {
        d.test_setup_wait(Duration::ZERO);
    }
    // Gone: nothing to connect to, so the fetch says so (past the grace).
    a.h.shutdown().await;
    until(30, "B sees A gone", || b.h.transports().is_empty()).await;
    let t = Instant::now();
    let e = loop {
        assert!(t.elapsed() < Duration::from_secs(30), "never gave up with its device gone");
        match b.h.od_fetch_wait(&id, "docs/old/c.txt", Duration::from_millis(300)).await {
            Ok(FetchWait::Here(_)) => panic!("here from nowhere"),
            Ok(FetchWait::Coming { .. }) => {}
            Err(e) => break e,
        }
    };
    assert!(not_here_yet(&e), "{e}");
    b.h.shutdown().await;
}

/// A fetch from a connected device that has the file answers how far it is and from whom while it waits, until it is
/// here; with no grace at all, the connected device alone keeps it going. While its request is still on its way to
/// the folder's core it comes from nobody named yet; once the request stands, from the device that has it. (0.1.18:
/// on Windows' CI the request outlasted the 100 ms wait, its commit a flush on a slow disk, and the test expected a
/// name at once. Here a pull round holds the core first, so every system sees the request wait.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_from_a_connected_device_says_it_is_coming_until_it_is_here() {
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.test_fetch_times(Duration::ZERO, Duration::from_secs(30));
    // Each round of the pull starts late, so the fetch is seen on its way.
    b.h.test_fetch_wait(Duration::from_millis(300));
    // A round for another file holds the folder's core (for its 300 ms and more) when the fetch is asked for.
    b.h.od_request(&id, "docs/a.txt").await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (mut unnamed, mut named) = (0, 0);
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        assert!(Instant::now() < end, "not here after 60 s");
        match b.h.od_fetch_wait(&id, "big.bin", Duration::from_millis(100)).await.unwrap() {
            seedwell_sync_net::service::FetchWait::Here(f) => {
                assert_eq!(read(&f.path).map(|d| d.len()), Some(2_000_000));
                break;
            }
            seedwell_sync_net::service::FetchWait::Coming { from, .. } if from.is_empty() => {
                assert_eq!(named, 0, "once named, always named while it comes");
                unnamed += 1;
            }
            seedwell_sync_net::service::FetchWait::Coming { from, .. } => {
                assert_eq!(from, ["Alpha"]);
                named += 1;
            }
        }
    }
    assert!(named > 0, "seen on its way, from Alpha (unnamed first: {unnamed})");
    assert_eq!(b.h.od_item_at(&id, "big.bin").unwrap().unwrap().state, ItemState::Downloaded);
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// A fetch the connected device that has the file sends nothing of gives up after the stall, its request taken back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_that_gets_none_of_the_file_gives_up() {
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.test_fetch_times(Duration::ZERO, Duration::from_millis(500));
    // The pull holds back longer than the stall: nothing comes.
    b.h.test_fetch_wait(Duration::from_secs(3));
    let t = Instant::now();
    let e = b.h.od_fetch_wait(&id, "big.bin", Duration::from_secs(30)).await.unwrap_err();
    assert!(not_here_yet(&e), "{e}");
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    b.h.test_fetch_wait(Duration::ZERO);
    // (The round under way may still bring it before the request is taken back: either way it is no longer on its way.)
    until(30, "the request is taken back", || b.h.od_item_at(&id, "big.bin").unwrap().unwrap().state != ItemState::Downloading).await;
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// `len` bytes no two chunks of which are alike (each chunk is fetched, none found here already).
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// An on-demand device B joined to A's folder holding `slow.bin` (`len` bytes of noise), B's download limited to
/// `down_kib` KiB/s on the LAN (as `SEEDWELL_QA_LIMIT_LAN` does in a QA run).
async fn slow_pair(len: usize, down_kib: u32) -> (Device, Device, tempfile::TempDir, tempfile::TempDir, FolderId, Vec<u8>) {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let data = noise(len, 58);
    std::fs::write(fa.path().join("slow.bin"), &data).unwrap();
    let st = a.h.add_folder(fa.path().to_path_buf()).await.unwrap();
    let id: FolderId = st.id.parse().unwrap();
    b.h.test_limit_lan(true);
    b.h.set_settings(seedwell_sync_net::config::Settings { down_kib, ..b.h.settings() }).unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    b.h.join_folder_on_demand(&link, fb.path().join("Shared")).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "B lists slow.bin", || b.h.od_item_at(&id, "slow.bin").ok().flatten().is_some()).await;
    (a, b, fa, fb, id, data)
}

/// A fetch over a slow link (Windows build 58: 3 MB at 500 KB/s): each wait returns within its time while the pull
/// downloads the file, and how far the file is rises as it comes, chunk by chunk. (Build 58: the second wait took
/// the folder's core, which the pull holds for the whole file, so it returned only with the file; and the partial file
/// grew only once the whole window had come.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_fetch_answers_each_wait_in_time_and_shows_how_far_it_is() {
    const LEN: usize = 1_500_000;
    // 256 KiB/s: about 6 s for the file.
    let (a, b, _fa, _fb, id, data) = slow_pair(LEN, 256).await;
    let wait = Duration::from_millis(250);
    let mut done = Vec::new();
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        assert!(Instant::now() < end, "not here after 60 s: {done:?}");
        let t = Instant::now();
        let got = b.h.od_fetch_wait(&id, "slow.bin", wait).await.unwrap();
        let took = t.elapsed();
        // A little slack for a slow test machine; build 58 took the rest of the file (seconds).
        assert!(took < wait + Duration::from_millis(1500), "a wait of {wait:?} took {took:?} (done so far {done:?})");
        let p = b.h.od_progress(&id, "slow.bin").unwrap();
        assert_eq!(p.total, LEN as u64);
        match got {
            seedwell_sync_net::service::FetchWait::Here(f) => {
                assert!(p.here && p.done == LEN as u64, "{p:?}");
                assert!(read(&f.path) == Some(data.clone()), "the file is whole and the same");
                break;
            }
            seedwell_sync_net::service::FetchWait::Coming { .. } => done.push(p.done),
        }
    }
    assert!(done.windows(2).all(|w| w[0] <= w[1]), "never goes back: {done:?}");
    let partial: std::collections::BTreeSet<u64> = done.iter().copied().filter(|&d| d > 0 && d < LEN as u64).collect();
    assert!(partial.len() >= 2, "how far it is rises through partial values: {done:?}");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The pull's last step: the whole copy renamed into place, its record committed only at the end of the round (a
/// flush, long on a slow disk). Meanwhile how far it is says the whole file, never the 0 of a partial copy that is
/// gone (0.1.18: the slow fetch's last value fell to 0 on Windows' CI).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_renamed_into_place_but_not_recorded_yet_counts_as_whole() {
    let (a, b, _fa, _fb, id) = pair().await;
    assert_eq!(b.h.od_progress(&id, "big.bin").unwrap().done, 0, "nothing of it here");
    let cached = b.h.od_cache_path(&id, "big.bin").unwrap();
    std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
    std::fs::write(&cached, vec![5u8; 2_000_000]).unwrap();
    let p = b.h.od_progress(&id, "big.bin").unwrap();
    assert_eq!((p.done, p.total), (2_000_000, 2_000_000), "{p:?}");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// A fetch whose request finds the folder's core busy (a pull round that downloads, minutes on a slow link) still
/// answers within its wait, and waits on the request without giving up; the request goes in once the core is free. A
/// cancel meanwhile keeps it from going in.
///
/// The failure: a request still waiting for the core is taken for a fetch that cannot get further, and gives up. The
/// stall is shorter than the core's hold while it is held; the transfer after it has the real stall (at a load average
/// of 84, with the other tests at utility priority, the 2 MB took more than 1.5 s once the core was free, and the
/// short stall failed the test on the transfer, not on the wait).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_while_the_core_is_busy_answers_in_time_and_asks_once_it_is_free() {
    let (a, b, _fa, _fb, id) = pair().await;
    // No grace and a stall shorter than the core's 3 s hold below.
    b.h.test_fetch_times(Duration::ZERO, Duration::from_millis(1_500));
    let wait = Duration::from_millis(300);
    let coming = |r: &seedwell_sync_net::service::FetchWait| matches!(r, seedwell_sync_net::service::FetchWait::Coming { .. });

    // Cancelled while its request waits for the core: never asked for.
    b.h.test_lock_core(&id, Duration::from_secs(2));
    let t = Instant::now();
    assert!(coming(&b.h.od_fetch_wait(&id, "docs/a.txt", wait).await.unwrap()));
    assert!(t.elapsed() < wait + Duration::from_millis(1500), "{:?}", t.elapsed());
    b.h.od_cancel(&id, "docs/a.txt").await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap().state, ItemState::OnlineOnly, "not asked for after the cancel");

    // The core busy for 3 s, twice the stall: each wait answers in time, none gives up, and the file comes once the
    // core is free (with the real stall from then: the transfer's own time is not what this tests).
    let mut held = b.h.test_hold_core(&id);
    assert!(held.is_some());
    let held_at = Instant::now();
    let end = held_at + Duration::from_secs(60);
    let mut waits = 0;
    loop {
        assert!(Instant::now() < end, "not here after 60 s");
        let t = Instant::now();
        let r = b.h.od_fetch_wait(&id, "big.bin", wait).await.unwrap();
        assert!(t.elapsed() < wait + Duration::from_millis(1500), "{:?}", t.elapsed());
        waits += 1;
        if held.is_some() && held_at.elapsed() >= Duration::from_secs(3) {
            assert!(coming(&r), "here while the core was held");
            b.h.test_fetch_times(Duration::ZERO, seedwell_sync_net::service::FETCH_STALL);
            held = None;
        }
        if !coming(&r) {
            break;
        }
    }
    assert!(held.is_none(), "here while the core was held");
    assert!(waits >= 3, "waited while the core was busy: {waits}");
    assert_eq!(b.h.od_item_at(&id, "big.bin").unwrap().unwrap().state, ItemState::Downloaded);
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// Watches `path` every 2 ms on its own thread until dropped: whether it was ever missing meanwhile.
struct Watch {
    stop: Arc<std::sync::atomic::AtomicBool>,
    missed: Arc<std::sync::atomic::AtomicBool>,
}

impl Watch {
    fn new(path: std::path::PathBuf) -> Watch {
        let (stop, missed) = (Arc::new(std::sync::atomic::AtomicBool::new(false)), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let (s, m) = (stop.clone(), missed.clone());
        std::thread::spawn(move || {
            let t0 = Instant::now();
            let mut was = true;
            while !s.load(std::sync::atomic::Ordering::Relaxed) {
                let is = path.exists();
                if is != was {
                    eprintln!("DIAG watch {} at {} ms", if is { "back" } else { "missing" }, t0.elapsed().as_millis());
                    was = is;
                }
                if !is {
                    m.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        Watch { stop, missed }
    }

    fn missed(&self) -> bool {
        self.missed.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A save by replace as Windows' host reports it (SPEC §7G.11): the document's delete (NOTIFY_DELETE), the program's
/// temp file (refused: a name the folder does not sync), then, once the host's watcher found the new file closed (it
/// looks every half second), the new file at the document's name. The item keeps its identifier, and the full device
/// sees one edit: its file is never missing meanwhile (the delete waited to be announced) and no conflict copy is made.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_save_by_replace_reaches_the_other_device_as_one_edit() {
    let (a, b, fa, fb, id) = pair().await;
    let doc = b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap();
    let watch = Watch::new(fa.path().join("docs/a.txt"));
    b.h.od_delete(&id, "docs/a.txt").await.unwrap();
    assert!(b.h.od_replace_hold(&id).is_some(), "announcing waits for a save");
    let src = fb.path().join("saved.txt");
    std::fs::write(&src, b"alpha, saved by replace").unwrap();
    let temp = b.h.od_write(&id, "docs/~WRD0001.tmp", &src, None).await;
    assert!(matches!(temp, Err(seedwell_sync_net::SyncError::OnDemand(seedwell_sync_net::OnDemandError::Ignored, _))), "{temp:?}");
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(b.h.od_write(&id, "docs/a.txt", &src, None).await.unwrap(), "docs/a.txt");
    let now = b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap();
    assert_eq!(now.id, doc.id, "the same item");
    assert!(b.h.od_replace_hold(&id).is_none());
    until(30, "A has the saved version", || read(&fa.path().join("docs/a.txt")).as_deref() == Some(&b"alpha, saved by replace"[..])).await;
    assert!(!watch.missed(), "A's file was never deleted meanwhile");
    assert!(b.h.od_item_at(&id, "docs/~WRD0001.tmp").unwrap().is_none());
    assert!(!fa.path().join("docs/~WRD0001.tmp").exists());
    let names: Vec<String> = std::fs::read_dir(fa.path().join("docs")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert!(!names.iter().any(|n| n.contains("conflict")), "{names:?}");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// Word's own save, as the hosts report it: the document renamed aside to `~WRL0001.tmp` (it leaves the folder; its
/// content is here, so the core takes it out at once), the new document at its name (the same item, changed), then the
/// Mac's delete of the item it excluded, as it saw it (letting go of that file: the saved document stays). The full
/// device sees one edit. A delete with nothing after it reaches the other device once the window is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn words_save_and_a_plain_delete_reach_the_other_device_as_they_should() {
    let (a, b, fa, fb, id) = pair().await;
    b.h.od_fetch(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap();
    let doc = b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap();
    let watch = Watch::new(fa.path().join("docs/a.txt"));
    let aside = b.h.od_rename(&id, "docs/a.txt", "docs/~WRL0001.tmp").await;
    assert!(matches!(&aside, Err(seedwell_sync_net::SyncError::OnDemand(seedwell_sync_net::OnDemandError::Ignored, _))), "{aside:?}");
    assert!(b.h.od_item_at(&id, "docs/a.txt").unwrap().is_none(), "it left the folder");
    // An online-only file renamed so: nothing changes until its content is here.
    let far = b.h.od_rename(&id, "docs/old/c.txt", "docs/old/~c.tmp").await;
    assert!(matches!(&far, Err(seedwell_sync_net::SyncError::OnDemand(seedwell_sync_net::OnDemandError::IgnoredNotHere, _))), "{far:?}");
    assert!(b.h.od_item_at(&id, "docs/old/c.txt").unwrap().is_some());
    tokio::time::sleep(Duration::from_millis(600)).await;
    let src = fb.path().join("saved.txt");
    std::fs::write(&src, b"alpha, saved by Word").unwrap();
    assert_eq!(b.h.od_write(&id, "docs/a.txt", &src, None).await.unwrap(), "docs/a.txt");
    assert_eq!(b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap().id, doc.id);
    let gone = b.h.od_delete_seen(&id, "docs/a.txt", Some(seedwell_sync_net::DeleteSeen::File(doc.content_version.clone()))).await.unwrap();
    assert_eq!(gone, seedwell_sync::ondemand::Deleted::Deleted { items: 0, failed: vec![] }, "the file that left, let go of");
    until(30, "A has the saved version", || read(&fa.path().join("docs/a.txt")).as_deref() == Some(&b"alpha, saved by Word"[..])).await;
    assert!(!watch.missed(), "A's file was never deleted meanwhile");
    drop(watch);

    // A delete with nothing after it: announced once the window is over.
    let t0 = Instant::now();
    b.h.od_delete(&id, "big.bin").await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(fa.path().join("big.bin").exists(), "not yet: it may still be a save");
    until(30, "A deleted big.bin", || !fa.path().join("big.bin").exists()).await;
    assert!(t0.elapsed() >= seedwell_sync::ondemand::REPLACE_WINDOW, "{:?}", t0.elapsed());
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// A delete made while a session is already announcing (a slow link: it was woken by an earlier change and is still at
/// its batches) waits for the save as well: the full device still sees one edit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delete_made_while_a_session_announces_still_waits_for_the_save() {
    let (a, b, fa, fb, id) = pair().await;
    b.h.test_announce_pause(&id, Duration::from_millis(500));
    let watch = Watch::new(fa.path().join("docs/a.txt"));
    // A change wakes B's session, which goes on to announce after its pause.
    b.h.od_mkdir(&id, "made").await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    b.h.od_delete(&id, "docs/a.txt").await.unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    let src = fb.path().join("saved.txt");
    std::fs::write(&src, b"alpha, saved while announcing").unwrap();
    assert_eq!(b.h.od_write(&id, "docs/a.txt", &src, None).await.unwrap(), "docs/a.txt");
    until(30, "A has the saved version", || read(&fa.path().join("docs/a.txt")).as_deref() == Some(&b"alpha, saved while announcing"[..])).await;
    until(30, "A has the new folder", || fa.path().join("made").is_dir()).await;
    assert!(!watch.missed(), "A's file was never deleted meanwhile");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// A big document saved by replace: the new file takes a while to read in (hashed on the folder's core), and the delete
/// keeps waiting all that time. It stops waiting only once the new record is stored, so the full device never sees
/// the file missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_big_document_saved_by_replace_reaches_the_other_device_as_one_edit() {
    let (a, b, fa, fb, id) = pair().await;
    let doc = b.h.od_item_at(&id, "big.bin").unwrap().unwrap();
    let watch = Watch::new(fa.path().join("big.bin"));
    // The saved file is made before the delete: made between the two (48 MB, generated and written in a debug build
    // on a loaded machine), it took longer than the replace window, and the delete went on its own.
    let src = fb.path().join("saved.bin");
    let big: Vec<u8> = (0..48_000_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    std::fs::write(&src, &big).unwrap();
    b.h.od_delete(&id, "big.bin").await.unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(b.h.od_write(&id, "big.bin", &src, None).await.unwrap(), "big.bin");
    assert_eq!(b.h.od_item_at(&id, "big.bin").unwrap().unwrap().id, doc.id, "the same item");
    until(60, "A has the saved version", || std::fs::metadata(fa.path().join("big.bin")).is_ok_and(|m| m.len() == big.len() as u64)).await;
    assert!(!watch.missed(), "A's file was never deleted meanwhile");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// A save by replace whose new file takes longer to read in than the window (CI's debug Windows build hashing 48 MB in
/// over 4.4 s; a large video saved by replace on any device): the delete's wait used to end at the window while the
/// file was still being hashed, so the delete went out and the full device lost its file for seconds, then got it back
/// as a new item. The write is held mid-way here, past a shortened window: the delete waits while it goes on, the item
/// keeps its identifier, and the full device never sees the file missing. A delete with nothing written after it still
/// goes out after one window.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_save_by_replace_slower_than_the_window_still_reaches_the_other_device_as_one_edit() {
    let (a, b, fa, fb, id) = pair().await;
    let window = Duration::from_millis(2000);
    b.h.test_replace_window(&id, window, seedwell_sync::ondemand::WRITE_HOLD_MAX);
    let doc = b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap();
    let watch = Watch::new(fa.path().join("docs/a.txt"));
    // Everything the write needs is made before the delete, so the write begins well inside the window: the case is a
    // write that ends after it, not one that begins after it (a loaded machine once took longer than a 1 s window
    // between a delete, a 300 ms pause and the write's start, and the delete rightly went on its own).
    let src = fb.path().join("saved.txt");
    std::fs::write(&src, b"alpha, saved slowly").unwrap();
    // Read in for two windows, the core held all that time (as hashing a big file holds it).
    b.h.test_write_wait(&id, window * 2);
    b.h.od_delete(&id, "docs/a.txt").await.unwrap();
    let t = Instant::now();
    assert_eq!(b.h.od_write(&id, "docs/a.txt", &src, None).await.unwrap(), "docs/a.txt");
    assert!(t.elapsed() >= window * 2, "the write was held past the window");
    b.h.test_write_wait(&id, Duration::ZERO);
    assert_eq!(b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap().id, doc.id, "the same item");
    assert!(b.h.od_replace_hold(&id).is_none(), "the new record took the name");
    until(30, "A has the saved version", || read(&fa.path().join("docs/a.txt")).as_deref() == Some(&b"alpha, saved slowly"[..])).await;
    assert!(!watch.missed(), "A's file was never deleted meanwhile");
    drop(watch);

    // A delete with nothing written after it: announced once the window is over, not held for a write.
    let t0 = Instant::now();
    b.h.od_delete(&id, "big.bin").await.unwrap();
    until(30, "A deleted big.bin", || !fa.path().join("big.bin").exists()).await;
    assert!(t0.elapsed() >= window, "{:?}", t0.elapsed());
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The issues the folder shows at `path`.
fn issues_at(h: &SyncHandle, path: &str) -> Vec<String> {
    h.snapshot().folders.iter().flat_map(|f| f.issues.iter()).filter(|(p, _)| p == path).map(|(_, w)| w.clone()).collect()
}

/// A folder another device deleted that still holds a file this device does not sync and may not delete
/// (`~keep.tmp`, under the built-in `~*.tmp`): the Windows host keeps it as a plain folder, as a full folder keeps it,
/// and its sweep at the next start offers it again (`sync_create_item`: it adopts what is not a placeholder). The core
/// leaves it: `Ignored`, nothing recorded or sent, the full folder's issue shown once, however often it is offered. A
/// synced file put in it later takes it up again: the host adopts the folder first, then the file (twice, as its
/// `Adopt` does: the folder's adoption took the file already), and both reach the full device as one file. A folder at
/// a name nobody deleted, or one this device deleted itself, holding only such files, is a new empty folder, as a
/// full folder's scan records it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_deleted_elsewhere_that_the_host_kept_stays_out_until_a_synced_file_comes() {
    let (a, b, fa, fb, id) = pair().await;
    let place = fb.path().join("Shared");
    std::fs::create_dir_all(&place).unwrap();
    b.h.od_set_in_place(&id, true).await.unwrap();
    until(30, "B runs again", || b.h.od_item_at(&id, "docs/a.txt").is_ok()).await;
    std::fs::create_dir_all(fa.path().join("docs/old/sub")).unwrap();
    std::fs::write(fa.path().join("docs/old/sub/d.txt"), b"delta").unwrap();
    a.h.rescan(&id).unwrap();
    until(30, "B lists A's new file", || b.h.od_item_at(&id, "docs/old/sub/d.txt").ok().flatten().is_some()).await;
    // B's placeholders: docs/old/c.txt and docs/old/sub/d.txt filled; the user's Word temp file beside d.txt.
    fill_placeholder(&b.h, &id, &place, "docs/old/c.txt").await;
    fill_placeholder(&b.h, &id, &place, "docs/old/sub/d.txt").await;
    std::fs::write(place.join("docs/old/sub/~keep.tmp"), b"word's").unwrap();
    assert!(b.h.od_ignored(&id, "docs/old/sub/~keep.tmp", false).unwrap().is_some_and(|w| !w.deletable));

    // A deletes the folder. The host's steps: the placeholders go, the plain file and the folders above it stay.
    std::fs::remove_dir_all(fa.path().join("docs/old")).unwrap();
    a.h.rescan(&id).unwrap();
    until(30, "B took the delete", || b.h.od_item_at(&id, "docs/old").ok().flatten().is_none()).await;
    std::fs::remove_file(place.join("docs/old/c.txt")).unwrap();
    std::fs::remove_file(place.join("docs/old/sub/d.txt")).unwrap();

    // The next start: the host's sweep offers the plain folder, twice here (and again at every start).
    b.h.shutdown().await;
    let hb = device_at("Beta", b._state.path()).await;
    hb.add_address(&id, addr(&a)).unwrap();
    until(30, "B runs again", || hb.od_item_at(&id, "docs/a.txt").ok().flatten().is_some()).await;
    let kept = seedwell_sync::pull::kept_words("docs/old/sub/~keep.tmp");
    for _ in 0..2 {
        let e = hb.od_mkdir(&id, "docs/old").await.unwrap_err();
        assert!(matches!(&e, seedwell_sync_net::SyncError::OnDemand(seedwell_sync_net::OnDemandError::Ignored, w) if w == &kept), "{e}");
    }
    assert!(hb.od_item_at(&id, "docs/old").unwrap().is_none(), "not recorded");
    assert_eq!(issues_at(&hb, "docs/old"), std::slice::from_ref(&kept), "the full folder's issue, once");
    // Something B announces after it reaches A; the kept folder never does.
    std::fs::create_dir_all(place.join("later")).unwrap();
    hb.od_mkdir(&id, "later").await.unwrap();
    until(30, "A has B's later folder", || fa.path().join("later").is_dir()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!fa.path().join("docs/old").exists(), "the kept folder did not come back on A");

    // A synced file in it: the host adopts the folder (it holds a synced file now), then the file, then the file again.
    let new = place.join("docs/old/new.txt");
    std::fs::write(&new, b"new in the kept folder").unwrap();
    hb.od_mkdir(&id, "docs/old").await.unwrap();
    // What is in it: the folder below still holds only the temp file, so it stays kept, with the issue now.
    let e = hb.od_mkdir(&id, "docs/old/sub").await.unwrap_err();
    assert!(matches!(&e, seedwell_sync_net::SyncError::OnDemand(seedwell_sync_net::OnDemandError::Ignored, w) if w == &kept), "{e}");
    assert_eq!(issues_at(&hb, "docs/old/sub"), std::slice::from_ref(&kept));
    assert_eq!(hb.od_write(&id, "docs/old/new.txt", &new, None).await.unwrap(), "docs/old/new.txt");
    let item = hb.od_item_at(&id, "docs/old/new.txt").unwrap().unwrap();
    hb.od_hydrated(&id, "docs/old/new.txt", &item.content_version).await.unwrap();
    assert_eq!(hb.od_write(&id, "docs/old/new.txt", &new, None).await.unwrap(), "docs/old/new.txt", "adopted already: no conflict copy");
    assert_eq!(hb.od_item_at(&id, "docs/old/new.txt").unwrap().unwrap().id, item.id);
    assert!(issues_at(&hb, "docs/old").is_empty(), "taken up: the issue went");
    until(30, "A has the folder and its new file", || read(&fa.path().join("docs/old/new.txt")).as_deref() == Some(&b"new in the kept folder"[..])).await;
    let names: Vec<String> = std::fs::read_dir(fa.path().join("docs/old")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(names, ["new.txt"], "no conflict copy, no temp file");

    // Nobody deleted this one: a new folder, empty, as a full folder's scan records it.
    std::fs::create_dir_all(place.join("fresh")).unwrap();
    std::fs::write(place.join("fresh/~x.tmp"), b"x").unwrap();
    hb.od_mkdir(&id, "fresh").await.unwrap();
    // This device deleted this one itself: a folder made there again is new as well.
    hb.od_delete(&id, "later").await.unwrap();
    std::fs::write(place.join("later/~y.tmp"), b"y").unwrap();
    hb.od_mkdir(&id, "later").await.unwrap();
    assert!(hb.od_item_at(&id, "later").unwrap().is_some());
    until(30, "A has the new folder, empty", || fa.path().join("fresh").is_dir()).await;
    assert!(!fa.path().join("fresh/~x.tmp").exists());

    // Another device makes the kept folder below anew: it is in the folder again, and its issue is over.
    std::fs::create_dir_all(fa.path().join("docs/old/sub")).unwrap();
    std::fs::write(fa.path().join("docs/old/sub/e.txt"), b"echo").unwrap();
    a.h.rescan(&id).unwrap();
    until(30, "B lists A's folder made anew", || hb.od_item_at(&id, "docs/old/sub/e.txt").ok().flatten().is_some()).await;
    assert!(issues_at(&hb, "docs/old/sub").is_empty());
    // Deleted for real then (the host removes all of it but the temp file): the old issue does not come back.
    std::fs::remove_dir_all(fa.path().join("docs/old/sub")).unwrap();
    a.h.rescan(&id).unwrap();
    until(30, "B took A's delete", || hb.od_item_at(&id, "docs/old/sub").ok().flatten().is_none()).await;
    assert!(issues_at(&hb, "docs/old/sub").is_empty(), "no stale issue");
    a.h.shutdown().await;
    hb.shutdown().await;
}

/// The kept folders' ends. A kept folder's issue goes once nothing keeps it (Word closed its temp file), without the
/// host offering it again; the folder stays out even empty, since it is the one that was there when the delete came.
/// A folder the user makes later at a name another device deleted (Explorer's empty "New folder") is new: recorded,
/// it reaches the full device.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kept_folder_stays_out_empty_and_a_new_one_at_a_deleted_name_is_synced() {
    let (a, b, fa, fb, id) = pair().await;
    for d in ["left", "made"] {
        std::fs::create_dir_all(fa.path().join(d)).unwrap();
        std::fs::write(fa.path().join(format!("{d}/f.txt")), b"f").unwrap();
    }
    a.h.rescan(&id).unwrap();
    until(30, "B lists A's folders", || b.h.od_item_at(&id, "made/f.txt").ok().flatten().is_some() && b.h.od_item_at(&id, "left/f.txt").ok().flatten().is_some()).await;
    let place = fb.path().join("Shared");
    std::fs::create_dir_all(&place).unwrap();
    b.h.od_set_in_place(&id, true).await.unwrap();
    until(30, "B runs again", || b.h.od_item_at(&id, "left/f.txt").ok().flatten().is_some()).await;
    // The host's folder placeholders (their files online only), and Word's temp file in one.
    std::fs::create_dir_all(place.join("left")).unwrap();
    std::fs::create_dir_all(place.join("made")).unwrap();
    std::fs::write(place.join("left/~keep.tmp"), b"word's").unwrap();

    // A deletes both. The host: `made` goes (nothing kept it), `left` stays with the temp file.
    std::fs::remove_dir_all(fa.path().join("left")).unwrap();
    std::fs::remove_dir_all(fa.path().join("made")).unwrap();
    a.h.rescan(&id).unwrap();
    until(30, "B took the deletes", || b.h.od_item_at(&id, "left").ok().flatten().is_none() && b.h.od_item_at(&id, "made").ok().flatten().is_none()).await;
    std::fs::remove_dir(place.join("made")).unwrap();
    let kept = seedwell_sync::pull::kept_words("left/~keep.tmp");
    assert!(b.h.od_mkdir(&id, "left").await.is_err());
    assert_eq!(issues_at(&b.h, "left"), std::slice::from_ref(&kept));

    // Word closes the document: its temp file goes. The issue goes with it (looked at off the snapshot's thread).
    std::fs::remove_file(place.join("left/~keep.tmp")).unwrap();
    until(10, "the issue is over", || issues_at(&b.h, "left").is_empty()).await;
    // Offered again, empty: still the folder that was there when the delete came, so it stays out, with no issue.
    let e = b.h.od_mkdir(&id, "left").await.unwrap_err();
    assert!(matches!(&e, seedwell_sync_net::SyncError::OnDemand(seedwell_sync_net::OnDemandError::Ignored, _)), "{e}");
    assert!(issues_at(&b.h, "left").is_empty());

    // Later the user makes an empty "made" again: new, so recorded, and it reaches A.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    std::fs::create_dir(place.join("made")).unwrap();
    b.h.od_mkdir(&id, "made").await.unwrap();
    until(30, "A has the new empty folder", || fa.path().join("made").is_dir()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!fa.path().join("left").exists(), "the kept folder stays out");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// One device with an on-demand folder holding `docs/a.txt` ("alpha", downloaded): a host with no other device.
async fn solo_on_demand() -> (Device, tempfile::TempDir, FolderId) {
    let d = device("Solo").await;
    let files = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(files.path().join("Shared/docs")).unwrap();
    std::fs::write(files.path().join("Shared/docs/a.txt"), b"alpha").unwrap();
    let id: FolderId = d.h.add_folder(files.path().join("Shared")).await.unwrap().id.parse().unwrap();
    until(30, "the folder is scanned", || d.h.snapshot().folders.iter().any(|f| f.files >= 1)).await;
    d.h.set_on_demand(&id, true, None).await.unwrap();
    (d, files, id)
}

/// The failure: the host's file changes while the core copies it into the cache (a save landing during the copy), and
/// the copy, which may hold old and new bytes mixed, is recorded as the file's content and sent to other devices.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_file_changed_during_its_copy_is_never_recorded_as_its_content() {
    let (d, files, id) = solo_on_demand().await;
    let base = d.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap().content_version;
    let src = files.path().join("edit.txt");
    std::fs::write(&src, b"first save").unwrap();

    // Saved again during the first copy: the copy is made again, and the second save is the content.
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (s, f) = (seen.clone(), src.clone());
    let hook = move |attempt| {
        s.lock().unwrap().push(attempt);
        if attempt == 0 {
            std::fs::write(&f, b"second save, longer").unwrap();
        }
    };
    seedwell_platform::fs::test_while_copying(&src, Some(Box::new(hook)));
    let written = d.h.od_write(&id, "docs/a.txt", &src, Some(&base)).await;
    seedwell_platform::fs::test_while_copying(&src, None);
    assert_eq!(written.unwrap(), "docs/a.txt");
    assert_eq!(*seen.lock().unwrap(), [0, 1], "copied a second time");
    assert_eq!(read(&d.h.od_cache_path(&id, "docs/a.txt").unwrap()).as_deref(), Some(&b"second save, longer"[..]));
    let item = d.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap();
    assert_eq!(item.size, 19, "the record is the second save's");

    // Changed during every copy: refused for now (the host offers it again), and nothing is recorded.
    let f = src.clone();
    seedwell_platform::fs::test_while_copying(&src, Some(Box::new(move |n| std::fs::write(&f, vec![b'x'; 30 + n as usize]).unwrap())));
    let refused = d.h.od_write(&id, "docs/a.txt", &src, Some(&item.content_version)).await;
    seedwell_platform::fs::test_while_copying(&src, None);
    match refused {
        Err(seedwell_sync_net::SyncError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::ResourceBusy, "{e}"),
        other => panic!("not refused for now: {other:?}"),
    }
    let after = d.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap();
    assert_eq!((after.content_version, after.size), (item.content_version, 19), "the record stays");
    assert_eq!(read(&d.h.od_cache_path(&id, "docs/a.txt").unwrap()).as_deref(), Some(&b"second save, longer"[..]));
    d.h.shutdown().await;
}

/// The failure (Windows, seen on the PC: 8 to 13 of 40 saves refused each run): the core's copy of a user's file
/// opens it without `FILE_SHARE_WRITE` (`CopyFileExW`), so another program's save during the copy fails with "being
/// used by another process". As the host does: files adopted one after another (`sync_create_item`) while a program
/// keeps saving one of them. On Unix nothing locks a file, so it can fail only on Windows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_program_saving_a_file_is_never_refused_while_the_core_copies_it() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (d, files, id) = solo_on_demand().await;
    let src = files.path().join("busy.bin");
    std::fs::write(&src, vec![3u8; 8 << 20]).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let (st, f) = (stop.clone(), src.clone());
    let writer = std::thread::spawn(move || {
        let (mut saves, mut refused) = (0, Vec::new());
        while !st.load(Ordering::Relaxed) {
            match std::fs::OpenOptions::new().write(true).open(&f) {
                // The same bytes again: the opens are what is tested.
                Ok(file) => {
                    seedwell_platform::fs::write_all_at(&file, &[3u8; 4096], 0).unwrap();
                    saves += 1;
                }
                Err(e) => refused.push(e.to_string()),
            }
        }
        (saves, refused)
    });
    for n in 0..40 {
        // A copy that overlapped a save may be refused for now; never with another error.
        match d.h.od_write(&id, &format!("adopted/{n}.bin"), &src, None).await {
            Ok(_) => {}
            Err(seedwell_sync_net::SyncError::Io(e)) if e.kind() == std::io::ErrorKind::ResourceBusy => {}
            Err(e) => panic!("adopting {n}: {e}"),
        }
    }
    stop.store(true, Ordering::Relaxed);
    let (saves, refused) = writer.join().unwrap();
    assert!(saves > 0);
    assert!(refused.is_empty(), "{} of {} saves refused: {:?}", refused.len(), saves + refused.len(), refused.first());
    d.h.shutdown().await;
}

/// The stall of the tests whose fetches wait on batches that come or end here: above the pauses a busy runner makes in
/// serving a batch (a second was met on Windows CI while a batch's last files still came), so only a fetch that gives up
/// while it should not fails them.
const FETCH_STALL_HERE: Duration = Duration::from_secs(4);
/// How long those tests hold each batch at its end: twice the stall, so a fetch that counts the hold as a stall gives
/// up during it.
const BATCH_END_HELD: Duration = Duration::from_secs(8);
/// The stall of the tests whose fetch waits its turn behind other files' batch: a file waiting its turn gets none of
/// its bytes further (only its own bytes count, `od_fetch_wait`), so it waits within a stall, and this one is well
/// above what those tests make it wait (a batch held [`BATCH_END_HELD`] at its end, or some 9 s of another device's
/// files).
const FETCH_STALL_QUEUED: Duration = Duration::from_secs(20);

/// The failures of fetching many small files in batches (the hashed files' lane runs up to
/// `seedwell_sync::lazy::BATCH_FILES` builds together, one stream of requests for all of them): a fetch of a file whose
/// bytes are all here, in a batch that has not ended yet (its other files still coming, its last flushes slow under
/// load), gives up with "not here yet" (its device sends nothing more of it, or went away), or the files come one
/// job, one round trip, one end at a time. Asked as Finder asks (a short wait, again and again) for a folder of 100
/// small files and for one file in it, with every batch's end held 8 s and 4 s without a byte a stall: both answer
/// coming until they are here, and all of them come in a few batches (one job each would take 100 holds, 800 s).
/// (The stall is above a busy runner's pauses in serving, which a stall of a second met on Windows CI while a batch's
/// last files still came, and below the hold, so a give-up while a batch is ending is still caught.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_of_small_files_comes_in_batches_and_each_file_of_a_batch_is_coming_until_it_is_here() {
    use seedwell_sync_net::service::FetchWait;
    let n = 100;
    for maker_leaves in [false, true] {
        let (a, b) = (device("Alpha").await, device("Beta").await);
        let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::create_dir_all(fa.path().join("docs")).unwrap();
        let body = |i: usize| format!("note {i}: {}", "x".repeat(i * 37)).into_bytes();
        for i in 0..n {
            std::fs::write(fa.path().join(format!("docs/n{i:03}.txt")), body(i)).unwrap();
        }
        let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
        let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
        b.h.join_folder_on_demand(&link, fb.path().join("Shared")).await.unwrap();
        b.h.add_address(&id, addr(&a)).unwrap();
        let last = format!("docs/n{:03}.txt", n - 1);
        until(30, "B lists A's files", || b.h.od_item_at(&id, &last).ok().flatten().is_some()).await;
        b.h.test_fetch_times(Duration::ZERO, FETCH_STALL_HERE);
        b.h.test_job_hold(BATCH_END_HELD);
        let end = Instant::now() + Duration::from_secs(90);
        let (mut held, mut left) = (0, false);
        let (mut folder_here, mut file_here) = (false, false);
        while !(folder_here && file_here) {
            assert!(Instant::now() < end, "not here in a minute: one job a file? (the maker left: {maker_leaves})");
            for (path, here) in [("docs", &mut folder_here), ("docs/n050.txt", &mut file_here)] {
                if *here {
                    continue;
                }
                match b.h.od_fetch_wait(&id, path, Duration::from_millis(300)).await {
                    Ok(FetchWait::Here(_)) => *here = true,
                    Ok(FetchWait::Coming { .. }) => {}
                    Err(e) => panic!("{path}: the fetch gave up while its batch was ending: {e} (the maker left: {maker_leaves})"),
                }
            }
            if b.h.test_jobs_held() > 0 {
                held += 1;
                // (Once every byte is here: what is still to come of a later batch could not come without it.)
                let all = (0..n).all(|i| b.h.od_progress(&id, &format!("docs/n{i:03}.txt")).is_ok_and(|p| p.done == p.total));
                if maker_leaves && !left && all {
                    a.h.shutdown().await;
                    left = true;
                }
            }
        }
        assert_eq!(left, maker_leaves, "the maker left once all of it was here");
        for i in 0..n {
            let at = b.h.od_cache_path(&id, &format!("docs/n{i:03}.txt")).unwrap();
            assert_eq!(read(&at), Some(body(i)), "docs/n{i:03}.txt");
        }
        assert!(held >= 4, "asked only {held} times while a batch was ending");
        if !left {
            a.h.shutdown().await;
        }
        b.h.shutdown().await;
    }
}

/// The failure (this Mac under load, the timing tests at utility priority): every byte of a batch of a folder's small
/// files came at once, and this device then wrote them one after another, slowly (each file's last steps, a flush
/// handed to the drive); for 4 s no byte came from the device that has them, and the folder's fetch gave up with "the
/// devices that have it sent none of it", though the wait was this device's own and it was getting further, file
/// after file. Here each of 30 files holds the batch 300 ms once whole (9 s of writing in all), and 3 s without
/// anything new is a stall (ten files' pauses, so a thread run late under load is no stall, while the writing outlasts
/// it three times over): asked as Finder asks (a short wait, again and again), the folder answers coming until it is
/// here, never an error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_this_device_writes_slowly_is_coming_until_it_is_here() {
    use seedwell_sync_net::service::FetchWait;
    let n = 30;
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::create_dir_all(fa.path().join("docs")).unwrap();
    let body = |i: usize| format!("note {i}: {}", "z".repeat(i * 29)).into_bytes();
    for i in 0..n {
        std::fs::write(fa.path().join(format!("docs/n{i:02}.txt")), body(i)).unwrap();
    }
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    b.h.join_folder_on_demand(&link, fb.path().join("Shared")).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    let last = format!("docs/n{:02}.txt", n - 1);
    until(30, "B lists A's files", || b.h.od_item_at(&id, &last).ok().flatten().is_some()).await;
    b.h.test_fetch_times(Duration::ZERO, Duration::from_secs(3));
    b.h.test_build_file_wait(Duration::from_millis(300));
    let end = Instant::now() + Duration::from_secs(90);
    loop {
        assert!(Instant::now() < end, "not here in 90 s");
        match b.h.od_fetch_wait(&id, "docs", Duration::from_millis(300)).await {
            Ok(FetchWait::Here(_)) => break,
            Ok(FetchWait::Coming { .. }) => {}
            Err(e) => panic!("the fetch gave up while this device wrote its files: {e}"),
        }
    }
    for i in 0..n {
        let at = b.h.od_cache_path(&id, &format!("docs/n{i:02}.txt")).unwrap();
        assert_eq!(read(&at), Some(body(i)), "docs/n{i:02}.txt");
    }
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure (Windows CI, 0.1.24's candidate): a fetch whose files wait their turn in the hashed files' lane behind
/// a batch that has every byte and is ending (its flushes slow, a virus scanner reading the new files) gets no byte for
/// longer than the stall and gives up with "the devices that have it sent none of it", though the wait is this
/// device's own; Explorer shows the give-up as an error. As the hosts ask (a short wait, again and again): one file's
/// batch is held at its end 8 s, within the stall (a fetch waiting its turn gets none of its own bytes further, so it
/// waits its turn within a stall: [`FETCH_STALL_QUEUED`]), and a folder and a file in it asked for meanwhile, queued
/// behind it, answer coming until they are here, never an error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_queued_behind_a_batch_that_is_ending_is_coming_until_it_is_here() {
    use seedwell_sync_net::service::FetchWait;
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::create_dir_all(fa.path().join("docs")).unwrap();
    std::fs::write(fa.path().join("first.txt"), b"the first batch").unwrap();
    let body = |i: usize| format!("note {i}: {}", "y".repeat(i * 41)).into_bytes();
    for i in 0..20 {
        std::fs::write(fa.path().join(format!("docs/n{i:02}.txt")), body(i)).unwrap();
    }
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    b.h.join_folder_on_demand(&link, fb.path().join("Shared")).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "B lists A's files", || {
        b.h.od_item_at(&id, "docs/n19.txt").ok().flatten().is_some() && b.h.od_item_at(&id, "first.txt").ok().flatten().is_some()
    })
    .await;
    b.h.test_fetch_times(Duration::ZERO, FETCH_STALL_QUEUED);
    b.h.test_job_hold(BATCH_END_HELD);
    let end = Instant::now() + Duration::from_secs(120);
    // The first file's batch, alone, comes to its end and is held there.
    while b.h.test_jobs_held() == 0 {
        assert!(Instant::now() < end, "first.txt's batch never ended");
        if let Err(e) = b.h.od_fetch_wait(&id, "first.txt", Duration::from_millis(100)).await {
            panic!("first.txt: {e}");
        }
    }
    let (mut asked_while_held, mut here) = (0, [false; 3]);
    while here.iter().any(|h| !h) {
        assert!(Instant::now() < end, "not here in a minute");
        let held = b.h.test_jobs_held() > 0;
        for (path, here) in ["docs", "docs/n07.txt", "first.txt"].into_iter().zip(here.iter_mut()) {
            if *here {
                continue;
            }
            match b.h.od_fetch_wait(&id, path, Duration::from_millis(300)).await {
                Ok(FetchWait::Here(_)) => *here = true,
                Ok(FetchWait::Coming { .. }) => {}
                Err(e) => panic!("{path}: gave up while waiting behind a batch that is ending: {e}"),
            }
        }
        asked_while_held += usize::from(held);
    }
    for i in 0..20 {
        assert_eq!(read(&b.h.od_cache_path(&id, &format!("docs/n{i:02}.txt")).unwrap()), Some(body(i)), "docs/n{i:02}.txt");
    }
    // (Asked while a batch was held for more than a stall: the case to test.)
    assert!(asked_while_held >= 4, "asked only {asked_while_held} times while a batch was held");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: a file waiting its turn in the hashed files' lane behind a batch that comes, steadily, from another
/// device is judged stalled, as its own device sends nothing of it while it waits (nothing of it is asked yet), and
/// gives up with "the devices that have it sent none of it"; Explorer shows an error for a file that was next in line.
/// Alpha alone holds a folder of 300 small files (B's download limited: some 9 s for them), Gamma alone `q.txt` (the
/// two cannot reach each other). As the hosts ask (a short wait, again and again), `q.txt` asked for once the batch is
/// under way answers coming until it is here, never an error, having waited behind the batch (within the stall: a file
/// waiting its turn gets none of its own bytes further, [`FETCH_STALL_QUEUED`]).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_queued_behind_a_batch_from_another_device_is_coming_until_it_is_here() {
    use seedwell_sync_net::service::FetchWait;
    let (a, b, c) = (device("Alpha").await, device("Beta").await, device("Gamma").await);
    let (fa, fb, fc) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("seed.txt"), b"all three").unwrap();
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    b.h.join_folder_on_demand(&link, fb.path().join("Shared")).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    c.h.join_folder(&link, fc.path().join("Shared")).await.unwrap();
    c.h.add_address(&id, addr(&a)).unwrap();
    c.h.add_address(&id, addr(&b)).unwrap();
    b.h.add_address(&id, addr(&c)).unwrap();
    until(30, "C has the folder", || fc.path().join("Shared/seed.txt").exists()).await;
    until(30, "B is in touch with both", || b.h.snapshot().devices.len() == 2).await;
    // From now on Alpha and Gamma cannot reach each other: what each adds, only it holds.
    a.h.test_refuse_direct(c.h.device_id());
    c.h.test_refuse_direct(a.h.device_id());
    let n = 300;
    let body = |i: usize| noise(8 << 10, i as u64 + 1);
    std::fs::create_dir_all(fa.path().join("batch")).unwrap();
    for i in 0..n {
        std::fs::write(fa.path().join(format!("batch/f{i:03}.bin")), body(i)).unwrap();
    }
    std::fs::write(fc.path().join("Shared/q.txt"), b"held by Gamma alone").unwrap();
    let _ = a.h.rescan(&id);
    let _ = c.h.rescan(&id);
    // Timed by its progress, not by a clock: on a loaded machine A's scan and B's index batches of 300 files each
    // commit to a disk that every test shares (a full flush took seconds there, the core held meanwhile), and the
    // listing took 52 s once. What fails is a listing that stops getting further.
    let listed = |d: &Device| (0..n).filter(|i| d.h.od_item_at(&id, &format!("batch/f{i:03}.bin")).ok().flatten().is_some()).count();
    until_moving(30, "B lists both", || {
        let (on_a, on_b, q) = (listed(&a), listed(&b), b.h.od_item_at(&id, "q.txt").ok().flatten().is_some());
        (on_b == n && q, (on_a, on_b, q))
    })
    .await;
    b.h.test_limit_lan(true);
    b.h.set_settings(seedwell_sync_net::config::Settings { down_kib: 256, ..b.h.settings() }).unwrap();
    b.h.test_fetch_times(Duration::ZERO, FETCH_STALL_QUEUED);
    let end = Instant::now() + Duration::from_secs(90);
    let whole = |i: usize| b.h.od_progress(&id, &format!("batch/f{i:03}.bin")).is_ok_and(|p| p.done == p.total);
    // The batch from Alpha is under way.
    while !(0..n).any(whole) {
        assert!(Instant::now() < end, "the batch never started");
        if let Err(e) = b.h.od_fetch_wait(&id, "batch", Duration::from_millis(100)).await {
            panic!("batch: {e}");
        }
    }
    let (mut here, mut behind) = ([false; 2], None::<(Instant, Instant)>);
    while here.iter().any(|h| !h) {
        assert!(Instant::now() < end, "not here in time");
        let batch_left = !(0..n).all(whole);
        let asked_at = Instant::now();
        for (path, here) in ["q.txt", "batch"].into_iter().zip(here.iter_mut()) {
            if *here {
                continue;
            }
            match b.h.od_fetch_wait(&id, path, Duration::from_millis(300)).await {
                Ok(FetchWait::Here(_)) => *here = true,
                Ok(FetchWait::Coming { .. }) => {}
                Err(e) => panic!("{path}: gave up while it waited its turn behind a batch that comes: {e}"),
            }
        }
        if batch_left && !here[0] {
            behind = Some((behind.map_or(asked_at, |(first, _)| first), Instant::now()));
        }
    }
    assert_eq!(read(&b.h.od_cache_path(&id, "q.txt").unwrap()).as_deref(), Some(&b"held by Gamma alone"[..]));
    // (q.txt waited behind the batch: the case to test.)
    let behind = behind.map_or(Duration::ZERO, |(first, last)| last - first);
    assert!(behind > Duration::from_secs(1), "q.txt waited behind the batch only {behind:?}");
    for d in [a, b, c] {
        d.h.shutdown().await;
    }
}

/// Asks the host's way (a short wait, again and again) for `path` until it is here, and returns how many of `kept`'s
/// files were whole then. Panics if the fetch gives up.
async fn ask_until_here(b: &Device, id: &FolderId, path: &str, kept: &[String]) -> usize {
    use seedwell_sync_net::service::FetchWait;
    let end = Instant::now() + Duration::from_secs(120);
    loop {
        assert!(Instant::now() < end, "{path} not here in 120 s");
        match b.h.od_fetch_wait(id, path, Duration::from_millis(200)).await {
            Ok(FetchWait::Here(_)) => break,
            Ok(FetchWait::Coming { .. }) => {}
            Err(e) => panic!("{path}: gave up behind the kept folder's files: {e}"),
        }
    }
    kept.iter().filter(|k| b.h.od_progress(id, k).is_ok_and(|p| p.done == p.total)).count()
}

/// The failure: a file the host asks for waits its turn behind background work queued before it in the folder's lane
/// (a kept folder filling), so its own bytes stand still for as long as all of that takes: past the stall it gives up
/// ("not here yet"), and Finder or Explorer shows an error for one file while a folder fills. B keeps `kept`, 48 files
/// of 1 MiB that Alpha holds (three batches, B's download limited to some 12 s for them); once the first of them is
/// whole the host asks for `asked.bin`: it is here while a whole batch of the kept files is still to come (waiting its
/// turn, it would come after all 48).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_a_host_asks_for_goes_ahead_of_a_kept_folder_filling() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::create_dir_all(fa.path().join("kept")).unwrap();
    let n = 48;
    let kept: Vec<String> = (0..n).map(|i| format!("kept/k{i:02}.bin")).collect();
    for (i, k) in kept.iter().enumerate() {
        std::fs::write(fa.path().join(k), noise(1 << 20, 300 + i as u64)).unwrap();
    }
    let asked = noise(64 << 10, 299);
    std::fs::write(fa.path().join("asked.bin"), &asked).unwrap();
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    b.h.join_folder_on_demand(&link, fb.path().join("Shared")).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "B lists A's files", || kept.iter().chain([&"asked.bin".to_string()]).all(|p| b.h.od_item_at(&id, p).ok().flatten().is_some())).await;
    b.h.test_limit_lan(true);
    b.h.set_settings(seedwell_sync_net::config::Settings { down_kib: 4096, ..b.h.settings() }).unwrap();
    b.h.od_pin(&id, "kept", true).await.unwrap();
    let whole = |k: &String| b.h.od_progress(&id, k).is_ok_and(|p| p.done == p.total);
    until(60, "the kept folder fills", || kept.iter().any(whole)).await;
    let at_once = ask_until_here(&b, &id, "asked.bin", &kept).await;
    assert_eq!(read(&b.h.od_cache_path(&id, "asked.bin").unwrap()), Some(asked));
    assert!(at_once <= n - 16, "asked.bin waited its turn behind the kept folder: {at_once} of its {n} files were whole first");
    until(120, "the kept folder is here", || kept.iter().all(whole)).await;
    for d in [a, b] {
        d.h.shutdown().await;
    }
}

/// The failure: **a window of a big file outlasts the stall on a slow link**. A file a host asks for is given way to
/// between windows, and a window was 64 MiB whatever the link: at 1 MiB/s a minute, so the file got none of its bytes
/// for longer than the stall and gave up ("not here yet"; Cloud Files cancels it). B keeps `kept` (one 24 MiB file
/// Alpha holds, hashed: fetched in windows of chunks), B's download limited to 1 MiB/s, the stall 8 s; once the big
/// file has bytes here, the host asks for `asked.bin`: it comes without giving up (each window a few seconds of the
/// link), before the big file is whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_a_host_asks_for_mid_window_of_a_big_file_comes_within_the_stall_on_a_slow_link() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::create_dir_all(fa.path().join("kept")).unwrap();
    let big = noise(24 << 20, 501);
    std::fs::write(fa.path().join("kept/big.bin"), &big).unwrap();
    let asked = noise(64 << 10, 502);
    std::fs::write(fa.path().join("asked.bin"), &asked).unwrap();
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    b.h.join_folder_on_demand(&link, fb.path().join("Shared")).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "B lists A's files", || ["kept/big.bin", "asked.bin"].iter().all(|p| b.h.od_item_at(&id, p).ok().flatten().is_some())).await;
    b.h.test_limit_lan(true);
    b.h.set_settings(seedwell_sync_net::config::Settings { down_kib: 1024, ..b.h.settings() }).unwrap();
    b.h.test_fetch_times(seedwell_sync_net::service::FETCH_GRACE, Duration::from_secs(8));
    b.h.od_pin(&id, "kept", true).await.unwrap();
    until(60, "the big file comes", || b.h.od_progress(&id, "kept/big.bin").is_ok_and(|p| p.done > 0)).await;
    let kept = ["kept/big.bin".to_string()];
    assert_eq!(ask_until_here(&b, &id, "asked.bin", &kept).await, 0, "asked.bin came only after the big file");
    assert_eq!(read(&b.h.od_cache_path(&id, "asked.bin").unwrap()), Some(asked));
    for d in [a, b] {
        d.h.shutdown().await;
    }
}

/// The failure: **a link is held to its start window** (each window a round of asks and answers, so a fast link
/// carries less): the rate is never measured over a real transfer, or the window is not sized from it. B joins a folder
/// with a 96 MiB file over loopback, unlimited: its last window was sized from a measured rate (a sample ends at 16 MiB
/// whatever the time, so by the fifth window), and is the size that rate gives. No wall-clock bound: a slow machine
/// measures a lower rate and gets the window for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fast_link_gets_big_windows() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let big = noise(96 << 20, 503);
    std::fs::write(fa.path().join("big.bin"), &big).unwrap();
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let at = fb.path().join("Shared");
    b.h.join_folder(&link, at.clone()).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(180, "B has the file", || std::fs::metadata(at.join("big.bin")).is_ok_and(|m| m.len() == big.len() as u64)).await;
    let (w, rates, limit) = b.h.test_window_last().expect("no window was sized");
    assert_eq!(limit, None);
    assert!(!rates.is_empty() && rates.iter().all(Option::is_some), "the last window ({w} bytes) was sized with no rate measured: {rates:?}");
    assert_eq!(w, seedwell_sync_net::limit::size_window(&rates, None, seedwell_sync_net::limit::WINDOW_MAX), "not the window of the rate {rates:?}");
    for d in [a, b] {
        d.h.shutdown().await;
    }
}

/// The failure: a batch of background work already running holds up a file the host asks for until it ends, however
/// long that is: a kept film streaming (its lane runs one stream at a time) keeps a small file the host asks for
/// waiting minutes, past the stall. The background stream gives way at its next piece, keeping what came: Alpha's
/// files are listed first (unhashed: they stream), B keeps `kept` (one 40 MB film, five pieces, each served after a
/// two seconds' pause), and once the film's first piece is here the host asks for `asked.bin`: it is here before the
/// film, which then comes whole, from where it stopped: no byte of it that came before the give-way is fetched again
/// (a give-way that threw the film's temp file away, or did not keep where it was, fetches it all again).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_background_stream_gives_way_to_a_file_a_host_asks_for() {
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("seed.txt"), b"seed").unwrap();
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    until(30, "A has scanned", || a.h.snapshot().folders.iter().any(|f| f.id == id.to_string() && f.state == seedwell_sync_net::status::FolderState::UpToDate)).await;
    // Marked on demand for the others: what is added from now on is listed, not hashed.
    a.h.set_files_on_demand(&id, true, None).await.unwrap();
    std::fs::create_dir_all(fa.path().join("kept")).unwrap();
    let film = noise(40_000_000, 401);
    std::fs::write(fa.path().join("kept/film.bin"), &film).unwrap();
    let asked = noise(64 << 10, 402);
    std::fs::write(fa.path().join("asked.bin"), &asked).unwrap();
    a.h.rescan(&id).unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    b.h.join_folder_on_demand(&link, fb.path().join("Shared")).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "B lists A's files", || ["kept/film.bin", "asked.bin"].iter().all(|p| b.h.od_item_at(&id, p).ok().flatten().is_some())).await;
    a.h.test_stream_wait(Duration::from_secs(2));
    b.h.od_pin(&id, "kept", true).await.unwrap();
    until(60, "the film streams", || b.h.od_progress(&id, "kept/film.bin").is_ok_and(|p| p.done > 0)).await;
    let kept = ["kept/film.bin".to_string()];
    assert_eq!(ask_until_here(&b, &id, "asked.bin", &kept).await, 0, "asked.bin waited for the whole film to stream");
    assert_eq!(read(&b.h.od_cache_path(&id, "asked.bin").unwrap()), Some(asked));
    // The film's bytes that came so far (before the give-way, and any since it went on).
    let before = b.h.test_bytes_fetched(&id) - (64 << 10);
    assert!(before > 0, "nothing of the film came before the give-way");
    a.h.test_stream_wait(Duration::ZERO);
    let at = b.h.od_cache_path(&id, "kept/film.bin").unwrap();
    until(120, "the film is here, whole", || read(&at).is_some_and(|b| b == film)).await;
    // Each byte once, the film's and asked.bin's: the give-way kept what came, and the film went on from there.
    let fetched = b.h.test_bytes_fetched(&id);
    let once = film.len() as u64 + (64 << 10);
    assert_eq!(fetched, once, "of the film's first {before} bytes, some came again (or more than the film and asked.bin came)");
    for d in [a, b] {
        d.h.shutdown().await;
    }
}

/// The failure the exemptions from the stall could bring: a fetch that waits on a device that stopped sending never
/// gives up (Cloud Files cancels it after 60 s with nothing said). A batch whose other files came, and a file queued
/// behind that batch, are not this device's own wait: Alpha sends every file of `docs` but one, and nothing of that
/// one; a stall is a second. The folder, and a file queued behind its batch, give up within seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_behind_a_batch_that_a_device_stopped_sending_gives_up() {
    use seedwell_sync_net::service::FetchWait;
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::create_dir_all(fa.path().join("docs")).unwrap();
    for i in 0..10 {
        std::fs::write(fa.path().join(format!("docs/n{i}.txt")), format!("note {i}")).unwrap();
    }
    std::fs::write(fa.path().join("late.txt"), b"queued behind").unwrap();
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    b.h.join_folder_on_demand(&link, fb.path().join("Shared")).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "B lists A's files", || b.h.od_item_at(&id, "docs/n9.txt").ok().flatten().is_some() && b.h.od_item_at(&id, "late.txt").ok().flatten().is_some()).await;
    a.h.test_serve_hold(Some("docs/n5"));
    b.h.test_fetch_times(Duration::ZERO, Duration::from_secs(1));
    let t = Instant::now();
    let under_way = || (0..10).filter(|&i| i != 5).any(|i| b.h.od_progress(&id, &format!("docs/n{i}.txt")).is_ok_and(|p| p.done == p.total));
    let (mut gave_up, mut asked_late, mut late_queued) = ([false; 2], false, false);
    while gave_up.iter().any(|g| !g) {
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "still waiting after {:?}: {gave_up:?} (late asked: {asked_late}, {:?}, docs/n5: {:?}, n4: {:?})",
            t.elapsed(),
            b.h.od_progress(&id, "late.txt"),
            b.h.od_progress(&id, "docs/n5.txt"),
            b.h.od_progress(&id, "docs/n4.txt")
        );
        // late.txt is asked for once the batch of docs is under way (a file of it here): it waits behind it.
        asked_late = asked_late || under_way();
        for (path, gave_up) in ["docs", "late.txt"].into_iter().zip(gave_up.iter_mut()) {
            if *gave_up || (path == "late.txt" && !asked_late) {
                continue;
            }
            match b.h.od_fetch_wait(&id, path, Duration::from_millis(300)).await {
                // (late.txt waits its turn in the lane, behind the stuck batch: what its lane's progress is about.)
                Ok(FetchWait::Coming { .. }) => late_queued |= path == "late.txt" && b.h.test_lane_queued(&id, "late.txt"),
                Ok(FetchWait::Here(_)) => panic!("{path}: here, though Alpha sends nothing of docs/n5.txt"),
                Err(e) => {
                    assert!(not_here_yet(&e) && e.to_string().contains("sent none of it"), "{path}: {e}");
                    *gave_up = true;
                }
            }
        }
    }
    assert!(late_queued, "late.txt never waited its turn in the lane");
    a.h.test_serve_hold(None);
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: a batch ending in one of the folder's lanes counts as this device holding up every fetch of the
/// folder, so a file whose device stopped sending it never gives up while other downloads keep ending batches (Cloud
/// Files cancels it after 60 s with nothing said). Alpha sends nothing of `x.txt` (a hashed file, its build in the
/// builds' lane), while the unhashed files of `streams` come one by one in the streams' lane, each held 5 s at its end;
/// a stall is 2 s. The fetch of `x.txt` gives up within seconds, while those batches are ending.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_a_device_stopped_sending_gives_up_while_another_lane_ends_its_batches() {
    use seedwell_sync_net::service::FetchWait;
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(fa.path().join("x.txt"), b"hashed, and never sent").unwrap();
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    b.h.join_folder_on_demand(&link, fb.path().join("Shared")).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "B lists x.txt", || b.h.od_item_at(&id, "x.txt").ok().flatten().is_some()).await;
    // Files on demand on Alpha: what it finds from now on is listed, not hashed, and streams to B.
    a.h.set_files_on_demand(&id, true, None).await.unwrap();
    std::fs::create_dir_all(fa.path().join("streams")).unwrap();
    for i in 0..6 {
        std::fs::write(fa.path().join(format!("streams/s{i}.txt")), format!("streamed {i}: {}", "z".repeat(2000))).unwrap();
    }
    let _ = a.h.rescan(&id);
    until(30, "B lists the streams", || b.h.od_item_at(&id, "streams/s5.txt").ok().flatten().is_some()).await;
    a.h.test_serve_hold(Some("x.txt"));
    b.h.test_fetch_times(Duration::ZERO, Duration::from_secs(2));
    b.h.test_job_hold(Duration::from_secs(5));
    let t = Instant::now();
    assert!(matches!(b.h.od_fetch_wait(&id, "x.txt", Duration::from_millis(100)).await, Ok(FetchWait::Coming { .. })));
    b.h.od_request(&id, "streams").await.unwrap();
    let mut held = 0;
    let e = loop {
        assert!(t.elapsed() < Duration::from_secs(15), "x.txt still coming after {:?} ({held} asks while a batch was ending)", t.elapsed());
        held += usize::from(b.h.test_jobs_held() > 0);
        match b.h.od_fetch_wait(&id, "x.txt", Duration::from_millis(300)).await {
            Ok(FetchWait::Coming { .. }) => {}
            Ok(FetchWait::Here(_)) => panic!("x.txt: here, though Alpha sends nothing of it"),
            Err(e) => break e,
        }
    };
    assert!(not_here_yet(&e) && e.to_string().contains("sent none of it"), "{e}");
    assert!(held > 0, "no batch was ending while x.txt was waited on");
    a.h.test_serve_hold(None);
    b.h.test_job_hold(Duration::ZERO);
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: what a folder notes of a fetch (its ask, its watch, a pass owed) stays after the fetch gave up or
/// failed, one entry per path ever fetched and not got: a leak over a long run of a host asking for many files. A fetch
/// that gets none of the file gives up, and nothing of it stays noted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_that_gives_up_leaves_nothing_noted() {
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.test_fetch_times(Duration::ZERO, Duration::from_millis(500));
    // The pull holds back longer than the stall: nothing comes.
    b.h.test_fetch_wait(Duration::from_secs(3));
    let e = b.h.od_fetch_wait(&id, "big.bin", Duration::from_secs(30)).await.unwrap_err();
    assert!(not_here_yet(&e), "{e}");
    b.h.test_fetch_wait(Duration::ZERO);
    // (Taken back off the answer's way, with the folder's core.)
    until(10, "nothing of the fetch stays noted", || b.h.test_fetches_noted(&id, "big.bin") == (0, false)).await;
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure (review): only a fetch that ended (here, given up, cancelled by its own wait) was forgotten: a cancel, or
/// a host that stopped asking, left its ask, its watch and its own files noted for good (a cancelled folder every path
/// below it), so they grew with every fetch let go of. Here B's core is held so each fetch stays on its way: a fetch
/// cancelled leaves nothing noted; one nobody asks about for longer than the cap (1 s) is gone once the next fetch is
/// asked for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_let_go_of_leaves_nothing_noted() {
    use seedwell_sync_net::service::FetchWait;
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.test_fetch_times(Duration::ZERO, Duration::from_secs(60));
    b.h.test_fetch_cap(Duration::from_secs(1));
    let coming = |r: Result<FetchWait, _>| matches!(r, Ok(FetchWait::Coming { .. }));
    // Cancelled.
    let held = b.h.test_hold_core(&id).expect("B's folder runs");
    assert!(coming(b.h.od_fetch_wait(&id, "big.bin", Duration::from_millis(300)).await));
    assert_eq!(b.h.test_fetches_noted(&id, "big.bin").0, 1);
    let (b2, id2) = (b.h.clone(), id);
    let cancel = tokio::spawn(async move { b2.od_cancel(&id2, "big.bin").await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(held);
    cancel.await.unwrap().unwrap();
    assert_eq!(b.h.test_fetches_noted(&id, "big.bin"), (0, false), "a cancelled fetch stays noted");
    // Let go of: asked once, then nobody asks for longer than the cap.
    let held = b.h.test_hold_core(&id).expect("B's folder runs");
    assert!(coming(b.h.od_fetch_wait(&id, "big.bin", Duration::from_millis(300)).await));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(coming(b.h.od_fetch_wait(&id, "docs/a.txt", Duration::from_millis(300)).await));
    assert_eq!(b.h.test_fetches_noted(&id, "big.bin"), (1, false), "only docs/a.txt is noted");
    drop(held);
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure (review): a cancel of a folder forgot the fetches of the files below it but took back only the folder's
/// own request on its way to the core: a file's request below it, still on its way, was made once the core was free,
/// and fetched for nobody (its pass noted for good). Here B's core is held while `docs/a.txt` is asked for, then `docs`
/// is cancelled: once the core is free, nothing of `docs/a.txt` is noted, and it is not fetched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_of_a_folder_takes_back_the_requests_below_it_on_their_way() {
    use seedwell_sync_net::service::FetchWait;
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.test_fetch_times(Duration::ZERO, Duration::from_secs(60));
    let held = b.h.test_hold_core(&id).expect("B's folder runs");
    let r = b.h.od_fetch_wait(&id, "docs/a.txt", Duration::from_millis(300)).await;
    assert!(matches!(r, Ok(FetchWait::Coming { .. })), "{r:?}");
    let (b2, id2) = (b.h.clone(), id);
    let cancel = tokio::spawn(async move { b2.od_cancel(&id2, "docs").await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(held);
    cancel.await.unwrap().unwrap();
    // (The core free: a request made after all would be noted, and fetching or here, by now.)
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(b.h.test_fetches_noted(&id, "docs/a.txt"), (0, false), "a request below the cancelled folder went in");
    let p = b.h.od_progress(&id, "docs/a.txt").unwrap();
    assert!(!p.fetching && p.done < p.total, "docs/a.txt was fetched for nobody: {p:?}");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure (review): a call that made the request waited for the core for all of its `wait`, never looking at the
/// cap, so a wait longer than the cap (the CLI's `sync fetch --wait`) on a core a pull round holds answered coming at
/// its end, and the next call found the fetch unseen for longer than the cap and started it anew: it never gave up.
/// Here B's core is held, the cap is 3 s, and one call waits up to 20 s: it gives up at the cap, not after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_wait_on_a_held_core_gives_up_at_the_cap() {
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.test_fetch_times(Duration::ZERO, Duration::from_secs(60));
    let cap = Duration::from_secs(3);
    b.h.test_fetch_cap(cap);
    let held = b.h.test_hold_core(&id).expect("B's folder runs");
    let t = Instant::now();
    let r = b.h.od_fetch_wait(&id, "big.bin", Duration::from_secs(20)).await;
    let took = t.elapsed();
    let e = r.err().unwrap_or_else(|| panic!("no give-up from a {took:?} wait on a held core"));
    assert!(not_here_yet(&e) && e.to_string().contains("no further"), "{e}");
    assert!(took >= cap && took < cap + Duration::from_secs(5), "gave up after {took:?} with a cap of {cap:?}");
    drop(held);
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure (review): a request going into the core held the folder's fetches the whole time (to close the gap to a
/// give-up at the cap), and a request into a big folder takes seconds (its records paged through and committed): every
/// other call for that folder blocked on them on its async worker, past the `wait_ms` its host gave it (Cloud Files
/// and Finder then see a fetch that reports nothing), as did the lanes. Here `big.bin`'s request takes 2.5 s in the
/// core (`test_request_pause`), and a 300 ms call for another file of the folder meanwhile answers within its wait and
/// a margin.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_while_another_request_goes_in_slowly_answers_within_its_wait() {
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.test_request_pause(Duration::from_millis(2500));
    let (b2, id2) = (b.h.clone(), id);
    let first = tokio::spawn(async move { b2.od_fetch_wait(&id2, "big.bin", Duration::from_millis(300)).await });
    // (Its request in the core by now.)
    tokio::time::sleep(Duration::from_millis(500)).await;
    let t = Instant::now();
    let r = b.h.od_fetch_wait(&id, "docs/a.txt", Duration::from_millis(300)).await;
    let took = t.elapsed();
    assert!(r.is_ok(), "{r:?}");
    assert!(took < Duration::from_millis(1300), "a 300 ms call answered after {took:?}");
    b.h.test_request_pause(Duration::ZERO);
    let _ = first.await;
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: a host's write copied the user's file into the cache and read it in (hashed it) with the folder's core
/// held, so while a big file was read (a 10 GB video saved from an app: minutes) every other call of the host for that
/// folder waited for it: an eviction, a delete, a fetch's request. Finder and Explorer show those as hangs, and Cloud
/// Files cancels what reports nothing for 60 s. Here the write's read is held for 3 s (`test_write_read_hold`): an
/// eviction of another file meanwhile answers within a second, and the write is recorded with its content.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_write_holds_up_no_other_call_while_it_is_read() {
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.od_fetch(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap();
    let src = tempfile::tempdir().unwrap();
    let content = noise(4 << 20, 601);
    let from = src.path().join("new.bin");
    std::fs::write(&from, &content).unwrap();
    b.h.test_write_read_hold(true);
    let (b2, from2) = (b.h.clone(), from.clone());
    let write = tokio::spawn(async move { b2.od_write(&id, "new.bin", &from2, None).await });
    let b3 = b.h.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(3)).await;
        b3.test_write_read_hold(false);
    });
    // (The write has the core, or has let go of it, by now.)
    tokio::time::sleep(Duration::from_millis(500)).await;
    let t = Instant::now();
    b.h.od_evict(&id, "docs/a.txt").await.unwrap();
    let took = t.elapsed();
    assert!(took < Duration::from_secs(1), "an eviction waited {took:?} for a write being read");
    assert_eq!(write.await.unwrap().unwrap(), "new.bin");
    let item = b.h.od_item_at(&id, "new.bin").unwrap().expect("recorded");
    assert_eq!(item.size, content.len() as u64);
    assert_eq!(read(&b.h.od_cache_path(&id, "new.bin").unwrap()), Some(content));
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: a host's write read in aside removes the copies other writes are reading in. Writes swept the folder of
/// copies left by a run that stopped, by age, and a copy has its source's time (a clone keeps it; Windows' copy sets
/// it): a copy of a file made long ago looked a day old at once, and in a bulk copy from Finder or Explorer (writes run
/// side by side) each write's sweep took the others' copies ("the copy went away"). Here two files last changed two
/// days ago are written at once, both held while read in: both are written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writes_of_old_files_at_once_each_keep_their_copy() {
    let (a, b, _fa, _fb, id) = pair().await;
    let src = tempfile::tempdir().unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(2 * 86_400);
    let mut writes = Vec::new();
    let held = ReadHeld::new(&b.h);
    for (i, name) in ["one.bin", "two.bin"].into_iter().enumerate() {
        let from = src.path().join(name);
        std::fs::write(&from, noise(256 << 10, 700 + i as u64)).unwrap();
        std::fs::File::options().write(true).open(&from).unwrap().set_modified(old).unwrap();
        let b2 = b.h.clone();
        writes.push(tokio::spawn(async move { b2.od_write(&id, name, &from, None).await }));
        // Copied aside and held before the next one starts.
        let t = Instant::now();
        while b.h.test_writes_at_hold() < i as u64 + 1 {
            assert!(t.elapsed() < Duration::from_secs(20), "{name} never reached its read");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    drop(held);
    for (w, name) in writes.into_iter().zip(["one.bin", "two.bin"]) {
        assert_eq!(w.await.unwrap().map_err(|e| e.to_string()), Ok(name.to_string()));
        assert!(b.h.od_item_at(&id, name).unwrap().is_some(), "{name} recorded");
    }
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failures: a host's write is read in under the folder's state folder and renamed to its name from there, which
/// fails across volumes (`EXDEV`: a drive mounted at a folder inside the folder): the write failed, where it had worked
/// when it was copied beside its name. Copied across instead, with the folder's core held, the file at its name is not
/// the one read, so it is read again with the core held too: a big file holds every other call of the host for that
/// folder for minutes. Here the folder the write goes in is another volume than the state folder: while its read is
/// held another call answers within a second, the copy being read is beside its name already, and the write lands,
/// recorded from that read (never read again), with nothing of it left aside or beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_whose_folder_is_another_volume_still_lands() {
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.od_fetch(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap();
    let src = tempfile::tempdir().unwrap();
    let content = noise(4 << 20, 611);
    let from = src.path().join("new.bin");
    std::fs::write(&from, &content).unwrap();
    b.h.test_write_crosses(true);
    let held = ReadHeld::new(&b.h);
    let (b2, from2) = (b.h.clone(), from.clone());
    let write = tokio::spawn(async move { b2.od_write(&id, "docs/new.bin", &from2, None).await });
    let t = Instant::now();
    while b.h.test_writes_at_hold() == 0 {
        assert!(t.elapsed() < Duration::from_secs(20), "the write never reached its read");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let at = b.h.od_cache_path(&id, "docs/new.bin").unwrap();
    let docs = at.parent().unwrap().to_path_buf();
    let aside = docs.parent().unwrap().join(".seedwell/writing");
    let left = |dir: &std::path::Path| std::fs::read_dir(dir).map(|l| l.flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).count()).unwrap_or(0);
    assert_eq!((left(&docs), left(&aside)), (1, 0), "read in beside its name, not across from the state folder");
    let t = Instant::now();
    b.h.od_evict(&id, "docs/a.txt").await.unwrap();
    let took = t.elapsed();
    assert!(took < Duration::from_secs(1), "an eviction waited {took:?} for a write being read");
    drop(held);
    assert_eq!(write.await.unwrap().unwrap(), "docs/new.bin");
    assert_eq!(read(&at), Some(content));
    assert!(b.h.od_item_at(&id, "docs/new.bin").unwrap().is_some(), "recorded");
    assert_eq!(b.h.test_writes_read_again(), 0, "the write was read again with the core held");
    assert_eq!(left(&docs), 0, "nothing left beside it");
    assert_eq!(left(&aside), 0, "nothing left aside");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: **a write that cannot be renamed into place is lost or leaves copies behind**, when the folder it goes
/// in became another volume after where it is read in was decided (a drive mounted there meanwhile): the last resort
/// copies it beside its name with the core held, renames it there, and reads it again (its file is a new one). Here the
/// rename into place fails as across volumes: the write lands with its content, recorded (read again, once), and
/// nothing of it is left aside or beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_whose_rename_into_place_crosses_volumes_still_lands() {
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.od_fetch(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap();
    let src = tempfile::tempdir().unwrap();
    let content = noise(1 << 20, 613);
    let from = src.path().join("late.bin");
    std::fs::write(&from, &content).unwrap();
    b.h.test_write_rename_crosses(true);
    assert_eq!(b.h.od_write(&id, "docs/late.bin", &from, None).await.unwrap(), "docs/late.bin");
    b.h.test_write_rename_crosses(false);
    let at = b.h.od_cache_path(&id, "docs/late.bin").unwrap();
    assert_eq!(read(&at), Some(content.clone()));
    let item = b.h.od_item_at(&id, "docs/late.bin").unwrap().expect("recorded");
    assert_eq!(item.size, content.len() as u64);
    assert_eq!(b.h.test_writes_read_again(), 1, "the last resort's file is read again");
    let docs = at.parent().unwrap().to_path_buf();
    let left = |dir: &std::path::Path| std::fs::read_dir(dir).map(|l| l.flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).count()).unwrap_or(0);
    assert_eq!(left(&docs), 0, "nothing left beside it");
    assert_eq!(left(&docs.parent().unwrap().join(".seedwell/writing")), 0, "nothing left aside");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: a host's write is read in with the folder's core free, and where it goes was decided before the read;
/// the folder may move on meanwhile. Written where it was decided, an edit of a file made from the version this device
/// had, while another device's edit of it arrived, wrote over that edit: lost on every device. Here B's edit of
/// `docs/a.txt` is held while it is read, A's edit of it arrives meanwhile: the write becomes a conflict copy, and A's
/// edit stays at the name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_version_that_arrives_while_a_write_is_read_makes_the_write_a_conflict_copy() {
    let (a, b, fa, fb, id) = pair().await;
    b.h.od_fetch(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap();
    let base = b.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap().content_version;
    let src = fb.path().join("edit.txt");
    std::fs::write(&src, b"B's edit").unwrap();
    b.h.test_write_read_hold(true);
    let (b2, src2, base2) = (b.h.clone(), src.clone(), base.clone());
    let write = tokio::spawn(async move { b2.od_write(&id, "docs/a.txt", &src2, Some(&base2)).await });
    // A's edit arrives while B's is read.
    std::fs::write(fa.path().join("docs/a.txt"), b"A's edit").unwrap();
    let _ = a.h.rescan(&id);
    until(30, "B has A's edit", || b.h.od_item_at(&id, "docs/a.txt").ok().flatten().is_some_and(|i| i.content_version != base)).await;
    assert!(!write.is_finished(), "B's write was still held");
    b.h.test_write_read_hold(false);
    let copy = write.await.unwrap().unwrap();
    assert_ne!(copy, "docs/a.txt", "a conflict copy");
    until(30, "A has the copy", || read(&fa.path().join(&copy)).as_deref() == Some(&b"B's edit"[..])).await;
    assert_eq!(read(&fa.path().join("docs/a.txt")).as_deref(), Some(&b"A's edit"[..]), "A's edit stays");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure (review): a request on its way to the core was checked for still being wanted, then made, with the
/// fetches let go between the two: a give-up at the cap in that gap took it back from the note, the core made it anyway,
/// and it was fetched for nobody (its pass noted after the fetch was forgotten). Here the request waits 2.5 s in that
/// gap (`test_request_pause`) and the cap is 1 s: once the fetch is over (given up, or here if the request went in
/// first), nothing of it is noted or fetching.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_that_gives_up_while_its_request_goes_in_leaves_nothing_fetched_for_nobody() {
    use seedwell_sync_net::service::FetchWait;
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.test_fetch_times(Duration::ZERO, Duration::from_secs(60));
    b.h.test_fetch_cap(Duration::from_secs(1));
    b.h.test_request_pause(Duration::from_millis(2500));
    let t = Instant::now();
    // It gives up, or (its request in the core before the give-up could look) the file comes for the caller still
    // asking; never a give-up that leaves the request to the core.
    loop {
        assert!(t.elapsed() < Duration::from_secs(20), "still coming after 20 s");
        match b.h.od_fetch_wait(&id, "big.bin", Duration::from_millis(300)).await {
            Ok(FetchWait::Coming { .. }) => {}
            Ok(FetchWait::Here(_)) => break,
            Err(e) => {
                assert!(not_here_yet(&e), "{e}");
                break;
            }
        }
    }
    b.h.test_request_pause(Duration::ZERO);
    // (The request's pause over, with time to spare.)
    tokio::time::sleep(Duration::from_millis(3000)).await;
    until(10, "nothing of the fetch stays noted", || b.h.test_fetches_noted(&id, "big.bin") == (0, false)).await;
    let p = b.h.od_progress(&id, "big.bin").unwrap();
    assert!(!p.fetching, "the request of a fetch that gave up went in, for nobody: {p:?}");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure (review): a fetch's clock started at its first look once its request was in the core, so a request still
/// on its way to a core that a pull round holds (a round that never ends) was waited on for ever: Cloud Files cancels
/// the read after 60 s with nothing said. Here B's core is held from before the first ask, the cap is 3 s: the fetch
/// gives up within the cap and a margin, never before the cap, and its request, taken back on its way, is not made
/// once the core is free.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_whose_request_never_reaches_a_held_core_gives_up_at_the_cap() {
    use seedwell_sync_net::service::FetchWait;
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.test_fetch_times(Duration::ZERO, Duration::from_secs(60));
    let cap = Duration::from_secs(3);
    b.h.test_fetch_cap(cap);
    let held = b.h.test_hold_core(&id).expect("B's folder runs");
    let t = Instant::now();
    let e = loop {
        assert!(t.elapsed() < cap + Duration::from_secs(10), "still coming 10 s past the cap: the wait for the core never counted");
        match b.h.od_fetch_wait(&id, "big.bin", Duration::from_millis(300)).await {
            Ok(FetchWait::Coming { .. }) => {}
            Ok(FetchWait::Here(_)) => panic!("here with B's core held"),
            Err(e) => break e,
        }
    };
    assert!(not_here_yet(&e) && e.to_string().contains("no further"), "{e}");
    assert!(t.elapsed() >= cap, "gave up {:?} into a cap of {cap:?}", t.elapsed());
    drop(held);
    until(10, "nothing of the fetch stays noted", || b.h.test_fetches_noted(&id, "big.bin") == (0, false)).await;
    // (The core free: a request that went in after all would show as fetching by now.)
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!b.h.od_progress(&id, "big.bin").unwrap().fetching, "the request taken back went in once the core was free");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure (review): a fetch's bytes here counted every file below its path, so a file there that was here already
/// and went (the user deleted it, or freed it) lowered them by its size, and the bytes still coming counted as no
/// further until they made that up: the fetch of a folder gave up at the stall while its last file came steadily. B
/// has `docs/here.bin` (4 MiB); its download limited, it fetches `docs` (3 MiB still to come, some 12 s), and once the
/// first bytes are here deletes `here.bin`: the fetch answers coming until it is here, never an error, for longer than
/// the stall (3 s) after the delete.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_deleted_below_a_folder_that_comes_never_stops_its_bytes_counting() {
    use seedwell_sync_net::service::FetchWait;
    let (a, b) = (device("Alpha").await, device("Beta").await);
    let (fa, fb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::create_dir_all(fa.path().join("docs")).unwrap();
    std::fs::write(fa.path().join("docs/here.bin"), noise(4 << 20, 501)).unwrap();
    let come = noise(3 << 20, 502);
    std::fs::write(fa.path().join("docs/come.bin"), &come).unwrap();
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let link = a.h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    b.h.join_folder_on_demand(&link, fb.path().join("Shared")).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    until(30, "B lists A's files", || ["docs/here.bin", "docs/come.bin"].iter().all(|p| b.h.od_item_at(&id, p).ok().flatten().is_some())).await;
    b.h.od_fetch(&id, "docs/here.bin", Duration::from_secs(60)).await.unwrap();
    let stall = Duration::from_secs(3);
    b.h.test_fetch_times(Duration::ZERO, stall);
    b.h.test_limit_lan(true);
    b.h.set_settings(seedwell_sync_net::config::Settings { down_kib: 256, ..b.h.settings() }).unwrap();
    let mut deleted: Option<Instant> = None;
    let end = Instant::now() + Duration::from_secs(90);
    loop {
        assert!(Instant::now() < end, "docs not here in 90 s");
        match b.h.od_fetch_wait(&id, "docs", Duration::from_millis(200)).await {
            Ok(FetchWait::Here(_)) => break,
            Ok(FetchWait::Coming { .. }) => {}
            Err(e) => panic!("docs gave up while its last file came ({:?} after the delete): {e}", deleted.map(|d| d.elapsed())),
        }
        if deleted.is_none() && b.h.od_progress(&id, "docs/come.bin").is_ok_and(|p| p.done > 0 && p.done < p.total) {
            b.h.od_delete(&id, "docs/here.bin").await.unwrap();
            deleted = Some(Instant::now());
        }
    }
    let after = deleted.expect("deleted while come.bin came").elapsed();
    assert!(after > stall, "came {after:?} after the delete: no stall to give up at");
    assert_eq!(read(&b.h.od_cache_path(&id, "docs/come.bin").unwrap()), Some(come));
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure (review): a fetch's bytes here counted every file below its path, so files written there (the user
/// saving, a program logging) raised them and kept a fetch alive that its devices sent nothing of, until the cap.
/// A sends nothing of `docs`; B's host writes a new, bigger file in `docs` every 300 ms while it fetches `docs`
/// (stall 2 s, cap 2 min): it gives up as its devices sent none of it, within seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_written_below_a_folder_keeps_no_dead_fetch_of_it_alive() {
    use seedwell_sync_net::service::FetchWait;
    let (a, b, _fa, _fb, id) = pair().await;
    a.h.test_serve_hold(Some("docs/"));
    b.h.test_fetch_times(Duration::ZERO, Duration::from_secs(2));
    b.h.test_fetch_cap(Duration::from_secs(120));
    let src = tempfile::tempdir().unwrap();
    let t = Instant::now();
    let mut i = 0usize;
    let e = loop {
        assert!(t.elapsed() < Duration::from_secs(20), "still coming after 20 s while A sent nothing of docs");
        let from = src.path().join(format!("w{i}"));
        std::fs::write(&from, vec![b'w'; 1000 * (i + 1)]).unwrap();
        b.h.od_write(&id, &format!("docs/local-{i}.txt"), &from, None).await.unwrap();
        i += 1;
        match b.h.od_fetch_wait(&id, "docs", Duration::from_millis(300)).await {
            Ok(FetchWait::Coming { .. }) => {}
            Ok(FetchWait::Here(_)) => panic!("here while A sent nothing"),
            Err(e) => break e,
        }
    };
    assert!(not_here_yet(&e) && e.to_string().contains("sent none of it"), "{e}");
    a.h.test_serve_hold(None);
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure (review): the stall counted from the last new byte through the time all of a fetch was here and
/// waited to be recorded, so a recording that outlasted the stall and then ended without placing the file (its temp
/// file gone, a placing that failed) gave up at once, with the bytes coming again from a device that sends. Here
/// B's placing is held 4.5 s (stall 3 s) once all of `big.bin` is here, then its temp file goes and the placing
/// goes on (fetched again, slowly): the fetch answers coming and the file comes, never an error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_recording_that_outlasts_the_stall_and_ends_without_placing_gives_no_give_up_at_once() {
    use seedwell_sync_net::service::FetchWait;
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.test_fetch_times(Duration::ZERO, Duration::from_secs(3));
    b.h.test_fetch_cap(Duration::from_secs(120));
    b.h.test_place_gate(true);
    let (h, id2) = (&b.h, &id);
    let ask = move || async move {
        match h.od_fetch_wait(id2, "big.bin", Duration::from_millis(200)).await {
            Ok(FetchWait::Coming { .. }) => false,
            Ok(FetchWait::Here(_)) => true,
            Err(e) => panic!("big.bin gave up: {e}"),
        }
    };
    let whole = || b.h.od_progress(&id, "big.bin").is_ok_and(|p| p.done == p.total);
    let end = Instant::now() + Duration::from_secs(60);
    while !whole() {
        assert!(Instant::now() < end, "big.bin never came whole");
        assert!(!ask().await, "placed through the gate");
    }
    let recording = Instant::now();
    while recording.elapsed() < Duration::from_millis(4500) {
        assert!(!ask().await, "placed through the gate");
    }
    let cache = b.h.od_cache_path(&id, "big.bin").unwrap();
    std::fs::remove_file(cache.parent().unwrap().join(seedwell_sync::pull::temp_path("big.bin"))).unwrap();
    // Fetched again, each answer after 800 ms: well inside a stall, and long enough for asks that find it neither new
    // nor recording.
    a.h.test_serve_wait(Duration::from_millis(800));
    b.h.test_place_gate(false);
    while !ask().await {
        assert!(Instant::now() < end, "big.bin not here in a minute");
    }
    assert_eq!(read(&cache).as_deref(), Some(&vec![5u8; 2_000_000][..]));
    a.h.test_serve_wait(Duration::ZERO);
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure (review): a session coming up stopped counting as being reached before it counted as settling (its
/// folders still to link, its index to come), and a fetch that looked in between found no device connected, none
/// being reached and none coming up, and gave up as the device that has the file arrived. Here A comes back and B's
/// session with it pauses right there (2 s, grace 3 s): the fetch asked in that pause answers coming, and the file
/// comes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_asked_while_a_session_comes_up_waits_for_it() {
    use seedwell_sync_net::service::FetchWait;
    let (a, b, _fa, _fb, id) = pair().await;
    let (sa, dev) = stop_alpha(a, &b).await;
    let grace = Duration::from_secs(3);
    b.h.test_fetch_times(grace, Duration::from_secs(60));
    // (Every grace from before over.)
    tokio::time::sleep(grace + Duration::from_millis(500)).await;
    b.h.test_session_up_pause(Duration::from_secs(2));
    let ha = crate::chat::start_at(sa.path(), "Alpha", |_| {}).await;
    b.h.test_learn_address(dev, SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), ha.port()));
    until(30, "B's session with A comes up", || b.h.test_sessions_paused() > 0).await;
    let end = Instant::now() + Duration::from_secs(60);
    let at = loop {
        assert!(Instant::now() < end, "not here in a minute");
        match b.h.od_fetch_wait(&id, P, Duration::from_millis(300)).await {
            Ok(FetchWait::Here(f)) => break f.path,
            Ok(FetchWait::Coming { .. }) => {}
            Err(e) => panic!("gave up while the session with A came up: {e}"),
        }
    };
    assert_eq!(read(&at).as_deref(), Some(&b"alpha"[..]));
    ha.shutdown().await;
    b.h.shutdown().await;
}

/// An address that takes a connection and never answers it: a dial there hangs until its handshake times out.
fn silent_address() -> (std::net::TcpListener, SocketAddr) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let at = l.local_addr().unwrap();
    l.set_nonblocking(true).unwrap();
    (l, at)
}

/// The connections `l` took so far (each a dial to it), added to `taken`.
fn take_dials(l: &std::net::TcpListener, taken: &mut Vec<std::net::TcpStream>) -> usize {
    taken.extend(std::iter::from_fn(|| l.accept().ok().map(|(c, _)| c)));
    taken.len()
}

/// Whether the dialing side still holds `c` open (what it sent read off; closed: the read finds its end).
fn still_open(c: &mut std::net::TcpStream) -> bool {
    use std::io::Read;
    c.set_nonblocking(true).unwrap();
    let mut buf = [0u8; 4096];
    loop {
        match c.read(&mut buf) {
            Ok(0) => return false,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return true,
            Err(_) => return false,
        }
    }
}

/// B's fetch of `P` answers coming while B dials A, its request in its core: the wait is the dial's, not the
/// request's on its way (which a fetch waits on regardless).
async fn coming_while_dialing(b: &Device, id: &FolderId) {
    use seedwell_sync_net::service::FetchWait;
    let coming = |r: Result<FetchWait, seedwell_sync_net::SyncError>| match r {
        Ok(FetchWait::Coming { .. }) => {}
        other => panic!("not coming while B dials A: {:?}", other.map(|_| ()).map_err(|e| e.to_string())),
    };
    coming(b.h.od_fetch_wait(id, P, Duration::from_millis(300)).await);
    until(10, "B's request reaches its core", || b.h.od_progress(id, P).is_ok_and(|p| p.fetching)).await;
    for _ in 0..3 {
        coming(b.h.od_fetch_wait(id, P, Duration::from_millis(300)).await);
    }
}

/// A's service stopped; B has seen it go. Returns A's state (to start it again) and its id.
async fn stop_alpha(a: Device, b: &Device) -> (tempfile::TempDir, seedwell_sync_proto::ids::DeviceId) {
    let dev = a.h.device_id();
    a.h.shutdown().await;
    until(30, "B sees A gone", || b.h.transports().is_empty()).await;
    (a._state, dev)
}

/// The failure (review of the per-dial bound): a dial to the only device that has the file, under way since before
/// the fetch (its handshake slow), was no reason to wait, so the fetch gave up while the device was being reached;
/// and a refusal had to be seen to end the wait. Here A is gone and B's dial to an address of A's is held (taken, not
/// answered) from well before the fetch: the fetch answers coming while it is held; once that address refuses (the
/// held connection closes, every later one is refused), it gives up as no device that has it is connected, long
/// before a stall.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_waits_on_a_dial_under_way_and_gives_up_once_it_is_refused() {
    use seedwell_sync_net::service::FetchWait;
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.test_fetch_times(Duration::from_secs(1), Duration::from_secs(120));
    let (_sa, dev) = stop_alpha(a, &b).await;
    let (gate, at) = silent_address();
    b.h.test_learn_address(dev, at);
    let mut held = Vec::new();
    until(30, "B dials the address", || take_dials(&gate, &mut held) > 0).await;
    // Every later dial there is refused at once.
    drop(gate);
    // Begun well before the fetch, past the grace.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    coming_while_dialing(&b, &id).await;
    assert!(still_open(&mut held[0]), "the held dial ended by itself");
    drop(held);
    let t = Instant::now();
    let e = loop {
        assert!(t.elapsed() < Duration::from_secs(60), "still coming 60 s after the refusal");
        match b.h.od_fetch_wait(&id, P, Duration::from_millis(300)).await {
            Ok(FetchWait::Here(_)) => panic!("here from nowhere"),
            Ok(FetchWait::Coming { .. }) => {}
            Err(e) => break e,
        }
    };
    assert!(not_here_yet(&e) && e.to_string().contains("no device that has it is connected"), "{e}");
    b.h.shutdown().await;
}

/// The failure (review of the per-dial bound): a fetch whose only device is reached by a dial that never answers gave
/// up (the dial began before the fetch), though the device comes back at another address a moment later. Here A is
/// gone, B dials an address that never answers from well before the fetch, and A starts again at a new address that B
/// learns while the fetch waits: the fetch answers coming throughout and the file comes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_waits_on_a_dial_that_hangs_and_the_file_comes_from_an_address_learned_later() {
    use seedwell_sync_net::service::FetchWait;
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.test_fetch_times(Duration::from_secs(1), Duration::from_secs(120));
    let (sa, dev) = stop_alpha(a, &b).await;
    let (silent, at) = silent_address();
    b.h.test_learn_address(dev, at);
    let mut taken = Vec::new();
    until(30, "B dials the address that never answers", || take_dials(&silent, &mut taken) > 0).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    coming_while_dialing(&b, &id).await;
    let ha = crate::chat::start_at(sa.path(), "Alpha", |_| {}).await;
    b.h.test_learn_address(dev, SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), ha.port()));
    let t = Instant::now();
    let at = loop {
        assert!(t.elapsed() < Duration::from_secs(60), "not here 60 s after A came back");
        match b.h.od_fetch_wait(&id, P, Duration::from_millis(300)).await {
            Ok(FetchWait::Here(f)) => break f.path,
            Ok(FetchWait::Coming { .. }) => {}
            Err(e) => panic!("gave up while A came back: {e}"),
        }
    };
    assert_eq!(read(&at).as_deref(), Some(&b"alpha"[..]));
    drop(taken);
    ha.shutdown().await;
    b.h.shutdown().await;
}

/// The failure (review): an address being dialed is not dialed again until that dial ends, and a dial begun before a
/// network change (a wake from sleep) may hang until its handshake times out (15 s): the new network's dial waited
/// behind it, and a fetch with it. After a network change B dials the address again at once, while the old dial still
/// hangs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_change_dials_again_while_a_dial_from_before_still_hangs() {
    let (a, b, _fa, _fb, _id) = pair().await;
    let (_sa, dev) = stop_alpha(a, &b).await;
    let (silent, at) = silent_address();
    b.h.test_learn_address(dev, at);
    let mut taken = Vec::new();
    until(30, "B dials the address that never answers", || take_dials(&silent, &mut taken) > 0).await;
    b.h.network_changed();
    until(10, "B dials it again after the network change", || take_dials(&silent, &mut taken) > 1).await;
    assert!(still_open(&mut taken[0]), "the dial from before the change still hangs");
    b.h.shutdown().await;
}

/// The failure: a fetch whose download fails at its end and is fetched again, all of it, for ever (its temp file gone
/// each time) never gave up: each try brought bytes from the device that has it, and any byte from it counted as
/// getting further. Bytes fetched again are no further: the fetch gives up after the stall (3 s here; the cap far
/// off), as the devices sending none of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_that_gets_the_same_bytes_again_and_again_gives_up_at_the_stall() {
    use seedwell_sync_net::service::FetchWait;
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.test_fetch_times(Duration::ZERO, Duration::from_secs(3));
    b.h.test_fetch_cap(Duration::from_secs(120));
    b.h.test_build_fail(true);
    let t = Instant::now();
    let e = loop {
        assert!(t.elapsed() < Duration::from_secs(15), "still coming after 15 s of the same bytes (3 s stall)");
        match b.h.od_fetch_wait(&id, P, Duration::from_millis(300)).await {
            Ok(FetchWait::Here(_)) => panic!("here, though every download of it was taken away"),
            Ok(FetchWait::Coming { .. }) => {}
            Err(e) => break e,
        }
    };
    assert!(not_here_yet(&e) && e.to_string().contains("sent none of it"), "{e}");
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: a fetch that gave up because its devices sent nothing for the stall said only their names, so a stall
/// that should not have come (a full check's load, once: 6 s with no byte) could not tell a device that stopped
/// answering from a lane that stopped asking. The give-up says, for each device, when its last answer came and what is
/// asked of it and not answered. Here A answers B's chunk after 10 s, past B's 1 s stall: the give-up names Alpha, its
/// earlier answer and the chunk asked of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_that_gives_up_for_a_stall_says_what_each_device_answered() {
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.od_fetch(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap();
    a.h.test_serve_wait(Duration::from_secs(10));
    b.h.test_fetch_times(Duration::ZERO, Duration::from_secs(1));
    let e = b.h.od_fetch_wait(&id, "docs/old/c.txt", Duration::from_secs(30)).await.unwrap_err();
    assert!(not_here_yet(&e) && e.to_string().contains("sent none of it"), "{e}");
    let said = b.h.test_last_give_up().expect("said");
    assert!(said.contains("Alpha: last answer"), "names the device and its last answer: {said}");
    assert!(said.contains("1 chunks"), "what is asked of it and not answered: {said}");
    a.h.test_serve_wait(Duration::ZERO);
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: a fetch of a folder whose files come in both lanes (built and streamed) from two devices compared the
/// lanes' counts with their highest, so once the lane with the bigger count was done, the other's batches never
/// counted and the fetch gave up while bytes kept coming. Here B fetches a folder of hashed and streamed files from A
/// and C, one answer at a time on each session, each after 750 ms (some 20 s in all), with a 10 s stall (above a placing
/// round's flush between two batches under load; with 6 s, a full check's load once kept every byte away for 6.05 s,
/// both devices connected and 29 files of the batch to come): it answers coming until all of it is here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_coming_in_both_lanes_from_two_devices_never_gives_up() {
    use seedwell_sync_net::service::FetchWait;
    const N: usize = 24;
    let (a, b, c) = (device("Alpha").await, device("Beta").await, device("Charlie").await);
    let (fa, fb, fc) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::create_dir_all(fa.path().join("docs")).unwrap();
    let body = |k: &str, i: usize| format!("{k} {i}: {}", "q".repeat(3000 + i * 97)).into_bytes();
    for i in 0..N {
        std::fs::write(fa.path().join(format!("docs/h{i}.txt")), body("hashed", i)).unwrap();
    }
    let id: FolderId = a.h.add_folder(fa.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    // Files on demand on Alpha: what it finds from now on is listed, not hashed, and streams.
    a.h.set_files_on_demand(&id, true, None).await.unwrap();
    for i in 0..N {
        std::fs::write(fa.path().join(format!("docs/s{i}.txt")), body("streamed", i)).unwrap();
    }
    let _ = a.h.rescan(&id);
    let link = |h: &SyncHandle| h.create_invite(&id, Role::ReadWrite, 1, 1).unwrap().link;
    let dest = fc.path().join("Shared");
    c.h.join_folder(&link(&a.h), dest.clone()).await.unwrap();
    c.h.add_address(&id, addr(&a)).unwrap();
    until(60, "C has every file", || (0..N).all(|i| read(&dest.join(format!("docs/s{i}.txt"))).is_some() && read(&dest.join(format!("docs/h{i}.txt"))).is_some())).await;
    // One answer on its way at a time on each of B's sessions (set before they start), each after 750 ms: the folder
    // comes piece by piece over seconds, never stopping for long.
    for d in [&a, &c] {
        d.h.test_serve_budget(4);
    }
    b.h.join_folder_on_demand(&link(&a.h), fb.path().join("Shared")).await.unwrap();
    b.h.add_address(&id, addr(&a)).unwrap();
    b.h.add_address(&id, addr(&c)).unwrap();
    until(30, "B lists every file", || (0..N).all(|i| b.h.od_item_at(&id, &format!("docs/s{i}.txt")).ok().flatten().is_some())).await;
    until(30, "B is connected to both", || b.h.transports().len() == 2).await;
    for d in [&a, &c] {
        d.h.test_serve_wait(Duration::from_millis(750));
        d.h.test_stream_wait(Duration::from_millis(750));
    }
    b.h.test_fetch_times(Duration::ZERO, Duration::from_secs(10));
    let t = Instant::now();
    loop {
        assert!(t.elapsed() < Duration::from_secs(120), "not here in 120 s");
        match b.h.od_fetch_wait(&id, "docs", Duration::from_millis(300)).await {
            Ok(FetchWait::Here(_)) => break,
            Ok(FetchWait::Coming { .. }) => {}
            Err(e) => panic!("gave up while the files kept coming ({:?} in): {e}", t.elapsed()),
        }
    }
    // (It came for longer than a stall: a fetch that a stall would have ended, had its progress not counted.)
    assert!(t.elapsed() > Duration::from_secs(10), "here in {:?}: too soon to tell", t.elapsed());
    for i in 0..N {
        for k in ["hashed", "streamed"] {
            let p = format!("docs/{}{i}.txt", &k[..1]);
            assert_eq!(read(&b.h.od_cache_path(&id, &p).unwrap()), Some(body(k, i)), "{p}");
        }
    }
    for d in [a, b, c] {
        d.h.shutdown().await;
    }
}

/// The failure: a fetch all of whose bytes are here waits for the round that places and records them, and that wait
/// had no bound: a round that never comes (a placing that fails again and again) kept the fetch coming for ever, past
/// the 60 s after which Cloud Files cancels it with nothing said. Here no round may place anything, the stall is 1 s
/// and the cap 4 s: the fetch is coming past the stall and gives up at the cap.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fetch_that_waits_for_its_record_for_ever_gives_up_at_the_cap() {
    use seedwell_sync_net::service::FetchWait;
    let (a, b, _fa, _fb, id) = pair().await;
    b.h.test_fetch_times(Duration::ZERO, Duration::from_secs(1));
    b.h.test_fetch_cap(Duration::from_secs(4));
    b.h.test_place_gate(true);
    let t = Instant::now();
    let e = loop {
        assert!(t.elapsed() < Duration::from_secs(60), "still coming after 60 s without its record");
        match b.h.od_fetch_wait(&id, P, Duration::from_millis(300)).await {
            Ok(FetchWait::Here(_)) => panic!("here, though no round may record it"),
            Ok(FetchWait::Coming { .. }) => {}
            Err(e) => break e,
        }
    };
    assert!(not_here_yet(&e) && e.to_string().contains("no further for too long"), "{e}");
    assert!(t.elapsed() >= Duration::from_secs(4), "gave up before the cap: {:?}", t.elapsed());
    b.h.test_place_gate(false);
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure (CI `ondemandchanges`, 2026-12-10): a second on-demand folder (`ro`) joins over the
/// already-open session, syncs its index, and the host then switches it to in-place
/// (`od_set_in_place(ro, true)`). Reopening `ro` makes `offer_folder` close the shared peer session
/// to start it anew; an immediate `od_rename` on an online-only file in the first folder (`docs`)
/// either queued its request behind `Close` on the dying session or saw no connected holder during
/// the reconnect and failed at once (`The cloud operation was unsuccessful`) instead of waiting for
/// the session to settle and reconnect.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_on_demand_rename_waits_for_a_session_restarting_when_another_folder_reopens() {
    let (a, b, fa, _fb, docs) = pair().await;
    let ro_a = tempfile::tempdir().unwrap();
    let ro_b = tempfile::tempdir().unwrap();
    std::fs::write(ro_a.path().join("ro.txt"), b"ro text").unwrap();
    let ro: FolderId = a.h.add_folder(ro_a.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    let link = a.h.create_invite(&ro, Role::ReadOnly, 1, 1).unwrap().link;
    b.h.join_folder_on_demand(&link, ro_b.path().join("Ro")).await.unwrap();
    b.h.add_address(&ro, addr(&a)).unwrap();
    until(30, "B lists ro.txt before in-place switch", || b.h.od_item_at(&ro, "ro.txt").ok().flatten().is_some()).await;

    // Switching the second folder to in-place closes and reopens it, restarting the shared peer
    // session with A; an immediate rename on the first folder must wait for the session to come
    // back up and succeed instead of failing on the closing/missing session.
    b.h.od_set_in_place(&ro, true).await.unwrap();
    assert_eq!(b.h.od_rename(&docs, "big.bin", "moved.bin").await.unwrap(), 1);
    assert!(fa.path().join("moved.bin").exists() && !fa.path().join("big.bin").exists());
    assert!(b.h.od_item_at(&docs, "moved.bin").unwrap().is_some());
    a.h.shutdown().await;
    b.h.shutdown().await;
}
