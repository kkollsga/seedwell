//! Read-only per-file availability probe for a held (`AwaitingChoice`) torrent.
//!
//! Contacts trackers (when enabled) and/or hint peers, performs the BitTorrent handshake, collects
//! peer `Bitfield` / `HaveAll` / `HaveNone` / `Have` messages, and computes the fraction of each
//! file's pieces held by at least one peer (`0.0..=1.0`). Never writes to disk, never allocates
//! files, never sends `Interested`, and never requests any piece. Any tracker that accepted a
//! `started` announce is sent `stopped` (`downloaded=0, uploaded=0`, echoing `tracker_id`)
//! immediately after the peer list is collected (before dialing peers) unless `confirm_choice`
//! already took over the torrent (`skip_stop`).

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use seedwell_metainfo::Metainfo;
use seedwell_tracker::http::{HttpConfig, HttpTransport};
use seedwell_tracker::udp::{UdpConfig, UdpTransport};
use seedwell_tracker::url::Scheme;
use seedwell_tracker::{AnnounceParams, Crypto, Event, TrackerUrl};
use seedwell_wire::{Bitfield, Decoder, HANDSHAKE_LEN, Handshake, Limits, Message, Reserved};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, watch};

use crate::api::{AvailabilityProbe, AvailabilityProbeState, TorrentId};
use crate::config::EncryptionPolicy;
use crate::net::PeerIo;
use crate::shared::Shared;

/// Maximum distinct peer addresses dialed per probe.
const MAX_PROBE_PEERS: usize = 32;
/// Concurrent peer handshakes during a probe.
const MAX_CONCURRENT_PEERS: usize = 8;
/// Per-peer connect + BitTorrent handshake step deadline.
const PEER_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
/// Overall wall-clock cap for querying a single peer (connect + MSE/fallback + bitfield).
const PEER_TOTAL_TIMEOUT: Duration = Duration::from_secs(7);
/// How long to wait for a peer's bitfield/HaveAll after its handshake completes.
const BITFIELD_WAIT: Duration = Duration::from_secs(3);
/// Brief settle window after a partial `Bitfield`, `HaveNone`, or `Have` to absorb lazy-bitfield `Have`s.
const HAVE_SETTLE: Duration = Duration::from_millis(250);
/// Hard wall-clock deadline for an entire probe run.
const PROBE_TOTAL_TIMEOUT: Duration = Duration::from_secs(12);
/// Best-effort timeout for sending `stopped` to trackers that accepted `started`.
const STOP_ANNOUNCE_TIMEOUT: Duration = Duration::from_secs(3);

/// Session-side handle to a running or completed read-only availability probe.
pub(crate) struct ProbeHandle {
    cancel: watch::Sender<bool>,
    skip_stop: Arc<AtomicBool>,
    state: Arc<Mutex<AvailabilityProbe>>,
}

impl ProbeHandle {
    pub(crate) fn snapshot(&self) -> AvailabilityProbe {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Cancel the probe immediately. When `skip_stop` is `true` (used by `confirm_choice` right
    /// before starting the real torrent), suppresses any pending `event=stopped` announce so it
    /// cannot race with and tear down the newly started torrent's tracker session.
    pub(crate) fn cancel(&self, skip_stop: bool) {
        if skip_stop {
            self.skip_stop.store(true, Ordering::Release);
        }
        let _ = self.cancel.send(true);
    }
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

/// Spawn a read-only availability probe for `id`. Returns its handle.
pub(crate) fn spawn_probe(
    id: TorrentId,
    initial_peers: Vec<SocketAddr>,
    dht: Option<seedwell_dht::DhtHandle>,
    sh: Arc<Shared>,
) -> ProbeHandle {
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let skip_stop = Arc::new(AtomicBool::new(false));
    let state = Arc::new(Mutex::new(AvailabilityProbe {
        state: AvailabilityProbeState::Checking,
        peers_tried: 0,
        peers_answered: 0,
        files: Vec::new(),
        note: None,
    }));
    let state2 = state.clone();
    let skip_stop2 = skip_stop.clone();
    tokio::spawn(async move {
        run_probe(id, initial_peers, dht, sh, cancel_rx, skip_stop2, state2).await;
    });
    ProbeHandle { cancel: cancel_tx, skip_stop, state }
}

fn build_http(
    route: &crate::proxy::Route,
    policy: seedwell_tracker::policy::DestinationPolicy,
    version: &str,
    proxy: &Arc<crate::proxy::ProxyState>,
) -> Option<HttpTransport> {
    match route {
        crate::proxy::Route::Via(p) => Some(HttpTransport::with_proxy(
            version,
            HttpConfig { policy, ..Default::default() },
            (**p).clone(),
        )),
        crate::proxy::Route::Direct => {
            let gate = proxy.clone();
            Some(
                HttpTransport::with_config(version, HttpConfig { policy, ..Default::default() })
                    .with_direct_gate(Arc::new(move || !gate.on())),
            )
        }
        crate::proxy::Route::Held => None,
    }
}

async fn run_probe(
    id: TorrentId,
    initial_peers: Vec<SocketAddr>,
    dht: Option<seedwell_dht::DhtHandle>,
    sh: Arc<Shared>,
    mut cancel: watch::Receiver<bool>,
    skip_stop: Arc<AtomicBool>,
    state: Arc<Mutex<AvailabilityProbe>>,
) {
    let sh_load = sh.clone();
    let mi = match tokio::task::spawn_blocking(move || {
        let bytes = sh_load.store.load_torrent_file(&id).ok()??;
        Metainfo::from_bytes(&bytes).ok()
    })
    .await
    {
        Ok(Some(mi)) => mi,
        _ => {
            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
            g.state = AvailabilityProbeState::Done;
            g.note = Some("Could not read torrent metadata".into());
            return;
        }
    };
    let Ok(layout) = crate::torrent::build_layout(&mi, None) else {
        let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
        g.state = AvailabilityProbeState::Done;
        g.note = Some("Could not read torrent layout".into());
        return;
    };
    let piece_count = layout.piece_count();
    let total_len = mi.total_length;
    let private = mi.private;
    let deadline = Instant::now() + PROBE_TOTAL_TIMEOUT;

    let mut peers: Vec<SocketAddr> = Vec::new();
    let mut seen: HashSet<SocketAddr> = HashSet::new();
    for a in initial_peers {
        let a = crate::net::canonical(a);
        if seen.insert(a) {
            peers.push(a);
        }
    }

    let mut tracker_err: Option<String> = None;
    let mut tracker_ok = false;
    let mut proxy_held = false;
    let mut started_trackers: Vec<(TrackerUrl, AnnounceParams)> = Vec::new();
    let cfg = sh.cfg();
    let policy = cfg.tracker_destinations;
    let version = cfg.client_version.clone();
    let listen = cfg.listen_addr;
    let key = (crate::util::unix_ms() as u32) ^ u32::from_le_bytes([id[0], id[1], id[2], id[3]]);
    let port = sh.port().max(1);
    let crypto = match cfg.encryption {
        EncryptionPolicy::Off => Crypto::Off,
        EncryptionPolicy::Prefer => Crypto::Support,
        EncryptionPolicy::Require => Crypto::Require,
    };

    let mut http: Option<HttpTransport> = None;
    let mut http_via_proxy = false;
    let mut udp: Option<UdpTransport> = None;

    if cfg.trackers_enabled && !*cancel.borrow() {
        let initial_route = sh.proxy.route();
        if matches!(initial_route, crate::proxy::Route::Held) {
            proxy_held = true;
            tracker_err = Some("Waiting for the proxy".into());
        } else {
            http = build_http(&initial_route, policy, &version, &sh.proxy);
            http_via_proxy = matches!(initial_route, crate::proxy::Route::Via(_));
            if matches!(initial_route, crate::proxy::Route::Direct) {
                udp = UdpTransport::bind(UdpConfig {
                    policy,
                    bind: (!listen.is_unspecified()).then_some(listen),
                    ..Default::default()
                })
                .await
                .ok();
            }
        }

        'tiers: for tier in mi.announce_tiers.iter() {
            if *cancel.borrow() || Instant::now() >= deadline || peers.len() >= MAX_PROBE_PEERS {
                break;
            }
            for raw in tier.iter() {
                if *cancel.borrow() || Instant::now() >= deadline {
                    break 'tiers;
                }
                // Re-check proxy state before every tracker announce so enabling the proxy mid-probe
                // never leaks direct HTTP or UDP tracker traffic.
                let route = sh.proxy.route();
                match &route {
                    crate::proxy::Route::Held => {
                        proxy_held = true;
                        tracker_err.get_or_insert_with(|| "Waiting for the proxy".into());
                        http = None;
                        udp = None;
                        break 'tiers;
                    }
                    crate::proxy::Route::Via(_) if !http_via_proxy => {
                        http = build_http(&route, policy, &version, &sh.proxy);
                        http_via_proxy = true;
                        udp = None;
                    }
                    _ => {}
                }
                let Ok(url) = TrackerUrl::parse(raw) else { continue };
                let params = AnnounceParams {
                    info_hash: id,
                    peer_id: sh.our_id,
                    port,
                    uploaded: 0,
                    downloaded: 0,
                    corrupt: 0,
                    left: total_len,
                    event: Some(Event::Started),
                    numwant: 50,
                    key,
                    tracker_id: None,
                    crypto,
                    ipv4: None,
                    ipv6: None,
                };
                let left_time = deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(6));
                let res = match url.scheme() {
                    Scheme::Http | Scheme::Https => match &http {
                        Some(h) => tokio::select! {
                            biased;
                            _ = wait_cancelled(&mut cancel) => break 'tiers,
                            r = tokio::time::timeout(left_time, h.announce_direct(&url, &params)) => {
                                r.unwrap_or(Err(seedwell_tracker::AnnounceError::Transport(seedwell_tracker::TransportError::Timeout)))
                            }
                        },
                        None => continue,
                    },
                    Scheme::Udp => {
                        if sh.proxy.on() {
                            continue;
                        }
                        match &udp {
                            Some(u) => tokio::select! {
                                biased;
                                _ = wait_cancelled(&mut cancel) => break 'tiers,
                                r = tokio::time::timeout(left_time, u.announce_direct(&url, &params)) => {
                                    r.unwrap_or(Err(seedwell_tracker::AnnounceError::Transport(seedwell_tracker::TransportError::Timeout)))
                                }
                            },
                            None => continue,
                        }
                    }
                };
                match res {
                    Ok(resp) => {
                        tracker_ok = true;
                        let mut stop_params = params;
                        stop_params.event = Some(Event::Stopped);
                        stop_params.numwant = 0;
                        stop_params.tracker_id = resp.tracker_id;
                        started_trackers.push((url, stop_params));
                        for p in resp.peers {
                            let a = crate::net::canonical(p.addr);
                            if seen.insert(a) {
                                peers.push(a);
                            }
                        }
                        break; // One working tracker per tier is enough.
                    }
                    Err(e) => {
                        tracker_err.get_or_insert_with(|| crate::tracker_driver::short_failure(&e));
                    }
                }
            }
        }
    }

    // Politely close any tracker sessions we opened with `started` immediately after collecting
    // peer lists (concurrently, reusing our transports & echoing `tracker_id`) — BEFORE dialing
    // peers — so a later `confirm_choice` cannot race with a delayed `stopped` announce.
    if !started_trackers.is_empty() && !skip_stop.load(Ordering::Acquire) {
        let mut stop_tasks = Vec::with_capacity(started_trackers.len());
        for (url, stop_params) in started_trackers {
            let http = http.clone();
            let udp = udp.clone();
            let proxy = sh.proxy.clone();
            let skip = skip_stop.clone();
            stop_tasks.push(tokio::spawn(async move {
                if skip.load(Ordering::Acquire) {
                    return;
                }
                match url.scheme() {
                    Scheme::Http | Scheme::Https => {
                        if let Some(h) = &http {
                            let _ = tokio::time::timeout(STOP_ANNOUNCE_TIMEOUT, h.announce_direct(&url, &stop_params)).await;
                        }
                    }
                    Scheme::Udp => {
                        if !proxy.on()
                            && let Some(u) = &udp
                        {
                            let _ = tokio::time::timeout(STOP_ANNOUNCE_TIMEOUT, u.announce_direct(&url, &stop_params)).await;
                        }
                    }
                }
            }));
        }
        for t in stop_tasks {
            let _ = t.await;
        }
    }

    // Public torrents may also ask the DHT (read-only `get_peers`, never announces us), strictly
    // only when DHT is enabled and the torrent proxy is OFF (DHT is UDP, never proxied).
    if let Some(h) = seedwell_dht::PublicInfoHash::new(id, private)
        && cfg.dht_enabled
        && !sh.proxy.on()
        && peers.len() < MAX_PROBE_PEERS
        && !*cancel.borrow()
        && let Some(dht) = dht
    {
        let left_time = deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(3));
        if !left_time.is_zero() {
            let got = tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel) => None,
                r = tokio::time::timeout(left_time, dht.get_peers(h)) => r.ok().and_then(Result::ok).and_then(Result::ok),
            };
            if let Some(mut stream) = got {
                let dht_deadline = Instant::now() + left_time;
                while peers.len() < MAX_PROBE_PEERS && !*cancel.borrow() && !sh.proxy.on() {
                    let rem = dht_deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    let next = tokio::select! {
                        biased;
                        _ = wait_cancelled(&mut cancel) => break,
                        r = tokio::time::timeout(rem, stream.next()) => r,
                    };
                    match next {
                        Ok(Some(seedwell_dht::LookupUpdate::Peers(v))) => {
                            for p in v {
                                let a = crate::net::canonical(SocketAddr::V4(p));
                                if seen.insert(a) {
                                    peers.push(a);
                                }
                            }
                        }
                        Ok(Some(_)) => {}
                        Ok(None) | Err(_) => break,
                    }
                }
                // Dropping the stream alone does not stop the DHT node's walk; cancel it explicitly.
                drop(stream);
                let _ = dht.cancel(id).await;
            }
        }
    }

    if matches!(sh.proxy.route(), crate::proxy::Route::Held) {
        proxy_held = true;
    }
    if proxy_held {
        // Proxy is Held: never dial peers directly; finish cleanly with the proxy message.
        peers.clear();
    }

    peers.truncate(MAX_PROBE_PEERS);
    {
        let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
        g.peers_tried = peers.len() as u32;
    }

    let piece_peers = Arc::new(Mutex::new(vec![0u16; piece_count as usize]));
    let layout = Arc::new(layout);
    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_PEERS));
    let mut handles = Vec::new();
    for addr in peers {
        if *cancel.borrow() || Instant::now() >= deadline {
            break;
        }
        let permit = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancel) => break,
            p = sem.clone().acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => break,
            }
        };
        let sh2 = sh.clone();
        let mut cancel2 = cancel.clone();
        let piece_peers2 = piece_peers.clone();
        let layout2 = layout.clone();
        let state2 = state.clone();
        handles.push(tokio::spawn(async move {
            let _permit = permit;
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() || *cancel2.borrow() {
                return;
            }
            let per_peer = PEER_TOTAL_TIMEOUT.min(rem);
            let cancel_ref = cancel2.clone();
            let res = tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel2) => None,
                r = tokio::time::timeout(per_peer, query_peer(addr, id, private, piece_count, &sh2, &cancel_ref, per_peer)) => r.ok().flatten(),
            };
            if let Some(have) = res {
                // Keep lock order `piece_peers2 -> state2` so a slower task cannot overwrite `files`
                // with an older snapshot.
                let mut counts = piece_peers2.lock().unwrap_or_else(|e| e.into_inner());
                match have {
                    PeerPieces::All => {
                        for c in counts.iter_mut() {
                            *c = c.saturating_add(1);
                        }
                    }
                    PeerPieces::None => {}
                    PeerPieces::Set(bf) => {
                        for (i, c) in counts.iter_mut().enumerate() {
                            if bf.has(i as u32) {
                                *c = c.saturating_add(1);
                            }
                        }
                    }
                }
                let files = compute_file_availability(&layout2, &counts);
                let mut g = state2.lock().unwrap_or_else(|e| e.into_inner());
                g.peers_answered += 1;
                g.files = files;
                g.note = None;
            }
        }));
    }

    for h in handles {
        let _ = h.await;
    }

    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
    g.state = AvailabilityProbeState::Done;
    if g.peers_answered == 0 {
        g.note = if proxy_held || matches!(sh.proxy.route(), crate::proxy::Route::Held) {
            Some("Waiting for the proxy".into())
        } else if g.peers_tried > 0 {
            Some(if g.peers_tried == 1 {
                "1 peer did not respond".into()
            } else {
                format!("None of {} peers responded", g.peers_tried)
            })
        } else if tracker_ok {
            Some("No peers from tracker".into())
        } else if let Some(err) = tracker_err {
            Some(err)
        } else {
            Some("No peers found".into())
        };
    }
}

enum PeerPieces {
    All,
    None,
    Set(Bitfield),
}

async fn connect_tcp(addr: SocketAddr, sh: &Shared, timeout: Duration) -> Option<PeerIo> {
    match sh.proxy.route() {
        crate::proxy::Route::Direct => {
            let s = tokio::time::timeout(timeout, TcpStream::connect(addr)).await.ok()?.ok()?;
            let _ = s.set_nodelay(true);
            Some(PeerIo::Tcp(s))
        }
        crate::proxy::Route::Via(p) => {
            let (s, _) = seedwell_socks::connect(&p, &seedwell_socks::Target::Addr(addr), timeout).await.ok()?;
            let _ = s.set_nodelay(true);
            Some(PeerIo::Tcp(s))
        }
        crate::proxy::Route::Held => None,
    }
}

async fn query_peer(
    addr: SocketAddr,
    ih: TorrentId,
    private: bool,
    piece_count: u32,
    sh: &Shared,
    cancel: &watch::Receiver<bool>,
    budget: Duration,
) -> Option<PeerPieces> {
    let cfg = sh.cfg();
    let enc = cfg.encryption;
    // Never advertise the BEP 5 DHT bit on a read-only probe (and never on private torrents).
    let ours = Handshake {
        reserved: Reserved::ours_with(private, false),
        info_hash: ih,
        peer_id: sh.our_id,
    };
    let conn_timeout = PEER_CONNECT_TIMEOUT.min(budget);

    let io = connect_tcp(addr, sh, conn_timeout).await?;
    if *cancel.borrow() {
        return None;
    }
    let known_plain = sh.plain_peers.lock().unwrap_or_else(|e| e.into_inner()).contains(&addr);
    let (mut stream, sent_hs) = if enc == EncryptionPolicy::Off || (enc == EncryptionPolicy::Prefer && known_plain) {
        (io, false)
    } else {
        match tokio::time::timeout(conn_timeout, crate::mse::initiate(io, &ih, &ours.to_bytes(), enc)).await {
            Ok(Ok(s)) => (s, true),
            _ if enc == EncryptionPolicy::Require || *cancel.borrow() => return None,
            _ => {
                let io = connect_tcp(addr, sh, conn_timeout).await?;
                (io, false)
            }
        }
    };

    if *cancel.borrow() {
        return None;
    }
    if !sent_hs {
        tokio::time::timeout(conn_timeout, async {
            stream.write_all(&ours.to_bytes()).await?;
            stream.flush().await
        })
        .await
        .ok()?
        .ok()?;
    }

    let mut hs_buf = [0u8; HANDSHAKE_LEN];
    tokio::time::timeout(conn_timeout, stream.read_exact(&mut hs_buf)).await.ok()?.ok()?;
    let remote = Handshake::decode(&hs_buf).ok()??;
    if remote.info_hash != ih || remote.peer_id == sh.our_id {
        return None;
    }

    let dec = Decoder::new(Limits::for_pieces(piece_count)).negotiated(&ours.reserved, &remote.reserved);
    let mut rx: Vec<u8> = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let mut have_set: Option<Bitfield> = None;
    let mut deadline = Instant::now() + BITFIELD_WAIT.min(budget);

    let finish = |set: Option<Bitfield>| -> Option<PeerPieces> {
        let bf = set?;
        if bf.is_complete() {
            Some(PeerPieces::All)
        } else if bf.count_ones() == 0 {
            Some(PeerPieces::None)
        } else {
            Some(PeerPieces::Set(bf))
        }
    };

    loop {
        if *cancel.borrow() {
            return finish(have_set);
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return finish(have_set);
        }
        let n = match tokio::time::timeout(rem, stream.read(&mut tmp)).await {
            Ok(Ok(0)) | Err(_) => return finish(have_set),
            Ok(Ok(n)) => n,
            Ok(Err(_)) => return finish(have_set),
        };
        rx.extend_from_slice(&tmp[..n]);
        if rx.len() > 2 * 1024 * 1024 {
            return finish(have_set);
        }
        let mut off = 0;
        loop {
            match dec.decode_ref(&rx[off..]) {
                Ok(Some((msg, used))) => {
                    off += used;
                    match msg {
                        Message::HaveAll => return Some(PeerPieces::All),
                        Message::HaveNone => {
                            // Wait briefly in case `Have` messages follow.
                            have_set.get_or_insert_with(|| Bitfield::new(piece_count));
                            deadline = deadline.min(Instant::now() + HAVE_SETTLE);
                        }
                        Message::Bitfield(raw) => {
                            let Ok(bf) = Bitfield::from_wire(raw, piece_count) else {
                                return None;
                            };
                            if bf.is_complete() {
                                return Some(PeerPieces::All);
                            }
                            // Wait briefly for lazy-bitfield trailing `Have` messages so complete
                            // seeders using lazy bitfields report 100% availability.
                            have_set = Some(bf);
                            deadline = deadline.min(Instant::now() + HAVE_SETTLE);
                        }
                        Message::Have(p) if p < piece_count => {
                            let bf = have_set.get_or_insert_with(|| Bitfield::new(piece_count));
                            bf.set(p);
                            if bf.is_complete() {
                                return Some(PeerPieces::All);
                            }
                            deadline = deadline.min(Instant::now() + HAVE_SETTLE);
                        }
                        _ => {}
                    }
                }
                Ok(None) => break,
                Err(_) => return finish(have_set),
            }
        }
        if off > 0 {
            rx.drain(..off);
        }
    }
}

/// Fraction (`0.0..=1.0`) of each file's pieces held by at least one peer.
pub(crate) fn compute_file_availability(layout: &seedwell_storage::Layout, piece_peers: &[u16]) -> Vec<f32> {
    (0..layout.file_count())
        .map(|i| {
            let len = layout.file_len(i);
            if len == 0 || layout.file_is_padding(i) {
                return 1.0;
            }
            let range = layout.pieces_of_file(i);
            let total = range.len().max(1);
            let avail = range.filter(|&p| piece_peers.get(p as usize).copied().unwrap_or(0) > 0).count();
            if avail == total {
                1.0
            } else {
                (avail as f32 / total as f32).min(0.999)
            }
        })
        .collect()
}
