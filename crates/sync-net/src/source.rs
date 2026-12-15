//! The puller's [`ChunkSource`] over the network: requests go to the connected devices that hold the
//! version, spread by how much each has in flight, LAN first.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::task::JoinSet;
use tokio::time::Instant;
use seedwell_sync::pull::{ChunkRequest, ChunkSource, FetchError, StreamAsk, StreamFail, StreamGot};
use seedwell_sync_proto::ids::FolderId;
use seedwell_sync_proto::msg::{Request, ResponseCode, StreamRequest};

use crate::shared::{Ctx, PeerHandle};

/// Requests not answered in this time (from when each was asked) are given up (and asked of another device, or again
/// next round).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// The slowest link a piece of a stream is waited for at: below it, a piece times out (and is asked again).
const STREAM_FLOOR_RATE: u64 = 16 << 10;

/// How long a piece of `len` bytes of a stream is waited for: [`REQUEST_TIMEOUT`] plus its bytes at
/// [`STREAM_FLOOR_RATE`]. The time includes the maker's wait for its upload limit and its serving budget, so a piece of
/// 8 MiB has about 9 minutes; a session that dies ends the wait at once anyway.
pub(crate) fn stream_timeout(len: u32) -> Duration {
    REQUEST_TIMEOUT + Duration::from_secs(u64::from(len).div_ceil(STREAM_FLOOR_RATE))
}

/// The connected device to stream an unhashed version from: its maker, the one device that can (it signs the hashed
/// form); never another that announces the unhashed form as held, however close.
pub(crate) fn stream_peer(peers: Vec<Arc<PeerHandle>>, maker: seedwell_sync_proto::ids::ShortId) -> Option<Arc<PeerHandle>> {
    peers.into_iter().find(|p| p.device.short() == maker)
}

/// Fetches chunks of one folder from connected peers. Used on a blocking thread.
pub struct NetSource {
    ctx: Arc<Ctx>,
    folder: FolderId,
    rt: Handle,
}

impl NetSource {
    /// A source for `folder`, running its requests on `rt`.
    pub fn new(ctx: Arc<Ctx>, folder: FolderId, rt: Handle) -> Self {
        NetSource { ctx, folder, rt }
    }

    /// The connected peers that share the folder and hold the version, best first.
    fn holders(&self, req: &ChunkRequest, avoid: Option<&Arc<PeerHandle>>) -> Vec<Arc<PeerHandle>> {
        let mut peers: Vec<Arc<PeerHandle>> = self
            .ctx
            .registry
            .peers()
            .into_iter()
            .filter(|p| p.access(&self.folder).is_some() && req.holders.contains(&p.device.short()) && trusted(p, &self.folder))
            .filter(|p| avoid.is_none_or(|a| !Arc::ptr_eq(a, p)))
            .collect();
        peers.sort_by_key(|p| (!p.lan, p.inflight.load(Ordering::Relaxed)));
        peers
    }
}

impl ChunkSource for NetSource {
    /// About 4 s of the links to `holders` that requests go to (the connected ones of the best kind, LAN first:
    /// [`Self::holders`]), at most `max` ([`crate::limit::size_window`] of their measured rates and of the download
    /// limit where it applies). A file a host asks for meanwhile is given way to between windows, so it waits for the
    /// rest of one window: about 4 s, longer below 256 KiB/s (the 1 MiB floor) or for a chunk bigger than the window
    /// (a window holds at least one, up to 16 MiB). Each window takes 4 s of the device's whole rate and of the whole
    /// limit: windows of other lanes and folders running at once add up.
    fn window(&self, holders: &[seedwell_sync_proto::ids::ShortId], max: u64) -> u64 {
        let peers: Vec<Arc<PeerHandle>> = self
            .ctx
            .registry
            .peers()
            .into_iter()
            .filter(|p| p.access(&self.folder).is_some() && holders.contains(&p.device.short()) && trusted(p, &self.folder))
            .collect();
        let lan = peers.iter().any(|p| p.lan);
        let limit = self.ctx.limits.down.rate();
        let limit = (limit > 0 && self.ctx.limited(lan)).then_some(limit);
        let rates: Vec<Option<u64>> = peers.iter().filter(|p| p.lan == lan).map(|p| p.link.rate()).collect();
        let w = crate::limit::size_window(&rates, limit, max);
        *crate::shared::lock(&self.ctx.window_last) = Some((w, rates, limit));
        w
    }

    /// Asks the version's maker for the next piece ([`stream_peer`]) and waits for it at most [`stream_timeout`]. A
    /// piece whose answer did not come in time is [`StreamFail::Unavailable`]: asked again, the maker serves it once
    /// more. The maker answering busy (it has no read there any more) is [`StreamFail::Restart`].
    fn stream(&self, ask: &StreamAsk) -> Result<StreamGot, StreamFail> {
        self.rt.block_on(async {
            let peers: Vec<Arc<PeerHandle>> = self.ctx.registry.peers().into_iter().filter(|p| p.access(&self.folder).is_some()).collect();
            let Some(peer) = stream_peer(peers, ask.maker) else { return Err(StreamFail::Unavailable) };
            // A folder that stops (a pause, a move, a removal) is not kept waiting for a piece minutes long.
            let Some(mut stopped) = self.ctx.registry.folder(&self.folder).map(|f| f.stopped.subscribe()) else { return Err(StreamFail::Unavailable) };
            if self.ctx.limited(peer.lan) {
                self.ctx.limits.down.take(u64::from(ask.len)).await;
            }
            let req = StreamRequest { id: 0, folder_id: self.folder, path: ask.path.clone(), version: ask.version.clone(), offset: ask.offset, len: ask.len };
            peer.inflight.fetch_add(u64::from(ask.len), Ordering::Relaxed);
            peer.link.asking(u64::from(ask.len));
            let asked = peer.stream(req).await;
            let got = match asked {
                None => None,
                Some((id, rx)) => {
                    let r = tokio::select! {
                        r = tokio::time::timeout(stream_timeout(ask.len), rx) => Some(r),
                        _ = stopped.wait_for(|s| *s) => None,
                    };
                    if !matches!(r, Some(Ok(_))) {
                        peer.forget_stream(id);
                    }
                    r
                }
            };
            peer.inflight.fetch_sub(u64::from(ask.len), Ordering::Relaxed);
            // Data, or nothing in time, says how fast the link is; a refusal, a closed session or a stop does not.
            match &got {
                Some(Ok(Ok(d))) if d.code == ResponseCode::Ok => peer.link.answered(u64::from(ask.len), d.data.len() as u64),
                Some(Err(_)) => peer.link.answered(u64::from(ask.len), 0),
                _ => peer.link.refused(u64::from(ask.len)),
            }
            match got {
                // Not reading now, timed out, or the session closed: the same piece again later.
                None | Some(Err(_)) | Some(Ok(Err(_))) => Err(StreamFail::Unavailable),
                Some(Ok(Ok(d))) => match d.code {
                    ResponseCode::Ok => {
                        if let Some(f) = self.ctx.registry.folder(&self.folder) {
                            f.fetched.add(d.data.len() as u64);
                        }
                        Ok(StreamGot { data: d.data, chunks: d.chunks, sig: d.sig })
                    }
                    ResponseCode::Busy => Err(StreamFail::Restart),
                    ResponseCode::Changed => Err(StreamFail::Changed),
                    code => Err(StreamFail::Failed(format!("{} answered {code:?}", peer.name))),
                },
            }
        })
    }

    fn fetch(&self, reqs: &[ChunkRequest]) -> Vec<Result<Vec<u8>, FetchError>> {
        let mut out: Vec<Option<Result<Vec<u8>, FetchError>>> = vec![None; reqs.len()];
        self.fetch_each(reqs, &mut |i, r| out[i] = Some(r));
        out.into_iter().map(|r| r.unwrap_or_else(|| Err(FetchError::Failed("no answer".into())))).collect()
    }

    /// Asks for each in turn (pipelined: the next is asked while earlier ones are on their way, the download limit
    /// pacing the asking) and hands each answer over as soon as it and earlier chunks of the **same file** are in,
    /// so a slow or retried chunk of one file never head-of-line blocks other files in the same batch while each
    /// file's partial copy still grows monotonically in offset order (SPEC §7G.11). A request that failed at a device
    /// is asked of another holder once, at once.
    fn fetch_each(&self, reqs: &[ChunkRequest], got: &mut dyn FnMut(usize, Result<Vec<u8>, FetchError>)) {
        self.rt.block_on(async {
            let wait = *crate::shared::lock(&self.ctx.fetch_wait);
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
            let folder = self.ctx.registry.folder(&self.folder);
            let mut running: JoinSet<Answer> = JoinSet::new();
            let mut order: PerPathOrder<Result<Vec<u8>, FetchError>> = PerPathOrder::new(reqs);
            let mut emit = |i: usize, r: Result<Vec<u8>, FetchError>| {
                if let (Ok(data), Some(f)) = (&r, &folder) {
                    f.fetched.add(data.len() as u64);
                }
                got(i, r);
            };
            let mut asked = 0usize;
            while order.delivered < reqs.len() {
                // The next request is asked (what came meanwhile is taken without waiting), or, all asked, the next
                // answer is waited for.
                let mut answer = if asked < reqs.len() {
                    let i = asked;
                    asked += 1;
                    match self.ask(&reqs[i], None).await {
                        None => order.push(i, Err(FetchError::Unavailable), &mut emit),
                        Some(p) => spawn_collect(&mut running, i, true, p, &reqs[i], self.folder),
                    }
                    running.try_join_next()
                } else {
                    running.join_next().await
                };
                while let Some(a) = answer {
                    match a {
                        Ok((i, _, Ok(data))) => order.push(i, Ok(data), &mut emit),
                        // Failed at a device: once more, of another holder.
                        Ok((i, true, Err((Some(peer), e)))) => match self.ask(&reqs[i], Some(&peer)).await {
                            Some(p) => spawn_collect(&mut running, i, false, p, &reqs[i], self.folder),
                            None => order.push(i, Err(e), &mut emit),
                        },
                        Ok((i, _, Err((_, e)))) => order.push(i, Err(e), &mut emit),
                        // A collecting task that panicked: its request fails below, once nothing else runs.
                        Err(_) => {}
                    }
                    answer = running.try_join_next();
                }
                if asked == reqs.len() && running.is_empty() {
                    order.finish_missing(|_| Err(FetchError::Failed("the request was lost".into())), &mut emit);
                }
            }
        });
    }
}

/// Orders completed chunk answers per file path: chunks of the same file are delivered strictly in
/// request (offset) order, while independent files in a batch are delivered as soon as they arrive
/// instead of waiting behind an unrelated slow file.
struct PerPathOrder<T> {
    next_same: Vec<Option<usize>>,
    can_emit: Vec<bool>,
    ready: BTreeMap<usize, T>,
    delivered: usize,
}

impl<T> PerPathOrder<T> {
    fn new(reqs: &[ChunkRequest]) -> Self {
        let mut next_same = vec![None; reqs.len()];
        let mut can_emit = vec![false; reqs.len()];
        let mut last_for_path: HashMap<&str, usize> = HashMap::new();
        for (i, r) in reqs.iter().enumerate() {
            if let Some(prev) = last_for_path.insert(r.path.as_str(), i) {
                next_same[prev] = Some(i);
            } else {
                can_emit[i] = true;
            }
        }
        Self { next_same, can_emit, ready: BTreeMap::new(), delivered: 0 }
    }

    fn push(&mut self, i: usize, val: T, mut emit: impl FnMut(usize, T)) {
        self.ready.insert(i, val);
        let mut cur = Some(i);
        while let Some(idx) = cur {
            if !self.can_emit[idx] {
                break;
            }
            let Some(v) = self.ready.remove(&idx) else {
                break;
            };
            self.can_emit[idx] = false;
            self.delivered += 1;
            emit(idx, v);
            cur = self.next_same[idx];
            if let Some(next_idx) = cur {
                self.can_emit[next_idx] = true;
            }
        }
    }

    fn finish_missing(&mut self, mut make_err: impl FnMut(usize) -> T, mut emit: impl FnMut(usize, T)) {
        for i in 0..self.next_same.len() {
            if self.can_emit[i] && !self.ready.contains_key(&i) {
                let v = make_err(i);
                self.push(i, v, &mut emit);
            }
        }
    }
}

/// A request's data, or why not and the device that failed it (to ask another; `None`: asked of no other).
type Got = Result<Vec<u8>, (Option<Arc<PeerHandle>>, FetchError)>;

/// A collected request: its index, whether it may be asked of another holder, and its data or why not.
type Answer = (usize, bool, Got);

type Pending = (Arc<PeerHandle>, tokio::sync::oneshot::Receiver<seedwell_sync_proto::msg::Response>);

/// Waits for the answer to request `i` (of `len` bytes) on a task of its own, at most [`REQUEST_TIMEOUT`] from now.
fn spawn_collect(running: &mut JoinSet<Answer>, i: usize, retry: bool, (peer, rx): Pending, req: &ChunkRequest, folder: FolderId) {
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let (len, hash) = (req.len, req.hash);
    running.spawn(async move {
        let r = collect(&peer, len, rx, deadline).await.and_then(|data| checked(&peer, &folder, len, &hash, data));
        (i, retry, r.map_err(|e| (Some(peer), e)))
    });
}

/// `data` as `peer` sent it for a chunk of `len` bytes hashing to `hash` in `folder`: other bytes (a copy it changed,
/// or corrupted) are [`FetchError::Corrupt`], and the peer is asked for none of the folder's chunks again in this
/// session ([`trusted`]); the chunk is asked of another holder. (The puller checks every chunk as well.)
fn checked(peer: &PeerHandle, folder: &FolderId, len: u32, hash: &[u8; 32], data: Vec<u8>) -> Result<Vec<u8>, FetchError> {
    if data.len() == len as usize && crate::blobs::sha256(&data) == *hash {
        return Ok(data);
    }
    crate::shared::lock(&peer.distrusted).insert(*folder);
    Err(FetchError::Corrupt(peer.device.short()))
}

/// `peer` has sent no wrong chunk of `folder` in this session.
fn trusted(peer: &PeerHandle, folder: &FolderId) -> bool {
    !crate::shared::lock(&peer.distrusted).contains(folder)
}

impl NetSource {
    async fn ask(&self, r: &ChunkRequest, avoid: Option<&Arc<PeerHandle>>) -> Option<Pending> {
        for peer in self.holders(r, avoid) {
            let req = Request {
                id: 0,
                folder_id: self.folder,
                path: r.path.clone(),
                offset: r.offset,
                len: r.len,
                hash: r.hash,
                from_temp: false,
            };
            if self.ctx.limited(peer.lan) {
                self.ctx.limits.down.take(u64::from(r.len)).await;
            }
            peer.inflight.fetch_add(u64::from(r.len), Ordering::Relaxed);
            peer.link.asking(u64::from(r.len));
            if let Some(rx) = peer.request(req).await {
                return Some((peer, rx));
            }
            peer.inflight.fetch_sub(u64::from(r.len), Ordering::Relaxed);
            peer.link.refused(u64::from(r.len));
        }
        None
    }
}

async fn collect(
    peer: &PeerHandle,
    len: u32,
    rx: tokio::sync::oneshot::Receiver<seedwell_sync_proto::msg::Response>,
    deadline: Instant,
) -> Result<Vec<u8>, FetchError> {
    let got = tokio::time::timeout_at(deadline, rx).await;
    peer.inflight.fetch_sub(u64::from(len), Ordering::Relaxed);
    // Data, or nothing in time, says how fast the link is; a refusal (Busy while the session stopped reading) or a
    // closed session does not.
    match &got {
        Ok(Ok(resp)) if resp.code == ResponseCode::Ok => peer.link.answered(u64::from(len), resp.data.len() as u64),
        Err(_) => peer.link.answered(u64::from(len), 0),
        _ => peer.link.refused(u64::from(len)),
    }
    match got {
        Err(_) => Err(FetchError::Failed(format!("{} did not answer in time", peer.name))),
        Ok(Err(_)) => Err(FetchError::Failed(format!("the connection to {} closed", peer.name))),
        Ok(Ok(resp)) => match resp.code {
            ResponseCode::Ok => Ok(resp.data),
            ResponseCode::Busy => Err(FetchError::Unavailable),
            code => Err(FetchError::Failed(format!("{} answered {code:?}", peer.name))),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(seed: u8, ip: &str) -> Arc<PeerHandle> {
        let addr: std::net::SocketAddr = format!("{ip}:1").parse().unwrap();
        let pk = *seedwell_sync_proto::device::DeviceKey::from_seed(&[seed; 32]).public_key();
        let agreed = seedwell_sync_proto::msg::Agreed { protocol: seedwell_sync_proto::msg::PROTOCOL, features: 0 };
        PeerHandle::new(pk, format!("device {seed}"), "Seedwell".into(), agreed, addr, addr, [0; 32], true, crate::session::Via::Tcp).0
    }

    /// The failure: a device that announces the maker's unhashed version as held (a copy it took without its hashes)
    /// is on the LAN and ranked first, so every stream goes to it, which cannot serve one, and the download never
    /// happens. The maker is asked, wherever it is.
    /// The failure: a device that serves bytes other than the signed chunk (its own changed copy of a Read only folder's
    /// file, SPEC §7G.1, or corrupted ones) is asked again and again, each time for nothing. Its wrong chunk is
    /// refused and it is asked for no chunk of that folder again in the session; other folders, and other devices, are
    /// not touched.
    #[test]
    fn a_device_that_sends_a_wrong_chunk_is_asked_for_none_of_the_folders_again() {
        let (member, other) = (peer(1, "192.168.1.5"), peer(2, "192.168.1.6"));
        let (f, g) = (FolderId::of_public_key(&[1; 32]), FolderId::of_public_key(&[2; 32]));
        let right = b"the owner's chunk".to_vec();
        let hash = crate::blobs::sha256(&right);
        assert_eq!(checked(&member, &f, right.len() as u32, &hash, right.clone()), Ok(right.clone()));
        assert!(trusted(&member, &f), "right bytes keep it trusted");
        let wrong = b"a member's chunk".to_vec();
        assert_eq!(checked(&member, &f, wrong.len() as u32, &hash, wrong), Err(FetchError::Corrupt(member.device.short())));
        assert!(!trusted(&member, &f), "asked again after a wrong chunk");
        assert!(trusted(&member, &g) && trusted(&other, &f), "another folder or device distrusted");
        assert_eq!(checked(&other, &f, 3, &hash, right), Err(FetchError::Corrupt(other.device.short())), "a length that does not match");
    }

    #[test]
    fn a_stream_goes_to_the_maker_never_to_another_holder() {
        let (near, maker) = (peer(1, "192.168.1.5"), peer(2, "203.0.113.9"));
        let id = maker.device.short();
        let chosen = stream_peer(vec![near.clone(), maker.clone()], id).expect("the maker");
        assert!(Arc::ptr_eq(&chosen, &maker));
        assert!(stream_peer(vec![near], id).is_none(), "the maker not connected: nobody");
    }

    /// The failure: a piece of 8 MiB over a slow link (or behind the maker's upload limit) times out every time, so a
    /// big file never arrives. A piece is waited for as long as it takes at 16 KiB/s.
    #[test]
    fn a_piece_is_waited_for_as_long_as_a_slow_link_takes() {
        let slow = Duration::from_secs(u64::from(STREAM_PIECE_BYTES) / (16 << 10));
        assert!(stream_timeout(STREAM_PIECE_BYTES) >= slow, "{:?}", stream_timeout(STREAM_PIECE_BYTES));
        assert!(stream_timeout(1) >= REQUEST_TIMEOUT);
    }

    /// The failure: a slow or retried chunk of one file in a multi-file batch head-of-line blocked
    /// answers that already arrived for other files, freezing `bytes_here` until the folder fetch
    /// gave up on Windows CI (`a_folder_coming_in_both_lanes_from_two_devices_never_gives_up`).
    /// Independent files must be emitted as soon as they arrive while chunks of the same file stay
    /// in strict request order.
    #[test]
    fn per_path_order_does_not_head_of_line_block_other_files_while_keeping_same_file_in_order() {
        let mk = |path: &str, offset: u64| ChunkRequest {
            path: path.to_string(),
            offset,
            len: 1024,
            hash: [0; 32],
            holders: Vec::new(),
        };
        let reqs = [mk("a.txt", 0), mk("a.txt", 1024), mk("b.txt", 0), mk("c.txt", 0)];
        let mut order = PerPathOrder::new(&reqs);
        let mut out = Vec::new();

        // b.txt (index 2) and c.txt (index 3) arrive while a.txt@0 (index 0) is still pending:
        // both must be emitted immediately without waiting for a.txt.
        order.push(2, "b0", |i, v| out.push((i, v)));
        order.push(3, "c0", |i, v| out.push((i, v)));
        assert_eq!(out, vec![(2, "b0"), (3, "c0")]);

        // a.txt@1024 (index 1) arrives before a.txt@0 (index 0): must wait for a.txt@0.
        order.push(1, "a1", |i, v| out.push((i, v)));
        assert_eq!(out, vec![(2, "b0"), (3, "c0")]);

        // Once a.txt@0 arrives, both chunks of a.txt emit in offset order.
        order.push(0, "a0", |i, v| out.push((i, v)));
        assert_eq!(out, vec![(2, "b0"), (3, "c0"), (0, "a0"), (1, "a1")]);
        assert_eq!(order.delivered, reqs.len());

        // Missing (panicked) head chunk still flushes buffered tail chunks in order on finish_missing.
        let mut order2 = PerPathOrder::new(&reqs[..2]);
        let mut out2 = Vec::new();
        order2.push(1, "a1", |i, v| out2.push((i, v)));
        order2.finish_missing(|_| "lost", |i, v| out2.push((i, v)));
        assert_eq!(out2, vec![(0, "lost"), (1, "a1")]);
        assert_eq!(order2.delivered, 2);
    }

    const STREAM_PIECE_BYTES: u32 = seedwell_sync_proto::msg::STREAM_PIECE;
}
