//! The space rule (SPEC §7.3, *Disk space*): a torrent downloads, or takes more files, only when what it still has to
//! download fits next to the other downloads with 1 GB to spare; every way it starts goes through that one check. The
//! free space is the engine's test hook (`smart_add.free_space_override`, every folder on one volume): no test fills a
//! disk. The rule's arithmetic and words are unit-tested in `space.rs`.
use crate::common;
use std::time::{Duration, Instant};

use common::*;
use seedwell_engine::*;

const R: u64 = space::RESERVE;

/// A node whose free space is `room` beyond the reserve, looking at it every 50 ms.
fn room(room: u64) -> impl FnOnce(&mut EngineConfig) {
    move |c| {
        c.space_check = Duration::from_millis(50);
        c.smart_add.free_space_override = Some(R + room);
    }
}

async fn seeder_of(t: &TestTorrent, rate: Option<u64>) -> Node {
    let n = node(|c| c.up_limit = rate).await;
    t.write_to(n.dir.path());
    n.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&n, &t.id, 30).await;
    n
}

/// The row of a download that waits for room: queued, with the reason as its note, not an error.
async fn waits_for_room(n: &Node, id: &TorrentId, what: &str) -> TorrentRow {
    let end = Instant::now() + Duration::from_secs(20);
    let r = loop {
        let row = n.row(id).await;
        if let Some(r) = row.clone().filter(|r| r.state == TorrentState::Queued && r.hold_note.is_some()) {
            break r;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}; its row: {:?}", row.map(|r| (r.state, r.hold_note, r.error)));
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let note = r.hold_note.clone().unwrap_or_default();
    assert!(note.starts_with("Not enough space:"), "{note}");
    assert!(r.error.is_none(), "{:?}", r.error);
    r
}

/// The row of a download that runs and is not held for room.
async fn runs(n: &Node, id: &TorrentId, what: &str) -> TorrentRow {
    wait_for(what, 20, || async { n.row(id).await.filter(|r| r.state == TorrentState::Downloading && r.hold_note.is_none()) }).await
}

/// Downloading and getting blocks: more bytes than when this was called. `runs` is not enough where the test needs a
/// download the session has *admitted*: a row says Downloading while its actor is ready but not yet admitted, and room
/// that goes then holds it at its start, which is said by its row and not by an event (a Windows CI run lowered the
/// room at that moment and saw a stop with no `SpaceLow`).
async fn receives(n: &Node, id: &TorrentId, what: &str) -> TorrentRow {
    let from = n.row(id).await.map_or(0, |r| r.done_bytes);
    wait_for(what, 20, || async { n.row(id).await.filter(|r| r.state == TorrentState::Downloading && r.hold_note.is_none() && r.done_bytes > from) }).await
}

/// Two downloads that each fit alone but not together take turns: the second waits, saying the room is for other
/// downloads, and starts when the first is paused, removed or done; a paused download holds no room. Fails when both
/// run at once (together they would fill the disk) or the second never starts by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_downloads_that_fit_alone_but_not_together_take_turns() {
    let a = standard_named("alpha", 0, None, false, 1201);
    let b = standard_named("bravo", 0, None, false, 1202);
    let c = standard_named("charlie", 0, None, false, 1203);
    assert!(a.total() < 3_000_000 && a.total() * 2 > 3_000_000);
    let seeder = seeder_of(&a, None).await;
    let n = node(room(3_000_000)).await;
    n.h.add_torrent_file(a.bytes.clone(), AddOptions::default()).await.unwrap();
    runs(&n, &a.id, "the first to run").await;
    n.h.add_torrent_file(b.bytes.clone(), AddOptions::default()).await.unwrap();
    let r = waits_for_room(&n, &b.id, "the second to wait").await;
    assert!(r.hold_note.unwrap().contains("for other downloads"));
    assert_eq!(n.state(&a.id).await, Some(TorrentState::Downloading), "the first runs on");

    // Paused, the first holds nothing: the second starts; resumed, the first waits in its turn.
    n.h.pause(&[a.id]);
    runs(&n, &b.id, "the second to start once the first is paused").await;
    n.h.resume(&[a.id]);
    waits_for_room(&n, &a.id, "the first to wait for the second").await;
    // Removed, the second makes room.
    n.h.remove(&[b.id], true).await.unwrap();
    runs(&n, &a.id, "the first to start once the second is removed").await;
    n.h.add_torrent_file(c.bytes.clone(), AddOptions::default()).await.unwrap();
    waits_for_room(&n, &c.id, "the third to wait").await;
    // Done, the first makes room.
    n.h.add_peers(a.id, vec![seeder.addr()]);
    wait_done(&n, &a.id, 60).await;
    runs(&n, &c.id, "the third to start once the first is done").await;
}

/// A download that is still verifying holds no room: one ready before it, here ahead of it in the queue too, is admitted
/// and the slow one waits for room when it is ready. Fails when a download that has written nothing yet counts against
/// the one ahead of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_still_verifying_holds_no_room_for_the_one_ahead() {
    let slow = standard_named("slow", 0, None, false, 1291);
    let ahead = standard_named("ahead", 0, None, false, 1292);
    let n = node(|c| {
        room(3_000_000)(c);
        c.test_startup_delay = Duration::from_secs(3);
    })
    .await;
    n.h.add_torrent_file(slow.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_for("the slow one to verify", 10, || async { (n.state(&slow.id).await? == TorrentState::Checking).then_some(()) }).await;
    n.h.update_config(|c| c.test_startup_delay = Duration::ZERO);
    n.h.add_torrent_file(ahead.bytes.clone(), AddOptions { priority: Some(Priority::High), ..Default::default() }).await.unwrap();
    runs(&n, &ahead.id, "the one ahead to run while the other still verifies").await;
    waits_for_room(&n, &slow.id, "the slow one to wait for room once it is ready").await;
}

/// A held torrent whose data is at its destination already (cross-seeding) starts though the whole would not fit:
/// verifying writes nothing, and it turns out to need nothing. A countdown on one starts it too. Fails when the
/// choice is refused, or the countdown held, for bytes that are there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_torrent_whose_data_is_there_starts_though_the_whole_would_not_fit() {
    let t = standard_named("crossseed", 0, None, false, 1301);
    let u = standard_named("crossseed-countdown", 0, None, false, 1302);
    let n = node(|c| {
        room(100_000)(c);
        c.start_delay_secs = 1;
    })
    .await;
    t.write_to(n.dir.path());
    u.write_to(n.dir.path());
    let added = n.h.add_torrent_file(t.bytes.clone(), AddOptions { hold: Some(true), ..Default::default() }).await.unwrap();
    assert!(added.needs_choice);
    n.h.confirm_choice(t.id, ChoiceSelection::Files(vec![FilePriority::Normal; 4])).await.unwrap();
    wait_done(&n, &t.id, 30).await;
    let added = n.h.add_torrent_file(u.bytes.clone(), AddOptions::default()).await.unwrap();
    assert!(added.pending.is_some());
    wait_done(&n, &u.id, 30).await;
}

/// Only what is still to come counts: a torrent mostly on disk already starts where the rest fits, though the whole
/// would not. Fails when the whole torrent is compared with the free space.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_mostly_on_disk_starts_where_only_the_rest_fits() {
    let t = standard_torrent(0, None, false, 1211);
    let seeder = seeder_of(&t, None).await;
    // Room for z.dat and the pieces it shares, not for the 2 MB of the whole.
    let n = node(room(300_000)).await;
    for i in 0..3 {
        let p = t.file_path(n.dir.path(), i);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, &t.files[i].1).unwrap();
    }
    n.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    runs(&n, &t.id, "the rest to download").await;
    n.h.add_peers(t.id, vec![seeder.addr()]);
    wait_done(&n, &t.id, 60).await;
    t.verify(n.dir.path(), &[]);
}

/// BEP 47 padding is never written, so it takes no room: a torrent whose files fit and whose padding would not
/// downloads. Fails when the padding is counted (it then waits for room it never needs).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn padding_takes_no_room() {
    let t = make_torrent(&TorrentSpec {
        name: "padded",
        piece_len: 32 * 1024,
        files: &[("one.bin", 100_000), (".pad/31072", 31_072), ("two.bin", 100_000), (".pad/31072b", 31_072), ("three.bin", 100_000)],
        private: false,
        announce: None,
        seed: 1221,
    });
    let seeder = seeder_of(&t, None).await;
    // 300 kB written, 62 kB of padding.
    let n = node(room(320_000)).await;
    n.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_done(&n, &t.id, 60).await;
}

/// Free space that shrinks while a download runs (another app takes it): at the reserve the download stops asking for
/// blocks before a write fails, keeps its actor (upload mode) and says why; with room again it goes on by itself.
/// Fails when the download keeps fetching into a disk that is down to the reserve.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn space_that_runs_out_mid_download_stops_the_requests_until_it_is_back() {
    let t = standard_torrent(6_000_000, None, false, 1231);
    let seeder = seeder_of(&t, Some(400_000)).await;
    let n = node(room(100_000_000)).await;
    n.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_for("some data", 30, || async { (n.row(&t.id).await?.done_bytes > 300_000).then_some(()) }).await;
    n.h.update_config(|c| c.smart_add.free_space_override = Some(R));
    let held = wait_for("the stop", 10, || async { n.row(&t.id).await.filter(|r| r.hold_note.is_some()) }).await;
    assert_eq!(held.state, TorrentState::Downloading, "it keeps its actor and serves what it has");
    assert!(held.hold_note.unwrap().starts_with("Not enough space:"));
    // Blocks asked for before the stop still arrive; after that nothing more comes.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let before = n.row(&t.id).await.unwrap().done_bytes;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after = n.row(&t.id).await.unwrap().done_bytes;
    assert_eq!(after, before, "nothing is asked for at the reserve");
    assert!(after < t.total());
    n.h.update_config(|c| c.smart_add.free_space_override = Some(R + 100_000_000));
    wait_done(&n, &t.id, 90).await;
    t.verify(n.dir.path(), &[]);
}

/// Downloads that stop because the disk ran down to the reserve are told to the app once, however many stop; they
/// are told again only when they were running again and stopped after the notice window (`space_notice_every`), never
/// within it, and a torrent that merely waits for room at its start says nothing. Fails when each torrent raises its
/// own event, when a second stop within the window is told again, when the notice never comes back after the window,
/// or when a download that never ran (held at its start) raises one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_that_stop_for_room_are_told_once_per_window_and_not_at_their_start() {
    let (a, b, c) = (standard_named("alpha", 6_000_000, None, false, 1251), standard_named("bravo", 6_000_000, None, false, 1252), standard_named("charlie", 6_000_000, None, false, 1253));
    let seeder = seeder_of(&a, Some(100_000)).await;
    b.write_to(seeder.dir.path());
    c.write_to(seeder.dir.path());
    seeder.h.add_torrent_file(b.bytes.clone(), AddOptions::default()).await.unwrap();
    seeder.h.add_torrent_file(c.bytes.clone(), AddOptions::default()).await.unwrap();
    let suppress_window = Duration::from_secs(60);
    let n = node(|cfg| {
        room(100_000_000)(cfg);
        cfg.space_notice_every = suppress_window;
    })
    .await;
    let mut ev = n.h.subscribe();
    let told = |ev: &mut tokio::sync::broadcast::Receiver<EngineEvent>| {
        let mut all = Vec::new();
        while let Ok(e) = ev.try_recv() {
            if let EngineEvent::SpaceLow { waiting, .. } = e {
                all.push(waiting);
            }
        }
        all
    };
    for t in [&a, &b] {
        n.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    }
    for t in [&a, &b] {
        receives(&n, &t.id, "both to run").await;
    }
    assert!(told(&mut ev).is_empty(), "nothing stopped yet");

    // Free space runs down: both stop, and the app hears of it once, with the count.
    n.h.update_config(|c| c.smart_add.free_space_override = Some(R));
    for t in [&a, &b] {
        wait_for("the stop", 10, || async { n.row(&t.id).await.filter(|r| r.hold_note.is_some()) }).await;
    }
    let first = Instant::now();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(told(&mut ev), vec![2], "one event for both, not one each");

    // A third torrent added while the disk is full waits for room at its start: not this event.
    n.h.add_torrent_file(c.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    waits_for_room(&n, &c.id, "the third to wait").await;

    // Room comes back, the two run again and stop again inside the window: no second notice.
    n.h.update_config(|c| c.smart_add.free_space_override = Some(R + 100_000_000));
    for t in [&a, &b] {
        receives(&n, &t.id, "running again").await;
    }
    n.h.update_config(|c| c.smart_add.free_space_override = Some(R));
    for t in [&a, &b] {
        wait_for("the second stop", 10, || async { n.row(&t.id).await.filter(|r| r.hold_note.is_some()) }).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        first.elapsed() < suppress_window,
        "the machine was too slow for the window to mean anything: {:?}",
        first.elapsed()
    );
    assert!(told(&mut ev).is_empty(), "a stop within the window is not told again");

    // Past the window, running again and stopped again: told again.
    let short_window = Duration::from_secs(1);
    n.h.update_config(move |c| {
        c.space_notice_every = short_window;
        c.smart_add.free_space_override = Some(R + 100_000_000);
    });
    for t in [&a, &b] {
        receives(&n, &t.id, "running again after the window").await;
    }
    tokio::time::sleep(short_window.saturating_sub(first.elapsed())).await;
    n.h.update_config(|c| c.smart_add.free_space_override = Some(R));
    let end = Instant::now() + Duration::from_secs(10);
    while told(&mut ev).is_empty() {
        assert!(Instant::now() < end, "told again after the window");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Files ticked later that could never fit are refused with the reason, and the ticks do not stick, through the
/// priorities call (`seedwell files`, agents) and the chooser of a running torrent (Get Info ▸ Files) alike; fewer
/// files are always fine. Fails when the ticks go through, or come back as a wait nobody asked for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_ticked_that_could_never_fit_are_refused_and_stay_unticked() {
    let t = standard_torrent(0, None, false, 1241);
    // Room for all but two.bin (1.2 MB).
    let n = node(room(1_000_000)).await;
    let skip_two = vec![FilePriority::Normal, FilePriority::Normal, FilePriority::Skip, FilePriority::Normal];
    n.h.add_torrent_file(t.bytes.clone(), AddOptions { file_priorities: skip_two, ..Default::default() }).await.unwrap();
    let before = runs(&n, &t.id, "the download").await;
    let all = vec![FilePriority::Normal; 4];
    let e = n.h.set_file_priorities(t.id, all.clone()).await.unwrap_err().to_string();
    assert!(e.contains("Not enough space:") && e.contains("still to download"), "{e}");
    let e = n.h.confirm_choice(t.id, ChoiceSelection::Files(all)).await.unwrap_err().to_string();
    assert!(e.contains("Not enough space:"), "{e}");
    let after = n.row(&t.id).await.unwrap();
    assert_eq!(after.wanted_bytes, before.wanted_bytes, "the ticks did not stick");
    assert!(after.hold_note.is_none() && after.state == TorrentState::Downloading);
    let less = vec![FilePriority::Normal, FilePriority::Normal, FilePriority::Skip, FilePriority::Skip];
    n.h.set_file_priorities(t.id, less).await.unwrap();
}

/// Start on a held torrent whose choice could never fit is refused with the reason, and it stays held (the app's
/// Start, `seedwell start`, agents' `choose_files`: they all confirm the choice); a choice that fits starts. Fails when
/// a choice that does not fit starts anyway.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_choice_that_could_never_fit_is_refused_and_stays_held() {
    let t = standard_torrent(0, None, false, 1251);
    let n = node(room(100_000)).await;
    let added = n.h.add_torrent_file(t.bytes.clone(), AddOptions { hold: Some(true), ..Default::default() }).await.unwrap();
    assert!(added.needs_choice);
    let e = n.h.confirm_choice(t.id, ChoiceSelection::Files(vec![FilePriority::Normal; 4])).await.unwrap_err().to_string();
    assert!(e.starts_with("Not enough space:") && e.contains("pick what to download"), "{e}");
    assert_eq!(n.state(&t.id).await, Some(TorrentState::AwaitingChoice), "still held");
    // z.dat alone (99 kB) fits.
    let z = vec![FilePriority::Skip, FilePriority::Skip, FilePriority::Skip, FilePriority::Normal];
    n.h.confirm_choice(t.id, ChoiceSelection::Files(z)).await.unwrap();
    runs(&n, &t.id, "the choice that fits").await;
}

/// A countdown (SPEC 7A.7) on a torrent that could never fit does not end in a download: it stays held for a choice,
/// and the chooser is asked for with the reason; Start Now on one says why. Fails when it starts by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_countdown_on_a_torrent_that_could_never_fit_ends_in_a_choice() {
    let t = standard_named("countdown", 0, None, false, 1261);
    let u = standard_named("startnow", 0, None, false, 1262);
    let n = node(|c| {
        room(100_000)(c);
        c.start_delay_secs = 1;
    })
    .await;
    let mut ev = n.h.subscribe();
    let added = n.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    assert!(added.pending.is_some() && !added.needs_choice);
    wait_event(&mut ev, 10, |e| matches!(e, EngineEvent::ChoiceNeeded { reasons, .. } if reasons.iter().any(|r| matches!(r, ChoiceReason::NotEnoughSpace { .. }))))
        .await;
    assert_eq!(n.state(&t.id).await, Some(TorrentState::AwaitingChoice));
    n.h.add_torrent_file(u.bytes.clone(), AddOptions::default()).await.unwrap();
    let e = n.h.start_now(u.id).await.unwrap_err().to_string();
    assert!(e.starts_with("Not enough space:"), "{e}");
    assert_eq!(n.state(&u.id).await, Some(TorrentState::AwaitingChoice));
}

/// A magnet link whose metadata arrives, a paused download resumed and a queued one whose turn comes all wait for
/// room when they do not fit, with the reason. Fails when any of them starts downloading, or ends in an error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_magnet_a_resume_and_the_queue_all_wait_for_room() {
    let m = standard_named("magnet", 0, None, false, 1271);
    let p = standard_named("paused", 0, None, false, 1272);
    let first = standard_named("first", 0, None, false, 1273);
    let next = standard_named("next", 0, None, false, 1274);
    let seeder = seeder_of(&m, None).await;
    let n = node(|c| {
        room(100_000)(c);
        c.max_active_downloads = 1;
    })
    .await;
    let uri = format!("magnet:?xt=urn:btih:{}&dn={}", hex_of(&m.id), m.name);
    n.h.add_magnet(&uri, AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    waits_for_room(&n, &m.id, "the magnet to wait once its metadata is in").await;
    n.h.add_torrent_file(p.bytes.clone(), AddOptions { paused: true, ..Default::default() }).await.unwrap();
    n.h.resume(&[p.id]);
    waits_for_room(&n, &p.id, "the resumed one to wait").await;
    // The queue: with room for one, the first runs and the next waits for the slot; when its turn comes there is
    // no room any more.
    n.h.remove(&[m.id, p.id], true).await.unwrap();
    n.h.update_config(|c| c.smart_add.free_space_override = Some(R + 2_500_000));
    n.h.add_torrent_file(first.bytes.clone(), AddOptions::default()).await.unwrap();
    runs(&n, &first.id, "the first to run").await;
    n.h.add_torrent_file(next.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_for("the next to wait for the slot", 20, || async {
        n.row(&next.id).await.filter(|r| r.state == TorrentState::Queued && r.hold_note.is_none()).map(|_| ())
    })
    .await;
    n.h.update_config(|c| c.smart_add.free_space_override = Some(R + 100_000));
    n.h.remove(&[first.id], true).await.unwrap();
    waits_for_room(&n, &next.id, "the queued one to wait for room when its turn comes").await;
}

/// After a relaunch a download that no longer fits comes back waiting for room, not in an error and not
/// downloading, and starts when room comes. Fails when the launch starts it anyway.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_relaunch_brings_a_download_that_no_longer_fits_back_waiting() {
    let t = standard_torrent(4_000_000, None, false, 1281);
    let seeder = seeder_of(&t, Some(1_000_000)).await;
    let mut a = node(|c| {
        room(100_000_000)(c);
        c.resume_interval = Duration::from_millis(300);
    })
    .await;
    let store = a.store.clone();
    a.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    wait_for("some of it", 30, || async { (a.row(&t.id).await?.done_bytes * 4 >= t.total()).then_some(()) }).await;
    a.shutdown(Duration::from_secs(3)).await;
    let dir = a.dir;
    drop(a.h);
    let b = node_in(dir, store, room(500_000)).await;
    waits_for_room(&b, &t.id, "the download to come back waiting").await;
    assert!(b.row(&t.id).await.unwrap().done_bytes > 0, "what it had is kept");
    b.h.update_config(|c| c.smart_add.free_space_override = Some(R + 100_000_000));
    b.h.add_peers(t.id, vec![seeder.addr()]);
    wait_done(&b, &t.id, 60).await;
    t.verify(b.dir.path(), &[]);
}
