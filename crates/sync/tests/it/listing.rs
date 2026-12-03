//! A device's first sync of a big folder: the other device's list arrives in batches of
//! [`seedwell_sync_proto::msg::MAX_INDEX_ENTRIES`], each applied on its own, while pull rounds run between them.

use std::sync::Arc;

use seedwell_sync::folder::{RemoteError, RemoteIndex};
use seedwell_sync::fs::{Fs, write_all};
use seedwell_sync_proto::ids::ShortId;
use seedwell_sync_proto::model::IndexEntry;
use seedwell_sync_proto::msg::MAX_INDEX_ENTRIES;

use crate::flow::{Dev, Disks, dev, learn_writers, pull, rw};

/// A device with `n` small files in directories of 100, scanned.
fn with_files(n: usize) -> Dev {
    fill(dev("A", 1, &rw()), n)
}

/// `a` with `n` small files in directories of 100, scanned.
fn fill(mut a: Dev, n: usize) -> Dev {
    for i in 0..n {
        let dir = format!("d{}", i / 100);
        if i % 100 == 0 {
            a.fs.create_dir(&dir).unwrap();
        }
        write_all(&a.fs, &format!("{dir}/f{i:05}.txt"), format!("file {i}").as_bytes()).unwrap();
    }
    a.core.scan("").unwrap();
    a
}

/// `from`'s whole index as the frames of a full send: batches of at most [`MAX_INDEX_ENTRIES`], the last one empty and
/// done.
fn full_send(from: &Dev) -> Vec<RemoteIndex> {
    let (index_id, _) = from.core.index_state().unwrap();
    let entries = from.core.announce_since(0, usize::MAX).unwrap();
    let mut frames: Vec<RemoteIndex> =
        entries.chunks(MAX_INDEX_ENTRIES).map(|c| RemoteIndex { index_id, full: true, done: false, entries: c.to_vec() }).collect();
    frames.push(RemoteIndex { index_id, full: true, done: true, entries: vec![] });
    frames
}

/// The failure: a pull round ends early for a peer's batch waiting for the core, and what it did is not recorded (files
/// on disk the index does not know: the next scan takes them for this device's own new versions), or the steps it did
/// not reach are dropped (files never pulled). Every round ended early recorded each file it placed, and the rounds
/// after it place the rest.
#[test]
fn a_round_ended_early_records_what_it_did_and_the_next_rounds_do_the_rest() {
    let n = 3 * seedwell_sync::pull::END_EARLY_EVERY + 50;
    let a = with_files(n);
    let mut b = dev("B", 2, &rw());
    learn_writers(&mut b.core, &a.core.writers()).unwrap();
    for f in full_send(&a) {
        b.core.apply_remote(a.core.me(), f).unwrap();
    }
    // A batch waits for the core at every look.
    b.core.set_round_end(Some(Arc::new(|| true)));
    let source = Disks(vec![&a.fs]);
    let name = |_: ShortId| "A".to_string();
    let mut early = 0;
    loop {
        let r = b.core.pull(&source, &name, 64 << 20).unwrap();
        let on_disk = (0..n).filter(|i| b.fs.lstat(&format!("d{}/f{i:05}.txt", i / 100)).unwrap().is_some()).count() as u64;
        assert_eq!(b.core.local_totals().unwrap().0, on_disk, "each file placed is recorded when its round ends");
        if r.ended_early {
            early += 1;
            assert!(r.done > 0, "a round ended early still got somewhere");
            continue;
        }
        if r.done == 0 {
            break;
        }
    }
    assert!(early >= 3, "rounds ended early: {early}");
    b.core.set_round_end(None);
    assert_eq!(pull(&mut b, &[&a]).done, 0, "nothing left");
    assert_eq!(b.core.local_totals().unwrap().0, n as u64);
    assert_eq!(b.core.need_totals().unwrap().0, 0);
}

fn paths(entries: &[IndexEntry]) -> Vec<String> {
    entries.iter().map(|e| e.file.info.path.clone()).collect()
}

/// The failure: a big batch's signatures are checked on several threads, and a forged entry in a part other than the
/// first slips through (a part's answer lost), or the batch is refused naming another entry than the first forged one
/// (the parts' answers taken out of order). Whichever part holds them, the batch is refused, naming the first forged
/// entry, and nothing of it is stored; an honest batch is taken whole.
#[test]
fn a_forged_entry_anywhere_in_a_big_batch_refuses_it_naming_the_first() {
    let a = with_files(MAX_INDEX_ENTRIES);
    let mut b = dev("B", 2, &rw());
    learn_writers(&mut b.core, &a.core.writers()).unwrap();
    let (index_id, _) = a.core.index_state().unwrap();
    // A whole batch (the files and their directories: a few more than a batch).
    let entries = a.core.announce_since(0, MAX_INDEX_ENTRIES).unwrap();
    assert_eq!(entries.len(), MAX_INDEX_ENTRIES);
    let names = paths(&entries);
    let me: ShortId = a.core.me();
    for forged in [vec![0], vec![999], vec![600, 999], vec![300, 301, 700], vec![1, 999]] {
        let mut batch = entries.clone();
        for &i in &forged {
            // The size changed after it was signed.
            batch[i].file.info.size += 1;
        }
        let got = b.core.apply_remote(me, RemoteIndex { index_id, full: true, done: true, entries: batch });
        match got {
            Err(RemoteError::BadSignature(p)) => assert_eq!(p, names[forged[0]], "forged at {forged:?}"),
            other => panic!("forged at {forged:?}: {other:?}"),
        }
        assert!(b.core.store().remote(&names[forged[0] ^ 1]).unwrap().is_empty(), "nothing of a refused batch stored");
    }
    let stored = b.core.apply_remote(me, RemoteIndex { index_id, full: true, done: true, entries }).unwrap();
    assert_eq!(stored, MAX_INDEX_ENTRIES);
}

/// Crashes, as a copy of the index file taken while it is open leaves it. Unix only: Windows will not let another
/// handle read the parts of the file redb has locked.
#[cfg(unix)]
mod crash {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    use seedwell_sync::folder::RemoteIndex;
    use seedwell_sync::fs::{Fs, MemFs, write_all};
    use seedwell_sync::index::{IndexStore, MemStore};
    use seedwell_sync::pull::{ChunkRequest, ChunkSource, FetchError};
    use seedwell_sync::store_redb::RedbStore;
    use seedwell_sync_proto::ids::ShortId;
    use seedwell_sync_proto::msg::MAX_INDEX_ENTRIES;

    use super::{fill, full_send, with_files};
    use crate::flow::{Disks, dev_with, learn_writers, rw};

    fn copy(f: &RemoteIndex) -> RemoteIndex {
        RemoteIndex { index_id: f.index_id, full: f.full, done: f.done, entries: f.entries.clone() }
    }

    /// What `store` holds of `peer`'s index: none, or what it says it holds (the index id it tells the peer, which then
    /// sends only what is newer, or everything again).
    fn held(store: &dyn IndexStore, peer: ShortId) -> u64 {
        store.peer(peer).unwrap().map_or(0, |s| s.index_id)
    }

    /// The failure: the batches of a full send in progress are committed without waiting for the disk (only its end
    /// waits), and a crash in the middle leaves the store saying it holds the peer's index while entries of it are
    /// missing: the peer then sends only what is newer, and those files are never known here. Or a batch lands twice,
    /// or half of one, or what a crash keeps mixes the old index and the new one. B holds A's older index whole when A
    /// (its database reset) sends its new one; between two batches B records a change of its own (durable, and so
    /// everything before it). After a crash at any point (a copy of the index file taken then, as a crash of the
    /// process leaves it): before B's change, B holds the old index as it was (the batches since went with the crash);
    /// after it, none of A's index (the next session asks for all of it), with the batches up to the change; at the
    /// end, all of the new one. Sent again, every file of the new index is needed exactly once, and B's change stays.
    #[test]
    fn a_crash_in_the_middle_of_a_full_send_loses_no_entry_and_asks_for_all_of_it_again() {
        let old = fill(dev_with(MemFs::new(), "A", 1, &rw(), Box::new(MemStore::new(41))), 50);
        let n = 3 * MAX_INDEX_ENTRIES + 500;
        // A again, its database reset (another index).
        let a = fill(dev_with(MemFs::new(), "A", 1, &rw(), Box::new(MemStore::new(42))), n);
        let (old_index, new_index) = (old.core.index_state().unwrap().0, a.core.index_state().unwrap().0);
        assert_ne!(old_index, new_index);
        let frames = full_send(&a);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.redb");
        let disk = MemFs::new();
        let mut b = dev_with(disk.clone(), "B", 2, &rw(), Box::new(RedbStore::open(&path, 2).unwrap()));
        learn_writers(&mut b.core, &a.core.writers()).unwrap();
        for f in full_send(&old) {
            b.core.apply_remote(old.core.me(), f).unwrap();
        }
        assert_eq!(held(b.core.store(), a.core.me()), old_index);
        let (writers, me) = (a.core.writers(), a.core.me());
        // B's own change comes after this batch.
        let mine = 1;
        let needed = (n + n.div_ceil(100)) as u64;
        for (k, frame) in frames.iter().enumerate() {
            b.core.apply_remote(me, copy(frame)).unwrap();
            if k == mine {
                write_all(&disk, "mine.txt", b"B's own").unwrap();
                b.core.scan("").unwrap();
            }
            let crashed = dir.path().join(format!("crash{k}.redb"));
            std::fs::copy(&path, &crashed).unwrap();
            let mut c = dev_with(disk.clone(), "B", 2, &rw(), Box::new(RedbStore::open(&crashed, 0).unwrap()));
            learn_writers(&mut c.core, &writers).unwrap();
            let store = c.core.store();
            if k + 1 == frames.len() {
                assert_eq!(held(store, me), new_index, "the end of the send is durable");
            } else if k < mine {
                assert_eq!(held(store, me), old_index, "before B's change, the old index whole (crash after batch {k})");
                assert!(store.local("mine.txt").unwrap().is_none());
            } else {
                assert_eq!(held(store, me), 0, "after B's change, none of A's index (crash after batch {k})");
                for f in &frames[..=mine] {
                    assert!(f.entries.iter().all(|e| !store.remote(&e.file.info.path).unwrap().is_empty()), "the batches up to B's change, kept");
                }
                assert!(store.local("mine.txt").unwrap().is_some(), "and the change");
            }
            if held(c.core.store(), me) != new_index {
                // The next session: all of it again.
                for f in &frames {
                    c.core.apply_remote(me, copy(f)).unwrap();
                }
            }
            assert_eq!(held(c.core.store(), me), new_index);
            assert_eq!(c.core.need_totals().unwrap().0, needed, "every file and directory of the new index needed, once (crash after batch {k})");
            for p in ["d0/f00000.txt", &format!("d{}/f{:05}.txt", (n - 1) / 100, n - 1)] {
                assert_eq!(c.core.store().remote(p).unwrap().len(), 1, "{p}: one entry, the new index's");
            }
            drop(c);
            std::fs::remove_file(&crashed).unwrap();
        }
    }

    /// Answers from a device's disk, and takes the crash image of an index file at the first request: a round fetching
    /// what it then places, before its renames and its commit.
    struct CrashAtFirstFetch<'a> {
        from: &'a MemFs,
        index: &'a Path,
        image: &'a Path,
        taken: AtomicBool,
    }

    impl ChunkSource for CrashAtFirstFetch<'_> {
        fn fetch(&self, reqs: &[ChunkRequest]) -> Vec<Result<Vec<u8>, FetchError>> {
            if !self.taken.swap(true, Ordering::SeqCst) {
                std::fs::copy(self.index, self.image).unwrap();
            }
            Disks(vec![self.from]).fetch(reqs)
        }
    }

    /// The failure: the batches of a full send in progress are committed without waiting for the disk, and a round
    /// places files from them; a crash after the renames and before anything made those batches durable leaves files on
    /// the disk that no need points at, and the next scan takes each for this device's own new version (a pulled delete
    /// there would come back as this device's delete). What a round places from comes off the disk with it: after a
    /// crash taken while the round fetched (its renames made durable after it), every file it placed is the peer's
    /// version, none this device's own.
    #[test]
    fn a_file_placed_from_a_batch_not_yet_on_disk_never_becomes_this_devices_own_after_a_crash() {
        let a = with_files(MAX_INDEX_ENTRIES + 10);
        let frames = full_send(&a);
        let dir = tempfile::tempdir().unwrap();
        let (index, image) = (dir.path().join("b.redb"), dir.path().join("image.redb"));
        let disk = MemFs::new();
        let mut b = dev_with(disk.clone(), "B", 2, &rw(), Box::new(RedbStore::open(&index, 2).unwrap()));
        learn_writers(&mut b.core, &a.core.writers()).unwrap();
        // The first batch of the send: not its end.
        assert!(!frames[0].done);
        b.core.apply_remote(a.core.me(), copy(&frames[0])).unwrap();
        let source = CrashAtFirstFetch { from: &a.fs, index: &index, image: &image, taken: AtomicBool::new(false) };
        let placed = b.core.pull(&source, &|_: ShortId| "A".to_string(), 64 << 20).unwrap().done;
        assert!(placed > 0 && source.taken.load(Ordering::SeqCst));
        drop(b);
        // The crash: the index as it was on the disk then, the folder as the round left it.
        let mut c = dev_with(disk.clone(), "B", 2, &rw(), Box::new(RedbStore::open(&image, 0).unwrap()));
        learn_writers(&mut c.core, &a.core.writers()).unwrap();
        c.core.scan("").unwrap();
        let mut seen = 0;
        for e in &frames[0].entries {
            let p = &e.file.info.path;
            if e.file.info.kind != seedwell_sync_proto::model::FileKind::File || disk.lstat(p).unwrap().is_none() {
                continue;
            }
            seen += 1;
            let rec = c.core.store().local(p).unwrap().expect("scanned");
            assert_eq!(rec.file.info.modified_by, a.core.me(), "{p}: the peer's version, not a new one of this device's");
        }
        assert!(seen > 0, "the round placed files");
    }

    /// The failure: an on-demand folder works out what is available after every batch of a peer's, reading its own
    /// records changed since, and that read makes the store durable first: every batch of a full send waits for the
    /// disk after all. A batch of a full send in progress is not on the disk until something durable follows it: a
    /// crash right after it (a copy of the index file) has none of it.
    #[test]
    fn an_on_demand_folder_does_not_make_each_batch_of_a_full_send_wait_for_the_disk() {
        let a = with_files(MAX_INDEX_ENTRIES + 10);
        let frames = full_send(&a);
        let dir = tempfile::tempdir().unwrap();
        let (index, image) = (dir.path().join("b.redb"), dir.path().join("image.redb"));
        let mut b = dev_with(MemFs::new(), "B", 2, &rw(), Box::new(RedbStore::open(&index, 2).unwrap()));
        b.core.set_on_demand(true).unwrap();
        learn_writers(&mut b.core, &a.core.writers()).unwrap();
        let first = frames[0].entries[0].file.info.path.clone();
        b.core.apply_remote(a.core.me(), copy(&frames[0])).unwrap();
        assert!(!b.core.store().remote(&first).unwrap().is_empty());
        std::fs::copy(&index, &image).unwrap();
        let c = RedbStore::open(&image, 0).unwrap();
        assert!(c.peer(a.core.me()).unwrap().is_none(), "the batch did not wait for the disk");
        assert!(c.remote(&first).unwrap().is_empty());
    }
}
