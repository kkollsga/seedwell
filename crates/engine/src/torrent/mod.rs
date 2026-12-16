//! The torrent actor: one tokio task per awake (Warm or Hot) torrent.
//!
//! It owns the picker, the choker and the peer table, and talks to
//! * its **peer tasks** through bounded command queues (`try_send`, never awaited) and one shared
//!   event queue (peers await it, which gives back-pressure),
//! * the **session** through [`TorrentReport`]s, and
//! * **storage** through the `seedwell-storage` handle.
//!
//! Files: `startup` (load, validate, recheck), `events` (peer events, requests), `maintenance`
//! (ticks, choking, tiers, resume), `magnet` (BEP 9), `pex` (BEP 11).

mod events;
mod magnet;
mod maintenance;
mod pex;
mod startup;
mod streaming;

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::oneshot;
use seedwell_storage::{Layout, PieceOutcome};
use seedwell_wire::{Bitfield, BlockRequest, Handshake, Reserved};

use crate::api::{FileInfo, PeerInfo, Priority, TorrentId};
use crate::budget::ConnPermit;
use crate::chan::{Receiver, Sender};
use crate::choker::{Choker, Mode};
use crate::config::EngineConfig;
use crate::counters::Counters;
use crate::peer::{Close, PeerCmd, PeerCtx, PeerEvent, PeerKey, PeerShared};
use crate::persist::ResumeRecord;
use crate::picker::Picker;
use crate::session::SessionMsg;
use crate::shared::Shared;
use crate::tier::Tier;
use crate::util::Rng;

pub(crate) use magnet::MetaFetch;
pub(crate) use maintenance::{staging_has_any_journal, staging_has_data_files};
pub(crate) use startup::build_layout;

/// Messages a torrent actor receives.
pub(crate) enum TorrentMsg {
    Peer { key: PeerKey, ev: PeerEvent },
    PeerClosed { key: PeerKey, why: Close, connected: bool },
    PieceHashed { piece: u32, result: Result<PieceOutcome, (crate::peer::FaultKind, String)> },
    Incoming(Box<IncomingConn>),
    AddPeers(Vec<SocketAddr>),
    /// Peers from our own announce, with the leecher count the tracker reported.
    TrackerPeers(Vec<SocketAddr>, Option<u64>),
    Cmd(TorrentCmd),
    InfoBytes(Result<Arc<[u8]>, String>),
    Fingerprints(Vec<Option<[u8; 20]>>),
    /// The move of the finished files ended; a failure says what kind it was (a missing volume waits for it).
    Finalized(Result<(), (crate::peer::FaultKind, String)>),
    /// One finished wanted file finished moving out of `incomplete/.<torrent>/` to its final path.
    FileMoved { file: u32, result: Result<bool, (crate::peer::FaultKind, String)> },
    /// The network is back after an outage or a wake (SPEC 7C.4c): a torrent with nobody
    /// connected forgets its dial backoff and dials again.
    NetRestored,
    /// Global connection cap was reached by an incoming peer on another torrent: drop one idle
    /// uninterested peer if possible to stay within `max_connections`.
    EvictIdle,
}

/// An accepted socket whose handshake was read; boxed so idle inboxes stay small.
pub(crate) struct IncomingConn {
    pub stream: crate::net::PeerIo,
    pub hs: Handshake,
    pub addr: SocketAddr,
    pub permit: ConnPermit,
    /// Our handshake went out already (the peer arrived while the torrent was starting up).
    pub answered: bool,
}

/// Commands from the session.
pub(crate) enum TorrentCmd {
    /// Stop everything and reply with what the session needs to persist.
    Shutdown(oneshot::Sender<ShutdownInfo>),
    SetFilePriorities(Vec<u8>),
    /// Leave to download, or not (the space rule, `session/space.rs`). Every actor starts without it and asks for no
    /// block until it comes; taken back, it keeps serving what it has and asks for nothing more.
    Admit(bool),
    SetPriority(Priority),
    /// Per-torrent upload cap (rule `up_limit`), bytes/s.
    SetUpLimit(Option<u64>),
    /// The torrent's tracker now allows (or forbids) peer exchange for private torrents.
    SetTrackerPex(bool),
    /// Join or leave the shared caps of a favorite tracker.
    SetGroup(Option<Arc<crate::ratelimit::GroupBucket>>),
    ConfigChanged,
    Detail(oneshot::Sender<DetailParts>),
    /// The files live somewhere else now (a move finished, or the placement changed): use the
    /// new layout from the next I/O on.
    SwitchLocation(Box<Switch>),
    /// The storage handle of the running torrent (a same-volume move uses it, so reads that
    /// meet a file in transit wait for the switch instead of failing).
    Handle(oneshot::Sender<Option<seedwell_storage::TorrentHandle>>),
    /// Open a stream of a file (SPEC 7F): answers with the source the streaming server reads from.
    StreamOpen { file: usize, reply: oneshot::Sender<Result<crate::stream_source::StreamParts, crate::stream_source::OpenError>> },
    /// A stream parked a new picture of the pieces it needs (coalesced; see `StreamBus`).
    StreamHints,
}

/// A change of where the torrent's files are (SPEC 7A.5). The session already persisted it.
pub(crate) struct Switch {
    /// The layout with the new paths (same geometry), built like a fresh start would build it.
    pub layout: Arc<Layout>,
    /// Folder of the torrent's own layout.
    pub save_path: PathBuf,
    /// Staging folder (`<root>/<info-hash>`) of unfinished data.
    pub staging: Option<PathBuf>,
    /// The organizer's per-file destinations.
    pub placement: Option<crate::persist::Placement>,
    /// Files to rename as part of the switch (edge files, `edgefix`): done by storage under the
    /// same gate that installs the layout, so no write can open the old path in between.
    pub renames: Vec<(PathBuf, PathBuf)>,
    /// Paths that must still be absent when the switch happens (a file that was never written
    /// and is about to be named elsewhere).
    pub absent: Vec<PathBuf>,
    /// Answered once the switch is made (`Err` = the storage layer refused).
    pub reply: Option<oneshot::Sender<Result<(), String>>>,
}

/// The reason a switch that renames files is refused while the finished files are being moved
/// (the session tries again a little later).
pub(crate) const SWITCH_BUSY: &str = "the torrent is moving its finished files";

impl Switch {
    /// A switch that only re-points the layout (a move).
    pub fn plain(
        layout: Arc<Layout>,
        save_path: PathBuf,
        staging: Option<PathBuf>,
        placement: Option<crate::persist::Placement>,
        reply: Option<oneshot::Sender<Result<(), String>>>,
    ) -> Self {
        Self { layout, save_path, staging, placement, renames: Vec::new(), absent: Vec::new(), reply }
    }
}

/// Final state handed back when a torrent actor stops.
pub(crate) struct ShutdownInfo {
    pub resume: Option<ResumeRecord>,
    pub peers: Vec<SocketAddr>,
    /// Addresses known to be seeds (at most [`MAX_COLD_SEEDS`]), for the Cold record (SPEC §5.1).
    pub seeds: Vec<SocketAddr>,
}

/// Parts of `TorrentDetail` only the actor knows.
pub(crate) struct DetailParts {
    pub files: Vec<FileInfo>,
    pub peers: Vec<PeerInfo>,
    pub piece_count: u32,
    pub piece_length: u32,
    pub comment: Option<String>,
}

/// What the session learns about a torrent that finished loading.
pub(crate) struct ReadyInfo {
    pub name: String,
    pub total_length: u64,
    pub wanted_length: u64,
    pub piece_length: u32,
    pub private: bool,
    pub complete: bool,
    pub wanted_done: bool,
    pub announce: Vec<Vec<String>>,
    pub staged: bool,
    /// True when all currently wanted files are already at their final location while `staged`
    /// remains set for skipped/future files.
    pub wanted_placed: bool,
}

/// Reports to the session.
pub(crate) enum TorrentReport {
    Ready(Box<ReadyInfo>),
    /// The wanted files are done; `complete` says every piece is verified.
    Finished { complete: bool, files_completed: u32, files_bytes: u64 },
    /// The wanted set grew after the wanted files were done (files ticked again): the torrent is
    /// downloading again until [`TorrentReport::Finished`] says otherwise.
    Unfinished,
    Resume(ResumeRecord),
    MetadataReady { info: Vec<u8>, peers: Vec<SocketAddr> },
    Fault { kind: crate::peer::FaultKind, message: String },
    /// A write failed because the disk is full, read-only or not permitted. The actor stays up:
    /// it stops asking for blocks and keeps serving the pieces it has; the session retries later.
    DiskBlocked { message: String },
    Demote,
    WantPeers,
    Banned,
    /// The finished files were moved out of `.incomplete`. When `keep_staged` is true, skipped
    /// files remain so `F_STAGED` stays active for any files downloaded later while wanted files
    /// are already at their final place.
    Finalized { keep_staged: bool },
}

/// Numbers the session reads without asking.
// size: ~120 bytes
pub(crate) struct LiveStats {
    pub down_rate: AtomicU64,
    pub up_rate: AtomicU64,
    pub peers: AtomicU32,
    pub seeds: AtomicU32,
    /// Peer addresses known (connected or still to try).
    pub known: AtomicU32,
    pub interested: AtomicU32,
    pub uploading: AtomicU32,
    pub done_bytes: AtomicU64,
    /// Exact wire bytes still to receive for wanted pieces (includes boundary pieces, minus partial blocks).
    pub wanted_remaining: AtomicU64,
    pub wanted_done: AtomicBool,
    pub verifying: AtomicBool,
    /// Needs to verify its files and waits for one of the verification slots (`Shared::verify_slot`).
    pub verify_wait: AtomicBool,
    pub ready: AtomicBool,
    pub tier: AtomicU8,
}

impl LiveStats {
    pub(crate) fn new(tier: Tier) -> Self {
        Self {
            down_rate: AtomicU64::new(0),
            up_rate: AtomicU64::new(0),
            peers: AtomicU32::new(0),
            seeds: AtomicU32::new(0),
            known: AtomicU32::new(0),
            interested: AtomicU32::new(0),
            uploading: AtomicU32::new(0),
            done_bytes: AtomicU64::new(0),
            wanted_remaining: AtomicU64::new(0),
            wanted_done: AtomicBool::new(false),
            verifying: AtomicBool::new(false),
            verify_wait: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            tier: AtomicU8::new(tier_to_u8(tier)),
        }
    }

    pub(crate) fn tier(&self) -> Tier {
        match self.tier.load(Ordering::Relaxed) {
            0 => Tier::Cold,
            1 => Tier::Warm,
            _ => Tier::Hot,
        }
    }
}

fn tier_to_u8(t: Tier) -> u8 {
    match t {
        Tier::Cold => 0,
        Tier::Warm => 1,
        Tier::Hot => 2,
    }
}

/// Everything needed to start an actor.
pub(crate) struct TorrentInit {
    pub id: TorrentId,
    pub epoch: u64,
    pub shared: Arc<Shared>,
    pub private: bool,
    /// The torrent's tracker allows peer exchange for private torrents (`trackers.toml`).
    pub tracker_pex: bool,
    pub has_metadata: bool,
    pub save_path: PathBuf,
    pub staged: bool,
    pub file_prios: Vec<u8>,
    pub priority: Priority,
    pub resume: Option<ResumeRecord>,
    pub counters: Arc<Counters>,
    pub download_allowed: bool,
    pub fresh: bool,
    pub force_recheck: bool,
    pub peers: Vec<SocketAddr>,
    /// Addresses the Cold record knew as seeds: not dialled while the torrent is upload-only.
    pub known_seeds: Vec<SocketAddr>,
    pub first: Vec<TorrentMsg>,
    pub up_limit: Option<u64>,
    /// The shared caps of the torrent's favorite tracker, if any.
    pub group: Option<Arc<crate::ratelimit::GroupBucket>>,
    /// Library paths chosen by the organizer (place & rename).
    pub placement: Option<crate::persist::Placement>,
    /// Files that exist under two edge names (see `edgefix`).
    pub edge_conflicts: Vec<crate::edgefix::Conflict>,
    /// Where unfinished data lives while `staged`.
    pub staging: Option<PathBuf>,
    pub tier: Tier,
    pub rx: Receiver<TorrentMsg>,
    pub tx: Sender<TorrentMsg>,
    pub live: Arc<LiveStats>,
}

/// Peers we refuse (bounded; see `events::MAX_BANNED`).
#[derive(Default)]
pub(crate) struct Banned {
    pub ips: HashSet<IpAddr>,
    pub addrs: HashSet<SocketAddr>,
    pub ids: HashSet<[u8; 20]>,
}

/// Retry backoff and consecutive-failure tracking for one peer address.
struct FailState {
    /// Escalating backoff step (capped at `MAX_ATTEMPTS`) used to space retries up to `MAX_RETRY_BACKOFF`.
    backoff: u8,
    /// Consecutive unconnected or forgettable failures; reset whenever a connected peer closes.
    unconnected: u8,
    /// Earliest instant this address may be dialed again.
    until: Instant,
}

/// Candidate peer addresses (bounded).
pub(crate) struct PeerPool {
    queue: VecDeque<SocketAddr>,
    known: HashSet<SocketAddr>,
    fails: HashMap<SocketAddr, FailState>,
    /// Addresses known to be seeds (complete peers that were of no use to us while we had nothing to
    /// download): not dialled while we are upload-only (nothing to trade), usable again the moment we want
    /// pieces. Not only candidates: a seed the torrent remembered across a demotion (SPEC §5.1) or that
    /// reached us stays one when a tracker hands its address over again. Bounded like `known`.
    seeds: HashSet<SocketAddr>,
}

/// Most addresses remembered per torrent.
const MAX_KNOWN_PEERS: usize = 512;
/// Consecutive unconnected dial failures before a dead address is forgotten.
const MAX_ATTEMPTS: u8 = 6;
/// Maximum retry backoff for a peer that closed (caps linear/escalating waits at 5 minutes).
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(300);
/// Known seeds a Cold torrent keeps (SPEC §5.1): 6 bytes each.
pub(crate) const MAX_COLD_SEEDS: usize = 64;

impl PeerPool {
    fn new() -> Self {
        Self { queue: VecDeque::new(), known: HashSet::new(), fails: HashMap::new(), seeds: HashSet::new() }
    }

    pub(crate) fn len(&self) -> usize {
        self.known.len()
    }

    /// Add a candidate; returns whether it was new and acceptable. Kept in its canonical form
    /// ([`crate::net::canonical`]), the form peers and the in-use set use.
    pub(crate) fn add(&mut self, a: SocketAddr) -> bool {
        self.insert(a, false)
    }

    /// Add candidates that just arrived (a tracker response, the DHT, a wake): returns how many are new and
    /// not known seeds, the ones a seeding torrent dials at once. While upload-only they go to the front of
    /// the queue, ahead of retries of addresses that failed before. An address already in `known` whose prior
    /// connection ended without re-queueing is put back in the queue so re-announced peers are never stranded.
    pub(crate) fn offer(&mut self, v: Vec<SocketAddr>, upload_only: bool) -> usize {
        let mut fresh = 0;
        for a in v {
            let canon = crate::net::canonical(a);
            if self.insert(canon, upload_only) {
                if !self.seeds.contains(&canon) {
                    fresh += 1;
                }
            } else if self.known.contains(&canon)
                && !(upload_only && self.seeds.contains(&canon))
                && !self.queue.contains(&canon)
            {
                self.queue.push_back(canon);
            }
        }
        fresh
    }

    fn insert(&mut self, a: SocketAddr, front: bool) -> bool {
        let a = crate::net::canonical(a);
        let ip = a.ip();
        if a.port() == 0 || ip.is_multicast() || ip.is_unspecified() {
            return false;
        }
        if self.known.len() >= MAX_KNOWN_PEERS || !self.known.insert(a) {
            return false;
        }
        if front {
            self.queue.push_front(a);
        } else {
            self.queue.push_back(a);
        }
        true
    }

    /// Is a known address one that is not a remembered seed (something an upload-only torrent would dial)?
    pub(crate) fn has_non_seed(&self) -> bool {
        self.known.iter().any(|a| !self.seeds.contains(a))
    }

    /// Up to `max` remembered seeds for the Cold record, the ones that are also candidates first (a wake
    /// hands those back from the peer cache).
    pub(crate) fn seeds_to_keep(&self, max: usize) -> Vec<SocketAddr> {
        let (mut v, rest): (Vec<SocketAddr>, Vec<SocketAddr>) = self.seeds.iter().partition(|a| self.known.contains(a));
        v.extend(rest);
        v.truncate(max);
        v
    }

    /// An address whose dial failed for want of a network: back in the queue, no strike.
    pub(crate) fn requeue(&mut self, a: SocketAddr) {
        if self.known.contains(&a) && !self.queue.contains(&a) {
            self.queue.push_back(a);
        }
    }

    /// Forget every strike and wait (the network is back).
    pub(crate) fn clear_backoff(&mut self) {
        self.fails.clear();
    }

    /// Clear retry backoff for a peer that proved live by delivering data.
    pub(crate) fn clear_fail(&mut self, a: SocketAddr) {
        if !self.fails.is_empty() {
            self.fails.remove(&crate::net::canonical(a));
        }
    }

    /// Put an address back for a later retry with backoff capped at [`MAX_RETRY_BACKOFF`].
    ///
    /// When `forget_after_max` is `true` (dials that never completed a handshake, protocol errors,
    /// or closes while upload-only), the address is forgotten after [`MAX_ATTEMPTS`] consecutive
    /// such failures. When `false` (peers that connected while downloading and later closed,
    /// snubbed, or were swapped out), `unconnected` resets to 0 and the address stays in the pool
    /// with capped backoff so long tracker intervals never starve a download.
    fn retry_later(&mut self, a: SocketAddr, after: Duration, now: Instant, forget_after_max: bool) {
        let a = crate::net::canonical(a);
        let ip = a.ip();
        if a.port() == 0 || ip.is_multicast() || ip.is_unspecified() {
            return;
        }
        if !self.known.contains(&a) {
            if self.known.len() >= MAX_KNOWN_PEERS {
                return;
            }
            self.known.insert(a);
        }
        let e = self.fails.entry(a).or_insert(FailState { backoff: 0, unconnected: 0, until: now });
        e.backoff = e.backoff.saturating_add(1).min(MAX_ATTEMPTS);
        if forget_after_max {
            e.unconnected = e.unconnected.saturating_add(1);
        } else {
            e.unconnected = 0;
        }
        let wait = (after * u32::from(e.backoff)).min(MAX_RETRY_BACKOFF);
        e.until = now + wait;
        if forget_after_max && e.unconnected >= MAX_ATTEMPTS {
            self.fails.remove(&a);
            self.known.remove(&a);
            self.seeds.remove(&a);
            self.queue.retain(|q| *q != a);
        } else if !self.queue.contains(&a) {
            self.queue.push_back(a);
        }
    }

    /// True when at least one queued candidate is eligible to be dialed right now (not in `skip`,
    /// not banned, not skipped as a seed, and not in backoff).
    pub(crate) fn has_ready(
        &self,
        now: Instant,
        skip: &HashSet<SocketAddr>,
        banned: &HashSet<IpAddr>,
        upload_only: bool,
    ) -> bool {
        self.queue.iter().any(|a| {
            self.known.contains(a)
                && !banned.contains(&a.ip())
                && !(upload_only && self.seeds.contains(a))
                && !skip.contains(a)
                && self.fails.get(a).is_none_or(|f| f.until <= now)
        })
    }

    pub(crate) fn is_seed(&self, a: &SocketAddr) -> bool {
        self.seeds.contains(&crate::net::canonical(*a))
    }

    /// Next address that is allowed to be tried now.
    fn next(
        &mut self,
        now: Instant,
        skip: &HashSet<SocketAddr>,
        banned: &HashSet<IpAddr>,
        upload_only: bool,
    ) -> Option<SocketAddr> {
        for _ in 0..self.queue.len() {
            let a = self.queue.pop_front()?;
            if !self.known.contains(&a) {
                continue;
            }
            if banned.contains(&a.ip()) {
                self.known.remove(&a);
                self.seeds.remove(&a);
                continue;
            }
            if upload_only && self.seeds.contains(&a) {
                // Dropped from the queue; `release_seeds` puts it back when we want pieces again.
                continue;
            }
            if skip.contains(&a) || self.fails.get(&a).is_some_and(|f| f.until > now) {
                self.queue.push_back(a);
                continue;
            }
            return Some(a);
        }
        None
    }

    /// Addresses remembered as seeds.
    #[cfg(test)]
    pub(crate) fn seed_count(&self) -> usize {
        self.seeds.len()
    }

    /// Dial `a` again first: a connection to that peer was closed as a duplicate of another
    /// (`events::after_duplicate`) and the other is gone too. It goes to the front of the queue, from wherever it
    /// was; an address whose wait after a failure has not passed yet keeps it (`next` skips it until then), and
    /// strikes stay as they are.
    pub(crate) fn redial(&mut self, a: SocketAddr) {
        let a = crate::net::canonical(a);
        if !self.known.contains(&a) {
            self.insert(a, true);
            return;
        }
        self.queue.retain(|q| *q != a);
        self.queue.push_front(a);
    }

    fn add_front(&mut self, a: SocketAddr) {
        if self.known.contains(&a) {
            self.queue.push_front(a);
        }
    }

    fn forget(&mut self, a: &SocketAddr) {
        let a = crate::net::canonical(*a);
        self.known.remove(&a);
        self.fails.remove(&a);
        self.seeds.remove(&a);
        self.queue.retain(|q| *q != a);
    }

    /// Remember that this address holds everything we have (no use to us while upload-only).
    pub(crate) fn mark_seed(&mut self, a: SocketAddr) {
        let a = crate::net::canonical(a);
        if self.seeds.len() < MAX_KNOWN_PEERS {
            self.seeds.insert(a);
        }
    }

    /// We want pieces again: every remembered seed is a candidate once more.
    pub(crate) fn release_seeds(&mut self) {
        let seeds = std::mem::take(&mut self.seeds);
        for a in seeds {
            if self.known.contains(&a) && !self.queue.contains(&a) {
                self.queue.push_back(a);
            }
        }
    }
}

/// What we know about the pieces a peer has.
pub(crate) enum PeerHave {
    /// No bitfield yet.
    Unknown,
    /// Everything.
    All,
    /// A set we track (only while we download).
    Set(Bitfield),
    /// Only a count (we are complete and need nothing from them).
    Count(u32),
}

/// An exponentially smoothed byte rate.
#[derive(Clone, Copy, Default)]
pub(crate) struct Rate {
    last: u64,
    pub per_sec: f64,
}

impl Rate {
    pub(crate) fn update(&mut self, total: u64, secs: f64) {
        let inst = total.saturating_sub(self.last) as f64 / secs.max(0.001);
        self.last = total;
        self.per_sec = if self.per_sec == 0.0 { inst } else { self.per_sec * 0.6 + inst * 0.4 };
        // The smoothing only approaches zero: an idle connection reads exactly 0 again.
        if self.per_sec < 1.0 {
            self.per_sec = 0.0;
        }
    }
}

/// A connected (or connecting) peer, torrent side.
// size: ~300 bytes + inflight list + optional bitfield
pub(crate) struct PeerEntry {
    pub tx: Sender<PeerCmd>,
    pub shared: Arc<PeerShared>,
    pub addr: SocketAddr,
    pub listen_addr: Option<SocketAddr>,
    pub incoming: bool,
    /// The connection runs over uTP.
    pub utp: bool,
    pub connected: bool,
    pub peer_id: [u8; 20],
    pub fast: bool,
    pub am_choking: bool,
    pub am_interested: bool,
    pub peer_choking: bool,
    pub peer_interested: bool,
    pub have: PeerHave,
    pub inflight: Vec<BlockRequest>,
    pub allowed_in: Vec<u32>,
    pub depth: u32,
    pub down: Rate,
    pub up: Rate,
    pub connected_at: Instant,
    pub last_block: Instant,
    /// The peer's last HAVE (it is still downloading, from anyone, while these keep coming).
    pub last_have: Option<Instant>,
    pub last_unchoked: Option<Instant>,
    /// When the remote peer most recently started choking us (or `Some(connected_at)` initially
    /// until its first unchoke); `None` while the peer is unchoking us.
    pub choked_since: Option<Instant>,
    pub snubbed_at: Option<Instant>,
    pub strikes: u32,
    pub client: Option<Box<str>>,
    pub upload_only: bool,
    pub has_pex: bool,
    pub has_metadata: bool,
    pub meta_size: u32,
    pub reqq: u32,
    pub pex_seq: u64,
    pub next_pex: Instant,
    pub no_refill_until: Option<Instant>,
    /// A change of our `upload_only` is still to be told to this peer (its command queue was full).
    pub readvertise_owed: bool,
    /// We closed this connection as a duplicate of another to the same peer (`events::on_connected`).
    pub dup_closed: bool,
}

/// Things that exist once the metadata is known.
pub(crate) struct Meta {
    pub layout: Arc<Layout>,
    pub comment: Option<String>,
    pub piece_count: u32,
    pub piece_len: u32,
    pub total_len: u64,
    /// Bytes of the wanted files (non-padding, priority above zero).
    pub wanted_len: u64,
    pub file_prio: Vec<u8>,
    pub picker: Option<Picker>,
    pub hashes: Option<Arc<[u8]>>,
    pub staged: bool,
}

/// The actor.
pub(crate) struct Torrent {
    pub id: TorrentId,
    pub epoch: u64,
    pub sh: Arc<Shared>,
    pub cfg: Arc<EngineConfig>,
    pub tx: Sender<TorrentMsg>,
    pub rx: Receiver<TorrentMsg>,
    pub ctx: Arc<PeerCtx>,
    pub live: Arc<LiveStats>,
    pub counters: Arc<Counters>,
    pub private: bool,
    /// The tracker's own setting (private torrents only); see `pex_allowed`.
    pub tracker_pex: bool,
    pub save_path: PathBuf,
    pub staging: Option<PathBuf>,
    pub placement: Option<crate::persist::Placement>,
    pub priority: Priority,
    pub meta: Option<Meta>,
    pub peers: HashMap<PeerKey, PeerEntry>,
    pub next_key: PeerKey,
    pub addrs_in_use: HashSet<SocketAddr>,
    pub pool: PeerPool,
    pub banned: Banned,
    pub download_allowed: bool,
    /// A write failed (disk full / read-only / denied): no more requests until the session restarts us.
    pub disk_blocked: bool,
    /// Peers (by peer id) one of whose connections we closed as a duplicate while another stayed: the addresses to
    /// dial if the one that stayed ends before the instant, or (`true`) none, because a connection to the peer was
    /// closed for cause (`events::after_duplicate`). Bounded by `MAX_DUP_LOST` (events.rs).
    pub dup_lost: HashMap<[u8; 20], (Vec<SocketAddr>, Instant, bool)>,
    pub downloading: bool,
    pub finished_reported: bool,
    pub tier: Tier,
    pub choker: Choker,
    pub slots: usize,
    /// Outgoing attempts a seeding torrent may still make now, and when it last earned one.
    pub seed_dials: u8,
    pub seed_dial_at: Instant,
    /// New non-seed addresses (tracker, DHT, a wake) not yet answered with a boost of dials.
    pub fresh_peers: usize,
    /// The last `connect_more` stopped with candidates left (the allowance or a budget was spent): the actor
    /// comes back soon to dial more, also with nobody connected.
    pub dials_pending: bool,
    /// The last tracker response said nobody is downloading: an upload-only torrent dials no one.
    pub no_leechers: bool,
    /// When `slots` was last taken from the allocator.
    pub slots_at: Instant,
    pub last_rechoke: Instant,
    /// When we last evicted a stalled/choking peer to make room for a replacement candidate.
    pub last_peer_swap: Option<Instant>,
    pub contrib: HashMap<u32, Vec<PeerKey>>,
    pub last_demand: Instant,
    pub uploading_since: Option<Instant>,
    pub rng: Rng,
    pub last_tick: Instant,
    pub last_resume: Instant,
    pub resume_dirty: bool,
    pub demote_sent: bool,
    /// The finished files are being moved out of `.incomplete`.
    pub finalizing: bool,
    pub shutting_down: bool,
    /// Told to stop while the finished files were being moved: answered (and the actor ends) once the move is over, so
    /// whoever stopped it (a removal that deletes the files) never finds them half moved.
    pub shutdown_after_finalize: Option<oneshot::Sender<ShutdownInfo>>,
    /// Wanted files whose pieces are 100% verified and waiting to move individually to `Final`.
    pub pending_file_moves: VecDeque<u32>,
    /// The one file currently moving via `move_file_to_final` (at most one in flight per torrent).
    pub moving_file: Option<u32>,
    /// Files whose per-file move failed while the download was still in progress; retried once all
    /// wanted pieces finish so a temporary destination fault never interrupts an active download.
    pub deferred_file_moves: HashSet<u32>,
    /// First move fault seen after `wanted_done`, held until remaining movable files in the queue
    /// finish moving.
    pub pending_move_fault: Option<(crate::peer::FaultKind, String)>,
    /// True once `TorrentReport::Finalized { keep_staged: true }` has been reported for the current
    /// wanted selection.
    pub partial_finalized_reported: bool,
    pub meta_fetch: Option<MetaFetch>,
    pub info_cache: Option<(Instant, Arc<[u8]>)>,
    pub info_loading: bool,
    pub meta_requests: Vec<(PeerKey, u32)>,
    pub pex_log: pex::PexLog,
    pub last_want_peers: Option<Instant>,
    pub checking: bool,
    pub start: Option<startup::StartParams>,
    pub pending_prios: Option<Vec<u8>>,
    /// A location switch that arrived while the actor was still starting up.
    pub pending_switch: Option<Box<Switch>>,
    /// Peers that arrived while the actor was starting up: our handshake is on its way to each
    /// ([`Torrent::answer_early`]); they are served once the torrent is ready.
    pub early: Vec<tokio::task::JoinHandle<Option<Box<IncomingConn>>>>,
    /// Last known file fingerprints, kept so periodic resume data does not lose them.
    pub fps: Option<Vec<Option<[u8; 20]>>>,
    /// Present from the first stream on; a torrent nobody streams has `None` and pays nothing.
    pub stream: Option<std::sync::Arc<crate::stream_source::StreamBus>>,
    /// A stream has live hints: bandwidth weight High.
    pub stream_boost: bool,
}

impl Torrent {
    fn new(init: TorrentInit) -> Self {
        let cfg = init.shared.cfg();
        let private = init.private;
        let pex = crate::policy::pex_allowed(cfg.pex_enabled, private, init.tracker_pex);
        let up_limit = init.up_limit;
        let ctx = Arc::new(PeerCtx {
            ih: init.id,
            our_id: init.shared.our_id,
            pex: std::sync::atomic::AtomicBool::new(pex),
            reserved: Reserved::ours_with(private, cfg.dht_enabled && init.shared.dht_running.load(Ordering::Relaxed)),
            disk: std::sync::OnceLock::new(),
            counters: init.counters.clone(),
            file_up: Default::default(),
            limiter: init.shared.limiter.clone(),
            torrent_up: crate::ratelimit::TorrentLimit::default(),
            group: crate::ratelimit::GroupSlot::default(),
            priority: AtomicU8::new(init.priority.to_u8()),
            pool: init.shared.pool.clone(),
            listen_port: init.shared.listen_port.clone(),
            version: cfg.client_version.clone(),
            metadata_size: AtomicU32::new(0),
            complete: AtomicBool::new(false),
            upload_only: AtomicBool::new(false),
            hold_uploads: AtomicBool::new(false),
            connect_timeout: cfg.connect_timeout,
            handshake_timeout: cfg.handshake_timeout,
            diag: init.shared.diag.clone(),
            encryption: cfg.encryption,
            plain_peers: init.shared.plain_peers.clone(),
            utp: init.shared.utp.clone(),
            utp_probe_timeout: cfg.utp_probe_timeout,
            proxy: init.shared.proxy.clone(),
        });
        ctx.torrent_up.set(up_limit);
        ctx.group.assign(init.group.clone());
        let now = Instant::now();
        let mut seed_bytes = [0u8; 8];
        seed_bytes.copy_from_slice(&init.id[..8]);
        let seed = u64::from_le_bytes(seed_bytes) ^ init.epoch;
        let mut t = Torrent {
            id: init.id,
            epoch: init.epoch,
            sh: init.shared,
            cfg,
            tx: init.tx,
            rx: init.rx,
            ctx,
            live: init.live,
            counters: init.counters,
            private,
            tracker_pex: init.tracker_pex,
            save_path: init.save_path,
            staging: init.staging,
            placement: init.placement,
            priority: init.priority,
            meta: None,
            peers: HashMap::new(),
            next_key: 1,
            addrs_in_use: HashSet::new(),
            pool: PeerPool::new(),
            banned: Banned::default(),
            download_allowed: init.download_allowed,
            disk_blocked: false,
            dup_lost: HashMap::new(),
            downloading: false,
            finished_reported: false,
            tier: init.tier,
            choker: Choker::new(seed),
            slots: 4,
            seed_dials: events::SEED_DIAL_RESERVE,
            seed_dial_at: now,
            fresh_peers: 0,
            dials_pending: false,
            no_leechers: false,
            slots_at: now,
            last_rechoke: now,
            last_peer_swap: None,
            contrib: HashMap::new(),
            last_demand: now,
            uploading_since: None,
            rng: Rng::seeded(seed ^ 0x9E37_79B9_7F4A_7C15),
            last_tick: now,
            last_resume: now,
            resume_dirty: false,
            demote_sent: false,
            finalizing: false,
            shutting_down: false,
            shutdown_after_finalize: None,
            pending_file_moves: VecDeque::new(),
            moving_file: None,
            deferred_file_moves: HashSet::new(),
            pending_move_fault: None,
            partial_finalized_reported: false,
            meta_fetch: None,
            info_cache: None,
            info_loading: false,
            meta_requests: Vec::new(),
            pex_log: pex::PexLog::new(),
            last_want_peers: None,
            checking: false,
            start: Some(startup::StartParams {
                resume: init.resume,
                fresh: init.fresh,
                force_recheck: init.force_recheck,
                staged: init.staged,
                file_prios: init.file_prios,
                has_metadata: init.has_metadata,
                first: init.first,
                edge_conflicts: init.edge_conflicts,
            }),
            pending_prios: None,
            pending_switch: None,
            early: Vec::new(),
            fps: None,
            stream: None,
            stream_boost: false,
        };
        for a in init.peers {
            t.pool.add(a);
        }
        for a in init.known_seeds {
            t.pool.mark_seed(a);
        }
        t
    }

    /// Send a report to the session without ever blocking the actor.
    pub(crate) fn report(&self, r: TorrentReport) {
        let msg = SessionMsg::Torrent { id: self.id, epoch: self.epoch, report: r };
        if let Err(tokio::sync::mpsc::error::TrySendError::Full(m)) = self.sh.session.try_send(msg) {
            let tx = self.sh.session.clone();
            tokio::spawn(async move {
                let _ = tx.send(m).await;
            });
        }
    }

    fn peer_cap(&self) -> usize {
        self.cfg.peer_cap(self.tier == Tier::Hot)
    }

    fn mode(&self) -> Mode {
        if self.downloading { Mode::Leeching } else { Mode::Seeding }
    }

    fn complete(&self) -> bool {
        self.ctx.complete.load(Ordering::Relaxed)
    }
}

/// Entry point of the actor task.
pub(crate) async fn run(init: TorrentInit) {
    let mut t = Torrent::new(init);
    match t.startup().await {
        Ok(startup::Flow::Run) => {}
        Ok(startup::Flow::Exit) => return,
        Err(fail) => {
            t.fault(fail);
            t.wait_for_shutdown().await;
            return;
        }
    }
    t.main_loop().await;
}

impl Torrent {
    async fn main_loop(&mut self) {
        let mut timer = Box::pin(tokio::time::sleep_until((Instant::now() + Duration::from_secs(3600)).into()));
        // The deadline the timer is set to; `None` once it fired and must be re-armed.
        let mut armed: Option<Instant> = None;
        loop {
            // Only ever move the deadline *earlier*. Re-arming on every message would push it out
            // forever while blocks stream in, and the periodic work would never run.
            let want = Instant::now() + self.next_wait();
            if armed.is_none_or(|a| want < a) {
                timer.as_mut().reset(want.into());
                armed = Some(want);
            }
            tokio::select! {
                msg = self.rx.recv() => {
                    let Some(m) = msg else { break };
                    if self.handle(m).await {
                        break;
                    }
                }
                _ = timer.as_mut() => {
                    self.sh.diag.wakeups.fetch_add(1, Ordering::Relaxed);
                    armed = None;
                    self.tick().await;
                }
            }
        }
        self.drop_storage();
    }

    /// After a fault the actor does nothing but wait to be told to stop.
    async fn wait_for_shutdown(&mut self) {
        while let Some(m) = self.rx.recv().await {
            if let TorrentMsg::Cmd(TorrentCmd::Shutdown(reply)) = m {
                let _ = reply.send(self.shutdown_info());
                break;
            }
        }
        self.drop_storage();
    }

    /// Returns true when the actor should exit.
    async fn handle(&mut self, m: TorrentMsg) -> bool {
        match m {
            TorrentMsg::Peer { key, ev } => self.on_peer_event(key, ev).await,
            TorrentMsg::PeerClosed { key, why, connected } => self.on_peer_closed(key, why, connected),
            TorrentMsg::PieceHashed { piece, result } => self.on_piece_hashed(piece, result),
            TorrentMsg::Incoming(c) => self.accept_incoming(*c),
            TorrentMsg::NetRestored => {
                if !self.peers.values().any(|p| p.connected) {
                    self.pool.clear_backoff();
                }
                self.connect_more(Instant::now());
            }
            TorrentMsg::EvictIdle => {
                let _ = self.evict_for_newcomer();
            }
            TorrentMsg::AddPeers(v) => {
                self.offer_peers(v);
                self.connect_more(Instant::now());
            }
            TorrentMsg::TrackerPeers(v, incomplete) => {
                self.no_leechers = incomplete == Some(0);
                self.offer_peers(v);
                self.connect_more(Instant::now());
            }
            TorrentMsg::InfoBytes(r) => self.on_info_bytes(r),
            TorrentMsg::Fingerprints(f) => self.on_fingerprints(f),
            TorrentMsg::Finalized(r) => {
                self.on_finalized(r);
                if let Some(reply) = self.shutdown_after_finalize.take() {
                    let _ = reply.send(self.shutdown_info());
                    return true;
                }
            }
            TorrentMsg::FileMoved { file, result } => {
                self.on_file_moved(file, result);
                if !self.finalizing
                    && self.moving_file.is_none()
                    && let Some(reply) = self.shutdown_after_finalize.take()
                {
                    let _ = reply.send(self.shutdown_info());
                    return true;
                }
            }
            TorrentMsg::Cmd(c) => return self.on_cmd(c),
        }
        false
    }

    fn on_cmd(&mut self, c: TorrentCmd) -> bool {
        match c {
            TorrentCmd::Shutdown(reply) => {
                self.shutting_down = true;
                for p in self.peers.values() {
                    let _ = p.tx.try_send(PeerCmd::Disconnect);
                }
                // The finished files are moving out of staging (a task of their own): the stop is answered when
                // the move is over (`Finalized` / `FileMoved`), never with an in-flight move cut off.
                self.pending_file_moves.clear();
                if self.finalizing || self.moving_file.is_some() {
                    self.shutdown_after_finalize = Some(reply);
                    return false;
                }
                let _ = reply.send(self.shutdown_info());
                return true;
            }
            TorrentCmd::SetFilePriorities(p) => self.set_file_priorities(p),
            TorrentCmd::Admit(on) => self.set_admitted(on),
            TorrentCmd::SetPriority(p) => {
                self.priority = p;
                self.publish_priority();
            }
            TorrentCmd::SetUpLimit(l) => self.ctx.torrent_up.set(l),
            TorrentCmd::SetGroup(g) => self.ctx.group.assign(g),
            TorrentCmd::SetTrackerPex(v) => {
                self.tracker_pex = v;
                self.refresh_pex();
            }
            TorrentCmd::ConfigChanged => {
                self.cfg = self.sh.cfg();
                // The proxy may have come on (SPEC §7H): direct connections go.
                self.drop_direct_peers();
                self.refresh_pex();
            }
            TorrentCmd::Detail(reply) => {
                let _ = reply.send(self.detail());
            }
            TorrentCmd::SwitchLocation(sw) => self.switch_location(*sw),
            TorrentCmd::Handle(reply) => {
                let _ = reply.send(self.ctx.disk.get().map(|d| d.handle.clone()));
            }
            TorrentCmd::StreamOpen { file, reply } => self.on_stream_open(file, reply),
            TorrentCmd::StreamHints => self.apply_stream_hints(),
        }
        false
    }

    /// Release storage state held for this torrent (partial pieces return their cache budget).
    fn drop_storage(&mut self) {
        let (Some(d), Some(m)) = (self.ctx.disk.get(), &self.meta) else { return };
        if let Some(p) = &m.picker {
            for piece in p.open_piece_ids() {
                d.handle.abort_piece(piece);
            }
        }
        d.handle.detach_hashes();
    }

    fn fault(&mut self, f: startup::Fail) {
        use crate::peer::{FaultKind, fault_kind_of_text};
        let (kind, message) = match f {
            startup::Fail::Missing(m) => (FaultKind::Missing, m),
            startup::Fail::Blocked(m) => (FaultKind::Blocked, m),
            // Not a storage error (those are `Fail::storage`): an I/O error's words may still say "disk full".
            startup::Fail::Error(m) => (fault_kind_of_text(&m), m),
        };
        self.report(TorrentReport::Fault { kind, message });
    }

    /// Peers worth reconnecting to after a restart.
    fn good_peers(&self) -> Vec<SocketAddr> {
        let mut v: Vec<(f64, SocketAddr)> = self
            .peers
            .values()
            .filter(|p| p.connected)
            .filter_map(|p| p.listen_addr.map(|a| (p.down.per_sec + p.up.per_sec, a)))
            .collect();
        v.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        v.into_iter().take(50).map(|(_, a)| a).collect()
    }

    fn shutdown_info(&self) -> ShutdownInfo {
        ShutdownInfo {
            resume: self.resume_record(None),
            peers: self.good_peers(),
            seeds: self.pool.seeds_to_keep(MAX_COLD_SEEDS),
        }
    }

    /// Resume data from the current state. `fps` carries file fingerprints when known.
    fn resume_record(&self, fps: Option<Vec<Option<[u8; 20]>>>) -> Option<ResumeRecord> {
        let m = self.meta.as_ref()?;
        let complete = self.complete();
        let bitfield = match (&m.picker, complete) {
            (_, true) => Vec::new(),
            (Some(p), false) => p.have().as_bytes().to_vec(),
            (None, false) => return None,
        };
        Some(ResumeRecord {
            complete,
            bitfield,
            fingerprints: fps.or_else(|| self.fps.clone()).unwrap_or_default(),
            saved_at: crate::util::unix_secs(),
        })
    }

    fn on_fingerprints(&mut self, fps: Vec<Option<[u8; 20]>>) {
        self.fps = Some(fps.clone());
        if let Some(r) = self.resume_record(Some(fps)) {
            self.report(TorrentReport::Resume(r));
        }
    }

    /// Bytes helper used by several submodules.
    pub(crate) fn bitfield_bytes(&self) -> (Bytes, bool, bool) {
        match &self.meta {
            Some(m) => match &m.picker {
                _ if self.complete() => (Bytes::new(), true, false),
                Some(p) if p.have().is_none() => (Bytes::new(), false, true),
                Some(p) => (Bytes::copy_from_slice(p.have().as_bytes()), false, false),
                None => (Bytes::new(), false, true),
            },
            None => (Bytes::new(), false, true),
        }
    }
}

#[cfg(test)]
mod rate_tests {
    use super::Rate;

    #[test]
    fn an_idle_rate_fades_to_exactly_zero() {
        let mut r = Rate::default();
        r.update(10_000_000, 1.0);
        assert!(r.per_sec > 0.0);
        let mut ticks = 0;
        while r.per_sec > 0.0 {
            r.update(10_000_000, 1.0);
            ticks += 1;
            assert!(ticks < 60, "rate never reached zero");
        }
    }
}

#[cfg(test)]
mod pool_tests {
    use super::PeerPool;
    use std::collections::HashSet;
    use std::net::SocketAddr;
    use std::time::Instant;

    /// An IPv4 peer that reached a dual-stack socket is reported IPv4-mapped (`::ffff:a.b.c.d`), while
    /// trackers and PEX hand out `a.b.c.d`. Kept in both forms, the pool held one address twice: the
    /// in-use check missed a connected peer (dialled again, a duplicate one side closes) and a seed marked
    /// in one form was dialled in the other while upload-only.
    /// A redial after a duplicate close (`events::after_duplicate`) puts an address first, but one whose wait after
    /// a failure has not passed yet keeps it. The failure: the redial cleared the strikes, so a peer that kept
    /// failing was dialled again at once whenever a connection to it ended near a duplicate.
    #[test]
    fn a_redial_keeps_the_wait_of_an_address_that_failed_before() {
        let failed: SocketAddr = "203.0.113.5:6881".parse().unwrap();
        let fine: SocketAddr = "203.0.113.6:6881".parse().unwrap();
        let (none, no_ips) = (HashSet::new(), HashSet::new());
        let now = Instant::now();
        let mut pool = PeerPool::new();
        pool.add(failed);
        pool.add(fine);
        assert_eq!(pool.next(now, &none, &no_ips, false), Some(failed));
        pool.retry_later(failed, std::time::Duration::from_secs(60), now, true);
        assert_eq!(pool.next(now, &none, &no_ips, false), Some(fine));
        pool.redial(failed);
        assert_eq!(pool.next(now, &none, &no_ips, false), None, "the failed address skipped its wait");
        pool.redial(fine);
        assert_eq!(pool.next(now, &none, &no_ips, false), Some(fine), "a redial without strikes is dialled at once");
    }

    /// A redial puts an address first even when it failed once long ago: strikes are not cleared by a connection
    /// that worked, so most addresses that ever reached us carry one. The failure: any strike sent the redial to
    /// the back of the queue, behind up to 512 others, and the peer was in practice not dialled again.
    #[test]
    fn a_redial_of_an_address_whose_old_wait_has_passed_is_dialled_first() {
        let old: SocketAddr = "203.0.113.5:6881".parse().unwrap();
        let (none, no_ips) = (HashSet::new(), HashSet::new());
        let now = Instant::now();
        let mut pool = PeerPool::new();
        pool.add(old);
        assert_eq!(pool.next(now, &none, &no_ips, false), Some(old));
        for n in 1..=3u8 {
            pool.add(SocketAddr::from(([203, 0, 113, 10 + n], 6881)));
        }
        // Back in the queue behind the others, with a wait that has passed by `later`.
        pool.retry_later(old, std::time::Duration::from_secs(1), now, true);
        pool.redial(old);
        let later = now + std::time::Duration::from_secs(5);
        assert_eq!(pool.next(later, &none, &no_ips, false), Some(old), "the redial waited behind other addresses");
    }

    #[test]
    fn an_ipv4_mapped_address_is_the_same_candidate_as_its_ipv4_form() {
        let mapped: SocketAddr = "[::ffff:203.0.113.5]:6881".parse().unwrap();
        let v4: SocketAddr = "203.0.113.5:6881".parse().unwrap();
        let now = Instant::now();
        let mut pool = PeerPool::new();
        assert!(pool.add(mapped));
        assert!(!pool.add(v4), "the same address twice");
        assert_eq!(pool.len(), 1);

        // Connected (the in-use set holds the IPv4 form, as accepted connections report it): not dialled.
        let in_use: HashSet<SocketAddr> = [v4].into();
        assert_eq!(pool.next(now, &in_use, &HashSet::new(), false), None);

        // Marked as a seed: not dialled while we are upload-only.
        pool.mark_seed(v4);
        assert_eq!(pool.seed_count(), 1);
        assert_eq!(pool.next(now, &HashSet::new(), &HashSet::new(), true), None);
        pool.release_seeds();
        assert_eq!(pool.next(now, &HashSet::new(), &HashSet::new(), false), Some(v4));
    }

    /// A seed the Cold record remembered is not yet a candidate when the actor starts; once a tracker hands
    /// its address back it must still be a seed: neither news (no boost of dials for it) nor dialled while
    /// we only upload. New addresses come first, ahead of retries.
    #[test]
    fn a_remembered_seed_named_again_by_a_tracker_is_no_candidate_while_upload_only() {
        let seed: SocketAddr = "203.0.113.7:6881".parse().unwrap();
        let old: SocketAddr = "203.0.113.8:6881".parse().unwrap();
        let leecher: SocketAddr = "203.0.113.9:6881".parse().unwrap();
        let now = Instant::now();
        let mut pool = PeerPool::new();
        pool.mark_seed(seed);
        assert!(pool.add(old));
        assert_eq!(pool.offer(vec![seed, leecher, old], true), 1, "only the leecher is news");
        assert_eq!(pool.next(now, &HashSet::new(), &HashSet::new(), true), Some(leecher));
        assert_eq!(pool.next(now, &HashSet::new(), &HashSet::new(), true), Some(old));
        assert_eq!(pool.next(now, &HashSet::new(), &HashSet::new(), true), None, "the seed is not dialled");
        assert_eq!(pool.seeds_to_keep(super::MAX_COLD_SEEDS), vec![seed]);
    }

    /// Failure: a peer that connected and later closed (EOF/snub/choke-swap) used to be deleted
    /// permanently after 4 retries or stranded in `known` with an empty `queue`, starving private
    /// torrents between 60-minute tracker announces.
    #[test]
    fn connected_peer_retry_never_forgets_and_caps_backoff() {
        let live: SocketAddr = "203.0.113.20:6881".parse().unwrap();
        let dead: SocketAddr = "203.0.113.21:6881".parse().unwrap();
        let no_ips = HashSet::new();
        let mut t = Instant::now();
        let mut pool = PeerPool::new();
        pool.add(live);
        pool.add(dead);

        // Connected peer closing repeatedly stays in the pool with backoff capped at MAX_RETRY_BACKOFF,
        // and a single transient dial timeout afterward does NOT immediately forget it.
        let skip_dead = HashSet::from([dead]);
        for _ in 0..10 {
            assert_eq!(pool.next(t, &skip_dead, &no_ips, false), Some(live));
            pool.retry_later(live, std::time::Duration::from_secs(60), t, false);
            assert!(!pool.has_ready(t, &skip_dead, &no_ips, false));
            t += super::MAX_RETRY_BACKOFF + std::time::Duration::from_secs(1);
            assert!(pool.has_ready(t, &skip_dead, &no_ips, false));
        }
        assert_eq!(pool.next(t, &skip_dead, &no_ips, false), Some(live));
        pool.retry_later(live, std::time::Duration::from_secs(30), t, true);
        t += super::MAX_RETRY_BACKOFF + std::time::Duration::from_secs(1);
        assert_eq!(pool.next(t, &skip_dead, &no_ips, false), Some(live), "one dial hiccup must not delete a previously connected peer");

        // Unconnected dead peer is forgotten after MAX_ATTEMPTS consecutive failures.
        let skip_live = HashSet::from([live]);
        for _ in 0..super::MAX_ATTEMPTS {
            assert_eq!(pool.next(t, &skip_live, &no_ips, false), Some(dead));
            pool.retry_later(dead, std::time::Duration::from_secs(30), t, true);
            t += super::MAX_RETRY_BACKOFF + std::time::Duration::from_secs(1);
        }
        assert_eq!(pool.next(t, &skip_live, &no_ips, false), None, "dead peer forgotten after MAX_ATTEMPTS");
    }

    /// Failure: re-offering an address that was previously popped from `queue` but remained in
    /// `known` was silently ignored by `offer`, stranding the peer forever.
    #[test]
    fn reoffering_a_previously_popped_peer_requeues_it_instead_of_ghosting() {
        let a: SocketAddr = "203.0.113.30:6881".parse().unwrap();
        let (none, no_ips) = (HashSet::new(), HashSet::new());
        let now = Instant::now();
        let mut pool = PeerPool::new();
        pool.offer(vec![a], false);
        assert_eq!(pool.next(now, &none, &no_ips, false), Some(a));
        assert_eq!(pool.next(now, &none, &no_ips, false), None);

        // Tracker announces `a` again: must be dialable again instead of ghosted.
        pool.offer(vec![a], false);
        assert_eq!(pool.next(now, &none, &no_ips, false), Some(a));
    }
}
