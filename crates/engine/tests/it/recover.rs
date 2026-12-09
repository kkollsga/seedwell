//! Faults that clear by themselves, stalled downloads, the verification gate and the bulk
//! pause / resume (docs/qbittorrent-parity.md #2 to #5). "Minutes" are shortened with
//! `EngineConfig::retry_minute`; the arithmetic of the schedules is unit-tested in
//! `session/recover.rs` and `queue.rs`.
use crate::common;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use common::*;
use seedwell_engine::*;

async fn seeded(t: &TestTorrent, cfg: impl FnOnce(&mut EngineConfig)) -> Node {
    let seeder = node(cfg).await;
    t.write_to(seeder.dir.path());
    seeder.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&seeder, &t.id, 30).await;
    seeder
}

/// Root writes to read-only files anyway (a Windows administrator does not: the read-only
/// attribute holds for everyone).
fn running_as_root() -> bool {
    #[cfg(unix)]
    // SAFETY: geteuid has no preconditions.
    return unsafe { libc::geteuid() == 0 };
    #[cfg(windows)]
    false
}

/// Unix permission bits; on Windows only "read-only" (no write bit for the owner) counts.
fn chmod(p: &Path, mode: u32) {
    #[cfg(unix)]
    let perm = std::fs::Permissions::from_mode(mode);
    #[cfg(windows)]
    let perm = {
        let mut perm = std::fs::metadata(p).unwrap().permissions();
        perm.set_readonly(mode & 0o200 == 0);
        perm
    };
    std::fs::set_permissions(p, perm).unwrap();
}

/// Create the folders and empty files of `t` below `dir`, read-only: every write is refused.
fn lock_files(t: &TestTorrent, dir: &Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    for i in 0..t.files.len() {
        let p = t.file_path(dir, i);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, b"").unwrap();
        if !t.files[i].1.is_empty() {
            chmod(&p, 0o444);
            files.push(p);
        }
    }
    files
}

// ---- #2 disk errors --------------------------------------------------------------------------

/// A write that is refused does not fail the torrent for good: it stops asking for blocks, keeps
/// its actor (and what it has), says why on the row, does not hold a queue slot, and tries again
/// by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_write_waits_and_retries_by_itself() {
    if running_as_root() {
        return;
    }
    let t = standard_torrent(2_000_000, None, false, 901);
    let other = standard_named("other", 600_000, None, false, 902);
    let seeder = seeded(&t, |_| {}).await;
    other.write_to(seeder.dir.path());
    seeder.h.add_torrent_file(other.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&seeder, &other.id, 30).await;

    // One "minute" is 250 ms: the first retry comes after 10 of them.
    let leech = node(|c| {
        c.retry_minute = Duration::from_millis(250);
        c.max_active_downloads = 1;
    })
    .await;
    let locked = lock_files(&t, leech.dir.path());
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    // The second torrent would be queued behind the first (limit 1) ...
    leech.h.add_torrent_file(other.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();

    let row = wait_for("the refusal shows on the row", 20, || async {
        let r = leech.row(&t.id).await?;
        // Other notes come first (a moment of "Waiting to verify" when both slots are busy).
        r.hold_note.as_deref().is_some_and(|n| n.starts_with("Not allowed to write")).then_some(r)
    })
    .await;
    let note = row.hold_note.clone().unwrap();
    assert!(note.starts_with("Not allowed to write — retrying in "), "{note}");
    assert_eq!(row.state, TorrentState::Downloading, "not Error: it is still a live torrent");
    assert_eq!(row.waiting_note().unwrap().text, note, "one text for every front end");
    let spawned = leech.h.diagnostics().actors_spawned;
    // ... but a torrent whose disk refuses writes does not hold the slot: the other one finishes.
    wait_done(&leech, &other.id, 30).await;
    other.verify(leech.dir.path(), &[]);
    assert_eq!(leech.state(&t.id).await, Some(TorrentState::Downloading));

    // The user fixes the permissions; the next retry restarts the actor, which redials the peers it
    // had, and the download completes.
    for p in &locked {
        chmod(p, 0o644);
    }
    wait_done(&leech, &t.id, 60).await;
    t.verify(leech.dir.path(), &[]);
    assert!(leech.h.diagnostics().actors_spawned > spawned, "the retry restarted the actor");
}

/// A download in upload mode after a refused write holds no room: it downloads nothing until its retry (which checks
/// the room again), so a download that fits only without it starts. Fails when the refused one keeps its share of
/// the free space and the other waits behind it until the retry, minutes later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_write_holds_no_room_for_other_downloads() {
    if running_as_root() {
        return;
    }
    let t = standard_torrent(0, None, false, 911);
    let other = standard_named("other", 0, None, false, 912);
    let seeder = seeded(&t, |_| {}).await;
    other.write_to(seeder.dir.path());
    seeder.h.add_torrent_file(other.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&seeder, &other.id, 30).await;
    // Room for one of the two; no retry within the test.
    let leech = node(|c| {
        c.retry_minute = Duration::from_secs(3600);
        c.space_check = Duration::from_millis(100);
        c.smart_add.free_space_override = Some(space::RESERVE + 3_000_000);
    })
    .await;
    lock_files(&t, leech.dir.path());
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_for("the refusal", 20, || async {
        leech.row(&t.id).await?.hold_note.as_deref().is_some_and(|n| n.starts_with("Not allowed to write")).then_some(())
    })
    .await;
    leech.h.add_torrent_file(other.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_done(&leech, &other.id, 30).await;
}

/// Not enough room is a wait, not a dead end and not an error: the torrent waits queued with the reason (the space
/// rule, `session/space.rs`) and starts by itself when room appears, without a resume. Fails when a download that does
/// not fit ends in Error, or needs the user to start it again. (The free space is the engine's test override.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn not_enough_space_waits_and_starts_when_room_appears() {
    let t = standard_torrent(1_000_000, None, false, 903);
    let seeder = seeded(&t, |_| {}).await;
    let leech = node(|c| {
        c.space_check = Duration::from_millis(100);
        c.smart_add.free_space_override = Some(space::RESERVE + 100_000);
    })
    .await;
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    let r = wait_for("a wait for room", 20, || async {
        let r = leech.row(&t.id).await?;
        (r.state == TorrentState::Queued && r.hold_note.is_some()).then_some(r)
    })
    .await;
    assert!(r.hold_note.as_deref().unwrap_or("").starts_with("Not enough space"), "{:?}", r.hold_note);
    assert!(r.error.is_none(), "not an error: {:?}", r.error);
    leech.h.update_config(|c| c.smart_add.free_space_override = Some(space::RESERVE + 100_000_000));
    wait_for("it started by itself", 20, || async { (leech.state(&t.id).await? == TorrentState::Downloading).then_some(()) }).await;
    leech.h.add_peers(t.id, vec![seeder.addr()]);
    wait_done(&leech, &t.id, 60).await;
    t.verify(leech.dir.path(), &[]);
}

/// An unplugged drive: torrents on it say "Drive not connected" the moment the app reports the
/// unmount, finished ones included (they have no actor to find out), and come back on the mount
/// without a recheck.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unplugged_drive_is_noticed_in_bulk_and_comes_back_without_rechecks() {
    const N: u64 = 60;
    let vol = tempfile::tempdir().unwrap();
    let mnt = vol.path().join("Disk");
    let off = vol.path().join("Disk.off");
    let save = mnt.join("dl");
    std::fs::create_dir_all(&save).unwrap();
    let n = node({
        let save = save.clone();
        move |c| {
            c.default_save_dir = save;
            // The periodic retry must not be what makes this work.
            c.retry_minute = Duration::from_secs(3600);
        }
    })
    .await;
    let mut ids = Vec::new();
    for i in 0..N {
        let t = make_torrent(&TorrentSpec { name: &format!("tiny{i}"), piece_len: 16384, files: &[("f.bin", 20_000)], private: false, announce: None, seed: 1000 + i });
        t.write_to(&save);
        n.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
        ids.push(t.id);
    }
    for id in &ids {
        wait_done(&n, id, 30).await;
    }
    let before = n.h.diagnostics();

    // Unplug.
    std::fs::rename(&mnt, &off).unwrap();
    let t0 = Instant::now();
    n.h.volumes_changed();
    wait_for("all marked", 10, || async {
        let rows = n.h.snapshot().await.ok()?.rows;
        rows.iter().all(|r| r.state == TorrentState::MissingData && r.error.as_deref() == Some("Drive not connected")).then_some(())
    })
    .await;
    eprintln!("{N} torrents flipped in {:?}", t0.elapsed());
    assert!(t0.elapsed() < Duration::from_secs(3));
    assert!(n.h.diagnostics().replans - before.replans <= 3, "one plan for the whole batch");

    // Plug it back in.
    std::fs::rename(&off, &mnt).unwrap();
    n.h.volumes_changed();
    wait_for("all back", 10, || async {
        let rows = n.h.snapshot().await.ok()?.rows;
        rows.iter().all(|r| matches!(r.state, TorrentState::LowPower | TorrentState::Seeding)).then_some(())
    })
    .await;
    let after = n.h.diagnostics();
    assert_eq!(after.rechecks, before.rechecks, "no recheck storm after a reconnect");
    assert_eq!(after.actors_spawned, before.actors_spawned, "finished torrents need no actor to come back");
}

/// Missing data is retried on the 1, 5, 15, 60 minute schedule (here one minute is 100 ms) and
/// the retry keeps failing quietly while the drive is away. Unix only: the drive's going away is
/// a rename of its folder while files in it are open, which Windows refuses.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_data_backs_off_instead_of_a_flat_minute() {
    let vol = tempfile::tempdir().unwrap();
    let mnt = vol.path().join("Disk");
    let off = vol.path().join("Disk.off");
    let save = mnt.join("dl");
    std::fs::create_dir_all(&save).unwrap();
    let t = standard_torrent(8_000_000, None, false, 904);
    let seeder = seeded(&t, |c| c.up_limit = Some(1_500_000)).await;
    let leech = node({
        let save = save.clone();
        move |c| {
            c.default_save_dir = save;
            c.retry_minute = Duration::from_millis(100);
        }
    })
    .await;
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_for("some data", 30, || async { (leech.row(&t.id).await?.done_bytes > 1_000_000).then_some(()) }).await;
    // (Open file handles survive the rename: the app's unmount notification is what tells the engine.)
    std::fs::rename(&mnt, &off).unwrap();
    // The storage layer refuses to re-create a missing volume only below /Volumes; a plain file
    // where the folder was (ENOTDIR) is the same "not there" for this test.
    std::fs::write(&mnt, b"").unwrap();
    leech.h.volumes_changed();
    wait_for("missing data", 20, || async { (leech.state(&t.id).await? == TorrentState::MissingData).then_some(()) }).await;

    // Count the attempts (each one starts an actor) for a few seconds.
    let mut stamps = Vec::new();
    let mut last = leech.h.diagnostics().actors_spawned;
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(9) && stamps.len() < 4 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let now = leech.h.diagnostics().actors_spawned;
        if now > last {
            stamps.push(began.elapsed());
            last = now;
        }
    }
    eprintln!("attempts at {stamps:?}; row {:?}", leech.row(&t.id).await.map(|r| (r.state, r.error, r.next_retry_ms)));
    assert!(stamps.len() >= 3, "retries happened: {stamps:?}");
    let gaps: Vec<f64> = stamps.windows(2).map(|w| (w[1] - w[0]).as_secs_f64()).collect();
    // Steps 5, 15, 60 "minutes" = 0.5 s, 1.5 s, 6 s (the first gap may include the 1-minute step).
    assert!(gaps[0] >= 0.35, "second wait is about 5 minutes: {gaps:?}");
    if gaps.len() > 1 {
        assert!(gaps[1] >= 1.2 && gaps[1] > gaps[0] * 1.8, "third wait is about 15 minutes: {gaps:?}");
    }

    // Back again: the mount notification resumes it at once, no waiting for the 60 minute step.
    // A retry that runs between the two steps finds the place free (outside /Volumes the storage layer may create the
    // save folder again): what it made there is empty and goes, and the data comes back (it was racy: "Directory not
    // empty" on the rename).
    std::fs::remove_file(&mnt).unwrap();
    let mut tries = 0;
    while let Err(e) = std::fs::rename(&off, &mnt) {
        tries += 1;
        assert!(tries < 50, "the volume could not come back: {e}");
        std::fs::remove_dir_all(&mnt).unwrap();
    }
    leech.h.volumes_changed();
    leech.h.add_peers(t.id, vec![seeder.addr()]);
    wait_done(&leech, &t.id, 60).await;
    t.verify(&save, &[]);
}

/// The failure: the finished folder's volume is gone when the download completes (an unplugged disk; on Windows a
/// mapped network drive that is disconnected, which storage reports as the same missing root) and the move of the
/// finished files out of the incomplete folder ends the torrent in Error for good, instead of waiting for the drive
/// as "Missing data" and moving the files once it is back. Also fails when, back again, the finished torrent goes
/// Cold with its files still in the incomplete folder (no actor, so no move until a peer shows up), or when its start
/// looks for the data only at the final place and downloads it all again. A plain file where the folder was stands
/// in for the drive (outside `/Volumes` storage would make a missing folder again; a file is the same "not there").
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_folder_gone_at_the_move_waits_for_it_and_moves_when_back() {
    let vol = tempfile::tempdir().unwrap();
    let (save, inc) = (vol.path().join("Disk").join("dl"), vol.path().join("inc"));
    let t = standard_torrent(1_000_000, None, false, 905);
    let seeder = seeded(&t, |_| {}).await;
    let leech = node({
        let (save, inc) = (save.clone(), inc.clone());
        move |c| {
            c.default_save_dir = save;
            c.incomplete_dir = Some(inc);
            c.use_staging = true;
            c.retry_minute = Duration::from_secs(3600);
        }
    })
    .await;
    // No peers yet: the download starts (it makes its folders) but cannot finish.
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_for("the staging folder", 20, || async { (inc.join(seedwell_engine::util::stage_dir_name(&t.id)).is_dir() && save.is_dir()).then_some(()) }).await;
    std::fs::remove_dir_all(&save).unwrap();
    std::fs::write(&save, b"").unwrap();

    leech.h.add_peers(t.id, vec![seeder.addr()]);
    let row = wait_for("the move to fail", 30, || async {
        leech.row(&t.id).await.filter(|r| matches!(r.state, TorrentState::MissingData | TorrentState::Error))
    })
    .await;
    assert_eq!(row.state, TorrentState::MissingData, "waits for the drive, not an error: {:?}", row.error);
    assert!(inc.join(seedwell_engine::util::stage_dir_name(&t.id)).is_dir(), "the files stay where they are");

    // The drive is back: the mount notification resumes it and the files move.
    std::fs::remove_file(&save).unwrap();
    std::fs::create_dir_all(&save).unwrap();
    leech.h.volumes_changed();
    // Nobody needs to connect for the move: the finished torrent starts by itself, finds its data in the incomplete
    // folder (it has no fingerprints before the move) and moves it.
    let staging = inc.join(seedwell_engine::util::stage_dir_name(&t.id));
    wait_for("the files moved", 30, || async { (!staging.exists()).then_some(()) }).await;
    wait_done(&leech, &t.id, 30).await;
    t.verify(&save, &[]);
}

/// The failure (review): the move of a finished download to a drive that is away counted the room of the nearest folder
/// that exists, another volume's (on a Mac the boot disk, for `/Volumes/<drive>/...`): with that one full, the torrent
/// waited for room ("Disk full") instead of for the drive, and the drive's return did not resume it (a wait for room
/// looks at room, at its own slow pace). Here the destination is away (a plain file where its folder was) and the room
/// "full" by override; the move copies (as between volumes). It waits for the drive; back, with room, the mount
/// notification moves the files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_to_a_drive_that_is_away_waits_for_the_drive_not_for_room() {
    let vol = tempfile::tempdir().unwrap();
    let (save, inc) = (vol.path().join("Disk").join("dl"), vol.path().join("inc"));
    let t = standard_torrent(1_000_000, None, false, 922);
    let seeder = seeded(&t, |c| c.up_limit = Some(400_000)).await;
    let leech = node({
        let (save, inc) = (save.clone(), inc.clone());
        move |c| {
            c.default_save_dir = save;
            c.incomplete_dir = Some(inc);
            c.use_staging = true;
            c.force_copy_moves = true;
            c.retry_minute = Duration::from_secs(3600);
            c.space_check = Duration::from_secs(3600);
            c.smart_add.free_space_override = Some(space::RESERVE + 1_000_000_000);
        }
    })
    .await;
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_for("some data", 30, || async { (save.is_dir() && leech.row(&t.id).await?.done_bytes > 100_000).then_some(()) }).await;
    // While it downloads, the drive goes away and the disk the move would otherwise count fills up.
    std::fs::remove_dir_all(&save).unwrap();
    std::fs::write(&save, b"").unwrap();
    leech.h.update_config(|c| c.smart_add.free_space_override = Some(space::RESERVE + 1_000));
    let row = wait_for("the move to wait", 30, || async {
        let r = leech.row(&t.id).await?;
        let room = r.hold_note.as_deref().is_some_and(|n| n.starts_with("Disk full"));
        (room || matches!(r.state, TorrentState::MissingData | TorrentState::Error)).then_some(r)
    })
    .await;
    assert_eq!(row.state, TorrentState::MissingData, "waits for the drive, not for room: {:?} {:?}", row.hold_note, row.error);
    // The row says which folder (and a way out): the user can tell which drive to connect, or make the folder again.
    let err = row.error.unwrap_or_default();
    assert!(err.contains(&save.display().to_string()), "the row names the save folder: {err}");

    // The drive is back, with room: the mount notification moves the files.
    std::fs::remove_file(&save).unwrap();
    std::fs::create_dir_all(&save).unwrap();
    leech.h.update_config(|c| c.smart_add.free_space_override = Some(space::RESERVE + 1_000_000_000));
    leech.h.volumes_changed();
    let staging = inc.join(seedwell_engine::util::stage_dir_name(&t.id));
    wait_for("the files moved", 30, || async { (!staging.exists()).then_some(()) }).await;
    wait_done(&leech, &t.id, 30).await;
    t.verify(&save, &[]);
}

// ---- a network drive that cannot be reached ------------------------------------------------------

/// A drive that can be disconnected like a Windows network drive whose NAS is off: while disconnected, its folder
/// `<vol>/Z` is a symbolic link to itself, so every path below it fails with `ELOOP`, which this test process counts
/// as an unreachable volume (`TreatAsUnreachable`). Like the real thing it answers with an error that is not
/// "not found", and nothing can be created there. Unix only (symbolic links need privileges on Windows); the Windows
/// codes themselves are unit-tested in `seedwell-platform` and `seedwell-storage`.
#[cfg(unix)]
struct NetDrive {
    root: std::path::PathBuf,
    off: std::path::PathBuf,
    _stand_in: seedwell_platform::fs::TreatAsUnreachable,
}

#[cfg(unix)]
impl NetDrive {
    fn new(vol: &Path) -> Self {
        let d = NetDrive { root: vol.join("Z"), off: vol.join("Z.off"), _stand_in: seedwell_platform::fs::TreatAsUnreachable::new(libc::ELOOP) };
        std::fs::create_dir_all(&d.root).unwrap();
        d
    }

    fn disconnect(&self) {
        std::fs::rename(&self.root, &self.off).unwrap();
        std::os::unix::fs::symlink("Z", &self.root).unwrap();
    }

    fn reconnect(&self) {
        std::fs::remove_file(&self.root).unwrap();
        std::fs::rename(&self.off, &self.root).unwrap();
    }
}

/// Watches `id` for `secs` and fails when it leaves `MissingData` (an Error for good, or back to work while the drive
/// is still away).
#[cfg(unix)]
async fn stays_missing(n: &Node, id: &TorrentId, secs: f64) {
    let end = Instant::now() + Duration::from_secs_f64(secs);
    while Instant::now() < end {
        let r = n.row(id).await.unwrap();
        assert_eq!(r.state, TorrentState::MissingData, "still waiting for the drive: {:?}", r.error);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The failure: a download on a network drive that is disconnected waits as "Missing data" only until its first
/// retry: the retry's start-up finds the drive still away, its storage error is taken for a hard error (its words do
/// not name the kind) and the torrent stops in Error for good. Also fails when the mount check counts the
/// disconnected drive as present (it answers with an error that is not "not found") and never marks the torrent.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_on_a_disconnected_network_drive_waits_through_its_retries() {
    let vol = tempfile::tempdir().unwrap();
    let z = NetDrive::new(vol.path());
    let save = z.root.join("dl");
    std::fs::create_dir_all(&save).unwrap();
    let t = standard_torrent(8_000_000, None, false, 906);
    let seeder = seeded(&t, |c| c.up_limit = Some(1_500_000)).await;
    let leech = node({
        let save = save.clone();
        move |c| {
            c.default_save_dir = save;
            c.retry_minute = Duration::from_millis(100);
        }
    })
    .await;
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_for("some data", 30, || async { (leech.row(&t.id).await?.done_bytes > 1_000_000).then_some(()) }).await;
    z.disconnect();
    leech.h.volumes_changed();
    wait_for("missing data", 20, || async { (leech.state(&t.id).await? == TorrentState::MissingData).then_some(()) }).await;
    // Retries at 1, 5 and 15 "minutes" (0.1, 0.5, 1.5 s) all find the drive away: each is a wait again (an
    // unfinished torrent starts to find out, so the row shows that start for a moment), never an error. Watched until
    // three retries have started the torrent, however late they run.
    let (spawned, end) = (leech.h.diagnostics().actors_spawned, Instant::now() + Duration::from_secs(30));
    while leech.h.diagnostics().actors_spawned < spawned + 3 {
        assert!(Instant::now() < end, "three retries did not run in 30 s");
        let r = leech.row(&t.id).await.unwrap();
        assert_ne!(r.state, TorrentState::Error, "a retry while the drive is away is a wait: {:?}", r.error);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    wait_for("missing data again", 10, || async { (leech.state(&t.id).await? == TorrentState::MissingData).then_some(()) }).await;

    z.reconnect();
    leech.h.volumes_changed();
    leech.h.add_peers(t.id, vec![seeder.addr()]);
    wait_done(&leech, &t.id, 60).await;
    t.verify(&save, &[]);
}

/// The failure: a finished torrent on a network drive that is disconnected keeps seeding as if nothing happened (the
/// mount check counts the drive as present), or, once marked, its retries put it back to seeding while the drive is
/// still away, so its row flips between "Missing data" and seeding and every retry starts it again.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_torrent_on_a_disconnected_network_drive_waits_without_restarts() {
    let vol = tempfile::tempdir().unwrap();
    let z = NetDrive::new(vol.path());
    let save = z.root.join("dl");
    std::fs::create_dir_all(&save).unwrap();
    let t = standard_torrent(500_000, None, false, 907);
    let seeder = seeded(&t, |_| {}).await;
    let leech = node({
        let save = save.clone();
        move |c| {
            c.default_save_dir = save;
            c.retry_minute = Duration::from_millis(100);
        }
    })
    .await;
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_done(&leech, &t.id, 30).await;

    z.disconnect();
    leech.h.volumes_changed();
    wait_for("missing data", 20, || async { (leech.state(&t.id).await? == TorrentState::MissingData).then_some(()) }).await;
    let d = leech.h.diagnostics();
    let (spawned, rechecks, retries) = (d.actors_spawned, d.rechecks, d.retries_run);
    // Watched until two retries have run (each looks at the folder), however late they run.
    let end = Instant::now() + Duration::from_secs(30);
    while leech.h.diagnostics().retries_run < retries + 2 {
        assert!(Instant::now() < end, "two retries did not run in 30 s");
        let r = leech.row(&t.id).await.unwrap();
        assert_eq!(r.state, TorrentState::MissingData, "still waiting for the drive: {:?}", r.error);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(leech.h.diagnostics().actors_spawned, spawned, "no restart while the drive is away");

    z.reconnect();
    leech.h.volumes_changed();
    wait_done(&leech, &t.id, 30).await;
    assert_eq!(leech.h.diagnostics().rechecks, rechecks, "back without a recheck");
    t.verify(&save, &[]);
}

/// The failure: a finished download whose files have not moved yet, with its incomplete folder on a network drive that
/// is disconnected, is started (at a retry, a mount notification or the launch) as if the move had finished: it finds
/// nothing at the final place and downloads everything again. It must wait as "Missing data" and move the files when
/// the drive is back.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unmoved_download_whose_incomplete_folder_is_away_waits_and_never_downloads_again() {
    let vol = tempfile::tempdir().unwrap();
    let z = NetDrive::new(vol.path());
    let (save, inc) = (vol.path().join("save"), z.root.join("inc"));
    let t = standard_torrent(500_000, None, false, 908);
    let seeder = seeded(&t, |_| {}).await;
    let cfg = {
        let (save, inc) = (save.clone(), inc.clone());
        move |c: &mut EngineConfig| {
            c.default_save_dir = save;
            c.incomplete_dir = Some(inc);
            c.use_staging = true;
            c.retry_minute = Duration::from_millis(100);
        }
    };
    let mut leech = node(cfg.clone()).await;
    // Finished but not moved: the save folder is away when the download completes.
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_for("the staging folder", 20, || async { (inc.join(seedwell_engine::util::stage_dir_name(&t.id)).is_dir() && save.is_dir()).then_some(()) }).await;
    std::fs::remove_dir_all(&save).unwrap();
    std::fs::write(&save, b"").unwrap();
    leech.h.add_peers(t.id, vec![seeder.addr()]);
    wait_for("the move to wait", 30, || async { (leech.state(&t.id).await? == TorrentState::MissingData).then_some(()) }).await;

    // The save folder is back, but the incomplete folder's drive is now away.
    z.disconnect();
    std::fs::remove_file(&save).unwrap();
    std::fs::create_dir_all(&save).unwrap();
    leech.h.volumes_changed();
    stays_missing(&leech, &t.id, 2.5).await;
    assert!(!t.file_path(&save, 0).exists(), "nothing downloaded again");

    // A launch while the drive is away, and the user's Resume: each starts it (its files still have to move), and it
    // finds the incomplete folder away and waits again, downloading nothing.
    leech.h.flush().await.unwrap();
    leech.shutdown(Duration::from_secs(3)).await;
    let store = leech.store.clone();
    drop(leech);
    let leech = node_in(tempfile::tempdir().unwrap(), store, cfg).await;
    leech.h.add_peers(t.id, vec![seeder.addr()]);
    wait_for("missing data after the launch", 20, || async { (leech.state(&t.id).await? == TorrentState::MissingData).then_some(()) }).await;
    let spawned = leech.h.diagnostics().actors_spawned;
    leech.h.resume(&[t.id]);
    wait_for("the start the user asked for", 20, || async { (leech.h.diagnostics().actors_spawned > spawned).then_some(()) }).await;
    wait_for("missing data after it", 20, || async { (leech.state(&t.id).await? == TorrentState::MissingData).then_some(()) }).await;
    // The user's Recheck has no resume data to go by: it must not take the missing incomplete folder for a move
    // that finished and look for (and download) everything at the final place.
    let spawned = leech.h.diagnostics().actors_spawned;
    leech.h.recheck(&[t.id]);
    wait_for("the recheck's start", 20, || async { (leech.h.diagnostics().actors_spawned > spawned).then_some(()) }).await;
    wait_for("missing data after the recheck", 20, || async { (leech.state(&t.id).await? == TorrentState::MissingData).then_some(()) }).await;
    leech.h.add_peers(t.id, vec![seeder.addr()]);
    stays_missing(&leech, &t.id, 1.0).await;
    assert!(!t.file_path(&save, 0).exists(), "nothing downloaded again after the launch, the resume or the recheck");

    z.reconnect();
    leech.h.volumes_changed();
    let staging = inc.join(seedwell_engine::util::stage_dir_name(&t.id));
    wait_for("the files moved", 30, || async { (!staging.exists()).then_some(()) }).await;
    wait_done(&leech, &t.id, 30).await;
    t.verify(&save, &[]);
}

/// The failure (review): a download whose incomplete folder's drive is away waits, but its row said only "the
/// incomplete folder is not available", not which (the user cannot tell which drive to plug in), and nothing showed
/// that the user's ways out of the wait work from there: a move to another place (Move to...), and Remove with its
/// files. Here the download is cut off half way, the drive of its incomplete folder goes away and the app starts
/// again: the row names the folder; a move elsewhere is refused with its reason, and the torrent keeps waiting (neither
/// lost nor in Error); Remove with its files removes it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unfinished_download_whose_incomplete_folder_is_away_names_it_and_can_be_moved_or_removed() {
    let vol = tempfile::tempdir().unwrap();
    let z = NetDrive::new(vol.path());
    let (save, inc) = (vol.path().join("save"), z.root.join("inc"));
    let t = standard_torrent(4_000_000, None, false, 923);
    let seeder = seeded(&t, |c| c.up_limit = Some(1_000_000)).await;
    let cfg = {
        let (save, inc) = (save.clone(), inc.clone());
        move |c: &mut EngineConfig| {
            c.default_save_dir = save;
            c.incomplete_dir = Some(inc);
            c.use_staging = true;
            c.retry_minute = Duration::from_secs(3600);
        }
    };
    let mut leech = node(cfg.clone()).await;
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_for("some data", 30, || async { (leech.row(&t.id).await?.done_bytes > 1_000_000).then_some(()) }).await;
    leech.h.flush().await.unwrap();
    leech.shutdown(Duration::from_secs(3)).await;
    let store = leech.store.clone();
    drop(leech);
    drop(seeder);
    z.disconnect();
    let leech = node_in(tempfile::tempdir().unwrap(), store, cfg).await;
    let row = wait_for("missing data", 20, || async { leech.row(&t.id).await.filter(|r| r.state == TorrentState::MissingData) }).await;
    let err = row.error.unwrap_or_default();
    assert!(err.contains(&inc.display().to_string()), "the row names the folder: {err}");
    // Move to...: its partial files cannot be moved while they cannot be reached. The move is refused with the reason,
    // and the torrent keeps waiting for the drive (not lost, not in Error).
    let other = vol.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let r = leech.h.move_to(&[t.id], &other).await.unwrap();
    assert!(r.queued.is_empty() && r.refused.iter().any(|(id, why)| *id == t.id && !why.is_empty()), "{r:?}");
    let row = leech.row(&t.id).await.expect("the torrent stays");
    assert_eq!(row.state, TorrentState::MissingData, "{:?}", row.error);
    // Remove with its files: it goes (what is on the drive away stays there).
    leech.h.remove(&[t.id], true).await.unwrap();
    wait_for("the torrent removed", 10, || async { leech.row(&t.id).await.is_none().then_some(()) }).await;
}

/// The failure (review): with no incomplete folder set, the partial files are in the save folder's own `.incomplete`,
/// and a download whose save folder's drive is away named the save folder "the incomplete folder": the user looks for an
/// incomplete folder that was never set. The row names what is missing, the save folder.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unfinished_download_whose_save_folder_is_away_names_the_save_folder() {
    let vol = tempfile::tempdir().unwrap();
    let z = NetDrive::new(vol.path());
    let save = z.root.join("save");
    let t = standard_torrent(4_000_000, None, false, 924);
    let seeder = seeded(&t, |c| c.up_limit = Some(1_000_000)).await;
    let cfg = {
        let save = save.clone();
        move |c: &mut EngineConfig| {
            c.default_save_dir = save;
            c.incomplete_dir = None;
            c.use_staging = true;
            c.retry_minute = Duration::from_secs(3600);
        }
    };
    let mut leech = node(cfg.clone()).await;
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_for("some data", 30, || async { (leech.row(&t.id).await?.done_bytes > 1_000_000).then_some(()) }).await;
    assert!(save.join(".incomplete").is_dir(), "the partial files are in the save folder's own incomplete folder");
    leech.h.flush().await.unwrap();
    leech.shutdown(Duration::from_secs(3)).await;
    let store = leech.store.clone();
    drop(leech);
    drop(seeder);
    z.disconnect();
    let leech = node_in(tempfile::tempdir().unwrap(), store, cfg).await;
    let row = wait_for("missing data", 20, || async { leech.row(&t.id).await.filter(|r| r.state == TorrentState::MissingData) }).await;
    let err = row.error.unwrap_or_default();
    assert!(err.contains(&format!("save folder {}", save.display())), "the row names the save folder: {err}");
    assert!(!err.contains("incomplete folder"), "{err}");
}

/// The failure: a move cut off partway (the destination of a later file could not be reached) is retried by itself,
/// and the start finds part of the data at the final place, switches the torrent there and downloads the files that had
/// not moved yet, leaving their copies in the incomplete folder and the move's journal behind for good. The retry
/// must finish the move (its journal resumes), download nothing and leave nothing behind.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_cut_off_partway_is_finished_by_its_retry_without_downloading() {
    let vol = tempfile::tempdir().unwrap();
    let (save, inc) = (vol.path().join("save"), vol.path().join("inc"));
    let _stand_in = seedwell_platform::fs::TreatAsUnreachable::new(libc::ELOOP);
    let t = standard_torrent(500_000, None, false, 909);
    let seeder = seeded(&t, |_| {}).await;
    let leech = node({
        let (save, inc) = (save.clone(), inc.clone());
        move |c| {
            c.default_save_dir = save;
            c.incomplete_dir = Some(inc);
            c.use_staging = true;
            c.retry_minute = Duration::from_secs(3600);
        }
    })
    .await;
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    let staging = inc.join(seedwell_engine::util::stage_dir_name(&t.id));
    wait_for("the staging folder", 20, || async { staging.is_dir().then_some(()) }).await;
    // The first file (`a/one.bin`) can move; the folder of the next ones (`a/b`) cannot be reached.
    let a = t.file_path(&save, 0).parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&a).unwrap();
    std::os::unix::fs::symlink("b", a.join("b")).unwrap();
    leech.h.add_peers(t.id, vec![seeder.addr()]);
    wait_for("the move to stop", 30, || async { (leech.state(&t.id).await? == TorrentState::MissingData).then_some(()) }).await;
    assert!(t.file_path(&save, 0).is_file(), "the first file moved before the move stopped");
    // Nobody to download from from now on: whatever the retry needs must already be on the disk.
    drop(seeder);
    let rechecks = leech.h.diagnostics().rechecks;

    std::fs::remove_file(a.join("b")).unwrap();
    leech.h.volumes_changed();
    wait_for("the move finished, nothing left in the incomplete folder", 30, || async { (!staging.exists()).then_some(()) }).await;
    wait_done(&leech, &t.id, 30).await;
    t.verify(&save, &[]);
    assert_eq!(leech.h.diagnostics().rechecks, rechecks, "no recheck");
}

/// The failure (review): a partial move (a skipped file) cut off after its first file threw its journal away at every
/// retry before it found out there was no room for the rest: the next start found the file the move had placed with
/// no journal saying so, took it as someone else's and rechecked the whole torrent, again at every retry while the disk
/// stayed full. Here the move (a copy) places the first file and stops at a folder that refuses writes; a start with
/// too little room for the rest waits for room; the start after that, with room, moves the rest without a recheck.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_partial_move_retried_while_the_disk_is_full_is_finished_without_a_recheck() {
    if running_as_root() {
        return;
    }
    let vol = tempfile::tempdir().unwrap();
    let (save, inc) = (vol.path().join("save"), vol.path().join("inc"));
    let t = standard_torrent(500_000, None, false, 921);
    let seeder = seeded(&t, |_| {}).await;
    let cfg = |room: u64| {
        let (save, inc) = (save.clone(), inc.clone());
        move |c: &mut EngineConfig| {
            c.default_save_dir = save;
            c.incomplete_dir = Some(inc);
            c.use_staging = true;
            c.force_copy_moves = true;
            c.retry_minute = Duration::from_secs(3600);
            c.space_check = Duration::from_secs(3600);
            c.smart_add.free_space_override = Some(space::RESERVE + room);
        }
    };
    let mut leech = node(cfg(1_000_000_000)).await;
    let prios = vec![FilePriority::Normal, FilePriority::Normal, FilePriority::Normal, FilePriority::Skip];
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions { file_priorities: prios, ..Default::default() }).await.unwrap();
    wait_for("the staging folder", 20, || async { inc.join(seedwell_engine::util::stage_dir_name(&t.id)).is_dir().then_some(()) }).await;
    // The first file (`a/one.bin`) can move; the folder of the next one (`a/b`) refuses new files.
    let b = t.file_path(&save, 1).parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&b).unwrap();
    chmod(&b, 0o555);
    leech.h.add_peers(t.id, vec![seeder.addr()]);
    wait_for("the first file moved", 30, || async { t.file_path(&save, 0).is_file().then_some(()) }).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(seeder);
    chmod(&b, 0o755);
    // A start with too little room for the rest: it waits for room.
    for room in [100_000, 1_000_000_000] {
        leech.h.flush().await.unwrap();
        leech.shutdown(Duration::from_secs(3)).await;
        let store = leech.store.clone();
        drop(leech);
        leech = node_in(tempfile::tempdir().unwrap(), store, cfg(room)).await;
        if room < 1_000_000 {
            wait_for("the wait for room", 30, || async {
                leech.row(&t.id).await?.hold_note.as_deref().is_some_and(|n| n.starts_with("Disk full")).then_some(())
            })
            .await;
            assert!(!t.file_path(&save, 1).exists(), "nothing more copied");
        }
    }
    // With room: the rest moves, and the file placed first is trusted through the move's journal.
    wait_for("the wanted files moved", 30, || async { (t.file_path(&save, 1).is_file() && t.file_path(&save, 2).is_file()).then_some(()) }).await;
    t.verify(&save, &[3]);
    assert_eq!(leech.h.diagnostics().rechecks, 0, "no recheck");
}

/// The failure: a move that has to copy and does not fit on the destination fails, and the torrent sits in Error
/// serving nothing, or is restarted at every retry with a full rehash and fails again the same way. It must wait for
/// room ("Disk full"), keep serving what it has meanwhile, try again without rehashing, and move once there is room.
/// (A copy on one volume and the free space are the engine's test hooks.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_without_room_waits_for_room_and_serves_meanwhile() {
    let vol = tempfile::tempdir().unwrap();
    let (save, inc) = (vol.path().join("save"), vol.path().join("inc"));
    let t = standard_torrent(500_000, None, false, 910);
    let seeder = seeded(&t, |_| {}).await;
    let leech = node({
        let (save, inc) = (save.clone(), inc.clone());
        move |c| {
            c.default_save_dir = save;
            c.incomplete_dir = Some(inc);
            c.use_staging = true;
            c.force_copy_moves = true;
            // The first retries come after 10 and 20 "minutes": 3 and 6 s.
            c.retry_minute = Duration::from_millis(300);
            c.space_check = Duration::from_secs(3600);
            c.smart_add.free_space_override = Some(space::RESERVE + 1_000_000_000);
        }
    })
    .await;
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_for("admitted", 20, || async { (leech.state(&t.id).await? == TorrentState::Downloading).then_some(()) }).await;
    // From now on the destination has room for the download's last blocks but not for the copy.
    leech.h.update_config(|c| c.smart_add.free_space_override = Some(space::RESERVE + 100_000));
    leech.h.add_peers(t.id, vec![seeder.addr()]);
    let row = wait_for("the wait for room", 30, || async {
        let r = leech.row(&t.id).await?;
        (r.state == TorrentState::Error || r.hold_note.as_deref().is_some_and(|n| n.starts_with("Disk full"))).then_some(r)
    })
    .await;
    assert_ne!(row.state, TorrentState::Error, "a wait, not an error: {:?}", row.error);
    assert!(!t.file_path(&save, 0).exists(), "nothing copied");

    // Meanwhile it serves what it has.
    let other = node(|_| {}).await;
    other.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![leech.addr()], ..Default::default() }).await.unwrap();
    drop(seeder);
    wait_done(&other, &t.id, 30).await;
    t.verify(other.dir.path(), &[]);

    // The first retry finds no room yet: it restarts the torrent, which rehashes nothing and waits again.
    let (spawned, rechecks) = (leech.h.diagnostics().actors_spawned, leech.h.diagnostics().rechecks);
    wait_for("the first retry", 10, || async { (leech.h.diagnostics().actors_spawned > spawned).then_some(()) }).await;
    wait_for("the wait for room again", 10, || async {
        leech.row(&t.id).await?.hold_note.as_deref().is_some_and(|n| n.starts_with("Disk full")).then_some(())
    })
    .await;
    assert_eq!(leech.h.diagnostics().rechecks, rechecks, "no rehash while it waits");
    assert!(!t.file_path(&save, 0).exists());

    leech.h.update_config(|c| c.smart_add.free_space_override = Some(space::RESERVE + 1_000_000_000));
    let staging = inc.join(seedwell_engine::util::stage_dir_name(&t.id));
    wait_for("the files moved", 30, || async { (!staging.exists()).then_some(()) }).await;
    wait_done(&leech, &t.id, 30).await;
    t.verify(&save, &[]);
}

// ---- #3 stalled downloads ----------------------------------------------------------------------

/// A download that moves nothing for a while stops counting toward the limit, the next one
/// starts, the running total stays within twice the limit, and the row says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_download_gives_up_its_queue_slot() {
    let ts: Vec<TestTorrent> = (0..3).map(|i| standard_named(&format!("stall{i}"), 100_000, None, false, 910 + i)).collect();
    let n = node(|c| {
        c.max_active_downloads = 1;
        c.stall_after = Duration::from_millis(900);
    })
    .await;
    for t in &ts {
        n.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    }
    // Nobody has the data. The first one holds the only slot until it has been idle for a while.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(n.state(&ts[0].id).await, Some(TorrentState::Downloading));
    assert_eq!(n.state(&ts[1].id).await, Some(TorrentState::Queued));
    let began = Instant::now();
    wait_for("the second starts", 10, || async { (n.state(&ts[1].id).await? == TorrentState::Downloading).then_some(()) }).await;
    assert!(began.elapsed() >= Duration::from_millis(300), "not before it has been idle for the whole period");
    let r0 = n.row(&ts[0].id).await.unwrap();
    assert!(r0.stalled);
    assert_eq!(r0.waiting_note().unwrap().text, STALLED_TEXT);
    // Once the second is idle too, the third (which counts) takes the one counted slot, and the
    // total stays within twice the limit: the idle ones keep what is left, the earliest first.
    wait_for("the third starts", 15, || async { (n.state(&ts[2].id).await? == TorrentState::Downloading).then_some(()) }).await;
    let running = n.h.snapshot().await.unwrap().rows.iter().filter(|r| r.state == TorrentState::Downloading).count();
    assert_eq!(running, 2, "2 x limit at most");
    assert_eq!(n.state(&ts[0].id).await, Some(TorrentState::Downloading), "the earliest idle one keeps running");

    // Data arrives for the first one: it counts again (after the hold) and says nothing odd.
    let seeder = seeded(&ts[0], |_| {}).await;
    n.h.add_peers(ts[0].id, vec![seeder.addr()]);
    wait_done(&n, &ts[0].id, 30).await;
    ts[0].verify(n.dir.path(), &[]);
}

// ---- #4 verification gate ----------------------------------------------------------------------

/// Adding many torrents whose data already exists verifies at most `verify_slots` at a time;
/// the others wait without an actor.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn at_most_two_torrents_hash_at_once() {
    const N: usize = 10;
    let n = node(|c| c.max_active_downloads = 50).await;
    let mut ts = Vec::new();
    for i in 0..N {
        let t = standard_named(&format!("exist{i}"), 6_000_000, None, false, 920 + i as u64);
        t.write_to(n.dir.path());
        ts.push(t);
    }
    for t in &ts {
        n.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    }
    let mut saw_waiting = false;
    let began = Instant::now();
    loop {
        let rows = n.h.snapshot().await.unwrap().rows;
        let checking = rows.iter().filter(|r| r.state == TorrentState::Checking).count();
        saw_waiting |= rows.iter().any(|r| r.hold_note.as_deref() == Some("Waiting to verify"));
        if rows.iter().all(|r| r.done_bytes == r.total_bytes && r.total_bytes > 0 && r.state != TorrentState::Checking) {
            break;
        }
        let _ = checking;
        assert!(began.elapsed() < Duration::from_secs(60), "never finished");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let d = n.h.diagnostics();
    assert_eq!(d.rechecks, N as u64, "every torrent was verified");
    assert!(d.verify_peak >= 1 && d.verify_peak <= 2, "peak {}", d.verify_peak);
    eprintln!("verify peak {} waiting seen {saw_waiting}", d.verify_peak);
    for t in &ts {
        t.verify(n.dir.path(), &[]);
    }
}

/// Recheck all goes through the same gate.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recheck_all_is_gated_too() {
    const N: usize = 8;
    let n = node(|c| {
        c.verify_slots = 1;
        c.max_active_downloads = 50;
    })
    .await;
    let mut ids = Vec::new();
    for i in 0..N {
        let t = standard_named(&format!("again{i}"), 3_000_000, None, false, 940 + i as u64);
        t.write_to(n.dir.path());
        n.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
        ids.push(t.id);
    }
    for id in &ids {
        wait_done(&n, id, 60).await;
    }
    let before = n.h.diagnostics().rechecks;
    n.h.recheck(&ids);
    wait_for("every recheck ran", 60, || async { (n.h.diagnostics().rechecks >= before + N as u64).then_some(()) }).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(n.h.diagnostics().verify_peak, 1, "one slot, one at a time");
    for id in &ids {
        wait_done(&n, id, 60).await;
    }
}

// ---- #5 bulk pause / resume --------------------------------------------------------------------

fn magnet(i: u32) -> String {
    let hash: Vec<u8> = (0..20u8).map(|b| b.wrapping_mul(11).wrapping_add(i as u8).wrapping_add((i >> 8) as u8 * 5)).collect();
    format!("magnet:?xt=urn:btih:{}&dn=Bulk.{i}", hex_of(&hash))
}

/// Pause all plans the queue once; Resume all plans once and brings the torrents that need an
/// actor up a couple at a time, like the launch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_all_and_resume_all_are_one_pass_and_resume_is_staggered() {
    const N: u32 = 60;
    let n = node(|_| {}).await;
    for i in 0..N {
        n.h.add_magnet(&magnet(500 + i), AddOptions::default()).await.unwrap();
    }
    wait_for("actors up", 30, || async { (n.h.diagnostics().boot_waiting == 0 && n.h.diagnostics().actors_spawned >= u64::from(N)).then_some(()) }).await;

    let r0 = n.h.diagnostics().replans;
    n.h.pause_all();
    wait_for("all paused", 15, || async {
        n.h.snapshot().await.ok()?.rows.iter().all(|r| r.state == TorrentState::Paused).then_some(())
    })
    .await;
    let planned = n.h.diagnostics().replans - r0;
    assert!(planned <= 2, "Pause all planned the queue {planned} times for {N} torrents");

    // Every actor has stopped; resuming must not bring them all back in one instant.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (spawned0, r1) = (n.h.diagnostics().actors_spawned, n.h.diagnostics().replans);
    n.h.resume_all();
    wait_for("resume began", 5, || async { (n.h.diagnostics().replans > r1).then_some(()) }).await;
    let d = n.h.diagnostics();
    assert!(d.replans - r1 <= 2, "Resume all planned {} times", d.replans - r1);
    assert!(d.boot_waiting >= u64::from(N) - 6, "the rest wait for their turn ({} waiting)", d.boot_waiting);
    assert!(d.actors_spawned - spawned0 <= 6, "only the first batch is up at once ({})", d.actors_spawned - spawned0);
    let (mut last, mut max_step, began) = (d.actors_spawned, 0, Instant::now());
    while n.h.diagnostics().boot_waiting > 0 {
        assert!(began.elapsed() < Duration::from_secs(30), "never finished");
        tokio::time::sleep(Duration::from_millis(5)).await;
        let now = n.h.diagnostics().actors_spawned;
        max_step = max_step.max(now - last);
        last = now;
    }
    assert!(max_step <= 4, "never more than a small batch between two looks ({max_step})");
    assert!(began.elapsed() >= Duration::from_millis(200 * u64::from(N / 2 - 6)), "spread out in time: {:?}", began.elapsed());
    assert_eq!(n.h.diagnostics().actors_spawned - spawned0, u64::from(N), "every torrent came back");
    for r in n.h.snapshot().await.unwrap().rows {
        assert_ne!(r.state, TorrentState::Paused);
    }
}

// ---- a finished download whose files have not all moved ------------------------------------------------------------

/// A finished download whose files could not move: its save folder was a file when it finished, so it waits as
/// "Missing data" with every file in its incomplete folder (`inc/<id>`). The config is the node's, for a relaunch.
struct Unmoved {
    vol: tempfile::TempDir,
    t: TestTorrent,
    seeder: Node,
    leech: Node,
    save: std::path::PathBuf,
    staging: std::path::PathBuf,
    cfg: std::sync::Arc<dyn Fn(&mut EngineConfig) + Send + Sync>,
}

impl Unmoved {
    async fn new(seed: u64) -> Self {
        let vol = tempfile::tempdir().unwrap();
        let (save, inc) = (vol.path().join("save"), vol.path().join("inc"));
        let t = standard_torrent(500_000, None, false, seed);
        let seeder = seeded(&t, |_| {}).await;
        let cfg: std::sync::Arc<dyn Fn(&mut EngineConfig) + Send + Sync> = {
            let (save, inc) = (save.clone(), inc.clone());
            std::sync::Arc::new(move |c: &mut EngineConfig| {
                c.default_save_dir = save.clone();
                c.incomplete_dir = Some(inc.clone());
                c.use_staging = true;
                c.retry_minute = Duration::from_secs(3600);
            })
        };
        let leech = node({
            let cfg = cfg.clone();
            move |c| cfg(c)
        })
        .await;
        leech.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
        let staging = inc.join(seedwell_engine::util::stage_dir_name(&t.id));
        wait_for("the staging folder", 20, || async { (staging.is_dir() && save.is_dir()).then_some(()) }).await;
        std::fs::remove_dir_all(&save).unwrap();
        std::fs::write(&save, b"").unwrap();
        leech.h.add_peers(t.id, vec![seeder.addr()]);
        wait_for("the move to wait", 30, || async { (leech.state(&t.id).await? == TorrentState::MissingData).then_some(()) }).await;
        Unmoved { vol, t, seeder, leech, save, staging, cfg }
    }

    /// The save folder is back.
    fn save_back(&self) {
        std::fs::remove_file(&self.save).unwrap();
        std::fs::create_dir_all(&self.save).unwrap();
    }

    /// Quits the app; `meanwhile` changes the disk; the app starts again on the same state, and is told the folders
    /// are there.
    async fn relaunch(&mut self, meanwhile: impl FnOnce(&Self)) {
        self.leech.h.flush().await.unwrap();
        self.leech.shutdown(Duration::from_secs(3)).await;
        meanwhile(self);
        let store = self.leech.store.clone();
        let cfg = self.cfg.clone();
        self.leech = node_in(tempfile::tempdir().unwrap(), store, move |c| cfg(c)).await;
        // It still waits for its folders (its retry is an "hour" away): they are back.
        self.leech.h.volumes_changed();
    }
}

/// The failure: a finished download whose move did not finish is started again (a relaunch) while one of its staged
/// files was cut short since: it is trusted without a rehash because it is there, and the move puts the short file in
/// place as finished (or every read of it fails and every retry trusts it again). A file of the wrong length is
/// rechecked, and only what fails is downloaded again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_staged_file_cut_short_is_rechecked_not_trusted() {
    let mut u = Unmoved::new(913).await;
    u.relaunch(|u| {
        let f = u.t.file_path(&u.staging, 0);
        std::fs::OpenOptions::new().write(true).open(&f).unwrap().set_len(100_000).unwrap();
        u.save_back();
    })
    .await;
    u.leech.h.add_peers(u.t.id, vec![u.seeder.addr()]);
    wait_for("the files moved", 30, || async {
        // Offered again until its restarted actor has it (one offered before the start is not kept).
        u.leech.h.add_peers(u.t.id, vec![u.seeder.addr()]);
        tokio::time::sleep(Duration::from_millis(100)).await;
        (!u.staging.exists()).then_some(())
    })
    .await;
    wait_done(&u.leech, &u.t.id, 30).await;
    u.t.verify(&u.save, &[]);
}

/// The failure: a finished download whose move did not finish finds one of its staged files gone and a file of the same
/// name, someone else's, at its final place: it counts it as moved, serves its bytes as this torrent's pieces, and the
/// move adopts it as done. A file at the final place that no journal says the move put there is rechecked there; it
/// fails, so it is left alone (never read, written over or adopted): the torrent downloads that file again and the
/// move refuses to overwrite the other one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn someone_elses_file_where_a_file_would_move_is_never_served_or_adopted() {
    let mut u = Unmoved::new(914).await;
    let bytes = vec![0x5Au8; u.t.files[0].1.len()];
    let theirs = u.t.file_path(&u.save, 0);
    u.relaunch(|u| {
        std::fs::remove_file(u.t.file_path(&u.staging, 0)).unwrap();
        u.save_back();
        std::fs::create_dir_all(theirs.parent().unwrap()).unwrap();
        std::fs::write(&theirs, &bytes).unwrap();
    })
    .await;
    u.leech.h.add_peers(u.t.id, vec![u.seeder.addr()]);
    let row = wait_for("the move to refuse", 30, || async {
        u.leech.h.add_peers(u.t.id, vec![u.seeder.addr()]);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let r = u.leech.row(&u.t.id).await?;
        assert_ne!(r.state, TorrentState::Seeding, "someone else's file taken as this torrent's");
        (r.state == TorrentState::Error).then_some(r)
    })
    .await;
    assert!(row.error.as_deref().is_some_and(|e| e.contains("already exists")), "{:?}", row.error);
    assert_eq!(std::fs::read(&theirs).unwrap(), bytes, "the other file is untouched");
}

/// The failure: the user's Recheck of a download whose move was cut off partway looks only in the incomplete folder:
/// the files the move placed are not there, so it downloads them again (with nobody to download from, it never
/// finishes). A recheck looks for each file where the move's journal says it is.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_recheck_of_a_move_cut_off_partway_finds_the_moved_files_where_they_are() {
    let vol = tempfile::tempdir().unwrap();
    let (save, inc) = (vol.path().join("save"), vol.path().join("inc"));
    let _stand_in = seedwell_platform::fs::TreatAsUnreachable::new(libc::ELOOP);
    let t = standard_torrent(500_000, None, false, 915);
    let seeder = seeded(&t, |_| {}).await;
    let leech = node({
        let (save, inc) = (save.clone(), inc.clone());
        move |c| {
            c.default_save_dir = save;
            c.incomplete_dir = Some(inc);
            c.use_staging = true;
            c.retry_minute = Duration::from_secs(3600);
        }
    })
    .await;
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    let staging = inc.join(seedwell_engine::util::stage_dir_name(&t.id));
    wait_for("the staging folder", 20, || async { staging.is_dir().then_some(()) }).await;
    let a = t.file_path(&save, 0).parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&a).unwrap();
    std::os::unix::fs::symlink("b", a.join("b")).unwrap();
    leech.h.add_peers(t.id, vec![seeder.addr()]);
    wait_for("the move to stop", 30, || async { (leech.state(&t.id).await? == TorrentState::MissingData).then_some(()) }).await;
    assert!(t.file_path(&save, 0).is_file(), "the first file moved before the move stopped");
    drop(seeder);

    let spawned = leech.h.diagnostics().actors_spawned;
    leech.h.recheck(&[t.id]);
    wait_for("the recheck's start", 20, || async { (leech.h.diagnostics().actors_spawned > spawned).then_some(()) }).await;
    // Complete again: the move is tried at once, and stops at the same folder.
    wait_for("the move to stop again", 30, || async { (leech.state(&t.id).await? == TorrentState::MissingData).then_some(()) }).await;

    std::fs::remove_file(a.join("b")).unwrap();
    leech.h.volumes_changed();
    wait_for("the move finished", 30, || async { (!staging.exists()).then_some(()) }).await;
    wait_done(&leech, &t.id, 30).await;
    t.verify(&save, &[]);
}

/// The failure: a staged download whose files are all at their final place already (the move finished, the app quit
/// before it could record that, and the incomplete folder is still there) is rechecked (the user's Recheck, or no resume
/// record) only in the incomplete folder: it finds nothing and downloads everything again. The recheck looks at the
/// final place, finds the files whole, and the move only has to say so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_recheck_finds_files_a_move_placed_before_it_could_say_so() {
    let u = Unmoved::new(916).await;
    // What the move does, done by hand: every file at its final place, its journal gone, the incomplete folder kept.
    u.save_back();
    let bundle = t_bundle(&u.t);
    std::fs::rename(u.staging.join(&bundle), u.save.join(&bundle)).unwrap();
    for e in std::fs::read_dir(&u.staging).unwrap().flatten() {
        if e.file_name().to_string_lossy().ends_with(".journal") {
            std::fs::remove_file(e.path()).unwrap();
        }
    }
    assert!(u.staging.is_dir());
    let Unmoved { leech, t, seeder, save, staging, vol: _vol, .. } = u;
    drop(seeder);
    let rechecks = leech.h.diagnostics().rechecks;
    leech.h.recheck(&[t.id]);
    wait_for("the move finished", 30, || async { (!staging.exists()).then_some(()) }).await;
    wait_done(&leech, &t.id, 30).await;
    t.verify(&save, &[]);
    assert_eq!(leech.h.diagnostics().rechecks, rechecks + 1);
}

/// The bundle folder of a multi-file test torrent (the first component of its files' paths).
fn t_bundle(t: &TestTorrent) -> std::path::PathBuf {
    let p = t.file_path(Path::new(""), 0);
    p.components().next().map(|c| std::path::PathBuf::from(c.as_os_str())).unwrap()
}

/// The failure: a download with a skipped file, whose move of the wanted files stopped partway at a folder that
/// refuses writes, keeps serving while it waits (upload mode) but stays in download mode, so a peer's request for a
/// piece of a file the move already placed reads the incomplete folder, fails as missing data and stops the torrent as
/// "Missing data". Placed files are read at their final place in either mode, also after a relaunch (the move's
/// journal says which; the descriptors opened before the move are gone then).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_with_skipped_files_stopped_partway_serves_the_files_it_placed() {
    if running_as_root() {
        return;
    }
    let vol = tempfile::tempdir().unwrap();
    let (save, inc) = (vol.path().join("save"), vol.path().join("inc"));
    let t = standard_torrent(500_000, None, false, 917);
    let seeder = seeded(&t, |_| {}).await;
    let cfg = {
        let (save, inc) = (save.clone(), inc.clone());
        move |c: &mut EngineConfig| {
            c.default_save_dir = save.clone();
            c.incomplete_dir = Some(inc.clone());
            c.use_staging = true;
            c.retry_minute = Duration::from_secs(3600);
        }
    };
    let mut leech = node(cfg.clone()).await;
    let prios = vec![FilePriority::Normal, FilePriority::Normal, FilePriority::Normal, FilePriority::Skip];
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions { file_priorities: prios.clone(), ..Default::default() }).await.unwrap();
    wait_for("the staging folder", 20, || async { inc.join(seedwell_engine::util::stage_dir_name(&t.id)).is_dir().then_some(()) }).await;
    // The first file (`a/one.bin`) can move; the folder of the next one (`a/b`) refuses new files.
    let b = t.file_path(&save, 1).parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&b).unwrap();
    chmod(&b, 0o555);
    leech.h.add_peers(t.id, vec![seeder.addr()]);
    wait_for("the first file moved", 30, || async { t.file_path(&save, 0).is_file().then_some(()) }).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(seeder);
    leech.h.flush().await.unwrap();
    leech.shutdown(Duration::from_secs(3)).await;
    let store = leech.store.clone();
    drop(leech);
    let leech = node_in(tempfile::tempdir().unwrap(), store, cfg).await;

    // Another peer wants the same files: one is at its final place now, the other still in the incomplete folder.
    let other = node(|_| {}).await;
    other.h.add_torrent_file(t.bytes.clone(), AddOptions { file_priorities: prios, ..Default::default() }).await.unwrap();
    let wanted = (t.files[0].1.len() + t.files[2].1.len()) as u64;
    wait_for("the other peer has the wanted files", 30, || async {
        other.h.add_peers(t.id, vec![leech.addr()]);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let r = leech.row(&t.id).await?;
        assert!(!matches!(r.state, TorrentState::MissingData | TorrentState::Error), "still serving: {:?}", r.error);
        (other.row(&t.id).await?.done_bytes >= wanted).then_some(())
    })
    .await;
    t.verify(other.dir.path(), &[3]);
    chmod(&b, 0o755);
}
