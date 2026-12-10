//! Smart add (SPEC 7A.6): when a torrent is held for a choice, what a held torrent does and does
//! not do, and how the choice is answered.
use crate::common;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use common::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use seedwell_engine::config::{AfterAdd, AskMode, DetectionConfig, SmartAddConfig, WatchConfig, WatchMode};
use seedwell_engine::*;

struct Lab {
    dl: PathBuf,
    inc: PathBuf,
    state: PathBuf,
    _dirs: Vec<tempfile::TempDir>,
}

fn lab() -> Lab {
    let d: Vec<tempfile::TempDir> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    Lab { dl: d[0].path().into(), inc: d[1].path().join(".incomplete"), state: d[2].path().into(), _dirs: d }
}

/// Detection on, smart add on (`mode`), staging in the lab's `.incomplete`.
fn smart(l: &Lab, mode: AskMode, large_bytes: u64) -> impl FnOnce(&mut EngineConfig) + use<> {
    let inc = l.inc.clone();
    move |c| {
        c.detect = Some(DetectionConfig::default());
        c.incomplete_dir = Some(inc);
        c.use_staging = true;
        c.smart_add = SmartAddConfig { mode, large_bytes, ..SmartAddConfig::default() };
    }
}

const EP: usize = 200_000;

/// Two seasons of three episodes, a sample and an nfo.
fn tv_pack(announce: Option<String>) -> TestTorrent {
    let names: Vec<String> = (1..=2)
        .flat_map(|s| (1..=3).map(move |e| format!("Some.Show.S{s:02}E{e:02}.1080p.WEB-DL.x264-GRP.mkv")))
        .collect();
    let mut files: Vec<(&str, usize)> = names.iter().map(|n| (n.as_str(), EP)).collect();
    files.push(("Sample/sample.mkv", 30_000));
    files.push(("Some.Show.S01-S02.1080p.WEB-DL.x264-GRP.nfo", 2_000));
    make_torrent(&TorrentSpec {
        name: "Some.Show.S01-S02.1080p.WEB-DL.x264-GRP",
        piece_len: 32 * 1024,
        files: &files,
        private: false,
        announce,
        seed: 801,
    })
}

fn movie(seed: u64) -> TestTorrent {
    let n = "Night.of.the.Living.Dead.1968.1080p.BluRay.x264-GRP";
    make_torrent(&TorrentSpec {
        name: n,
        piece_len: 32 * 1024,
        files: &[
            ("Night.of.the.Living.Dead.1968.1080p.BluRay.x264-GRP.mkv", 600_000),
            ("Sample/sample.mkv", 50_000),
            ("Night.of.the.Living.Dead.1968.1080p.BluRay.x264-GRP.nfo", 2_000),
        ],
        private: false,
        announce: None,
        seed,
    })
}

async fn seeder_of(t: &TestTorrent) -> Node {
    let n = node(|_| {}).await;
    t.write_to(n.dir.path());
    n.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&n, &t.id, 30).await;
    n
}

/// A TCP listener that only counts connections.
async fn counting_listener() -> (SocketAddr, Arc<AtomicU64>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let n = Arc::new(AtomicU64::new(0));
    let n2 = n.clone();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = l.accept().await else { break };
            n2.fetch_add(1, Ordering::Relaxed);
            drop(s);
        }
    });
    (addr, n)
}

use std::net::SocketAddr;

fn files_of_group(c: &ChoicePreview, kind: ChoiceGroupKind) -> Vec<u32> {
    c.groups.iter().filter(|g| g.kind == kind).flat_map(|g| g.items.iter().flat_map(|i| i.files.iter().copied())).collect()
}

fn only(files: &[u32], total: usize) -> Vec<FilePriority> {
    (0..total as u32).map(|i| if files.contains(&i) { FilePriority::Normal } else { FilePriority::Skip }).collect()
}

fn dir_is_empty(p: &Path) -> bool {
    std::fs::read_dir(p).map_or(true, |mut d| d.next().is_none())
}

fn write_file(p: &Path, data: &[u8]) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, data).unwrap();
}

fn reasons_has(c: &ChoicePreview, f: impl Fn(&ChoiceReason) -> bool) -> bool {
    c.reasons.iter().any(f)
}

/// A season pack needs a choice. While it waits it is invisible to the network and the disk:
/// no tracker request, no outgoing connection, incoming peers are turned away, nothing created.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_torrent_makes_no_requests_and_allocates_nothing() {
    let tracker = MockTracker::start(60).await;
    let t = tv_pack(Some(tracker.url()));
    let l = lab();
    let n = snode(&l.state, &l.dl, None, {
        let f = smart(&l, AskMode::Smart, 0);
        move |c| {
            f(c);
            c.trackers_enabled = true;
        }
    })
    .await;
    let (probe, conns) = counting_listener().await;
    let mut ev = n.h.subscribe();
    let added = n.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![probe], ..Default::default() }).await.unwrap();
    assert!(added.needs_choice);
    let c = added.choice.expect("the add carries the structure");
    assert!(c.awaiting && c.needs_choice);
    assert!(reasons_has(&c, |r| matches!(r, ChoiceReason::SeveralItems { items: 6 })), "{:?}", c.reasons);
    assert_eq!(c.structure, "tv");
    let seasons: Vec<_> = c.groups.iter().map(|g| g.kind).collect();
    assert_eq!(seasons[..2], [ChoiceGroupKind::Season(1), ChoiceGroupKind::Season(2)]);
    assert!(c.groups[0].items.iter().all(|i| i.selected), "everything is preselected when the library has nothing");
    let extras = c.groups.iter().find(|g| g.kind == ChoiceGroupKind::Extras).expect("extras");
    assert!(extras.items.iter().all(|i| !i.selected), "samples and nfo start unticked");
    wait_event(&mut ev, 5, |e| matches!(e, EngineEvent::ChoiceNeeded { id, .. } if *id == t.id)).await;
    assert_eq!(n.row(&t.id).await.unwrap().state, TorrentState::AwaitingChoice);

    // Peers offered while held are not dialled either.
    n.h.add_peers(t.id, vec![probe]);
    // An incoming peer is turned away: no handshake comes back.
    let mut s = TcpStream::connect(n.h.listen_port_addr()).await.unwrap();
    let mut hs = Vec::new();
    hs.extend(b"\x13BitTorrent protocol");
    hs.extend([0u8; 8]);
    hs.extend(t.id);
    hs.extend(b"-PR0001-probeprobepr");
    s.write_all(&hs).await.unwrap();
    let mut buf = [0u8; 68];
    let got = tokio::time::timeout(Duration::from_secs(2), s.read(&mut buf)).await;
    assert!(matches!(got, Ok(Ok(0)) | Ok(Err(_))), "a held torrent must not answer a handshake: {got:?}");
    tokio::time::sleep(Duration::from_millis(2500)).await;

    assert!(tracker.log_for(&t.id).is_empty(), "no announce while held: {:?}", tracker.log());
    assert_eq!(conns.load(Ordering::Relaxed), 0, "no connection attempt while held");
    assert!(dir_is_empty(&l.dl), "nothing in the download folder");
    assert!(!l.inc.exists(), "no staging folder");
    let snap = n.h.snapshot().await.unwrap();
    assert_eq!(snap.counts.downloading, 0);
    assert_eq!(snap.counts.queued, 0);
    assert_eq!(snap.rows[0].peers, 0);
}

trait PortAddr {
    fn listen_port_addr(&self) -> SocketAddr;
}
impl PortAddr for EngineHandle {
    fn listen_port_addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.listen_port()))
    }
}

/// Confirming starts the torrent and downloads only the chosen files, into the torrent's own folder.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn confirm_starts_and_downloads_only_the_chosen_files() {
    let tracker = MockTracker::start(60).await;
    let t = tv_pack(Some(tracker.url()));
    let l = lab();
    let seeder = seeder_of(&t).await;
    let n = snode(&l.state, &l.dl, None, {
        let f = smart(&l, AskMode::Smart, 0);
        move |c| {
            f(c);
            c.trackers_enabled = true;
        }
    })
    .await;
    let added = n.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    let c = added.choice.unwrap();
    let season2 = files_of_group(&c, ChoiceGroupKind::Season(2));
    assert_eq!(season2.len(), 3);
    n.h.confirm_choice(t.id, ChoiceSelection::Files(only(&season2, t.files.len()))).await.unwrap();
    n.h.add_peers(t.id, vec![seeder.addr()]);
    wait_done_h(&n.h, &t.id, 60).await;
    let row = n.row(&t.id).await.unwrap();
    assert_eq!(row.wanted_bytes, 3 * EP as u64);
    assert!(row.downloaded_total < 4 * EP as u64, "only the chosen season was downloaded: {}", row.downloaded_total);
    wait_for("placed", 20, || async { (3..6).all(|i| t.file_path(&l.dl, i).exists()).then_some(()) }).await;
    for e in 1..=3 {
        let p = t.file_path(&l.dl, 2 + e);
        assert!(std::fs::read(&p).unwrap() == t.files[2 + e].1, "{}", p.display());
    }
    // Season 1 was not chosen: none of it was downloaded (at most the edge of a shared piece).
    for i in 0..3 {
        if let Ok(got) = std::fs::read(t.file_path(&l.dl, i)) {
            let same = got.iter().zip(&t.files[i].1).filter(|(a, b)| a == b).count();
            assert!(same < EP / 2, "episode {i} of season 1 was downloaded");
        }
    }
    // The tracker heard from it only after the choice.
    wait_for("the first announce", 30, || async {
        tracker.log_for(&t.id).iter().any(|a| a.event.as_deref() == Some("started")).then_some(())
    })
    .await;
    // And the choice is gone from the state.
    assert_ne!(row.state, TorrentState::AwaitingChoice);
}

/// "You have some": items whose place in the torrent's own folder holds the same file, or the same
/// episode at another quality, are found, left unticked and labelled; the default choice
/// downloads the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn items_already_in_the_library_are_found_and_left_unticked() {
    let t = tv_pack(None);
    let l = lab();
    let own = t.file_path(&l.dl, 0).parent().unwrap().to_path_buf();
    // E01 and E02: the very files; E03: the same episode at another size and name.
    write_file(&t.file_path(&l.dl, 0), &t.files[0].1);
    write_file(&t.file_path(&l.dl, 1), &t.files[1].1);
    write_file(&own.join("Some.Show.S01E03.720p.WEB-DL.x264-GRP.mkv"), &vec![7u8; 50_000]);
    let seeder = seeder_of(&t).await;
    let n = snode(&l.state, &l.dl, None, smart(&l, AskMode::Smart, 0)).await;
    let added = n.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    let c = added.choice.unwrap();
    assert!(c.library_checked);
    assert!(reasons_has(&c, |r| matches!(r, ChoiceReason::InLibrary { items: 3 })), "{:?}", c.reasons);
    let s1 = &c.groups[0];
    assert_eq!(s1.kind, ChoiceGroupKind::Season(1));
    assert!(matches!(s1.items[0].library, LibraryState::InLibrary { .. }));
    assert!(matches!(s1.items[1].library, LibraryState::InLibrary { .. }));
    assert!(matches!(s1.items[2].library, LibraryState::OtherQuality { .. }), "{:?}", s1.items[2].library);
    assert!(s1.items.iter().all(|i| !i.selected), "what the library has starts unticked");
    assert!(c.groups[1].items.iter().all(|i| i.selected && i.library == LibraryState::Missing));
    // Three episodes, plus the "other files" that are kept whenever something is chosen.
    assert_eq!(c.selected_bytes, 3 * EP as u64 + other_bytes(&c));
    // The default choice is exactly that.
    n.h.confirm_choice(t.id, ChoiceSelection::Default).await.unwrap();
    wait_done_h(&n.h, &t.id, 60).await;
    let row = n.row(&t.id).await.unwrap();
    assert_eq!(row.wanted_bytes, c.selected_bytes);
    wait_for("season 2 placed", 20, || async { (3..6).all(|i| t.file_path(&l.dl, i).exists()).then_some(()) }).await;
    // The user's own files were not touched.
    assert_eq!(std::fs::read(t.file_path(&l.dl, 0)).unwrap(), t.files[0].1);
    assert_eq!(std::fs::read(own.join("Some.Show.S01E03.720p.WEB-DL.x264-GRP.mkv")).unwrap(), vec![7u8; 50_000]);
}

fn other_bytes(c: &ChoicePreview) -> u64 {
    c.groups.iter().filter(|g| g.kind == ChoiceGroupKind::Other).flat_map(|g| &g.items).filter(|i| i.selected).map(|i| i.bytes).sum()
}

/// Software for several systems: this Mac's build is preselected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn platform_variants_preselect_this_macs_build() {
    let t = make_torrent(&TorrentSpec {
        name: "CoolApp-2.1",
        piece_len: 32 * 1024,
        files: &[
            ("CoolApp-2.1-arm64.dmg", 120_000),
            ("CoolApp-2.1-x86_64.dmg", 130_000),
            ("CoolApp-2.1-win64.exe", 140_000),
            ("CoolApp-2.1-linux-x86_64.AppImage", 150_000),
        ],
        private: false,
        announce: None,
        seed: 802,
    });
    let l = lab();
    let n = snode(&l.state, &l.dl, None, smart(&l, AskMode::Smart, 0)).await;
    let p = n.h.preview(AddSource::TorrentFile(t.bytes.clone()), AddOptions::default()).await.unwrap().choice;
    assert!(reasons_has(&p, |r| matches!(r, ChoiceReason::PlatformVariants)), "{:?}", p.reasons);
    let picked: Vec<(&str, &str)> = p.groups.iter().flat_map(|g| &g.items).filter(|i| i.selected).filter_map(|i| i.platform).collect();
    assert_eq!(picked, [("macos", "arm64")], "{:?}", p.groups);
    assert!(p.groups.iter().flat_map(|g| &g.items).any(|i| !i.selected && i.platform.is_some_and(|p| p.0 == "windows")));
    assert_eq!(p.selected_bytes, 120_000);
    assert!(p.needs_choice);
}

/// The size triggers: over the configured limit, and over the free space.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn very_large_and_not_enough_space_hold_even_a_single_movie() {
    let t = movie(803);
    let l = lab();
    // 600 kB is "very large" against a 500 kB limit.
    let n = snode(&l.state, &l.dl, None, smart(&l, AskMode::Smart, 500_000)).await;
    let p = n.h.preview(AddSource::TorrentFile(t.bytes.clone()), AddOptions::default()).await.unwrap().choice;
    assert!(reasons_has(&p, |r| matches!(r, ChoiceReason::VeryLarge { limit: 500_000, .. })), "{:?}", p.reasons);
    assert!(p.needs_choice);
    drop(n);

    let l2 = lab();
    let n = snode(&l2.state, &l2.dl, None, {
        let f = smart(&l2, AskMode::Smart, 0);
        move |c| {
            f(c);
            c.smart_add.free_space_override = Some(space::RESERVE + 100_000);
        }
    })
    .await;
    let added = n.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    assert!(added.needs_choice);
    let c = added.choice.unwrap();
    assert!(reasons_has(&c, |r| matches!(r, ChoiceReason::NotEnoughSpace { free: 100_000, .. })), "{:?}", c.reasons);
    assert_eq!(c.free_bytes, Some(100_000));
}

/// A held torrent bigger than the free space at its destination starts with nothing ticked (SPEC 7A.6), for the app
/// and for agents alike: the add's preview, the chooser asked later and `ChoiceSelection::Default` (which then has
/// nothing to start and is refused, so the disk is never filled by default). Fails when the preselection still ticks
/// files that do not fit. The chooser also lists every file by path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_torrent_bigger_than_the_free_space_starts_with_nothing_ticked() {
    let t = tv_pack(None);
    let l = lab();
    let n = snode(&l.state, &l.dl, None, {
        let f = smart(&l, AskMode::Smart, 0);
        move |c| {
            f(c);
            c.smart_add.free_space_override = Some(space::RESERVE + 100_000);
        }
    })
    .await;
    let added = n.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    assert!(added.needs_choice);
    let unticked = |c: &ChoicePreview| {
        c.files.iter().all(|on| !on) && c.groups.iter().flat_map(|g| &g.items).all(|i| !i.selected) && c.selected_bytes == 0
    };
    let c = added.choice.unwrap();
    assert!(unticked(&c), "{:?}", c.files);
    assert!(reasons_has(&c, |r| matches!(r, ChoiceReason::NotEnoughSpace { free: 100_000, .. })), "it still says why: {:?}", c.reasons);
    let c = n.h.choice(added.id).await.unwrap();
    assert!(c.awaiting && unticked(&c), "{:?}", c.files);
    assert_eq!(c.file_list.len(), 8);
    assert!(c.file_list.iter().any(|f| f.path == "Sample/sample.mkv" && f.length == 30_000 && !f.padding), "{:?}", c.file_list);
    assert!(n.h.confirm_choice(added.id, ChoiceSelection::Default).await.is_err(), "nothing to start by default");
}

/// A torrent with BEP 47 padding that does not fit: the padding stays "wanted" in the empty default (it is never
/// chosen or skipped), and `ChoiceSelection::Default` must still refuse, saying why, instead of starting a download of
/// padding alone; Files with only the padding on is refused as nothing selected. The space rule counts the bytes
/// written (padding aside), so a torrent whose files fit and whose padding would not still starts as usual. Fails when
/// the refusal counts padding as a choice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_padded_torrent_that_does_not_fit_never_starts_on_its_padding() {
    let t = make_torrent(&TorrentSpec {
        name: "Some.Show.S01.1080p.WEB-DL.x264-GRP",
        piece_len: 32 * 1024,
        files: &[
            ("Some.Show.S01E01.1080p.WEB-DL.x264-GRP.mkv", 100_000),
            (".pad/31072", 31_072),
            ("Some.Show.S01E02.1080p.WEB-DL.x264-GRP.mkv", 100_000),
            (".pad/31072b", 31_072),
            ("Some.Show.S01E03.1080p.WEB-DL.x264-GRP.mkv", 100_000),
        ],
        private: false,
        announce: None,
        seed: 805,
    });
    let l = lab();
    let n = snode(&l.state, &l.dl, None, {
        let f = smart(&l, AskMode::Always, 0);
        move |c| {
            f(c);
            c.smart_add.free_space_override = Some(space::RESERVE + 250_000);
        }
    })
    .await;
    let added = n.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    assert!(added.needs_choice);
    let c = n.h.choice(added.id).await.unwrap();
    let padding: Vec<bool> = c.file_list.iter().map(|f| f.padding).collect();
    assert_eq!(padding, [false, true, false, true, false]);
    assert_eq!(c.files, padding, "nothing real ticked, the padding left as it always is");
    let e = n.h.confirm_choice(added.id, ChoiceSelection::Default).await.unwrap_err();
    assert!(e.to_string().contains("Not enough space for all of it (250 KB free"), "{e}");
    let only_padding: Vec<FilePriority> = padding.iter().map(|p| if *p { FilePriority::Normal } else { FilePriority::Skip }).collect();
    assert!(n.h.confirm_choice(added.id, ChoiceSelection::Files(only_padding)).await.is_err(), "padding alone is nothing");
    assert!(n.row(&added.id).await.is_some_and(|r| r.state == TorrentState::AwaitingChoice), "still held");
    drop(n);

    // 300 kB written, 62 kB of padding: 320 kB free is room, whatever the padding would take.
    let l2 = lab();
    let n = snode(&l2.state, &l2.dl, None, {
        let f = smart(&l2, AskMode::Always, 0);
        move |c| {
            f(c);
            c.smart_add.free_space_override = Some(space::RESERVE + 320_000);
        }
    })
    .await;
    let added = n.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    let c = n.h.choice(added.id).await.unwrap();
    assert!(c.files.iter().all(|on| *on), "it fits: the usual preselection");
}

/// A single movie with a confident match starts silently; an unsure one, or "ask always", is held.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_items_start_silently_unless_unsure_or_always() {
    let l = lab();
    let t = movie(804);
    let seeder = seeder_of(&t).await;
    let n = snode(&l.state, &l.dl, None, smart(&l, AskMode::Smart, 0)).await;
    let added = n.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    assert!(!added.needs_choice && added.choice.is_none(), "{:?}", added.choice.map(|c| c.reasons));
    wait_done_h(&n.h, &t.id, 60).await;

    // Unsure: a bare name with nothing to go on.
    let vague = make_torrent(&TorrentSpec {
        name: "blob",
        piece_len: 32 * 1024,
        files: &[("blob", 100_000)],
        private: false,
        announce: None,
        seed: 805,
    });
    let added = n.h.add_torrent_file(vague.bytes.clone(), AddOptions::default()).await.unwrap();
    assert!(added.needs_choice);
    assert!(reasons_has(&added.choice.unwrap(), |r| matches!(r, ChoiceReason::Unsure { .. })));
    // The caller can say "I have chosen" and skip the question.
    let added = n.h.add_torrent_file(vague.bytes.clone(), AddOptions { hold: Some(false), ..Default::default() }).await;
    assert!(matches!(added, Err(EngineError::Duplicate(_))));

    let l2 = lab();
    let n2 = snode(&l2.state, &l2.dl, None, smart(&l2, AskMode::Always, 0)).await;
    let added = n2.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    assert!(added.needs_choice);
    assert!(reasons_has(&added.choice.unwrap(), |r| matches!(r, ChoiceReason::Always)));

    // Smart add off: the same season pack just starts.
    let l3 = lab();
    let n3 = snode(&l3.state, &l3.dl, None, smart(&l3, AskMode::Never, 0)).await;
    let pack = tv_pack(None);
    let added = n3.h.add_torrent_file(pack.bytes.clone(), AddOptions { paused: true, ..Default::default() }).await.unwrap();
    assert!(!added.needs_choice);
}

/// A magnet fetches its metadata (that needs peers), then holds: no piece is requested.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_magnet_holds_after_its_metadata_and_requests_no_pieces() {
    let t = tv_pack(None);
    let l = lab();
    let seeder = seeder_of(&t).await;
    let n = snode(&l.state, &l.dl, None, smart(&l, AskMode::Smart, 0)).await;
    let mut ev = n.h.subscribe();
    let uri = format!("magnet:?xt=urn:btih:{}&dn={}", hex_of(&t.id), t.name);
    let added = n.h.add_magnet(&uri, AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    assert!(!added.needs_choice, "a magnet cannot know before its metadata");
    let e = wait_event(&mut ev, 30, |e| matches!(e, EngineEvent::ChoiceNeeded { id, .. } if *id == t.id)).await;
    let EngineEvent::ChoiceNeeded { reasons, .. } = e else { unreachable!() };
    assert!(reasons.iter().any(|r| matches!(r, ChoiceReason::SeveralItems { .. })), "{reasons:?}");
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let row = n.row(&t.id).await.unwrap();
    assert_eq!(row.state, TorrentState::AwaitingChoice);
    assert_eq!((row.done_bytes, row.downloaded_total, row.peers), (0, 0, 0), "{row:?}");
    let up = seeder.row(&t.id).await.unwrap().uploaded_total;
    assert_eq!(up, 0, "the seeder sent no payload");
    assert!(dir_is_empty(&l.dl), "nothing on disk");
    // The metadata is there, so the chooser works.
    let c = n.h.choice(t.id).await.unwrap();
    assert!(c.awaiting && !c.groups.is_empty());
    // Confirm: it starts and gets the chosen files.
    let s1 = files_of_group(&c, ChoiceGroupKind::Season(1));
    n.h.confirm_choice(t.id, ChoiceSelection::Files(only(&s1, t.files.len()))).await.unwrap();
    n.h.add_peers(t.id, vec![seeder.addr()]);
    wait_done_h(&n.h, &t.id, 60).await;
    assert_eq!(n.row(&t.id).await.unwrap().wanted_bytes, 3 * EP as u64);
    wait_for("placed", 20, || async { (0..3).all(|i| t.file_path(&l.dl, i).exists()).then_some(()) }).await;
    for i in 3..6 {
        if let Ok(got) = std::fs::read(t.file_path(&l.dl, i)) {
            let same = got.iter().zip(&t.files[i].1).filter(|(a, b)| a == b).count();
            assert!(same < EP / 2, "season 2 was not chosen but file {i} was downloaded");
        }
    }
}

/// Cancel removes the torrent and leaves nothing behind; the user's own files stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_leaves_nothing_and_never_touches_the_users_files() {
    let t = tv_pack(None);
    let l = lab();
    let own = t.file_path(&l.dl, 0);
    write_file(&own, &t.files[0].1);
    let n = snode(&l.state, &l.dl, None, smart(&l, AskMode::Smart, 0)).await;
    let mut ev = n.h.subscribe();
    let added = n.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    assert!(added.needs_choice);
    n.h.cancel_choice(t.id).await.unwrap();
    wait_event(&mut ev, 5, |e| matches!(e, EngineEvent::Removed { id } if *id == t.id)).await;
    assert!(n.row(&t.id).await.is_none());
    assert_eq!(std::fs::read(&own).unwrap(), t.files[0].1, "the user's file is untouched");
    assert!(!l.inc.exists());
    // Only the user's file is in the download folder: no extra folder, nothing else.
    let mut found = Vec::new();
    fn walk(p: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
            let q = e.path();
            if q.is_dir() {
                walk(&q, out);
            } else {
                out.push(q);
            }
        }
    }
    walk(&l.dl, &mut found);
    assert_eq!(found, std::slice::from_ref(&own));
    // The stored .torrent and the record are gone, and it can be added again.
    use seedwell_engine::persist::Store;
    n.h.flush().await.unwrap();
    assert!(n.store.load_torrents().unwrap().is_empty());
    let again = n.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    assert!(again.needs_choice);
    // "Remove and delete files" on a held torrent deletes nothing: it never owned the user's files.
    n.h.remove(&[t.id], true).await.unwrap();
    assert_eq!(std::fs::read(&own).unwrap(), t.files[0].1, "the user's file survives");
    let again = n.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    assert!(again.needs_choice);
    // A running torrent has nothing to cancel.
    let l2 = lab();
    let n2 = snode(&l2.state, &l2.dl, None, smart(&l2, AskMode::Never, 0)).await;
    let a = n2.h.add_torrent_file(t.bytes.clone(), AddOptions { paused: true, ..Default::default() }).await.unwrap();
    assert!(matches!(n2.h.cancel_choice(a.id).await, Err(EngineError::Invalid(_))));
    assert!(matches!(n2.h.cancel_choice([9; 20]).await, Err(EngineError::NotFound)));
    // Selecting nothing is refused.
    let r = n.h.confirm_choice(t.id, ChoiceSelection::Files(vec![FilePriority::Skip; t.files.len()])).await;
    assert!(matches!(r, Err(EngineError::Invalid(_))), "{r:?}");
}

/// Get Info > Files: items ticked later download into the same folder as the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reopening_the_chooser_adds_items_into_the_same_folder() {
    let t = tv_pack(None);
    let l = lab();
    let seeder = seeder_of(&t).await;
    let n = snode(&l.state, &l.dl, None, smart(&l, AskMode::Smart, 0)).await;
    let added = n.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..Default::default() }).await.unwrap();
    let c = added.choice.unwrap();
    let s2 = files_of_group(&c, ChoiceGroupKind::Season(2));
    n.h.confirm_choice(t.id, ChoiceSelection::Files(only(&s2, t.files.len()))).await.unwrap();
    wait_done_h(&n.h, &t.id, 60).await;
    wait_for("placed", 20, || async { (3..6).all(|i| t.file_path(&l.dl, i).exists()).then_some(()) }).await;

    let r = n.h.reopen_choice(t.id).await.unwrap();
    assert!(!r.awaiting && !r.needs_choice);
    let ticked: Vec<bool> = r.groups.iter().filter(|g| matches!(g.kind, ChoiceGroupKind::Season(_))).map(|g| g.items.iter().all(|i| i.selected)).collect();
    assert_eq!(ticked, [false, true], "season 2 is ticked, season 1 is not");
    // Tick season 1 as well.
    let s1 = files_of_group(&r, ChoiceGroupKind::Season(1));
    let mut want = s2.clone();
    want.extend(&s1);
    n.h.confirm_choice(t.id, ChoiceSelection::Files(only(&want, t.files.len()))).await.unwrap();
    // A skipped file that the first download touched (the edge of a piece it shared with a
    // wanted file) exists as a mostly-empty file of full length, so "exists with the right
    // length" and even the row's byte counter (which also counts the unwanted rest of the
    // verified pieces) say nothing about season 1. Wait for the bytes themselves.
    wait_for("season 1 downloaded", 60, || async {
        let done = (0..3).all(|i| std::fs::read(t.file_path(&l.dl, i)).is_ok_and(|b| b == t.files[i].1));
        (done && n.row(&t.id).await.is_some_and(|r| r.wanted_bytes == 6 * EP as u64 && r.done_bytes >= 6 * EP as u64)).then_some(())
    })
    .await;
    for i in 0..6 {
        let p = t.file_path(&l.dl, i);
        assert!(std::fs::read(&p).unwrap() == t.files[i].1, "{}", p.display());
    }
}

/// A held torrent is still held after a restart, and still silent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_torrent_survives_a_restart_and_stays_silent() {
    let tracker = MockTracker::start(60).await;
    let t = tv_pack(Some(tracker.url()));
    let l = lab();
    let mk = |l: &Lab| {
        let f = smart(l, AskMode::Smart, 0);
        move |c: &mut EngineConfig| {
            f(c);
            c.trackers_enabled = true;
        }
    };
    let mut n = snode(&l.state, &l.dl, None, mk(&l)).await;
    n.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    n.h.flush().await.unwrap();
    n.shutdown(Duration::from_secs(3)).await;
    drop(n);
    let n = snode(&l.state, &l.dl, None, mk(&l)).await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(n.row(&t.id).await.unwrap().state, TorrentState::AwaitingChoice);
    assert!(tracker.log_for(&t.id).is_empty(), "{:?}", tracker.log());
    assert!(dir_is_empty(&l.dl) && !l.inc.exists());
    let c = n.h.choice(t.id).await.unwrap();
    assert!(c.awaiting);
}

/// A watch folder that auto-adds a torrent needing a choice tells the app (dot + notification).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_watch_folder_add_that_needs_a_choice_emits_an_event() {
    let t = tv_pack(None);
    let l = lab();
    let watch = tempfile::tempdir().unwrap();
    let w = watch.path().to_path_buf();
    let n = snode(&l.state, &l.dl, None, {
        let f = smart(&l, AskMode::Smart, 0);
        move |c| {
            f(c);
            c.watch = vec![WatchConfig { path: w, mode: WatchMode::Auto, after_add: AfterAdd::Leave, category: None, rule: None, since: None }];
        }
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut ev = n.h.subscribe();
    let file = watch.path().join("pack.torrent");
    std::fs::write(&file, &t.bytes).unwrap();
    let e = wait_event(&mut ev, 20, |e| matches!(e, EngineEvent::ChoiceNeeded { .. })).await;
    let EngineEvent::ChoiceNeeded { id, origin, reasons, .. } = e else { unreachable!() };
    assert_eq!(id, t.id);
    assert_eq!(origin, AddOrigin::Watch(file));
    assert!(reasons.iter().any(|r| matches!(r, ChoiceReason::SeveralItems { .. })));
    assert_eq!(n.row(&t.id).await.unwrap().state, TorrentState::AwaitingChoice);
}

/// A held torrent added from a `.torrent` file keeps that file's place for Cancel (SPEC 7A.6): only while it
/// waits, only when the file is a regular `.torrent` with the torrent's own info-hash.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_torrent_remembers_its_torrent_file_and_only_a_matching_one_counts() {
    let t = tv_pack(None);
    let other = movie(7);
    let l = lab();
    let n = snode(&l.state, &l.dl, None, smart(&l, AskMode::Smart, 0)).await;
    let file = l.state.join("pack.torrent");
    std::fs::write(&file, &t.bytes).unwrap();
    let added = n.h.add_torrent_path(&file, AddOptions::default(), Some(AfterAdd::Leave)).await.unwrap();
    assert!(added.needs_choice);
    assert!(n.h.has_held_source(t.id));
    assert_eq!(n.h.held_source(t.id), Some(file.clone()));

    // The file was swapped for another torrent's: no longer this torrent's file.
    std::fs::write(&file, &other.bytes).unwrap();
    assert_eq!(n.h.held_source(t.id), None, "a different info-hash is never offered");
    // Garbage and a wrong name are never offered either.
    std::fs::write(&file, b"not a torrent").unwrap();
    assert_eq!(n.h.held_source(t.id), None);
    std::fs::write(&file, &t.bytes).unwrap();
    assert_eq!(n.h.held_source(t.id), Some(file.clone()));
    // A link in its place is not a regular file (where this system lets us make one).
    let real = l.state.join("real.dat");
    std::fs::rename(&file, &real).unwrap();
    if seedwell_platform::fs::symlink(&real.to_string_lossy(), &file).is_ok() {
        assert_eq!(n.h.held_source(t.id), None, "a symlink is never offered");
        std::fs::remove_file(&file).unwrap();
    }
    assert!(!n.h.has_held_source(t.id), "a file that is gone is not offered");

    // Cancelling forgets it; the file (here: gone) is not the engine's business.
    n.h.cancel_choice(t.id).await.unwrap();
    assert!(!n.h.has_held_source(t.id));
}

/// The file's place follows "archive after adding", is dropped for "trash" and is forgotten once the torrent
/// is released.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_remembered_file_follows_the_after_add_action_and_goes_when_released() {
    let t = tv_pack(None);
    let l = lab();
    let (base, bin) = (smart(&l, AskMode::Smart, 0), l.state.join("bin"));
    // The trash folder is the lab's own: never the real one.
    let n = snode(&l.state, &l.dl, None, move |c| {
        base(c);
        c.trash_dir = Some(bin);
    })
    .await;
    let archive = l.state.join("archive");
    let file = l.state.join("pack.torrent");
    std::fs::write(&file, &t.bytes).unwrap();
    n.h.add_torrent_path(&file, AddOptions::default(), Some(AfterAdd::Archive(archive.clone()))).await.unwrap();
    assert_eq!(n.h.held_source(t.id), Some(archive.join("pack.torrent")), "the archived copy is the file that is left");
    n.h.confirm_choice(t.id, ChoiceSelection::Default).await.unwrap();
    assert!(!n.h.has_held_source(t.id), "released: nothing is remembered");

    let u = movie(8);
    let f2 = l.state.join("two.torrent");
    std::fs::write(&f2, &u.bytes).unwrap();
    n.h.add_torrent_path(&f2, AddOptions::default(), Some(AfterAdd::Trash)).await.unwrap();
    assert!(!n.h.has_held_source(u.id), "already in the trash folder: nothing left to offer");
}

/// `seedwell cancel` (the CLI's Cancel): the file is picked up before the cancel and put in the Trash folder after it,
/// and nothing but a regular `*.torrent` file is ever moved.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_helpers_move_the_held_torrent_file_to_the_trash_folder() {
    let t = tv_pack(None);
    let l = lab();
    let n = snode(&l.state, &l.dl, None, smart(&l, AskMode::Smart, 0)).await;
    let trash = l.state.join("trash");
    n.h.update_config({
        let trash = trash.clone();
        move |c| c.trash_dir = Some(trash)
    });
    let _ = n.h.config().await; // the change has been applied once this answers
    let file = l.state.join("pack.torrent");
    std::fs::write(&file, &t.bytes).unwrap();
    let added = n.h.add_torrent_path(&file, AddOptions::default(), Some(AfterAdd::Leave)).await.unwrap();
    assert!(added.needs_choice);
    let src = n.h.held_source_for_cancel(t.id).expect("a verified file");
    n.h.cancel_choice(t.id).await.unwrap();
    assert!(n.h.held_source_for_cancel(t.id).is_none(), "forgotten with the torrent");
    assert!(n.h.trash_file(&src));
    assert!(!file.exists(), "the file left its place");
    assert_eq!(std::fs::read_dir(&trash).unwrap().count(), 1, "and is in the Trash folder");
    let notes = l.state.join("notes.txt");
    std::fs::write(&notes, b"keep me").unwrap();
    assert!(!n.h.trash_file(&notes), "only a .torrent file is moved");
    assert!(notes.exists());
}

/// Spawn a loopback BitTorrent peer that sends a fixed bitfield (plus optional trailing lazy-bitfield
/// `Have` messages) after handshaking, records whether any client sent `Interested` or `Request` or
/// advertised the BEP 5 DHT reserved bit, and optionally keeps the socket open.
async fn partial_bitfield_peer(
    info_hash: TorrentId,
    piece_count: u32,
    bitfield_pieces: Vec<u32>,
    trailing_haves: Vec<u32>,
    hold_open: bool,
) -> (SocketAddr, Arc<std::sync::atomic::AtomicBool>, Arc<std::sync::atomic::AtomicBool>) {
    use seedwell_wire::{Bitfield, Decoder, HANDSHAKE_LEN, Handshake, Limits, Message};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let saw_download_intent = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_dht_bit = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = saw_download_intent.clone();
    let dht_flag = saw_dht_bit.clone();
    tokio::spawn(async move {
        let mut peer_id = [0u8; 20];
        peer_id[..8].copy_from_slice(b"-TEST01-");
        loop {
            let Ok((mut s, _)) = listener.accept().await else { break };
            let bitfield_pieces = bitfield_pieces.clone();
            let trailing_haves = trailing_haves.clone();
            let flag = flag.clone();
            let dht_flag = dht_flag.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; HANDSHAKE_LEN];
                if s.read_exact(&mut buf).await.is_err() {
                    return;
                }
                let Ok(Some(hs)) = Handshake::decode(&buf) else { return };
                if hs.info_hash != info_hash {
                    return;
                }
                if hs.reserved.dht() {
                    dht_flag.store(true, Ordering::Relaxed);
                }
                let reply = Handshake::new(info_hash, peer_id, false);
                if s.write_all(&reply.to_bytes()).await.is_err() {
                    return;
                }
                let mut bf = Bitfield::new(piece_count);
                for p in bitfield_pieces {
                    bf.set(p);
                }
                let mut out = Vec::new();
                Message::Bitfield(bf.as_bytes().to_vec()).encode(&mut out);
                for p in trailing_haves {
                    Message::<&[u8]>::Have(p).encode(&mut out);
                }
                if s.write_all(&out).await.is_err() {
                    return;
                }
                let _ = s.flush().await;
                let dec = Decoder::new(Limits::for_pieces(piece_count));
                let mut rx: Vec<u8> = Vec::new();
                let mut rbuf = [0u8; 1024];
                let deadline = tokio::time::Instant::now() + Duration::from_secs(if hold_open { 15 } else { 2 });
                while tokio::time::Instant::now() < deadline {
                    match tokio::time::timeout(Duration::from_millis(200), s.read(&mut rbuf)).await {
                        Ok(Ok(0)) | Ok(Err(_)) => break,
                        Ok(Ok(n)) => {
                            rx.extend_from_slice(&rbuf[..n]);
                            let mut off = 0;
                            while let Ok(Some((msg, used))) = dec.decode_ref(&rx[off..]) {
                                off += used;
                                if matches!(msg, Message::Interested | Message::Request(_)) {
                                    flag.store(true, Ordering::Relaxed);
                                }
                            }
                            if off > 0 {
                                rx.drain(..off);
                            }
                        }
                        Err(_) => {
                            if !hold_open {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });
    (addr, saw_download_intent, saw_dht_bit)
}

/// Failure: `probe_availability` fails to detect per-file availability from a lazy-bitfield
/// partial seeder on a held `AwaitingChoice` torrent, advertises the BEP 5 DHT bit on a private
/// torrent handshake, writes files / sends `Interested`, leaks a tracker session without sending
/// `stopped`, or permits probing an already-active torrent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pre_add_availability_probe_reports_partial_seeder_without_writing_disk() {
    let tracker = common::MockTracker::start(60).await;
    let t = make_torrent(&TorrentSpec {
        name: "TwoMovies",
        piece_len: 32 * 1024,
        // 8 pieces each, exact piece boundaries -> no overlap between file 0 and file 1.
        files: &[("MovieA.mkv", 8 * 32 * 1024), ("MovieB.mkv", 8 * 32 * 1024)],
        private: true,
        announce: Some(tracker.url()),
        seed: 911,
    });
    // Simulate a lazy-bitfield seeder for MovieA: pieces 0..7 in Bitfield + piece 7 via trailing Have.
    let (peer_addr, saw_intent, saw_dht_bit) =
        partial_bitfield_peer(t.id, 16, (0..7).collect(), vec![7], false).await;
    tracker.add_peers(&t.id, &[peer_addr.port()], false);

    let l = lab();
    let mut n = snode(&l.state, &l.dl, None, {
        let base = smart(&l, AskMode::Always, 0);
        move |c| {
            base(c);
            c.trackers_enabled = true;
            c.encryption = seedwell_engine::config::EncryptionPolicy::Off;
        }
    })
    .await;

    let added = n
        .h
        .add_torrent_file(t.bytes.clone(), AddOptions { hold: Some(true), ..AddOptions::default() })
        .await
        .unwrap();
    assert!(added.needs_choice);

    // Host-like call: returns immediately without blocking on network I/O; host polls until Done.
    let initial = n.h.probe_availability(t.id).await.unwrap();
    assert!(matches!(initial.state, AvailabilityProbeState::Checking | AvailabilityProbeState::Done));

    let probe = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let p = n.h.availability_probe(t.id).await.unwrap();
            if p.state == AvailabilityProbeState::Done {
                break p;
            }
            assert!(tokio::time::Instant::now() < deadline, "probe timed out: {p:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };

    assert_eq!(probe.peers_answered, 1, "expected partial seeder to answer: {probe:?}");
    assert_eq!(probe.files.len(), 2);
    assert_eq!(probe.files[0], 1.0, "file 0 is 100% available including lazy-bitfield trailing Have");
    assert_eq!(probe.files[1], 0.0, "file 1 has no peers");
    assert!(!saw_intent.load(Ordering::Relaxed), "read-only probe must never send Interested or Request");
    assert!(!saw_dht_bit.load(Ordering::Relaxed), "private torrent probe handshake must never set BEP 5 DHT bit");

    // Nothing written to disk and torrent remains held.
    assert_eq!(std::fs::read_dir(&l.dl).unwrap().count(), 0, "download folder must stay empty");
    assert!(!l.inc.exists() || std::fs::read_dir(&l.inc).unwrap().count() == 0, "incomplete folder must stay empty");
    let snap = n.h.snapshot().await.unwrap();
    let row = snap.rows.iter().find(|r| r.id == t.id).unwrap();
    assert_eq!(row.state, TorrentState::AwaitingChoice);
    assert_eq!(row.done_bytes, 0);

    // Tracker saw started and stopped (no leaked tracker session) with downloaded == 0.
    let announces = tracker.log_for(&t.id);
    assert!(
        announces.iter().any(|a| a.event.as_deref() == Some("started") && a.downloaded == 0),
        "expected started announce with downloaded=0, got {announces:?}"
    );
    assert!(
        announces.iter().any(|a| a.event.as_deref() == Some("stopped") && a.downloaded == 0),
        "expected stopped announce with downloaded=0, got {announces:?}"
    );

    // Once confirmed (active), probing is refused so it cannot send duplicate announces.
    n.h.confirm_choice(t.id, ChoiceSelection::Default).await.unwrap();
    assert!(n.h.probe_availability(t.id).await.is_err(), "active torrent must refuse pre-add availability probe");
    n.shutdown(Duration::from_secs(5)).await;
}

/// Failure: `torrent_detail().files[i].availability` fails to distinguish a file held by a
/// connected partial seeder (`1.0`) from a file with no connected peer (`0.0`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn active_torrent_detail_reports_per_file_availability_from_connected_peers() {
    let t = make_torrent(&TorrentSpec {
        name: "TwoMoviesLive",
        piece_len: 32 * 1024,
        files: &[("MovieA.mkv", 8 * 32 * 1024), ("MovieB.mkv", 8 * 32 * 1024)],
        private: true,
        announce: None,
        seed: 912,
    });
    let (peer_addr, _, _) = partial_bitfield_peer(t.id, 16, (0..8).collect(), Vec::new(), true).await;

    let mut n = node(|c| {
        c.encryption = seedwell_engine::config::EncryptionPolicy::Off;
    })
    .await;
    n.h.add_torrent_file(
        t.bytes.clone(),
        AddOptions {
            peers: vec![peer_addr],
            file_priorities: vec![FilePriority::Skip, FilePriority::Normal],
            ..AddOptions::default()
        },
    )
    .await
    .unwrap();

    let detail = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let d = n.h.torrent_detail(t.id).await.unwrap();
            if d.files.len() == 2 && d.files[0].availability.is_some() {
                break d;
            }
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting for peer bitfield: {:?}", d.files);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };

    assert_eq!(detail.files[0].availability, Some(1.0), "MovieA is fully held by the connected partial seeder");
    assert_eq!(detail.files[1].availability, Some(0.0), "MovieB has zero peers");
    n.shutdown(Duration::from_secs(5)).await;
}
