//! Periodic work, piece results, choking and tier changes.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use seedwell_storage::{Mode, PieceOutcome};
use seedwell_wire::target_depth;

use super::{DetailParts, PeerHave, Torrent, TorrentMsg, TorrentReport};
use crate::api::{FileInfo, FilePriority, PeerInfo};
use crate::choker::PeerView;
use crate::peer::PeerCmd;
use crate::picker::{Picker, piece_priorities};
use crate::tier::{self, Tier, TierInputs};

/// A peer that owes us blocks and sends none for this long is snubbed (requests reassigned at once).
const SNUB_AFTER: Duration = Duration::from_secs(30);
/// A snubbed peer that stays silent this much longer is dropped and cooled down so another peer
/// can take its place (60 s total silence).
const SNUB_DROP_AFTER: Duration = Duration::from_secs(30);
/// While downloading at `peer_cap()` with ready replacements in the pool, a peer that keeps
/// choking us with zero transfer for this long is swapped out for a fresh candidate.
const CHOKE_SWAP_AFTER: Duration = Duration::from_secs(120);
/// Minimum spacing between stalled-peer swaps so peer turnover stays smooth.
const PEER_SWAP_INTERVAL: Duration = Duration::from_secs(15);

impl Torrent {
    /// Called once startup finished and the torrent can talk to peers.
    pub(super) async fn after_ready(&mut self, first: Vec<TorrentMsg>) {
        let now = Instant::now();
        // Before the first peer is served: its extended handshake says whether we want anything.
        self.advertise_upload_only();
        if let Some(p) = self.pending_prios.take() {
            self.set_file_priorities(p);
        }
        if let Some(sw) = self.pending_switch.take() {
            self.switch_location(*sw);
        }
        self.publish_stats();
        self.serve_early().await;
        for m in first {
            self.handle(m).await;
        }
        self.connect_more(now);
        self.queue_completed_wanted_files();
        self.maybe_finalize();
    }

    /// The torrent's files live somewhere else now (SPEC 7A.5). The session persisted the change
    /// already; this makes storage use the new paths. Reads in flight finish on the old file
    /// (their descriptors stay valid), the next ones open the new path.
    pub(super) fn switch_location(&mut self, sw: super::Switch) {
        if self.ctx.disk.get().is_none() || self.meta.is_none() {
            // Still starting up: apply when the storage is attached. A newer switch replaces an
            // older one that never ran; its sender hears that nothing was done.
            if let Some(old) = self.pending_switch.replace(Box::new(sw))
                && let Some(r) = old.reply {
                    let _ = r.send(Err("superseded by a newer change of location".into()));
                }
            return;
        }
        let super::Switch { layout, save_path, staging, placement, renames, absent, reply } = sw;
        let result = self.apply_switch(layout, save_path, staging, placement, &renames, &absent);
        if let Some(r) = reply {
            let _ = r.send(result);
        }
    }

    pub(super) fn apply_switch(
        &mut self,
        layout: Arc<seedwell_storage::Layout>,
        save_path: PathBuf,
        staging: Option<PathBuf>,
        placement: Option<crate::persist::Placement>,
        renames: &[(PathBuf, PathBuf)],
        absent: &[PathBuf],
    ) -> Result<(), String> {
        let (Some(d), Some(m)) = (self.ctx.disk.get(), self.meta.as_mut()) else { return Err("storage is not attached".into()) };
        let ops = !renames.is_empty() || !absent.is_empty();
        if self.finalizing || self.moving_file.is_some() {
            // Finished files are being moved out of staging with the old layout's paths.
            return Err(super::SWITCH_BUSY.into());
        }
        let stage = staging.clone().filter(|_| m.staged);
        if m.staged {
            d.handle.set_paths_preserving_placed(save_path.clone(), stage);
        } else {
            d.handle.set_paths(save_path.clone(), stage);
        }
        if ops {
            let call = self.cfg.edge_hook.clone().map(|h| move || (h.0)());
            let r = d.handle.switch_layout_renaming(
                layout.clone(),
                renames,
                absent,
                call.as_ref().map(|c| c as &dyn Fn()),
            );
            r.map_err(|e| e.to_string())?;
        } else {
            d.handle.switch_layout(layout.clone()).map_err(|e| e.to_string())?;
        }
        m.layout = layout;
        self.save_path = save_path;
        self.staging = staging;
        self.placement = placement;
        // File fingerprints (size + mtime) stay valid: a move keeps both. Resume data is rewritten
        // with the next periodic save.
        self.resume_dirty = true;
        Ok(())
    }

    /// How long the actor may sleep.
    pub(super) fn next_wait(&self) -> Duration {
        let busy = !self.peers.is_empty() || self.downloading || self.checking || self.meta_fetch.is_some();
        if busy {
            return Duration::from_secs(1);
        }
        let now = Instant::now();
        let inputs = self.tier_inputs(now);
        let mut d = tier::next_check(&inputs, &self.cfg.tiers).unwrap_or(Duration::from_secs(3600));
        if self.resume_dirty {
            d = d.min((self.last_resume + self.cfg.resume_interval).saturating_duration_since(now));
        }
        // An upload-only torrent with nobody to dial (no leechers, or only known seeds) sleeps.
        let nothing_to_dial = self.upload_only_now() && (self.no_leechers || !self.pool.has_non_seed());
        if self.pool.len() > 0 && self.meta.is_some() && !nothing_to_dial {
            // Candidates left by a spent allowance or budget (a seed's boost meeting the global pace) are
            // dialled as the allowance comes back, not 15 s later.
            d = d.min(if self.dials_pending { Duration::from_secs(1) } else { Duration::from_secs(15) });
        }
        d.clamp(Duration::from_millis(500), Duration::from_secs(3600))
    }

    fn tier_inputs(&self, now: Instant) -> TierInputs {
        let still_placing = self.finalizing || self.moving_file.is_some() || !self.pending_file_moves.is_empty();
        TierInputs {
            tier: self.tier,
            downloading: self.downloading
                || still_placing
                || (!self.upload_only_now() && self.meta.as_ref().is_some_and(|m| m.picker.is_some())),
            verifying: self.checking,
            interested_peers: self.peers.values().filter(|p| p.peer_interested).count(),
            uploading_for: self.uploading_since.map(|s| now.saturating_duration_since(s)),
            last_demand: self.last_demand,
            now,
        }
    }

    pub(super) async fn tick(&mut self) {
        let now = Instant::now();
        if self.shutting_down {
            return;
        }
        // Never only on the edge the proxy came on (a missed notice, a peer that arrived while the torrent started).
        self.drop_direct_peers();
        self.sample_rates(now);
        self.expire_requests(now);
        self.refresh_all_interest();
        self.refill_all();
        self.swap_stalled_peer(now);
        self.connect_more(now);
        if now.saturating_duration_since(self.last_rechoke) >= self.cfg.rechoke_interval.min(Duration::from_secs(10)) {
            self.rechoke(now);
        } else {
            self.unchoke_waiting(now);
        }
        self.pex_tick(now);
        self.meta_tick(now);
        self.resume_tick(now);
        self.tier_tick(now);
        self.want_peers_tick(now);
        self.publish_stats();
    }

    /// Effective download cap for this torrent (the stricter of global and tracker group), if any.
    pub(super) fn effective_down_cap(&self) -> Option<u64> {
        use crate::ratelimit::Dir;
        match (self.sh.limiter.rate(Dir::Down), self.ctx.group.rate(Dir::Down)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    fn sample_rates(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.last_tick).as_secs_f64().max(0.001);
        self.last_tick = now;
        let down_cap = self.effective_down_cap();
        let (mut down, mut up) = (0.0f64, 0.0f64);
        let mut interested = 0u32;
        let mut uploading = 0u32;
        for p in self.peers.values_mut() {
            p.down.update(p.shared.down.load(Ordering::Relaxed), dt);
            p.up.update(p.shared.up.load(Ordering::Relaxed), dt);
            down += p.down.per_sec;
            up += p.up.per_sec;
            if p.peer_interested {
                interested += 1;
            }
            if p.up.per_sec > 0.0 {
                uploading += 1;
            }
            p.depth = match down_cap {
                // Under a download limit, keep per-peer request queues proportional so dozens of
                // peers do not flood the link's buffers or stall waiting for a slow slice.
                Some(cap) => {
                    let ceiling = target_depth(cap, 250, Some(p.reqq)).max(2);
                    target_depth(p.down.per_sec as u64, 250, Some(p.reqq)).clamp(2, ceiling)
                }
                None => target_depth(p.down.per_sec as u64, 250, Some(p.reqq)).max(8),
            };
        }
        if down > 0.0 || up > 0.0 {
            // Payload moving over established connections proves the network works (SPEC 7C.4c):
            // one clock read a second per busy torrent, none per packet. Without this a seed with
            // steady peers and no new handshakes reads two dead tracker hosts as an outage.
            self.sh.net.alive();
        }
        if up > 0.0 {
            self.uploading_since.get_or_insert(now);
            self.last_demand = now;
        } else {
            self.uploading_since = None;
        }
        if interested > 0 || self.downloading || self.checking {
            self.last_demand = now;
        }
        self.live.down_rate.store(down as u64, Ordering::Relaxed);
        self.live.up_rate.store(up as u64, Ordering::Relaxed);
        self.live.interested.store(interested, Ordering::Relaxed);
        self.live.uploading.store(uploading, Ordering::Relaxed);
        self.publish_peer_counts();
    }

    fn expire_requests(&mut self, now: Instant) {
        let mut drop_keys = Vec::new();
        let Some(pk) = self.meta.as_mut().and_then(|m| m.picker.as_mut()) else { return };
        for (k, p) in self.peers.iter_mut() {
            if let Some(at) = p.snubbed_at {
                if now.saturating_duration_since(at) >= SNUB_DROP_AFTER {
                    drop_keys.push(*k);
                }
                continue;
            }
            if p.inflight.is_empty() || now.saturating_duration_since(p.last_block) < SNUB_AFTER {
                continue;
            }
            // Snubbed: take the work back and let someone else do it.
            for r in p.inflight.drain(..) {
                pk.request_lost(r);
                let _ = p.tx.try_send(PeerCmd::Cancel(r));
            }
            p.snubbed_at = Some(now);
        }
        for k in drop_keys {
            self.disconnect(k);
        }
    }

    /// While downloading at `peer_cap()` with ready replacement candidates waiting in `PeerPool`,
    /// evict one snubbed or long-choked idle peer (at most once per [`PEER_SWAP_INTERVAL`]) so
    /// dead/choking peers are smoothly swapped for live candidates.
    fn swap_stalled_peer(&mut self, now: Instant) {
        if !self.downloading
            || self.upload_only_now()
            || self.shutting_down
            || self.checking
            || self.sh.net.held()
            || self.sh.proxy.held()
        {
            return;
        }
        let at_cap = self.peers.len() >= self.peer_cap() || (!self.sh.budget.has_room() && !self.peers.is_empty());
        if !at_cap {
            return;
        }
        if self.last_peer_swap.is_some_and(|t| now.saturating_duration_since(t) < PEER_SWAP_INTERVAL) {
            return;
        }
        if !self.pool.has_ready(now, &self.addrs_in_use, &self.banned.ips, false) {
            return;
        }
        let candidates = self.peers.iter().map(|(&key, p)| SwapCandidate {
            key,
            connected: p.connected,
            peer_choking: p.peer_choking,
            down_rate: p.down.per_sec,
            up_rate: p.up.per_sec,
            snubbed_at: p.snubbed_at,
            choked_since: p.choked_since,
        });
        if let Some(k) = pick_swap_victim(candidates, now) {
            self.last_peer_swap = Some(now);
            self.disconnect(k);
        }
    }

    /// Report our demand to the cross-torrent allocator and take the upload slots it grants.
    /// Called by every rechoke and by the first `interested` of an idle torrent, so a new leecher
    /// need not wait for the next rechoke: a torrent without demand holds 0 slots, which used to
    /// delay its first unchoke by up to 10 s (the "slow first unchoke" of the hot benchmark).
    pub(super) fn refresh_slots(&mut self, now: Instant) {
        self.slots_at = now;
        let interested = self.peers.values().filter(|p| p.connected && p.peer_interested).count();
        self.sh.alloc.report(self.id, interested as u32, self.effective_priority().weight(), now);
        self.slots = self
            .sh
            .alloc
            .slots_for(&self.id, self.cfg.total_upload_slots(), now)
            .max(usize::from(interested > 0));
    }

    /// Interested peers that `quick_unchoke` could not serve (it re-asks the allocator at most 4 times a
    /// second, so the third leecher of a torrent whose peers arrive within 250 ms of each other was left
    /// choked until the next 10 s rechoke) get a free slot at the next tick instead. Found as the 8-10 s
    /// tail of a hot-bench round over uTP, whose slower handshakes make such near-simultaneous arrivals likely.
    fn unchoke_waiting(&mut self, now: Instant) {
        let mut waiting: Vec<u32> = self
            .peers
            .iter()
            .filter(|(_, p)| p.connected && p.peer_interested && p.am_choking)
            .map(|(k, _)| *k)
            .collect();
        if waiting.is_empty() {
            return;
        }
        self.refresh_slots(now);
        let unchoked = self.peers.values().filter(|p| !p.am_choking).count();
        waiting.sort_unstable();
        for k in waiting.into_iter().take(self.slots.saturating_sub(unchoked)) {
            self.unchoke(k);
        }
    }

    /// Choke/unchoke decisions (every 10 s) and the demand report for the cross-torrent allocator.
    pub(super) fn rechoke(&mut self, now: Instant) {
        self.last_rechoke = now;
        self.refresh_slots(now);
        let mode = self.mode();
        let views: Vec<PeerView> = self
            .peers
            .iter()
            .filter(|(_, p)| p.connected)
            .map(|(k, p)| PeerView {
                key: *k,
                interested: p.peer_interested,
                unchoked: !p.am_choking,
                rate: match mode {
                    crate::choker::Mode::Leeching => p.down.per_sec as u64,
                    crate::choker::Mode::Seeding => p.up.per_sec as u64,
                },
                snubbed: p.snubbed_at.is_some(),
                last_unchoked: p.last_unchoked,
            })
            .collect();
        let set = self.choker.rechoke(&views, self.slots, mode, now);
        let keys: Vec<u32> = views.iter().map(|v| v.key).collect();
        for k in keys {
            let want = set.contains(&k);
            let choking = self.peers.get(&k).is_none_or(|p| p.am_choking);
            if want && choking {
                self.unchoke(k);
            } else if !want && !choking {
                self.choke(k);
            }
        }
    }

    fn resume_tick(&mut self, now: Instant) {
        if self.resume_dirty && now.saturating_duration_since(self.last_resume) >= self.cfg.resume_interval {
            self.last_resume = now;
            self.resume_dirty = false;
            if let Some(r) = self.resume_record(None) {
                self.report(TorrentReport::Resume(r));
            }
        }
        if let Some((at, _)) = &self.info_cache
            && now.saturating_duration_since(*at) > Duration::from_secs(60) {
                self.info_cache = None;
            }
    }

    fn want_peers_tick(&mut self, now: Instant) {
        if self.private || !self.downloading || self.peers.len() >= 8 || self.pool.len() >= 32 {
            return;
        }
        if self.last_want_peers.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(60)) {
            self.last_want_peers = Some(now);
            self.report(TorrentReport::WantPeers);
        }
    }

    fn tier_tick(&mut self, now: Instant) {
        if self.meta.is_none() {
            return;
        }
        let inputs = self.tier_inputs(now);
        // Only actual in-flight outbound dials (bounded by connect/handshake timeout, and capped to
        // +30 s past warm_to_cold) defer Warm -> Cold; never `dials_pending`, which can stay true
        // while the global half-open budget is busy and spin Warm at 500 ms.
        let dialing = self.peers.values().any(|p| !p.connected && !p.incoming)
            && now.saturating_duration_since(self.last_demand) < self.cfg.tiers.warm_to_cold + Duration::from_secs(30);
        let next = if inputs.downloading && self.meta.as_ref().is_some_and(|m| m.picker.is_some()) {
            // An incomplete torrent keeps its picker state: always Hot.
            Tier::Hot
        } else {
            let n = tier::next_tier(&inputs, &self.cfg.tiers);
            if n == Tier::Cold && dialing { Tier::Warm } else { n }
        };
        match (self.tier, next) {
            (a, b) if a == b => {}
            (Tier::Warm, Tier::Hot) => {
                self.tier = Tier::Hot;
                self.sh.diag.promotions.fetch_add(1, Ordering::Relaxed);
            }
            (Tier::Hot, Tier::Warm) => {
                self.tier = Tier::Warm;
                // Give Warm its full `warm_to_cold` lifetime before demoting to Cold instead of
                // double-demoting on the very next tick against the old Hot timestamp.
                self.last_demand = now;
                self.sh.diag.demotions.fetch_add(1, Ordering::Relaxed);
                self.trim_peers();
            }
            (_, Tier::Cold) if !self.demote_sent => {
                self.demote_sent = true;
                self.report(TorrentReport::Demote);
            }
            _ => {}
        }
        self.live.tier.store(
            match self.tier {
                Tier::Cold => 0,
                Tier::Warm => 1,
                Tier::Hot => 2,
            },
            Ordering::Relaxed,
        );
    }

    /// After a demotion to Warm, shrink the peer set to the smaller cap (idle peers first).
    fn trim_peers(&mut self) {
        let cap = self.peer_cap();
        if self.peers.len() <= cap {
            return;
        }
        let mut v: Vec<(u32, bool, f64)> = self
            .peers
            .iter()
            .map(|(k, p)| (*k, p.peer_interested, p.up.per_sec))
            .collect();
        v.sort_by_key(|a| (a.1, a.2.to_bits()));
        for (k, _, _) in v.into_iter().take(self.peers.len() - cap) {
            self.disconnect(k);
        }
    }

    pub(super) fn publish_stats(&self) {
        if let Some(m) = &self.meta {
            self.live
                .done_bytes
                .store(m.total_len.saturating_sub(self.counters.left()), Ordering::Relaxed);
            if let Some(pk) = &m.picker {
                self.counters.set_wanted_done(pk.wanted_done_bytes(m.wanted_len));
                self.live.wanted_remaining.store(pk.wanted_remaining_bytes(), Ordering::Relaxed);
            } else {
                self.live.wanted_remaining.store(0, Ordering::Relaxed);
            }
        }
    }

    // ---- pieces -------------------------------------------------------------------------

    pub(super) fn on_piece_hashed(&mut self, piece: u32, result: Result<PieceOutcome, (crate::peer::FaultKind, String)>) {
        match result {
            Ok(PieceOutcome::Verified(p)) => self.piece_verified(p),
            Ok(PieceOutcome::HashFailed(p)) => self.piece_failed(p),
            // Late duplicate blocks can make storage verify a piece twice; once we are a seed
            // its write is refused, which is harmless.
            Err(_) if self.complete() => {}
            Err((crate::peer::FaultKind::Blocked, e)) => self.on_disk_blocked(format!("storage error: {e}")),
            Err((kind, e)) => self.report(TorrentReport::Fault { kind, message: format!("storage error: {e}") }),
        }
        let _ = piece;
    }

    /// The disk stopped taking writes (full, read-only, permission denied). Keep what is
    /// verified and keep serving it (libtorrent's "upload mode"), ask for nothing more and tell
    /// the session, which retries later (10 min growing to 1 h).
    pub(super) fn on_disk_blocked(&mut self, message: String) {
        if self.disk_blocked {
            return;
        }
        self.disk_blocked = true;
        self.download_allowed = false;
        self.downloading = false;
        self.refresh_all_interest();
        self.report(TorrentReport::DiskBlocked { message });
    }

    fn piece_verified(&mut self, piece: u32) {
        let Some(m) = self.meta.as_mut() else { return };
        let Some(pk) = m.picker.as_mut() else { return };
        if pk.have().has(piece) {
            return;
        }
        // A piece that came from peers and passed its hash check is downloaded payload (SPEC 7B.2).
        self.counters.add_down(u64::from(pk.piece_size(piece)));
        pk.piece_verified(piece);
        if let Some(d) = self.ctx.disk.get() {
            // The bit first, then the epoch: a stream that saw "missing" and then awaits the epoch
            // cannot miss this piece (the ordering `PieceSource::subscribe` documents).
            d.have.set(piece);
            if let Some(bus) = &self.stream {
                bus.note_progress(piece, 0);
                bus.bump();
            }
        }
        self.counters.set_left(pk.left_bytes());
        let done = pk.wanted_done();
        let newly_done_files: Vec<u32> = if m.staged && !self.finalizing {
            let have = pk.have();
            let disk = self.ctx.disk.get();
            m.layout
                .files_of_piece(piece)
                .filter(|&i| {
                    !m.layout.file_is_padding(i)
                        && m.file_prio.get(i).copied().unwrap_or(2) > 0
                        && !disk.is_some_and(|d| d.handle.is_placed(i))
                        && m.layout.pieces_of_file(i).all(|p| have.has(p))
                })
                .map(|i| i as u32)
                .collect()
        } else {
            Vec::new()
        };
        self.contrib.remove(&piece);
        self.resume_dirty = true;
        self.last_demand = Instant::now();
        for p in self.peers.values() {
            if !p.connected {
                continue;
            }
            let already = match &p.have {
                PeerHave::Set(b) => b.has(piece),
                PeerHave::All => true,
                _ => false,
            };
            if !already {
                let _ = p.tx.try_send(PeerCmd::Have(piece));
            }
        }
        self.publish_stats();
        if done && !self.finished_reported {
            for f in newly_done_files {
                self.enqueue_file_move(f);
            }
            self.on_wanted_done();
        } else {
            for f in newly_done_files {
                self.enqueue_file_move(f);
            }
            self.pump_file_moves();
            self.refresh_all_interest();
        }
    }

    fn piece_failed(&mut self, piece: u32) {
        self.sh.diag.hash_failures.fetch_add(1, Ordering::Relaxed);
        let contributors = self.contrib.remove(&piece).unwrap_or_default();
        let Some(pk) = self.meta.as_mut().and_then(|m| m.picker.as_mut()) else { return };
        self.counters.add_corrupt(u64::from(pk.piece_size(piece)));
        // One contributor: it is the culprit. Several: retry from a single source to find out.
        pk.piece_failed(piece, contributors.len() > 1);
        if let Some(bus) = &self.stream {
            bus.note_progress(piece, 0);
        }
        if let [only] = contributors[..] {
            self.strike(only, 1);
        }
        self.refill_all();
    }

    /// Every wanted piece is verified.
    fn on_wanted_done(&mut self) {
        self.finished_reported = true;
        self.downloading = false;
        self.live.wanted_done.store(true, Ordering::Relaxed);
        self.live.wanted_remaining.store(0, Ordering::Relaxed);
        let (complete, files_completed, files_bytes) = match &self.meta {
            Some(m) => {
                let wanted: Vec<usize> = (0..m.layout.file_count())
                    .filter(|&i| !m.layout.file_is_padding(i) && m.file_prio.get(i).copied().unwrap_or(2) > 0)
                    .collect();
                let bytes = wanted.iter().map(|&i| m.layout.file_len(i)).sum();
                (m.picker.as_ref().is_none_or(|p| p.is_complete()), wanted.len() as u32, bytes)
            }
            None => (false, 0, 0),
        };
        let keys: Vec<u32> = self.peers.keys().copied().collect();
        for k in &keys {
            self.update_interest(*k);
        }
        self.advertise_upload_only();
        if complete {
            self.become_seed();
        } else {
            // Skipped files remain: the wanted ones still have to leave `.incomplete`.
            self.maybe_finalize();
        }
        self.drop_redundant_all();
        self.report(TorrentReport::Finished { complete, files_completed, files_bytes });
        self.resume_dirty = false;
        self.last_resume = Instant::now();
        if let Some(r) = self.resume_record(None) {
            self.report(TorrentReport::Resume(r));
        }
        if complete {
            self.spawn_fingerprints();
        }
    }

    /// All pieces present: free the picker and stop being a leecher.
    fn become_seed(&mut self) {
        self.ctx.complete.store(true, Ordering::Relaxed);
        let staged = self.meta.as_ref().is_some_and(|m| m.staged);
        if let Some(m) = self.meta.as_mut() {
            m.picker = None;
            m.hashes = None;
        }
        if let Some(d) = self.ctx.disk.get() {
            d.handle.detach_hashes();
            if !staged {
                d.handle.set_mode(Mode::Seed);
            }
        }
        for p in self.peers.values_mut() {
            p.have = match std::mem::replace(&mut p.have, PeerHave::Unknown) {
                PeerHave::Set(b) => PeerHave::Count(b.count_ones()),
                PeerHave::All => PeerHave::All,
                other => other,
            };
        }
        self.drop_redundant_all();
        let _ = staged;
        self.maybe_finalize();
    }

    /// Everything wanted is on disk (all pieces, or every wanted file when some are skipped) and
    /// the data still sits in `incomplete/.<torrent>/`: move finished wanted files to their place.
    pub(super) fn maybe_finalize(&mut self) {
        let staged = self.meta.as_ref().is_some_and(|m| m.staged);
        if !staged || self.finalizing {
            return;
        }
        if self.complete() {
            if self.moving_file.is_some() {
                // Let the single in-flight per-file move finish first; `on_file_moved` will call
                // `begin_finalize`.
                self.pending_file_moves.clear();
                return;
            }
            self.pending_file_moves.clear();
            self.begin_finalize();
        } else if self.live.wanted_done.load(Ordering::Relaxed) {
            self.deferred_file_moves.clear();
            self.pending_move_fault = None;
            self.queue_completed_wanted_files();
            self.pump_file_moves();
            self.maybe_finish_partial_finalize();
        }
    }

    fn enqueue_file_move(&mut self, file: u32) {
        if self.moving_file == Some(file)
            || self.pending_file_moves.contains(&file)
            || self.deferred_file_moves.contains(&file)
        {
            return;
        }
        self.pending_file_moves.push_back(file);
    }

    /// Queue every wanted file whose pieces are all verified (including 0-byte wanted files) that
    /// is still in staging.
    pub(super) fn queue_completed_wanted_files(&mut self) {
        let Some(m) = &self.meta else { return };
        if !m.staged || self.finalizing || self.complete() {
            return;
        }
        let Some(d) = self.ctx.disk.get() else { return };
        let have = m.picker.as_ref().map(|p| p.have());
        let wanted_done = self.live.wanted_done.load(Ordering::Relaxed);
        let mut to_queue = Vec::new();
        for i in 0..m.layout.file_count() {
            if m.layout.file_is_padding(i) || m.file_prio.get(i).copied().unwrap_or(2) == 0 {
                continue;
            }
            if d.handle.is_placed(i) {
                continue;
            }
            let len = m.layout.file_len(i);
            let ready = if len == 0 {
                wanted_done
            } else {
                have.is_some_and(|h| m.layout.pieces_of_file(i).all(|p| h.has(p)))
            };
            if ready {
                to_queue.push(i as u32);
            }
        }
        for f in to_queue {
            self.enqueue_file_move(f);
        }
        self.pump_file_moves();
    }

    /// True when every non-padding wanted file is already at `Location::Final`.
    fn all_wanted_placed(&self) -> bool {
        let Some(m) = &self.meta else { return false };
        if !m.staged {
            return true;
        }
        let Some(d) = self.ctx.disk.get() else { return false };
        (0..m.layout.file_count()).all(|i| {
            m.layout.file_is_padding(i)
                || m.file_prio.get(i).copied().unwrap_or(2) == 0
                || d.handle.is_placed(i)
        })
    }

    /// Start moving the next queued completed wanted file from `incomplete/.<torrent>/` to its
    /// final path. Runs without pausing uploads, writes to other files, or active streams.
    pub(super) fn pump_file_moves(&mut self) {
        if self.shutting_down || self.finalizing || self.moving_file.is_some() || self.disk_blocked {
            return;
        }
        let Some(d) = self.ctx.disk.get() else { return };
        let Some(m) = &self.meta else { return };
        if !m.staged {
            self.pending_file_moves.clear();
            return;
        }
        // When all wanted pieces are finished and multiple wanted files remain to move, pass the
        // full batch to the maintenance task so combined room is checked off the actor thread
        // before creating or copying any file.
        let batch_check: Vec<u32> = if self.live.wanted_done.load(Ordering::Relaxed) && self.pending_file_moves.len() > 1 {
            self.pending_file_moves
                .iter()
                .copied()
                .filter(|&f| {
                    let idx = f as usize;
                    idx < m.layout.file_count()
                        && !m.layout.file_is_padding(idx)
                        && m.file_prio.get(idx).copied().unwrap_or(2) > 0
                        && !d.handle.is_placed(idx)
                })
                .collect()
        } else {
            Vec::new()
        };
        while let Some(file) = self.pending_file_moves.pop_front() {
            let idx = file as usize;
            if idx >= m.layout.file_count()
                || m.layout.file_is_padding(idx)
                || m.file_prio.get(idx).copied().unwrap_or(2) == 0
                || d.handle.is_placed(idx)
            {
                continue;
            }
            let handle = d.handle.clone();
            let (_, part) = self.move_journals();
            let opts = seedwell_storage::FinalizeOptions {
                force_copy: self.cfg.force_copy_moves,
                reserve_bytes: crate::space::RESERVE,
                free_space: self.cfg.smart_add.free_space_override,
                ..Default::default()
            };
            let tx = self.tx.clone();
            let save = self.save_path.clone();
            self.moving_file = Some(file);
            tokio::spawn(async move {
                let r = async {
                    if batch_check.len() > 1 {
                        handle.check_move_room(batch_check, opts.clone())?.await?;
                    }
                    handle.move_file_to_final(file, part, opts)?.await
                }
                .await
                .map_err(|e| finalize_fault(&save, e));
                let _ = tx.send(TorrentMsg::FileMoved { file, result: r }).await;
            });
            return;
        }
    }

    pub(super) fn on_file_moved(&mut self, file: u32, r: Result<bool, (crate::peer::FaultKind, String)>) {
        self.moving_file = None;
        if self.shutting_down {
            self.pending_file_moves.clear();
            return;
        }
        match r {
            Ok(_) => {
                self.deferred_file_moves.remove(&file);
                if self.complete() && self.meta.as_ref().is_some_and(|m| m.staged) && !self.finalizing {
                    self.pending_file_moves.clear();
                    self.begin_finalize();
                    return;
                }
                self.pump_file_moves();
                self.maybe_finish_partial_finalize();
            }
            Err(_) if !self.live.wanted_done.load(Ordering::Relaxed) => {
                // While the download is still running in `incomplete/`, do not halt it because one
                // file's destination refused a move (full/read-only/away): keep moving other files
                // that can move and retry this file once all wanted pieces are safely downloaded.
                self.deferred_file_moves.insert(file);
                self.pump_file_moves();
            }
            Err((kind, message)) => {
                self.pending_move_fault.get_or_insert((kind, message));
                self.pump_file_moves();
                if self.moving_file.is_none()
                    && let Some((k, msg)) = self.pending_move_fault.take()
                {
                    if k == crate::peer::FaultKind::Blocked {
                        self.on_disk_blocked(msg);
                    } else {
                        self.report(TorrentReport::Fault { kind: k, message: msg });
                    }
                }
            }
        }
    }

    fn maybe_finish_partial_finalize(&mut self) {
        if self.finalizing
            || self.moving_file.is_some()
            || !self.pending_file_moves.is_empty()
            || self.complete()
            || self.partial_finalized_reported
            || !self.live.wanted_done.load(Ordering::Relaxed)
            || !self.meta.as_ref().is_some_and(|m| m.staged)
        {
            return;
        }
        if let Some((k, msg)) = self.pending_move_fault.take() {
            if k == crate::peer::FaultKind::Blocked {
                self.on_disk_blocked(msg);
            } else {
                self.report(TorrentReport::Fault { kind: k, message: msg });
            }
            return;
        }
        if !self.all_wanted_placed() {
            return;
        }
        // If no partial/edge data files remain in staging, remove our journals and prune the
        // staging folder (only pruning a shared `<save>/.incomplete` if no sibling torrent's
        // journals remain there).
        let staging = self.staging.clone().unwrap_or_else(|| self.save_path.join(".incomplete"));
        let shared_default = staging == self.save_path.join(".incomplete");
        if staging.is_dir() && !staging_has_data_files(&staging) {
            let (full, part) = self.move_journals();
            let _ = std::fs::remove_file(&part);
            let _ = std::fs::remove_file(&full);
            if !shared_default || !staging_has_any_journal(&staging) {
                seedwell_storage::prune_empty_staging(&staging);
            }
        }
        self.partial_finalized_reported = true;
        self.report(TorrentReport::Finalized { keep_staged: true });
    }

    /// Move all remaining files of a 100%-complete torrent out of `.incomplete` without blocking the actor.
    pub(super) fn begin_finalize(&mut self) {
        let Some(d) = self.ctx.disk.get() else { return };
        self.ctx.hold_uploads.store(true, Ordering::Relaxed);
        self.finalizing = true;
        let handle = d.handle.clone();
        let (full, part) = self.move_journals();
        let tx = self.tx.clone();
        let save = self.save_path.clone();
        // A move that copies (another volume) leaves the same room free as a download (the space rule): one that does
        // not fit fails before it copies anything, and waits for room.
        let opts = seedwell_storage::FinalizeOptions {
            force_copy: self.cfg.force_copy_moves,
            reserve_bytes: crate::space::RESERVE,
            free_space: self.cfg.smart_add.free_space_override,
            extra_journal: Some(part),
            ..Default::default()
        };
        tokio::spawn(async move {
            let r = async { handle.finalize(full, opts)?.await.map(|_| ()) }
                .await
                .map_err(|e| finalize_fault(&save, e));
            let _ = tx.send(TorrentMsg::Finalized(r)).await;
        });
    }

    /// The move's result. A failure is the same kind of fault as one met while downloading: the
    /// save location's volume gone (unplugged, a network drive that is disconnected) or a file
    /// missing waits for it and tries again (SPEC §5A, "Missing data"); a disk that refuses writes
    /// waits for room; anything else is an error until the user acts.
    pub(super) fn on_finalized(&mut self, r: Result<(), (crate::peer::FaultKind, String)>) {
        match r {
            Ok(()) => {
                let complete = self.complete();
                if let Some(d) = self.ctx.disk.get() {
                    d.handle.set_location(seedwell_storage::Location::Final);
                    d.handle.resume_writes();
                    if complete {
                        d.handle.set_mode(Mode::Seed);
                    }
                }
                if let Some(m) = self.meta.as_mut() {
                    m.staged = false;
                }
                self.finalizing = false;
                self.ctx.hold_uploads.store(false, Ordering::Relaxed);
                self.report(TorrentReport::Finalized { keep_staged: false });
                if complete {
                    self.spawn_fingerprints();
                }
            }
            Err((crate::peer::FaultKind::Blocked, message)) => {
                // The destination has no room (or refuses writes): keep serving what is verified while the session
                // waits for room (upload mode, SPEC §5A); its retry restarts the actor, whose move checks the room
                // before it copies anything. A file the move placed already is read at its final place (the handle
                // was told of each), also by a torrent with skipped files, which stays in download mode.
                self.finalizing = false;
                if self.complete()
                    && let Some(d) = self.ctx.disk.get() {
                        d.handle.set_mode(Mode::Seed);
                    }
                self.ctx.hold_uploads.store(false, Ordering::Relaxed);
                self.on_disk_blocked(message);
            }
            Err((kind, message)) => {
                self.finalizing = false;
                self.ctx.hold_uploads.store(false, Ordering::Relaxed);
                self.report(TorrentReport::Fault { kind, message });
            }
        }
    }

    /// The session's leave to download (the space rule): with it the actor asks for the blocks it wants; without it,
    /// it serves what it has and asks for nothing (blocks already on their way are still written).
    pub(super) fn set_admitted(&mut self, on: bool) {
        self.download_allowed = on && !self.disk_blocked;
        let wanted_done = self.meta.as_ref().is_none_or(|m| m.picker.as_ref().is_none_or(Picker::wanted_done));
        let was = self.downloading;
        self.downloading = self.download_allowed && !wanted_done;
        if was == self.downloading || self.meta.is_none() {
            return;
        }
        self.refresh_all_interest();
        if self.downloading {
            self.refill_all();
            self.connect_more(Instant::now());
        }
    }

    pub(super) fn set_file_priorities(&mut self, prios: Vec<u8>) {
        let Some(m) = self.meta.as_mut() else {
            self.pending_prios = Some(prios);
            return;
        };
        let n = m.layout.file_count();
        let mut fp = prios;
        fp.resize(n, 2);
        let pp = piece_priorities(
            m.piece_len,
            m.piece_count,
            (0..n).map(|i| (m.layout.file_start(i), m.layout.file_len(i), fp[i], m.layout.file_is_padding(i))),
        );
        m.wanted_len = (0..n).filter(|&i| !m.layout.file_is_padding(i) && fp[i] > 0).map(|i| m.layout.file_len(i)).sum();
        m.file_prio = fp;
        let Some(pk) = m.picker.as_mut() else { return };
        pk.set_priorities(pp);
        self.counters.set_wanted_done(pk.wanted_done_bytes(m.wanted_len));
        self.live.wanted_remaining.store(pk.wanted_remaining_bytes(), Ordering::Relaxed);
        let done = pk.wanted_done();
        let was_done = self.live.wanted_done.swap(done, Ordering::Relaxed);
        if !done {
            self.finished_reported = false;
            self.partial_finalized_reported = false;
            self.downloading = self.download_allowed;
            if let Some(d) = self.ctx.disk.get() {
                // Recreate the staging directory on demand if it was pruned while all previously
                // wanted files were complete at Final, and restore `.p.journal` so already-placed
                // files remain trusted on restart without a recheck.
                let _ = d.handle.ensure_root();
                if let Some(m) = &self.meta
                    && m.staged
                {
                    let placed = d.handle.placed();
                    if placed.iter().any(|&p| p) {
                        let (_, part) = self.move_journals();
                        if !part.exists() {
                            let _ = seedwell_storage::write_placed_journal(
                                &part,
                                m.layout.file_count(),
                                m.layout.placement_digest(),
                                &placed,
                            );
                        }
                    }
                }
            }
            if was_done {
                // The wanted set grew after it was finished: a download again (SPEC 8.3).
                self.report(TorrentReport::Unfinished);
            }
        } else if !self.finished_reported {
            self.on_wanted_done();
        } else if !self.all_wanted_placed() {
            // A newly selected file may already have all its pieces verified (e.g. a small file
            // sharing a boundary piece with an already-finished neighbor): move it to final now.
            self.partial_finalized_reported = false;
            self.queue_completed_wanted_files();
            self.maybe_finish_partial_finalize();
        }
        // Drop any deselected files waiting in the per-file move queue.
        if let Some(m) = &self.meta {
            self.pending_file_moves.retain(|&f| m.file_prio.get(f as usize).copied().unwrap_or(2) > 0);
        }
        self.advertise_upload_only();
        self.refresh_all_interest();
        self.refill_all();
        if !done {
            // Remembered seeds are candidates again.
            self.connect_more(Instant::now());
        }
    }

    pub(super) fn detail(&self) -> DetailParts {
        let mut files = Vec::new();
        let (mut piece_count, mut piece_len, mut comment) = (0, 0, None);
        if let Some(m) = &self.meta {
            piece_count = m.piece_count;
            piece_len = m.piece_len;
            comment = m.comment.clone();
            let complete = self.complete();
            let have = m.picker.as_ref().map(|p| p.have());
            let served = self.ctx.file_up.snapshot();
            let file_avail = if complete {
                None
            } else if self.peers.values().any(|p| p.connected && matches!(p.have, PeerHave::All)) {
                // Fast path: at least one connected full seed means every file is 100% available.
                Some(vec![1.0; m.layout.file_count()])
            } else {
                let mut any_peer = false;
                let mut counts = vec![0u16; piece_count as usize];
                for p in self.peers.values().filter(|p| p.connected) {
                    if let PeerHave::Set(bf) = &p.have {
                        any_peer = true;
                        for (idx, c) in counts.iter_mut().enumerate() {
                            if bf.has(idx as u32) {
                                *c = c.saturating_add(1);
                            }
                        }
                    }
                }
                if any_peer {
                    if let Some(h) = have {
                        for (idx, c) in counts.iter_mut().enumerate() {
                            if h.has(idx as u32) {
                                *c = c.saturating_add(1);
                            }
                        }
                    }
                    Some(crate::availability::compute_file_availability(&m.layout, &counts))
                } else {
                    None
                }
            };
            for i in 0..m.layout.file_count() {
                let len = m.layout.file_len(i);
                let range = m.layout.pieces_of_file(i);
                let path_ref = m.layout.file_path(i);
                let hidden_edge = matches!(path_ref, seedwell_storage::PathRef::Absolute(p) if crate::organize::is_hidden_edge(std::path::Path::new(p)));
                let skipped = m.file_prio.get(i).copied().unwrap_or(2) == 0;
                let done = if skipped && hidden_edge {
                    0
                } else if complete || len == 0 {
                    len
                } else if let Some(h) = have {
                    let total = range.len().max(1) as u64;
                    // A skipped file does not count pieces it only shares with a wanted neighbour.
                    let pk = m.picker.as_ref();
                    let got = range
                        .clone()
                        .filter(|&p| h.has(p) && !(skipped && pk.is_some_and(|k| k.piece_wanted(p))))
                        .count() as u64;
                    len * got / total
                } else {
                    0
                };
                let path = match path_ref {
                    seedwell_storage::PathRef::Relative(p) => p.to_string_lossy().into_owned(),
                    seedwell_storage::PathRef::Absolute(p) if hidden_edge => {
                        let proper = crate::organize::proper_edge(std::path::Path::new(p));
                        match proper.strip_prefix(&self.save_path) {
                            Ok(rel) => rel
                                .components()
                                .map(|c| c.as_os_str().to_string_lossy())
                                .collect::<Vec<_>>()
                                .join("/"),
                            Err(_) => proper.to_string_lossy().into_owned(),
                        }
                    }
                    seedwell_storage::PathRef::Absolute(p) => p.to_string_lossy().into_owned(),
                };
                let at_final = !m.staged || self.ctx.disk.get().is_some_and(|d| d.handle.is_placed(i));
                files.push(FileInfo {
                    path,
                    length: len,
                    done,
                    priority: FilePriority::from_u8(m.file_prio.get(i).copied().unwrap_or(2)),
                    padding: m.layout.file_is_padding(i),
                    uploaded: served.as_ref().and_then(|v| v.get(i)).copied().unwrap_or(0),
                    at_final,
                    availability: file_avail.as_ref().and_then(|v| v.get(i).copied()),
                });
            }
        }
        let pc = piece_count.max(1) as f32;
        let peers = self
            .peers
            .values()
            .filter(|p| p.connected)
            .map(|p| PeerInfo {
                addr: p.addr,
                client: p.client.as_deref().unwrap_or("").to_owned(),
                outgoing: !p.incoming,
                down_rate: p.down.per_sec as u64,
                up_rate: p.up.per_sec as u64,
                progress: match &p.have {
                    PeerHave::All => 1.0,
                    PeerHave::Set(b) => b.count_ones() as f32 / pc,
                    PeerHave::Count(n) => *n as f32 / pc,
                    PeerHave::Unknown => 0.0,
                },
                choking_us: p.peer_choking,
                choked_by_us: p.am_choking,
                interested: p.peer_interested,
                utp: p.utp,
                requests_in_flight: p.inflight.len() as u32,
                connected_secs: p.connected_at.elapsed().as_secs(),
                snubbed: p.snubbed_at.is_some(),
                upload_only: p.upload_only,
                has_pex: p.has_pex && self.pex_allowed(),
                // First, and acquired: the declines of the requests counted here are counted below.
                requests_received: p.shared.serving.requests.load(Ordering::Acquire),
                blocks_served: p.shared.serving.served.load(Ordering::Relaxed),
                requests_rejected: p.shared.serving.rejected.load(Ordering::Relaxed),
                last_request_secs: match p.shared.serving.last_request_ms.load(Ordering::Relaxed) {
                    0 => None,
                    at => Some(crate::util::unix_ms().saturating_sub(at) / 1000),
                },
            })
            .collect();
        DetailParts { files, peers, piece_count, piece_length: piece_len, comment }
    }
}

fn finalize_fault(save: &std::path::Path, e: seedwell_storage::StorageError) -> (crate::peer::FaultKind, String) {
    let message = match &e {
        seedwell_storage::StorageError::InsufficientSpace { needed, available } => format!(
            "Not enough space to move the finished files: {} needed, {} available",
            crate::util::human_bytes(*needed),
            crate::util::human_bytes(*available)
        ),
        // The folder the files go to is not there (its drive away, or the folder deleted): which, and the
        // way out (it holds nothing of the torrent's yet, so it may be made again).
        e @ (seedwell_storage::StorageError::MissingRoot | seedwell_storage::StorageError::UnreachableRoot { .. }) => {
            let line = if save.is_dir() {
                "a folder the finished files go to is not available: connect its drive, or create the folder again"
                    .to_string()
            } else {
                crate::util::folder_away("save", save, true)
            };
            match e {
                seedwell_storage::StorageError::UnreachableRoot { source } => format!("{line} ({source})"),
                _ => line,
            }
        }
        e => format!("moving the finished files failed: {e}"),
    };
    (crate::peer::fault_kind(&e), message)
}

/// True when `dir` directly contains any `.journal` file (used to avoid pruning a shared
/// `<save>/.incomplete` directory while another torrent's journal is present).
pub(crate) fn staging_has_any_journal(dir: &std::path::Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    rd.flatten().any(|e| {
        e.file_type().is_ok_and(|ft| ft.is_file())
            && e.file_name().to_string_lossy().ends_with(".journal")
    })
}

/// True when `dir` contains any non-journal, non-litter file (recursively). Used to decide whether
/// a partial torrent's `incomplete/.<torrent>/` folder still holds edge/partial data or can be
/// pruned completely.
pub(crate) fn staging_has_data_files(dir: &std::path::Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        let name = e.file_name();
        let s = name.to_string_lossy();
        if ft.is_dir() {
            if staging_has_data_files(&e.path()) {
                return true;
            }
        } else if ft.is_file() {
            if s.ends_with(".journal") || s == ".DS_Store" || s.starts_with("._") || s.eq_ignore_ascii_case("Thumbs.db") || s.eq_ignore_ascii_case("desktop.ini") {
                continue;
            }
            return true;
        }
    }
    false
}

#[derive(Clone, Copy)]
struct SwapCandidate {
    key: u32,
    connected: bool,
    peer_choking: bool,
    down_rate: f64,
    up_rate: f64,
    snubbed_at: Option<Instant>,
    choked_since: Option<Instant>,
}

/// Choose one stalled peer to evict when downloading at connection cap and ready candidates are waiting:
/// oldest snubbed zero-rate peer first, else longest-choked (`>= CHOKE_SWAP_AFTER`) zero-rate peer.
fn pick_swap_victim(candidates: impl IntoIterator<Item = SwapCandidate>, now: Instant) -> Option<u32> {
    let mut best_snub: Option<(Instant, u32)> = None;
    let mut best_choke: Option<(Instant, u32)> = None;
    for c in candidates {
        if !c.connected || c.down_rate != 0.0 || c.up_rate != 0.0 {
            continue;
        }
        if let Some(at) = c.snubbed_at
            && best_snub.is_none_or(|(t, k)| (at, c.key) < (t, k))
        {
            best_snub = Some((at, c.key));
        } else if c.peer_choking
            && let Some(at) = c.choked_since
            && now.saturating_duration_since(at) >= CHOKE_SWAP_AFTER
            && best_choke.is_none_or(|(t, k)| (at, c.key) < (t, k))
        {
            best_choke = Some((at, c.key));
        }
    }
    best_snub.or(best_choke).map(|(_, k)| k)
}

#[cfg(test)]
mod swap_tests {
    use super::*;

    /// Failure: a downloading torrent at its connection cap with idle choking peers never rotates
    /// them out for ready candidates, or evicts an actively uploading/freshly-choked peer instead of
    /// the oldest snubbed or long-choked zero-rate peer.
    #[test]
    fn swap_victim_prefers_oldest_snubbed_then_longest_choked_and_spares_active_peers() {
        let base = Instant::now();
        let now = base + Duration::from_secs(300);

        let mk = |key, connected, peer_choking, down_rate, up_rate, snubbed_at, choked_since| SwapCandidate {
            key,
            connected,
            peer_choking,
            down_rate,
            up_rate,
            snubbed_at,
            choked_since,
        };

        // Actively uploading or recently choked (< CHOKE_SWAP_AFTER) or still dialing: never evicted.
        assert_eq!(
            pick_swap_victim(
                [
                    mk(1, false, true, 0.0, 0.0, None, Some(base)),
                    mk(2, true, true, 0.0, 50_000.0, None, Some(base)),
                    mk(3, true, true, 0.0, 0.0, None, Some(now - Duration::from_secs(60))),
                ],
                now,
            ),
            None
        );

        // Among long-choked zero-rate peers, pick the one choked the longest.
        assert_eq!(
            pick_swap_victim(
                [
                    mk(10, true, true, 0.0, 0.0, None, Some(now - Duration::from_secs(150))),
                    mk(11, true, true, 0.0, 0.0, None, Some(now - Duration::from_secs(240))),
                ],
                now,
            ),
            Some(11)
        );

        // Any snubbed zero-rate peer takes priority over a long-choked peer, oldest snubbed first.
        assert_eq!(
            pick_swap_victim(
                [
                    mk(11, true, true, 0.0, 0.0, None, Some(now - Duration::from_secs(290))),
                    mk(20, true, false, 0.0, 0.0, Some(now - Duration::from_secs(20)), None),
                    mk(21, true, false, 0.0, 0.0, Some(now - Duration::from_secs(45)), None),
                ],
                now,
            ),
            Some(21)
        );
    }
}
