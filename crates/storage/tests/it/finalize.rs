//! Staging, finalize (atomic moves + cross-volume copy fallback) and crash recovery.

use crate::common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use common::*;
use seedwell_storage::{
    DiskConfig, DiskIo, FilePath, FinalizeOptions, Location, Mode, StagedFile, StorageError, TorrentConfig,
    TorrentHandle, WriteAck,
};

fn disk() -> DiskIo {
    DiskIo::new(DiskConfig {
        io_threads: 2,
        hash_threads: 2,
        ..DiskConfig::default()
    })
}

/// 4 files: relative, relative-in-subdir, a custom absolute target, an empty file.
fn staged_torrent(base: &Path, big: u64) -> (Synth, PathBuf) {
    let custom_dir = base.join("library").join("Movies");
    let files = vec![
        (
            FilePath::Relative(vec!["Show".into(), "a.bin".into()]),
            70_000,
            false,
        ),
        (
            FilePath::Relative(vec!["Show".into(), "sub".into(), "b.bin".into()]),
            big,
            false,
        ),
        (
            FilePath::Absolute(custom_dir.join("Movie (2020).mkv")),
            40_000,
            false,
        ),
        (
            FilePath::Relative(vec!["Show".into(), "empty.txt".into()]),
            0,
            false,
        ),
    ];
    (synth_with_paths(32_768, files, 31), custom_dir)
}

/// Writes the staged files exactly where the handle expects them (as a finished download would).
fn populate_staging(h: &TorrentHandle, s: &Synth) {
    for i in 0..s.layout.file_count() {
        if s.layout.file_len(i) == 0 {
            continue;
        }
        let p = h.file_path(i as u32, Location::Staging).unwrap();
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s.file_bytes(i)).unwrap();
    }
}

fn final_path(h: &TorrentHandle, i: usize) -> PathBuf {
    h.file_path(i as u32, Location::Final).unwrap()
}

fn assert_finalized(h: &TorrentHandle, s: &Synth, root: &Path) {
    for i in 0..s.layout.file_count() {
        let p = final_path(h, i);
        assert_eq!(std::fs::read(&p).unwrap(), s.file_bytes(i), "{p:?}");
        let st = h.file_path(i as u32, Location::Staging).unwrap();
        assert!(!st.exists(), "staged file left behind: {st:?}");
    }
    assert!(
        !root.join(".incomplete").exists(),
        "empty staging tree must be pruned"
    );
    assert_eq!(h.location(), Location::Final);
    let mut leftovers = Vec::new();
    for e in walk(root) {
        if e.to_string_lossy().ends_with(".seedwell-part") || e.to_string_lossy().ends_with(".journal") {
            leftovers.push(e);
        }
    }
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

fn walk(p: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                out.extend(walk(&path));
            }
            out.push(path);
        }
    }
    out
}

#[test]
fn download_to_staging_then_finalize() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("dl");
    std::fs::create_dir_all(&root).unwrap();
    let (s, custom_dir) = staged_torrent(dir.path(), 200_000);
    let io = disk();
    let h = io.add_torrent(
        s.layout.clone(),
        TorrentConfig::download(&root).with_default_staging(),
    );
    h.attach_hashes(s.hashes.clone()).unwrap();
    h.ensure_root().unwrap();

    let mut pend = Vec::new();
    for p in 0..s.layout.piece_count() {
        for (b, d) in s.blocks(p) {
            if let WriteAck::Complete(f) = h.write_block(p, b, &d).unwrap() {
                pend.push(f);
            }
        }
    }
    for f in pend {
        f.wait().unwrap();
    }
    // Everything is in staging, nothing at the final paths yet (media apps never see partials).
    assert!(root.join(".incomplete/Show/a.bin").exists());
    assert!(root.join(".incomplete/.custom").is_dir());
    assert!(!root.join("Show").exists() && !custom_dir.exists());

    let journal = root.join(".incomplete").join("t.journal");
    let rep = h
        .finalize(journal.clone(), FinalizeOptions::default())
        .unwrap()
        .wait()
        .unwrap();
    assert_eq!(rep.renamed, 3);
    assert_eq!(rep.empty_created, 1);
    assert_finalized(&h, &s, &root);
    assert_eq!(
        std::fs::metadata(root.join("Show/empty.txt"))
            .unwrap()
            .len(),
        0
    );
    assert!(custom_dir.join("Movie (2020).mkv").exists());
    assert!(!journal.exists());

    // Switch to seeding and serve a block from the final location.
    h.set_mode(Mode::Seed);
    let blk = h
        .read_block(0, 0, 16_384, Vec::new())
        .unwrap()
        .wait()
        .unwrap();
    assert_eq!(&blk[..], &s.piece(0)[..16_384]);
    // Idempotent.
    h.finalize(journal, FinalizeOptions::default())
        .unwrap()
        .wait()
        .unwrap();
}

fn crash_and_resume(force_copy: bool, big: u64) -> u32 {
    let mut k = 0u32;
    loop {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("dl");
        let (s, _) = staged_torrent(dir.path(), big);
        let journal = root.join(".incomplete").join("t.journal");
        let cfg = || TorrentConfig::seed(&root).with_default_staging();

        let io = disk();
        let h = io.add_torrent(s.layout.clone(), cfg());
        populate_staging(&h, &s);
        let calls = Arc::new(AtomicU32::new(0));
        let c2 = calls.clone();
        let opts = FinalizeOptions {
            force_copy,
            fault: Some(Arc::new(move |step| {
                c2.fetch_add(1, Ordering::Relaxed);
                step < k
            })),
            ..FinalizeOptions::default()
        };
        let first = h.finalize(journal.clone(), opts).unwrap().wait();
        match first {
            Err(StorageError::Interrupted) => {
                // "Process restart": brand-new pools and handle, same on-disk state.
                drop(h);
                drop(io);
                let io2 = disk();
                let h2 = io2.add_torrent(s.layout.clone(), cfg());
                assert_eq!(h2.location(), Location::Staging);
                let opts = FinalizeOptions { force_copy, ..FinalizeOptions::default() };
                h2.finalize(journal.clone(), opts)
                    .unwrap()
                    .wait()
                    .unwrap_or_else(|e| panic!("resume after crash at step {k} failed: {e}"));
                assert_finalized(&h2, &s, &root);
                k += 1;
            }
            Ok(_) => {
                assert_finalized(&h, &s, &root);
                return k; // crash points exhausted: first run finished without interruption
            }
            Err(e) => panic!("step {k}: {e}"),
        }
    }
}

#[test]
fn interrupted_finalize_resumes_at_every_step_rename_path() {
    let steps = crash_and_resume(false, 90_000);
    assert!(steps >= 10, "only {steps} crash points exercised");
}

#[test]
fn interrupted_finalize_resumes_at_every_step_copy_path() {
    // 2.5 MiB file => several copy chunks, so crashes also land mid-copy with a partial .seedwell-part.
    let steps = crash_and_resume(true, 2_621_440);
    assert!(steps >= 25, "only {steps} crash points exercised");
}

#[test]
fn never_overwrites_foreign_destination() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("dl");
    let (s, _) = staged_torrent(dir.path(), 90_000);
    let io = disk();
    let h = io.add_torrent(
        s.layout.clone(),
        TorrentConfig::seed(&root).with_default_staging(),
    );
    populate_staging(&h, &s);
    let dst = final_path(&h, 1);
    std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
    std::fs::write(&dst, b"precious").unwrap();

    let r = h
        .finalize(root.join("j"), FinalizeOptions::default())
        .unwrap()
        .wait();
    assert!(
        matches!(r, Err(StorageError::DestinationExists { file: 1 })),
        "{r:?}"
    );
    assert_eq!(std::fs::read(&dst).unwrap(), b"precious");
    assert!(
        h.file_path(1, Location::Staging).unwrap().exists(),
        "source must stay intact"
    );
    assert_eq!(h.location(), Location::Staging);
}

#[test]
fn missing_staged_file_and_unplugged_destination_volume() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("dl");
    let (s, _) = staged_torrent(dir.path(), 90_000);
    let io = disk();
    let h = io.add_torrent(
        s.layout.clone(),
        TorrentConfig::seed(&root).with_default_staging(),
    );
    populate_staging(&h, &s);
    std::fs::remove_file(h.file_path(0, Location::Staging).unwrap()).unwrap();
    let r = h
        .finalize(root.join("j1"), FinalizeOptions::default())
        .unwrap()
        .wait();
    assert!(
        matches!(r, Err(StorageError::MissingData { file: 0 })),
        "{r:?}"
    );

    // Custom target on a volume that is not mounted: refuse, keep the staged data.
    let unplugged = unplugged_volume();
    let files = vec![
        (FilePath::Relative(vec!["a".into()]), 1000, false),
        (
            FilePath::Absolute(unplugged.join("Media").join("x.mkv")),
            1000,
            false,
        ),
    ];
    let s2 = synth_with_paths(512, files, 3);
    let root2 = dir.path().join("dl2");
    let h2 = io.add_torrent(
        s2.layout.clone(),
        TorrentConfig::seed(&root2).with_default_staging(),
    );
    populate_staging(&h2, &s2);
    let r = h2
        .finalize(root2.join("j2"), FinalizeOptions::default())
        .unwrap()
        .wait();
    assert!(matches!(r, Err(StorageError::MissingRoot)), "{r:?}");
    assert!(!unplugged.exists());
    assert!(h2.file_path(1, Location::Staging).unwrap().exists());
}

/// The root of a volume that is not mounted: a made-up one under /Volumes on Unix, a free drive
/// letter on Windows.
fn unplugged_volume() -> std::path::PathBuf {
    // Not merely a letter that fails `exists()`: a disconnected network drive does, and answers with its own error.
    #[cfg(windows)]
    {
        seedwell_platform::fs::unused_drive_root().expect("a free drive letter")
    }
    #[cfg(not(windows))]
    {
        std::path::PathBuf::from("/Volumes/__seedwell_unplugged__")
    }
}

#[test]
fn foreign_journal_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("dl");
    let (s, _) = staged_torrent(dir.path(), 90_000);
    let io = disk();
    let h = io.add_torrent(
        s.layout.clone(),
        TorrentConfig::seed(&root).with_default_staging(),
    );
    populate_staging(&h, &s);
    let j = root.join("foreign.journal");
    std::fs::write(&j, b"SWFJ\x01garbage-garbage-garbage").unwrap();
    let r = h.finalize(j, FinalizeOptions::default()).unwrap().wait();
    assert!(matches!(r, Err(StorageError::CorruptJournal)), "{r:?}");
}

/// Finishing a download across volumes (the copy path of finalize) keeps a staged file's extended
/// attributes, such as a Finder tag a watch-folder or an app put on it.
#[test]
#[cfg(unix)]
fn finalize_by_copy_keeps_extended_attributes() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("dl");
    std::fs::create_dir_all(&root).unwrap();
    let (s, _custom) = staged_torrent(dir.path(), 100_000);
    let io = disk();
    let h = io.add_torrent(s.layout.clone(), TorrentConfig::download(&root).with_default_staging());
    h.ensure_root().unwrap();
    populate_staging(&h, &s);
    let staged = h.file_path(0, Location::Staging).unwrap();
    let cpath = std::ffi::CString::new(staged.as_os_str().as_bytes()).unwrap();
    let (name, tag) = if cfg!(target_os = "macos") {
        ("com.apple.metadata:_kMDItemUserTags", &b"bplist00 tags"[..])
    } else {
        ("user.xdg.tags", &b"bplist00 tags"[..])
    };
    let cname = std::ffi::CString::new(name).unwrap();
    // SAFETY: NUL-terminated strings, readable value buffer.
    #[cfg(target_os = "macos")]
    let rc = unsafe { libc::setxattr(cpath.as_ptr(), cname.as_ptr(), tag.as_ptr().cast(), tag.len(), 0, 0) };
    // SAFETY: as above.
    #[cfg(not(target_os = "macos"))]
    let rc = unsafe { libc::setxattr(cpath.as_ptr(), cname.as_ptr(), tag.as_ptr().cast(), tag.len(), 0) };
    assert_eq!(rc, 0);

    let journal = root.join(".incomplete").join("t.journal");
    let opts = FinalizeOptions { force_copy: true, ..FinalizeOptions::default() };
    h.finalize(journal, opts).unwrap().wait().unwrap();
    let fin = final_path(&h, 0);
    let cfin = std::ffi::CString::new(fin.as_os_str().as_bytes()).unwrap();
    let mut buf = [0u8; 64];
    // SAFETY: NUL-terminated strings, writable buffer.
    #[cfg(target_os = "macos")]
    let n = unsafe { libc::getxattr(cfin.as_ptr(), cname.as_ptr(), buf.as_mut_ptr().cast(), buf.len(), 0, 0) };
    // SAFETY: as above.
    #[cfg(not(target_os = "macos"))]
    let n = unsafe { libc::getxattr(cfin.as_ptr(), cname.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    assert_eq!(&buf[..n.max(0) as usize], tag, "xattr after the finalize copy");
    assert_eq!(std::fs::read(&fin).unwrap(), s.file_bytes(0));
}

/// What a version from before the 2026-11-07 rename of the internal names left on disk: the
/// journal's magic and the partial copy's suffix.
const PRE_RENAME_JOURNAL_MAGIC: &[u8; 4] = b"TRSJ";
const PRE_RENAME_PART_SUFFIX: &str = ".trs-part";

/// Fails if a finalize cut off by a crash before the 2026-11-07 rename is not finished after the
/// update: its journal has the old magic (refused as foreign, the download stuck in `.incomplete`) or
/// its partial copy has the old suffix (left behind beside the finished file).
#[test]
fn finalize_cut_off_before_the_rename_resumes_after_the_update() {
    for k in 0u32..200 {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("dl");
        let (s, _) = staged_torrent(dir.path(), 2_621_440);
        let journal = root.join(".incomplete").join("t.journal");
        let cfg = || TorrentConfig::seed(&root).with_default_staging();
        let io = disk();
        let h = io.add_torrent(s.layout.clone(), cfg());
        populate_staging(&h, &s);
        let opts = FinalizeOptions { force_copy: true, fault: Some(Arc::new(move |step| step < k)), ..FinalizeOptions::default() };
        let r = h.finalize(journal.clone(), opts).unwrap().wait();
        assert!(matches!(r, Err(StorageError::Interrupted)), "no crash point left a partial copy: {r:?}");
        let parts: Vec<PathBuf> =
            walk(&root).into_iter().filter(|p| p.to_string_lossy().ends_with(".seedwell-part")).collect();
        if parts.is_empty() {
            continue;
        }
        drop(h);
        drop(io);
        let mut j = std::fs::read(&journal).unwrap();
        j[..4].copy_from_slice(PRE_RENAME_JOURNAL_MAGIC);
        std::fs::write(&journal, j).unwrap();
        for p in &parts {
            let old = PathBuf::from(p.to_string_lossy().replace(".seedwell-part", PRE_RENAME_PART_SUFFIX));
            std::fs::rename(p, old).unwrap();
        }

        let io2 = disk();
        let h2 = io2.add_torrent(s.layout.clone(), cfg());
        h2.finalize(journal.clone(), FinalizeOptions { force_copy: true, ..FinalizeOptions::default() })
            .unwrap()
            .wait()
            .unwrap_or_else(|e| panic!("a journal from before the rename was not resumed: {e}"));
        assert_finalized(&h2, &s, &root);
        let old: Vec<PathBuf> =
            walk(&root).into_iter().filter(|p| p.to_string_lossy().ends_with(PRE_RENAME_PART_SUFFIX)).collect();
        assert!(old.is_empty(), "partial copies from before the rename left behind: {old:?}");
        return;
    }
    panic!("no crash point left a partial copy");
}

/// The failure: a move that has to copy (another volume) and does not fit starts anyway, fills the disk, fails in the
/// middle with half a copy, and every retry does the same (the engine retries a full disk by itself). Fails when the
/// move copies anything before it knows the copies fit with the reserve left, or does not say the bytes it needs.
#[test]
fn a_move_that_cannot_fit_fails_before_it_copies_anything() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("dl");
    let (s, _) = staged_torrent(dir.path(), 200_000);
    let io = disk();
    let h = io.add_torrent(s.layout.clone(), TorrentConfig::seed(&root).with_default_staging());
    populate_staging(&h, &s);
    let journal = root.join(".incomplete").join("t.journal");
    let total: u64 = (0..s.layout.file_count()).map(|i| s.layout.file_len(i)).sum();
    let tight = FinalizeOptions { force_copy: true, reserve_bytes: 1_000, free_space: Some(total), ..FinalizeOptions::default() };
    match h.finalize(journal.clone(), tight).unwrap().wait() {
        Err(StorageError::InsufficientSpace { needed, available }) => {
            assert_eq!((needed, available), (total + 1_000, total));
        }
        r => panic!("{r:?}"),
    }
    for i in 0..s.layout.file_count() {
        if s.layout.file_len(i) > 0 {
            assert!(h.file_path(i as u32, Location::Staging).unwrap().exists(), "file {i} stays staged");
        }
        assert!(!final_path(&h, i).exists(), "nothing copied for file {i}");
    }
    assert!(walk(dir.path()).iter().all(|p| !p.to_string_lossy().ends_with(".seedwell-part")));
    assert_eq!(h.location(), Location::Staging);
    // Room again: the same move goes through.
    let roomy = FinalizeOptions { force_copy: true, reserve_bytes: 1_000, free_space: Some(total + 1_000), ..FinalizeOptions::default() };
    h.finalize(journal, roomy).unwrap().wait().unwrap();
    assert_finalized(&h, &s, &root);
}

/// The failure: a torrent whose move was cut off (its drive went away, the disk filled, a folder refused) keeps serving
/// from the incomplete folder while it waits, but the files the move already placed are gone from there: every request
/// for them fails as missing data, which stops the torrent as "Missing data" although nothing is missing. Also fails
/// when that holds only while seeding (a torrent with skipped files stays in download mode), or only for the handle
/// that ran the move (the next start must find them through the move's journal).
#[test]
fn a_torrent_reads_the_files_its_cut_off_move_placed_in_either_mode() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("dl");
    let (s, _) = staged_torrent(dir.path(), 90_000);
    let journal = root.join(".incomplete").join("t.journal");
    let io = disk();
    let h = io.add_torrent(s.layout.clone(), TorrentConfig::download(&root).with_default_staging());
    populate_staging(&h, &s);
    // The move places the first file, then stops (the next call after the one that records it).
    let fin = final_path(&h, 0);
    let (f2, after) = (fin.clone(), Arc::new(AtomicU32::new(0)));
    let opts = FinalizeOptions {
        fault: Some(Arc::new(move |_| !(f2.exists() && after.fetch_add(1, Ordering::Relaxed) >= 1))),
        ..FinalizeOptions::default()
    };
    assert!(matches!(h.finalize(journal.clone(), opts).unwrap().wait(), Err(StorageError::Interrupted)));
    assert!(fin.exists() && !h.file_path(0, Location::Staging).unwrap().exists(), "the first file moved");
    assert!(h.file_path(1, Location::Staging).unwrap().exists(), "the second did not");
    assert_eq!((h.location(), h.mode()), (Location::Staging, Mode::Download));
    let n = (s.layout.piece_size(0) as usize).min(16_384);
    let read = |h: &TorrentHandle| h.read_block(0, 0, n, Vec::new()).unwrap().wait();
    assert_eq!(&read(&h).unwrap()[..], &s.stream[..n]);

    // The next start finds it through the journal.
    let h2 = io.add_torrent(s.layout.clone(), TorrentConfig::download(&root).with_default_staging());
    let look = h2.look_staged(journal.clone(), None).unwrap().wait().unwrap();
    assert_eq!(&look.files[..2], &[StagedFile::Placed, StagedFile::Staged]);
    assert_eq!(&read(&h2).unwrap()[..], &s.stream[..n]);
    // A file that is in neither place is still missing data.
    std::fs::remove_file(&fin).unwrap();
    let h3 = io.add_torrent(s.layout.clone(), TorrentConfig::download(&root).with_default_staging());
    assert!(matches!(read(&h3), Err(StorageError::MissingData { file: 0 })));
}

/// The failure (review): a partial move's journal left from a run for other final paths (the torrent's files renamed
/// since) was trusted as this layout's: its header's digest was taken as it came, so a file of the same index the old
/// move had placed counted as placed at the new final path, and someone else's file there was served as the torrent's
/// without a recheck. A journal says only where the layout it was written for put its files.
#[test]
fn a_partial_move_journal_left_for_other_final_paths_is_not_trusted() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("dl");
    let (s, custom) = staged_torrent(dir.path(), 90_000);
    let (journal, partial) = (root.join(".incomplete").join("t.journal"), root.join(".incomplete").join("t.p.journal"));
    let io = disk();
    let h = io.add_torrent(s.layout.clone(), TorrentConfig::download(&root).with_default_staging());
    populate_staging(&h, &s);
    // The partial move places the first file, then stops.
    let fin = final_path(&h, 0);
    let (f2, after) = (fin.clone(), Arc::new(AtomicU32::new(0)));
    let opts = FinalizeOptions {
        fault: Some(Arc::new(move |_| !(f2.exists() && after.fetch_add(1, Ordering::Relaxed) >= 1))),
        ..FinalizeOptions::default()
    };
    assert!(matches!(h.finalize(partial.clone(), opts).unwrap().wait(), Err(StorageError::Interrupted)));
    assert!(fin.exists(), "the first file moved");
    // The same torrent with its first file renamed: someone else's file of that length is at the new final place.
    let renamed = vec![
        (FilePath::Relative(vec!["Show".into(), "a2.bin".into()]), 70_000, false),
        (FilePath::Relative(vec!["Show".into(), "sub".into(), "b.bin".into()]), 90_000, false),
        (FilePath::Absolute(custom.join("Movie (2020).mkv")), 40_000, false),
        (FilePath::Relative(vec!["Show".into(), "empty.txt".into()]), 0, false),
    ];
    let s2 = synth_with_paths(32_768, renamed, 31);
    let h2 = io.add_torrent(s2.layout.clone(), TorrentConfig::download(&root).with_default_staging());
    let fin2 = final_path(&h2, 0);
    std::fs::write(&fin2, vec![7u8; 70_000]).unwrap();
    let look = h2.look_staged(journal.clone(), Some(partial.clone())).unwrap().wait().unwrap();
    assert_eq!(look.files[0], StagedFile::Unsure, "the other layout's journal does not vouch for {fin2:?}");
    // The layout it was written for still trusts it.
    let look = h.look_staged(journal, Some(partial)).unwrap().wait().unwrap();
    assert_eq!(look.files[0], StagedFile::Placed);
}

/// The failure (review): a partial move's journal written by an earlier build carries the layout's full digest, which a
/// start cannot check (it knows only the placement digest of a partial move): the files it placed are rechecked. The
/// move went on appending under that old header, so after an upgrade every start and every retry (a drive away, a
/// full disk) rechecked them again until the move ended. The move's next run writes the journal under the placement
/// digest: from then on a start trusts what it placed.
#[test]
fn a_partial_move_journal_of_an_earlier_build_is_trusted_once_the_move_runs_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("dl");
    let (s, _) = staged_torrent(dir.path(), 90_000);
    let (journal, partial) = (root.join(".incomplete").join("t.journal"), root.join(".incomplete").join("t.p.journal"));
    let io = disk();
    let h = io.add_torrent(s.layout.clone(), TorrentConfig::download(&root).with_default_staging());
    populate_staging(&h, &s);
    // The partial move places the first file, then stops.
    let fin = final_path(&h, 0);
    let (f2, after) = (fin.clone(), Arc::new(AtomicU32::new(0)));
    let opts = FinalizeOptions {
        fault: Some(Arc::new(move |_| !(f2.exists() && after.fetch_add(1, Ordering::Relaxed) >= 1))),
        ..FinalizeOptions::default()
    };
    assert!(matches!(h.finalize(partial.clone(), opts).unwrap().wait(), Err(StorageError::Interrupted)));
    assert!(fin.exists(), "the first file moved");
    // As an earlier build wrote it: the layout's full digest in its header.
    let mut b = std::fs::read(&partial).unwrap();
    b[9..17].copy_from_slice(&s.layout.digest().to_le_bytes());
    std::fs::write(&partial, &b).unwrap();
    let look = h.look_staged(journal.clone(), Some(partial.clone())).unwrap().wait().unwrap();
    assert_eq!(look.files[0], StagedFile::Unsure, "an earlier build's partial journal is not trusted by itself");
    // The move runs again and stops at once (the drive went away again, the disk is full).
    let opts = FinalizeOptions { fault: Some(Arc::new(|_| false)), ..FinalizeOptions::default() };
    let _ = h.finalize(partial.clone(), opts).unwrap().wait();
    // The next start trusts what it placed: no recheck.
    let look = h.look_staged(journal, Some(partial)).unwrap().wait().unwrap();
    assert_eq!(look.files[0], StagedFile::Placed);
    assert!(!look.adopting[0]);
}

/// The failure: a finished download whose move did not finish is started again without a rehash although one of its
/// files is not what it was: a staged file cut short (every retry trusts it again, its reads fail, the torrent waits as
/// "Missing data" for good), or a staged file gone while a file of the same name, someone else's, sits at the final
/// place (counted as moved: its bytes are served as this torrent's and the move adopts it). Only a file at its full
/// length is trusted, at the final place only when the move's journal says the move put it there; a file only found
/// there is to be rechecked there before it is kept.
#[test]
fn look_staged_trusts_only_full_files_the_move_accounts_for() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("dl");
    let (s, _) = staged_torrent(dir.path(), 90_000);
    let journal = root.join(".incomplete").join("t.journal");
    let io = disk();
    let h = io.add_torrent(s.layout.clone(), TorrentConfig::seed(&root).with_default_staging());
    populate_staging(&h, &s);
    // File 0: gone from the incomplete folder; someone else's file of the same length at its final place.
    std::fs::remove_file(h.file_path(0, Location::Staging).unwrap()).unwrap();
    let fin = final_path(&h, 0);
    std::fs::create_dir_all(fin.parent().unwrap()).unwrap();
    std::fs::write(&fin, vec![7u8; s.layout.file_len(0) as usize]).unwrap();
    // File 1: cut short in the incomplete folder.
    let st1 = h.file_path(1, Location::Staging).unwrap();
    std::fs::OpenOptions::new().write(true).open(&st1).unwrap().set_len(1_000).unwrap();
    let look = h.look_staged(journal, None).unwrap().wait().unwrap();
    assert_eq!(look.files, vec![StagedFile::Unsure, StagedFile::Unsure, StagedFile::Staged, StagedFile::Staged]);
    assert_eq!(look.adopting, vec![true, false, false, false]);
    // Until a recheck says otherwise, file 0 is looked at where it is; file 1 where it was cut short.
    assert_eq!(h.placed(), vec![true, false, false, false]);
    // Both gone: missing.
    std::fs::remove_file(&fin).unwrap();
    std::fs::remove_file(&st1).unwrap();
    let journal = root.join(".incomplete").join("t.journal");
    let look = h.look_staged(journal, None).unwrap().wait().unwrap();
    assert_eq!(&look.files[..2], &[StagedFile::Missing, StagedFile::Missing]);
}

/// The failure: a copy to another volume cut off near its end (the disk unplugged at 49 of 50 GB) leaves its partial
/// copy on the destination, and the retry's check of the room counts that space as taken: with 60 GB free before, the
/// disk shows 11 GB, and every retry waits for room for good, although the partial copy is the move's own and goes
/// before the copy starts again. Also fails when a move that does not fit even so keeps the partial copy on the
/// user's disk while it waits.
#[test]
fn a_copy_cut_off_earlier_does_not_hold_the_room_its_retry_needs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("dl");
    let big = 200_000u64;
    let (s, _) = staged_torrent(dir.path(), big);
    let io = disk();
    let h = io.add_torrent(s.layout.clone(), TorrentConfig::seed(&root).with_default_staging());
    populate_staging(&h, &s);
    let journal = root.join(".incomplete").join("t.journal");
    let total: u64 = (0..s.layout.file_count()).map(|i| s.layout.file_len(i)).sum();
    let mut part = final_path(&h, 1).into_os_string();
    part.push(".seedwell-part");
    let part = PathBuf::from(part);
    let leave_part = || {
        std::fs::create_dir_all(part.parent().unwrap()).unwrap();
        std::fs::write(&part, vec![1u8; big as usize - 1]).unwrap();
    };
    let opts = |free| FinalizeOptions { force_copy: true, reserve_bytes: 1_000, free_space: Some(free), ..FinalizeOptions::default() };
    // Too little room even counting the partial copy: it goes at once, and nothing is copied.
    leave_part();
    match h.finalize(journal.clone(), opts(total - big)).unwrap().wait() {
        Err(StorageError::InsufficientSpace { needed, available }) => assert_eq!((needed, available), (total + 1_000, total - 1)),
        r => panic!("{r:?}"),
    }
    assert!(!part.exists(), "the partial copy does not hold the user's space while the move waits");
    // Enough room once the partial copy goes: the move goes through.
    leave_part();
    h.finalize(journal, opts(total + 1_000 - (big - 1))).unwrap().wait().unwrap();
    assert_finalized(&h, &s, &root);
}

/// The failure: moving a finished file out of `incomplete/` while an active video stream reads it
/// via `read_block` either hits `NotFound` during a same-volume rename (between rename and
/// `mark_placed`), hits a sharing violation on Windows, or unlinks the staging file before reads
/// flip to the final copy on a cross-volume copy. Both same-volume and cross-volume (`force_copy`)
/// moves must let continuous concurrent `read_block` readers stream byte-for-byte with zero errors
/// while leaving sibling incomplete files untouched in staging.
#[test]
fn move_file_to_final_streams_without_break_same_volume_and_cross_volume() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    for force_copy in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("dl");
        let (s, _) = staged_torrent(dir.path(), 256 * 1024);
        let io = disk();
        let h = io.add_torrent(s.layout.clone(), TorrentConfig::download(&root).with_default_staging());
        populate_staging(&h, &s);

        let f0_start = s.layout.file_start(0);
        let f0_len = s.layout.file_len(0);
        let piece_len = u64::from(s.layout.piece_length());
        let expected = s.stream[f0_start as usize..(f0_start + f0_len) as usize].to_vec();

        let stop = Arc::new(AtomicBool::new(false));
        let reads = Arc::new(AtomicUsize::new(0));
        let reader_h = h.clone();
        let reader_stop = stop.clone();
        let reader_reads = reads.clone();
        let expected_clone = expected.clone();
        let reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            while !reader_stop.load(Ordering::Relaxed) || reader_reads.load(Ordering::Relaxed) < 4 {
                let mut off = 0u64;
                while off < f0_len {
                    let abs = f0_start + off;
                    let piece = (abs / piece_len) as u32;
                    let begin = (abs % piece_len) as u32;
                    let n = ((f0_len - off).min(piece_len - u64::from(begin)).min(16 * 1024)) as usize;
                    buf = reader_h
                        .read_block(piece, begin, n, buf)
                        .expect("read_block submit")
                        .wait()
                        .unwrap_or_else(|e| panic!("concurrent read failed (force_copy={force_copy}): {e:?}"));
                    assert_eq!(
                        &buf[..],
                        &expected_clone[off as usize..off as usize + n],
                        "corrupt bytes during move (force_copy={force_copy})"
                    );
                    off += n as u64;
                }
                reader_reads.fetch_add(1, Ordering::Relaxed);
            }
        });

        // Let the reader stream at least one full pass before triggering the move mid-stream.
        while reads.load(Ordering::Relaxed) < 1 {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let journal = root.join(".incomplete").join("t.p.journal");
        let opts = FinalizeOptions { force_copy, ..FinalizeOptions::default() };
        assert!(h.move_file_to_final(0, journal, opts).unwrap().wait().unwrap());
        // Let the reader complete more passes after the move so it definitely reads from Final.
        let after = reads.load(Ordering::Relaxed) + 2;
        while reads.load(Ordering::Relaxed) < after {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        stop.store(true, Ordering::Relaxed);
        reader.join().unwrap();

        assert!(h.is_placed(0), "file 0 must be placed at Final");
        assert!(!h.is_placed(1), "sibling file 1 must remain in Staging");
        assert!(final_path(&h, 0).is_file(), "file 0 exists at Final");
        assert!(!h.file_path(0, Location::Staging).unwrap().exists(), "file 0 left Staging");
        assert!(h.file_path(1, Location::Staging).unwrap().is_file(), "file 1 still in Staging");
        assert!(!final_path(&h, 1).exists(), "file 1 never appears in Final");
    }
}
