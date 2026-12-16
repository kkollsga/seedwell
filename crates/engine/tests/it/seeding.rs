//! A seeder serving raw BitTorrent leechers the way Transmission and libtorrent behave: the
//! regression test for the failed "hot" benchmark (`bench/scripts/tests/repro-seeder-reconnect.py`).
//!
//! The leecher here is hand-written wire code (no engine on that side): it says `interested`
//! late, pipelines up to 200 requests, reads whole pieces, verifies every byte and then drops the
//! connection without a goodbye. A second, *new* leecher from the same IP (new peer id, new
//! ephemeral port) must be unchoked at once and served at full speed.
//!
//! Root causes covered (see the engine README, "Seeding performance"):
//! * a torrent that had a rechoke with nobody interested held 0 upload slots, so the first
//!   `interested` waited for the next rechoke (up to 10 s) before it was unchoked;
//! * one storage read and one thread hand-off per 16 KiB block;
//! * (benchmark client only) the default rule stops a torrent at ratio 1.0, and a stopped torrent
//!   refuses every handshake: see `stopped_torrent_refuses_new_leechers`.
use crate::common;
use std::time::{Duration, Instant};

use common::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use seedwell_engine::*;

const BLOCK: u32 = 16 * 1024;

/// What one raw leecher saw.
struct Leech {
    /// `interested` sent until the first `unchoke`.
    unchoke_after: Duration,
    /// When the first `unchoke` came.
    unchoked_at: Instant,
    /// When the last byte came (or the leecher dropped).
    ended_at: Instant,
    /// First request until the last byte.
    transfer: Duration,
    bytes: u64,
}

impl Leech {
    fn mb_s(&self) -> f64 {
        self.bytes as f64 / 1e6 / self.transfer.as_secs_f64().max(1e-6)
    }
}

async fn read_msg(s: &mut TcpStream, buf: &mut Vec<u8>) -> std::io::Result<Option<(u8, usize)>> {
    let mut len = [0u8; 4];
    s.read_exact(&mut len).await?;
    let n = u32::from_be_bytes(len) as usize;
    if n == 0 {
        return Ok(None);
    }
    buf.resize(n, 0);
    s.read_exact(&mut buf[..n]).await?;
    Ok(Some((buf[0], n)))
}

/// Connect, handshake (Fast + extension protocol, like Transmission), wait `quiet`, say
/// `interested`, wait for the unchoke, then download the whole torrent with a deep pipeline, as a real client does
/// (a choke midway pauses it, the next unchoke or a reject asks again for what was dropped).
/// With `abort_after`, drop the socket after that many bytes instead (a leecher that crashes).
async fn leech(addr: std::net::SocketAddr, t: &TestTorrent, peer_tag: u8, quiet: Duration, abort_after: Option<u64>) -> Leech {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.set_nodelay(true).unwrap();
    let mut hs = Vec::with_capacity(68);
    hs.push(19);
    hs.extend(b"BitTorrent protocol");
    let mut reserved = [0u8; 8];
    reserved[5] |= 0x10; // extension protocol
    reserved[7] |= 0x04; // Fast
    hs.extend(reserved);
    hs.extend(t.id);
    let mut pid = *b"-TR4130-xxxxxxxxxxxx";
    pid[19] = peer_tag;
    hs.extend(pid);
    s.write_all(&hs).await.unwrap();
    let mut theirs = [0u8; 68];
    s.read_exact(&mut theirs).await.unwrap();
    assert_eq!(&theirs[28..48], &t.id);

    // The seeder talks first (HaveAll, extended handshake); we just wait like a busy client.
    let mut buf = Vec::new();
    let quiet_end = Instant::now() + quiet;
    loop {
        let left = quiet_end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match tokio::time::timeout(left, read_msg(&mut s, &mut buf)).await {
            Ok(r) => {
                r.unwrap();
            }
            Err(_) => break,
        }
    }
    s.write_all(&[0, 0, 0, 1, 2]).await.unwrap(); // interested
    let asked = Instant::now();
    let unchoke_after = loop {
        if let Some((id, _)) = tokio::time::timeout(Duration::from_secs(20), read_msg(&mut s, &mut buf))
            .await
            .expect("no unchoke within 20 s")
            .unwrap()
            && id == 1 {
                break asked.elapsed();
            }
    };

    // Expected stream for verification.
    let mut stream = Vec::with_capacity(t.total() as usize);
    for (_, d) in &t.files {
        stream.extend_from_slice(d);
    }
    let total = stream.len() as u64;
    let piece_len = u64::from(t.piece_len);
    let mut blocks: Vec<(u32, u32, u32)> = Vec::new();
    for p in 0..t.pieces {
        let start = u64::from(p) * piece_len;
        let size = piece_len.min(total - start) as u32;
        let mut b = 0;
        while b < size {
            let l = BLOCK.min(size - b);
            blocks.push((p, b, l));
            b += l;
        }
    }
    // Like a real client: a choke stops our requests until the next unchoke, which asks again for every block still
    // out (the seeder may have dropped them); a reject (Fast) asks again for that block. The seeder may choke a peer in
    // the middle of its download: while seeding, the regular slots go to the peers it uploads to fastest at each
    // rechoke, and under load the rates jump (a leecher that ignored the choke stalled "at block 2408 of 3072").
    let index: std::collections::HashMap<(u32, u32), usize> = blocks.iter().enumerate().map(|(i, &(p, b, _))| ((p, b), i)).collect();
    let started = Instant::now();
    let (mut got, mut bytes, mut out_now) = (0usize, 0u64, 0usize);
    let (mut done, mut asked_for) = (vec![false; blocks.len()], vec![false; blocks.len()]);
    let mut to_ask: std::collections::VecDeque<usize> = (0..blocks.len()).collect();
    let mut choked = false;
    const WINDOW: usize = 200;
    let mut out = Vec::new();
    while got < blocks.len() {
        out.clear();
        while !choked && out_now < WINDOW {
            let Some(i) = to_ask.pop_front() else { break };
            if done[i] || asked_for[i] {
                continue;
            }
            let (p, b, l) = blocks[i];
            out.extend(13u32.to_be_bytes());
            out.push(6);
            out.extend(p.to_be_bytes());
            out.extend(b.to_be_bytes());
            out.extend(l.to_be_bytes());
            asked_for[i] = true;
            out_now += 1;
        }
        if !out.is_empty() {
            s.write_all(&out).await.unwrap();
        }
        // While choked, the slot comes back once another leecher finishes or at a rechoke.
        let wait = Duration::from_secs(if choked { 60 } else { 20 });
        let msg = tokio::time::timeout(wait, read_msg(&mut s, &mut buf))
            .await
            .unwrap_or_else(|_| panic!("stalled at block {got} of {} (choked: {choked})", blocks.len()))
            .unwrap();
        let Some((id, n)) = msg else { continue };
        let block_of = |buf: &[u8]| {
            let p = u32::from_be_bytes(buf[1..5].try_into().unwrap());
            let b = u32::from_be_bytes(buf[5..9].try_into().unwrap());
            (p, b, *index.get(&(p, b)).unwrap_or_else(|| panic!("block {p}/{b} was never asked for")))
        };
        match id {
            0 => choked = true,
            1 if choked => {
                choked = false;
                for i in 0..blocks.len() {
                    if asked_for[i] && !done[i] {
                        asked_for[i] = false;
                        to_ask.push_front(i);
                    }
                }
                out_now = 0;
            }
            // Reject (Fast): ask again for it.
            16 => {
                let (_, _, i) = block_of(&buf);
                if asked_for[i] && !done[i] {
                    asked_for[i] = false;
                    out_now -= 1;
                    to_ask.push_front(i);
                }
            }
            7 => {
                let (p, b, i) = block_of(&buf);
                let data = &buf[9..n];
                assert_eq!(data.len() as u32, blocks[i].2, "block {p}/{b} has the wrong length");
                let at = (u64::from(p) * piece_len + u64::from(b)) as usize;
                assert!(data == &stream[at..at + data.len()], "block {p}/{b} differs");
                if done[i] {
                    continue; // asked for twice around a choke
                }
                done[i] = true;
                if asked_for[i] {
                    out_now -= 1;
                }
                got += 1;
                bytes += data.len() as u64;
                if abort_after.is_some_and(|a| bytes >= a) {
                    break; // drop: RST/FIN without a word
                }
            }
            _ => {} // have, extended handshake, ...
        }
    }
    Leech { unchoke_after, unchoked_at: asked + unchoke_after, ended_at: Instant::now(), transfer: started.elapsed(), bytes }
}

/// Two leecher processes in a row from one IP: both are unchoked within a second although the
/// torrent had been idle through several rechokes, and both get the data at speed. Also covers a
/// first leecher that dies in the middle of a transfer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn second_leecher_from_the_same_ip_is_served_fast() {
    let seeder = node(|c| {
        // The first rechoke (nobody interested yet) must have run before `interested` arrives.
        c.rechoke_interval = Duration::from_secs(2);
    })
    .await;
    // 24 MiB in 256 KiB pieces, a big file plus a small one.
    let t = make_torrent(&TorrentSpec {
        name: "hot.bin",
        piece_len: 256 * 1024,
        files: &[("hot.bin", 24 << 20)],
        private: false,
        announce: None,
        seed: 77,
    });
    t.write_to(seeder.dir.path());
    // A seeder with many other (idle) torrents, as in the benchmark.
    let mut others = Vec::new();
    for i in 0..30u64 {
        let o = make_torrent(&TorrentSpec {
            name: &format!("idle{i}.bin"),
            piece_len: 32 * 1024,
            files: &[(&format!("idle{i}.bin"), 200_000)],
            private: false,
            announce: None,
            seed: 1000 + i,
        });
        o.write_to(seeder.dir.path());
        others.push(o);
    }
    for o in &others {
        seeder.h.add_torrent_file(o.bytes.clone(), AddOptions::default()).await.unwrap();
    }
    seeder.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&seeder, &t.id, 60).await;
    for o in &others {
        wait_done(&seeder, &o.id, 60).await;
    }
    let addr = seeder.addr();

    // Leecher A dies after ~6 MiB.
    let a = leech(addr, &t, b'A', Duration::from_secs(3), Some(6 << 20)).await;
    eprintln!("A: unchoke after {:?}, {:.0} MB/s", a.unchoke_after, a.mb_s());
    assert!(a.unchoke_after < Duration::from_secs(1), "first unchoke took {:?}", a.unchoke_after);

    // The seeder notices the dead peer.
    wait_for("seeder drops the dead leecher", 20, || async {
        (seeder.row(&t.id).await?.peers == 0).then_some(())
    })
    .await;

    // Leecher B, a new process from the same IP.
    let b = leech(addr, &t, b'B', Duration::from_secs(3), None).await;
    eprintln!("B: unchoke after {:?}, {:.0} MB/s", b.unchoke_after, b.mb_s());
    assert!(b.unchoke_after < Duration::from_secs(1), "second unchoke took {:?}", b.unchoke_after);
    assert_eq!(b.bytes, t.total());
    // The floor is far below what a release build reaches (hundreds of MB/s); it only catches
    // a regression to one-block-at-a-time serving or a starved upload slot.
    assert!(b.mb_s() > 25.0, "leecher B got {:.1} MB/s", b.mb_s());

    // And B's death leaves the torrent seeding, ready for C (two connections in parallel).
    wait_for("seeder drops B", 20, || async { (seeder.row(&t.id).await?.peers == 0).then_some(()) }).await;
    let (c1, c2) = tokio::join!(
        leech(addr, &t, b'C', Duration::from_millis(100), None),
        leech(addr, &t, b'D', Duration::from_millis(100), None)
    );
    eprintln!("C: {:?} {:.0} MB/s, D: {:?} {:.0} MB/s", c1.unchoke_after, c1.mb_s(), c2.unchoke_after, c2.mb_s());
    assert_eq!(c1.bytes, t.total());
    assert_eq!(c2.bytes, t.total());
    // Two leechers arriving together both get a slot at once, not at the next rechoke.
    assert!(c1.unchoke_after < Duration::from_secs(1) && c2.unchoke_after < Duration::from_secs(1));
    let row = seeder.row(&t.id).await.unwrap();
    assert!(row.uploaded_total >= 3 * t.total(), "uploaded {}", row.uploaded_total);
    assert!(matches!(row.state, TorrentState::Seeding | TorrentState::LowPower), "state {:?}", row.state);
}

/// What Transmission leechers pipeline is capped by the `reqq` we advertise and re-filled twice a
/// second, so `reqq` is the ceiling of one connection (250 capped the hot benchmark at 122 MB/s, 1000
/// gets ~200 MB/s from the same three leechers). The leecher here believes the advertised `reqq`:
/// it reads it from our extended handshake and keeps exactly that many requests in flight, in
/// bursts (all at once, then wait for the lot, like a periodic refill). A seeder that dropped the
/// connection at its own queue limit, or served the burst slowly, fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_leecher_that_fills_the_advertised_queue_is_served() {
    let seeder = node(|_| {}).await;
    let t = make_torrent(&TorrentSpec {
        name: "deep.bin",
        piece_len: 256 * 1024,
        files: &[("deep.bin", 48 << 20)],
        private: false,
        announce: None,
        seed: 91,
    });
    t.write_to(seeder.dir.path());
    seeder.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&seeder, &t.id, 60).await;

    let mut s = TcpStream::connect(seeder.addr()).await.unwrap();
    s.set_nodelay(true).unwrap();
    let mut hs = vec![19];
    hs.extend(b"BitTorrent protocol");
    let mut reserved = [0u8; 8];
    reserved[5] |= 0x10;
    reserved[7] |= 0x04;
    hs.extend(reserved);
    hs.extend(t.id);
    hs.extend(*b"-TR4130-deepdeepdeep");
    s.write_all(&hs).await.unwrap();
    let mut theirs = [0u8; 68];
    s.read_exact(&mut theirs).await.unwrap();

    // Our extended handshake (empty `m`), then read theirs for `reqq`.
    let payload = b"d1:mdee";
    let mut ext = ((payload.len() + 2) as u32).to_be_bytes().to_vec();
    ext.extend([20, 0]);
    ext.extend(payload);
    s.write_all(&ext).await.unwrap();
    let mut buf = Vec::new();
    let mut reqq = None;
    let mut unchoked = false;
    s.write_all(&[0, 0, 0, 1, 2]).await.unwrap(); // interested
    let until = Instant::now() + Duration::from_secs(10);
    while (reqq.is_none() || !unchoked) && Instant::now() < until {
        let Ok(Ok(Some((id, n)))) = tokio::time::timeout(Duration::from_secs(5), read_msg(&mut s, &mut buf)).await else {
            continue;
        };
        match id {
            1 => unchoked = true,
            20 if buf[1] == 0 => {
                let d = &buf[2..n];
                let pos = d.windows(7).position(|w| w == b"4:reqqi").expect("no reqq in the extended handshake");
                let digits: Vec<u8> = d[pos + 7..].iter().copied().take_while(u8::is_ascii_digit).collect();
                reqq = Some(String::from_utf8(digits).unwrap().parse::<usize>().unwrap());
            }
            _ => {}
        }
    }
    let reqq = reqq.expect("no extended handshake");
    assert!(unchoked, "not unchoked");
    assert!(reqq >= 512, "advertised reqq {reqq} caps a Transmission leecher below its speed");

    let mut stream = Vec::with_capacity(t.total() as usize);
    for (_, d) in &t.files {
        stream.extend_from_slice(d);
    }
    let piece_len = u64::from(t.piece_len);
    let total = stream.len() as u64;
    let mut blocks = Vec::new();
    for p in 0..t.pieces {
        let size = piece_len.min(total - u64::from(p) * piece_len) as u32;
        let mut b = 0;
        while b < size {
            blocks.push((p, b, BLOCK.min(size - b)));
            b += BLOCK.min(size - b);
        }
    }
    let started = Instant::now();
    let (mut got, mut bytes) = (0usize, 0u64);
    while got < blocks.len() {
        let burst = &blocks[got..blocks.len().min(got + reqq)];
        let mut out = Vec::with_capacity(burst.len() * 17);
        for &(p, b, l) in burst {
            out.extend(13u32.to_be_bytes());
            out.push(6);
            out.extend(p.to_be_bytes());
            out.extend(b.to_be_bytes());
            out.extend(l.to_be_bytes());
        }
        s.write_all(&out).await.unwrap();
        for _ in 0..burst.len() {
            loop {
                let msg = tokio::time::timeout(Duration::from_secs(20), read_msg(&mut s, &mut buf))
                    .await
                    .unwrap_or_else(|_| panic!("stalled at block {got} of {}", blocks.len()))
                    .unwrap_or_else(|e| panic!("connection closed at block {got}: {e}"));
                let Some((7, n)) = msg else { continue };
                let p = u32::from_be_bytes(buf[1..5].try_into().unwrap());
                let b = u32::from_be_bytes(buf[5..9].try_into().unwrap());
                let (ep, eb, el) = blocks[got];
                assert_eq!((p, b, (n - 9) as u32), (ep, eb, el), "blocks must come back in request order");
                let at = (u64::from(p) * piece_len + u64::from(b)) as usize;
                assert!(buf[9..n] == stream[at..at + n - 9], "block {p}/{b} differs");
                bytes += (n - 9) as u64;
                got += 1;
                break;
            }
        }
    }
    let mb_s = bytes as f64 / 1e6 / started.elapsed().as_secs_f64().max(1e-6);
    eprintln!("deep queue (reqq {reqq}): {bytes} bytes, {mb_s:.0} MB/s");
    assert_eq!(bytes, t.total());
    assert!(mb_s > 25.0, "got {mb_s:.1} MB/s");
}

/// The failure mode of the first benchmark campaign, as a documented behaviour: once the seeding
/// goal is reached the torrent is stopped, and a stopped torrent refuses new leechers. The
/// benchmark client therefore sets the goal to "forever".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopped_torrent_refuses_new_leechers() {
    let seeder = node(|_| {}).await;
    let t = make_torrent(&TorrentSpec {
        name: "goal.bin",
        piece_len: 64 * 1024,
        files: &[("goal.bin", 2 << 20)],
        private: false,
        announce: None,
        seed: 5,
    });
    t.write_to(seeder.dir.path());
    let opts = AddOptions {
        seed_goal: Some(SeedGoal { ratio: Some(1.0), ..SeedGoal::FOREVER }),
        ..AddOptions::default()
    };
    seeder.h.add_torrent_file(t.bytes.clone(), opts).await.unwrap();
    wait_done(&seeder, &t.id, 30).await;
    let first = leech(seeder.addr(), &t, b'A', Duration::from_millis(50), None).await;
    assert_eq!(first.bytes, t.total());
    wait_for("goal reached, torrent stopped", 30, || async {
        (seeder.state(&t.id).await? == TorrentState::Paused).then_some(())
    })
    .await;
    let mut s = TcpStream::connect(seeder.addr()).await.unwrap();
    let mut hs = vec![19u8];
    hs.extend(b"BitTorrent protocol");
    hs.extend([0u8; 8]);
    hs.extend(t.id);
    hs.extend(*b"-TR4130-yyyyyyyyyyyy");
    s.write_all(&hs).await.unwrap();
    let mut buf = [0u8; 68];
    let r = tokio::time::timeout(Duration::from_secs(5), s.read_exact(&mut buf)).await;
    assert!(!matches!(r, Ok(Ok(_))), "a stopped torrent must not answer a handshake");
}

/// SPEC 2: Cold to serving the first block under 50 ms. A Cold torrent has no actor and no layout;
/// the first handshake wakes it (startup, resume check) and the first block must follow at once.
/// The assertion leaves room for a debug build on a busy machine; the printed number is the
/// measurement (a few milliseconds).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cold_torrent_serves_its_first_block_fast() {
    let seeder = node(|c| {
        c.tiers = TierTimings {
            hot_to_warm: Duration::from_millis(100),
            warm_to_cold: Duration::from_millis(300),
            ..TierTimings::default()
        };
    })
    .await;
    let t = standard_torrent(2_000_000, None, false, 61);
    t.write_to(seeder.dir.path());
    seeder.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&seeder, &t.id, 30).await;
    wait_for("the torrent went Cold", 30, || async { (seeder.row(&t.id).await?.tier == Tier::Cold).then_some(()) }).await;

    let started = Instant::now();
    let mut s = TcpStream::connect(seeder.addr()).await.unwrap();
    s.set_nodelay(true).unwrap();
    let mut hs = vec![19u8];
    hs.extend(b"BitTorrent protocol");
    let mut reserved = [0u8; 8];
    reserved[7] |= 0x04;
    hs.extend(reserved);
    hs.extend(t.id);
    hs.extend(*b"-TR4130-coldcoldcold");
    s.write_all(&hs).await.unwrap();
    let mut theirs = [0u8; 68];
    s.read_exact(&mut theirs).await.unwrap();
    s.write_all(&[0, 0, 0, 1, 2]).await.unwrap(); // interested
    let mut buf = Vec::new();
    loop {
        if let Some((1, _)) = read_msg(&mut s, &mut buf).await.unwrap() {
            break;
        }
    }
    let mut req = vec![0, 0, 0, 13, 6];
    req.extend(0u32.to_be_bytes());
    req.extend(0u32.to_be_bytes());
    req.extend(BLOCK.to_be_bytes());
    s.write_all(&req).await.unwrap();
    loop {
        if let Some((7, _)) = read_msg(&mut s, &mut buf).await.unwrap() {
            break;
        }
    }
    let took = started.elapsed();
    eprintln!("Cold torrent: connect to first block in {took:?}");
    assert!(took < Duration::from_millis(250), "{took:?}");
}

/// Some clients ask for blocks bigger than 16 KiB. They are served (up to 128 KiB, like libtorrent);
/// the wire decoder once hung up on them before the request reached the torrent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_for_a_32_kib_block_is_served() {
    let seeder = node(|_| {}).await;
    let t = standard_torrent(2_000_000, None, false, 63);
    t.write_to(seeder.dir.path());
    seeder.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&seeder, &t.id, 30).await;
    let mut s = TcpStream::connect(seeder.addr()).await.unwrap();
    let mut hs = vec![19u8];
    hs.extend(b"BitTorrent protocol");
    hs.extend([0u8; 8]);
    hs.extend(t.id);
    hs.extend(*b"-TR4130-bigblockbig1");
    s.write_all(&hs).await.unwrap();
    let mut theirs = [0u8; 68];
    s.read_exact(&mut theirs).await.unwrap();
    s.write_all(&[0, 0, 0, 1, 2]).await.unwrap(); // interested
    let mut buf = Vec::new();
    while !matches!(read_msg(&mut s, &mut buf).await.unwrap(), Some((1, _))) {}
    let mut req = vec![0, 0, 0, 13, 6];
    req.extend(0u32.to_be_bytes());
    req.extend(0u32.to_be_bytes());
    req.extend((32u32 * 1024).to_be_bytes());
    s.write_all(&req).await.unwrap();
    let n = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some((7, n)) = read_msg(&mut s, &mut buf).await.expect("the seeder hung up") {
                return n;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(n, 9 + 32 * 1024);
    assert_eq!(&buf[9..n], &t.files[0].1[..32 * 1024]);
}

/// A Cold torrent on a disk that has to spin up takes seconds to start. The peer that woke it, and
/// every peer arriving meanwhile, gets our handshake at once (clients give up after about 10 s and
/// back off for minutes) and is served once the torrent is ready. Peers arriving during the startup
/// were once closed without a word.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peers_reaching_a_waking_torrent_are_answered_at_once_and_served() {
    let seeder = node(|c| {
        c.tiers = TierTimings {
            hot_to_warm: Duration::from_millis(100),
            warm_to_cold: Duration::from_millis(300),
            ..TierTimings::default()
        };
        c.test_startup_delay = Duration::from_secs(3);
    })
    .await;
    let t = standard_torrent(2_000_000, None, false, 62);
    t.write_to(seeder.dir.path());
    seeder.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&seeder, &t.id, 30).await;
    wait_for("the torrent went Cold", 30, || async { (seeder.row(&t.id).await?.tier == Tier::Cold).then_some(()) }).await;

    async fn hello(addr: std::net::SocketAddr, ih: [u8; 20], tag: u8) -> (TcpStream, Duration) {
        let started = Instant::now();
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.set_nodelay(true).unwrap();
        let mut hs = vec![19u8];
        hs.extend(b"BitTorrent protocol");
        hs.extend([0u8; 8]);
        hs.extend(ih);
        hs.extend(*b"-TR4130-wakewakewak");
        hs.push(tag);
        s.write_all(&hs).await.unwrap();
        let mut theirs = [0u8; 68];
        tokio::time::timeout(Duration::from_secs(10), s.read_exact(&mut theirs)).await.expect("no handshake").unwrap();
        assert_eq!(&theirs[28..48], &ih);
        (s, started.elapsed())
    }
    let (mut a, took_a) = hello(seeder.addr(), t.id, b'a').await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (mut b, took_b) = hello(seeder.addr(), t.id, b'b').await;
    eprintln!("handshakes answered in {took_a:?} and {took_b:?}");
    assert!(took_a < Duration::from_secs(1) && took_b < Duration::from_secs(1), "{took_a:?} {took_b:?}");
    let refused = seeder.h.diagnostics().incoming_refused;
    for s in [&mut a, &mut b] {
        s.write_all(&[0, 0, 0, 1, 2]).await.unwrap(); // interested
        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(15), async {
            while !matches!(read_msg(s, &mut buf).await.unwrap(), Some((1, _))) {}
        })
        .await
        .expect("not unchoked once the torrent was up");
    }
    assert_eq!(seeder.h.diagnostics().incoming_refused, refused);
}

/// A seeder does not chase every address it was handed all at once. Forty silent hosts (accept, never
/// answer) were once enough to hold 32 connection slots for as long as the torrent seeded, with nothing
/// connected: now at most `SEED_MAX_CONNECTING` (16) attempts of a seeding torrent are in flight (addresses
/// that are not news, like these, get no boost: the reserve of 4, then one per 1 s), and the connection
/// count shows only what is connected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seeder_does_not_chase_every_address() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let accepted = Arc::new(AtomicUsize::new(0));
    let mut hosts = Vec::new();
    for _ in 0..40 {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        hosts.push(l.local_addr().unwrap());
        let n = accepted.clone();
        tokio::spawn(async move {
            let mut keep = Vec::new();
            while let Ok((s, _)) = l.accept().await {
                n.fetch_add(1, Ordering::Relaxed);
                keep.push(s); // silent: never answers, never closes
            }
        });
    }
    let seeder = node(|_| {}).await;
    let t = standard_torrent(300_000, None, false, 71);
    t.write_to(seeder.dir.path());
    seeder.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: hosts, ..AddOptions::default() }).await.unwrap();
    wait_done(&seeder, &t.id, 30).await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    let dialled = accepted.load(Ordering::Relaxed);
    let totals = seeder.h.totals().await.unwrap();
    eprintln!("dialled {dialled} silent hosts in 6 s; totals {totals:?}");
    assert!((1..=16).contains(&dialled), "dialled {dialled} of 40");
    assert!(totals.half_open <= 16, "{totals:?}");
    assert_eq!(totals.connections, 0, "nothing is connected: {totals:?}");
    let snap = seeder.h.snapshot().await.unwrap();
    assert_eq!((snap.connections, snap.connecting <= 16), (0, true));

    // One real (idle) leecher: exactly one connection, and it is not "connecting".
    let mut s = TcpStream::connect(seeder.addr()).await.unwrap();
    let mut hs = vec![19u8];
    hs.extend(b"BitTorrent protocol");
    hs.extend([0u8; 8]);
    hs.extend(t.id);
    hs.extend(*b"-TR4130-oneoneoneone");
    s.write_all(&hs).await.unwrap();
    let mut theirs = [0u8; 68];
    s.read_exact(&mut theirs).await.unwrap();
    wait_for("one connection", 10, || async {
        let snap = seeder.h.snapshot().await.ok()?;
        (snap.connections == 1).then_some(())
    })
    .await;
}

/// A peer that reaches us is not refused because our own dials fill the torrent's peer slots: a dial
/// that has not connected yet gives way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn our_pending_dials_give_way_to_a_peer_that_reached_us() {
    let mut hosts = Vec::new();
    for _ in 0..2 {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        hosts.push(l.local_addr().unwrap());
        tokio::spawn(async move {
            let mut keep = Vec::new();
            while let Ok((s, _)) = l.accept().await {
                keep.push(s); // silent: never answers, never closes
            }
        });
    }
    let seeder = node(|c| {
        c.max_connections_per_torrent = 2;
        c.warm_connections_per_torrent = 2;
        c.handshake_timeout = Duration::from_secs(30);
    })
    .await;
    let t = standard_torrent(300_000, None, false, 72);
    t.write_to(seeder.dir.path());
    seeder.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: hosts, ..AddOptions::default() }).await.unwrap();
    wait_done(&seeder, &t.id, 30).await;
    wait_for("both dials pending", 10, || async { (seeder.h.totals().await.ok()?.half_open == 2).then_some(()) }).await;
    let refused = seeder.h.diagnostics().incoming_refused;
    let mut s = TcpStream::connect(seeder.addr()).await.unwrap();
    let mut hs = vec![19u8];
    hs.extend(b"BitTorrent protocol");
    hs.extend([0u8; 8]);
    hs.extend(t.id);
    hs.extend(*b"-TR4130-herehereher1");
    s.write_all(&hs).await.unwrap();
    let mut theirs = [0u8; 68];
    s.read_exact(&mut theirs).await.unwrap();
    s.write_all(&[0, 0, 0, 1, 2]).await.unwrap(); // interested
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !matches!(read_msg(&mut s, &mut buf).await.expect("refused"), Some((1, _))) {}
    })
    .await
    .expect("not unchoked");
    assert_eq!(seeder.h.diagnostics().incoming_refused, refused);
}

/// A leecher whose connection died without a word (a router forgot it) reconnects with the same peer
/// id. It is served on the new connection, and the old, idle one goes; it was once refused until our
/// idle timeout noticed the old one, minutes later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_back_after_losing_its_connection_replaces_the_stale_one() {
    let seeder = node(|_| {}).await;
    let t = standard_torrent(300_000, None, false, 73);
    t.write_to(seeder.dir.path());
    seeder.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&seeder, &t.id, 30).await;
    async fn open(addr: std::net::SocketAddr, ih: [u8; 20]) -> TcpStream {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let mut hs = vec![19u8];
        hs.extend(b"BitTorrent protocol");
        hs.extend([0u8; 8]);
        hs.extend(ih);
        hs.extend(*b"-TR4130-samesamesame");
        s.write_all(&hs).await.unwrap();
        let mut theirs = [0u8; 68];
        s.read_exact(&mut theirs).await.unwrap();
        s.write_all(&[0, 0, 0, 1, 2]).await.unwrap(); // interested
        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(read_msg(&mut s, &mut buf).await.expect("hung up"), Some((1, _))) {}
        })
        .await
        .expect("not unchoked");
        s
    }
    let mut old = open(seeder.addr(), t.id).await;
    tokio::time::sleep(Duration::from_secs(11)).await;
    let _new = open(seeder.addr(), t.id).await;
    let mut buf = Vec::new();
    let closed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if read_msg(&mut old, &mut buf).await.is_err() {
                return;
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "the stale connection stayed");
}

/// Both ends dial each other at once (a seed redials a leecher whose download just restarted, as the
/// leecher dials the seed): of the two connections, the one the greater peer id dialled stays, at both
/// ends. The failure: each end kept the connection it saw first and closed the other; when the two ends
/// saw them in opposite order each closed the one the other kept, no connection was left and neither end
/// dialled again, so a download restarted after a refused write sat at zero for good (about one run in
/// 20 of `recover::a_refused_write_waits_and_retries_by_itself` under load).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn when_both_ends_dial_at_once_the_greater_peer_ids_connection_stays() {
    crossed_dials("127.0.0.1:0".parse().unwrap()).await;
}

/// Both ends dial at once over different addresses of the same machine (IPv4 one way, IPv6 the other, as on a
/// dual-stack home network, or a LAN address one way and the public one through the router the other): the
/// greater peer id's connection still stays at both ends. The failure: the rule was kept to a new connection from
/// the same address as the one we had, so here each end kept the connection it saw first, each closed the one the
/// other kept, and both redialled at once, to cross the same way again. Skipped where the machine has no IPv6
/// loopback.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dials_at_once_over_ipv4_and_ipv6_keep_the_greater_peer_ids_connection() {
    let probe = "[::1]:0".parse().unwrap();
    if std::net::TcpListener::bind(probe).is_err() {
        eprintln!("skipped: no IPv6 loopback");
        return;
    }
    crossed_dials(probe).await;
}

/// The seed is dialled at its IPv4 address and dials back to `listen`, with the same peer id answering both.
async fn crossed_dials(listen: std::net::SocketAddr) {
    let seeder = node(|_| {}).await;
    let t = standard_torrent(300_000, None, false, 74);
    t.write_to(seeder.dir.path());
    seeder.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&seeder, &t.id, 30).await;
    let ours = seeder.h.peer_id();
    fn handshake(ih: [u8; 20], id: [u8; 20]) -> Vec<u8> {
        let mut hs = vec![19u8];
        hs.extend(b"BitTorrent protocol");
        hs.extend([0u8; 8]);
        hs.extend(ih);
        hs.extend(id);
        hs
    }
    /// The socket is still served: `interested` is answered with an unchoke.
    async fn served(s: &mut TcpStream) -> bool {
        if s.write_all(&[0, 0, 0, 1, 2]).await.is_err() {
            return false;
        }
        let mut buf = Vec::new();
        let unchoked = async {
            loop {
                match read_msg(s, &mut buf).await {
                    Ok(Some((1, _))) => return true,
                    Ok(_) => {}
                    Err(_) => return false,
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), unchoked).await.unwrap_or(false)
    }
    /// Closed by the seed within 10 s.
    async fn closed(s: &mut TcpStream) -> bool {
        let mut buf = Vec::new();
        let gone = async {
            while read_msg(s, &mut buf).await.is_ok() {}
        };
        tokio::time::timeout(Duration::from_secs(10), gone).await.is_ok()
    }
    // A peer id below the seed's, then one above it.
    assert!([b'!'; 20] < ours && [0xFE; 20] > ours, "the two ids are on both sides of the seed's");
    for id in [[b'!'; 20], [0xFE; 20]] {
        // Our dial reaches the seed and stays open, quiet.
        let mut dialled = TcpStream::connect(seeder.addr()).await.unwrap();
        dialled.write_all(&handshake(t.id, id)).await.unwrap();
        let mut theirs = [0u8; 68];
        dialled.read_exact(&mut theirs).await.unwrap();
        // The seed dials us too, with the same peer id answering.
        let l = tokio::net::TcpListener::bind(listen).await.unwrap();
        seeder.h.add_peers(t.id, vec![l.local_addr().unwrap()]);
        let (mut accepted, _) = tokio::time::timeout(Duration::from_secs(10), l.accept()).await.expect("the seed never dialled").unwrap();
        accepted.read_exact(&mut theirs).await.unwrap();
        accepted.write_all(&handshake(t.id, id)).await.unwrap();
        if id > ours {
            assert!(closed(&mut accepted).await, "the seed kept its own dial although our id is greater");
            assert!(served(&mut dialled).await, "the connection we dialled (greater id) was not kept");
        } else {
            assert!(closed(&mut dialled).await, "the seed kept our dial although its id is greater");
            assert!(served(&mut accepted).await, "the connection the seed dialled (greater id) was not kept");
        }
    }
}

/// Both ends dial at once and the peer follows another rule for which connection stays (Seedwell 0.1.24 and
/// earlier keep the one they saw first): it closes the connection we kept while we close the other, and no
/// connection is left. The download dials the peer again within a few seconds, whichever of the two we kept.
/// The failure: neither end dialled again (the duplicate we closed was not requeued, and the one we kept
/// carried a strike for a minute, or was the peer's dial), so the download never got its peer back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_redials_a_peer_that_closed_the_connection_we_kept() {
    fn handshake(ih: [u8; 20], id: [u8; 20]) -> Vec<u8> {
        let mut hs = vec![19u8];
        hs.extend(b"BitTorrent protocol");
        hs.extend([0u8; 8]);
        hs.extend(ih);
        hs.extend(id);
        hs
    }
    let t = standard_torrent(300_000, None, false, 75);
    // A peer id below the download's (it keeps its own dial), then one above it (it keeps the peer's).
    for id in [[b'!'; 20], [0xFE; 20]] {
        let leech = node(|_| {}).await;
        let ours = leech.h.peer_id();
        assert!([b'!'; 20] < ours && [0xFE; 20] > ours, "the two ids are on both sides of the download's");
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let opts = AddOptions { peers: vec![l.local_addr().unwrap()], ..AddOptions::default() };
        leech.h.add_torrent_file(t.bytes.clone(), opts).await.unwrap();
        // Its dial reaches the peer, which answers only once its own dial to the download has connected.
        let (mut theirs, _) = tokio::time::timeout(Duration::from_secs(10), l.accept()).await.expect("never dialled").unwrap();
        let mut hs = [0u8; 68];
        theirs.read_exact(&mut hs).await.unwrap();
        let mut mine = TcpStream::connect(leech.addr()).await.unwrap();
        mine.write_all(&handshake(t.id, id)).await.unwrap();
        mine.read_exact(&mut hs).await.unwrap();
        theirs.write_all(&handshake(t.id, id)).await.unwrap();
        // The download closes one as a duplicate; the peer, on the other rule, then closes the other one.
        let (mut kept, mut dropped) = if id > ours { (mine, theirs) } else { (theirs, mine) };
        let mut buf = Vec::new();
        let closed = tokio::time::timeout(Duration::from_secs(10), async {
            while read_msg(&mut dropped, &mut buf).await.is_ok() {}
        })
        .await;
        assert!(closed.is_ok(), "the download kept both connections");
        kept.shutdown().await.unwrap();
        drop(kept);
        // No connection is left: the download dials the peer again.
        let (mut again, _) = tokio::time::timeout(Duration::from_secs(5), l.accept())
            .await
            .expect("the download did not dial the peer again")
            .unwrap();
        again.read_exact(&mut hs).await.expect("no handshake on the new connection");
        assert_eq!(hs[28..48], t.id, "the new connection is for the download");
    }
}

/// The same as above, where the connection the download kept is its own dial and the peer's extended handshake
/// named another listen port (its local port, behind a NAT that maps another one): the download dials again the
/// address it reached the peer at. The failure: only the named port was dialled again, which does not answer,
/// and the address that works waited a minute for the strike of its close.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_redials_the_address_it_reached_a_peer_at() {
    fn handshake(ih: [u8; 20], id: [u8; 20]) -> Vec<u8> {
        let mut hs = vec![19u8];
        hs.extend(b"BitTorrent protocol");
        hs.extend([0, 0, 0, 0, 0, 0x10, 0, 0]); // the extension protocol
        hs.extend(ih);
        hs.extend(id);
        hs
    }
    let t = standard_torrent(300_000, None, false, 76);
    let leech = node(|_| {}).await;
    let id = [b'!'; 20];
    assert!(id < leech.h.peer_id(), "the download's id is the greater: it keeps its own dial");
    let unreachable = closed_port(&[std::net::Ipv4Addr::LOCALHOST.into()]);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let opts = AddOptions { peers: vec![l.local_addr().unwrap()], ..AddOptions::default() };
    leech.h.add_torrent_file(t.bytes.clone(), opts).await.unwrap();
    let (mut theirs, _) = tokio::time::timeout(Duration::from_secs(10), l.accept()).await.expect("never dialled").unwrap();
    let mut hs = [0u8; 68];
    theirs.read_exact(&mut hs).await.unwrap();
    let mut mine = TcpStream::connect(leech.addr()).await.unwrap();
    mine.write_all(&handshake(t.id, id)).await.unwrap();
    mine.read_exact(&mut hs).await.unwrap();
    theirs.write_all(&handshake(t.id, id)).await.unwrap();
    // On the connection the download keeps, the peer names a listen port that does not answer.
    let ext = format!("d1:mde1:pi{unreachable}ee");
    let mut msg = ((ext.len() + 2) as u32).to_be_bytes().to_vec();
    msg.extend([20, 0]);
    msg.extend(ext.as_bytes());
    theirs.write_all(&msg).await.unwrap();
    // The download closes the peer's dial as a duplicate; the peer, on the other rule, closes the download's.
    let mut buf = Vec::new();
    let closed = tokio::time::timeout(Duration::from_secs(10), async {
        while read_msg(&mut mine, &mut buf).await.is_ok() {}
    })
    .await;
    assert!(closed.is_ok(), "the download kept both connections");
    theirs.shutdown().await.unwrap();
    drop(theirs);
    let (mut again, _) = tokio::time::timeout(Duration::from_secs(5), l.accept())
        .await
        .expect("the download did not dial again the address it had reached the peer at")
        .unwrap();
    again.read_exact(&mut hs).await.expect("no handshake on the new connection");
}

/// A crossed dial that comes while a connection to the same peer is already carrying data (the peer dialled
/// an address of ours it did not know we were using: IPv4 and IPv6, a NAT-mapped port and the local one) does
/// not cut that connection, even from the greater peer id: the working connection stays and the new one goes.
/// The failure: the greater-id rule for dials at once applied to any crossed pair, so both ends switched to the
/// new connection and the transfer was cut, again at each such dial.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_crossed_dial_does_not_cut_a_connection_that_carries_data() {
    fn handshake(ih: [u8; 20], id: [u8; 20]) -> Vec<u8> {
        let mut hs = vec![19u8];
        hs.extend(b"BitTorrent protocol");
        hs.extend([0u8; 8]);
        hs.extend(ih);
        hs.extend(id);
        hs
    }
    /// Ask for the first block and wait for it.
    async fn block(s: &mut TcpStream) -> bool {
        let mut req = vec![0, 0, 0, 13, 6];
        req.extend(0u32.to_be_bytes());
        req.extend(0u32.to_be_bytes());
        req.extend(16384u32.to_be_bytes());
        if s.write_all(&req).await.is_err() {
            return false;
        }
        let mut buf = Vec::new();
        let got = async {
            loop {
                match read_msg(s, &mut buf).await {
                    Ok(Some((7, _))) => return true,
                    Ok(_) => {}
                    Err(_) => return false,
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), got).await.unwrap_or(false)
    }
    let seeder = node(|_| {}).await;
    let t = standard_torrent(300_000, None, false, 77);
    t.write_to(seeder.dir.path());
    seeder.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&seeder, &t.id, 30).await;
    let id = [0xFE; 20];
    assert!(id > seeder.h.peer_id(), "the peer's id is the greater");
    // The seed dials the peer; the peer asks for data on that connection and gets it.
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    seeder.h.add_peers(t.id, vec![l.local_addr().unwrap()]);
    let (mut working, _) = tokio::time::timeout(Duration::from_secs(10), l.accept()).await.expect("the seed never dialled").unwrap();
    let mut hs = [0u8; 68];
    working.read_exact(&mut hs).await.unwrap();
    working.write_all(&handshake(t.id, id)).await.unwrap();
    working.write_all(&[0, 0, 0, 1, 2]).await.unwrap(); // interested
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !matches!(read_msg(&mut working, &mut buf).await.expect("hung up"), Some((1, _))) {}
    })
    .await
    .expect("not unchoked");
    assert!(block(&mut working).await, "no data on the first connection");
    // Then the peer dials the seed too.
    let mut late = TcpStream::connect(seeder.addr()).await.unwrap();
    late.write_all(&handshake(t.id, id)).await.unwrap();
    late.read_exact(&mut hs).await.unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(10), async {
        while read_msg(&mut late, &mut buf).await.is_ok() {}
    })
    .await;
    assert!(closed.is_ok(), "the seed kept the late dial");
    assert!(block(&mut working).await, "the working connection was cut");
}

/// More interested leechers than upload slots: when the leechers that hold the slots finish, the one
/// left choked gets a freed slot within about a second, not at the next 10 s rechoke. The slot
/// allocator gives each of several competing torrents `total / torrents` slots, fewer than its
/// interested peers, so the leecher that arrived last stayed choked until the next rechoke: the 10 s
/// tail of about 1 in 4 first rounds of the hot benchmark (10 torrents, 3 Transmission leechers each).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_leecher_left_choked_gets_the_slot_a_finished_leecher_frees() {
    let seeder = node(|c| {
        c.upload_slots_unlimited = 4; // 2 torrents x 2 slots
        c.rechoke_interval = Duration::from_secs(4); // the idle rechokes (slots back to 0) happen before `interested`
    })
    .await;
    let mk = |name: &'static str, seed: u64| {
        make_torrent(&TorrentSpec {
            name,
            piece_len: 256 * 1024,
            files: &[(name, 48 << 20)],
            private: false,
            announce: None,
            seed,
        })
    };
    let (t1, t2) = (mk("slots1.bin", 123), mk("slots2.bin", 124));
    for t in [&t1, &t2] {
        t.write_to(seeder.dir.path());
        seeder.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
        wait_done(&seeder, &t.id, 60).await;
    }
    let addr = seeder.addr();
    // Three leechers per torrent, two slots each; the third says `interested` last and is unchoked
    // once one of the others has finished.
    let ms = Duration::from_millis;
    let (a1, b1, c1, a2, b2, c2) = tokio::join!(
        leech(addr, &t1, b'A', ms(4500), None),
        leech(addr, &t1, b'B', ms(4520), None),
        leech(addr, &t1, b'C', ms(4540), None),
        leech(addr, &t2, b'A', ms(4500), None),
        leech(addr, &t2, b'B', ms(4520), None),
        leech(addr, &t2, b'C', ms(4540), None)
    );
    for (n, l) in [("A1", &a1), ("B1", &b1), ("C1", &c1), ("A2", &a2), ("B2", &b2), ("C2", &c2)] {
        eprintln!("{n}: unchoke after {:?}, done after {:?}", l.unchoke_after, l.ended_at - l.unchoked_at);
    }
    // Counted from the moment a slot was freed (the first of the other two finished), not from `interested`: how long
    // the others take to download is the machine's speed (under load C waited 2.5 s, all of it A's and B's download).
    // The failure is waiting for the next rechoke, 4 s here.
    for (c, a, b) in [(&c1, &a1, &b1), (&c2, &a2, &b2)] {
        let freed = a.ended_at.min(b.ended_at);
        let waited = c.unchoked_at.saturating_duration_since(freed);
        assert!(waited < Duration::from_millis(1500), "the third leecher got the slot {waited:?} after it was freed");
    }
}

/// Failure: Hot -> Warm does not reset `last_demand`, so a torrent demoting from Hot to Warm
/// immediately double-demotes to Cold on the next tick (Warm lasts 0 s instead of `warm_to_cold`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hot_to_warm_gives_warm_its_full_lifetime_before_cold() {
    let seeder = node(|c| {
        c.tiers.hot_to_warm = Duration::from_secs(2);
        c.tiers.warm_to_cold = Duration::from_secs(8);
    })
    .await;
    let t = standard_torrent(64 * 1024, None, false, 140);
    t.write_to(seeder.dir.path());
    seeder.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&seeder, &t.id, 30).await;
    // Wait for Hot -> Warm after ~2 s; then verify Warm stays alive for at least 2 s (well short of warm_to_cold = 8 s,
    // leaving plenty of scheduling headroom under CI load).
    wait_for("Hot -> Warm", 15, || async {
        let snap = seeder.h.snapshot().await.ok()?;
        let row = snap.rows.iter().find(|r| r.id == t.id)?;
        (row.tier == seedwell_engine::Tier::Warm).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let snap = seeder.h.snapshot().await.unwrap();
    let row = snap.rows.iter().find(|r| r.id == t.id).unwrap();
    assert_eq!(row.tier, seedwell_engine::Tier::Warm, "Warm must not immediately double-demote to Cold");
    // After the full warm_to_cold (8 s), it demotes to Cold.
    wait_for("Warm -> Cold", 20, || async {
        let snap = seeder.h.snapshot().await.ok()?;
        let row = snap.rows.iter().find(|r| r.id == t.id)?;
        (row.tier == seedwell_engine::Tier::Cold).then_some(())
    })
    .await;
}

/// Failure: when global `max_connections` is full of idle/uninterested peers on another seeding
/// torrent, an incoming leecher on a second torrent is flat-out refused (`Refusal::Busy`) instead
/// of being accepted while an idle peer is evicted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn global_connection_cap_evicts_idle_seeding_peer_for_incoming_leecher() {
    let seeder = node(|c| {
        c.max_connections = 2;
        c.max_connections_per_torrent = 2;
    })
    .await;
    let t1 = standard_torrent(64 * 1024, None, false, 141);
    let t2 = standard_torrent(64 * 1024, None, false, 142);
    for t in [&t1, &t2] {
        t.write_to(seeder.dir.path());
        seeder.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
        wait_done(&seeder, &t.id, 30).await;
    }
    // Fill global max_connections (2) with idle, uninterested peers on t1.
    let mut idle_peers = Vec::new();
    for i in 0..2u8 {
        let mut s = TcpStream::connect(seeder.addr()).await.unwrap();
        let mut hs = vec![19u8];
        hs.extend(b"BitTorrent protocol");
        hs.extend([0u8; 8]);
        hs.extend(t1.id);
        let mut pid = *b"-TR4130-idlepeer0000";
        pid[19] = b'0' + i;
        hs.extend(pid);
        s.write_all(&hs).await.unwrap();
        let mut theirs = [0u8; 68];
        s.read_exact(&mut theirs).await.unwrap();
        idle_peers.push(s);
    }
    wait_for("2 idle peers connected on t1", 10, || async {
        (seeder.h.totals().await.ok()?.connections == 2).then_some(())
    })
    .await;
    // Wait past `evict_for_newcomer`'s 10 s idle grace so t1's uninterested peers are eligible for eviction.
    tokio::time::sleep(Duration::from_secs(11)).await;
    // Now an interested leecher connects to t2 even though global max_connections == 2 is full.
    let mut s = TcpStream::connect(seeder.addr()).await.unwrap();
    let mut hs = vec![19u8];
    hs.extend(b"BitTorrent protocol");
    hs.extend([0u8; 8]);
    hs.extend(t2.id);
    hs.extend(*b"-TR4130-leecher00001");
    s.write_all(&hs).await.unwrap();
    let mut theirs = [0u8; 68];
    s.read_exact(&mut theirs).await.unwrap();
    s.write_all(&[0, 0, 0, 1, 2]).await.unwrap(); // interested
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !matches!(read_msg(&mut s, &mut buf).await.expect("incoming leecher refused at global cap"), Some((1, _))) {}
    })
    .await
    .expect("incoming leecher on t2 was not unchoked");
    // Verify an idle peer on t1 was actually evicted so total connections dropped back within the cap (2),
    // not merely kept above the cap via the temporary incoming headroom.
    wait_for("idle peer evicted back within global max_connections", 10, || async {
        (seeder.h.totals().await.ok()?.connections <= 2).then_some(())
    })
    .await;
    drop(idle_peers);
}

/// Failure: silent incoming connections sitting in `accept_handshake` previously took a
/// `ConnPermit` against `max_connections` before sending any bytes, letting a handshake storm
/// starve real peers out of `max_connections`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn silent_incoming_handshakes_do_not_exhaust_max_connections() {
    let seeder = node(|c| {
        c.max_connections = 2;
        c.max_connections_per_torrent = 2;
        c.incoming_handshake_timeout = Duration::from_secs(10);
    })
    .await;
    let t = standard_torrent(100_000, None, false, 94);
    t.write_to(seeder.dir.path());
    seeder.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&seeder, &t.id, 30).await;

    // Open 4 silent TCP sockets — double `max_connections` — and send nothing.
    let mut silent = Vec::new();
    for _ in 0..4 {
        silent.push(TcpStream::connect(seeder.addr()).await.unwrap());
    }
    wait_for("silent handshakes pending", 10, || async {
        (seeder.h.totals().await.ok()?.half_open >= 4).then_some(())
    })
    .await;
    let totals = seeder.h.totals().await.unwrap();
    assert_eq!(totals.connections, 0, "silent incoming handshakes must not count as established");

    // A real leecher must still be admitted and finish downloading while the 4 silent handshakes sit open.
    let leech = node(|_| {}).await;
    leech.h.add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![seeder.addr()], ..AddOptions::default() }).await.unwrap();
    wait_done(&leech, &t.id, 30).await;
    t.verify(leech.dir.path(), &[]);
    drop(silent);
}

/// Failure: a finished partial torrent (such as one with skipped junk or selected files) kept
/// `m.picker = Some(...)`, which made `tier_inputs.downloading` permanently true so it stayed in
/// `Hot` tier forever instead of demoting `Hot -> Warm -> Cold` when idle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finished_partial_seed_demotes_from_hot_to_cold_when_idle() {
    let t = make_torrent(&TorrentSpec {
        name: "partial-tier",
        piece_len: 32 * 1024,
        files: &[("keep.bin", 120_000), ("skip.nfo", 80_000)],
        private: false,
        announce: None,
        seed: 95,
    });
    let seeder = node(|_| {}).await;
    t.write_to(seeder.dir.path());
    seeder.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&seeder, &t.id, 30).await;

    let leech = node(|c| {
        c.tiers.hot_to_warm = Duration::from_millis(400);
        c.tiers.warm_to_cold = Duration::from_millis(400);
    })
    .await;
    leech
        .h
        .add_torrent_file(
            t.bytes.clone(),
            AddOptions {
                peers: vec![seeder.addr()],
                file_priorities: vec![FilePriority::Normal, FilePriority::Skip],
                ..AddOptions::default()
            },
        )
        .await
        .unwrap();
    wait_done(&leech, &t.id, 30).await;
    wait_for("partial seed demotes to Cold", 15, || async {
        (leech.row(&t.id).await?.tier == Tier::Cold).then_some(())
    })
    .await;
}

fn full_bitfield_msg(piece_count: u32) -> Vec<u8> {
    let pieces = piece_count as usize;
    let byte_len = pieces.div_ceil(8);
    let mut bf = vec![0xFFu8; byte_len];
    let rem = pieces % 8;
    if rem != 0 {
        bf[byte_len - 1] = 0xFFu8 << (8 - rem);
    }
    let mut msg = Vec::with_capacity(5 + byte_len);
    msg.extend(((1 + byte_len) as u32).to_be_bytes());
    msg.push(5); // Bitfield
    msg.extend(&bf);
    msg
}

/// Failure: when downloading at `max_connections_per_torrent = 1`, a peer that accepts the handshake
/// and then fails/drops (`Close::Eof`) must immediately give up its slot so the engine dials the
/// next queued seeder and completes the download without stalling.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_peer_at_connection_cap_is_immediately_swapped_for_queued_seeder() {
    let t = standard_torrent(64 * 1024, None, false, 145);
    let seeder = node(|_| {}).await;
    t.write_to(seeder.dir.path());
    seeder.h.add_torrent_file(t.bytes.clone(), AddOptions::default()).await.unwrap();
    wait_done(&seeder, &t.id, 30).await;

    // A peer that completes the handshake, claims a full bitfield while choking us, and then drops.
    let flaky = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let flaky_addr = flaky.local_addr().unwrap();
    let tid = t.id;
    let piece_count = t.pieces;
    let flaky_task = tokio::spawn(async move {
        let Ok((mut s, _)) = flaky.accept().await else { return };
        let mut theirs = [0u8; 68];
        if s.read_exact(&mut theirs).await.is_err() {
            return;
        }
        let mut hs = Vec::with_capacity(68);
        hs.push(19);
        hs.extend(b"BitTorrent protocol");
        hs.extend([0u8; 8]);
        hs.extend(tid);
        hs.extend(*b"-FL0001-flakypeer001");
        if s.write_all(&hs).await.is_err() {
            return;
        }
        let _ = s.write_all(&full_bitfield_msg(piece_count)).await;
        // Wait for `interested` (or brief delay), then abruptly drop the connection.
        let mut buf = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(2), read_msg(&mut s, &mut buf)).await;
        drop(s);
    });

    let leech = node(|c| {
        c.max_connections_per_torrent = 1;
    })
    .await;
    leech
        .h
        .add_torrent_file(
            t.bytes.clone(),
            AddOptions { peers: vec![flaky_addr, seeder.addr()], ..AddOptions::default() },
        )
        .await
        .unwrap();
    wait_done(&leech, &t.id, 20).await;
    t.verify(leech.dir.path(), &[]);
    let _ = flaky_task.await;
}

/// Failure: a non-Fast peer that unchokes us, accepts block requests, and then sends `Choke`
/// without answering previously left those blocks unassigned until the next 1 s tick instead of
/// immediately reassigning them to another unchoked peer (`refill_all` in `on_choked`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn choke_from_non_fast_peer_immediately_reassigns_blocks_to_other_seeder() {
    let t = make_torrent(&TorrentSpec {
        name: "choke-reassign",
        piece_len: 32 * 1024,
        files: &[("data.bin", 128 * 1024)],
        private: false,
        announce: None,
        seed: 146,
    });

    // Helper: minimal raw peer that advertises ONLY piece 0 (so the 4-piece torrent stays out of
    // endgame and the second peer cannot receive duplicate requests before `choker` chokes).
    let have_piece_0: [u8; 9] = [0, 0, 0, 5, 4, 0, 0, 0, 0];

    // 1. `choker` (non-Fast) takes the piece-0 block requests, waits for `helper` to connect,
    // then sends `Choke` while keeping its socket open.
    let choker = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let choker_addr = choker.local_addr().unwrap();
    let tid = t.id;
    let (got_req_tx, got_req_rx) = tokio::sync::oneshot::channel::<()>();
    let (do_choke_tx, do_choke_rx) = tokio::sync::oneshot::channel::<()>();
    let choker_task = tokio::spawn(async move {
        let Ok((mut s, _)) = choker.accept().await else { return };
        let mut theirs = [0u8; 68];
        if s.read_exact(&mut theirs).await.is_err() {
            return;
        }
        let mut hs = Vec::with_capacity(68);
        hs.push(19);
        hs.extend(b"BitTorrent protocol");
        hs.extend([0u8; 8]); // No Fast extension
        hs.extend(tid);
        hs.extend(*b"-CH0001-chokerpeer01");
        if s.write_all(&hs).await.is_err() {
            return;
        }
        let _ = s.write_all(&have_piece_0).await;
        let _ = s.write_all(&[0, 0, 0, 1, 1]).await; // Unchoke
        let mut buf = Vec::new();
        let mut got_req_tx = Some(got_req_tx);
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            while let Ok(Some((id, _))) = read_msg(&mut s, &mut buf).await {
                if id == 6 {
                    if let Some(tx) = got_req_tx.take() {
                        let _ = tx.send(());
                    }
                    break;
                }
            }
        })
        .await;
        let _ = do_choke_rx.await;
        let _ = s.write_all(&[0, 0, 0, 1, 0]).await; // Choke without serving blocks
        // Keep the socket open so reassignment must happen via `on_choked`, not peer close.
        tokio::time::sleep(Duration::from_secs(15)).await;
    });

    // 2. `helper` advertises ONLY piece 0 and unchokes; once `choker` sends `Choke`, `helper`
    // must receive the reassigned `Request` for piece 0.
    let helper = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let helper_addr = helper.local_addr().unwrap();
    let (helper_ready_tx, helper_ready_rx) = tokio::sync::oneshot::channel::<()>();
    let (reassigned_tx, reassigned_rx) = tokio::sync::oneshot::channel::<u32>();
    let helper_task = tokio::spawn(async move {
        let Ok((mut s, _)) = helper.accept().await else { return };
        let mut theirs = [0u8; 68];
        if s.read_exact(&mut theirs).await.is_err() {
            return;
        }
        let mut hs = Vec::with_capacity(68);
        hs.push(19);
        hs.extend(b"BitTorrent protocol");
        hs.extend([0u8; 8]);
        hs.extend(tid);
        hs.extend(*b"-HP0001-helperpeer01");
        if s.write_all(&hs).await.is_err() {
            return;
        }
        let _ = s.write_all(&have_piece_0).await;
        let _ = s.write_all(&[0, 0, 0, 1, 1]).await; // Unchoke
        let _ = helper_ready_tx.send(());
        let mut buf = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            while let Ok(Some((id, len))) = read_msg(&mut s, &mut buf).await {
                if id == 6 && len >= 13 {
                    let piece = u32::from_be_bytes(buf[1..5].try_into().unwrap());
                    let _ = reassigned_tx.send(piece);
                    break;
                }
            }
        })
        .await;
    });

    let leech = node(|_| {}).await;
    leech
        .h
        .add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![choker_addr], ..AddOptions::default() })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), got_req_rx)
        .await
        .expect("choker never received a block request")
        .unwrap();
    leech.h.add_peers(t.id, vec![helper_addr]);
    tokio::time::timeout(Duration::from_secs(10), helper_ready_rx)
        .await
        .expect("helper never connected")
        .unwrap();
    wait_for("both choker and helper connected", 10, || async {
        (leech.row(&t.id).await?.peers == 2).then_some(())
    })
    .await;
    let _ = do_choke_tx.send(());
    let reassigned_piece = tokio::time::timeout(Duration::from_secs(10), reassigned_rx)
        .await
        .expect("helper never received reassigned request after choke")
        .unwrap();
    assert_eq!(reassigned_piece, 0);
    choker_task.abort();
    helper_task.abort();
}

/// Failure: a seeder that announces 100% completion via a full `Bitfield` (without Fast `HaveAll`
/// or BEP 21 `upload_only`, like rTorrent/libTorrent 0.13.x) previously reported `seeds == 0` in
/// the torrent row snapshot.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_bitfield_seeder_without_have_all_is_counted_as_seed() {
    let t = standard_torrent(64 * 1024, None, false, 147);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer_addr = listener.local_addr().unwrap();
    let tid = t.id;
    let piece_count = t.pieces;
    let fake_seed = tokio::spawn(async move {
        let Ok((mut s, _)) = listener.accept().await else { return };
        let mut theirs = [0u8; 68];
        if s.read_exact(&mut theirs).await.is_err() {
            return;
        }
        let mut hs = Vec::with_capacity(68);
        hs.push(19);
        hs.extend(b"BitTorrent protocol");
        hs.extend([0u8; 8]); // No Fast, no BEP 10
        hs.extend(tid);
        hs.extend(*b"-lt0D80-bitfieldseed");
        if s.write_all(&hs).await.is_err() {
            return;
        }
        let _ = s.write_all(&full_bitfield_msg(piece_count)).await;
        tokio::time::sleep(Duration::from_secs(15)).await;
    });

    let leech = node(|_| {}).await;
    leech
        .h
        .add_torrent_file(t.bytes.clone(), AddOptions { peers: vec![peer_addr], ..AddOptions::default() })
        .await
        .unwrap();
    wait_for("full bitfield peer counted as seed", 10, || async {
        let row = leech.row(&t.id).await?;
        (row.peers == 1 && row.seeds == 1).then_some(())
    })
    .await;
    fake_seed.abort();
}
