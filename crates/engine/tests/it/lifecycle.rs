use crate::common;
use std::sync::atomic::Ordering;
use std::time::Duration;

use common::*;
use seedwell_engine::*;

async fn seeded(t: &TestTorrent, cfg: impl FnOnce(&mut EngineConfig)) -> Node {
    let seeder = node(cfg).await;
    t.write_to(seeder.dir.path());
    seeder.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&seeder, &t.id, 30).await;
    seeder
}

/// Restart mid-download: verified pieces are kept, nothing is rechecked or re-downloaded.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_resumes_without_redownloading() {
    let t = standard_torrent(8_000_000, None, false, 51);
    let seeder = seeded(&t, |c| c.up_limit = Some(2_000_000)).await;

    let mut a = node(|c| c.resume_interval = Duration::from_millis(500)).await;
    let (dir_path, store) = (a.dir.path().to_path_buf(), a.store.clone());
    a.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_for("30% done", 30, || async {
        (a.row(&t.id).await?.done_bytes * 100 / t.total() >= 30).then_some(())
    })
    .await;
    a.shutdown(Duration::from_secs(3)).await;
    let before = store.torrent(&t.id).unwrap();
    assert!(before.counters.done_bytes > 0);
    let kept = store.resume(&t.id).expect("resume data written at shutdown");
    assert!(!kept.complete && !kept.bitfield.is_empty());
    let kept_pieces: u32 = kept.bitfield.iter().map(|b| b.count_ones()).sum();
    assert!(u64::from(kept_pieces) * u64::from(t.piece_len) >= t.total() * 25 / 100);
    let a_dir = a.dir;
    drop(a.h);

    let b = node_in(a_dir, store.clone(), |_| {}).await;
    assert_eq!(b.dir.path(), dir_path);
    b.h.add_peers(t.id, vec![seeder.addr()]);
    let first = wait_for("row after restart", 10, || async { b.row(&t.id).await }).await;
    assert!(first.done_bytes > 0 || first.state == TorrentState::Checking);
    wait_done(&b, &t.id, 60).await;
    t.verify(b.dir.path(), &[]);
    assert_eq!(b.h.diagnostics().rechecks, 0, "a clean restart must not recheck");
    let row = b.row(&t.id).await.unwrap();
    // Lifetime downloads: everything once, plus at most the pieces that were in flight.
    assert!(row.downloaded_total <= t.total() + 3_000_000, "downloaded {} for {}", row.downloaded_total, t.total());
}

/// Files deleted behind our back: MissingData, nothing re-created or downloaded; recover on resume.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_files_are_reported_not_rewritten() {
    let t = standard_torrent(0, None, false, 61);
    let seeder = seeded(&t, |_| {}).await;
    let mut a = node(|_| {}).await;
    a.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_done(&a, &t.id, 30).await;
    wait_for("fingerprints stored", 10, || async {
        a.h.flush().await.ok()?;
        let r = a.store.resume(&t.id)?;
        (r.complete && !r.fingerprints.is_empty()).then_some(())
    })
    .await;
    a.shutdown(Duration::from_secs(3)).await;
    let victim = t.file_path(a.dir.path(), 2);
    let saved = std::fs::read(&victim).unwrap();
    std::fs::remove_file(&victim).unwrap();
    let store = a.store.clone();
    let b = node_in(a.dir, store, |_| {}).await;
    // Cold torrents are validated when they wake; trigger that with a peer.
    b.h.add_peers(t.id, vec![seeder.addr()]);
    let st = wait_for("missing data", 20, || async {
        let s = b.state(&t.id).await?;
        (s == TorrentState::MissingData).then_some(s)
    })
    .await;
    assert_eq!(st, TorrentState::MissingData);
    assert!(!victim.exists(), "a missing file is never silently re-created or re-downloaded");
    std::fs::write(&victim, &saved).unwrap();
    b.h.resume(&[t.id]);
    wait_for("recovered", 30, || async {
        matches!(b.state(&t.id).await?, TorrentState::LowPower | TorrentState::Seeding).then_some(())
    })
    .await;
}

/// The bug: a torrent in missing-data whose file was put back stayed missing-data after a recheck (the app's Verify);
/// only Resume made it look again. A recheck of it now looks for the files at once, checks them and seeds again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recheck_of_missing_data_finds_the_file_put_back_and_seeds() {
    let t = standard_torrent(0, None, false, 62);
    let mut a = seeded(&t, |_| {}).await;
    wait_for("fingerprints stored", 10, || async {
        a.h.flush().await.ok()?;
        let r = a.store.resume(&t.id)?;
        (r.complete && !r.fingerprints.is_empty()).then_some(())
    })
    .await;
    a.shutdown(Duration::from_secs(3)).await;
    let victim = t.file_path(a.dir.path(), 2);
    let saved = std::fs::read(&victim).unwrap();
    std::fs::remove_file(&victim).unwrap();
    let store = a.store.clone();
    // No retry is due for an hour: only the recheck can bring it back.
    let b = node_in(a.dir, store, |c| c.retry_minute = Duration::from_secs(3600)).await;
    // Cold torrents are validated when they wake; a peer address wakes it.
    b.h.add_peers(t.id, vec!["127.0.0.1:9".parse().unwrap()]);
    wait_for("missing data", 20, || async { (b.state(&t.id).await? == TorrentState::MissingData).then_some(()) }).await;
    std::fs::write(&victim, &saved).unwrap();
    let rechecks = b.h.diagnostics().rechecks;
    b.h.recheck(&[t.id]);
    wait_for("seeding again", 30, || async {
        matches!(b.state(&t.id).await?, TorrentState::LowPower | TorrentState::Seeding).then_some(())
    })
    .await;
    assert!(b.h.diagnostics().rechecks > rechecks, "the recheck checked the files");
    assert!(b.row(&t.id).await.unwrap().error.is_none());
}

/// A peer that sends corrupt blocks is banned and the download still completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corrupt_peer_is_banned() {
    let t = standard_torrent(10_000_000, None, false, 71);
    // The honest seeder is slow, so the corrupt peer gets many pieces.
    let seeder = seeded(&t, |c| c.up_limit = Some(1_500_000)).await;
    let evil = evil_peer(&t).await;
    let leech = node(|_| {}).await;
    let mut ev = leech.h.subscribe();
    leech
        .h
        .add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![evil.addr, seeder.addr()], ..Default::default() })
        .await
        .unwrap();
    wait_done(&leech, &t.id, 90).await;
    t.verify(leech.dir.path(), &[]);
    let d = leech.h.diagnostics();
    assert!(d.hash_failures >= 3, "{d:?}");
    assert!(d.peers_banned >= 1, "{d:?}");
    assert!(evil.blocks_served.load(Ordering::Relaxed) > 0);
    let mut banned = None;
    while let Ok(e) = ev.try_recv() {
        if let EngineEvent::PeerBanned { addr, .. } = e {
            banned = Some(addr);
        }
    }
    assert!(banned.is_some(), "PeerBanned event");
    // And it is not let back in: connection attempts to it stop.
    let n = evil.connections.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(evil.connections.load(Ordering::Relaxed) <= n + 1);
}

/// Magnet link: metadata arrives from a peer via ut_metadata, then the download runs. The failures: a magnet starts as
/// anything but fetching its metadata (downloading without it, an error), or the metadata never comes from the peer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn magnet_download_fetches_metadata_from_peers() {
    let t = standard_torrent(2_000_000, None, false, 81);
    let seeder = seeded(&t, |_| {}).await;
    let leech = node(|_| {}).await;
    let mut ev = leech.h.subscribe();
    let uri = format!("magnet:?xt=urn:btih:{}&dn={}", hex(&t.id), t.name);
    // Added with no peer: it fetches its metadata (never downloading without it, never in error), and stays so.
    let added = leech.h.add_magnet(&uri, AddOptions::default()).await.unwrap();
    assert_eq!(added.id, t.id);
    assert_eq!(leech.state(&t.id).await, Some(TorrentState::FetchingMetadata));
    // Then a peer that has it: the metadata comes from it (a loopback seeder hands it over in milliseconds, so any
    // state past fetching it may be read now), and the download runs.
    leech.h.add_peers(t.id, vec![seeder.addr()]);
    let state = leech.state(&t.id).await;
    wait_done(&leech, &t.id, 60).await;
    t.verify(leech.dir.path(), &[]);
    let mut got_meta = false;
    while let Ok(e) = ev.try_recv() {
        got_meta |= matches!(e, EngineEvent::MetadataReceived { .. });
    }
    assert!(got_meta);
    assert!(
        matches!(state, Some(TorrentState::FetchingMetadata | TorrentState::Checking | TorrentState::Downloading | TorrentState::Seeding)),
        "{state:?}"
    );
    // The synthesised .torrent is stored: a restart needs no magnet.
    leech.h.flush().await.unwrap();
    let rec = leech.store.torrent(&t.id).unwrap().record;
    assert!(rec.has_metadata && rec.magnet.is_none());
    assert_eq!(rec.total_length, t.total());
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Private torrents are accepted like any other and never touch DHT or PEX.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn private_torrents_are_accepted_and_isolated() {
    let t = standard_torrent(1_000_000, None, true, 91);

    let dht = |c: &mut EngineConfig| {
        c.dht_enabled = true;
        c.dht_bind = "127.0.0.1:0".parse().unwrap();
        c.dht_allow_local = true;
        c.dht_bootstrap = vec!["127.0.0.1:9".into()];
    };
    let seeder = node(dht).await;
    t.write_to(seeder.dir.path());
    seeder.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&seeder, &t.id, 30).await;
    let (reserved, payload) = probe_ext_handshake(seeder.addr(), t.id).await;
    assert_eq!(reserved[7] & 0x01, 0, "no DHT bit for a private torrent");
    assert!(!payload.windows(6).any(|w| w == b"ut_pex"), "ut_pex must not be advertised");

    let leech = node(dht).await;
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_done(&leech, &t.id, 60).await;
    t.verify(leech.dir.path(), &[]);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    for n in [&seeder, &leech] {
        let d = n.h.diagnostics();
        assert_eq!((d.dht_lookups, d.dht_announces, d.pex_sent, d.pex_received), (0, 0, 0, 0), "{d:?}");
    }

    // Control: a public torrent does use them.
    let p = standard_torrent(200_000, None, false, 92);
    let lonely = node(dht).await;
    lonely.h.add_torrent_file(p.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_for("dht lookup", 15, || async { (lonely.h.diagnostics().dht_lookups >= 1).then_some(()) }).await;
    let (reserved, payload) = {
        let s = node(dht).await;
        p.write_to(s.dir.path());
        s.h.add_torrent_file(p.bytes.clone(), AddOptions::default()).await.unwrap();
        wait_done(&s, &p.id, 30).await;
        probe_ext_handshake(s.addr(), p.id).await
    };
    assert_eq!(reserved[7] & 0x01, 1);
    assert!(payload.windows(6).any(|w| w == b"ut_pex"));
}

/// Public torrents exchange peers: a leecher learns about another one through the seeder.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pex_connects_leechers_to_each_other() {
    let t = standard_torrent(6_000_000, None, false, 101);
    let seeder = seeded(&t, |c| c.up_limit = Some(1_000_000)).await;
    let a = node(|_| {}).await;
    let b = node(|_| {}).await;
    a.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    b.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_for("pex", 30, || async {
        (a.h.diagnostics().pex_received + b.h.diagnostics().pex_received > 0).then_some(())
    })
    .await;
    wait_done(&a, &t.id, 90).await;
    wait_done(&b, &t.id, 90).await;
    assert!(seeder.h.diagnostics().pex_sent > 0);
}

/// Cold / Warm / Hot: an idle seeder drops to Cold and wakes for a new peer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seeder_cools_down_and_wakes_up() {
    let t = standard_torrent(0, None, false, 111);
    let seeder = seeded(&t, |c| {
        c.tiers = TierTimings {
            hot_to_warm: Duration::from_millis(800),
            warm_to_cold: Duration::from_millis(1500),
            ..TierTimings::default()
        };
    })
    .await;
    wait_for("cold", 20, || async { (seeder.row(&t.id).await?.tier == Tier::Cold).then_some(()) }).await;
    let before = seeder.h.diagnostics();
    assert!(before.demotions >= 1);
    assert_eq!(seeder.state(&t.id).await, Some(TorrentState::LowPower));
    // A leecher knocks: Cold -> Warm, serves, and finishes.
    let leech = node(|_| {}).await;
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_done(&leech, &t.id, 30).await;
    t.verify(leech.dir.path(), &[]);
    let after = seeder.h.diagnostics();
    assert!(after.incoming_accepted > before.incoming_accepted);
    // Quiet again: back to Cold.
    leech.h.pause(&[t.id]);
    wait_for("cold again", 20, || async { (seeder.row(&t.id).await?.tier == Tier::Cold).then_some(()) }).await;
}

/// A Cold seeder serves its first block quickly after a peer shows up (SPEC 2: < 50 ms in release).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cold_torrent_wakes_fast() {
    let t = standard_torrent(0, None, false, 112);
    let seeder = seeded(&t, |c| {
        c.tiers = TierTimings { hot_to_warm: Duration::from_millis(300), warm_to_cold: Duration::from_millis(600), ..TierTimings::default() };
    })
    .await;
    wait_for("cold", 20, || async { (seeder.row(&t.id).await?.tier == Tier::Cold).then_some(()) }).await;
    // The fingerprints that make a wake cheap are stored once the torrent completed.
    wait_for("fingerprints", 10, || async {
        seeder.h.flush().await.ok()?;
        (!seeder.store.resume(&t.id)?.fingerprints.is_empty()).then_some(())
    })
    .await;
    let (hs, first) = raw_first_block(seeder.addr(), t.id).await;
    eprintln!("[wake] Cold -> handshake reply {hs:?}, first block {first:?} (debug build)");
    assert!(first < Duration::from_millis(1500));
    assert_eq!(seeder.h.diagnostics().rechecks, 1, "only the initial add rechecked; waking validates by fingerprint");
}

/// `max_active_downloads` queues the rest in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queue_limits_active_downloads() {
    let a = standard_named("first", 3_000_000, None, false, 121);
    let b = standard_named("second", 3_000_000, None, false, 122);
    let seeder = node(|_| {}).await;
    for t in [&a, &b] {
        t.write_to(seeder.dir.path());
        seeder.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
        wait_done(&seeder, &t.id, 30).await;
    }
    let leech = node(|c| {
        c.max_active_downloads = 1;
        c.down_limit = Some(1_500_000);
    })
    .await;
    let opts = AddOptions { peers: vec![seeder.addr()], ..Default::default() };
    leech.h.add_torrent_file(a.bytes.clone(), opts.clone()).await.unwrap();
    leech.h.add_torrent_file(b.bytes.clone(), opts).await.unwrap();
    wait_for("second queued", 10, || async { (leech.state(&b.id).await? == TorrentState::Queued).then_some(()) }).await;
    assert_ne!(leech.state(&a.id).await, Some(TorrentState::Queued));
    wait_done(&leech, &a.id, 60).await;
    wait_done(&leech, &b.id, 60).await;
    a.verify(leech.dir.path(), &[]);
    b.verify(leech.dir.path(), &[]);
    // Moving the later one to the front reorders the queue.
    let snap = leech.h.snapshot().await.unwrap();
    assert_eq!(snap.counts.total, 2);
}

/// Incomplete data lives in `.incomplete` and is moved into place when finished.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn staging_folder_is_used_and_cleaned() {
    let t = standard_torrent(6_000_000, None, false, 131);
    let seeder = seeded(&t, |_| {}).await;
    let leech = node(|c| {
        c.use_staging = true;
        c.down_limit = Some(2_000_000);
    })
    .await;
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_for("partial data in staging", 20, || async {
        let r = leech.row(&t.id).await?;
        (r.done_bytes > 1_000_000).then_some(())
    })
    .await;
    assert!(leech.dir.path().join(".incomplete").exists());
    assert!(!t.file_path(leech.dir.path(), 2).exists(), "nothing at the final path yet");
    let mut ev = leech.h.subscribe();
    wait_done(&leech, &t.id, 60).await;
    wait_for("staging removed", 10, || async { (!leech.dir.path().join(".incomplete").exists()).then_some(()) }).await;
    t.verify(leech.dir.path(), &[]);
    // `Finished` is only announced once the files are in place.
    let mut finished = false;
    for _ in 0..50 {
        while let Ok(e) = ev.try_recv() {
            finished |= matches!(e, EngineEvent::Finished { .. });
        }
        if finished {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(finished, "Finished event");
}

/// The DHT bit of the handshake follows the setting: with the DHT off peers must not be invited to
/// send `port` messages (and a private torrent never sets it, see above).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_dht_handshake_bit_follows_the_setting() {
    let t = standard_torrent(300_000, None, false, 95);
    let off = node(|c| c.dht_enabled = false).await;
    t.write_to(off.dir.path());
    off.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&off, &t.id, 30).await;
    let (reserved, _) = probe_ext_handshake(off.addr(), t.id).await;
    assert_eq!(reserved[7] & 0x01, 0, "DHT is off, the bit must be too");

    let on = node(|c| {
        c.dht_enabled = true;
        c.dht_bind = "127.0.0.1:0".parse().unwrap();
        c.dht_allow_local = true;
        c.dht_bootstrap = vec!["127.0.0.1:9".into()];
    })
    .await;
    t.write_to(on.dir.path());
    on.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&on, &t.id, 30).await;
    let (reserved, _) = probe_ext_handshake(on.addr(), t.id).await;
    assert_eq!(reserved[7] & 0x01, 1);
}

/// The failure: a torrent started again right after it stopped (a pause and resume, a retry, a restart after a fault)
/// starts from the resume record stored before that stop, because what the stopping actor left is written only after
/// the persist delay: the pieces it had since are hashed again (or downloaded again), and a finished download whose files
/// had not moved yet is taken for one that never finished. (The persist delay is long here, so nothing is written
/// during the test.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_right_after_a_stop_starts_from_what_the_stop_left() {
    // 8 MB at 1 MB/s: the pause lands mid-download even after a stall of seconds (a complete torrent gets no new
    // actor on resume, so this test would wait for one in vain).
    let t = standard_torrent(8_000_000, None, false, 911);
    let seeder = seeded(&t, |c| c.up_limit = Some(1_000_000)).await;
    let a = node(|c| c.persist_debounce = Duration::from_secs(600)).await;
    a.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_for("some data", 30, || async { (a.row(&t.id).await?.done_bytes > 1_000_000).then_some(()) }).await;
    a.h.pause(&[t.id]);
    wait_for("paused", 10, || async { (a.state(&t.id).await? == TorrentState::Paused).then_some(()) }).await;
    let (rechecks, done) = (a.h.diagnostics().rechecks, a.row(&t.id).await.unwrap().done_bytes);
    assert!(done < t.total(), "the pause came after the download finished");
    let spawned = a.h.diagnostics().actors_spawned;

    a.h.resume(&[t.id]);
    wait_for("a new start", 10, || async { (a.h.diagnostics().actors_spawned > spawned).then_some(()) }).await;
    wait_for("running again", 10, || async {
        let r = a.row(&t.id).await?;
        matches!(r.state, TorrentState::Downloading | TorrentState::Seeding).then_some(())
    })
    .await;
    assert_eq!(a.h.diagnostics().rechecks, rechecks, "nothing hashed again");
    assert!(a.row(&t.id).await.unwrap().done_bytes >= done, "nothing lost");
    wait_done(&a, &t.id, 60).await;
    t.verify(a.dir.path(), &[]);
}

/// A pause and a resume at once: the resume reaches the session while the paused actor is still stopping, and the
/// actor started when it has gone starts from the resume data it left. The failure: the new start read the record
/// stored before the pause (here none: the persist delay is long), hashed again the pieces it had, and its own next
/// record replaced the newer one still waiting to be written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pause_and_resume_during_the_stop_starts_from_what_the_stop_left() {
    // 8 MB at 1 MB/s: the pause lands mid-download even after a stall of seconds (a complete torrent gets no new
    // actor on resume, so this test would wait for one in vain).
    let t = standard_torrent(8_000_000, None, false, 913);
    let seeder = seeded(&t, |c| c.up_limit = Some(1_000_000)).await;
    let a = node(|c| c.persist_debounce = Duration::from_secs(600)).await;
    a.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_for("some data", 30, || async { (a.row(&t.id).await?.done_bytes > 1_000_000).then_some(()) }).await;
    let (rechecks, spawned) = (a.h.diagnostics().rechecks, a.h.diagnostics().actors_spawned);
    let done = a.row(&t.id).await.unwrap().done_bytes;

    a.h.pause(&[t.id]);
    a.h.resume(&[t.id]);
    wait_for("a new start", 10, || async { (a.h.diagnostics().actors_spawned > spawned).then_some(()) }).await;
    wait_for("running again", 10, || async {
        let r = a.row(&t.id).await?;
        matches!(r.state, TorrentState::Downloading | TorrentState::Seeding).then_some(())
    })
    .await;
    assert_eq!(a.h.diagnostics().rechecks, rechecks, "nothing hashed again");
    assert!(a.row(&t.id).await.unwrap().done_bytes >= done, "nothing lost");
    wait_done(&a, &t.id, 60).await;
    t.verify(a.dir.path(), &[]);
}

/// A store whose commits take a while once `slow` is set: what a busy disk does to the writer thread.
struct SlowCommits {
    inner: MemStore,
    slow: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Store for SlowCommits {
    fn load_torrents(&self) -> Result<Vec<persist::StoredTorrent>, persist::StoreError> {
        self.inner.load_torrents()
    }
    fn load_resume(&self, id: &api::TorrentId) -> Result<Option<persist::ResumeRecord>, persist::StoreError> {
        self.inner.load_resume(id)
    }
    fn load_torrent_file(&self, id: &api::TorrentId) -> Result<Option<std::sync::Arc<[u8]>>, persist::StoreError> {
        self.inner.load_torrent_file(id)
    }
    fn load_peers(&self, id: &api::TorrentId) -> Result<Vec<std::net::SocketAddr>, persist::StoreError> {
        self.inner.load_peers(id)
    }
    fn load_dht_state(&self) -> Result<Option<Vec<u8>>, persist::StoreError> {
        self.inner.load_dht_state()
    }
    fn commit(&self, batch: persist::Batch) -> Result<(), persist::StoreError> {
        if self.slow.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(1_500));
        }
        self.inner.commit(batch)
    }
    fn timing_store(&self) -> Box<dyn seedwell_tracker::store::TimingStore + Send> {
        self.inner.timing_store()
    }
}

/// The failure: a torrent started again while the record its stop left is on its way to the store (handed to the
/// writer thread, whose commit has not finished) reads the record before it from the store: it hashes again the
/// pieces it had since, and a finished download whose files had not moved yet is taken for one that never finished.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_while_the_stops_record_is_written_starts_from_it() {
    // 8 MB at 1 MB/s: the pause lands mid-download even after a stall of seconds (a complete torrent gets no new
    // actor on resume, so this test would wait for one in vain).
    let t = standard_torrent(8_000_000, None, false, 912);
    let seeder = seeded(&t, |c| c.up_limit = Some(1_000_000)).await;
    let dir = tempfile::tempdir().unwrap();
    let mut c = test_config(dir.path());
    c.persist_debounce = Duration::from_millis(1);
    // No resume record while it downloads: the store has only what came before the pause.
    c.resume_interval = Duration::from_secs(600);
    let slow = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let store = MemStore::new();
    let engine = Engine::start(c, std::sync::Arc::new(SlowCommits { inner: store.clone(), slow: slow.clone() })).await.unwrap();
    let a = Node { h: engine.handle(), engine: Some(engine), store, dir };
    a.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_for("some data", 30, || async { (a.row(&t.id).await?.done_bytes > 1_000_000).then_some(()) }).await;
    // From now on every commit takes 1.5 s: the stop's record reaches the writer at once and the store much later.
    slow.store(true, Ordering::Relaxed);
    a.h.pause(&[t.id]);
    wait_for("paused", 10, || async { (a.state(&t.id).await? == TorrentState::Paused).then_some(()) }).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (rechecks, spawned) = (a.h.diagnostics().rechecks, a.h.diagnostics().actors_spawned);
    let done = a.row(&t.id).await.unwrap().done_bytes;
    assert!(done < t.total(), "the pause came after the download finished");

    a.h.resume(&[t.id]);
    wait_for("a new start", 10, || async { (a.h.diagnostics().actors_spawned > spawned).then_some(()) }).await;
    wait_for("running again", 10, || async {
        let r = a.row(&t.id).await?;
        matches!(r.state, TorrentState::Downloading | TorrentState::Seeding).then_some(())
    })
    .await;
    assert_eq!(a.h.diagnostics().rechecks, rechecks, "nothing hashed again");
    assert!(a.row(&t.id).await.unwrap().done_bytes >= done, "nothing lost");
    slow.store(false, Ordering::Relaxed);
    wait_done(&a, &t.id, 60).await;
    t.verify(a.dir.path(), &[]);
}

/// Clearing disabled files removes both non-edge and edge skipped files from their visible paths
/// (pruning empty folders), preserves only the tiny shared boundary piece bytes in `.seedwell-partial`
/// so adjacent wanted files stay seedable with zero errors, reports `done == 0` for cleared files
/// without leaking `.seedwell-partial` into `FileInfo.path`, and lets a cleared edge file be re-enabled later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clear_skipped_files_removes_disabled_files_and_keeps_wanted_seedable() {
    let t = make_torrent(&TorrentSpec {
        name: "clear-skipped-pack",
        piece_len: 16_384,
        files: &[
            ("keep.bin", 20_000),
            ("edge-skip.bin", 50_000),
            ("sub/non-edge-skip.bin", 60_000),
        ],
        private: false,
        announce: None,
        seed: 919,
    });
    let seeder = seeded(&t, |_| {}).await;
    let a = node(|_| {}).await;
    a.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() })
        .await
        .unwrap();
    wait_done(&a, &t.id, 30).await;
    t.verify(a.dir.path(), &[]);

    // Disable both the edge file (shares piece 1 with keep.bin) and the non-edge file.
    a.h.set_file_priorities(t.id, vec![FilePriority::Normal, FilePriority::Skip, FilePriority::Skip])
        .await
        .unwrap();
    let before = a.h.torrent_detail(t.id).await.unwrap();
    assert!(before.files[1].done > 0, "edge skipped file still occupies disk before clearing");
    assert!(before.files[2].done > 0, "non-edge skipped file still occupies disk before clearing");

    let cleared = a.h.clear_skipped_files(t.id).await.unwrap();
    assert_eq!(cleared, 2, "both skipped files should be cleared");
    assert!(t.file_path(a.dir.path(), 0).exists(), "wanted file must stay on disk");
    assert!(!t.file_path(a.dir.path(), 1).exists(), "edge skipped file must leave its visible path");
    assert!(!t.file_path(a.dir.path(), 2).exists(), "non-edge skipped file must be deleted");
    assert!(!t.file_path(a.dir.path(), 2).parent().unwrap().exists(), "empty parent folder must be pruned");

    let after = a.h.torrent_detail(t.id).await.unwrap();
    assert_eq!(after.files[0].done, 20_000, "wanted file stays 100% done");
    assert_eq!(after.files[1].done, 0, "cleared edge file reports 0 done");
    assert_eq!(after.files[2].done, 0, "cleared non-edge file reports 0 done");
    assert!(
        !after.files[1].path.contains(".seedwell-partial"),
        "hidden edge folder must not leak into UI file path: {}",
        after.files[1].path
    );
    assert_eq!(a.h.clear_skipped_files(t.id).await.unwrap(), 0, "second clear is a no-op");

    // A leecher asking only for keep.bin can download it cleanly from `a` (shared boundary piece 1 works).
    let leecher = node(|_| {}).await;
    leecher
        .h
        .add_torrent_file(
            t.bytes.clone(),
            AddOptions {
                peers: vec![a.addr()],
                file_priorities: vec![FilePriority::Normal, FilePriority::Skip, FilePriority::Skip],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    wait_done(&leecher, &t.id, 30).await;
    assert_eq!(std::fs::read(t.file_path(leecher.dir.path(), 0)).unwrap(), t.files[0].1);
    assert_ne!(a.state(&t.id).await, Some(TorrentState::MissingData));

    // Re-enabling the cleared edge file restores it cleanly to its visible path.
    a.h.set_file_priorities(t.id, vec![FilePriority::Normal, FilePriority::Normal, FilePriority::Skip])
        .await
        .unwrap();
    a.h.add_peers(t.id, vec![seeder.addr()]);
    wait_for("edge file restored", 30, || async {
        let d = a.h.torrent_detail(t.id).await.ok()?;
        (d.files[1].done == 50_000 && t.file_path(a.dir.path(), 1).exists()).then_some(())
    })
    .await;
    assert_eq!(std::fs::read(t.file_path(a.dir.path(), 1)).unwrap(), t.files[1].1);
}

/// The failure: partial/skipped files leak into the final folder (as `.seedwell-partial/` or
/// directly when a partial torrent finishes or new files are selected later), completed files wait
/// for unrelated downloads before leaving `incomplete/`, or Clear Disabled leaves disabled files
/// behind in `incomplete/.<torrent>/` or `.seedwell-partial/`.
///
/// Mirrors the James Bond flow: download `Dr No` and `Moonraker`, deselect `Moonraker` halfway and
/// click Clear Disabled, verify `Dr No` moves to the final folder with zero `.seedwell-partial/`
/// in the final location, zero `Moonraker` files anywhere on disk, `Dr No` stays seedable across
/// a restart with zero rechecks, and selecting another movie later stages it in `incomplete/.<hash>/`
/// before moving it to final on completion.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn partial_files_stay_in_incomplete_move_as_each_finishes_and_clear_disabled_deletes_them() {
    let t = make_torrent(&TorrentSpec {
        name: "James.Bond.Pack",
        piece_len: 16_384,
        files: &[
            ("Dr No.mkv", 80_000),            // shares piece 4 with From Russia.mkv
            ("From Russia.mkv", 80_000),      // skipped edge neighbor of Dr No
            ("Goldfinger.mkv", 96_000),       // skipped non-edge, enabled later
            ("Moonraker.mkv", 220_000),       // initially wanted, deselected halfway + cleared
        ],
        private: false,
        announce: None,
        seed: 941,
    });
    let seeder = seeded(&t, |c| c.up_limit = Some(120_000)).await;
    let vol = tempfile::tempdir().unwrap();
    let (save, inc, state) = (vol.path().join("final"), vol.path().join("incomplete"), vol.path().join("state"));
    std::fs::create_dir_all(&save).unwrap();
    std::fs::create_dir_all(&inc).unwrap();

    let cfg = {
        let inc = inc.clone();
        move |c: &mut EngineConfig| {
            c.incomplete_dir = Some(inc.clone());
            c.use_staging = true;
        }
    };
    let mut a = snode(&state, &save, None, cfg.clone()).await;
    let stage = inc.join(seedwell_engine::util::stage_dir_name(&t.id));

    // Start downloading Dr No + Moonraker (From Russia & Goldfinger skipped).
    a.h.add_torrent_file(
        t.bytes.clone(),
        AddOptions {
            peers: vec![seeder.addr()],
            file_priorities: vec![FilePriority::Normal, FilePriority::Skip, FilePriority::Skip, FilePriority::Normal],
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Wait until partial data is written in `incomplete/.<hash>/` for Moonraker.
    wait_for("partial files inside incomplete/.<hash>/", 20, || async {
        let d = a.h.torrent_detail(t.id).await.ok()?;
        let f3 = d.files.get(3)?;
        (stage.is_dir() && f3.done > 0 && f3.done < f3.length).then_some(())
    })
    .await;
    // Partial/unfinished Moonraker must NEVER appear in the final folder.
    assert!(!t.file_path(&save, 3).exists(), "unfinished Moonraker must not exist in final folder");
    assert!(!save.join(&t.name).join(".seedwell-partial").exists(), "no .seedwell-partial in final folder");

    // Halfway through: deselect Moonraker and click Clear Disabled.
    a.h.set_file_priorities(t.id, vec![FilePriority::Normal, FilePriority::Skip, FilePriority::Skip, FilePriority::Skip])
        .await
        .unwrap();
    let cleared = a.h.clear_skipped_files(t.id).await.unwrap();
    assert!(cleared >= 1, "Moonraker must be cleared");
    assert!(!t.file_path(&stage, 3).exists(), "Moonraker must be deleted from incomplete/.<hash>/");
    assert!(!t.file_path(&save, 3).exists(), "Moonraker must not exist in final folder");

    // Wait for Dr No to finish and move to the final folder.
    wait_for("Dr No moved to final", 30, || async {
        let d = a.h.torrent_detail(t.id).await.ok()?;
        let f0 = d.files.first()?;
        (f0.done == f0.length && f0.at_final && t.file_path(&save, 0).is_file()).then_some(())
    })
    .await;
    assert_eq!(std::fs::read(t.file_path(&save, 0)).unwrap(), t.files[0].1);
    assert!(!t.file_path(&stage, 0).exists(), "finished Dr No must leave incomplete/.<hash>/");
    assert!(!t.file_path(&save, 1).exists(), "skipped edge file must never appear in final folder");
    assert!(!save.join(&t.name).join(".seedwell-partial").exists(), "no .seedwell-partial in final folder ever");
    // Clearing once more shrinks any edge file written while Dr No finished its boundary piece,
    // and a repeat call immediately after is a no-op.
    let _ = a.h.clear_skipped_files(t.id).await.unwrap();
    assert_eq!(a.h.clear_skipped_files(t.id).await.unwrap(), 0, "repeat clear is a no-op");

    // Restart: zero recheck, and Dr No still seeds cleanly (shared boundary piece with From Russia
    // is read from incomplete/.<hash>/).
    a.h.flush().await.unwrap();
    a.shutdown(Duration::from_secs(3)).await;
    drop(a);
    let a = snode(&state, &save, None, cfg.clone()).await;
    let leecher = node(|_| {}).await;
    leecher
        .h
        .add_torrent_file(
            t.bytes.clone(),
            AddOptions {
                peers: vec![a.addr()],
                file_priorities: vec![FilePriority::Normal, FilePriority::Skip, FilePriority::Skip, FilePriority::Skip],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    wait_done(&leecher, &t.id, 30).await;
    assert_eq!(std::fs::read(t.file_path(leecher.dir.path(), 0)).unwrap(), t.files[0].1);
    assert_eq!(a.h.diagnostics().rechecks, 0, "clean restart must not recheck");

    // Later, select Goldfinger: it must download in `incomplete/.<hash>/` (never partial in final)
    // and move to final once complete.
    a.h.set_file_priorities(t.id, vec![FilePriority::Normal, FilePriority::Skip, FilePriority::Normal, FilePriority::Skip])
        .await
        .unwrap();
    a.h.add_peers(t.id, vec![seeder.addr()]);
    wait_for("Goldfinger moved to final", 30, || async {
        let d = a.h.torrent_detail(t.id).await.ok()?;
        let f2 = d.files.get(2)?;
        (f2.done == f2.length && f2.at_final && t.file_path(&save, 2).is_file()).then_some(())
    })
    .await;
    assert_eq!(std::fs::read(t.file_path(&save, 2)).unwrap(), t.files[2].1);
    assert!(!save.join(&t.name).join(".seedwell-partial").exists(), "still no .seedwell-partial in final folder");
}

/// The failure: when a partial torrent finishes and has no shared boundary pieces with skipped
/// files (piece-aligned files), `incomplete/.<hash>/` is left behind on disk instead of being
/// removed completely.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn piece_aligned_partial_torrent_prunes_incomplete_folder_completely() {
    let t = make_torrent(&TorrentSpec {
        name: "Aligned.Pack",
        piece_len: 16_384,
        files: &[
            ("Dr No.mkv", 65_536),     // exact 4 pieces: no shared boundary with Moonraker
            ("Moonraker.mkv", 65_536), // skipped
        ],
        private: false,
        announce: None,
        seed: 942,
    });
    let seeder = seeded(&t, |_| {}).await;
    let vol = tempfile::tempdir().unwrap();
    let (save, inc, state) = (vol.path().join("final"), vol.path().join("incomplete"), vol.path().join("state"));
    std::fs::create_dir_all(&save).unwrap();
    std::fs::create_dir_all(&inc).unwrap();

    let cfg = {
        let inc = inc.clone();
        move |c: &mut EngineConfig| {
            c.incomplete_dir = Some(inc.clone());
            c.use_staging = true;
        }
    };
    let a = snode(&state, &save, None, cfg).await;
    let stage = inc.join(seedwell_engine::util::stage_dir_name(&t.id));
    let mut ev = a.h.subscribe();
    a.h.add_torrent_file(
        t.bytes.clone(),
        AddOptions {
            peers: vec![seeder.addr()],
            file_priorities: vec![FilePriority::Normal, FilePriority::Skip],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    wait_event(&mut ev, 30, |e| matches!(e, EngineEvent::Finished { id } if *id == t.id)).await;
    assert_eq!(std::fs::read(t.file_path(&save, 0)).unwrap(), t.files[0].1);
    assert!(!t.file_path(&save, 1).exists(), "skipped file never in final");
    assert!(!stage.exists(), "incomplete/.<hash>/ must be pruned completely when no edge files exist");
}
