//! A full folder in the Mac's hub (SPEC §7G.11, *The Mac's host*): its items are its index's, its content at its place,
//! and the host's reads and writes go through the calls an on-demand folder's do. One device, temp folders, no
//! network: a full folder never asks a device for anything.

use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use seedwell_sync::ondemand::{ItemState, ROOT_ID};
use seedwell_sync_net::secrets::FileSecrets;
use seedwell_sync_net::{OnDemandError, Options, SyncError, SyncHandle};
use seedwell_sync_proto::ids::FolderId;

struct Device {
    h: SyncHandle,
    _state: tempfile::TempDir,
}

async fn device() -> Device {
    let state = tempfile::tempdir().unwrap();
    let secrets = Arc::new(FileSecrets::new(state.path().join("secrets")));
    let mut opts = Options::new(state.path().to_path_buf(), "Seedwell test".into(), secrets);
    opts.default_device_name = "Alpha".into();
    opts.bind = IpAddr::V4(Ipv4Addr::LOCALHOST);
    opts.lan_discovery = false;
    Device { h: SyncHandle::start(opts).await.unwrap(), _state: state }
}

async fn until(secs: u64, what: &str, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}

/// A full folder of `docs/a.txt`, `docs/old/c.txt` and `b.txt`, scanned.
async fn full_folder(d: &Device, at: &Path) -> FolderId {
    std::fs::create_dir_all(at.join("docs/old")).unwrap();
    std::fs::write(at.join("docs/a.txt"), b"alpha").unwrap();
    std::fs::write(at.join("docs/old/c.txt"), b"charlie").unwrap();
    std::fs::write(at.join("b.txt"), b"bravo").unwrap();
    let id: FolderId = d.h.add_folder(at.to_path_buf()).await.unwrap().id.parse().unwrap();
    until(30, "the folder is scanned", || d.h.od_item_at(&id, "docs/old/c.txt").ok().flatten().is_some() && d.h.od_item_at(&id, "b.txt").ok().flatten().is_some()).await;
    id
}

/// Waits until every scan asked for so far is over: a file made at the place after the ask is recorded (the scans
/// run in order).
async fn scanned(d: &Device, id: &FolderId, at: &Path, n: u32) {
    d.h.rescan(id).unwrap();
    let probe = format!("probe-{n}.txt");
    std::fs::write(at.join(&probe), b"p").unwrap();
    until(30, "the folder's scan recorded the probe", || d.h.od_item_at(id, &probe).ok().flatten().is_some()).await;
}

/// Fails if a full folder's items are not served as an on-demand folder's are (its listing, its feed), or if opening
/// one asks a device for it: with none connected an on-demand fetch would give up (`NotHereYet`); a full folder's
/// answers at once with the file at its place, which is the content (no copy in a cache).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_folder_serves_its_items_and_content_from_its_place() {
    let d = device().await;
    let place = tempfile::tempdir().unwrap();
    let id = full_folder(&d, place.path()).await;
    let root = d.h.od_children(&id, ROOT_ID, None, 100).unwrap().unwrap();
    let names: Vec<&str> = root.items.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["b.txt", "docs"]);
    // Here, every one of them (on this device only: nothing else holds them).
    assert!(root.items.iter().all(|i| matches!(i.state, ItemState::Downloaded | ItemState::ModifiedHere)), "{:?}", root.items);
    let docs = root.items.iter().find(|i| i.name == "docs").unwrap();
    let kids = d.h.od_children(&id, &docs.id, None, 100).unwrap().unwrap();
    assert_eq!(kids.items.iter().map(|i| i.path.as_str()).collect::<Vec<_>>(), ["docs/a.txt", "docs/old"]);
    // The feed from the start names every item.
    let all = d.h.od_changes(&id, 0, 1000).unwrap();
    for p in ["b.txt", "docs", "docs/a.txt", "docs/old", "docs/old/c.txt"] {
        assert!(all.items.iter().any(|i| i.path == p), "{p} in the feed: {:?}", all.items);
    }
    assert_eq!(d.h.od_anchor(&id).unwrap(), all.anchor);

    // Opened: the file at its place, at once, with nobody to ask.
    let t = Instant::now();
    let got = d.h.od_fetch(&id, "docs/a.txt", Duration::from_secs(30)).await.unwrap();
    assert_eq!(got.path, place.path().join("docs/a.txt"));
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}: it waited for a device", t.elapsed());
    assert_eq!(d.h.od_cache_path(&id, "docs/a.txt").unwrap(), place.path().join("docs/a.txt"));
    let p = d.h.od_progress(&id, "docs/a.txt").unwrap();
    assert!(p.here && p.done == 5 && !p.fetching, "{p:?}");
    assert!(matches!(d.h.od_request(&id, "b.txt").await.unwrap(), seedwell_sync::folder::Requested::Here));
    d.h.od_cancel(&id, "b.txt").await.unwrap();
    // A name it does not hold is no item.
    let e = d.h.od_fetch(&id, "nothing.txt", Duration::from_secs(1)).await.unwrap_err();
    assert!(matches!(e, SyncError::OnDemand(OnDemandError::NoItem, _)), "{e:?}");
    // What only an on-demand folder has stays its own: nothing to keep or free here.
    assert!(d.h.od_pin(&id, "b.txt", true).await.is_err());
    assert!(d.h.od_evict(&id, "b.txt").await.is_err());
    d.h.shutdown().await;
}

/// Fails if a change made through the hub does not land at the folder's place, recorded once as the folder's scan
/// records it (a new file, an edit, an edit from a version that moved on: a conflict copy, a new folder, a rename that
/// keeps the item's identifier), or if the folder's own scan of that change records it again: the host's feed would
/// name it a second time, and the system fetch it again (an echo).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_hubs_changes_land_at_the_place_and_are_recorded_once() {
    let d = device().await;
    let place = tempfile::tempdir().unwrap();
    let id = full_folder(&d, place.path()).await;
    let host = tempfile::tempdir().unwrap();
    let up = host.path().join("upload");

    // A new file.
    std::fs::write(&up, b"written in the Finder").unwrap();
    assert_eq!(d.h.od_write(&id, "docs/new.txt", &up, None).await.unwrap(), "docs/new.txt");
    assert_eq!(std::fs::read(place.path().join("docs/new.txt")).unwrap(), b"written in the Finder");
    let made = d.h.od_item_at(&id, "docs/new.txt").unwrap().expect("recorded at once");
    // An edit of it, from the version the system had.
    std::fs::write(&up, b"edited in the Finder").unwrap();
    assert_eq!(d.h.od_write(&id, "docs/new.txt", &up, Some(&made.content_version)).await.unwrap(), "docs/new.txt");
    assert_eq!(std::fs::read(place.path().join("docs/new.txt")).unwrap(), b"edited in the Finder");
    let edited = d.h.od_item_at(&id, "docs/new.txt").unwrap().unwrap();
    assert_eq!(edited.id, made.id, "the same item, edited");
    // An edit from the version before: a conflict copy, the file there kept.
    std::fs::write(&up, b"an old edit").unwrap();
    let copy = d.h.od_write(&id, "docs/new.txt", &up, Some(&made.content_version)).await.unwrap();
    assert_ne!(copy, "docs/new.txt");
    assert_eq!(std::fs::read(place.path().join(&copy)).unwrap(), b"an old edit");
    assert_eq!(std::fs::read(place.path().join("docs/new.txt")).unwrap(), b"edited in the Finder");
    // A new folder.
    d.h.od_mkdir(&id, "made").await.unwrap();
    assert!(place.path().join("made").is_dir());
    assert!(d.h.od_item_at(&id, "made").unwrap().is_some());
    // A rename and a move: the item keeps its identifier, the file moves at the place.
    let b = d.h.od_item_at(&id, "b.txt").unwrap().unwrap();
    d.h.od_rename(&id, "b.txt", "made/b2.txt").await.unwrap();
    assert!(!place.path().join("b.txt").exists());
    assert_eq!(std::fs::read(place.path().join("made/b2.txt")).unwrap(), b"bravo");
    let moved = d.h.od_item_at(&id, "made/b2.txt").unwrap().unwrap();
    assert_eq!(moved.id, b.id);
    assert!(d.h.od_item_at(&id, "b.txt").unwrap().is_none());
    // A folder with what is in it.
    let old = d.h.od_item_at(&id, "docs/old/c.txt").unwrap().unwrap();
    d.h.od_rename(&id, "docs/old", "archive").await.unwrap();
    assert_eq!(d.h.od_item_at(&id, "archive/c.txt").unwrap().unwrap().id, old.id);

    // The folder's scan of all this (the watcher's, and a whole one) changes no record: nothing echoes back.
    let before: Vec<(String, String)> =
        ["docs/new.txt", copy.as_str(), "made", "made/b2.txt", "archive", "archive/c.txt"].iter().map(|p| (p.to_string(), d.h.od_item_at(&id, p).unwrap().unwrap().metadata_version)).collect();
    let anchor = d.h.od_anchor(&id).unwrap();
    scanned(&d, &id, place.path(), 1).await;
    for (p, v) in &before {
        assert_eq!(&d.h.od_item_at(&id, p).unwrap().unwrap().metadata_version, v, "{p} was recorded again by the scan");
    }
    let since = d.h.od_changes(&id, anchor, 1000).unwrap();
    assert_eq!(since.items.iter().map(|i| i.path.as_str()).collect::<Vec<_>>(), ["probe-1.txt"], "only the probe is new: {:?}", since.items);
    assert!(since.deleted.is_empty(), "{:?}", since.deleted);
    d.h.shutdown().await;
}

/// Fails if a rename through the hub onto a name the folder does not sync is recorded straight away (a delete that
/// skips the folder's scan, which a guard against mass deletes watches), or loses the file: it is renamed at its place,
/// and the scan finds that it left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rename_onto_a_name_not_synced_is_made_at_the_place_and_left_to_the_scan() {
    let d = device().await;
    let place = tempfile::tempdir().unwrap();
    let id = full_folder(&d, place.path()).await;
    let b = d.h.od_item_at(&id, "b.txt").unwrap().unwrap();
    let e = d.h.od_rename(&id, "b.txt", "~$b.txt").await.unwrap_err();
    assert!(matches!(e, SyncError::OnDemand(OnDemandError::Ignored, _)), "{e:?}");
    assert_eq!(std::fs::read(place.path().join("~$b.txt")).unwrap(), b"bravo", "the file is at its new name");
    assert!(!place.path().join("b.txt").exists());
    // The scan finds it gone, as any rename at the place (decided over with the folder's pass).
    d.h.rescan(&id).unwrap();
    until(30, "the folder's scan recorded it gone", || d.h.od_item_at(&id, "b.txt").ok().flatten().is_none()).await;
    let ch = d.h.od_changes(&id, 0, 1000).unwrap();
    assert!(ch.deleted.contains(&b.id), "the item's delete is in the feed: {:?}", ch.deleted);
    d.h.shutdown().await;
}

/// Fails if a full folder's item can be deleted through the calls that record a delete straight away: a full folder's
/// files are the user's own, deleted only at the place (the hub moves them to the Trash), where the folder's scan
/// finds them gone. Then the delete is in the feed, as the scan recorded it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_folders_delete_goes_through_its_scan_only() {
    let d = device().await;
    let place = tempfile::tempdir().unwrap();
    let id = full_folder(&d, place.path()).await;
    let a = d.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap();
    let e = d.h.od_delete(&id, "docs/a.txt").await.unwrap_err();
    assert!(matches!(e, SyncError::OnDemand(OnDemandError::NotOnDemand, _)), "{e:?}");
    assert!(place.path().join("docs/a.txt").exists() && d.h.od_item_at(&id, "docs/a.txt").unwrap().is_some(), "nothing deleted");
    // Gone from its place (as the hub's Trash takes it): the scan records it.
    let anchor = d.h.od_anchor(&id).unwrap();
    std::fs::remove_file(place.path().join("docs/a.txt")).unwrap();
    until(30, "the scan found it gone", || d.h.od_item_at(&id, "docs/a.txt").ok().flatten().is_none()).await;
    let ch = d.h.od_changes(&id, anchor, 1000).unwrap();
    assert!(ch.deleted.contains(&a.id), "{:?}", ch.deleted);
    d.h.shutdown().await;
}

/// Fails if a change made at a full folder's place, outside the hub, does not reach the host's feed (the Finder's
/// Seedwell location would show the folder as it was).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_at_the_place_shows_in_the_feed() {
    let d = device().await;
    let place = tempfile::tempdir().unwrap();
    let id = full_folder(&d, place.path()).await;
    let anchor = d.h.od_anchor(&id).unwrap();
    std::fs::write(place.path().join("docs/a.txt"), b"alpha, edited at its place").unwrap();
    std::fs::write(place.path().join("fresh.txt"), b"new at its place").unwrap();
    until(30, "the feed names both", || {
        d.h.od_changes(&id, anchor, 1000).is_ok_and(|c| c.items.iter().any(|i| i.path == "fresh.txt") && c.items.iter().any(|i| i.path == "docs/a.txt" && i.size == 26))
    })
    .await;
    d.h.shutdown().await;
}

/// Fails if a stale edit from the hub writes over a newer edit made at the folder's place that its scan has not
/// recorded yet (the base the hub's edit started from still matches the old record): the newer edit would be lost.
/// The name is scanned first, so the hub's edit becomes a conflict copy, and both contents survive.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stale_edit_from_the_hub_never_writes_over_a_newer_edit_at_the_place() {
    let d = device().await;
    let place = tempfile::tempdir().unwrap();
    let id = full_folder(&d, place.path()).await;
    let seen = d.h.od_item_at(&id, "b.txt").unwrap().unwrap();
    // Edited at its place, and at once (before the watcher's scan) the system sends its edit of the version it had.
    std::fs::write(place.path().join("b.txt"), b"newer, at its place").unwrap();
    let host = tempfile::tempdir().unwrap();
    std::fs::write(host.path().join("up"), b"older, from the hub").unwrap();
    let at = d.h.od_write(&id, "b.txt", &host.path().join("up"), Some(&seen.content_version)).await.unwrap();
    assert_ne!(at, "b.txt", "a conflict copy");
    assert_eq!(std::fs::read(place.path().join("b.txt")).unwrap(), b"newer, at its place");
    assert_eq!(std::fs::read(place.path().join(&at)).unwrap(), b"older, from the hub");
    d.h.shutdown().await;
}

/// A save by replace, or the Finder's Replace, through the hub: the item's file goes to the Trash, and at once a new
/// file comes at its name (written, or moved onto it). Fails if that new file becomes a conflict copy (the record of the
/// file that left is still live until the scan), or the move is refused as taken: the new file takes the name (as an
/// edit of the item there, its identifier kept, unless the folder's watcher recorded the delete first, which a busy
/// machine may do: then it is a new item at the name, still no copy).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_file_at_the_name_of_one_just_trashed_takes_its_name() {
    let d = device().await;
    let place = tempfile::tempdir().unwrap();
    let id = full_folder(&d, place.path()).await;
    let host = tempfile::tempdir().unwrap();
    // Trashed by the hub (moved away from its place), then the new file at once.
    std::fs::rename(place.path().join("b.txt"), host.path().join("trashed b.txt")).unwrap();
    std::fs::write(host.path().join("up"), b"saved anew").unwrap();
    assert_eq!(d.h.od_write(&id, "b.txt", &host.path().join("up"), None).await.unwrap(), "b.txt");
    assert_eq!(std::fs::read(place.path().join("b.txt")).unwrap(), b"saved anew");
    let b = d.h.od_item_at(&id, "b.txt").unwrap().unwrap();
    assert_eq!(b.size, 10, "{b:?}");
    // The Finder's Replace: docs/a.txt goes to the Trash, b.txt is moved onto its name.
    std::fs::rename(place.path().join("docs/a.txt"), host.path().join("trashed a.txt")).unwrap();
    d.h.od_rename(&id, "b.txt", "docs/a.txt").await.unwrap();
    assert_eq!(std::fs::read(place.path().join("docs/a.txt")).unwrap(), b"saved anew");
    assert_eq!(d.h.od_item_at(&id, "docs/a.txt").unwrap().unwrap().id, b.id, "the moved item keeps its identifier");
    let names: Vec<String> = std::fs::read_dir(place.path()).unwrap().filter_map(Result::ok).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n != ".seedwell").collect();
    assert_eq!(names, ["docs"], "no conflict copy");
    d.h.shutdown().await;
}

/// Fails if a write, a new folder or a rename through the hub follows a link that stands where a folder of the folder
/// was (replaced at its place, not scanned yet): it would land outside the folder.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_hubs_changes_never_follow_a_link_where_a_folder_was() {
    let d = device().await;
    let place = tempfile::tempdir().unwrap();
    let id = full_folder(&d, place.path()).await;
    let outside = tempfile::tempdir().unwrap();
    std::fs::rename(place.path().join("docs"), place.path().join("docs-moved")).unwrap();
    std::os::unix::fs::symlink(outside.path(), place.path().join("docs")).unwrap();
    let host = tempfile::tempdir().unwrap();
    std::fs::write(host.path().join("up"), b"x").unwrap();
    assert!(d.h.od_write(&id, "docs/new.txt", &host.path().join("up"), None).await.is_err());
    assert!(d.h.od_mkdir(&id, "docs/sub").await.is_err());
    assert!(d.h.od_rename(&id, "b.txt", "docs/b.txt").await.is_err());
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0, "nothing landed outside the folder");
    assert!(place.path().join("b.txt").exists());
    d.h.shutdown().await;
}

/// The failure: a write through the hub to a full folder whose place is gone (renamed, or its drive away) made the place
/// again with its state folder, as a write made the folder it reads writes in (`.seedwell/writing`) with every folder
/// above it. That marker is what tells a folder that is missing from an empty one: with it back, the folder's scan took
/// every other file away as deleted, on every device. The write fails, and nothing is made where the folder was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_to_a_full_folder_whose_place_is_gone_makes_nothing_there() {
    let d = device().await;
    let place = tempfile::tempdir().unwrap();
    let id = full_folder(&d, place.path()).await;
    let seen = d.h.od_item_at(&id, "b.txt").unwrap().unwrap();
    let away = place.path().with_extension("away");
    std::fs::rename(place.path(), &away).unwrap();
    let host = tempfile::tempdir().unwrap();
    std::fs::write(host.path().join("up"), b"edited").unwrap();
    let r = d.h.od_write(&id, "b.txt", &host.path().join("up"), Some(&seen.content_version)).await;
    assert!(r.is_err(), "{r:?}");
    assert!(!place.path().exists(), "the folder's place was made again");
    d.h.shutdown().await;
    std::fs::rename(&away, place.path()).unwrap();
}

/// The mass-delete guard (SPEC §7G.2) holds the deletes of a full folder whose files went from its place at once (as
/// the hub's Trash takes them): fails if a host's new file at a held path does not take it out of the hold (the puller
/// leaves held paths alone, so the file would never sync), if a new folder there stays held, or if a rename onto a held
/// path takes it (its record still says the file is there): it is refused, and nothing moves.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hosts_change_at_a_held_path_takes_it_out_of_the_hold_or_is_refused() {
    use seedwell_sync_net::status::{DeletesHeld, FolderState};
    let d = device().await;
    let place = tempfile::tempdir().unwrap();
    for i in 0..16 {
        std::fs::create_dir_all(place.path().join(format!("d{}", i / 4))).unwrap();
        std::fs::write(place.path().join(format!("d{}/f{i}", i / 4)), format!("file {i}")).unwrap();
    }
    let id: FolderId = d.h.add_folder(place.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    until(30, "scanned", || d.h.od_item_at(&id, "d3/f15").ok().flatten().is_some()).await;
    // Its watcher running, so the three removes come to the folder as one pass. (While it starts, the folder's own
    // whole scans every few seconds decide as they go: one between two removes recorded `d0`'s four deletes alone, and
    // held only the 8 after them; tools/check.sh met it once.)
    until(60, "the folder's watcher runs", || d.h.test_watching(&id)).await;
    // (At least ten files, more than 60 %: 12 of 16.)
    for dir in ["d0", "d1", "d2"] {
        std::fs::remove_dir_all(place.path().join(dir)).unwrap();
    }
    d.h.rescan(&id).unwrap();
    let t0 = Instant::now();
    loop {
        let f = d.h.snapshot().folders[0].clone();
        if f.deletes_held == Some(DeletesHeld { files: 12, of: 16 }) && f.state == FolderState::DeletesHeld {
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(30), "the deletes are not held: {:?} {:?}", f.state, f.deletes_held);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // A new file at a held path: written, and held no more.
    let host = tempfile::tempdir().unwrap();
    std::fs::write(host.path().join("up"), b"back from the hub").unwrap();
    assert_eq!(d.h.od_write(&id, "d2/f8", &host.path().join("up"), None).await.unwrap(), "d2/f8");
    until(30, "one file fewer held, once the folder decided", || d.h.snapshot().folders[0].deletes_held == Some(DeletesHeld { files: 11, of: 16 })).await;
    // A held folder made again: there, and its files still held.
    d.h.od_mkdir(&id, "d0").await.unwrap();
    assert!(place.path().join("d0").is_dir());
    assert_eq!(d.h.snapshot().folders[0].deletes_held, Some(DeletesHeld { files: 11, of: 16 }));
    // A rename onto a held path: refused, nothing moved.
    assert!(d.h.od_rename(&id, "d3/f12", "d1/f4").await.is_err());
    assert!(place.path().join("d3/f12").exists() && !place.path().join("d1/f4").exists());
    d.h.shutdown().await;
}

/// The Finder trashes most of a full folder through the hub in steps (as it moves a selection to the Trash) while the
/// hub writes in between (new files, an edit, a rename, as the Finder and apps do meanwhile). Fails if a host's change in
/// the middle decides over the deletes found so far (its scan of its own name took them to the folder's decision): the
/// first steps would be recorded and announced alone, under the share. Every delete waits for the folder's own pass,
/// and the folder ends holding all of them, with none recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hub_writes_between_trash_steps_never_let_part_of_a_mass_delete_out() {
    use seedwell_sync_net::status::FolderState;
    let d = device().await;
    let place = tempfile::tempdir().unwrap();
    for i in 0..20 {
        std::fs::create_dir_all(place.path().join(format!("d{}", i / 5))).unwrap();
        std::fs::write(place.path().join(format!("d{}/f{i:02}", i / 5)), format!("file {i}")).unwrap();
    }
    let id: FolderId = d.h.add_folder(place.path().to_path_buf()).await.unwrap().id.parse().unwrap();
    until(30, "scanned", || d.h.od_item_at(&id, "d3/f19").ok().flatten().is_some()).await;
    // (Its watcher running: while it starts, the folder's own whole scans every few seconds decide as they go.)
    until(60, "the folder's watcher runs", || d.h.test_watching(&id)).await;
    let host = tempfile::tempdir().unwrap();
    let trash = host.path().join("Trash");
    std::fs::create_dir_all(&trash).unwrap();
    let trashed: Vec<String> = (0..15).map(|i| format!("d{}/f{i:02}", i / 5)).collect();
    for (step, chunk) in trashed.chunks(3).enumerate() {
        for p in chunk {
            std::fs::rename(place.path().join(p), trash.join(p.replace('/', "-"))).unwrap();
        }
        // The hub writes between the steps: an edit, a rename, and now and then a new file (moved into place). (Few
        // new files: they count among the folder's files, against which the share is measured.)
        std::fs::write(host.path().join("up"), format!("written at step {step}")).unwrap();
        let e = d.h.od_item_at(&id, "d3/f19").unwrap().unwrap();
        d.h.od_write(&id, "d3/f19", &host.path().join("up"), Some(&e.content_version)).await.unwrap();
        let (a, b) = if step % 2 == 0 { ("d3/f18", "d3/g18") } else { ("d3/g18", "d3/f18") };
        d.h.od_rename(&id, a, b).await.unwrap();
        if step % 2 == 0 {
            d.h.od_write(&id, &format!("new-{step}.txt"), &host.path().join("up"), None).await.unwrap();
            d.h.od_rename(&id, &format!("new-{step}.txt"), &format!("d3/moved-{step}.txt")).await.unwrap();
        }
        // The last step's folder, all of it trashed now, renamed by the hub: its scan of `d2` finds its files gone (the
        // rename itself waits: they are not here to move).
        if step == 4 {
            let _ = d.h.od_rename(&id, "d2", "renamed-d2").await;
        }
        // Nothing of the trash is recorded yet.
        for p in &trashed {
            assert!(d.h.od_item_at(&id, p).unwrap().is_some(), "step {step}: {p} was recorded deleted");
        }
    }
    d.h.rescan(&id).unwrap();
    let t0 = Instant::now();
    loop {
        let f = d.h.snapshot().folders[0].clone();
        if f.state == FolderState::DeletesHeld && f.deletes_held.is_some_and(|h| h.files == 15) {
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(30), "not held whole: {:?} {:?}", f.state, f.deletes_held);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(trashed.iter().all(|p| d.h.od_item_at(&id, p).unwrap().is_some()), "none recorded: held, not announced");
    d.h.shutdown().await;
}
