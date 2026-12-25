//! A folder's or a channel's membership on this device (SPEC §7G.1): kept in `<id>.members` next to the index,
//! proved when connecting, applied when it changes. Everything here works on a [`Space`], so folders and channels
//! share it.
//!
//! When the statements change, [`changed`] brings everything in line: a folder's writer table and this device's
//! access, the sessions (a device that is no longer a member is cut off, the others get the new statements),
//! and an owner's duties (signing again what admins admitted, giving the secret to co-owners).

use std::io;
use std::path::Path;
use std::sync::Arc;

use seedwell_sync_proto::codec::{Reader, put_bytes, put_varint};
use seedwell_sync_proto::ids::{DeviceId, FolderId, ShortId};
use seedwell_sync_proto::keys::{Access, FolderSecret, Proof};
use seedwell_sync_proto::members::{Body, INVITE_VERSION, Membership, Role, Signer, Statement, check_redeem, redeem_proof};
use seedwell_sync_proto::msg::{Members, Message, OwnerKey};

use crate::shared::{Ctx, Space, SpaceKind, lock};

/// A membership file: `MAGIC ‖ format varint ‖ n × (varint length ‖ statement)`. Statements are kept as they
/// came (also kinds this version does not know), so passing them on later loses nothing.
const MAGIC: &[u8] = b"SWMB";
/// The layout of the membership file this version writes and reads.
const MEMBERS_FORMAT: u64 = 1;
/// What the test builds before 0.1.6 wrote.
const OLD_MAGIC: &[u8] = b"SWM2";

/// The secret store's name for a folder's (or channel's) secret `S` (owners only).
pub(crate) fn secret_name(id: &seedwell_sync_proto::ids::FolderId) -> String {
    format!("folder-{id}")
}

/// The secret store's name for the invitation this device joins a folder with.
pub(crate) fn invite_name(id: &seedwell_sync_proto::ids::FolderId) -> String {
    format!("invite-{id}")
}

/// The secret store's name for the links of the invitations this device made for a folder (one per line).
pub(crate) fn links_name(id: &seedwell_sync_proto::ids::FolderId) -> String {
    format!("links-{id}")
}

pub(crate) fn now_s() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The membership file was written by a test build before 0.1.6 (its folder is forgotten at start).
pub(crate) fn from_test_build(path: &Path) -> bool {
    use std::io::Read as _;
    let mut head = [0u8; 4];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && head == OLD_MAGIC
}

/// Reads a folder's membership; a missing file is an empty one.
pub(crate) fn load(path: &Path, folder_pk: [u8; 32]) -> io::Result<Membership> {
    load_into(path, Membership::new(folder_pk))
}

/// Reads a devices group's membership ([`Membership::new_devices`]); a missing file is an empty one.
pub(crate) fn load_devices(path: &Path, group_pk: [u8; 32]) -> io::Result<Membership> {
    load_into(path, Membership::new_devices(group_pk))
}

fn load_into(path: &Path, mut m: Membership) -> io::Result<Membership> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(m),
        Err(e) => return Err(e),
    };
    let damaged = |why: &str| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {why}", path.display()));
    if bytes.starts_with(OLD_MAGIC) {
        return Err(damaged("written by a test build of Seedwell: remove the folder and join it again"));
    }
    let body = bytes.strip_prefix(MAGIC).ok_or_else(|| damaged("not a membership file"))?;
    let mut r = Reader::new(body);
    match r.varint("format").map_err(|e| damaged(&e.to_string()))? {
        MEMBERS_FORMAT => {}
        n => return Err(damaged(&format!("written by a newer Seedwell (format {n}): update Seedwell"))),
    }
    let mut statements = Vec::new();
    while r.remaining() > 0 {
        let b = r.bytes(64 * 1024, "statement").map_err(|e| damaged(&e.to_string()))?;
        statements.push(Statement::from_bytes(b).map_err(|e| damaged(&e.to_string()))?);
    }
    m.add(statements);
    m.set_now(now_s());
    Ok(m)
}

/// Writes a folder's membership atomically.
pub(crate) fn save(path: &Path, m: &Membership) -> io::Result<()> {
    write_bytes(path, &bytes(m))
}

/// A membership as its file keeps it ([`write_bytes`] writes it).
fn bytes(m: &Membership) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    put_varint(&mut out, MEMBERS_FORMAT);
    for st in m.statements() {
        put_bytes(&mut out, &st.to_bytes());
    }
    out
}

/// Writes a membership's [`bytes`] to `path` atomically and durably (`sync_all` before rename).
pub(crate) fn write_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    let tmp = path.with_extension("members.tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    crate::shared::slow_disk();
    std::fs::rename(&tmp, path)
}

/// SecretStore key name for locally persisted room encryption epoch keys (survives >8 rotations across restarts).
pub(crate) fn room_keys_name(id: &FolderId) -> String {
    format!("room-keys-{id}")
}

/// Persists `ring` for channel `id` into `secrets` so old epoch keys remain readable after membership prunes old grants.
pub(crate) fn save_room_keys(secrets: &dyn crate::secrets::SecretStore, id: &FolderId, ring: &seedwell_sync_proto::room_crypto::RoomKeyRing) {
    let bytes = ring.to_bytes();
    if let Err(e) = secrets.put(&room_keys_name(id), &bytes) {
        eprintln!("seedwell chat: could not persist room keys for {id}: {e}");
    }
}

/// Loads locally persisted room epoch keys for channel `id` from `secrets`.
pub(crate) fn load_room_keys(secrets: &dyn crate::secrets::SecretStore, id: &FolderId) -> seedwell_sync_proto::room_crypto::RoomKeyRing {
    secrets
        .get(&room_keys_name(id))
        .ok()
        .flatten()
        .and_then(|b| seedwell_sync_proto::room_crypto::RoomKeyRing::from_bytes(&b))
        .unwrap_or_default()
}

/// "folder" or "channel", for messages.
pub(crate) fn noun(f: &Space) -> &'static str {
    match f.kind {
        SpaceKind::Folder => "folder",
        SpaceKind::Channel => "channel",
        SpaceKind::Devices => "group of your devices",
    }
}

/// Adds statements to a membership and keeps it on disk, serialized under `f.saving` so concurrent writers
/// (admission, removal, rotation, MemberKey publication) can never overwrite each other's updates.
pub(crate) fn add(f: &Space, statements: impl IntoIterator<Item = Statement>) -> bool {
    let _turn = lock(&f.saving);
    let data = {
        let mut m = f.membership.write().unwrap_or_else(|e| e.into_inner());
        let ended = m.set_now(now_s());
        if !m.add(statements) {
            return ended;
        }
        bytes(&m)
    };
    if let Err(e) = write_bytes(&f.members_path, &data) {
        f.problem(format!("the {}'s roles could not be saved: {e}", noun(f)));
    } else {
        f.clear_problem();
    }
    true
}

/// The serials of the statements [`add_by_owner`] signs: each [`Serials::next`] is the next free one.
pub(crate) struct Serials(u64);

impl Serials {
    pub(crate) fn next(&mut self) -> u64 {
        let s = self.0;
        self.0 += 1;
        s
    }
}

/// Signs with `f`'s owner key what `make` decides, on the membership as it is, and adds it, all under one write lock
/// ([`add_decided`]): `make` gets the membership and the serials to give (above every owner statement in it), and
/// returns the bodies. Owner statements made at once (a confirmation of an admin's admission and the user's role
/// change, say) never share a serial, and none is decided on an older look at the membership and added after a newer
/// decision (which reset a device just made an admin to Read only). `None`: the owner key is not on this device; else
/// as [`add`].
pub(crate) fn add_by_owner(f: &Space, make: impl FnOnce(&Membership, &mut Serials) -> Vec<Body>) -> Option<bool> {
    let secret = f.secret.read().unwrap_or_else(|e| e.into_inner()).clone()?;
    Some(add_decided(f, |m| {
        let mut serials = Serials(m.next_serial());
        make(m, &mut serials).into_iter().map(|b| Statement::by_owner(&secret, b)).collect()
    }))
}

/// Adds the statements `make` decides on `f`'s membership as it is, decided, signed and added under one write lock:
/// for every statement whose serial or whose "only when it changes something" check reads the membership (an owner's
/// grant, a device's Follow in the devices group, a channel's Agents). Two such changes made at once then never take
/// the same serial, and neither is decided on a look from before the other was added (the user's later choice was
/// lost: it saw the earlier one's "before" and said nothing). `make` takes no lock (the membership's is held; read
/// another space's membership before, never inside); the file is saved after, outside it. As [`add`].
pub(crate) fn add_decided(f: &Space, make: impl FnOnce(&Membership) -> Vec<Statement>) -> bool {
    let _turn = lock(&f.saving);
    let data = {
        let mut m = f.membership.write().unwrap_or_else(|e| e.into_inner());
        let ended = m.set_now(now_s());
        let statements = make(&m);
        if statements.is_empty() {
            return ended;
        }
        decided(&f.id);
        if !m.add(statements) {
            return ended;
        }
        bytes(&m)
    };
    if let Err(e) = write_bytes(&f.members_path, &data) {
        f.problem(format!("the {}'s roles could not be saved: {e}", noun(f)));
    } else {
        f.clear_problem();
    }
    true
}

/// A hook [`add_decided`] runs once for a space ([`test_while_deciding`]).
type DecidedHook = Box<dyn FnOnce() + Send>;
static DECIDED: std::sync::Mutex<std::collections::BTreeMap<String, DecidedHook>> = std::sync::Mutex::new(std::collections::BTreeMap::new());
static DECIDED_HOOKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// **Tests:** `hook` runs once, in the next [`add_decided`] on space `id` that decides to say something: after the
/// decision and before its statements are added, with the membership's write lock held (as a second change made at
/// that moment would land). `None` takes it away.
#[doc(hidden)]
pub fn test_while_deciding(id: &seedwell_sync_proto::ids::FolderId, hook: Option<Box<dyn FnOnce() + Send>>) {
    let mut hooks = DECIDED.lock().unwrap_or_else(|e| e.into_inner());
    hooks.remove(&id.to_string());
    hooks.extend(hook.map(|h| (id.to_string(), h)));
    DECIDED_HOOKED.store(!hooks.is_empty(), std::sync::atomic::Ordering::SeqCst);
}

fn decided(id: &seedwell_sync_proto::ids::FolderId) {
    if !DECIDED_HOOKED.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let hook = {
        let mut hooks = DECIDED.lock().unwrap_or_else(|e| e.into_inner());
        let hook = hooks.remove(&id.to_string());
        DECIDED_HOOKED.store(!hooks.is_empty(), std::sync::atomic::Ordering::SeqCst);
        hook
    };
    if let Some(hook) = hook {
        hook();
    }
}

/// The sharing ended (or counts again) since the last look: true then (call [`changed`]).
pub(crate) fn tick(f: &Space) -> bool {
    f.membership.write().unwrap_or_else(|e| e.into_inner()).set_now(now_s())
}

/// Signs `body` with the folder (or channel) key, on an owner device. Only for a statement that takes no owner serial
/// (an invitation, a revocation): a grant, a removal or a share end goes through [`add_by_owner`].
pub(crate) fn by_owner(f: &Space, body: Body) -> Option<Statement> {
    let secret = f.secret.read().unwrap_or_else(|e| e.into_inner()).clone()?;
    Some(Statement::by_owner(&secret, body))
}

/// Signs this device's name and its user's into the membership when it is a member there and they differ from what
/// it published (or it published none): every member then shows them, also one that never met this device. True
/// when it added one (call [`changed`] then, so the sessions get it).
pub(crate) fn publish_profile(ctx: &Ctx, f: &Space) -> bool {
    use seedwell_sync_proto::direct::{public_of, secret_of};
    use seedwell_sync_proto::members::profile_name_ok;
    let me = *ctx.key.public_key();
    let name = lock(&ctx.device_name).clone();
    let user = lock(&ctx.user_name).clone();
    let mut changed = false;
    // Not into a devices group the device moved on from.
    if f.kind == SpaceKind::Devices && ctx.registry.devices().map(|g| g.id) != Some(f.id) {
        return false;
    }
    if profile_name_ok(&name, false) && profile_name_ok(&user, true) {
        let serial = {
            let m = f.membership.read().unwrap_or_else(|e| e.into_inner());
            if m.role(&me).is_some() && m.profile(&me) != Some((name.as_str(), user.as_str())) {
                Some(m.next_profile_serial(&me))
            } else {
                None
            }
        };
        if let Some(serial) = serial {
            let st = Statement::by_device(&ctx.key, &f.id, Body::Profile { device_name: name, user_name: user, serial, at_s: now_s() });
            changed |= add(f, [st]);
        }
    }
    // Every member of a channel publishes its X25519 key so room owners and sub-chat creators can wrap room
    // encryption keys for approved members (even across relays or while offline).
    if f.kind == SpaceKind::Channel {
        let my_xpk = public_of(&secret_of(&ctx.key));
        let serial = {
            let m = f.membership.read().unwrap_or_else(|e| e.into_inner());
            if m.role(&me).is_some() && m.member_x25519(&me) != Some(my_xpk) {
                Some(m.next_member_key_serial(&me))
            } else {
                None
            }
        };
        if let Some(serial) = serial {
            let st = Statement::by_device(&ctx.key, &f.id, Body::MemberKey { x25519: my_xpk, serial, at_s: now_s() });
            changed |= add(f, [st]);
        }
    }
    changed
}

/// Atomically removes `target_pk` from a folder or channel and (for encrypted channels) rotates its room encryption
/// key to `next_epoch` under global lock order `order -> saving -> membership -> key_ring`, persisting durably before
/// activating the new key in memory and refreshing blind-hosted sub-chat envelopes for surviving members.
pub(crate) fn remove_and_rotate(ctx: &Arc<Ctx>, f: &Space, target_pk: [u8; 32]) -> Result<bool, crate::service::SyncError> {
    use seedwell_sync_proto::direct::{public_of, secret_of};
    use seedwell_sync_proto::random::array;
    use seedwell_sync_proto::room_crypto::EncryptedChatBody;

    let ch = if f.kind == SpaceKind::Channel { ctx.registry.channel(&f.id) } else { None };
    let is_encrypted_channel = ch.as_ref().is_some_and(|c| lock(&c.quick_send).is_none());
    // Global lock order: order -> saving -> membership -> settings -> store -> key_ring.
    // Snapshot parent channel member X25519 keys BEFORE locking `ch.order` so we never nest locks across two channels.
    let parent_member_keys: std::collections::BTreeMap<[u8; 32], [u8; 32]> = {
        let parent_id = f.membership.read().unwrap_or_else(|e| e.into_inner()).sub_chat().map(|sc| FolderId::of_public_key(&sc.parent_pk));
        parent_id
            .and_then(|pid| ctx.registry.channel(&pid))
            .map(|pch| pch.membership.read().unwrap_or_else(|e| e.into_inner()).approved_member_keys().into_iter().collect())
            .unwrap_or_default()
    };
    let _order = ch.as_ref().map(|c| lock(&c.order));
    let _turn = lock(&f.saving);
    let Some(secret) = f.secret.read().unwrap_or_else(|e| e.into_inner()).clone() else {
        return Err(crate::service::invalid("missing owner key"));
    };
    let me = *ctx.key.public_key();
    let mut next = f.membership.read().unwrap_or_else(|e| e.into_inner()).clone();
    if is_encrypted_channel && next.signing_authority() != Some(me) {
        return Err(crate::service::invalid("only the channel's primary owner can remove members and rotate the encryption key"));
    }
    let serial = next.next_serial();
    let remove_st = Statement::by_owner(&secret, Body::Remove { device: target_pk, serial, at_s: now_s() });
    let mut changed = next.add([remove_st]);

    type SubchatRefresh = (FolderId, [u8; 32], Vec<Statement>, Vec<([u8; 32], [u8; 32])>);
    let mut rotated_key: Option<(u32, seedwell_sync_proto::room_crypto::RoomKey)> = None;
    let mut subchat_refresh: Option<SubchatRefresh> = None;
    if let Some(ch) = &ch
        && is_encrypted_channel
        && next.signing_authority() == Some(me)
    {
        let my_xpk = public_of(&secret_of(&ctx.key));
        let mut keys: std::collections::BTreeMap<[u8; 32], [u8; 32]> = next.approved_member_keys().into_iter().collect();
        if next.role(&me).is_some() {
            keys.insert(me, my_xpk);
        }
        for (&pk, &xpk) in &parent_member_keys {
            if next.role(&pk).is_some() && !keys.contains_key(&pk) && seedwell_sync_proto::room_crypto::is_valid_x25519(&xpk) {
                keys.insert(pk, xpk);
            }
        }
        // Also carry forward each surviving active member's previously wrapped X25519 key from prior RoomKey grants
        // (essential when a sub-chat member was offline since creation and never connected directly to this sub-chat).
        for st in next.statements() {
            if let (Body::RoomKey { member, member_x25519, .. }, Signer::Folder) = (&st.body, st.signer)
                && next.role(member).is_some()
                && !keys.contains_key(member)
                && seedwell_sync_proto::room_crypto::is_valid_x25519(member_x25519)
            {
                keys.insert(*member, *member_x25519);
            }
        }
        for p in ctx.registry.peers() {
            if next.role(&p.device_pk).is_some()
                && !keys.contains_key(&p.device_pk)
                && let Some(dk) = *lock(&p.direct_key)
                && dk.device == p.device_pk
                && seedwell_sync_proto::room_crypto::is_valid_x25519(&dk.x25519)
            {
                keys.insert(p.device_pk, dk.x25519);
            }
        }
        for (&pk, &xpk) in lock(&ctx.peer_x25519).iter() {
            if next.role(&pk).is_some() && !keys.contains_key(&pk) && seedwell_sync_proto::room_crypto::is_valid_x25519(&xpk) {
                keys.insert(pk, xpk);
            }
        }
        let approved: Vec<([u8; 32], [u8; 32])> = keys.into_iter().collect();
        let mut rng = ring::rand::SystemRandom::new();
        let (next_ep, new_key, mut stmts) = {
            let ring = lock(&ch.key_ring);
            ring.prepare_rotation(&secret, next.latest_room_key_epoch(), &approved, &mut rng)
                .map_err(|e| crate::service::invalid(format!("room key rotation failed: {e}")))?
        };
        // If this is a private sub-chat, re-seal its title under the new active epoch so surviving/later members can read it.
        let parent_id = next.sub_chat().map(|sc| FolderId::of_public_key(&sc.parent_pk));
        if let Some(sc) = next.sub_chat() {
            let pid = FolderId::of_public_key(&sc.parent_pk);
            let title = lock(&ch.name).clone();
            let salt: [u8; 12] = array(&mut rng).map_err(io::Error::other)?;
            let encrypted_title = EncryptedChatBody::seal_title(&f.id, &pid, next_ep, &new_key, salt, &title).to_bytes();
            stmts.push(Statement::by_owner(
                &secret,
                Body::SubChat {
                    parent_pk: sc.parent_pk,
                    creator: sc.creator,
                    creator_sig: sc.creator_sig,
                    epoch: next_ep,
                    encrypted_title,
                },
            ));
        }
        changed |= next.add(stmts);
        rotated_key = Some((next_ep, new_key));
        if let Some(pid) = parent_id {
            subchat_refresh = Some((pid, *secret.public_key(), next.statements().cloned().collect(), approved));
        }
    }

    if !changed {
        return Ok(false);
    }
    save(&f.members_path, &next)?;
    *f.membership.write().unwrap_or_else(|e| e.into_inner()) = next;
    let ring_to_save = if let (Some(ch), Some((ep, key))) = (&ch, rotated_key) {
        let mut ring = lock(&ch.key_ring);
        ring.insert(ep, key);
        Some(ring.clone())
    } else {
        None
    };
    f.clear_problem();
    drop(_turn);
    drop(_order);
    if let Some(ring) = ring_to_save {
        save_room_keys(&*ctx.secrets, &f.id, &ring);
    }
    if let Some((pid, sub_pk, stmts, approved)) = subchat_refresh {
        let _ = crate::blind::deposit_subchat_invites(ctx, pid, sub_pk, &stmts, &approved);
    }
    Ok(true)
}

/// Synchronises a channel's owner-managed [`seedwell_sync_proto::room_crypto::RoomKeyRing`] with its membership:
/// - Unwraps owner-signed epoch keys addressed to this device and decrypts any previously locked messages (returning
///   those newly decrypted messages so callers replay delivery events exactly once).
/// - On the room's single designated signing authority (`signing_authority() == Some(me)`): rotates atomically when
///   any previously keyed member is no longer active (removed or expired), or wraps the current epoch for newly
///   approved members / rotated X25519 keys. Persists durably before activating any new key in memory.
pub(crate) fn sync_room_keys(ctx: &Arc<Ctx>, f: &Space) -> (bool, Vec<seedwell_sync_proto::chat::ChatMessage>) {
    use seedwell_sync_proto::direct::{public_of, secret_of};
    use seedwell_sync_proto::ids::FolderId;
    use seedwell_sync_proto::members::Signer;
    use seedwell_sync_proto::random::array;
    use seedwell_sync_proto::room_crypto::{EncryptedChatBody, wrap_room_key};

    if f.kind != SpaceKind::Channel {
        return (false, Vec::new());
    }
    let Some(ch) = ctx.registry.channel(&f.id) else {
        return (false, Vec::new());
    };
    if lock(&ch.quick_send).is_some() {
        return (false, Vec::new());
    }
    let me = *ctx.key.public_key();
    let my_xsec = secret_of(&ctx.key);
    let my_xpk = public_of(&my_xsec);

    // 1. Unwrap any owner-signed epoch keys addressed to this device.
    // Snapshot membership BEFORE locking `store` / `key_ring` to avoid any RwLock/Mutex lock-order cycle.
    let m_snapshot = f.membership.read().unwrap_or_else(|e| e.into_inner()).clone();
    let mut newly_unlocked = Vec::new();
    let mut has_attachments = false;
    let ring_to_save = {
        let mut store = lock(&ch.store);
        let mut ring = lock(&ch.key_ring);
        let added = ring.sync_from_membership(&f.id, &m_snapshot, &me, &my_xsec);
        if added {
            let (msgs, att) = store.decrypt_all(&ring);
            newly_unlocked = msgs;
            has_attachments = att;
            if let Some(sc) = m_snapshot.sub_chat() {
                let parent_id = FolderId::of_public_key(&sc.parent_pk);
                if let Ok(env) = EncryptedChatBody::from_bytes(sc.encrypted_title)
                    && let Some(title) = env.open_title(&f.id, &parent_id, &ring)
                {
                    *lock(&ch.name) = title;
                }
            }
            Some(ring.clone())
        } else {
            None
        }
    };
    if let Some(ring) = ring_to_save {
        save_room_keys(&*ctx.secrets, &f.id, &ring);
    }
    if !newly_unlocked.is_empty() {
        ch.flush_store();
    }
    if has_attachments {
        crate::blind::try_unwrap_missing_blobs(ctx, &ch);
        let room: Arc<dyn crate::room::Room> = ch.clone();
        crate::blobs::kick(ctx, &room);
    }

    // 2. Single-writer designated owner duties under `order -> saving`: rotate if any keyed member became inactive
    // (removed or expired), or wrap the current epoch key for active members lacking a grant for their current X25519 key.
    let parent_member_keys: std::collections::BTreeMap<[u8; 32], [u8; 32]> = m_snapshot
        .sub_chat()
        .map(|sc| FolderId::of_public_key(&sc.parent_pk))
        .and_then(|pid| ctx.registry.channel(&pid))
        .map(|pch| pch.membership.read().unwrap_or_else(|e| e.into_inner()).approved_member_keys().into_iter().collect())
        .unwrap_or_default();
    let _order = lock(&ch.order);
    let _turn = lock(&f.saving);
    let Some(secret) = f.secret.read().unwrap_or_else(|e| e.into_inner()).clone() else {
        return (false, newly_unlocked);
    };
    let mut next = f.membership.read().unwrap_or_else(|e| e.into_inner()).clone();
    if next.signing_authority() != Some(me) || !next.encrypted_room() {
        return (false, newly_unlocked);
    }
    let latest_epoch = next.latest_room_key_epoch();
    let mut keys: std::collections::BTreeMap<[u8; 32], [u8; 32]> = next.approved_member_keys().into_iter().collect();
    if next.role(&me).is_some() {
        keys.insert(me, my_xpk);
    }
    for (&pk, &xpk) in &parent_member_keys {
        if next.role(&pk).is_some() && !keys.contains_key(&pk) && seedwell_sync_proto::room_crypto::is_valid_x25519(&xpk) {
            keys.insert(pk, xpk);
        }
    }
    for st in next.statements() {
        if let (Body::RoomKey { member, member_x25519, .. }, Signer::Folder) = (&st.body, st.signer)
            && next.role(member).is_some()
            && !keys.contains_key(member)
            && seedwell_sync_proto::room_crypto::is_valid_x25519(member_x25519)
        {
            keys.insert(*member, *member_x25519);
        }
    }
    for p in ctx.registry.peers() {
        if next.role(&p.device_pk).is_some()
            && !keys.contains_key(&p.device_pk)
            && let Some(dk) = *lock(&p.direct_key)
            && dk.device == p.device_pk
            && seedwell_sync_proto::room_crypto::is_valid_x25519(&dk.x25519)
        {
            keys.insert(p.device_pk, dk.x25519);
        }
    }
    for (&pk, &xpk) in lock(&ctx.peer_x25519).iter() {
        if next.role(&pk).is_some() && !keys.contains_key(&pk) && seedwell_sync_proto::room_crypto::is_valid_x25519(&xpk) {
            keys.insert(pk, xpk);
        }
    }
    let mut keyed_at_latest: std::collections::BTreeSet<([u8; 32], [u8; 32])> = std::collections::BTreeSet::new();
    let mut inactive_was_keyed = false;
    for st in next.statements() {
        if let (Body::RoomKey { epoch, member, member_x25519, .. }, Signer::Folder) = (&st.body, st.signer)
            && *epoch == latest_epoch
        {
            keyed_at_latest.insert((*member, *member_x25519));
            if next.role(member).is_none() {
                inactive_was_keyed = true;
            }
        }
    }

    let approved: Vec<([u8; 32], [u8; 32])> = keys.into_iter().collect();
    let mut rng = ring::rand::SystemRandom::new();
    if inactive_was_keyed {
        let prep = {
            let ring = lock(&ch.key_ring);
            ring.prepare_rotation(&secret, latest_epoch, &approved, &mut rng)
        };
        let Ok((next_ep, new_key, mut stmts)) = prep else {
            f.problem("the channel's encryption key could not be rotated".into());
            return (false, newly_unlocked);
        };
        let parent_id = next.sub_chat().map(|sc| FolderId::of_public_key(&sc.parent_pk));
        if let Some(sc) = next.sub_chat() {
            let pid = FolderId::of_public_key(&sc.parent_pk);
            let title = lock(&ch.name).clone();
            if let Ok(salt) = array::<12>(&mut rng) {
                let encrypted_title = EncryptedChatBody::seal_title(&f.id, &pid, next_ep, &new_key, salt, &title).to_bytes();
                stmts.push(Statement::by_owner(
                    &secret,
                    Body::SubChat {
                        parent_pk: sc.parent_pk,
                        creator: sc.creator,
                        creator_sig: sc.creator_sig,
                        epoch: next_ep,
                        encrypted_title,
                    },
                ));
            }
        }
        if !next.add(stmts) {
            return (false, newly_unlocked);
        }
        if let Err(e) = save(&f.members_path, &next) {
            f.problem(format!("the channel's rotated keys could not be saved: {e}"));
            return (false, newly_unlocked);
        }
        let stmts_snapshot: Vec<Statement> = next.statements().cloned().collect();
        *f.membership.write().unwrap_or_else(|e| e.into_inner()) = next;
        let ring_to_save = {
            let mut ring = lock(&ch.key_ring);
            ring.insert(next_ep, new_key);
            ring.clone()
        };
        f.clear_problem();
        drop(_turn);
        drop(_order);
        save_room_keys(&*ctx.secrets, &f.id, &ring_to_save);
        if let Some(pid) = parent_id {
            let _ = crate::blind::deposit_subchat_invites(ctx, pid, *secret.public_key(), &stmts_snapshot, &approved);
        }
        return (true, newly_unlocked);
    }

    let current_key = lock(&ch.key_ring).key_for(latest_epoch).cloned();
    let Some(current_key) = current_key else {
        return (false, newly_unlocked);
    };
    let mut grants = Vec::new();
    for (member_pk, member_xpk) in approved {
        if keyed_at_latest.contains(&(member_pk, member_xpk)) {
            continue;
        }
        let Ok(eph_secret) = array::<32>(&mut rng) else { continue };
        match wrap_room_key(&f.id, latest_epoch, &current_key, &member_pk, &member_xpk, eph_secret) {
            Ok((ephemeral, wrapped)) => {
                grants.push(Statement::by_owner(
                    &secret,
                    Body::RoomKey {
                        epoch: latest_epoch,
                        member: member_pk,
                        member_x25519: member_xpk,
                        ephemeral,
                        wrapped,
                    },
                ));
            }
            Err(e) => {
                f.problem(format!("could not wrap encryption key for a member: {e}"));
            }
        }
    }
    if grants.is_empty() || !next.add(grants) {
        return (false, newly_unlocked);
    }
    if let Err(e) = save(&f.members_path, &next) {
        f.problem(format!("the channel's encryption keys could not be saved: {e}"));
        return (false, newly_unlocked);
    }
    *f.membership.write().unwrap_or_else(|e| e.into_inner()) = next;
    f.clear_problem();
    (true, newly_unlocked)
}

/// The membership changed: bring a folder's core, the sessions and this device's duties in line.
/// The short ids of every device that counts in the folder now (any role).
pub(crate) fn member_ids(m: &Membership) -> std::collections::BTreeSet<ShortId> {
    m.members().map(|(pk, _)| DeviceId::of_public_key(pk).short()).collect()
}

/// An owner signs again what admins admitted (same role, same invitation, same time: [`confirmations`]), so those
/// devices stay if that admin is later demoted. True when it signed any. Nothing on a device that is not an owner.
pub(crate) fn confirm_admitted(ctx: &Ctx, f: &Space) -> bool {
    if f.role_of(ctx.key.public_key()) != Some(Role::Owner) {
        return false;
    }
    add_by_owner(f, confirmations) == Some(true)
}

/// The owner's statements that sign again what admins admitted in `m`: per member whose role rests on an admin's
/// grant only, the same role and invitation, dated when the admin admitted it, not when the owner signs: confirming
/// decides nothing new, so the member's time stays. Dated by the owner's clock, a device an admin admitted Read only
/// under *Read only* (dated a second after it came on) and confirmed in the second it came on (or by an owner whose
/// clock is behind) counted as Read only from before, and turning it off left it Read only for good.
fn confirmations(m: &Membership, serials: &mut Serials) -> Vec<Body> {
    let since: std::collections::BTreeMap<[u8; 32], u64> = m.members().map(|(pk, mm)| (*pk, mm.since_s)).collect();
    m.to_confirm()
        .into_iter()
        .map(|(device, role, invite)| {
            let at_s = since.get(&device).copied().unwrap_or_else(now_s);
            Body::Grant { device, role, serial: serials.next(), at_s, invite }
        })
        .collect()
}

/// Device `me` holds its changes to the folder of membership `m` back (SPEC §7G.1 *Read only*): the folder is Read only
/// and `me` is a member that could write but is not an owner. Its role stays as it is; only the owners' versions count
/// meanwhile ([`Membership::writers`]).
pub(crate) fn held_read_only(m: &Membership, me: &[u8; 32]) -> bool {
    m.read_only() && m.role(me).is_some_and(|r| r != Role::Owner && r.access() == Access::Write)
}

/// Tells folder core `core` whether this device holds its changes back (`held`, [`held_read_only`]), before its
/// membership is applied: held, the core notes it, so once it signs again (here, or at the next start) what it changed
/// meanwhile becomes its own versions; not held and not signing by its `role` (it reads only, or was removed), it
/// forgets it (a reader's changes stay local differences). Otherwise the core clears it itself as it signs again.
pub(crate) fn core_held(core: &mut seedwell_sync::folder::FolderCore, held: bool, role: Option<Role>) -> io::Result<()> {
    if held {
        core.set_held(true)
    } else if role.is_none_or(|r| r.access() == Access::Read) {
        core.set_held(false)
    } else {
        Ok(())
    }
}

/// An owner's *Read only* setting `on` for the folder of membership `m`: its statement, when that is not what the
/// folder says already ([`add_by_owner`] gives the serial).
pub(crate) fn read_only_statement(m: &Membership, serials: &mut Serials, on: bool) -> Vec<Body> {
    if m.read_only() == on { Vec::new() } else { vec![Body::ReadOnly { on, serial: serials.next(), at_s: now_s() }] }
}

/// Sends the session `p` the membership of `f` (`statements`), and the owner key `key` right behind it, at once; a
/// channel's through the session's chat queue ([`crate::chat::push_membership`]), in order with every chat frame
/// queued before them.
fn send_members(ctx: &Arc<Ctx>, f: &Space, p: &Arc<crate::shared::PeerHandle>, statements: &[Statement], key: Option<&FolderSecret>) {
    let mut frames = vec![Message::Members(Members { folder_id: f.id, statements: statements.to_vec() })];
    frames.extend(key.map(|s| Message::OwnerKey(OwnerKey { folder_id: f.id, secret: *s.as_bytes() })));
    match ctx.registry.channel(&f.id).filter(|_| f.kind == SpaceKind::Channel) {
        // Under the channel's order: messages decided before this change go to the session before it.
        Some(c) => {
            let _order = lock(&c.order);
            crate::chat::push_membership(ctx, p, f.id, frames);
        }
        None => {
            for m in frames {
                p.control.send_now(m);
            }
        }
    }
}

pub(crate) async fn changed(ctx: &Arc<Ctx>, f: &Arc<Space>) {
    let me = *ctx.key.public_key();
    // Admitted (or not named here yet): the others learn this device's name and X25519 key with the statements below.
    publish_profile(ctx, f);
    confirm_admitted(ctx, f);
    let (_, newly_unlocked) = sync_room_keys(ctx, f);
    if !newly_unlocked.is_empty()
        && let Some(ch) = ctx.registry.channel(&f.id)
    {
        crate::chat::announce_unlocked(ctx, &ch, &newly_unlocked).await;
    }
    // Removals this device asked for that the owners carried out are done.
    crate::removals::settle(f);
    // The folder is Read only (its owners' setting) and this device is not an owner: it holds its changes back.
    let held = f.kind == SpaceKind::Folder && held_read_only(&f.membership.read().unwrap_or_else(|e| e.into_inner()), &me);
    f.held_read_only.store(held, std::sync::atomic::Ordering::SeqCst);
    let (role, statements) = {
        let m = f.membership.read().unwrap_or_else(|e| e.into_inner());
        (m.role(&me), m.statements().cloned().collect::<Vec<_>>())
    };

    // A folder's core: who writes, and whether this device does.
    if let Some(folder) = ctx.registry.folder(&f.id) {
        let (f2, space) = (folder.clone(), f.clone());
        let set = tokio::task::spawn_blocking(move || {
            let mut core = lock(&f2.core);
            // The membership as it is now, read under the core's lock: calls of this function overlap, and one that
            // read it earlier must not apply an older membership after a newer one (a device just admitted would be
            // told it may only read again, and its edits kept as a reader's).
            let (role, writers, members, owners, held) = {
                let m = space.membership.read().unwrap_or_else(|e| e.into_inner());
                (m.role(&me), m.writers(), member_ids(&m), m.read_only().then(|| m.owners()), held_read_only(&m, &me))
            };
            let access = if held { Access::Read } else { role.map_or(Access::Read, Role::access) };
            // Read only: only the owners' versions count here.
            core.set_read_only(owners.as_deref()).map_err(|e| e.to_string())?;
            core_held(&mut core, held, role).map_err(|e| e.to_string())?;
            // Joining with write access, not admitted yet: what it changes meanwhile is its own once it is.
            let awaiting = role.is_none() && lock(&space.invite).as_ref().is_some_and(|i| i.invite.role.access() == Access::Write);
            let signed = core.signs();
            // With the flag as it was while it waited: admitted now, its changes made meanwhile become its versions.
            core.set_membership(&writers, access).map_err(|e| e.to_string())?;
            core.set_awaiting_write(awaiting);
            // A device no longer a member (removed, or its access ended with the sharing) is no source or holder any
            // more (its entries stay: which version is current never changes). Only as a member: one still waiting to
            // be admitted may not know them all yet.
            if role.is_some() {
                core.set_members(&members).map_err(|e| e.to_string())?;
                lock(&f2.items).set_not_members(core.not_members());
            }
            Ok::<_, String>((core.index_state().map(|(_, s)| s).unwrap_or(0), !signed && core.signs()))
        })
        .await;
        match set {
            // Allowed to write now, its files only it had became its own: the sessions announce them, and a scan
            // reads the changes it made while it waited into its own versions.
            Ok(Ok((seq, began_signing))) => {
                folder.local_seq.send_if_modified(|s| std::mem::replace(s, seq) != seq);
                if began_signing {
                    folder.rescan.notify_one();
                }
            }
            Ok(Err(e)) => f.problem(format!("the folder's membership could not be applied: {e}")),
            Err(_) => {}
        }
    }
    // Admitted: the invitation has done its job.
    if role.is_some() && lock(&f.invite).take().is_some() {
        let _ = ctx.secrets.delete(&invite_name(&f.id));
        lock(&f.notes).refused = None;
    }

    // Sessions: a device that is no longer a member is cut off; every other one gets the statements, and a
    // co-owner the folder secret.
    let secret = f.secret.read().unwrap_or_else(|e| e.into_inner()).clone();
    for p in ctx.registry.peers() {
        if p.access(&f.id).is_none() {
            continue;
        }
        match f.role_of(&p.device_pk) {
            None => {
                // Told first, so it knows; then the session ends (a channel only stops being shared over it).
                send_members(ctx, f, &p, &statements, None);
                // A channel or the devices group only stops being shared over it (the session may carry folders).
                if f.kind != SpaceKind::Folder {
                    p.folders.write().unwrap_or_else(|e| e.into_inner()).remove(&f.id);
                    continue;
                }
                let ended = f.membership.read().unwrap_or_else(|e| e.into_inner()).expired(&p.device_pk);
                let reason = if ended { "this folder is no longer shared" } else { "this device was removed from a folder" }.to_string();
                p.control.send_now(Message::Close(seedwell_sync_proto::msg::Close { reason }));
            }
            // A device this one (an admin) asked the owners to remove: cut off here until their removal comes.
            Some(_) if crate::removals::waiting(f, &p.device_pk) => crate::removals::cut_off(f, &p).await,
            Some(r) => {
                crate::removals::send_waiting(f, &p).await;
                p.folders.write().unwrap_or_else(|e| e.into_inner()).insert(f.id, r.access());
                send_members(ctx, f, &p, &statements, secret.as_ref().filter(|_| r == Role::Owner));
                // Messages it sent whose author this device did not know: asked for again once one may post.
                if f.kind == SpaceKind::Channel
                    && let Some(c) = ctx.registry.channel(&f.id)
                {
                    crate::chat::ask_again_if_admitted(ctx, &c, &p);
                }
            }
        }
    }
    // The devices group, or a folder or channel that may follow in it: what follows is brought in line.
    if f.kind == SpaceKind::Devices || ctx.registry.devices().is_some() {
        ctx.devices_wake.notify_one();
    }
}

/// This device's proofs for a folder (or channel) in a Join, for the device `peer_pk`: its grant (and the admin's
/// that signed it), or the invitation it joins with, bound to the session, or, following one of the user's own
/// devices and talking to one of them, that it is one of them ([`Proof::Sibling`]). `None`: nothing to prove
/// (removed, or never a member).
pub(crate) fn proofs(ctx: &Ctx, f: &Space, exporter: &[u8; 32], peer_pk: &[u8; 32]) -> Option<Vec<Proof>> {
    let me = ctx.key.public_key();
    let grants = f.membership.read().unwrap_or_else(|e| e.into_inner()).proofs_for(me);
    if !grants.is_empty() {
        return Some(grants.iter().map(|st| Proof::Grant(st.to_bytes())).collect());
    }
    if let Some(invite) = lock(&f.invite).clone() {
        return Some(vec![Proof::Invite(redeem_proof(&invite.invite, &invite.token_seed, me, exporter))]);
    }
    // A devices group this device moves to (its key changed after a removal): nothing to prove; its members know
    // this device's key from the group it moved from.
    if f.kind == SpaceKind::Devices {
        return f.following.load(std::sync::atomic::Ordering::SeqCst).then(Vec::new);
    }
    crate::devices::sibling_proof(ctx, f, peer_pk).map(|p| vec![p])
}

/// What a peer's Join proves for one folder.
pub(crate) enum Proved {
    /// A member, with this access.
    Member(Access),
    /// It redeemed an invitation that this device refused, for this reason (told to the peer).
    Refused(String),
    /// It redeemed a pairing link of this device's: waiting for the user here to confirm (the devices group only).
    Pending,
    /// Nothing this device can accept (a joining device met a member that does not admit).
    Nothing,
}

/// Checks a peer's proofs for a folder (or channel); admits a device that redeems an invitation when this device
/// is an owner or admin. `changed` is set when the membership changed (call [`changed`] once the session runs).
pub(crate) fn check(ctx: &Ctx, f: &Space, peer_pk: &[u8; 32], exporter: &[u8; 32], proofs: &[Proof], changed: &mut bool) -> Proved {
    let grants: Vec<Statement> = proofs
        .iter()
        .filter_map(|p| match p {
            Proof::Grant(b) => Statement::from_bytes(b).ok(),
            _ => None,
        })
        .collect();
    *changed |= add(f, grants);
    // An admin's device that asked the owners to remove this one keeps it out until their removal comes.
    if crate::removals::waiting(f, peer_pk) {
        return Proved::Refused(format!("an admin of this {} asked its owner to remove this device", noun(f)));
    }
    if let Some(r) = f.role_of(peer_pk) {
        return Proved::Member(r.access());
    }
    // One of the user's own devices, for a folder or channel that follows: admitted by an owner or admin here.
    if f.kind != SpaceKind::Devices
        && let Some(group) = proofs.iter().find_map(|p| match p {
            Proof::Sibling(b) => Some(b.as_slice()),
            _ => None,
        })
    {
        return crate::devices::check_sibling(ctx, f, peer_pk, group, changed);
    }
    let Some(invite) = proofs.iter().find_map(|p| match p {
        Proof::Invite(b) => check_redeem(b, peer_pk, exporter),
        _ => None,
    }) else {
        // An invitation of a later version: an owner or admin says it cannot read it, so the joining device knows.
        let newer = proofs.iter().any(|p| matches!(p, Proof::Invite(b) if b.first().is_some_and(|v| *v != INVITE_VERSION)));
        if newer && f.role_of(ctx.key.public_key()).is_some_and(Role::admits) {
            return Proved::Refused(format!("an owner or admin of this {} runs an older Seedwell that cannot read this link: it needs an update", noun(f)));
        }
        return Proved::Nothing;
    };
    let me = ctx.key.public_key();
    let now = now_s();
    let verdict = f.membership.read().unwrap_or_else(|e| e.into_inner()).check_admit(me, &invite, peer_pk, now);
    match verdict {
        Ok(Some(r)) => Proved::Member(r.access()),
        // A pairing link: only the device that made it admits, once the user there confirms.
        Ok(None) if f.kind == SpaceKind::Devices => crate::devices::pair_request(ctx, peer_pk, &invite),
        Ok(None) => {
            let grant = |serial| Body::Grant { device: *peer_pk, role: invite.role, serial, at_s: now, invite: Some(invite) };
            let added = match f.role_of(me) {
                // Checked again on the membership the grant joins (a use of the invitation counted meanwhile).
                Some(Role::Owner) => add_by_owner(f, |m, serials| match m.check_admit(me, &invite, peer_pk, now) {
                    Ok(None) => vec![grant(serials.next())],
                    _ => Vec::new(),
                }),
                _ => Some(add(f, [Statement::by_device(&ctx.key, &f.id, grant(0))])),
            };
            let Some(added) = added else { return Proved::Refused(format!("the {}'s owner key is missing on this device", noun(f))) };
            *changed |= added;
            match f.role_of(peer_pk) {
                Some(r) => Proved::Member(r.access()),
                None => Proved::Refused("the admission was not accepted".into()),
            }
        }
        // A device that is not an owner or admin does not admit: the joining device keeps looking.
        Err(seedwell_sync_proto::members::AdmitError::NotAllowed) if !f.role_of(me).is_some_and(Role::admits) => Proved::Nothing,
        Err(e) if f.kind == SpaceKind::Devices => Proved::Refused(crate::devices::refusal(e)),
        Err(e) => Proved::Refused(e.to_string()),
    }
}

/// A co-owner receives the folder (or channel) secret from an owner.
pub(crate) async fn owner_key(ctx: &Arc<Ctx>, f: &Arc<Space>, from: &[u8; 32], secret: [u8; 32]) {
    let me = *ctx.key.public_key();
    // A devices group this device moved on from keeps no key: its old key is worth nothing.
    if f.kind == SpaceKind::Devices && ctx.registry.devices().map(|g| g.id) != Some(f.id) {
        return;
    }
    let s = FolderSecret::from_bytes(secret);
    let fits = s.public_key() == f.public.public_key();
    if !fits || f.role_of(from) != Some(Role::Owner) || f.role_of(&me) != Some(Role::Owner) {
        return;
    }
    if f.secret.read().unwrap_or_else(|e| e.into_inner()).is_some() {
        return;
    }
    if let Err(e) = ctx.secrets.put(&secret_name(&f.id), s.as_bytes()) {
        f.problem(format!("the {}'s owner key could not be saved: {e}", noun(f)));
        return;
    }
    *f.secret.write().unwrap_or_else(|e| e.into_inner()) = Some(s);
    changed(ctx, f).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_membership_file_keeps_every_statement_and_says_its_format() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.members");
        let s = FolderSecret::from_bytes([4; 32]);
        let mut m = Membership::new(*s.public_key());
        let me = [7; 32];
        let later = Statement::by_owner(&s, Body::Unknown { kind: 200, data: vec![1, 2, 3] });
        m.add([Statement::by_owner(&s, Body::Grant { device: me, role: Role::Owner, serial: 1, at_s: 1, invite: None }), later.clone()]);
        save(&p, &m).unwrap();
        let bytes = std::fs::read(&p).unwrap();
        assert_eq!(&bytes[..5], b"SWMB\x01");
        let back = load(&p, *s.public_key()).unwrap();
        assert!(back.statements().any(|st| *st == later), "a kind this version does not know survives");
        assert_eq!(back.role(&me), Some(Role::Owner));
        std::fs::write(&p, [&b"SWMB\x02"[..], &bytes[5..]].concat()).unwrap();
        assert!(load(&p, *s.public_key()).unwrap_err().to_string().contains("newer Seedwell"));
        std::fs::write(&p, b"SWM2").unwrap();
        assert!(load(&p, *s.public_key()).unwrap_err().to_string().contains("test build"));
    }

    /// A folder whose owner is `owner` and admin `host`, with devices the host admitted at `admitted` (role, time).
    fn admitted_by_host(admitted: &[(Role, u64)]) -> (FolderSecret, Membership, Vec<seedwell_sync_proto::device::DeviceKey>) {
        use seedwell_sync_proto::device::DeviceKey;
        use seedwell_sync_proto::members::{Signer, new_invite};
        let s = FolderSecret::from_bytes([4; 32]);
        let fid = seedwell_sync_proto::ids::FolderId::of_public_key(s.public_key());
        let (owner, host) = (DeviceKey::from_seed(&[1; 32]), DeviceKey::from_seed(&[2; 32]));
        let mut m = Membership::new(*s.public_key());
        let by_owner = |device: &DeviceKey, role, serial| Statement::by_owner(&s, Body::Grant { device: *device.public_key(), role, serial, at_s: now_s(), invite: None });
        assert!(m.add([by_owner(&owner, Role::Owner, 1), by_owner(&host, Role::Admin, 2)]));
        let mut devices = Vec::new();
        for (n, (role, at)) in admitted.iter().enumerate() {
            let d = DeviceKey::from_seed(&[10 + n as u8; 32]);
            let sign = |b: &[u8]| host.sign(b);
            let i = new_invite(*s.public_key(), [n as u8; 16], [n as u8; 32], *role, 1, at + 3600, *at, Signer::Device(*host.public_key()), &sign);
            let grant = Body::Grant { device: *d.public_key(), role: *role, serial: 0, at_s: *at, invite: Some(i) };
            assert!(m.add([Statement::by_device(&host, &fid, grant)]));
            devices.push(d);
        }
        (s, m, devices)
    }

    fn member(m: &Membership, d: &seedwell_sync_proto::device::DeviceKey) -> seedwell_sync_proto::members::Member {
        *m.members().find(|(pk, _)| *pk == d.public_key()).unwrap().1
    }

    /// The owner signed an admin's admission again dated by its own clock: a device the host (an admin) admitted Read
    /// only under *Read only* (dated a second after it came on) and the owner confirmed in the second it came on counted
    /// as Read only from before, so turning it off left it Read only for good (a whole-suite run of
    /// `with_the_owner_away_an_admin_turning_read_only_on_holds_the_others_back_and_the_owner_lowers_the_right_ones`
    /// timed out on "S and N are admins"). Fails when confirming changes a member's time, or its role or invitation.
    #[test]
    fn an_owner_confirming_an_admins_admission_keeps_its_time() {
        // Admitted by the host: one ahead of the owner's clock (under Read only, the second after it came on), one
        // an hour before.
        let now = now_s();
        let admitted = [(Role::ReadOnly, now + 1), (Role::ReadWrite, now - 3600)];
        let (s, mut m, devices) = admitted_by_host(&admitted);
        let before: Vec<_> = devices.iter().map(|d| member(&m, d)).collect();
        assert!(before.iter().all(|mm| mm.by_admin));

        let mut serials = Serials(m.next_serial());
        let confirmed: Vec<Statement> = confirmations(&m, &mut serials).into_iter().map(|b| Statement::by_owner(&s, b)).collect();
        assert_eq!(confirmed.len(), 2);
        assert!(m.add(confirmed));
        for ((d, (role, at)), was) in devices.iter().zip(admitted).zip(before) {
            let after = member(&m, d);
            assert!(!after.by_admin, "confirmed by the owner");
            assert_eq!((after.role, after.invite, after.since_s), (role, was.invite, at), "confirming changed what the member is, or since when");
        }
        assert!(confirmations(&m, &mut Serials(0)).is_empty(), "once");
    }

    /// The owner's statements took their serial and were decided on one look at the membership, and added on another:
    /// a confirmation of a device an admin admitted Read only, decided just before the user made that device an admin
    /// and added just after, took the same serial (the signature bytes then decided) or a later one, and reset it to
    /// Read only for good. Forced here: the confirmation is held between its decision and its add while the user's
    /// choice is signed. Fails when two owner statements share a serial, or the device does not end up an admin.
    #[test]
    fn a_confirmation_and_a_new_role_at_once_leave_the_new_role_with_unique_serials() {
        use std::sync::mpsc::channel;
        use seedwell_sync_proto::ids::FolderId;
        use seedwell_sync_proto::keys::FolderKey;
        use seedwell_sync_proto::members::Signer;
        let came_on = now_s() - 10;
        let (s, m, devices) = admitted_by_host(&[(Role::ReadOnly, came_on + 1)]);
        let n = *devices[0].public_key();
        let dir = tempfile::tempdir().unwrap();
        let id = FolderId::of_public_key(s.public_key());
        let f = Arc::new(Space::new(id, SpaceKind::Folder, FolderKey::Member(*s.public_key()), Some(s), m, dir.path().join("f.members"), None, Default::default(), "Films".into()));

        // The confirmation decides, then waits.
        let (decided_tx, decided_rx) = channel();
        let (go_tx, go_rx) = channel::<()>();
        test_while_deciding(&id, Some(Box::new(move || {
            decided_tx.send(()).unwrap();
            let _ = go_rx.recv_timeout(std::time::Duration::from_secs(10));
        })));
        let confirm = {
            let f = f.clone();
            std::thread::spawn(move || add_by_owner(&f, confirmations))
        };
        decided_rx.recv_timeout(std::time::Duration::from_secs(10)).expect("the confirmation decided");
        // The user makes the device an admin meanwhile.
        let back = {
            let f = f.clone();
            std::thread::spawn(move || add_by_owner(&f, |_, serials| vec![Body::Grant { device: n, role: Role::Admin, serial: serials.next(), at_s: now_s(), invite: None }]))
        };
        std::thread::sleep(std::time::Duration::from_millis(300));
        go_tx.send(()).unwrap();
        assert_eq!(confirm.join().unwrap(), Some(true));
        back.join().unwrap();

        let m = f.membership.read().unwrap();
        assert_eq!(m.role(&n), Some(Role::Admin), "a confirmation decided earlier reset the device just made an admin");
        let serials: Vec<u64> = m
            .statements()
            .filter(|st| st.signer == Signer::Folder)
            .filter_map(|st| match st.body {
                Body::Grant { serial, .. } | Body::Remove { serial, .. } => Some(serial),
                _ => None,
            })
            .collect();
        let unique: std::collections::BTreeSet<u64> = serials.iter().copied().collect();
        assert_eq!(unique.len(), serials.len(), "two owner statements share a serial: {serials:?}");
    }

    /// Two owner devices of one folder (the user's devices sharing its ownership) switch *Read only* at once, in any
    /// order, each on what it knows, and their statements reach each other late and in any order. Fails when, once they
    /// have each other's statements, they read it differently, or when more rounds still change anything (nothing is
    /// said again by itself: only the user's switch says anything).
    #[test]
    fn two_owner_devices_switching_read_only_at_once_settle_on_one_answer() {
        let s = FolderSecret::from_bytes([4; 32]);
        let id = seedwell_sync_proto::ids::FolderId::of_public_key(s.public_key());
        let dir = tempfile::tempdir().unwrap();
        let mut seed: u64 = 0x5eed;
        let mut rand = move |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        for run in 0..300 {
            let owners: Vec<Arc<Space>> = (0..2)
                .map(|i| {
                    let public = seedwell_sync_proto::keys::FolderKey::Member(*s.public_key());
                    let path = dir.path().join(format!("{run}-{i}.members"));
                    Arc::new(Space::new(id, SpaceKind::Folder, public, Some(s.clone()), Membership::new(*s.public_key()), path, None, Default::default(), "Films".into()))
                })
                .collect();
            let deliver = |from: usize, to: usize| {
                let sts: Vec<Statement> = owners[from].membership.read().unwrap().statements().cloned().collect();
                owners[to].membership.write().unwrap().add(sts)
            };
            let mut said = Vec::new();
            for _ in 0..12 {
                match rand(3) {
                    0 | 1 => {
                        let (who, on) = (rand(2) as usize, rand(2) == 0);
                        let did = add_by_owner(&owners[who], |m, serials| read_only_statement(m, serials, on)) == Some(true);
                        said.push(format!("{who} {on} {did}"));
                    }
                    _ => {
                        let from = rand(2) as usize;
                        deliver(from, 1 - from);
                        said.push(format!("{from}->"));
                    }
                }
            }
            deliver(0, 1);
            deliver(1, 0);
            let a = owners[0].membership.read().unwrap().read_only();
            assert_eq!(a, owners[1].membership.read().unwrap().read_only(), "run {run}: {said:?}");
            for _ in 0..3 {
                assert!(!deliver(0, 1) && !deliver(1, 0), "run {run}: another round changed something");
            }
        }
    }
}
