//! Peer events and request scheduling.

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use bytes::Bytes;
use crate::net::{Dial, PeerIo};
use seedwell_wire::{Bitfield, BlockRequest, Handshake, allowed_fast_set};

use super::{PeerEntry, PeerHave, Rate, Torrent, TorrentMsg, TorrentReport};
use crate::api::EngineEvent;
use crate::budget::{ConnPermit, HalfOpenPermit};
use crate::peer::{BlockAck, Close, ExtInfo, HaveSummary, PeerCmd, PeerEvent, PeerKey, PeerShared, PeerSpawn, Refusal, Welcome};
use crate::picker::{PickCtx, Received};

/// Most peers we ever ban per torrent.
const MAX_BANNED: usize = 1024;
/// How long after a duplicate's close the end of the connection we kept still leads to a redial.
const DUP_GRACE: Duration = Duration::from_secs(10);
/// Peers whose duplicate story is open at once (`Torrent::dup_lost`).
const MAX_DUP_LOST: usize = 64;
/// Outgoing attempts a seeding torrent keeps in hand between boosts (its first ones, and what the steady
/// pace saves up while it has nothing to dial).
pub(super) const SEED_DIAL_RESERVE: u8 = 4;
/// Dials a seeding torrent may make at once for the new addresses of a tracker response, a DHT lookup or
/// a wake (libtorrent's `torrent_connect_boost` is 30).
const SEED_CONNECT_BOOST: u8 = 30;
/// After the boost, a seeding torrent earns one more outgoing attempt this often.
const SEED_DIAL_EVERY: Duration = Duration::from_secs(1);
/// Outgoing attempts of a seeding torrent that may be connecting at the same time.
const SEED_MAX_CONNECTING: usize = 16;
/// Allowed-fast pieces kept per peer.
const MAX_ALLOWED_IN: usize = 32;

/// Among the three fastest unchoked peers by recent download rate (ties count as fast, so at the
/// start, when nobody has a rate yet, any peer qualifies).
fn is_fast_peer(peers: &std::collections::HashMap<PeerKey, PeerEntry>, key: PeerKey) -> bool {
    let Some(me) = peers.get(&key) else { return false };
    let faster = peers
        .iter()
        .filter(|(k, p)| **k != key && p.connected && !p.peer_choking && p.down.per_sec > me.down.per_sec)
        .count();
    faster < 3
}

impl Torrent {
    pub(super) fn is_banned(&self, a: SocketAddr) -> bool {
        // On loopback every test peer shares one IP, so only the exact address is banned there.
        self.banned.addrs.contains(&a) || (!a.ip().is_loopback() && self.banned.ips.contains(&a.ip()))
    }

    pub(super) fn accept_incoming(&mut self, c: super::IncomingConn) {
        let super::IncomingConn { stream, hs, addr, permit, answered } = c;
        // Proof the port is reachable from the Internet, even when this one is refused below.
        if !stream.is_utp() && crate::net::is_internet_v4(addr) {
            self.sh.incoming_public.fetch_add(1, Ordering::Relaxed);
            self.sh.last_incoming_public.store(crate::util::unix_secs(), Ordering::Relaxed);
        }
        let d = &self.sh.diag;
        if self.shutting_down
            || self.checking
            || self.is_banned(addr)
            || self.banned.ids.contains(&hs.peer_id)
        {
            d.refuse(Refusal::Peer);
            return;
        }
        if self.peers.len() >= self.peer_cap() && !self.drop_a_dial() && !self.evict_for_newcomer() {
            self.sh.diag.refuse(Refusal::Peer);
            return;
        }
        let d = &self.sh.diag;
        d.incoming_accepted.fetch_add(1, Ordering::Relaxed);
        self.spawn_peer(addr, Some((stream, hs, answered)), permit, None);
    }

    /// A peer that arrives while the torrent starts up (a Cold torrent woken by a peer reads its
    /// `.torrent` and looks at its files first, which takes seconds on a disk that has to spin up) gets
    /// our handshake at once, so that it does not give up on us (clients wait about 10 s for it, and back
    /// off for minutes after a failure); it is served when the torrent is ready.
    pub(super) fn answer_early(&mut self, c: Box<super::IncomingConn>) {
        const MAX_EARLY: usize = 64;
        if self.early.len() >= MAX_EARLY {
            self.sh.diag.refuse(Refusal::Peer);
            return;
        }
        let ours = Handshake { reserved: self.ctx.reserved, info_hash: self.ctx.ih, peer_id: self.ctx.our_id }.to_bytes();
        self.early.push(tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let mut c = c;
            c.stream.set_nodelay();
            tokio::time::timeout(Duration::from_secs(10), c.stream.write_all(&ours)).await.ok()?.ok()?;
            c.answered = true;
            Some(c)
        }));
    }

    /// Serve the peers [`Self::answer_early`] answered.
    pub(super) async fn serve_early(&mut self) {
        for h in std::mem::take(&mut self.early) {
            match h.await {
                Ok(Some(c)) => self.accept_incoming(*c),
                _ => self.sh.diag.refuse(Refusal::Handshake),
            }
        }
    }

    pub(super) fn spawn_peer(
        &mut self,
        addr: SocketAddr,
        incoming: Option<(PeerIo, Handshake, bool)>,
        permit: ConnPermit,
        half_open: Option<HalfOpenPermit>,
    ) -> PeerKey {
        let key = self.next_key;
        self.next_key = self.next_key.wrapping_add(1).max(1);
        let (ptx, prx) = crate::chan::channel(256);
        let shared = std::sync::Arc::new(PeerShared::default());
        let now = Instant::now();
        let is_in = incoming.is_some();
        let initial_depth = match self.effective_down_cap() {
            Some(cap) => {
                let peers = (self.peers.len() as u64).max(1);
                seedwell_wire::target_depth(cap / peers, 250, None).clamp(2, 16)
            }
            None => 16,
        };
        self.peers.insert(
            key,
            PeerEntry {
                tx: ptx,
                shared: shared.clone(),
                addr,
                listen_addr: (!is_in).then_some(addr),
                incoming: is_in,
                utp: incoming.as_ref().is_some_and(|(s, _, _)| s.is_utp()),
                connected: false,
                peer_id: [0; 20],
                fast: false,
                am_choking: true,
                am_interested: false,
                peer_choking: true,
                peer_interested: false,
                have: PeerHave::Unknown,
                inflight: Vec::new(),
                allowed_in: Vec::new(),
                depth: initial_depth,
                down: Rate::default(),
                up: Rate::default(),
                connected_at: now,
                last_block: now,
                last_have: None,
                last_unchoked: None,
                choked_since: Some(now),
                snubbed_at: None,
                strikes: 0,
                client: None,
                upload_only: false,
                has_pex: false,
                has_metadata: false,
                meta_size: 0,
                reqq: 250,
                pex_seq: 0,
                next_pex: now + Duration::from_secs(2),
                no_refill_until: None,
                readvertise_owed: false,
                dup_closed: false,
            },
        );
        self.addrs_in_use.insert(addr);
        let dial = self.dial_for(addr);
        let fut = crate::peer::run(Box::new(PeerSpawn {
            key,
            addr,
            incoming,
            dial,
            ctx: self.ctx.clone(),
            events: self.tx.clone(),
            cmds: prx,
            shared,
            permit,
            half_open,
        }));
        if std::env::var_os("SEEDWELL_SIZES").is_some() {
            eprintln!(
                "sizes: peer future {} B, TorrentMsg {} B, PeerCmd {} B, PeerEvent {} B, PeerEntry {} B, Torrent {} B, Torrent::run future n/a",
                std::mem::size_of_val(&fut),
                std::mem::size_of::<TorrentMsg>(),
                std::mem::size_of::<PeerCmd>(),
                std::mem::size_of::<PeerEvent>(),
                std::mem::size_of::<PeerEntry>(),
                std::mem::size_of::<Torrent>(),
            );
            eprintln!("sizes: {}", crate::peer::debug_sizes());
        }
        tokio::spawn(fut);
        key
    }

    /// Which transport to try for an outgoing connection (libtorrent-style: TCP unless the peer
    /// is known to speak uTP, with the other transport as the fallback).
    fn dial_for(&self, addr: SocketAddr) -> Dial {
        // Through the proxy only TCP exists (SPEC §7H).
        if self.ctx.utp().is_none() || !self.cfg.utp || self.sh.proxy.on() {
            return Dial::Tcp;
        }
        if !self.cfg.outgoing_tcp {
            return Dial::Utp;
        }
        let known = self.sh.utp_peers.lock().unwrap_or_else(|p| p.into_inner()).contains(&addr);
        if known { Dial::UtpThenTcp } else { Dial::TcpThenUtp }
    }

    fn send(&self, key: PeerKey, c: PeerCmd) -> bool {
        self.peers.get(&key).is_some_and(|p| p.tx.try_send(c).is_ok())
    }

    /// While the proxy is on (SPEC §7H), every connection that did not open through it goes: incoming ones, and
    /// those dialled directly before it came on, still opening or not. Called on every configuration change and on
    /// every tick, so a missed notice cannot keep one. A dial that has not chosen its way yet chooses the proxy.
    pub(super) fn drop_direct_peers(&self) {
        if !self.sh.proxy.on() {
            return;
        }
        for p in self.peers.values() {
            if p.incoming || p.shared.route.load(std::sync::atomic::Ordering::Relaxed) == crate::peer::ROUTE_DIRECT {
                p.shared.abort.notify_one();
                let _ = p.tx.try_send(PeerCmd::Disconnect);
            }
        }
    }

    /// Close a connection that duplicates another to the same peer; `on_peer_closed` dials the peer again if
    /// that leaves us with none (a peer on another rule may close the one we kept).
    fn close_duplicate(&mut self, key: PeerKey, peer_id: [u8; 20]) {
        if let Some(p) = self.peers.get_mut(&key) {
            p.dup_closed = true;
            p.peer_id = peer_id;
        }
        self.disconnect(key);
    }

    pub(super) fn disconnect(&self, key: PeerKey) {
        if let Some(p) = self.peers.get(&key) {
            let _ = p.tx.try_send(PeerCmd::Disconnect);
        }
    }

    /// Close once what is queued for the peer has gone out ([`PeerCmd::Leave`]).
    fn leave(&self, key: PeerKey) {
        if let Some(p) = self.peers.get(&key) {
            let _ = p.tx.try_send(PeerCmd::Leave);
        }
    }

    /// Keep the `upload_only` our extended handshakes say (BEP 21) in step with [`Self::upload_only_now`], and
    /// tell the connected peers when it changes. A peer that drops us as redundant learns from it that we
    /// want nothing more: without it a partial seed looks like a downloader, and the seed dials it right back.
    /// The connected peers alone are told: one still opening reads the new value when it sends its handshake.
    /// A peer whose command queue was full is told on a later call (each tick): the peer task compares with
    /// what it last said, so one told twice sends nothing more.
    pub(super) fn advertise_upload_only(&mut self) {
        let now = self.upload_only_now();
        let changed = self.ctx.upload_only.swap(now, Ordering::Relaxed) != now;
        for p in self.peers.values_mut().filter(|p| p.connected && (changed || p.readvertise_owed)) {
            p.readvertise_owed = p.tx.try_send(PeerCmd::ReadvertiseExt).is_err();
        }
    }

    pub(super) async fn on_peer_event(&mut self, key: PeerKey, ev: PeerEvent) {
        if !self.peers.contains_key(&key) {
            return;
        }
        match ev {
            PeerEvent::Connected { peer_id, reserved, utp } => self.on_connected(key, peer_id, reserved, utp),
            PeerEvent::Ext(info) => self.on_ext(key, info),
            PeerEvent::Choked => self.on_choked(key),
            PeerEvent::Unchoked => {
                if let Some(p) = self.peers.get_mut(&key) {
                    p.peer_choking = false;
                    p.choked_since = None;
                }
                self.fill_requests(key);
            }
            PeerEvent::Interested => {
                if let Some(p) = self.peers.get_mut(&key) {
                    p.peer_interested = true;
                }
                self.last_demand = Instant::now();
                self.quick_unchoke(key);
            }
            PeerEvent::NotInterested => {
                if let Some(p) = self.peers.get_mut(&key) {
                    p.peer_interested = false;
                }
            }
            PeerEvent::Have(i) => self.on_have(key, i),
            PeerEvent::Bitfield(b) => self.on_bitfield(key, &b),
            PeerEvent::HaveAll => self.set_peer_have_all(key),
            PeerEvent::HaveNone => {
                if let Some(p) = self.peers.get_mut(&key) {
                    p.have = PeerHave::Count(0);
                }
                self.attach_empty_set(key);
            }
            PeerEvent::AllowedFast(i) => {
                if let Some(p) = self.peers.get_mut(&key)
                    && p.allowed_in.len() < MAX_ALLOWED_IN && !p.allowed_in.contains(&i) {
                        p.allowed_in.push(i);
                    }
                self.fill_requests(key);
            }
            PeerEvent::Block { piece, begin, len, ack } => self.on_block(key, piece, begin, len, ack),
            PeerEvent::Rejected(r) => self.on_rejected(key, r),
            PeerEvent::Pex(addrs) => self.on_pex(addrs),
            PeerEvent::UploadOnly(v) => {
                if let Some(p) = self.peers.get_mut(&key) {
                    p.upload_only = v;
                }
                if !self.drop_if_redundant(key) {
                    self.publish_peer_counts();
                }
            }
            PeerEvent::MetaRequest(p) => self.on_meta_request(key, p),
            PeerEvent::MetaData { piece, total, data } => self.on_meta_data(key, piece, total, &data),
            PeerEvent::MetaReject(p) => self.on_meta_reject(key, p),
            PeerEvent::StorageFault(msg, crate::peer::FaultKind::Blocked) => self.on_disk_blocked(msg),
            PeerEvent::StorageFault(msg, kind) => {
                self.report(TorrentReport::Fault { kind, message: msg });
            }
        }
    }

    fn on_connected(&mut self, key: PeerKey, peer_id: [u8; 20], reserved: seedwell_wire::Reserved, utp: bool) {
        self.sh.net.alive();
        if self.banned.ids.contains(&peer_id) {
            if let Some(p) = self.peers.get(&key) {
                let addr = p.addr;
                if self.banned.addrs.len() < MAX_BANNED {
                    self.banned.addrs.insert(addr);
                }
                self.pool.forget(&addr);
            }
            self.disconnect(key);
            return;
        }
        // A connection already closed as a duplicate is not one to compare with: it is on its way out.
        if let Some((&old, q)) =
            self.peers.iter().find(|(k, q)| **k != key && q.connected && !q.dup_closed && q.peer_id == peer_id)
        {
            // The same client again. From the same host, over a connection of ours that has carried
            // nothing for a while, it is back after losing it (a router forgot the connection, say): the
            // old one is dead and only our idle timeout would notice, minutes later.
            // Both ends dialled at once (one connection ours and the other theirs, the one we have still new
            // and with no payload): both ends must keep the same one, or each closes the one the other kept.
            // As libtorrent does, the one the greater peer id dialled stays. The two may come from different
            // addresses of the same machine (IPv4 and IPv6, a LAN address and the public one), so the address
            // is not compared; a host that borrows a peer's id can only replace a connection that is new and
            // has carried nothing. Only while ours is new: a crossed dial that comes later (from an address
            // of ours the peer did not know it was using) never cuts a connection that is working; ends that
            // judge "new" differently at the boundary are caught by the redial (`after_duplicate`).
            // Otherwise (a later dial on the same side, or a crossed one later) the first stays.
            const STALE_AFTER: Duration = Duration::from_secs(10);
            const CROSSED_YOUNG: Duration = Duration::from_secs(5);
            let (new_ip, new_in) = self.peers.get(&key).map(|p| (p.addr.ip(), p.incoming)).unzip();
            let same_host = new_ip == Some(q.addr.ip());
            let age = Instant::now().saturating_duration_since(q.connected_at);
            let stale = same_host && q.up.per_sec == 0.0 && q.down.per_sec == 0.0 && age >= STALE_AFTER;
            let payload = q.shared.up.load(Ordering::Relaxed) + q.shared.down.load(Ordering::Relaxed);
            let crossed = new_in.is_some_and(|i| i != q.incoming) && age < CROSSED_YOUNG && payload == 0;
            let keep_new = stale || (crossed && new_in == Some(peer_id > self.sh.our_id));
            if !keep_new {
                self.close_duplicate(key, peer_id);
                return;
            }
            self.close_duplicate(old, peer_id);
        }
        let fast = self.ctx.reserved.both_fast(&reserved);
        let (bytes, all, none) = self.bitfield_bytes();
        let n = self.meta.as_ref().map(|m| m.piece_count);
        let have = match (all, none) {
            (true, _) if fast => HaveSummary::All,
            (true, _) => HaveSummary::Bitfield(match n {
                Some(n) => Bytes::copy_from_slice(Bitfield::have_all(n).as_bytes()),
                None => Bytes::new(),
            }),
            (_, true) => HaveSummary::None,
            _ => HaveSummary::Bitfield(bytes),
        };
        let mut allowed_fast = Vec::new();
        if fast
            && let (Some(n), Some(p)) = (n, self.peers.get(&key)) {
                allowed_fast = allowed_fast_set(&self.id, p.addr.ip(), n, 4);
                if let Some(d) = self.ctx.disk.get() {
                    allowed_fast.retain(|&i| d.have.get(i));
                }
            }
        if let Some(p) = self.peers.get_mut(&key) {
            p.connected = true;
            p.utp = utp;
            if utp {
                let c = if p.incoming { &self.sh.diag.utp_accepted } else { &self.sh.diag.utp_dialed };
                c.fetch_add(1, Ordering::Relaxed);
            }
            // A uTP connection we dialled proves the address speaks uTP; a TCP one after a
            // failed uTP probe proves the opposite.
            if !p.incoming {
                let mut known = self.sh.utp_peers.lock().unwrap_or_else(|e| e.into_inner());
                if utp {
                    known.insert(p.addr);
                } else {
                    known.forget(&p.addr);
                }
            }
            p.peer_id = peer_id;
            p.fast = fast;
            let now = Instant::now();
            p.connected_at = now;
            if p.peer_choking {
                p.choked_since = Some(now);
            }
        }
        if !self.send(key, PeerCmd::Welcome(Box::new(Welcome { have, allowed_fast, num_pieces: n }))) {
            self.disconnect(key);
        }
        self.publish_peer_counts();
    }

    fn on_ext(&mut self, key: PeerKey, info: ExtInfo) {
        let upload_only = info.upload_only;
        let mut learned: Option<SocketAddr> = None;
        let mut replaced: Option<SocketAddr> = None;
        let utp = self.peers.get(&key).is_some_and(|p| p.utp);
        if let Some(p) = self.peers.get_mut(&key) {
            p.client = info.client.map(String::into_boxed_str);
            p.upload_only = upload_only;
            p.has_pex = info.has_pex;
            p.has_metadata = info.has_metadata;
            p.meta_size = info.metadata_size.unwrap_or(0);
            p.reqq = info.reqq.unwrap_or(250).clamp(2, 500);
            if let Some(port) = info.listen_port.filter(|&p| p != 0) {
                let a = SocketAddr::new(p.addr.ip(), port);
                if p.listen_addr != Some(a) {
                    replaced = p.listen_addr.replace(a);
                    learned = Some(a);
                }
                if p.utp && p.incoming {
                    // Peers use one port for TCP and uTP; remember it for the next dial.
                    self.sh.utp_peers.lock().unwrap_or_else(|e| e.into_inner()).insert(a);
                }
            }
        }
        if let Some(a) = learned {
            // The peer is here: its listen address is not dialled while it is (a peer that dialled us
            // would otherwise get a second connection from us, which one side then closes as a duplicate).
            self.addrs_in_use.insert(a);
            if let Some(old) = replaced {
                self.release_addr(old);
            }
            self.pex_note_connected(a, upload_only, utp);
        }
        if self.meta_fetch.is_some() {
            self.meta_offer(key);
            self.meta_request_more();
        }
        if !self.drop_if_redundant(key) && upload_only {
            self.publish_peer_counts();
        }
    }

    fn on_choked(&mut self, key: PeerKey) {
        let Some(p) = self.peers.get_mut(&key) else { return };
        p.peer_choking = true;
        p.choked_since.get_or_insert_with(Instant::now);
        let mut reassigned = false;
        if !p.fast {
            // Without Fast a choke silently drops our queue.
            let lost: Vec<BlockRequest> = std::mem::take(&mut p.inflight);
            if !lost.is_empty()
                && let Some(pk) = self.meta.as_mut().and_then(|m| m.picker.as_mut())
            {
                for r in lost {
                    pk.request_lost(r);
                }
                reassigned = true;
            }
        }
        if reassigned {
            self.refill_all();
        }
    }

    fn attach_empty_set(&mut self, key: PeerKey) {
        let Some(m) = self.meta.as_ref() else { return };
        if m.picker.is_some()
            && let Some(p) = self.peers.get_mut(&key) {
                p.have = PeerHave::Set(Bitfield::new(m.piece_count));
            }
    }

    fn set_peer_have_all(&mut self, key: PeerKey) {
        if let Some(p) = self.peers.get_mut(&key) {
            // Replace any earlier knowledge so availability stays right.
            let old = std::mem::replace(&mut p.have, PeerHave::All);
            if let Some(pk) = self.meta.as_mut().and_then(|m| m.picker.as_mut()) {
                match old {
                    PeerHave::Set(b) => pk.remove_peer(Some(&b)),
                    PeerHave::All => pk.remove_peer(None),
                    _ => {}
                }
                pk.add_peer(None);
            }
        }
        if self.drop_if_redundant(key) {
            return;
        }
        self.publish_peer_counts();
        self.update_interest(key);
        self.fill_requests(key);
    }

    fn on_have(&mut self, key: PeerKey, piece: u32) {
        let Some(m) = self.meta.as_mut() else { return };
        let piece_count = m.piece_count;
        if piece >= piece_count {
            self.strike(key, 1);
            return;
        }
        let Some(p) = self.peers.get_mut(&key) else { return };
        p.last_have = Some(Instant::now());
        let was_complete = match &p.have {
            PeerHave::All => true,
            PeerHave::Set(b) => b.is_complete(),
            PeerHave::Count(n) => piece_count > 0 && *n >= piece_count,
            PeerHave::Unknown => false,
        };
        match (&mut p.have, m.picker.as_mut()) {
            (PeerHave::All, _) => {}
            (PeerHave::Set(b), Some(pk)) => {
                if b.set(piece) {
                    pk.peer_have(piece);
                }
            }
            (PeerHave::Count(n), None) => {
                *n = n.saturating_add(1);
                self.drop_if_redundant(key);
                return;
            }
            (h @ PeerHave::Unknown, Some(pk)) => {
                let mut b = Bitfield::new(piece_count);
                b.set(piece);
                pk.peer_have(piece);
                *h = PeerHave::Set(b);
            }
            (h @ PeerHave::Count(_), Some(pk)) => {
                let mut b = Bitfield::new(piece_count);
                b.set(piece);
                pk.peer_have(piece);
                *h = PeerHave::Set(b);
            }
            (h @ PeerHave::Unknown, None) => *h = PeerHave::Count(1),
            (_, None) => {}
        }
        let now_complete = match &p.have {
            PeerHave::All => true,
            PeerHave::Set(b) => b.is_complete(),
            PeerHave::Count(n) => piece_count > 0 && *n >= piece_count,
            PeerHave::Unknown => false,
        };
        if self.drop_if_redundant(key) {
            return;
        }
        if !was_complete && now_complete {
            self.publish_peer_counts();
        }
        self.update_interest(key);
        self.fill_requests(key);
    }

    fn on_bitfield(&mut self, key: PeerKey, bytes: &Bytes) {
        let Some(m) = self.meta.as_ref() else {
            // Metadata still missing: only remember that this peer has pieces.
            return;
        };
        let n = m.piece_count;
        let Ok(bf) = Bitfield::from_wire(bytes, n) else {
            self.strike(key, 3);
            self.disconnect(key);
            return;
        };
        let have_picker = self.meta.as_ref().is_some_and(|m| m.picker.is_some());
        if let Some(p) = self.peers.get_mut(&key) {
            let old = std::mem::replace(&mut p.have, PeerHave::Unknown);
            if let Some(pk) = self.meta.as_mut().and_then(|m| m.picker.as_mut()) {
                match old {
                    PeerHave::Set(b) => pk.remove_peer(Some(&b)),
                    PeerHave::All => pk.remove_peer(None),
                    _ => {}
                }
                pk.add_peer(Some(&bf));
            }
            p.have = if have_picker {
                PeerHave::Set(bf)
            } else {
                PeerHave::Count(bf.count_ones())
            };
        }
        if self.drop_if_redundant(key) {
            return;
        }
        self.publish_peer_counts();
        self.update_interest(key);
        self.fill_requests(key);
    }

    /// An upload-only torrent at its cap makes room for a newcomer (a leecher that just got our
    /// address from the tracker) by closing a redundant peer, else the longest-idle peer that is
    /// not interested in us. Returns whether room was made.
    /// Make room for a peer that reached us by giving up one of our own dials that has not connected
    /// yet: the peer that is here is worth more than one that may never answer.
    fn drop_a_dial(&mut self) -> bool {
        let Some(k) = self.peers.iter().filter(|(_, p)| !p.incoming && !p.connected).min_by_key(|(_, p)| p.connected_at).map(|(k, _)| *k) else {
            return false;
        };
        if let Some(p) = self.peers.get(&k) {
            p.shared.abort.notify_one();
        }
        true
    }

    pub(super) fn evict_for_newcomer(&mut self) -> bool {
        const STILL_DOWNLOADING: Duration = Duration::from_secs(60);
        if !self.upload_only_now() {
            return false;
        }
        let now = Instant::now();
        let idle_for = Duration::from_secs(10);
        let victim = self
            .peers
            .iter()
            .find(|(_, p)| self.peer_redundant(p))
            .map(|(k, _)| *k)
            .or_else(|| {
                self.peers
                    .iter()
                    .filter(|(_, p)| {
                        p.connected
                            && !p.peer_interested
                            && now.saturating_duration_since(p.connected_at) >= idle_for
                            && p.up.per_sec == 0.0
                            // A peer still downloading (from anyone) may want our pieces later:
                            // it stays until it is done (then it is redundant and goes anyway).
                            && p.last_have.is_none_or(|h| now.saturating_duration_since(h) >= STILL_DOWNLOADING)
                    })
                    .min_by_key(|(_, p)| p.connected_at)
                    .map(|(k, _)| *k)
            });
        let Some(k) = victim else { return false };
        self.drop_if_redundant(k);
        self.disconnect(k);
        true
    }

    /// Nothing we want is missing (complete, or a partial seed with every wanted piece): the
    /// torrent only serves, so a peer that can never want anything from us is of no use.
    pub(super) fn upload_only_now(&self) -> bool {
        let Some(m) = self.meta.as_ref() else { return false };
        self.complete() || m.picker.as_ref().is_some_and(|pk| pk.wanted_done())
    }

    /// Can this peer never be interested in us: it has every piece, or every piece we have?
    fn peer_redundant(&self, p: &PeerEntry) -> bool {
        let Some(m) = self.meta.as_ref() else { return false };
        if !p.connected {
            return false;
        }
        match &p.have {
            PeerHave::All => true,
            PeerHave::Count(n) if *n >= m.piece_count => true,
            _ if p.peer_interested => false,
            _ if p.upload_only => true,
            PeerHave::Set(b) => {
                b.is_complete()
                    || m.picker.as_ref().is_some_and(|pk| {
                        let ours = pk.have();
                        ours.count_ones() > 0 && ours.iter_ones_missing_from(b).next().is_none()
                    })
            }
            _ => false,
        }
    }

    /// libtorrent's "close redundant connections": while we are upload-only, drop a peer that has
    /// nothing to gain from us, and remember its address so it is not dialled again meanwhile.
    /// A plain local close: no strike, no log line. Returns whether the peer was dropped.
    pub(super) fn drop_if_redundant(&mut self, key: PeerKey) -> bool {
        if !self.upload_only_now() {
            return false;
        }
        let Some(p) = self.peers.get(&key) else { return false };
        if !self.peer_redundant(p) {
            return false;
        }
        if !p.incoming {
            self.pool.mark_seed(p.addr);
        }
        if let Some(a) = p.listen_addr {
            self.pool.mark_seed(a);
        }
        // What we queued last goes out first: the handshake saying we are upload-only tells the peer that
        // we are redundant to it too, so that it does not dial us back.
        self.leave(key);
        true
    }

    /// The same, for every connected peer (we just became upload-only).
    pub(super) fn drop_redundant_all(&mut self) {
        if !self.upload_only_now() {
            return;
        }
        let keys: Vec<PeerKey> = self.peers.keys().copied().collect();
        for k in keys {
            self.drop_if_redundant(k);
        }
    }

    /// Is there anything this peer has that we still want?
    fn peer_has_wanted(&self, p: &PeerEntry) -> bool {
        let Some(pk) = self.meta.as_ref().and_then(|m| m.picker.as_ref()) else {
            return false;
        };
        if !self.downloading {
            return false;
        }
        match &p.have {
            PeerHave::All => pk.wanted_missing() > 0,
            PeerHave::Set(b) => b.iter_ones_missing_from(pk.have()).any(|i| pk.is_wanted(i)),
            _ => false,
        }
    }

    pub(super) fn update_interest(&mut self, key: PeerKey) {
        let Some(p) = self.peers.get(&key) else { return };
        if !p.connected {
            return;
        }
        let want = self.peer_has_wanted(p);
        if want != p.am_interested {
            if self.send(key, PeerCmd::Interested(want)) {
                if let Some(p) = self.peers.get_mut(&key) {
                    p.am_interested = want;
                }
            } else {
                self.disconnect(key);
            }
        }
    }

    pub(super) fn refresh_all_interest(&mut self) {
        let keys: Vec<PeerKey> = self.peers.keys().copied().collect();
        for k in keys {
            self.update_interest(k);
        }
    }

    /// Unchoke at once if a slot is free, so a new leecher need not wait for the next rechoke.
    fn quick_unchoke(&mut self, key: PeerKey) {
        let unchoked = self.peers.values().filter(|p| !p.am_choking).count();
        let now = Instant::now();
        // Demand just changed: ask the allocator again (after the first two unchoked peers at most 4 times a
        // second per torrent, so a peer that toggles `interested` cannot make us sort the demand table all day).
        if unchoked >= self.slots
            && (self.slots == 0 || unchoked < 2 || now.saturating_duration_since(self.slots_at) >= Duration::from_millis(250))
        {
            self.refresh_slots(now);
        }
        if unchoked < self.slots {
            self.unchoke(key);
        }
    }

    pub(super) fn unchoke(&mut self, key: PeerKey) {
        if self.send(key, PeerCmd::Unchoke)
            && let Some(p) = self.peers.get_mut(&key) {
                p.am_choking = false;
                p.last_unchoked = Some(Instant::now());
            }
    }

    pub(super) fn choke(&mut self, key: PeerKey) {
        if self.send(key, PeerCmd::Choke)
            && let Some(p) = self.peers.get_mut(&key) {
                p.am_choking = true;
            }
    }

    /// Top up a peer's request queue.
    pub(super) fn fill_requests(&mut self, key: PeerKey) {
        if !self.downloading {
            return;
        }
        let now = Instant::now();
        let Some(m) = self.meta.as_mut() else { return };
        let Some(pk) = m.picker.as_mut() else { return };
        // Deadline mode: a stream with a late urgent head lets the few fastest peers race for it.
        let streaming = pk.has_hints();
        let fast = streaming && pk.wants_duplicates(now) && is_fast_peer(&self.peers, key);
        let Some(p) = self.peers.get_mut(&key) else { return };
        if !p.connected || !p.am_interested || p.snubbed_at.is_some() {
            return;
        }
        if p.no_refill_until.is_some_and(|t| now < t) {
            return;
        }
        let choked = p.peer_choking;
        if choked && p.allowed_in.is_empty() {
            return;
        }
        let depth = p.depth as usize;
        let room = depth.saturating_sub(p.inflight.len());
        // Refill in batches: a request message per block would double the chatter.
        // (a streamed torrent skips the batching: an urgent piece must not wait for a quarter of the queue)
        if room == 0 || (!p.inflight.is_empty() && room * 4 < depth && !streaming) {
            return;
        }
        let has = match &p.have {
            PeerHave::All => None,
            PeerHave::Set(b) => Some(b),
            _ => return,
        };
        let mut reqs = Vec::with_capacity(room);
        pk.pick(
            &PickCtx {
                peer: key,
                has,
                max: room,
                only: choked.then_some(&p.allowed_in[..]),
                inflight: &p.inflight,
                now,
                fast,
            },
            &mut reqs,
        );
        if reqs.is_empty() {
            return;
        }
        if p.inflight.is_empty() {
            p.last_block = now;
        }
        p.inflight.extend_from_slice(&reqs);
        if p.tx.try_send(PeerCmd::Requests(reqs.clone())).is_err() {
            let keep = p.inflight.len() - reqs.len();
            p.inflight.truncate(keep);
            for r in reqs {
                pk.request_lost(r);
            }
            let _ = p.tx.try_send(PeerCmd::Disconnect);
        }
    }

    pub(super) fn refill_all(&mut self) {
        let keys: Vec<PeerKey> = self.peers.keys().copied().collect();
        for k in keys {
            self.fill_requests(k);
        }
    }

    fn on_block(&mut self, key: PeerKey, piece: u32, begin: u32, len: u32, ack: BlockAck) {
        let req = BlockRequest { index: piece, begin, length: len };
        let now = Instant::now();
        if let Some(p) = self.peers.get_mut(&key) {
            if let Some(pos) = p.inflight.iter().position(|r| *r == req) {
                p.inflight.swap_remove(pos);
            }
            p.last_block = now;
            p.snubbed_at = None;
        }
        self.last_demand = now;
        let accepted = !matches!(ack, BlockAck::Duplicate);
        let mut accepted_new = false;
        if accepted {
            if let Some(pk) = self.meta.as_mut().and_then(|m| m.picker.as_mut()) {
                let r = pk.block_received(piece, begin);
                accepted_new = matches!(r, Received::Accepted { .. });
                if accepted_new
                    && let Some(bus) = &self.stream {
                        bus.note_progress(piece, pk.received_blocks(piece));
                    }
                // Endgame and urgent pieces of a stream both request a block more than once: the
                // copies other peers still owe are cancelled the moment one arrives.
                if matches!(r, Received::Accepted { .. }) && (pk.in_endgame() || pk.is_urgent_piece(piece)) {
                    for (k, q) in self.peers.iter_mut() {
                        if *k == key {
                            continue;
                        }
                        if let Some(pos) = q.inflight.iter().position(|x| *x == req) {
                            q.inflight.swap_remove(pos);
                            let _ = q.tx.try_send(PeerCmd::Cancel(req));
                        }
                    }
                }
            }
            if accepted_new {
                if let Some(p) = self.peers.get(&key) {
                    if !p.incoming {
                        self.pool.clear_fail(p.addr);
                    }
                    if let Some(la) = p.listen_addr {
                        self.pool.clear_fail(la);
                    }
                }
                let c = self.contrib.entry(piece).or_default();
                if !c.contains(&key) && c.len() < 8 {
                    c.push(key);
                }
            }
        }
        if let BlockAck::Complete(pending) = ack {
            let tx = self.tx.clone();
            tokio::spawn(async move {
                let result = pending.await.map_err(|e| (crate::peer::fault_kind(&e), e.to_string()));
                let _ = tx.send(TorrentMsg::PieceHashed { piece, result }).await;
            });
        }
        self.fill_requests(key);
    }

    fn on_rejected(&mut self, key: PeerKey, r: BlockRequest) {
        if let Some(p) = self.peers.get_mut(&key) {
            if let Some(pos) = p.inflight.iter().position(|x| *x == r) {
                p.inflight.swap_remove(pos);
            }
            p.no_refill_until = Some(Instant::now() + Duration::from_secs(1));
        }
        if let Some(pk) = self.meta.as_mut().and_then(|m| m.picker.as_mut()) {
            pk.request_lost(r);
        }
    }

    pub(super) fn strike(&mut self, key: PeerKey, weight: u32) {
        let max = self.cfg.max_hash_failures_per_peer;
        let Some(p) = self.peers.get_mut(&key) else { return };
        p.strikes += weight;
        if p.strikes >= max {
            self.ban(key);
        }
    }

    pub(super) fn ban(&mut self, key: PeerKey) {
        let Some(p) = self.peers.get(&key) else { return };
        let (addr, id) = (p.addr, p.peer_id);
        if self.banned.addrs.len() < MAX_BANNED {
            self.banned.addrs.insert(addr);
            self.banned.ips.insert(addr.ip());
            self.banned.ids.insert(id);
        }
        self.pool.forget(&addr);
        self.sh.diag.peers_banned.fetch_add(1, Ordering::Relaxed);
        self.sh.emit(EngineEvent::PeerBanned { id: self.id, addr });
        self.report(TorrentReport::Banned);
        self.disconnect(key);
    }

    pub(super) fn on_peer_closed(&mut self, key: PeerKey, why: Close, connected: bool) {
        let Some(p) = self.peers.remove(&key) else { return };
        self.release_addr(p.addr);
        if let Some(a) = p.listen_addr {
            self.release_addr(a);
        }
        if self.peers.is_empty() {
            // No peer left, so the actor stops ticking (`next_wait`): a last sampled rate would
            // otherwise stay published (and the menu bar arrow stay coloured) until the next tick.
            self.live.down_rate.store(0, Ordering::Relaxed);
            self.live.up_rate.store(0, Ordering::Relaxed);
        }
        if let Some(pk) = self.meta.as_mut().and_then(|m| m.picker.as_mut()) {
            for r in &p.inflight {
                pk.request_lost(*r);
            }
            match &p.have {
                PeerHave::Set(b) => pk.remove_peer(Some(b)),
                PeerHave::All => pk.remove_peer(None),
                _ => {}
            }
            pk.peer_gone(key);
        }
        if let Some(a) = p.listen_addr {
            self.pex_log.dropped(a);
        }
        // Meta requests this peer owed us go back to the pool.
        self.meta_peer_gone(key);
        let now = Instant::now();
        // A connection we closed as a duplicate, or one the other end closed: the peer may be left with none.
        let taken = if !(p.connected || p.dup_closed) {
            Vec::new()
        } else if p.dup_closed || matches!(why, Close::Eof | Close::Io(_)) {
            self.after_duplicate(&p, now)
        } else {
            // Closed for cause (a ban, bad data, a snub, a choke-out): never dialled again for a duplicate.
            self.no_redial(p.peer_id, now);
            Vec::new()
        };
        let upload_only = self.upload_only_now();
        let direct_dropped_for_proxy = !p.incoming
            && self.sh.proxy.on()
            && p.shared.route.load(Ordering::Relaxed) == crate::peer::ROUTE_DIRECT;
        match why {
            // Dialled again at once by `after_duplicate`: no strike for this close.
            _ if taken.contains(&p.addr) => {}
            // Actor shutting down: no retry bookkeeping needed.
            _ if self.shutting_down => {}
            // The tracker handed us our own address or wrong torrent: never dial it again.
            Close::Handshake("connected to ourselves" | "wrong info hash") if !p.incoming => self.pool.forget(&p.addr),
            _ if self.is_banned(p.addr) => {}
            // Local storage failure was our disk, not the peer.
            Close::Storage(_) if !p.incoming => self.pool.requeue(p.addr),
            // An outage (SPEC 7C.4c): the dial failed because of the network, not the peer. The
            // address is kept without a strike and tried again when the network is back.
            _ if !p.incoming && !connected && self.sh.net.held() => self.pool.requeue(p.addr),
            // The proxy is not working (SPEC §7H): the same, the peer is not to blame.
            _ if !p.incoming && !connected && self.sh.proxy.held() => self.pool.requeue(p.addr),
            // Aborted before connect (e.g. `drop_a_dial` making room for an incoming peer) or
            // direct peer dropped because proxy was turned on: requeue without a strike.
            Close::Local if !p.incoming && (!connected || direct_dropped_for_proxy) => self.pool.requeue(p.addr),
            // Local disconnect (snub drop, choke swap, tier trim): keep retryable with cooldown
            // instead of stranding the address in `known` with an empty `queue`. Intentionally
            // dropped redundant seeds stay parked in `seeds` until we want pieces again.
            // While upload-only, forget after MAX_ATTEMPTS so idle/evicted peers don't fill `known`.
            Close::Local => {
                if !p.dup_closed && !(upload_only && (self.pool.is_seed(&p.addr) || self.peer_redundant(&p))) {
                    if !p.incoming {
                        self.pool.retry_later(p.addr, Duration::from_secs(120), now, upload_only);
                    } else if !upload_only
                        && let Some(la) = p.listen_addr
                        && !taken.contains(&la)
                        && !self.is_banned(la)
                    {
                        self.pool.retry_later(la, Duration::from_secs(120), now, false);
                    }
                }
            }
            // Dial never connected: retry with backoff and forget after MAX_ATTEMPTS.
            _ if !connected && !p.incoming => self.pool.retry_later(p.addr, Duration::from_secs(30), now, true),
            // Connected peer closed: while downloading, keep in the pool with capped backoff
            // (never permanently lost between long tracker intervals) and remember incoming
            // seeders' listen ports so we can dial them back if they drop. While upload-only,
            // forget after MAX_ATTEMPTS so silent remote seeds do not saturate `known`.
            Close::Eof | Close::Io(_) | Close::Timeout => {
                if !p.incoming {
                    self.pool.retry_later(p.addr, Duration::from_secs(60), now, upload_only);
                } else if !upload_only
                    && let Some(la) = p.listen_addr
                    && !taken.contains(&la)
                    && !self.is_banned(la)
                {
                    self.pool.retry_later(la, Duration::from_secs(60), now, false);
                }
            }
            // Unbanned protocol error after connect: cool down and eventually forget if persistent.
            Close::Protocol(_) if !p.incoming => {
                self.pool.retry_later(p.addr, Duration::from_secs(120), now, true);
            }
            _ => {}
        }
        self.publish_peer_counts();
        self.refill_all();
        self.connect_more(now);
    }

    /// Both ends dialled at once and we closed one of the two connections as a duplicate (`on_connected`). A
    /// peer on another rule (Seedwell 0.1.24 and earlier keep the connection they saw first) may close the one
    /// we kept, and then neither end has a connection, and neither dials again: a duplicate's address is not
    /// requeued, and the kept one's would carry a strike. So once no connection to that peer is left, the
    /// addresses both connections used are dialled again at once (`PeerPool::redial`: an address that already
    /// has strikes keeps its wait), if the duplicate closed last or the kept one ended within `DUP_GRACE` of it.
    /// Called for a duplicate's close and for a close by the other end; a connection we closed for cause (a ban,
    /// bad data, a snub) goes to `no_redial` instead, and a banned address is never dialled again. Returns the
    /// addresses of this connection it took care of (now or later), so that their close gives no strike.
    fn after_duplicate(&mut self, p: &PeerEntry, now: Instant) -> Vec<SocketAddr> {
        let id = p.peer_id;
        let alive = self.peers.values().any(|q| q.peer_id == id && q.connected && !q.dup_closed);
        let closing_dup = self.peers.values().any(|q| q.peer_id == id && q.dup_closed);
        let entry = self.dup_lost.get(&id).filter(|e| now < e.1);
        if entry.is_some_and(|e| e.2) {
            // A connection to this peer was closed for cause meanwhile.
            if !alive && !closing_dup {
                self.dup_lost.remove(&id);
            }
            return Vec::new();
        }
        // An ordinary close, or one while a connection to the peer stays: nothing to do.
        if (!p.dup_closed && entry.is_none() && !closing_dup) || (alive && !p.dup_closed) {
            return Vec::new();
        }
        let mut own: Vec<SocketAddr> = p.listen_addr.into_iter().collect();
        if !p.incoming && !own.contains(&p.addr) {
            // The address we dialled: the extended handshake may have named another port (its local one,
            // behind a NAT that maps another), which a redial would not reach.
            own.push(p.addr);
        }
        let mut addrs = match self.dup_lost.remove(&id) {
            Some((v, until, _)) if now < until => v,
            _ => Vec::new(),
        };
        for a in &own {
            if !addrs.contains(a) {
                addrs.push(*a);
            }
        }
        if alive || closing_dup {
            // The rest is still to come: the kept one ending, or the duplicate's own close.
            self.keep_dup_lost(id, (addrs, now + DUP_GRACE, false), now);
        } else {
            for a in addrs {
                if !self.is_banned(a) {
                    self.pool.redial(a);
                }
            }
        }
        own
    }

    /// A connection to `id` was closed for cause while a duplicate's story was open: no redial for it.
    fn no_redial(&mut self, id: [u8; 20], now: Instant) {
        let open = self.dup_lost.contains_key(&id) || self.peers.values().any(|q| q.peer_id == id && q.dup_closed);
        if open {
            self.dup_lost.remove(&id);
            self.keep_dup_lost(id, (Vec::new(), now + DUP_GRACE, true), now);
        }
    }

    fn keep_dup_lost(&mut self, id: [u8; 20], v: (Vec<SocketAddr>, Instant, bool), now: Instant) {
        self.dup_lost.retain(|_, e| e.1 > now);
        if self.dup_lost.len() < MAX_DUP_LOST {
            self.dup_lost.insert(id, v);
        }
    }

    /// An address a peer used goes back to the dialable ones unless another connection still uses it
    /// (as its address, or as the listen address it told us).
    fn release_addr(&mut self, a: SocketAddr) {
        if !self.peers.values().any(|q| q.addr == a || q.listen_addr == Some(a)) {
            self.addrs_in_use.remove(&a);
        }
    }

    /// Dial candidates while there is room under the caps.
    pub(super) fn connect_more(&mut self, now: Instant) {
        self.dials_pending = false;
        if self.shutting_down || self.checking || self.meta.is_none() && self.meta_fetch.is_none() {
            return;
        }
        // An outage holds every dial (SPEC 7C.4c): nothing could connect, and every failure would
        // age the address.
        if self.sh.net.held() {
            return;
        }
        // The proxy is on and no server of it works (SPEC §7H): nothing is dialled, never directly.
        if self.sh.proxy.held() {
            return;
        }
        // A change not told on its edge is told here (this runs on every tick), before a dial says it.
        self.advertise_upload_only();
        // A complete torrent dials the leechers a tracker (or the DHT) names, promptly, as libtorrent
        // does (`torrent_connect_boost`): the new addresses of a response get a boost of up to
        // `SEED_CONNECT_BOOST` dials, then the rest follow at one per `SEED_DIAL_EVERY` (keeping up to
        // `SEED_DIAL_RESERVE` in hand), never more than `SEED_MAX_CONNECTING` connecting at once. Many of
        // those addresses are seeds, NAT'd leechers or dead hosts, so the dials are bounded over the whole
        // client too: they take at most half the half-open slots (downloads keep the rest) and
        // `budget::SEED_DIALS_PER_SEC` (200 seeding torrents answered by their trackers at once never dial
        // a storm), and a dial that has not connected counts as connecting, never as a connection.
        let upload_only = self.upload_only_now();
        if !upload_only {
            self.pool.release_seeds();
        }
        let fresh = std::mem::take(&mut self.fresh_peers);
        // Nobody is downloading (the tracker said so): a seeding torrent waits for them to come.
        if upload_only && self.no_leechers {
            return;
        }
        let seeding = self.upload_only_now();
        let mut allowance = 8;
        if seeding {
            if fresh > 0 {
                self.boost_seed_dials(fresh);
            }
            let every = SEED_DIAL_EVERY.as_millis();
            let earned = now.saturating_duration_since(self.seed_dial_at).as_millis() / every;
            if earned > 0 {
                let topped = (u128::from(self.seed_dials) + earned).min(u128::from(SEED_DIAL_RESERVE)) as u8;
                self.seed_dials = self.seed_dials.max(topped);
                self.seed_dial_at = now;
            }
            let connecting = self.peers.values().filter(|p| !p.connected && !p.incoming).count();
            allowance = usize::from(self.seed_dials).min(SEED_MAX_CONNECTING.saturating_sub(connecting));
        }
        let cap = self.peer_cap();
        let mut started = 0;
        // Stopped by the allowance or a seeding budget with candidates perhaps left: come back in a second
        // (`next_wait`). Not for a full connection cap: a closing connection calls here anyway.
        let mut held = false;
        while self.peers.len() < cap && self.sh.budget.has_room() {
            if started >= allowance {
                held = true;
                break;
            }
            let Some(addr) = self.pool.next(now, &self.addrs_in_use, &self.banned.ips, upload_only) else { break };
            if self.is_banned(addr) {
                self.pool.forget(&addr);
                continue;
            }
            let Some(permit) = self.sh.budget.try_connection() else {
                self.pool.add_front(addr);
                break;
            };
            let ho = if seeding { self.sh.budget.try_seed_half_open() } else { self.sh.budget.try_half_open() };
            let Some(ho) = ho else {
                self.pool.add_front(addr);
                held = seeding;
                break;
            };
            if seeding && !self.sh.budget.try_seed_dial(now) {
                self.pool.add_front(addr);
                held = true;
                break;
            }
            self.spawn_peer(addr, None, permit, Some(ho));
            started += 1;
            if seeding {
                self.seed_dials = self.seed_dials.saturating_sub(1);
            }
        }
        self.dials_pending = held;
    }

    /// New non-seed addresses reached a seeding torrent: dial up to `SEED_CONNECT_BOOST` of them at once.
    /// A Warm torrent whose boost does not fit its cap goes Hot for it, as it would for two interested
    /// peers: the Warm cap (8 connections) is the resting size of a seed nobody asked for, and a tracker
    /// naming leechers is demand. For a complete torrent Hot holds nothing more than Warm but the larger
    /// peer cap; with nobody interested it goes back to Warm (and Cold) on the usual idle times, which
    /// count from the last real demand.
    fn boost_seed_dials(&mut self, fresh: usize) {
        let boost = fresh.min(usize::from(SEED_CONNECT_BOOST)) as u8;
        self.seed_dials = self.seed_dials.max(boost);
        // Fresh non-seed candidates are demand: refresh last_demand so tier_tick does not
        // immediately demote the torrent right after promoting it for the boost.
        self.last_demand = Instant::now();
        if self.tier == crate::tier::Tier::Warm && self.peers.len() + usize::from(boost) > self.peer_cap() {
            self.tier = crate::tier::Tier::Hot;
            self.sh.diag.promotions.fetch_add(1, Ordering::Relaxed);
            self.live.tier.store(2, Ordering::Relaxed);
        }
    }

    /// Candidates from a tracker response, the DHT or a wake: new non-seed ones earn a seeding torrent a
    /// boost of dials at its next `connect_more` (which knows by then whether it is a seed). The row's
    /// known-peer count follows at once: an idle seed may not tick again for minutes.
    pub(super) fn offer_peers(&mut self, v: Vec<SocketAddr>) {
        let upload_only = self.upload_only_now();
        let fresh = self.pool.offer(v, upload_only);
        self.fresh_peers = self.fresh_peers.saturating_add(fresh);
        self.publish_peer_counts();
    }

    pub(super) fn publish_peer_counts(&self) {
        let piece_count = self.meta.as_ref().map_or(0, |m| m.piece_count);
        let connected = self.peers.values().filter(|p| p.connected).count();
        let seeds = self
            .peers
            .values()
            .filter(|p| {
                p.connected
                    && (p.upload_only
                        || match &p.have {
                            PeerHave::All => true,
                            PeerHave::Set(b) => b.is_complete(),
                            PeerHave::Count(n) => piece_count > 0 && *n >= piece_count,
                            PeerHave::Unknown => false,
                        })
            })
            .count();
        self.live.peers.store(connected as u32, Ordering::Relaxed);
        self.live.seeds.store(seeds as u32, Ordering::Relaxed);
        self.live.known.store(connected.max(self.pool.len()) as u32, Ordering::Relaxed);
    }
}
