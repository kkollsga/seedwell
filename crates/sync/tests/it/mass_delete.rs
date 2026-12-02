//! The mass-delete guard (SPEC §7G.2, *Mass deletes*): more than 60 % of a folder's files gone at once (10 at least)
//! are held for the user; nothing is recorded, announced or brought back until the user chooses Delete Everywhere or
//! Restore Files. Crashes in the middle are the simulator's (`sim.rs`, mode `mass-delete`).

use seedwell_sync::fs::{Fs, MemFs, read_all, write_all};
use seedwell_sync::guard::{Answer, Decided, GuardState, Hold};
use seedwell_sync::index::{IndexStore, Op};
use seedwell_sync::scan::{ScanError, ScanJob};

use crate::flow::{Dev, dev, dev_with, pull, rw, send};

/// `n` files: `d0/f0` … in directories of five.
fn fill(d: &mut Dev, n: usize) {
    for i in 0..n {
        let dir = format!("d{}", i / 5);
        if d.fs.lstat(&dir).unwrap().is_none() {
            d.fs.create_dir(&dir).unwrap();
        }
        write_all(&d.fs, &file(i), format!("file {i}").as_bytes()).unwrap();
    }
    d.core.scan("").unwrap();
}

fn file(i: usize) -> String {
    format!("d{}/f{i}", i / 5)
}

fn rm(d: &Dev, files: impl IntoIterator<Item = usize>) {
    for i in files {
        d.fs.remove_file(&file(i)).unwrap();
    }
}

/// Tombstones this device made since `seq` (what it would announce as its deletes).
fn deletes_since(d: &Dev, seq: u64) -> Vec<String> {
    d.core.announce_since(seq, usize::MAX).unwrap().into_iter().filter(|e| e.file.info.deleted).map(|e| e.file.info.path).collect()
}

fn seq(d: &Dev) -> u64 {
    d.core.index_state().unwrap().1
}

/// The failure: the threshold off by one ("more than 60 %" holding 59 %, or letting 61 % go to every device).
#[test]
fn more_than_60_percent_gone_is_held_and_59_percent_is_not() {
    let key = rw();
    let mut a = dev("A", 1, &key);
    fill(&mut a, 100);
    let s = seq(&a);
    rm(&a, 0..59);
    let r = a.core.scan("").unwrap();
    assert_eq!((r.deleted, r.gone), (59, 0), "59 of 100: recorded as before");
    assert_eq!(a.core.deletes_held().unwrap(), None);
    assert_eq!(deletes_since(&a, s).len(), 59);

    let mut b = dev("B", 2, &key);
    fill(&mut b, 100);
    let s = seq(&b);
    rm(&b, 0..61);
    let r = b.core.scan("").unwrap();
    assert_eq!((r.deleted, r.gone), (0, 61), "61 of 100: held");
    assert_eq!(b.core.deletes_held().unwrap(), Some((61, 100)));
    assert!(deletes_since(&b, s).is_empty(), "nothing announced while it waits");
    // Asked again (the hourly scan): still held, still nothing recorded.
    let r = b.core.scan("").unwrap();
    assert_eq!(r.deleted, 0);
    assert!(deletes_since(&b, s).is_empty());
}

/// The failure: a small folder asking when its few files go (deleting 1 of 2, or all of 9).
#[test]
fn fewer_than_10_files_gone_never_ask() {
    let mut a = dev("A", 1, &rw());
    fill(&mut a, 9);
    rm(&a, 0..9);
    let r = a.core.scan("").unwrap();
    assert_eq!(r.deleted, 9);
    assert_eq!(a.core.deletes_held().unwrap(), None);
}

/// The failure: deletes the watcher hands over as several scans (one per path or directory) each decided alone, so
/// none of them reaches the share and all of them go to every device.
#[test]
fn deletes_found_by_several_scans_count_together_and_later_ones_join() {
    let mut a = dev("A", 1, &rw());
    fill(&mut a, 30);
    let s = seq(&a);
    // d0 … d3: 20 of 30 files, one scan each, as the driver scans a pass's directories.
    rm(&a, 0..20);
    for dir in ["d0", "d1", "d2", "d3"] {
        let mut job = ScanJob::new(dir);
        while !a.core.scan_step(&mut job).unwrap() {}
        assert_eq!(job.report().deleted, 0, "a scan records no delete before the folder decides");
    }
    assert!(deletes_since(&a, s).is_empty());
    let settled = a.core.settle_deletes().unwrap();
    assert!(settled.began);
    assert_eq!(settled.holding, Some((20, 30)));
    // Each scan decided alone (25 % or less of the folder): every delete would have gone out.
    // Later: one more delete joins the hold; a file put back leaves it.
    rm(&a, [20]);
    write_all(&a.fs, &file(0), b"file 0").unwrap();
    for dir in ["d4", "d0"] {
        let mut job = ScanJob::new(dir);
        while !a.core.scan_step(&mut job).unwrap() {}
    }
    let settled = a.core.settle_deletes().unwrap();
    assert!(!settled.began);
    assert_eq!(settled.holding, Some((20, 30)), "21 deleted, 1 back");
    assert_eq!(settled.recorded, 0);
    assert!(deletes_since(&a, s).is_empty());
}

/// The failure: a folder whose disk went away (or that was deleted or moved whole) read as every file deleted, and
/// held or recorded as a mass delete instead of *Folder missing*.
#[test]
fn a_missing_folder_or_disk_is_never_a_mass_delete() {
    let mut a = dev("A", 1, &rw());
    fill(&mut a, 20);
    let s = seq(&a);
    // The whole folder gone (its marker with it).
    for e in a.fs.read_dir("").unwrap().entries {
        remove_all(&a.fs, &e.name);
    }
    assert!(matches!(a.core.scan(""), Err(ScanError::FolderMissing)));
    assert_eq!(a.core.deletes_held().unwrap(), None);
    assert!(deletes_since(&a, s).is_empty());

    // The disk goes away between a scan that found deletes (a quarter: they would be recorded) and the decision.
    let mut b = dev("B", 2, &rw());
    fill(&mut b, 20);
    let s = seq(&b);
    rm(&b, 0..5);
    let mut job = ScanJob::new("");
    while !b.core.scan_step(&mut job).unwrap() {}
    remove_all(&b.fs, ".seedwell");
    assert!(matches!(b.core.settle_deletes(), Err(ScanError::FolderMissing)));
    assert!(deletes_since(&b, s).is_empty(), "nothing recorded without the marker");
    assert_eq!(b.core.deletes_held().unwrap(), None);
}

fn remove_all(fs: &MemFs, p: &str) {
    if fs.lstat(p).unwrap().is_some_and(|m| m.kind == seedwell_sync_proto::model::FileKind::Dir) {
        for e in fs.read_dir(p).unwrap().entries {
            remove_all(fs, &format!("{p}/{}", e.name));
        }
        fs.remove_dir(p).unwrap();
    } else {
        fs.remove_file(p).unwrap();
    }
}

/// Two devices with 20 files; A deletes 15 (75 %): held.
fn held_pair() -> (Dev, Dev) {
    let key = rw();
    let (mut a, mut b) = (dev("A", 1, &key), dev("B", 2, &key));
    fill(&mut a, 20);
    send(&a, &mut b);
    pull(&mut b, &[&a]);
    send(&b, &mut a);
    rm(&a, 0..15);
    a.core.scan("").unwrap();
    assert_eq!(a.core.deletes_held().unwrap(), Some((15, 20)));
    (a, b)
}

/// The failures: a pull bringing back a file the user deleted while the user decides (a newer version from another
/// device, or a pull that finds the file missing), or the hold stopping the folder's other changes.
#[test]
fn while_held_pulls_bring_nothing_back_and_other_changes_still_flow() {
    let (mut a, mut b) = held_pair();
    // B: a new version of a held file, a new file, and a delete of a held file.
    write_all(&b.fs, &file(0), b"B's edit").unwrap();
    write_all(&b.fs, "new.txt", b"new").unwrap();
    b.fs.remove_file(&file(1)).unwrap();
    b.core.scan("").unwrap();
    send(&b, &mut a);
    let r = pull(&mut a, &[&b]);
    assert!(r.failed.is_empty() && r.rescan.is_empty(), "{r:?}");
    for i in 0..15 {
        assert!(a.fs.lstat(&file(i)).unwrap().is_none(), "{} came back", file(i));
    }
    assert_eq!(read_all(&a.fs, "new.txt").unwrap(), b"new", "another file still comes");
    assert_eq!(a.core.deletes_held().unwrap(), Some((14, 20)), "B's delete of d0/f1 taken: held no more");

    // A's own change goes out; its held deletes do not.
    let s = seq(&a);
    write_all(&a.fs, "mine.txt", b"mine").unwrap();
    a.core.scan("").unwrap();
    let sent: Vec<_> = a.core.announce_since(s, usize::MAX).unwrap();
    assert!(sent.iter().any(|e| e.file.info.path == "mine.txt"));
    assert!(sent.iter().all(|e| !e.file.info.deleted), "{sent:?}");
    send(&a, &mut b);
    pull(&mut b, &[&a]);
    assert_eq!(read_all(&b.fs, "mine.txt").unwrap(), b"mine");
    for i in 2..15 {
        assert!(b.fs.lstat(&file(i)).unwrap().is_some(), "B lost {}", file(i));
    }
}

/// The failure: *Delete Everywhere* deleting nothing on the other devices, or less than what was held.
#[test]
fn delete_everywhere_deletes_the_held_files_on_every_device() {
    let (mut a, mut b) = held_pair();
    assert_eq!(a.core.confirm_deletes().unwrap(), Decided::Done { files: 15, only_here: 0 });
    assert_eq!(a.core.deletes_held().unwrap(), None);
    send(&a, &mut b);
    pull(&mut b, &[&a]);
    for i in 0..20 {
        assert_eq!(b.fs.lstat(&file(i)).unwrap().is_some(), i >= 15, "{}", file(i));
    }
    // Deletes after it are decided as before.
    let s = seq(&a);
    rm(&a, [15]);
    assert_eq!(a.core.scan("").unwrap().deleted, 1);
    assert_eq!(deletes_since(&a, s), vec![file(15)]);
}

/// The failure: *Restore Files* deleting anything on another device, or leaving the files away here.
#[test]
fn restore_files_fetches_them_back_and_deletes_nothing() {
    let (mut a, mut b) = held_pair();
    let s = seq(&a);
    assert_eq!(a.core.restore_deleted().unwrap(), Decided::Done { files: 15, only_here: 0 });
    assert_eq!(a.core.deletes_held().unwrap(), None);
    pull(&mut a, &[&b]);
    for i in 0..20 {
        assert_eq!(read_all(&a.fs, &file(i)).unwrap(), format!("file {i}").as_bytes());
    }
    let r = a.core.scan("").unwrap();
    assert_eq!((r.changed, r.deleted, r.gone), (0, 0, 0));
    assert!(deletes_since(&a, s).is_empty());
    send(&a, &mut b);
    pull(&mut b, &[&a]);
    for i in 0..20 {
        assert!(b.fs.lstat(&file(i)).unwrap().is_some());
    }
}

/// The failures: *Restore Files* leaving a need nobody can fill for a file only this device had (it would wait for
/// it forever), instead of letting it go; or letting it go without saying so (the user is told how many).
#[test]
fn restore_lets_go_of_a_file_no_other_device_has() {
    let (mut a, b) = held_pair();
    // A's own file that B never heard of, deleted with the others.
    write_all(&a.fs, "d0/only-here", b"x").unwrap();
    a.core.scan("").unwrap();
    a.fs.remove_file("d0/only-here").unwrap();
    a.core.scan("").unwrap();
    assert_eq!(a.core.restore_deleted().unwrap(), Decided::Done { files: 15, only_here: 1 });
    pull(&mut a, &[&b]);
    assert_eq!(a.core.need_totals().unwrap(), (0, 0));
    assert!(a.core.store().local("d0/only-here").unwrap().is_some_and(|r| r.file.info.deleted));
}

/// The failures: a restart forgetting the hold (the next scan would decide again, and might let the deletes go), and an
/// answer given while the scan after a start has not found the held files yet doing nothing while it says 0 (or
/// applying later to whatever is gone by then).
#[test]
fn a_hold_survives_a_restart_and_an_answer_waits_for_the_scan() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("index.redb");
    let key = rw();
    let fs = MemFs::new();
    let open = |fs: &MemFs| dev_with(fs.clone(), "A", 1, &key, Box::new(seedwell_sync::store_redb::RedbStore::open(&db, 1).unwrap()));
    let mut a = open(&fs);
    fill(&mut a, 20);
    let s = seq(&a);
    rm(&a, 0..15);
    a.core.scan("").unwrap();
    drop(a);

    let mut a = open(&fs);
    assert_eq!(a.core.deletes_held().unwrap(), Some((15, 20)), "known before the first scan");
    assert_eq!(a.core.confirm_deletes().unwrap(), Decided::Busy, "the held files are not known yet");
    // A scan of one directory before the whole one: the count kept stands.
    a.core.scan("d0").unwrap();
    assert_eq!(a.core.deletes_held().unwrap(), Some((15, 20)));
    assert_eq!(a.core.restore_deleted().unwrap(), Decided::Busy);
    a.core.scan("").unwrap();
    assert_eq!(a.core.deletes_held().unwrap(), Some((15, 20)));
    assert!(deletes_since(&a, s).is_empty());
    assert_eq!(a.core.confirm_deletes().unwrap(), Decided::Done { files: 15, only_here: 0 });
    assert_eq!(deletes_since(&a, s).len(), 15);
    assert!(a.core.store().delete_guard().unwrap().is_off());
}

/// The failure: an answer a restart cut off (kept, not carried out) applied to whatever is gone when the folder next
/// decides: deletes made after the answer would go to every device without a question.
#[test]
fn an_answer_cut_off_by_a_restart_covers_only_the_files_it_was_given_for() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("index.redb");
    let key = rw();
    let fs = MemFs::new();
    let open = |fs: &MemFs| dev_with(fs.clone(), "A", 1, &key, Box::new(seedwell_sync::store_redb::RedbStore::open(&db, 1).unwrap()));
    let mut a = open(&fs);
    fill(&mut a, 30);
    let s = seq(&a);
    rm(&a, 0..20);
    a.core.scan("").unwrap();
    assert_eq!(a.core.deletes_held().unwrap(), Some((20, 30)));
    drop(a);
    // Delete Everywhere, kept, and a crash before anything was recorded.
    {
        let mut store = seedwell_sync::store_redb::RedbStore::open(&db, 1).unwrap();
        let answer = Answer { delete: true, paths: (0..20).map(file).collect() };
        store.apply(vec![Op::SetDeleteGuard(GuardState { holding: Some(Hold { files: 20, of: 30 }), window: None, answer: Some(answer) })]).unwrap();
    }
    let mut a = open(&fs);
    // The rest goes after the answer: a delete of its own, judged afresh.
    rm(&a, 20..30);
    a.core.scan("").unwrap();
    let gone = deletes_since(&a, s);
    assert_eq!(gone.iter().filter(|p| p.contains("/f")).count(), 20, "the answer's 20 files, not the later 10: {gone:?}");
    assert!((20..30).all(|i| !gone.contains(&file(i))));
    assert_eq!(a.core.deletes_held().unwrap(), Some((10, 10)), "the later deletes are held: all that was left");
}

/// The failure: a read-only device holding (and asking about) deletes that are its own local changes and never leave
/// it, or one of them reaching a writer.
#[test]
fn a_read_only_devices_deletes_are_local_changes_never_held() {
    let key = rw();
    let ro = key.read_only().unwrap();
    let (mut a, mut r) = (dev("A", 1, &key), dev("R", 3, &ro));
    fill(&mut a, 20);
    send(&a, &mut r);
    pull(&mut r, &[&a]);
    rm(&r, 0..15);
    let r_scan = r.core.scan("").unwrap();
    assert_eq!((r_scan.deleted, r_scan.gone), (15, 0), "recorded as local changes at once");
    assert_eq!(r.core.deletes_held().unwrap(), None);
    send(&r, &mut a);
    assert_eq!(a.core.need_totals().unwrap().0, 0, "A takes nothing from R");
    assert!((0..20).all(|i| a.fs.lstat(&file(i)).unwrap().is_some()));
}

/// The failure: renaming or moving a big folder taken for a mass delete (its old names are gone, its new ones are new
/// files) and held, or its old names held while deletes are, so that Restore Files would bring back a second copy.
#[test]
fn a_renamed_folder_is_never_a_mass_delete() {
    let mut a = dev("A", 1, &rw());
    fill(&mut a, 20);
    // 15 of 20 files leave their names in one scan.
    for d in 0..3 {
        a.fs.rename(&format!("d{d}"), &format!("renamed{d}")).unwrap();
    }
    let r = a.core.scan("").unwrap();
    assert_eq!(a.core.deletes_held().unwrap(), None, "a rename asks nothing");
    assert_eq!(r.deleted, 18, "the 15 old names and their 3 folders");
    // The watcher's way: the old and the new folders as scans of their own, decided together.
    for d in 0..3 {
        a.fs.rename(&format!("renamed{d}"), &format!("moved{d}")).unwrap();
    }
    for d in 0..3 {
        for scope in [format!("renamed{d}"), format!("moved{d}")] {
            let mut job = ScanJob::new(&scope);
            while !a.core.scan_step(&mut job).unwrap() {}
        }
    }
    let s = a.core.settle_deletes().unwrap();
    assert_eq!((s.holding, s.recorded), (None, 18));

    // While deletes are held, a rename's old names are recorded, not held.
    let mut b = dev("B", 2, &rw());
    fill(&mut b, 40);
    rm(&b, 0..30);
    b.core.scan("").unwrap();
    assert_eq!(b.core.deletes_held().unwrap(), Some((30, 40)));
    b.fs.rename("d6", "e6").unwrap();
    let r = b.core.scan("").unwrap();
    assert_eq!(r.deleted, 6, "d6's 5 files and the folder");
    assert_eq!(b.core.deletes_held().unwrap(), Some((30, 40)));
}

/// The failure: files Restore Files brought back, or a held file the user put back, that a host showing the folder
/// (a File Provider, which let go of them when they were deleted) never hears of: the index did not change for them.
#[test]
fn restored_and_put_back_files_are_in_the_hosts_feed_again() {
    let (mut a, b) = held_pair();
    // One put back by hand: its record is as it was, so only the feed can tell.
    let anchor = a.core.anchor().unwrap();
    write_all(&a.fs, &file(14), b"file 14").unwrap();
    a.core.scan("").unwrap();
    assert_eq!(a.core.deletes_held().unwrap(), Some((14, 20)));
    let page = a.core.changes(anchor, 1000).unwrap();
    assert!(page.items.iter().any(|i| i.path == file(14)), "{:?}", page.items.iter().map(|i| &i.path).collect::<Vec<_>>());

    let anchor = a.core.anchor().unwrap();
    a.core.restore_deleted().unwrap();
    pull(&mut a, &[&b]);
    let page = a.core.changes(anchor, 1000).unwrap();
    let paths: std::collections::BTreeSet<&str> = page.items.iter().map(|i| i.path.as_str()).collect();
    for i in 0..14 {
        assert!(paths.contains(file(i).as_str()), "{} not in the feed: {paths:?}", file(i));
    }
}

/// The failure: a slow bulk delete (an `rm -rf` over minutes, which the watcher hands over a minute at a time) going to
/// every device in slices, each under the share of what was left, before anything holds; also after a restart in the
/// middle of it.
#[test]
fn a_slow_delete_in_passes_under_the_share_is_held_once_their_sum_passes_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("index.redb");
    let key = rw();
    let fs = MemFs::new();
    let open = |fs: &MemFs| dev_with(fs.clone(), "A", 1, &key, Box::new(seedwell_sync::store_redb::RedbStore::open(&db, 1).unwrap()));
    let mut a = open(&fs);
    fill(&mut a, 100);
    let s = seq(&a);
    // 30 % of 100, then 20 of the 70 left (29 %): each recorded as before.
    rm(&a, 0..30);
    assert_eq!(a.core.scan("").unwrap().deleted, 30);
    drop(a);
    let mut a = open(&fs);
    rm(&a, 30..50);
    assert_eq!(a.core.scan("").unwrap().deleted, 20);
    // 15 of the 50 left (30 %), but 65 of the 100 the folder had when the window began: held.
    rm(&a, 50..65);
    let r = a.core.scan("").unwrap();
    assert_eq!((r.deleted, r.gone), (0, 15));
    assert_eq!(a.core.deletes_held().unwrap(), Some((15, 100)));
    assert_eq!(deletes_since(&a, s).len(), 50, "only the first two passes went out");
}

/// The failures: a file another device copied (pulled here) taken for the new name of a held file, so the held delete
/// goes out as a "move"; a held file taken for moved by every later full scan when this device's user copies its
/// content elsewhere; and an unhashed file (listed, not read) matched to a gone one by size and time alone.
#[test]
fn only_this_devices_own_new_files_of_the_same_pass_and_content_make_a_move() {
    // B copies d0 to "copy0", keeping the files' times; A, holding d0's deletes, pulls the copies.
    let (mut a, mut b) = held_pair();
    b.fs.create_dir("copy0").unwrap();
    for i in 0..5 {
        let m = b.fs.lstat(&file(i)).unwrap().unwrap();
        write_all(&b.fs, &format!("copy0/f{i}"), format!("file {i}").as_bytes()).unwrap();
        b.fs.set_mtime(&format!("copy0/f{i}"), m.mtime_ns).unwrap();
    }
    b.core.scan("").unwrap();
    send(&b, &mut a);
    let s = seq(&a);
    pull(&mut a, &[&b]);
    a.core.scan("").unwrap();
    assert!(deletes_since(&a, s).is_empty(), "no held delete went out: {:?}", deletes_since(&a, s));
    assert_eq!(a.core.deletes_held().unwrap(), Some((15, 20)));

    // A's user copies a held file's content elsewhere: the held file is no more moved than before.
    let rec = a.core.store().local(&file(5)).unwrap().unwrap();
    a.fs.create_dir("elsewhere").unwrap();
    write_all(&a.fs, "elsewhere/f5", b"file 5").unwrap();
    a.fs.set_mtime("elsewhere/f5", rec.file.info.mtime_ns).unwrap();
    let s = seq(&a);
    a.core.scan("").unwrap();
    assert!(deletes_since(&a, s).is_empty(), "{:?}", deletes_since(&a, s));
    assert_eq!(a.core.deletes_held().unwrap(), Some((15, 20)));

    // Listed, not read: same size and time is no proof of the same content.
    // 25 of 30 gone, 10 new files of the same sizes and times: 25 of 40 is a mass delete (taken for 10 moves, the
    // other 15 would be half of 30, and nothing would be asked).
    let mut c = dev("C", 3, &rw());
    c.core.set_list_first(true);
    fill(&mut c, 30);
    for i in 0..25 {
        let m = c.fs.lstat(&file(i)).unwrap().unwrap();
        c.fs.remove_file(&file(i)).unwrap();
        if i < 10 {
            let other = format!("othr {i}");
            assert_eq!(other.len() as u64, m.size);
            write_all(&c.fs, &format!("new{i}"), other.as_bytes()).unwrap();
            c.fs.set_mtime(&format!("new{i}"), m.mtime_ns).unwrap();
        }
    }
    c.core.scan("").unwrap();
    assert_eq!(c.core.deletes_held().unwrap().map(|h| h.0), Some(25), "unhashed files never make a move");
}
