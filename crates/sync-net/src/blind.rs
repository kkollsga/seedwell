//! Bounded blind storage for opaque encrypted objects (Protocol 5, `FEATURE_BLIND_STORE`).
//!
//! Blind storage separates **hosting / relay** from **membership / decryption**:
//! - Any active member of a parent channel (`scope_channel`) may deposit signed opaque [`BlindObject`]s bounded by
//!   per-author, per-scope, and global quotas and a hard TTL ceiling.
//! - Other members of `scope_channel` store and sync those objects via [`BlindHave`] / [`BlindWant`] /
//!   [`BlindObjects`] without holding room keys, appearing in private sub-chat membership, or triggering unread
//!   counts, agent wake-ups, or notifications.
//! - When an object's routing tag matches this device (a [`BlindKind::SubChatInvite`] or [`BlindKind::OfflineDirect`])
//!   or one of this device's private sub-chats ([`BlindKind::SubChatCiphertext`], [`BlindKind::EncryptedBlob`]), it is
//!   opened locally with the appropriate key and dispatched into the normal chat/direct pipeline.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ring::digest::{SHA256, digest};
use ring::hkdf::{HKDF_SHA256, Salt};
use seedwell_sync_proto::blind::{
    BlindKind, BlindObject, DEFAULT_BLIND_TTL_S, MAX_BLIND_BATCH, MAX_BLIND_IDS, MAX_BLIND_TTL_S, MAX_BLIND_WANT,
    SubChatInviteEnvelope, blob_tag, recipient_tag, room_tag,
};
use seedwell_sync_proto::chat::{ChatMessage, MessageKind};
use seedwell_sync_proto::codec::{Reader, put_bytes, put_varint};
use seedwell_sync_proto::direct::{DirectMessage, secret_of};
use seedwell_sync_proto::ids::{DeviceId, FolderId};
use seedwell_sync_proto::members::{Membership, hex};
use seedwell_sync_proto::msg::{BlindHave, BlindObjects, BlindWant, FEATURE_BLIND_STORE, Message};
use seedwell_sync_proto::room_crypto::{ContentKey, RoomKey};

use crate::chat::ChannelShared;
use crate::roles::now_s;
use crate::shared::{Ctx, HubMsg, PeerHandle, lock};

const MAGIC: &[u8] = b"SWBL";
const FORMAT: u64 = 1;
/// Max objects stored per parent channel scope.
pub const MAX_OBJECTS_PER_SCOPE: usize = 512;
/// Max objects one author may occupy inside a single scope (prevents filling all slots with tiny objects).
pub const MAX_OBJECTS_PER_AUTHOR_PER_SCOPE: usize = 128;
/// Max bytes stored per parent channel scope (32 MiB).
pub const MAX_BYTES_PER_SCOPE: usize = 32 * 1024 * 1024;
/// Max bytes one author may occupy inside a single scope (8 MiB).
pub const MAX_BYTES_PER_AUTHOR_PER_SCOPE: usize = 8 * 1024 * 1024;
/// Global cap across all scopes on this device (128 MiB).
pub const MAX_TOTAL_BLIND_BYTES: usize = 128 * 1024 * 1024;
/// Maximum forward clock skew accepted on an incoming blind object's `created_s` (5 minutes).
pub const MAX_CLOCK_SKEW_S: u64 = 300;
/// Max payload bytes grouped into a single [`BlindObjects`] frame (~1.2 MiB).
const FRAME_BATCH_BYTES: usize = (1 << 20) + 256 * 1024;

const BLOB_KEY_SALT: &[u8] = b"seedwell-blind/v1/blob-key";

#[derive(Default)]
struct ScopeStore {
    /// Objects indexed by content-addressed id.
    objects: HashMap<[u8; 32], BlindObject>,
    /// Eviction order: `(created_s, id)`.
    order: BTreeMap<(u64, [u8; 32]), ()>,
    /// Total approximate bytes in this scope.
    bytes: usize,
    /// Approximate bytes per author in this scope.
    by_author: HashMap<[u8; 32], usize>,
    /// Object count per author in this scope.
    by_author_count: HashMap<[u8; 32], usize>,
}

impl ScopeStore {
    fn insert_unchecked(&mut self, id: [u8; 32], obj: BlindObject) -> bool {
        if self.objects.contains_key(&id) {
            return false;
        }
        let sz = obj.approx_bytes();
        self.order.insert((obj.created_s, id), ());
        self.bytes = self.bytes.saturating_add(sz);
        *self.by_author.entry(obj.author).or_default() += sz;
        *self.by_author_count.entry(obj.author).or_default() += 1;
        self.objects.insert(id, obj);
        true
    }

    fn remove_id(&mut self, id: &[u8; 32]) -> usize {
        let Some(obj) = self.objects.remove(id) else { return 0 };
        let sz = obj.approx_bytes();
        self.order.remove(&(obj.created_s, *id));
        self.bytes = self.bytes.saturating_sub(sz);
        if let Some(a) = self.by_author.get_mut(&obj.author) {
            *a = a.saturating_sub(sz);
            if *a == 0 {
                self.by_author.remove(&obj.author);
            }
        }
        if let Some(c) = self.by_author_count.get_mut(&obj.author) {
            *c = c.saturating_sub(1);
            if *c == 0 {
                self.by_author_count.remove(&obj.author);
            }
        }
        sz
    }

    fn sweep_expired(&mut self, now: u64) -> usize {
        let expired: Vec<[u8; 32]> = self.objects.iter().filter(|(_, o)| o.expired(now)).map(|(id, _)| *id).collect();
        let mut freed = 0;
        for id in expired {
            freed += self.remove_id(&id);
        }
        freed
    }

    fn enforce_quotas(&mut self, author: &[u8; 32]) -> usize {
        let mut freed = 0;
        while self.by_author.get(author).copied().unwrap_or(0) > MAX_BYTES_PER_AUTHOR_PER_SCOPE
            || self.by_author_count.get(author).copied().unwrap_or(0) > MAX_OBJECTS_PER_AUTHOR_PER_SCOPE
        {
            let Some((&(_, id), _)) = self.order.iter().find(|((_, id), _)| {
                self.objects.get(id).is_some_and(|o| &o.author == author)
            }) else {
                break;
            };
            freed += self.remove_id(&id);
        }
        while self.objects.len() > MAX_OBJECTS_PER_SCOPE || self.bytes > MAX_BYTES_PER_SCOPE {
            let Some(&(_, id)) = self.order.keys().next() else { break };
            freed += self.remove_id(&id);
        }
        freed
    }

    fn enforce_all_quotas(&mut self) -> usize {
        let authors: Vec<[u8; 32]> = self.by_author.keys().copied().collect();
        let mut freed = 0;
        for author in authors {
            freed += self.enforce_quotas(&author);
        }
        freed
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        put_varint(&mut out, FORMAT);
        let mut buf = Vec::new();
        for (_, id) in self.order.keys() {
            if let Some(o) = self.objects.get(id) {
                buf.clear();
                o.put(&mut buf);
                put_bytes(&mut out, &buf);
            }
        }
        out
    }

    fn decode(bytes: &[u8], scope: &FolderId, now: u64) -> Option<Self> {
        let rest = bytes.strip_prefix(MAGIC)?;
        let mut r = Reader::new(rest);
        if r.varint("blind format").ok()? != FORMAT {
            return None;
        }
        let mut store = ScopeStore::default();
        while r.remaining() > 0 {
            let Ok(rec) = r.bytes(seedwell_sync_proto::blind::MAX_BLIND_PAYLOAD + 512, "blind record") else {
                break;
            };
            let Ok(obj) = BlindObject::from_bytes(rec) else { continue };
            if obj.scope_channel != *scope || !obj.verify() || obj.expired(now) {
                continue;
            }
            let id = obj.id();
            store.insert_unchecked(id, obj);
        }
        Some(store)
    }
}

#[derive(Default)]
struct Inner {
    scopes: HashMap<FolderId, ScopeStore>,
    total_bytes: usize,
}

/// Persistent, quota-bounded blind storage held on [`Ctx`].
pub struct BlindStore {
    dir: PathBuf,
    /// Serializes all disk persistence across scopes (lock order: `saving -> inner`).
    saving: Mutex<()>,
    inner: Mutex<Inner>,
}

impl BlindStore {
    /// Opens `<sync_dir>/blind` and loads any non-expired persisted blind objects, enforcing per-scope and global caps.
    pub fn open(sync_dir: &Path) -> Self {
        let dir = sync_dir.join("blind");
        let now = now_s();
        let mut inner = Inner::default();
        let mut dirty = BTreeSet::new();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { continue };
                if path.extension().and_then(|e| e.to_str()) != Some("bin") {
                    continue;
                }
                let Ok(scope) = stem.parse::<FolderId>() else { continue };
                let Ok(bytes) = std::fs::read(&path) else { continue };
                if let Some(mut s) = ScopeStore::decode(&bytes, &scope, now) {
                    let freed = s.sweep_expired(now) + s.enforce_all_quotas();
                    if freed > 0 {
                        dirty.insert(scope);
                    }
                    if !s.objects.is_empty() {
                        inner.total_bytes = inner.total_bytes.saturating_add(s.bytes);
                        inner.scopes.insert(scope, s);
                    } else if freed > 0 {
                        let _ = std::fs::remove_file(&path);
                    }
                }
            }
        }
        // Enforce global cap across all loaded scopes on startup as well.
        while inner.total_bytes > MAX_TOTAL_BLIND_BYTES {
            let oldest = inner
                .scopes
                .iter()
                .filter_map(|(sc, st)| st.order.keys().next().map(|&(ts, oid)| (ts, *sc, oid)))
                .min_by_key(|(ts, _, oid)| (*ts, *oid));
            let Some((_, ev_scope, ev_id)) = oldest else { break };
            if let Some(st) = inner.scopes.get_mut(&ev_scope) {
                let freed = st.remove_id(&ev_id);
                inner.total_bytes = inner.total_bytes.saturating_sub(freed);
                dirty.insert(ev_scope);
            }
        }
        let store = BlindStore { dir, saving: Mutex::new(()), inner: Mutex::new(inner) };
        for sc in dirty {
            let data = {
                let guard = lock(&store.inner);
                guard.scopes.get(&sc).filter(|s| !s.objects.is_empty()).map(ScopeStore::encode)
            };
            match data {
                Some(bytes) => {
                    if let Err(e) = store.persist(&sc, &bytes) {
                        eprintln!("seedwell blind: could not save trimmed scope {sc}: {e}");
                    }
                }
                None => {
                    let _ = std::fs::remove_file(store.path_of(&sc));
                }
            }
        }
        store
    }

    fn path_of(&self, scope: &FolderId) -> PathBuf {
        self.dir.join(format!("{scope}.bin"))
    }

    fn persist(&self, scope: &FolderId, data: &[u8]) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let path = self.path_of(scope);
        let tmp = self.dir.join(format!("{scope}.bin.tmp"));
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(data)?;
            f.sync_all()?;
        }
        crate::shared::slow_disk();
        std::fs::rename(&tmp, &path)
    }

    /// Inserts a verified, non-expired [`BlindObject`] within per-author, per-scope, and global quotas.
    /// Rejects objects with future `created_s` beyond [`MAX_CLOCK_SKEW_S`] or expiry beyond local receipt TTL.
    /// Returns `Ok(Some(id))` when newly inserted and durably persisted; `Ok(None)` if duplicate or rejected.
    pub fn insert(&self, obj: BlindObject, now: u64) -> io::Result<Option<[u8; 32]>> {
        if !obj.verify()
            || obj.expired(now)
            || obj.created_s > now.saturating_add(MAX_CLOCK_SKEW_S)
            || obj.expires_s > now.saturating_add(MAX_BLIND_TTL_S.saturating_add(MAX_CLOCK_SKEW_S))
        {
            return Ok(None);
        }
        let id = obj.id();
        let scope = obj.scope_channel;
        let author = obj.author;
        // Serialize disk persistence with state mutation (lock order: saving -> inner).
        let _save = lock(&self.saving);
        let (inserted, dirty_snapshots) = {
            let mut guard = lock(&self.inner);
            let Inner { scopes, total_bytes } = &mut *guard;
            let mut touched = BTreeSet::new();
            let s = scopes.entry(scope).or_default();
            let expired_freed = s.sweep_expired(now);
            *total_bytes = total_bytes.saturating_sub(expired_freed);
            if expired_freed > 0 {
                touched.insert(scope);
            }
            if s.objects.contains_key(&id) {
                return Ok(None);
            }
            let sz = obj.approx_bytes();
            s.insert_unchecked(id, obj);
            *total_bytes = total_bytes.saturating_add(sz);
            let quota_freed = s.enforce_quotas(&author);
            *total_bytes = total_bytes.saturating_sub(quota_freed);
            touched.insert(scope);

            // Global cap eviction across scopes: evict the oldest object globally until under cap,
            // tracking every evicted scope so its trimmed state is persisted too.
            while *total_bytes > MAX_TOTAL_BLIND_BYTES {
                let oldest = scopes
                    .iter()
                    .filter_map(|(sc, st)| st.order.keys().next().map(|&(ts, oid)| (ts, *sc, oid)))
                    .min_by_key(|(ts, _, oid)| (*ts, *oid));
                let Some((_, ev_scope, ev_id)) = oldest else { break };
                if let Some(st) = scopes.get_mut(&ev_scope) {
                    let freed = st.remove_id(&ev_id);
                    *total_bytes = total_bytes.saturating_sub(freed);
                    touched.insert(ev_scope);
                }
            }
            let still_here = scopes.get(&scope).is_some_and(|st| st.objects.contains_key(&id));
            let snapshots: Vec<(FolderId, Option<Vec<u8>>)> = touched
                .into_iter()
                .map(|sc| {
                    let bytes = scopes.get(&sc).filter(|st| !st.objects.is_empty()).map(ScopeStore::encode);
                    (sc, bytes)
                })
                .collect();
            // Drop empty scope maps cleanly.
            scopes.retain(|_, st| !st.objects.is_empty());
            (still_here, snapshots)
        };
        for (sc, bytes) in dirty_snapshots {
            match bytes {
                Some(data) => self.persist(&sc, &data)?,
                None => {
                    let _ = std::fs::remove_file(self.path_of(&sc));
                }
            }
        }
        Ok(inserted.then_some(id))
    }

    /// Returns all non-expired objects held for `scope`, ordered oldest first (used for startup replay).
    pub fn all_for(&self, scope: &FolderId, now: u64) -> Vec<BlindObject> {
        let inner = lock(&self.inner);
        let Some(s) = inner.scopes.get(scope) else { return Vec::new() };
        s.order
            .keys()
            .filter_map(|(_, id)| s.objects.get(id))
            .filter(|o| !o.expired(now))
            .cloned()
            .collect()
    }

    /// Non-expired object ids held for `scope`, capped at [`MAX_BLIND_IDS`].
    pub fn ids_for(&self, scope: &FolderId, now: u64) -> Vec<[u8; 32]> {
        let mut guard = lock(&self.inner);
        let Inner { scopes, total_bytes } = &mut *guard;
        let Some(s) = scopes.get_mut(scope) else { return Vec::new() };
        let freed = s.sweep_expired(now);
        *total_bytes = total_bytes.saturating_sub(freed);
        s.order.keys().rev().take(MAX_BLIND_IDS).map(|(_, id)| *id).collect()
    }

    /// Object ids from `peer_ids` that this device does not currently hold for `scope`.
    pub fn missing_for(&self, scope: &FolderId, peer_ids: &[[u8; 32]]) -> Vec<[u8; 32]> {
        let inner = lock(&self.inner);
        let held = inner.scopes.get(scope);
        peer_ids.iter().copied().filter(|id| held.is_none_or(|s| !s.objects.contains_key(id))).collect()
    }

    /// Returns requested non-expired objects for `scope`.
    pub fn get_many(&self, scope: &FolderId, ids: &[[u8; 32]], now: u64) -> Vec<BlindObject> {
        let inner = lock(&self.inner);
        let Some(s) = inner.scopes.get(scope) else { return Vec::new() };
        ids.iter().filter_map(|id| s.objects.get(id)).filter(|o| !o.expired(now)).cloned().collect()
    }

    /// Returns all non-expired objects for `scope` matching `(kind, tag)`, ordered oldest first.
    pub fn matching(&self, scope: &FolderId, kind: BlindKind, tag: &[u8; 32], now: u64) -> Vec<BlindObject> {
        let inner = lock(&self.inner);
        let Some(s) = inner.scopes.get(scope) else { return Vec::new() };
        s.order
            .keys()
            .filter_map(|(_, id)| s.objects.get(id))
            .filter(|o| o.kind == kind && &o.tag == tag && !o.expired(now))
            .cloned()
            .collect()
    }

    /// Removes all blind objects for `scope` (called when leaving a channel).
    pub fn remove_scope(&self, scope: &FolderId) {
        let _save = lock(&self.saving);
        let mut inner = lock(&self.inner);
        if let Some(old) = inner.scopes.remove(scope) {
            inner.total_bytes = inner.total_bytes.saturating_sub(old.bytes);
        }
        drop(inner);
        let _ = std::fs::remove_file(self.path_of(scope));
    }

    /// Number of objects stored for `scope` (tests & diagnostics).
    pub fn count_for(&self, scope: &FolderId) -> usize {
        lock(&self.inner).scopes.get(scope).map_or(0, |s| s.objects.len())
    }
}

/// Derives a deterministic [`ContentKey`] for a blind-hosted encrypted attachment blob from the sub-chat's room key
/// and the blob's plaintext SHA-256 hash so any sub-chat member with the epoch key can unwrap it without extra
/// out-of-band key state.
pub(crate) fn derive_blob_key(room_id: &FolderId, epoch: u32, room_key: &RoomKey, plain_hash: &[u8; 32]) -> ContentKey {
    let salt = Salt::new(HKDF_SHA256, BLOB_KEY_SALT);
    let prk = salt.extract(room_key.as_bytes());
    let ep_bytes = epoch.to_be_bytes();
    let info: [&[u8]; 3] = [&room_id.0, &ep_bytes, plain_hash];
    let okm = prk.expand(&info, &ring::aead::CHACHA20_POLY1305).expect("chacha20 key len");
    let mut bytes = [0u8; 32];
    okm.fill(&mut bytes).expect("fill blob key");
    ContentKey::from_bytes(bytes)
}

/// Advertises this device's blind object ids for `scope` to `peer` if `peer` supports [`FEATURE_BLIND_STORE`].
pub(crate) async fn send_have(ctx: &Arc<Ctx>, peer: &Arc<PeerHandle>, scope: FolderId) {
    if !peer.has(FEATURE_BLIND_STORE) {
        return;
    }
    let ids = ctx.blind.ids_for(&scope, now_s());
    if ids.is_empty() {
        return;
    }
    let _ = peer.control.send(Message::BlindHave(BlindHave { scope_channel: scope, ids })).await;
}

/// Stores `obj` locally in `ctx.blind` and advertises its id to every connected peer sharing `obj.scope_channel`.
pub(crate) fn deposit_and_broadcast(ctx: &Arc<Ctx>, obj: BlindObject) -> io::Result<Option<[u8; 32]>> {
    let scope = obj.scope_channel;
    let Some(id) = ctx.blind.insert(obj, now_s())? else { return Ok(None) };
    for peer in ctx.registry.peers() {
        if peer.has(FEATURE_BLIND_STORE) && peer.access(&scope).is_some() {
            peer.control.send_now(Message::BlindHave(BlindHave { scope_channel: scope, ids: vec![id] }));
        }
    }
    Ok(Some(id))
}

/// Deposits a private sub-chat's signed encrypted [`ChatMessage`] into its parent channel's blind storage so
/// parent-channel participants host and relay it blindly even when sub-chat members are offline.
pub(crate) fn deposit_subchat_message(ctx: &Arc<Ctx>, ch: &ChannelShared, msg: &ChatMessage) {
    if msg.kind != MessageKind::Encrypted {
        return;
    }
    let parent_id = {
        let m = ch.membership.read().unwrap_or_else(|e| e.into_inner());
        m.sub_chat().map(|sc| FolderId::of_public_key(&sc.parent_pk))
    };
    let Some(parent_id) = parent_id else { return };
    let Some(parent) = ctx.registry.channel(&parent_id) else { return };
    if parent.role_of(ctx.key.public_key()).is_none() {
        return;
    }
    let now = now_s();
    let tag = room_tag(&parent_id, &ch.id);
    if let Ok(obj) = BlindObject::sign(
        &ctx.key,
        parent_id,
        BlindKind::SubChatCiphertext,
        tag,
        now,
        now.saturating_add(DEFAULT_BLIND_TTL_S),
        msg.to_bytes(),
    ) && let Err(e) = deposit_and_broadcast(ctx, obj)
    {
        eprintln!("seedwell blind: could not store sub-chat message: {e}");
    }
}

/// Deposits a `ContentKey`-encrypted image/attachment blob (up to 1 MiB) of a private sub-chat into its parent
/// channel's blind storage using the exact room key `epoch` that sealed the message referencing it.
pub(crate) fn deposit_subchat_blob_at_epoch(ctx: &Arc<Ctx>, ch: &ChannelShared, epoch: u32, plain_hash: &[u8; 32], plain_bytes: &[u8]) {
    if epoch == 0 || plain_bytes.len() > (1 << 20) {
        return;
    }
    let parent_id = {
        let m = ch.membership.read().unwrap_or_else(|e| e.into_inner());
        m.sub_chat().map(|sc| FolderId::of_public_key(&sc.parent_pk))
    };
    let Some(parent_id) = parent_id else { return };
    let Some(parent) = ctx.registry.channel(&parent_id) else { return };
    if parent.role_of(ctx.key.public_key()).is_none() {
        return;
    }
    let Some(room_key) = lock(&ch.key_ring).key_for(epoch).cloned() else { return };
    let content_key = derive_blob_key(&ch.id, epoch, &room_key, plain_hash);
    let Ok(sealed) = content_key.seal_chunk(plain_hash, 0, plain_bytes) else { return };
    let mut payload = Vec::with_capacity(4 + sealed.len());
    payload.extend_from_slice(&epoch.to_be_bytes());
    payload.extend_from_slice(&sealed);
    let now = now_s();
    let tag = blob_tag(&parent_id, &ch.id, plain_hash);
    if let Ok(obj) = BlindObject::sign(
        &ctx.key,
        parent_id,
        BlindKind::EncryptedBlob,
        tag,
        now,
        now.saturating_add(DEFAULT_BLIND_TTL_S),
        payload,
    ) && let Err(e) = deposit_and_broadcast(ctx, obj)
    {
        eprintln!("seedwell blind: could not store sub-chat attachment blob: {e}");
    }
}

/// Unwraps any blind-hosted encrypted attachment blobs already present in `ch`'s parent scope for attachments
/// indexed in `ch`'s store that are not yet cached in `ch.blobs`. Handles out-of-order arrival where the
/// [`BlindKind::EncryptedBlob`] arrived before the message or room epoch key.
pub(crate) fn try_unwrap_missing_blobs(ctx: &Arc<Ctx>, ch: &Arc<ChannelShared>) {
    let parent_id = {
        let m = ch.membership.read().unwrap_or_else(|e| e.into_inner());
        m.sub_chat().map(|sc| FolderId::of_public_key(&sc.parent_pk))
    };
    let Some(parent_id) = parent_id else { return };
    let hashes: Vec<[u8; 32]> = lock(&ch.store).index.refs.keys().copied().collect();
    if hashes.is_empty() {
        return;
    }
    let now = now_s();
    for hash in hashes {
        if ch.blobs.has(&hash) {
            continue;
        }
        let btag = blob_tag(&parent_id, &ch.id, &hash);
        for obj in ctx.blind.matching(&parent_id, BlindKind::EncryptedBlob, &btag, now) {
            if obj.payload.len() <= 4 + 16 {
                continue;
            }
            let epoch = u32::from_be_bytes(obj.payload[..4].try_into().unwrap_or([0; 4]));
            let sealed = &obj.payload[4..];
            let Some(room_key) = lock(&ch.key_ring).key_for(epoch).cloned() else { continue };
            let ck = derive_blob_key(&ch.id, epoch, &room_key, &hash);
            let Some(plain) = ck.open_chunk(&hash, 0, sealed) else { continue };
            if digest(&SHA256, &plain).as_ref() != hash {
                continue;
            }
            let _ = ch.blobs.put(&hash, &plain);
            break;
        }
    }
}

/// Replays all persisted blind objects across every open channel scope at startup so a crash between
/// persisting a blind object and dispatching it never loses an invite, sub-chat message, blob, or offline DM.
pub(crate) async fn replay_all_scopes(ctx: &Arc<Ctx>) {
    let now = now_s();
    let scopes: Vec<FolderId> = ctx.registry.channels().into_iter().map(|c| c.id).collect();
    for scope in scopes {
        for obj in ctx.blind.all_for(&scope, now) {
            dispatch_one(ctx, &obj).await;
        }
    }
}

/// Handles an incoming [`BlindHave`]: asks the peer for any object ids we don't have yet.
pub(crate) async fn on_have(ctx: &Arc<Ctx>, peer: &Arc<PeerHandle>, have: BlindHave) {
    if !peer.has(FEATURE_BLIND_STORE) || peer.access(&have.scope_channel).is_none() {
        return;
    }
    if ctx.registry.channel(&have.scope_channel).is_none() {
        return;
    }
    let missing = ctx.blind.missing_for(&have.scope_channel, &have.ids);
    for chunk in missing.chunks(MAX_BLIND_WANT) {
        if peer.control.send(Message::BlindWant(BlindWant { scope_channel: have.scope_channel, ids: chunk.to_vec() })).await.is_err() {
            return;
        }
    }
}

/// Handles an incoming [`BlindWant`]: sends the requested opaque objects in size-bounded [`BlindObjects`] frames.
pub(crate) async fn on_want(ctx: &Arc<Ctx>, peer: &Arc<PeerHandle>, want: BlindWant) {
    if !peer.has(FEATURE_BLIND_STORE) || peer.access(&want.scope_channel).is_none() {
        return;
    }
    if ctx.registry.channel(&want.scope_channel).is_none() {
        return;
    }
    let objs = ctx.blind.get_many(&want.scope_channel, &want.ids, now_s());
    let mut cur = Vec::new();
    let mut bytes = 0usize;
    for obj in objs {
        let sz = obj.approx_bytes();
        if !cur.is_empty() && (cur.len() >= MAX_BLIND_BATCH || bytes + sz > FRAME_BATCH_BYTES) {
            if peer.data.send(Message::BlindObjects(BlindObjects { scope_channel: want.scope_channel, objects: std::mem::take(&mut cur) })).await.is_err() {
                return;
            }
            bytes = 0;
        }
        bytes += sz;
        cur.push(obj);
    }
    if !cur.is_empty() {
        let _ = peer.data.send(Message::BlindObjects(BlindObjects { scope_channel: want.scope_channel, objects: cur })).await;
    }
}

/// Handles an incoming [`BlindObjects`] batch:
/// 1. Verifies scope membership, author membership in `scope_channel`, expiry, and signature.
/// 2. Stores opaque objects in `ctx.blind` and advertises new ids to other connected `scope_channel` peers.
/// 3. Dispatches any object addressed to this device or one of this device's private sub-chats.
pub(crate) async fn on_objects(ctx: &Arc<Ctx>, peer: &Arc<PeerHandle>, batch: BlindObjects) {
    if !peer.has(FEATURE_BLIND_STORE) || peer.access(&batch.scope_channel).is_none() {
        return;
    }
    let Some(scope_ch) = ctx.registry.channel(&batch.scope_channel) else { return };
    let now = now_s();
    let mut new_ids = Vec::new();
    let mut new_objs = Vec::new();
    for obj in batch.objects {
        if obj.scope_channel != batch.scope_channel || obj.expired(now) || !obj.verify() {
            continue;
        }
        // Authorization gate: only active members of `scope_channel` may store objects in its blind store.
        if scope_ch.role_of(&obj.author).is_none() {
            continue;
        }
        match ctx.blind.insert(obj.clone(), now) {
            Ok(Some(id)) => {
                new_ids.push(id);
                new_objs.push(obj);
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("seedwell blind: could not persist object for {}: {e}", batch.scope_channel);
            }
        }
    }
    if !new_ids.is_empty() {
        for other in ctx.registry.peers() {
            if other.device == peer.device || !other.has(FEATURE_BLIND_STORE) || other.access(&batch.scope_channel).is_none() {
                continue;
            }
            other.control.send_now(Message::BlindHave(BlindHave { scope_channel: batch.scope_channel, ids: new_ids.clone() }));
        }
    }
    for obj in new_objs {
        dispatch_one(ctx, &obj).await;
    }
}

/// Dispatches a single verified [`BlindObject`] locally if it matches this device or one of our private sub-chats.
pub(crate) async fn dispatch_one(ctx: &Arc<Ctx>, obj: &BlindObject) {
    let me = *ctx.key.public_key();
    match obj.kind {
        BlindKind::SubChatInvite => {
            if obj.tag != recipient_tag(&obj.scope_channel, &me) {
                return;
            }
            let my_xsec = secret_of(&ctx.key);
            let Some(env) = SubChatInviteEnvelope::open(&obj.scope_channel, &me, &my_xsec, &obj.payload) else {
                return;
            };
            let mut m = Membership::new(env.sub_channel_pk);
            m.add(env.statements.clone());
            // Verify creator binding matches the blind object's author and parent channel, and that we are admitted.
            let valid_sub = m.sub_chat().is_some_and(|sc| {
                FolderId::of_public_key(&sc.parent_pk) == obj.scope_channel && sc.creator == obj.author
            });
            if !valid_sub || m.role(&me).is_none() {
                return;
            }
            let _ = ctx.hub.send(HubMsg::SubChatInvited { scope: obj.scope_channel, envelope: env });
        }
        BlindKind::SubChatCiphertext => {
            // Match against any local sub-chat of `obj.scope_channel`.
            let sub = ctx.registry.channels().into_iter().find(|c| {
                let m = c.membership.read().unwrap_or_else(|e| e.into_inner());
                m.sub_chat().is_some_and(|sc| FolderId::of_public_key(&sc.parent_pk) == obj.scope_channel)
                    && room_tag(&obj.scope_channel, &c.id) == obj.tag
            });
            let Some(sub) = sub else { return };
            let Ok(msg) = ChatMessage::from_bytes(&obj.payload) else { return };
            if msg.kind != MessageKind::Encrypted {
                return;
            }
            let from = DeviceId::of_public_key(&msg.author);
            crate::chat::on_messages(ctx, from, None, &sub, vec![msg]).await;
        }
        BlindKind::EncryptedBlob => {
            try_unwrap_blob_for_any_subchat(ctx, obj);
        }
        BlindKind::OfflineDirect => {
            if obj.tag != recipient_tag(&obj.scope_channel, &me) {
                return;
            }
            let Ok(dm) = DirectMessage::from_bytes(&obj.payload) else { return };
            // Require wrapper author to match inner DM author and both devices to share `obj.scope_channel`.
            if dm.author != obj.author {
                return;
            }
            let valid_scope = ctx.registry.channel(&obj.scope_channel).is_some_and(|ch| {
                let m = ch.membership.read().unwrap_or_else(|e| e.into_inner());
                m.role(&me).is_some() && m.role(&dm.author).is_some()
            });
            if !valid_scope {
                return;
            }
            crate::direct::on_offline_message(ctx, dm);
        }
        BlindKind::Unknown(_) => {}
    }
}

fn try_unwrap_blob_for_any_subchat(ctx: &Arc<Ctx>, obj: &BlindObject) {
    if obj.payload.len() <= 4 + 16 {
        return;
    }
    let epoch = u32::from_be_bytes(obj.payload[..4].try_into().unwrap_or([0; 4]));
    let sealed = &obj.payload[4..];
    for ch in ctx.registry.channels() {
        let is_child = {
            let m = ch.membership.read().unwrap_or_else(|e| e.into_inner());
            m.sub_chat().is_some_and(|sc| FolderId::of_public_key(&sc.parent_pk) == obj.scope_channel)
        };
        if !is_child {
            continue;
        }
        let wanted_hashes: Vec<[u8; 32]> = lock(&ch.store).index.refs.keys().copied().collect();
        for hash in wanted_hashes {
            if blob_tag(&obj.scope_channel, &ch.id, &hash) != obj.tag {
                continue;
            }
            if ch.blobs.has(&hash) {
                return;
            }
            let Some(room_key) = lock(&ch.key_ring).key_for(epoch).cloned() else { continue };
            let ck = derive_blob_key(&ch.id, epoch, &room_key, &hash);
            let Some(plain) = ck.open_chunk(&hash, 0, sealed) else { continue };
            if digest(&SHA256, &plain).as_ref() != hash {
                continue;
            }
            let _ = ch.blobs.put(&hash, &plain);
            return;
        }
    }
}

/// Replays any already-stored blind objects for a newly opened private sub-chat (`sub` inside `parent_id`):
/// applies queued [`BlindKind::SubChatCiphertext`] messages and unwraps any cached [`BlindKind::EncryptedBlob`]s.
pub(crate) async fn replay_subchat(ctx: &Arc<Ctx>, parent_id: FolderId, sub: &Arc<ChannelShared>) {
    let now = now_s();
    let rtag = room_tag(&parent_id, &sub.id);
    let msgs = ctx.blind.matching(&parent_id, BlindKind::SubChatCiphertext, &rtag, now);
    for obj in msgs {
        if let Ok(msg) = ChatMessage::from_bytes(&obj.payload)
            && msg.kind == MessageKind::Encrypted
        {
            let from = DeviceId::of_public_key(&msg.author);
            crate::chat::on_messages(ctx, from, None, sub, vec![msg]).await;
        }
    }
    let hashes: Vec<[u8; 32]> = lock(&sub.store).index.refs.keys().copied().collect();
    for hash in hashes {
        if sub.blobs.has(&hash) {
            continue;
        }
        let btag = blob_tag(&parent_id, &sub.id, &hash);
        for obj in ctx.blind.matching(&parent_id, BlindKind::EncryptedBlob, &btag, now) {
            try_unwrap_blob_for_any_subchat(ctx, &obj);
        }
    }
}

/// Seals and deposits a [`SubChatInviteEnvelope`] into `parent_id`'s blind storage for each selected member
/// `(member_pk, member_x25519)` other than `me`.
pub(crate) fn deposit_subchat_invites(
    ctx: &Arc<Ctx>,
    parent_id: FolderId,
    sub_channel_pk: [u8; 32],
    statements: &[seedwell_sync_proto::members::Statement],
    members: &[([u8; 32], [u8; 32])],
) -> io::Result<()> {
    let me = *ctx.key.public_key();
    let env = SubChatInviteEnvelope { sub_channel_pk, statements: statements.to_vec() };
    let mut rng = ring::rand::SystemRandom::new();
    let now = now_s();
    for &(member_pk, member_xpk) in members {
        if member_pk == me {
            continue;
        }
        let eph: [u8; 32] = seedwell_sync_proto::random::array(&mut rng).map_err(io::Error::other)?;
        let Ok(sealed) = env.seal(&parent_id, &member_pk, &member_xpk, eph) else { continue };
        let tag = recipient_tag(&parent_id, &member_pk);
        if let Ok(obj) = BlindObject::sign(
            &ctx.key,
            parent_id,
            BlindKind::SubChatInvite,
            tag,
            now,
            now.saturating_add(DEFAULT_BLIND_TTL_S),
            sealed,
        ) {
            deposit_and_broadcast(ctx, obj)?;
        }
    }
    Ok(())
}

/// Formats a blind object id as short hex (diagnostics).
#[allow(dead_code)]
pub(crate) fn short_id(id: &[u8; 32]) -> String {
    hex(&id[..4])
}

#[cfg(test)]
mod tests {
    use super::*;
    use seedwell_sync_proto::device::DeviceKey;

    fn make_obj(key: &DeviceKey, scope: FolderId, created_s: u64, expires_s: u64, payload: Vec<u8>) -> BlindObject {
        BlindObject::sign(key, scope, BlindKind::SubChatCiphertext, [1; 32], created_s, expires_s, payload).unwrap()
    }

    /// The failure: a peer with a future clock bypasses the 30-day TTL ceiling, a single peer floods all 512 slots
    /// with tiny objects to evict other members' traffic, or global eviction fails to persist trimmed scopes so
    /// evicted objects resurrect after a restart.
    #[test]
    fn blind_store_enforces_clock_skew_per_author_count_and_persists_evictions() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlindStore::open(dir.path());
        let now = now_s();
        let scope_a = FolderId([0x11; 32]);
        let author1 = DeviceKey::from_seed(&[1; 32]);
        let author2 = DeviceKey::from_seed(&[2; 32]);

        // 1. Future-dated `created_s` beyond 5-min clock skew is rejected.
        let future = make_obj(&author1, scope_a, now + MAX_CLOCK_SKEW_S + 60, now + MAX_CLOCK_SKEW_S + 3600, b"future".to_vec());
        assert_eq!(store.insert(future, now).unwrap(), None, "future-dated blind object must be rejected");

        // 2. Author2 stores a tiny object; Author1 then inserts 150 tiny objects -> Author1 is capped at
        //    MAX_OBJECTS_PER_AUTHOR_PER_SCOPE (128) and Author2's object is NEVER evicted.
        let keep_me = make_obj(&author2, scope_a, now - 10, now + 3600, b"victim".to_vec());
        let keep_id = store.insert(keep_me, now).unwrap().expect("author2 stored");
        for i in 0..(MAX_OBJECTS_PER_AUTHOR_PER_SCOPE + 25) {
            let obj = make_obj(&author1, scope_a, now, now + 3600, format!("spam-{i}").into_bytes());
            store.insert(obj, now).unwrap();
        }
        assert_eq!(store.count_for(&scope_a), MAX_OBJECTS_PER_AUTHOR_PER_SCOPE + 1);
        assert!(!store.get_many(&scope_a, &[keep_id], now).is_empty(), "author1 spam must not evict author2");

        // 3. Reopening from disk preserves the exact post-eviction count (trimmed scope was durably persisted).
        drop(store);
        let reopened = BlindStore::open(dir.path());
        assert_eq!(reopened.count_for(&scope_a), MAX_OBJECTS_PER_AUTHOR_PER_SCOPE + 1);
        assert!(!reopened.get_many(&scope_a, &[keep_id], now).is_empty());
    }
}
