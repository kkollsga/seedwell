//! One session with another device, after TLS: Hello, the folder proofs (Join) and, when both speak channels, the
//! channel proofs (ChatJoin), then index updates, chunk requests and channel messages both ways until either side
//! closes.
//!
//! Privacy of the Join: the device that dialed proves first, for the folders it believes the other device
//! shares (found through that folder's discovery). The other side answers only for folders the dialer
//! proved, so a stranger who connects learns nothing about which folders this device has.

use std::collections::BTreeSet;
use std::io;
use std::sync::{Arc, Mutex};
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::io::ReadHalf;
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_rustls::TlsStream;
use seedwell_sync::folder::RemoteIndex;
use seedwell_sync_proto::ids::{DeviceId, FolderId, ShortId};
use seedwell_sync_proto::keys::Access;
use seedwell_sync_proto::model::FileKind;
use seedwell_sync_proto::msg::{
    Close, DirectJoin, Hello, Incompatible, Index, Join, JoinFolder, MAX_INDEX_ENTRIES, Members, Message, Request,
    Response, ResponseCode, agree,
};

use crate::framed::{Reader, Writer};
use crate::session::{BoxIo, Connected};
use crate::chat::{CheckedChat, check_chat_join, own_chat_join, start_chat_link};
use crate::shared::{Ctx, FolderShared, HubMsg, PeerHandle, Space, SpaceKind, lock};

type Rd = Reader<ReadHalf<TlsStream<BoxIo>>>;

/// How long the Hello and Join may take.
const SETUP_TIMEOUT: Duration = Duration::from_secs(20);
/// A quiet connection sends a Ping this often (and one with nothing at all for 3× this is dead).
const PING_EVERY: Duration = Duration::from_secs(90);
/// A frame that has not finished writing in this time ends the session: the peer pings (its reader is content) but
/// takes nothing, and every write would wait for it forever ([`write_loop`]).
const WRITE_STALL: Duration = Duration::from_secs(PING_EVERY.as_secs() * 3);
/// Bytes of file data being read for one peer's requests at a time.
pub(crate) const SERVE_BUDGET_KIB: usize = 32 * 1024;
/// About this much index per frame.
const INDEX_BATCH_BYTES: usize = 1 << 20;
/// Index frames received and waiting to be applied (beyond this the session stops reading).
const APPLY_QUEUE: usize = 8;

fn bad(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}

/// Runs a session to its end. `candidates` are the folders a dialer believes the peer shares. `on_up` runs once the
/// session is up (registered), not for one turned down in its setup.
pub async fn run(ctx: Arc<Ctx>, conn: Connected, candidates: Vec<FolderId>, on_up: impl FnOnce() + Send) -> io::Result<()> {
    let device = conn.device();
    if device == ctx.me {
        return Err(bad("connected to ourselves"));
    }
    let (est, remote, local, dialed, via) = (conn.est, conn.remote, conn.local, conn.dialed, conn.via);
    // LAN-only folders are shared only over a direct connection on the local network.
    let lan = via != crate::session::Via::Relay && crate::session::is_lan(remote.ip());
    let (rd, wr) = tokio::io::split(conn.stream);
    let mut reader = Reader::new(rd);
    let mut writer = Writer::new(wr);
    // Folders that open or close while this session is set up are checked again once it is up ([`reconcile`]). Read
    // before the folders to offer are, so one opened since is either offered or seen to have moved it.
    let at_gen = ctx.folder_gen.load(Ordering::SeqCst);
    // (What the caller asked for is what a refusal is noted against: all joining folders for an incoming session.)
    let asked = candidates.clone();
    let mut candidates = candidates;
    for f in ctx.registry.spaces() {
        if f.members.read().unwrap_or_else(|e| e.into_inner()).contains(&device) && !candidates.contains(&f.id) {
            candidates.push(f.id);
        }
    }

    // The other device's Hello, once it came: who it is, for what a failed setup notes.
    let met: std::sync::Mutex<Option<Hello>> = std::sync::Mutex::new(None);
    let setup = async {
        let name = lock(&ctx.device_name).clone();
        let (min_protocol, protocol) = ctx.protocol;
        let my_x25519 = seedwell_sync_proto::direct::public_of(&seedwell_sync_proto::direct::secret_of(&ctx.key));
        let mine = Hello { protocol, client: ctx.client.clone(), device_name: name, min_protocol, features: ctx.features, x25519: Some(my_x25519) };
        writer.send(&Message::Hello(mine.clone())).await?;
        let hello = match reader.next().await? {
            Some(Message::Hello(h)) => h,
            _ => return Err(bad("expected Hello")),
        };
        *lock(&met) = Some(hello.clone());
        // Both sides work this out from the two Hellos, so each can say why.
        let agreed = match agree(&mine, &hello) {
            Ok(a) => a,
            Err(e) => {
                let reason = version_reason(e, &hello.device_name, &hello.client);
                let _ = writer.send(&Message::Close(Close { reason: reason.clone() })).await;
                return Err(bad(format!("{VERSION_REFUSED}{reason}")));
            }
        };
        // Only cache the TLS-authenticated peer's X25519 key after protocol agreement, with a hard size bound.
        if let Some(xpk) = hello.x25519 {
            let mut cache = lock(&ctx.peer_x25519);
            if cache.len() >= 1024 && !cache.contains_key(&est.peer_pk)
                && let Some(evict) = cache.keys().next().copied()
            {
                cache.remove(&evict);
            }
            cache.insert(est.peer_pk, xpk);
        }
        let chat = agreed.features & seedwell_sync_proto::msg::FEATURE_CHAT != 0;
        // The user's own devices (0.1.13): a DevicesJoin follows the DirectJoin both ways.
        let devices = agreed.features & seedwell_sync_proto::msg::FEATURE_DEVICES != 0;
        // A conversation may stand for a session only when no other device relays it.
        let direct = agreed.features & seedwell_sync_proto::msg::FEATURE_DIRECT != 0;
        let conversation = direct && via != crate::session::Via::Relay && ctx.direct.has(&est.peer_pk);
        let user_name = lock(&ctx.user_name).clone();
        let mut sent: BTreeSet<FolderId> = BTreeSet::new();
        let mut checked;
        if dialed {
            let join = own_join(&ctx, &candidates, &est.exporter, &est.peer_pk, lan).await;
            sent.extend(join.folders.iter().map(|f| f.folder_id));
            writer.send(&Message::Join(join)).await?;
            if chat {
                let cj = own_chat_join(&ctx, &candidates, &est.exporter, &est.peer_pk);
                sent.extend(cj.channels.iter().map(|c| c.channel_id));
                writer.send(&Message::ChatJoin(cj)).await?;
            }
            if direct {
                writer.send(&Message::DirectJoin(DirectJoin { conversation, user_name: user_name.clone() })).await?;
            }
            if devices {
                let dj = crate::devices::own_devices_join(&ctx, &candidates, &est.peer_pk, &est.exporter, true);
                sent.extend(dj.groups.iter().map(|g| g.channel_id));
                writer.send(&Message::DevicesJoin(dj)).await?;
            }
            match reader.next().await? {
                Some(Message::Join(j)) => checked = check_join(&ctx, &j, &est, &sent, lan),
                Some(Message::Close(c)) => return Err(io::Error::new(io::ErrorKind::ConnectionAborted, c.reason)),
                _ => return Err(bad("expected Join")),
            }
            if chat {
                match reader.next().await? {
                    Some(Message::ChatJoin(j)) => checked.add_chat(check_chat_join(&ctx, &j, &est.peer_pk, &est.exporter, &sent)),
                    Some(Message::Close(c)) => return Err(io::Error::new(io::ErrorKind::ConnectionAborted, c.reason)),
                    _ => return Err(bad("expected ChatJoin")),
                }
            }
            if direct {
                match reader.next().await? {
                    Some(Message::DirectJoin(j)) => {
                        checked.conversation = conversation && j.conversation;
                        checked.user_name = j.user_name;
                    }
                    Some(Message::Close(c)) => return Err(io::Error::new(io::ErrorKind::ConnectionAborted, c.reason)),
                    _ => return Err(bad("expected DirectJoin")),
                }
            }
            if devices {
                match reader.next().await? {
                    Some(Message::DevicesJoin(j)) => checked.add_devices(crate::devices::check_devices_join(&ctx, &j, &est.peer_pk, &est.exporter, &sent, &hello.device_name)),
                    Some(Message::Close(c)) => return Err(io::Error::new(io::ErrorKind::ConnectionAborted, c.reason)),
                    _ => return Err(bad("expected DevicesJoin")),
                }
            }
            note_attempts(&ctx, device, &hello, &checked.refused);
        } else {
            let proved = match reader.next().await? {
                Some(Message::Join(j)) => check_join(&ctx, &j, &est, &BTreeSet::new(), lan),
                _ => return Err(bad("expected Join")),
            };
            checked = proved;
            if chat {
                match reader.next().await? {
                    Some(Message::ChatJoin(j)) => checked.add_chat(check_chat_join(&ctx, &j, &est.peer_pk, &est.exporter, &BTreeSet::new())),
                    _ => return Err(bad("expected ChatJoin")),
                }
            }
            if direct {
                match reader.next().await? {
                    // Ours is said only to a dialer that said it keeps the conversation too.
                    Some(Message::DirectJoin(j)) => {
                        checked.conversation = conversation && j.conversation;
                        checked.user_name = j.user_name;
                    }
                    _ => return Err(bad("expected DirectJoin")),
                }
            }
            if devices {
                match reader.next().await? {
                    Some(Message::DevicesJoin(j)) => checked.add_devices(crate::devices::check_devices_join(&ctx, &j, &est.peer_pk, &est.exporter, &BTreeSet::new(), &hello.device_name)),
                    _ => return Err(bad("expected DevicesJoin")),
                }
            }
            note_attempts(&ctx, device, &hello, &checked.refused);
            if checked.is_empty() {
                // Nothing to share: say why instead of answering (a refused invitation is shown there).
                let reason = close_reason(&checked);
                let _ = writer.send(&Message::Close(Close { reason: reason.clone() })).await;
                return Err(bad(reason));
            }
            let ids: Vec<FolderId> = checked.shared.iter().map(|(f, _, _)| *f).collect();
            let join = own_join(&ctx, &ids, &est.exporter, &est.peer_pk, lan).await;
            // (Tests: the answer is made, the session not up yet.)
            let wait = *lock(&ctx.setup_wait);
            if !wait.is_zero() {
                ctx.setups_waiting.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(wait).await;
                ctx.setups_waiting.fetch_sub(1, Ordering::SeqCst);
            }
            sent.extend(join.folders.iter().map(|f| f.folder_id));
            writer.send(&Message::Join(join)).await?;
            if chat {
                let ids: Vec<FolderId> = checked.channels.iter().map(|(c, _)| *c).collect();
                let cj = own_chat_join(&ctx, &ids, &est.exporter, &est.peer_pk);
                sent.extend(cj.channels.iter().map(|c| c.channel_id));
                writer.send(&Message::ChatJoin(cj)).await?;
            }
            if direct {
                writer.send(&Message::DirectJoin(DirectJoin { conversation: checked.conversation, user_name })).await?;
            }
            if devices {
                // Only for the group the dialer proved (one of ours, or one asking to pair with our link), and the
                // groups this device moved on from that it named.
                let ids: Vec<FolderId> = checked.devices.iter().map(|(g, _)| *g).chain(checked.pairing).chain(checked.helping.iter().copied()).collect();
                let dj = crate::devices::own_devices_join(&ctx, &ids, &est.peer_pk, &est.exporter, false);
                sent.extend(dj.groups.iter().map(|g| g.channel_id));
                writer.send(&Message::DevicesJoin(dj)).await?;
            }
        }
        Ok::<_, io::Error>((hello, agreed, checked, sent))
    };
    let setup = tokio::time::timeout(SETUP_TIMEOUT, setup).await.unwrap_or_else(|_| Err(bad("setup timed out")));
    let setup = setup.inspect_err(|e| note_refusal(&ctx, &asked, device, lock(&met).as_ref(), remote, e));
    let (hello, agreed, checked, sent) = setup?;
    // A device this one syncs with: the app's updater hears what it runs (SPEC 12A).
    tell_client(&ctx, &hello);
    // The two Seedwells talk: a version problem with this device is over, and so is not reaching it.
    for f in ctx.registry.spaces() {
        let mut n = lock(&f.notes);
        n.incompatible.remove(&device);
        n.unreachable.remove(&device);
    }
    note_unadmitted(&ctx, &hello, &sent, &checked, agreed.features & seedwell_sync_proto::msg::FEATURE_CHAT != 0, &asked);
    for id in &checked.changed {
        if let Some(f) = ctx.registry.space(id) {
            // Wrap room keys synchronously before `start_chat_link` sends the first `Members` frame so newly
            // admitted members receive their Grant and RoomKey atomically with zero extra round-trips.
            let (_, unlocked) = crate::roles::sync_room_keys(&ctx, &f);
            if !unlocked.is_empty()
                && let Some(ch) = ctx.registry.channel(&f.id)
            {
                crate::chat::announce_unlocked(&ctx, &ch, &unlocked).await;
            }
            let ctx = ctx.clone();
            tokio::spawn(async move { crate::roles::changed(&ctx, &f).await });
        }
    }
    if checked.is_empty() {
        // A refused invitation is told to the joining device, which shows why.
        let reason = close_reason(&checked);
        let _ = writer.send(&Message::Close(Close { reason: reason.clone() })).await;
        return Err(bad(reason));
    }
    let shared = checked.shared;
    let channels = checked.channels;
    let group = checked.devices;

    let (peer, crx, drx) = PeerHandle::new(est.peer_pk, hello.device_name, hello.client, agreed, remote, local, est.exporter, dialed, via);
    // (Tests: a peer that reads nothing, the outgoing queue full from the start.)
    if *ctx.writes_held.borrow() && ctx.writes_filled.load(Ordering::SeqCst) {
        while peer.control.try_send(Message::Ping) {}
    }
    *lock(&peer.user_name) = checked.user_name;
    let old = ctx.plays_0_1_11();
    // What the two Joins covered: a folder is linked only if it is in both.
    lock(&peer.joined).extend(sent.iter().copied());
    lock(&peer.got).extend(checked.named.iter().copied());
    if !old {
        lock(&peer.stale).extend(checked.closed);
    }
    if !ctx.registry.add_peer(&ctx.me, peer.clone()) {
        let reason = if ctx.registry.is_stopped() { "the device is stopping" } else { "already connected" };
        let _ = writer.send(&Message::Close(Close { reason: reason.into() })).await;
        return Ok(());
    }
    // Its folders link and its index comes next: a fetch waits for that. Settling before the dial stops counting as
    // connecting, so a fetch never sees a moment with neither (and gives up as no device that has it is connected).
    ctx.settle();
    on_up();
    let pause = *lock(&ctx.session_up_pause);
    if !pause.is_zero() {
        ctx.sessions_paused.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(pause).await;
        ctx.sessions_paused.fetch_sub(1, Ordering::SeqCst);
    }
    crate::inbound::session_up(&ctx, &peer);
    let _ = ctx.hub.send(HubMsg::PeerUp(device));
    ctx.sessions.fetch_add(1, Ordering::SeqCst);

    let stall = WRITE_STALL;
    let pause = *lock(&ctx.write_pause);
    let writer_task = tokio::spawn(write_loop(writer, crx, drx, peer.clone(), ctx.writes_held.subscribe(), stall, pause));
    let serve = Arc::new(Semaphore::new(ctx.serve_budget_kib.load(Ordering::SeqCst).max(1)));
    let mut links = Vec::new();
    for (folder, access, their) in shared {
        // Offered by the peer, but left out of our Join (it closed while that was made): stale, never linked.
        if !old && !sent.contains(&folder) {
            lock(&peer.stale).insert(folder);
            continue;
        }
        links.push(start_link(&ctx, &peer, folder, access, their));
    }
    // Every folder that opened or closed since setup began is as it should be, or the session starts anew.
    if !old && ctx.folder_gen.load(Ordering::SeqCst) != at_gen {
        reconcile(&ctx, &peer).await;
    }
    for (channel, access) in channels {
        links.push(start_chat_link(&ctx, &peer, channel, access));
    }
    if let Some((id, access)) = group {
        links.push(crate::devices::start_devices_link(&ctx, &peer, id, access));
    }
    // Private messages, over a direct session only: our key, and what we hold.
    links.push({
        let (ctx, peer) = (ctx.clone(), peer.clone());
        tokio::spawn(async move { crate::direct::start(&ctx, &peer).await })
    });
    offer_joining(&ctx, &peer, &sent).await;
    let result = read_loop(&ctx, &peer, &mut reader, &serve, &est, sent, &mut links).await;
    if let Err(e) = &result {
        note_refusal(&ctx, &asked, device, None, remote, e);
    }

    peer.close();
    ctx.registry.remove_peer(&peer);
    for l in links {
        l.abort();
    }
    writer_task.abort();
    let _ = ctx.hub.send(HubMsg::PeerDown(device));
    result
}

/// Offers the folders and channels this device is joining that the handshake left out (the session was opened for
/// another one, as when a link for a folder and its channel is used), as when one is opened while connected.
async fn offer_joining(ctx: &Ctx, peer: &PeerHandle, sent: &BTreeSet<FolderId>) {
    for f in ctx.registry.spaces() {
        if sent.contains(&f.id) || lock(&peer.joined).contains(&f.id) || !f.joining(ctx.key.public_key()) {
            continue;
        }
        match f.kind {
            SpaceKind::Folder => {
                let join = own_join(ctx, &[f.id], &peer.exporter, &peer.device_pk, peer.lan).await;
                if !join.folders.is_empty() {
                    lock(&peer.joined).insert(f.id);
                    lock(&peer.offered).insert(f.id);
                    peer.control.send_now(Message::Join(join));
                }
            }
            SpaceKind::Channel if peer.chat() => {
                let join = own_chat_join(ctx, &[f.id], &peer.exporter, &peer.device_pk);
                if !join.channels.is_empty() {
                    peer.control.send_now(Message::ChatJoin(join));
                }
            }
            SpaceKind::Devices if peer.has(seedwell_sync_proto::msg::FEATURE_DEVICES) && peer.access(&f.id).is_none() => {
                let join = crate::devices::own_devices_join(ctx, &[f.id], &peer.device_pk, &peer.exporter, false);
                if !join.groups.is_empty() {
                    peer.control.send_now(Message::DevicesJoin(join));
                }
            }
            SpaceKind::Channel | SpaceKind::Devices => {}
        }
    }
}

/// The start of a Close reason that tells a joining device its invitation was refused.
const LINK_REFUSED: &str = "link: ";
/// The Close reason of a session with nothing in common (a joining device met a device that does not admit it).
const NOTHING_IN_COMMON: &str = "no folders in common";
/// The start of the error of a session refused because the two Seedwells cannot talk.
const VERSION_REFUSED: &str = "version: ";

/// Why two devices whose protocol versions do not overlap cannot sync, for the person at this one: by the other's
/// name and version (`client`, `Seedwell 0.1.9`) when it gave them.
fn version_reason(e: Incompatible, peer_name: &str, client: &str) -> String {
    let who = if peer_name.is_empty() { "The other device" } else { peer_name };
    let runs = |what: &str| if client.is_empty() { format!("{who} runs {what}") } else { format!("{who} runs {client}, {what}") };
    match e {
        Incompatible::PeerTooOld => format!("{} that cannot sync with this one: update it", runs("an older Seedwell")),
        Incompatible::PeerTooNew => format!(concat!("{} that this one cannot sync with: update this ", seedwell_platform::computer!()), runs("a newer Seedwell")),
    }
}

/// Why a session with nothing in common ends: an invitation's refusal, told to the joining device.
fn close_reason(c: &Checked) -> String {
    // (A channel's refusal has the same form.)
    c.refused.first().map_or_else(|| NOTHING_IN_COMMON.to_string(), |(_, r)| format!("{LINK_REFUSED}{r}"))
}

/// A session ended with an owner's or admin's refusal of our invitation, or because the two Seedwells cannot
/// talk: the joining folders show why, and a folder the device is a member of lists it with its issues. `hello`: the
/// other device's, when it came. A joining folder the session was dialed for notes any other end as its latest
/// problem (the device answered but admits nobody, or the setup broke off); an owner or admin notes a device that
/// could not talk to it as a refused attempt where links of its are out.
fn note_refusal(ctx: &Ctx, candidates: &[FolderId], device: DeviceId, hello: Option<&Hello>, remote: std::net::SocketAddr, e: &io::Error) {
    let text = e.to_string();
    let me = ctx.key.public_key();
    if let Some(reason) = text.strip_prefix(VERSION_REFUSED) {
        // A device met or a member anywhere here came for that (a member of another folder): no join attempt.
        let known = ctx.registry.spaces().iter().any(|f| {
            f.members.read().unwrap_or_else(|e| e.into_inner()).contains(&device)
                || f.membership.read().unwrap_or_else(|e| e.into_inner()).members().any(|(pk, _)| DeviceId::of_public_key(pk) == device)
        });
        // A member that runs another Seedwell (a newer one may be a release this device has not found yet): the app's
        // updater hears what it runs. A device unknown here is not heard: anyone may dial in and say anything.
        if known && let Some(h) = hello {
            tell_client(ctx, h);
        }
        // The folders and channels we dialed it for, and those it was seen in (it may have dialed us).
        for f in ctx.registry.spaces() {
            let seen = f.members.read().unwrap_or_else(|e| e.into_inner()).contains(&device);
            // A joining folder shows it as the reason it waits (below), not as an issue.
            if (seen || candidates.contains(&f.id)) && lock(&f.invite).is_none() {
                lock(&f.notes).incompatible.insert(device, reason.to_string());
            }
            // A device unknown here that could not even say what it wanted, where links of ours are out: likely
            // someone joining with one (its own side says the same).
            if candidates.is_empty() && !known && !lock(&f.links).is_empty() && f.role_of(me).is_some_and(seedwell_sync_proto::members::Role::admits) {
                f.note_attempt(attempt(device, hello, reason.to_string()));
            }
        }
    }
    // A version refusal only for the folders we dialed for (any device may connect to us).
    let version = text.strip_prefix(VERSION_REFUSED).filter(|_| !candidates.is_empty());
    let spaces: Vec<Arc<Space>> = if candidates.is_empty() {
        ctx.registry.spaces()
    } else {
        candidates.iter().filter_map(|id| ctx.registry.space(id)).collect()
    };
    let Some(reason) = text.strip_prefix(LINK_REFUSED).or(version) else {
        // Any other end, for the joining folders this session was dialed for.
        if candidates.is_empty() {
            return;
        }
        let who = hello.map(|h| h.device_name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| remote.to_string());
        for f in spaces.iter().filter(|f| f.joining(me)) {
            let why = if text == NOTHING_IN_COMMON {
                lock(&f.notes).join.reached = Some(who.clone());
                crate::joining::not_admitted(&who, crate::roles::noun(f))
            } else {
                format!("{who}: the connection ended while it was set up ({text})")
            };
            f.join_problem(why);
        }
        return;
    };
    for f in spaces.iter().filter(|f| lock(&f.invite).is_some()) {
        lock(&f.notes).refused = Some(reason.to_string());
    }
}

/// Tells the service's owner what `hello`'s device runs ([`crate::service::Options::peer_client`]).
fn tell_client(ctx: &Ctx, hello: &Hello) {
    if let Some(tell) = &ctx.peer_client {
        tell(&hello.client);
    }
}

/// A refused attempt by `device`, now.
fn attempt(device: DeviceId, hello: Option<&Hello>, reason: String) -> crate::shared::JoinAttempt {
    crate::shared::JoinAttempt {
        at_s: crate::roles::now_s(),
        device,
        name: hello.map(|h| h.device_name.clone()).unwrap_or_default(),
        client: hello.map(|h| h.client.clone()).unwrap_or_default(),
        reason,
    }
}

/// Notes each invitation this device refused in a peer's Join, in its folder or channel.
fn note_attempts(ctx: &Ctx, device: DeviceId, hello: &Hello, refused: &[(FolderId, String)]) {
    for (id, why) in refused {
        if let Some(f) = ctx.registry.space(id) {
            f.note_attempt(attempt(device, Some(hello), why.clone()));
        }
    }
}

/// The session is up, but not for every joining folder or channel it was meant for: the device answered without
/// admitting this one (it is no owner or admin), or it has no channels at all.
fn note_unadmitted(ctx: &Ctx, hello: &Hello, sent: &BTreeSet<FolderId>, checked: &Checked, chat: bool, asked: &[FolderId]) {
    let me = ctx.key.public_key();
    let name = if hello.device_name.is_empty() { "The other device" } else { hello.device_name.as_str() };
    for f in ctx.registry.spaces() {
        if !f.joining(me) {
            continue;
        }
        let admitted = checked.shared.iter().any(|(id, _, _)| *id == f.id) || checked.channels.iter().any(|(id, _)| *id == f.id) || checked.devices.is_some_and(|(id, _)| id == f.id);
        if f.kind == SpaceKind::Channel && !chat && asked.contains(&f.id) {
            f.join_problem(crate::joining::no_channels(name, &hello.client));
        } else if sent.contains(&f.id) && !admitted {
            lock(&f.notes).join.reached = Some(name.to_string());
            f.join_problem(crate::joining::not_admitted(name, crate::roles::noun(&f)));
        }
    }
}

/// Our Join for these folders (those we are a member of, or join with an invitation), with our proofs bound to
/// the session with this exporter value.
pub(crate) async fn own_join(ctx: &Ctx, folders: &[FolderId], exporter: &[u8; 32], peer_pk: &[u8; 32], lan: bool) -> Join {
    let peer = DeviceId::of_public_key(peer_pk);
    let mut out = Vec::new();
    for id in folders {
        let Some(f) = ctx.registry.folder(id) else { continue };
        if !f.allowed_with(lan) {
            continue;
        }
        let f2 = f.clone();
        // From the index's read-only view: a Join never waits for a scan or a pull that holds the core.
        let state = tokio::task::spawn_blocking(move || {
            let view = f2.index.view();
            let theirs = seedwell_sync::index::IndexStore::peer(&view, peer.short()).map(Option::unwrap_or_default);
            (f2.index_state().ok(), theirs.ok())
        })
        .await
        .ok();
        let Some((Some((my_index_id, _)), Some(theirs))) = state else { continue };
        let Some(proofs) = crate::roles::proofs(ctx, &f, exporter, peer_pk) else { continue };
        out.push(JoinFolder {
            folder_id: f.id,
            proofs,
            my_index_id,
            your_index_id: theirs.index_id,
            your_max_seq: theirs.max_seq,
        });
    }
    Join { folders: out }
}

/// What a peer's Join (and ChatJoin) proved.
struct Checked {
    /// (folder, its access, its Join entry).
    shared: Vec<(FolderId, Access, JoinFolder)>,
    /// (channel, its access).
    channels: Vec<(FolderId, Access)>,
    /// Invitations this device refused (for which folder or channel), and why.
    refused: Vec<(FolderId, String)>,
    /// Folders and channels whose membership changed (its grants were new to us, or we admitted it).
    changed: Vec<FolderId>,
    /// Both sides keep a private conversation with each other (and no device relays the session).
    conversation: bool,
    /// The peer's user's name, from its DirectJoin.
    user_name: String,
    /// Folders the peer offered that are not open here (paused, stopped, LAN-only, not here at all): stale on this
    /// session, so opening one starts the session anew (and it links then).
    closed: Vec<FolderId>,
    /// Every folder the peer's Join named (that this check looked at).
    named: Vec<FolderId>,
    /// The user's devices group and the peer's access, when it is one of this device's own.
    devices: Option<(FolderId, Access)>,
    /// It asks to pair with one of this device's links (the group): the session waits for the user here.
    pairing: Option<FolderId>,
    /// One of this device's own named groups this device moved on from: the answer says where they went.
    helping: Vec<FolderId>,
}

impl Checked {
    fn add_chat(&mut self, c: CheckedChat) {
        self.channels.extend(c.shared);
        self.refused.extend(c.refused);
        self.changed.extend(c.changed);
    }

    fn add_devices(&mut self, c: crate::devices::CheckedDevices) {
        self.devices = c.shared;
        self.pairing = c.pending;
        self.helping = c.helping;
        self.refused.extend(c.refused);
        if c.changed
            && let Some(id) = c.shared.map(|(id, _)| id).or(c.pending)
        {
            self.changed.push(id);
        }
    }

    /// Nothing in common.
    fn is_empty(&self) -> bool {
        self.shared.is_empty() && self.channels.is_empty() && !self.conversation && self.devices.is_none() && self.pairing.is_none() && self.helping.is_empty()
    }
}

/// What the peer proved, folder by folder ([`crate::roles::check`]); a device redeeming an invitation is admitted
/// when this device is an owner or admin. `answered_only` (non-empty for a dialer) limits the answer to folders
/// we asked about.
fn check_join(ctx: &Ctx, j: &Join, est: &crate::tls::Established, answered_only: &BTreeSet<FolderId>, lan: bool) -> Checked {
    let mut out = Checked {
        shared: Vec::new(),
        channels: Vec::new(),
        refused: Vec::new(),
        changed: Vec::new(),
        conversation: false,
        user_name: String::new(),
        closed: Vec::new(),
        named: Vec::new(),
        devices: None,
        pairing: None,
        helping: Vec::new(),
    };
    for jf in &j.folders {
        if !answered_only.is_empty() && !answered_only.contains(&jf.folder_id) {
            continue;
        }
        out.named.push(jf.folder_id);
        // Ours but not open here (paused, LAN-only, stopped, held back, failed to open): stale. One this device does
        // not have is nothing.
        let Some(f) = ctx.registry.folder(&jf.folder_id).filter(|f| f.allowed_with(lan)) else {
            if ctx.registry.folder(&jf.folder_id).is_some() || lock(&ctx.ours).contains(&jf.folder_id) {
                out.closed.push(jf.folder_id);
            }
            continue;
        };
        let mut changed = false;
        match crate::roles::check(ctx, &f, &est.peer_pk, &est.exporter, &jf.proofs, &mut changed) {
            crate::roles::Proved::Member(a) => out.shared.push((jf.folder_id, a, jf.clone())),
            crate::roles::Proved::Refused(why) => out.refused.push((jf.folder_id, why)),
            crate::roles::Proved::Nothing | crate::roles::Proved::Pending => {}
        }
        if changed {
            out.changed.push(jf.folder_id);
        }
    }
    out
}

/// Starts sending our index of `folder` to the peer: everything new since what it holds of it, then
/// every change as it happens.
pub(crate) fn start_link(
    ctx: &Arc<Ctx>,
    peer: &Arc<PeerHandle>,
    folder: FolderId,
    access: Access,
    their: JoinFolder,
) -> tokio::task::JoinHandle<()> {
    peer.folders.write().unwrap_or_else(|e| e.into_inner()).insert(folder, access);
    let (ctx2, peer2) = (ctx.clone(), peer.clone());
    let task = tokio::spawn(async move {
        let (ctx, peer) = (ctx2, peer2);
        let Some(f) = ctx.registry.folder(&folder) else { return };
        // An owner: the removals this device asked for and still waits for.
        crate::removals::send_waiting(&f.space, &peer).await;
        f.members.write().unwrap_or_else(|e| e.into_inner()).insert(peer.device);
        let _ = ctx.hub.send(HubMsg::MemberSeen { folder, device: peer.device });
        if let Err(e) = send_index(&f, &peer, their).await {
            let _ = peer.control.send(Message::Close(Close { reason: format!("index: {e}") })).await;
        }
    });
    // One sender per folder: one linked again replaces the one before.
    if let Some(old) = peer.links.lock().unwrap_or_else(|e| e.into_inner()).insert(folder, task.abort_handle()) {
        old.abort();
    }
    // Closed meanwhile (its check passed, then it was paused or stopped)? A closer sets its flag before it looks at
    // the sessions, and this link is in them now: either it saw this link, or this sees its flag. Stale either way.
    if !ctx.plays_0_1_11() && ctx.registry.folder(&folder).filter(|f| f.allowed_with(peer.lan)).is_none() {
        peer.close_folder(&folder);
    }
    task
}

async fn send_index(f: &Arc<FolderShared>, peer: &Arc<PeerHandle>, their: JoinFolder) -> io::Result<()> {
    // The membership first: the peer checks every entry against the writers it gives.
    let statements: Vec<_> = f.membership.read().unwrap_or_else(|e| e.into_inner()).statements().cloned().collect();
    if peer.control.send(Message::Members(Members { folder_id: f.id, statements })).await.is_err() {
        return Ok(());
    }
    let f2 = f.clone();
    let (index_id, _) = tokio::task::spawn_blocking(move || f2.index_state()).await.map_err(io::Error::other)??;

    // What the peer holds of our index decides between changes only and a full send.
    let (mut full, mut sent) = if their.your_index_id == index_id { (false, their.your_max_seq) } else { (true, 0) };
    let mut changes = f.local_seq.subscribe();
    let mut stopped = f.stopped.subscribe();
    loop {
        if *stopped.borrow() {
            return Ok(());
        }
        loop {
            let pause = *lock(&f.announce_pause);
            if !pause.is_zero() {
                tokio::time::sleep(pause).await;
            }
            while sent > 0 && f.announce_hold.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            // Before every batch: a delete made while this session announces waits for a save too.
            replace_hold(f).await;
            let f2 = f.clone();
            let batch = tokio::task::spawn_blocking(move || f2.announce_since(sent, MAX_INDEX_ENTRIES))
                .await
                .map_err(io::Error::other)??;
            let last_batch = batch.len() < MAX_INDEX_ENTRIES;
            for part in split_by_size(batch) {
                let next = part.last().map_or(sent, |e| e.sequence);
                let msg = Message::Index(Index { folder_id: f.id, index_id, full, entries: part, done: false });
                if peer.control.send(msg).await.is_err() {
                    return Ok(());
                }
                sent = next;
            }
            if last_batch {
                if full {
                    // An empty final batch marks the end of the full send.
                    let end = Message::Index(Index { folder_id: f.id, index_id, full: true, entries: vec![], done: true });
                    if peer.control.send(end).await.is_err() {
                        return Ok(());
                    }
                    full = false;
                }
                break;
            }
        }
        // Wait for our next local change (or the end of the session).
        let mut closed = peer.closed.subscribe();
        tokio::select! {
            r = changes.changed() => if r.is_err() { return Ok(()) },
            _ = closed.wait_for(|c| *c) => return Ok(()),
            // The folder is stopping here: let go of it (the peer stays connected for the others).
            _ = stopped.wait_for(|s| *s) => return Ok(()),
        }
    }
}

/// Waits, before announcing, while a delete the host made a moment ago may still turn out to be a save by replace (SPEC
/// §7G.11): a new file at its path then replaces the delete in the index, and the peer is sent one edit instead of a
/// delete and a new file. Asked before every batch, and at most one window each time, so a run of deletes never holds
/// the folder's announcements up for longer than that; nothing waits in a folder without such deletes. While the new
/// file is still being written (a big file read in and hashed for longer than the window: `Hold::writing`) it waits on
/// past the window until that write ends, and never longer than `WRITE_HOLD_MAX` each time.
async fn replace_hold(f: &FolderShared) {
    let start = std::time::Instant::now();
    let (end, firm_end) = (start + f.replacing.window(), start + f.replacing.write_max());
    while let Some(hold) = f.replacing.hold() {
        let now = std::time::Instant::now();
        let until = if hold.writing { firm_end } else { end };
        if now >= until || *f.stopped.borrow() {
            return;
        }
        tokio::time::sleep(hold.left.min(until - now).min(std::time::Duration::from_millis(50))).await;
    }
}

/// Splits a batch into frames of about [`INDEX_BATCH_BYTES`] (a big file's chunk list alone can be
/// megabytes).
fn split_by_size(entries: Vec<seedwell_sync_proto::model::IndexEntry>) -> Vec<Vec<seedwell_sync_proto::model::IndexEntry>> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut bytes = 0;
    for e in entries {
        let size = 200 + e.file.info.path.len() + e.file.info.chunks.len() * 36;
        if !cur.is_empty() && bytes + size > INDEX_BATCH_BYTES {
            out.push(std::mem::take(&mut cur));
            bytes = 0;
        }
        bytes += size;
        cur.push(e);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Writes the session's frames, control first, and a Ping when it is quiet. A frame that has not finished writing in
/// `stall` ends the session: the reader's quiet time does not see a peer that pings but takes nothing.
async fn write_loop<W: tokio::io::AsyncWrite + Unpin>(
    mut w: Writer<W>,
    mut control: mpsc::UnboundedReceiver<crate::shared::Queued>,
    mut data: mpsc::Receiver<Message>,
    peer: Arc<PeerHandle>,
    mut held: tokio::sync::watch::Receiver<bool>,
    stall: Duration,
    pause: Duration,
) {
    // (Tests: nothing is written while held.)
    let _ = held.wait_for(|h| !h).await;
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.tick().await;
    loop {
        // (A control frame's room, or its count, is freed once it is written.)
        let next = tokio::select! {
            biased;
            q = control.recv() => q.map(|q| (q.msg, Some((q.room, q.now, q.held)))),
            m = data.recv() => m.map(|m| (m, None)),
            _ = ping.tick() => Some((Message::Ping, None)),
        };
        let Some((msg, _taken)) = next else { break };
        let close = matches!(msg, Message::Close(_));
        let size = match &msg {
            Message::Response(r) => r.data.len() as u64,
            _ => 0,
        };
        // (Tests: a slow link.)
        if !pause.is_zero() {
            tokio::time::sleep(pause).await;
        }
        match tokio::time::timeout(stall, w.send(&msg)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => break,
            Err(_) => {
                eprintln!("seedwell sync: the session with {} ({}) ends: a message to it has not gone out in {:?}", peer.name, peer.device, stall);
                break;
            }
        }
        peer.tx_bytes.fetch_add(size, Ordering::Relaxed);
        if close {
            break;
        }
    }
    let _ = tokio::time::timeout(stall, w.shutdown()).await;
    peer.close();
}

async fn read_loop(
    ctx: &Arc<Ctx>,
    peer: &Arc<PeerHandle>,
    reader: &mut Rd,
    serve: &Arc<Semaphore>,
    est: &crate::tls::Established,
    mut sent: BTreeSet<FolderId>,
    links: &mut Vec<tokio::task::JoinHandle<()>>,
) -> io::Result<()> {
    // The session's serving budget, all of it free now: no answer asks for more.
    let budget = serve.available_permits();
    // The requests that may wait for it at once ([`serve_request`]).
    let waiting = Arc::new(Semaphore::new(SERVES_WAITING_MAX));
    let mut closed = peer.closed.subscribe();
    let (apply, queue) = mpsc::channel(APPLY_QUEUE);
    let (failed_tx, mut failed) = oneshot::channel();
    tokio::spawn(apply_loop(ctx.clone(), peer.clone(), queue, failed_tx));
    let applier_gone = || io::Error::other("the index applier stopped");
    loop {
        let next = tokio::select! {
            m = tokio::time::timeout(PING_EVERY * 3, reader.next()) => m,
            _ = closed.wait_for(|c| *c) => return Ok(()),
            e = &mut failed => return Err(e.unwrap_or_else(|_| applier_gone())),
        };
        let msg = match next {
            Err(_) => return Err(io::Error::new(io::ErrorKind::TimedOut, "the peer went quiet")),
            Ok(m) => m?,
        };
        let Some(msg) = msg else { return Ok(()) };
        match msg {
            Message::Members(m) => {
                let Some(f) = shared_space(ctx, peer, &m.folder_id) else { continue };
                to_apply(&apply, peer, Apply::Members(f, m.statements)).await.map_err(|_| applier_gone())?;
            }
            Message::OwnerKey(k) => {
                // In order with the membership that makes this device an owner.
                let Some(f) = shared_space(ctx, peer, &k.folder_id) else { continue };
                to_apply(&apply, peer, Apply::OwnerKey(f, peer.device_pk, k.secret)).await.map_err(|_| applier_gone())?;
            }
            Message::ChatMessages(m) if peer.chat() => {
                // In order with the membership that says who may post.
                let Some(c) = shared_channel(ctx, peer, &m.channel_id) else { continue };
                to_apply(&apply, peer, Apply::Chat(c, m.messages)).await.map_err(|_| applier_gone())?;
            }
            Message::ChatHave(h) if peer.chat() => {
                let Some(c) = shared_channel(ctx, peer, &h.channel_id) else { continue };
                let (ctx2, peer2) = (ctx.clone(), peer.clone());
                tokio::spawn(async move { crate::chat::on_have(&ctx2, &peer2, c, h).await });
            }
            Message::DirectKeys(k) if peer.chat() => crate::direct::on_keys(ctx, peer, k.records).await,
            Message::DirectJoin(j) => crate::direct::on_join(ctx, peer, j),
            Message::DirectHave(h) if peer.chat() => {
                let (ctx2, peer2) = (ctx.clone(), peer.clone());
                tokio::spawn(async move { crate::direct::on_have(&ctx2, &peer2, h).await });
            }
            Message::DirectMessages(m) if peer.chat() => {
                // In order with the membership that says who shares a channel.
                to_apply(&apply, peer, Apply::Direct(m.messages)).await.map_err(|_| applier_gone())?;
            }
            Message::ChatJoin(j) if peer.chat() => {
                // A channel joined while connected.
                let checked = check_chat_join(ctx, &j, &est.peer_pk, &est.exporter, &BTreeSet::new());
                for id in &checked.changed {
                    if let Some(f) = ctx.registry.space(id) {
                        crate::roles::changed(ctx, &f).await;
                    }
                }
                for (channel, access) in checked.shared {
                    if peer.access(&channel).is_some() {
                        continue;
                    }
                    if !sent.contains(&channel) {
                        let cj = own_chat_join(ctx, &[channel], &est.exporter, &est.peer_pk);
                        sent.extend(cj.channels.iter().map(|c| c.channel_id));
                        peer.control.send_now(Message::ChatJoin(cj));
                    }
                    links.push(start_chat_link(ctx, peer, channel, access));
                }
            }
            Message::DevicesJoin(j) if peer.has(seedwell_sync_proto::msg::FEATURE_DEVICES) => {
                // The devices group, made or joined (or a pairing confirmed) while connected.
                let c = crate::devices::check_devices_join(ctx, &j, &est.peer_pk, &est.exporter, &BTreeSet::new(), &peer.name);
                if c.changed
                    && let Some(g) = ctx.registry.devices()
                {
                    crate::roles::changed(ctx, &g).await;
                }
                // A group linked anew is answered also when it went out before on this session (the peer moved to it since).
                let fresh = c.shared.iter().map(|(g, _)| *g).filter(|g| peer.access(g).is_none());
                let answer: Vec<FolderId> = c.pending.into_iter().chain(c.helping.iter().copied()).filter(|g| !sent.contains(g)).chain(fresh).collect();
                if !answer.is_empty() {
                    let dj = crate::devices::own_devices_join(ctx, &answer, &est.peer_pk, &est.exporter, false);
                    sent.extend(dj.groups.iter().map(|g| g.channel_id));
                    peer.control.send_now(Message::DevicesJoin(dj));
                }
                if let Some((id, access)) = c.shared
                    && peer.access(&id).is_none()
                {
                    links.push(crate::devices::start_devices_link(ctx, peer, id, access));
                }
            }
            Message::Index(idx) => {
                // (Nothing of a folder stale on this session: it is sent again on the next one.)
                let Some(f) = shared_folder(ctx, peer, &idx.folder_id) else { continue };
                let ri = RemoteIndex { index_id: idx.index_id, full: idx.full, done: idx.done, entries: idx.entries };
                to_apply(&apply, peer, Apply::Index(f, ri)).await.map_err(|_| applier_gone())?;
            }
            Message::Request(req) => {
                let Some(f) = shared_folder(ctx, peer, &req.folder_id) else {
                    answer_aside(peer.clone(), Message::Response(Response { id: req.id, code: ResponseCode::Invalid, data: vec![] }));
                    continue;
                };
                let kib = (req.len as usize).div_ceil(1024).clamp(1, budget) as u32;
                let busy = Message::Response(Response { id: req.id, code: ResponseCode::Busy, data: vec![] });
                let (peer2, ctx2) = (peer.clone(), ctx.clone());
                serve_request(ctx, serve, &waiting, kib, f, peer.clone(), busy, move |f, permit| async move {
                    let id = req.id;
                    let f2 = f.clone();
                    let wait = *lock(&ctx2.serve_wait);
                    if !wait.is_zero() {
                        tokio::time::sleep(wait).await;
                    }
                    while lock(&ctx2.serve_hold).as_deref().is_some_and(|h| req.path.starts_with(h)) {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                    let resp = tokio::task::spawn_blocking(move || serve_chunk(&f2, &req))
                        .await
                        .unwrap_or(Response { id, code: ResponseCode::Generic, data: vec![] });
                    let n = resp.data.len() as u64;
                    if ctx2.limited(peer2.lan) {
                        ctx2.limits.up.take(n).await;
                    }
                    f.served.add(n);
                    let _ = peer2.data.send(Message::Response(resp)).await;
                    drop(permit);
                });
            }
            Message::Response(r) => {
                peer.rx_bytes.fetch_add(r.data.len() as u64, Ordering::Relaxed);
                peer.answer(r);
            }
            Message::StreamRequest(req) => {
                // A piece of an unhashed file of ours (SPEC §7G.11): read and hashed on a blocking thread, within the
                // serving budget and the upload limit, as a chunk is.
                let Some(f) = shared_folder(ctx, peer, &req.folder_id) else {
                    let refused = seedwell_sync_proto::msg::StreamData { id: req.id, code: ResponseCode::Invalid, data: vec![], chunks: vec![], sig: None };
                    answer_aside(peer.clone(), Message::StreamData(refused));
                    continue;
                };
                let kib = (req.len as usize).div_ceil(1024).clamp(1, budget) as u32;
                let busy = Message::StreamData(seedwell_sync_proto::msg::StreamData { id: req.id, code: ResponseCode::Busy, data: vec![], chunks: vec![], sig: None });
                let (peer2, ctx2) = (peer.clone(), ctx.clone());
                serve_request(ctx, serve, &waiting, kib, f, peer.clone(), busy, move |f, permit| async move {
                    let id = req.id;
                    // (Tests: a slow first download. Here, where a stop cuts it short, not on the blocking thread.)
                    let wait = *lock(&ctx2.stream_wait);
                    if !wait.is_zero() {
                        tokio::time::sleep(wait).await;
                    }
                    let (f2, ctx3, from) = (f.clone(), ctx2.clone(), peer2.device.short());
                    let d = tokio::task::spawn_blocking(move || serve_stream(&f2, &ctx3, from, &req)).await.unwrap_or(seedwell_sync_proto::msg::StreamData {
                        id,
                        code: ResponseCode::Generic,
                        data: vec![],
                        chunks: vec![],
                        sig: None,
                    });
                    let n = d.data.len() as u64;
                    if ctx2.limited(peer2.lan) {
                        ctx2.limits.up.take(n).await;
                    }
                    f.served.add(n);
                    let _ = peer2.data.send(Message::StreamData(d)).await;
                    drop(permit);
                });
            }
            Message::StreamData(d) => peer.answer_stream(d),
            // (A build without the feature does not know the type: it skips it.)
            Message::HoldQuery(_) if ctx.silent_ondemand.load(Ordering::SeqCst) || ctx.features & seedwell_sync_proto::msg::FEATURE_HOLDS == 0 => {}
            Message::HoldQuery(q) => {
                // Answered from our index as it is now, through its read-only handle, so a pull that holds the folder's
                // core never makes the asker wait (a folder not shared with the peer, gone, paused or missing holds
                // nothing for it).
                let f = shared_folder(ctx, peer, &q.folder_id).filter(|f| {
                    let running = !matches!(
                        lock(&f.live).state,
                        crate::status::FolderState::Paused | crate::status::FolderState::Missing | crate::status::FolderState::Error
                    );
                    running && !f.paused.load(Ordering::Relaxed)
                });
                let (peer2, ctx2) = (peer.clone(), ctx.clone());
                let lie = ctx.yes_to_holds.load(Ordering::SeqCst);
                tokio::spawn(async move {
                    let n = q.files.len();
                    let asker = peer2.device.short();
                    let me = ctx2.me.short();
                    let writer = f.as_ref().is_some_and(|f| f.role_of(ctx2.key.public_key()).is_some_and(|r| r.access() == Access::Write));
                    let held = match f {
                        Some(f) => tokio::task::spawn_blocking(move || {
                            let (view, fs, ignore) = (f.index.view(), f.fs(), f.ignore.get());
                            let freeing = |p: &str| lock(&f.freeing).contains_key(p);
                            let holder = seedwell_sync::ondemand::Holder { store: &view, fs: &*fs, me, writer, on_demand: f.on_demand, freeing: &freeing, ignore: &ignore };
                            holder.answer(asker, &q.files)
                        })
                        .await
                        .unwrap_or_else(|_| vec![false; n]),
                        None => vec![false; n],
                    };
                    let held = if lie { vec![true; n] } else { held };
                    let _ = peer2.control.send(Message::HoldReply(seedwell_sync_proto::msg::HoldReply { id: q.id, held })).await;
                });
            }
            Message::HoldReply(r) => peer.answer_holds(r),
            Message::BlobWant(w) if peer.chat() && peer.has(seedwell_sync_proto::msg::FEATURE_BLOBS) => {
                // An attachment of a channel shared with the peer, or of the private conversation with it (only over a
                // direct session), answered on the data queue (bulk), within the upload limit.
                let room: Option<Arc<dyn crate::room::Room>> = match w.scope {
                    seedwell_sync_proto::msg::BlobScope::Channel(id) => shared_channel(ctx, peer, &id).map(|c| c as Arc<dyn crate::room::Room>),
                    seedwell_sync_proto::msg::BlobScope::Direct if crate::direct::direct_ok(peer) => crate::direct::room_of(ctx, &peer.device_pk),
                    seedwell_sync_proto::msg::BlobScope::Direct => None,
                };
                let (peer2, ctx2) = (peer.clone(), ctx.clone());
                tokio::spawn(async move {
                    let refused = seedwell_sync_proto::msg::BlobData { id: w.id, code: seedwell_sync_proto::msg::BlobCode::Refused, total: 0, data: Vec::new() };
                    let ctx3 = ctx2.clone();
                    let d = match room {
                        Some(room) => tokio::task::spawn_blocking(move || crate::blobs::serve(&ctx3, &*room, &w)).await.unwrap_or(refused),
                        None => refused,
                    };
                    let n = d.data.len() as u64;
                    if ctx2.limited(peer2.lan) {
                        ctx2.limits.up.take(n).await;
                    }
                    peer2.tx_bytes.fetch_add(n, Ordering::Relaxed);
                    let _ = peer2.data.send(Message::BlobData(d)).await;
                });
            }
            Message::BlobData(d) if peer.has(seedwell_sync_proto::msg::FEATURE_BLOBS) => peer.answer_blob(d),
            Message::RenameRequest(_) if ctx.silent_ondemand.load(Ordering::SeqCst) || ctx.features & seedwell_sync_proto::msg::FEATURE_RENAMES == 0 => {}
            Message::RenameRequest(q) => {
                // Made here as this device's own rename, only for a writer of a folder it shares with us that runs here,
                // and only if it can start within the request's time to live (counted from now); answered either way.
                let by = std::time::Instant::now() + Duration::from_millis(u64::from(q.ttl_ms).min(MAX_RENAME_TTL_MS));
                let f = shared_folder(ctx, peer, &q.folder_id).filter(|f| {
                    !matches!(
                        lock(&f.live).state,
                        crate::status::FolderState::Paused | crate::status::FolderState::Missing | crate::status::FolderState::Error
                    )
                });
                let writer = f.as_ref().is_some_and(|f| f.role_of(&peer.device_pk).is_some_and(|r| r.access() == Access::Write));
                let peer2 = peer.clone();
                tokio::spawn(async move {
                    use seedwell_sync_proto::msg::RenameOutcome;
                    let (outcome, reason) = match f {
                        Some(f) if writer => rename_for_peer(f, q.from, q.to, q.seen, by).await,
                        Some(_) => (RenameOutcome::Refused, "only a member that can write may rename".to_string()),
                        None => (RenameOutcome::Refused, "the folder is not running here".to_string()),
                    };
                    let mut reply = seedwell_sync_proto::msg::RenameReply { id: q.id, outcome, reason };
                    reply.reason.truncate(reply.reason.floor_char_boundary(seedwell_sync_proto::msg::MAX_RENAME_REASON));
                    let _ = peer2.control.send(Message::RenameReply(reply)).await;
                });
            }
            Message::RenameReply(r) => peer.answer_rename(r),
            // An admin asks this device, an owner, to remove a user (SPEC §7G.1 *Removing a device*).
            Message::RemoveRequest(q) => {
                if let Some(f) = shared_space(ctx, peer, &q.folder_id) {
                    let (ctx2, peer2) = (ctx.clone(), peer.clone());
                    tokio::spawn(async move { crate::removals::on_request(&ctx2, &peer2, f, q).await });
                }
            }
            Message::RemoveReply(r) => {
                if let Some(f) = shared_space(ctx, peer, &r.folder_id) {
                    crate::removals::on_reply(&f, peer, r);
                }
            }
            Message::ReachAsk(q) if peer.has(seedwell_sync_proto::msg::FEATURE_REACH) => crate::inbound::on_ask(ctx, peer, q),
            Message::ReachAnswer(a) if peer.has(seedwell_sync_proto::msg::FEATURE_REACH) => crate::inbound::on_answer(ctx, peer, a),
            Message::BlindHave(h) if peer.has(seedwell_sync_proto::msg::FEATURE_BLIND_STORE) => {
                let (ctx2, peer2) = (ctx.clone(), peer.clone());
                tokio::spawn(async move { crate::blind::on_have(&ctx2, &peer2, h).await });
            }
            Message::BlindWant(w) if peer.has(seedwell_sync_proto::msg::FEATURE_BLIND_STORE) => {
                let (ctx2, peer2) = (ctx.clone(), peer.clone());
                tokio::spawn(async move { crate::blind::on_want(&ctx2, &peer2, w).await });
            }
            Message::BlindObjects(o) if peer.has(seedwell_sync_proto::msg::FEATURE_BLIND_STORE) => {
                let (ctx2, peer2) = (ctx.clone(), peer.clone());
                tokio::spawn(async move { crate::blind::on_objects(&ctx2, &peer2, o).await });
            }
            Message::Join(j) => {
                // A folder added while connected (a refused invitation is not worth ending the session over).
                let at_gen = ctx.folder_gen.load(Ordering::SeqCst);
                let old = ctx.plays_0_1_11();
                let checked = check_join(ctx, &j, est, &BTreeSet::new(), peer.lan);
                lock(&peer.got).extend(checked.named.iter().copied());
                if !old {
                    lock(&peer.stale).extend(checked.closed.iter().copied());
                }
                for id in &checked.changed {
                    if let Some(f) = ctx.registry.space(id) {
                        crate::roles::changed(ctx, &f).await;
                    }
                }
                for (folder, access, their) in checked.shared {
                    if old {
                        // As 0.1.11: linked already, ignored; answered unless it named the folder itself before.
                        if peer.access(&folder).is_some() {
                            continue;
                        }
                        if !sent.contains(&folder) {
                            let join = own_join(ctx, &[folder], &est.exporter, &peer.device_pk, peer.lan).await;
                            sent.extend(join.folders.iter().map(|f| f.folder_id));
                            peer.control.send_now(Message::Join(join));
                        }
                        links.push(start_link(ctx, peer, folder, access, their));
                        continue;
                    }
                    // Stale on this session (it closed here: the session starts anew once it is open).
                    if peer.is_stale(&folder) {
                        continue;
                    }
                    // Linked already: the peer opened it again (moved it, added it again: an earlier build says so
                    // with a Join on the same session). What it dropped meanwhile it takes again only from a new
                    // session's Join: this one starts anew.
                    if peer.access(&folder).is_some() {
                        // (Unless it is the peer's reply to our answer.)
                        if lock(&peer.answered).remove(&folder) {
                            continue;
                        }
                        let reason = "the peer opened a folder again: starting the session anew".to_string();
                        peer.control.send_now(Message::Close(Close { reason }));
                        continue;
                    }
                    // Answered, and the answer noted (the peer's reply to it is no reopening). A new build answers
                    // every Join for a folder it has not linked, so an answer to our own offer is answered too, and
                    // its reply to that is noted the same way. An earlier build does not reply to the answer of an
                    // offer of ours: its Join for one we offered is that answer.
                    let earlier = !peer.has(seedwell_sync_proto::msg::FEATURE_HOLDS);
                    let ours_first = lock(&peer.offered).remove(&folder) && earlier;
                    if !ours_first {
                        let join = own_join(ctx, &[folder], &est.exporter, &peer.device_pk, peer.lan).await;
                        if join.folders.iter().any(|f| f.folder_id == folder) {
                            lock(&peer.joined).insert(folder);
                            lock(&peer.answered).insert(folder);
                            peer.control.send_now(Message::Join(join));
                        }
                    }
                    // Linked only if it went out in our Join on this session; else (it closed meanwhile) stale.
                    if lock(&peer.joined).contains(&folder) {
                        links.push(start_link(ctx, peer, folder, access, their));
                    } else {
                        lock(&peer.stale).insert(folder);
                    }
                }
                // A folder opened or closed while this Join was handled: the session's folders are checked again.
                if !old && ctx.folder_gen.load(Ordering::SeqCst) != at_gen {
                    reconcile(ctx, peer).await;
                }
            }
            Message::Addresses(a) => {
                crate::inbound::records(ctx, peer, &a.records);
                let _ = ctx.hub.send(HubMsg::Addresses(a.records));
            }
            Message::Close(c) => return Err(io::Error::new(io::ErrorKind::ConnectionAborted, c.reason)),
            Message::Hello(_) => return Err(bad("a second Hello")),
            // Channel messages over a session without the chat feature are not this version's to read.
            Message::Ping
            | Message::Progress(_)
            | Message::Unknown(_)
            | Message::ChatJoin(_)
            | Message::ChatHave(_)
            | Message::ChatMessages(_)
            | Message::DirectKeys(_)
            | Message::DirectHave(_)
            | Message::DirectMessages(_)
            | Message::DevicesJoin(_)
            | Message::BlobWant(_)
            | Message::BlobData(_)
            | Message::ReachAsk(_)
            | Message::ReachAnswer(_)
            | Message::BlindHave(_)
            | Message::BlindWant(_)
            | Message::BlindObjects(_) => {}
            Message::Rendezvous(_) | Message::Introduce(_) | Message::RelayOpen(_) | Message::RelayData(_) | Message::RelayClose(_) => {
                let _ = ctx.hub.send(HubMsg::Relay(peer.device, Box::new(msg)));
            }
        }
    }
}

/// Answers one of the peer's requests for folder `f` on a task of its own, given up when the folder stops (the
/// service quitting, the folder removed, moved or switched): what it waits for (the upload limit, a slow peer taking
/// the answer, a test's pause) never keeps the folder, and its index, open past its stop. Kept, a quit waited its
/// 10 s for the folder to close, and a service started again found the index still in use. Cut short, the peer is
/// answered `busy` at once (`busy`, the answer to its request): it asks another device or again later, and does not
/// wait for its request's time to run out (60 s) and count it failed. Never waited for: a slow peer holds nothing up.
fn spawn_serving(ctx: &Arc<Ctx>, f: &FolderShared, peer: Arc<PeerHandle>, busy: Message, serve: impl std::future::Future<Output = ()> + Send + 'static) {
    let mut stopped = f.stopped.subscribe();
    let ctx = ctx.clone();
    ctx.serves_running.fetch_add(1, Ordering::SeqCst);
    tokio::spawn(async move {
        let mut serve = Box::pin(serve);
        tokio::select! {
            () = &mut serve => {}
            _ = stopped.wait_for(|s| *s) => {
                answer_aside(peer, busy);
                // Counted while it still holds the folder: whoever sees the folder closed sees this too.
                ctx.serves_cut.fetch_add(1, Ordering::SeqCst);
            }
        }
        drop(serve);
        ctx.serves_running.fetch_sub(1, Ordering::SeqCst);
    });
}

/// The longest a short answer waits for room on the session's data channel ([`answer_aside`]).
const BUSY_SEND: Duration = Duration::from_secs(5);

/// Gives a request a short answer (`busy`: the folder stopped before or while it was served, or no room to wait for
/// the budget; `invalid`: not a folder shared here) off the caller's way: on a task of its own that holds only the
/// session, waiting at most [`BUSY_SEND`] for room on the data channel. The reader never waits for that room (the
/// writer may wait for a peer that waits the same way). A request is cut short most likely while its answer waited for
/// that room, and an answer dropped when the channel was full left the peer waiting for its request's time to run out
/// (60 s) and showing an issue. At most [`ASIDES_MAX`](crate::shared::ASIDES_MAX) of a session wait so: past them (a peer that floods requests it
/// may not make, its channel full) the answer is dropped.
fn answer_aside(peer: Arc<PeerHandle>, answer: Message) {
    let answer = match peer.data.try_send(answer) {
        Err(tokio::sync::mpsc::error::TrySendError::Full(a)) => a,
        _ => return,
    };
    let Ok(slot) = peer.asides.clone().try_acquire_owned() else { return };
    tokio::spawn(async move {
        let _ = tokio::time::timeout(BUSY_SEND, peer.data.send(answer)).await;
        drop(slot);
    });
}

/// The most requests of one session that wait for its serving budget at once ([`serve_request`]); one more is answered
/// busy (the peer asks again later, or another device).
const SERVES_WAITING_MAX: usize = 1024;

/// Serves a request of `kib` KiB about folder `f` off the reader: a task of its own waits for the serving budget
/// ([`serving_budget`], holding no folder), then serves it with `work` ([`spawn_serving`]). The reader never waits
/// for the budget: it is held by answers that wait for room on the data channel, whose writer waits for the peer to
/// read, and two devices that serve each other over a slow link, each reader waiting for its budget, never read again.
/// `waiting` bounds the requests waiting so (the peer decides how many it sends); past it, and when the folder stops
/// first, the request is answered `busy`. When the session ends first it is dropped: nothing is read for a peer gone.
#[allow(clippy::too_many_arguments)]
fn serve_request<Fut>(
    ctx: &Arc<Ctx>,
    serve: &Arc<Semaphore>,
    waiting: &Arc<Semaphore>,
    kib: u32,
    f: Arc<FolderShared>,
    peer: Arc<PeerHandle>,
    busy: Message,
    work: impl FnOnce(Arc<FolderShared>, tokio::sync::OwnedSemaphorePermit) -> Fut + Send + 'static,
) where
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let Ok(slot) = waiting.clone().try_acquire_owned() else {
        answer_aside(peer, busy);
        return;
    };
    let (ctx, serve) = (ctx.clone(), serve.clone());
    let mut closed = peer.closed.subscribe();
    tokio::spawn(async move {
        let got = tokio::select! {
            got = serving_budget(&ctx, &serve, kib, f) => got,
            _ = closed.wait_for(|c| *c) => return,
        };
        drop(slot);
        if peer.is_closed() {
            return;
        }
        match got {
            Ok(Some((f, permit))) => spawn_serving(&ctx, &f.clone(), peer, busy, work(f, permit)),
            _ => answer_aside(peer, busy),
        }
    });
}

/// The serving budget for an answer of `kib` KiB about folder `f`, waited for (another folder's answers may fill it
/// behind the upload limit) without holding the folder: a stop meanwhile is never kept waiting by this session. `None`
/// when the folder stopped (or is gone) before the budget was there: the request is answered busy.
async fn serving_budget(ctx: &Ctx, serve: &Arc<Semaphore>, kib: u32, f: Arc<FolderShared>) -> io::Result<Option<(Arc<FolderShared>, tokio::sync::OwnedSemaphorePermit)>> {
    /// Counted in [`Ctx::budget_waits`] while it waits (tests wait on it).
    struct Waiting<'a>(&'a std::sync::atomic::AtomicUsize);
    impl Drop for Waiting<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let mut stopped = f.stopped.subscribe();
    let weak = Arc::downgrade(&f);
    drop(f);
    ctx.budget_waits.fetch_add(1, Ordering::SeqCst);
    let _waiting = Waiting(&ctx.budget_waits);
    let permit = tokio::select! {
        p = serve.clone().acquire_many_owned(kib) => p.map_err(io::Error::other)?,
        _ = stopped.wait_for(|s| *s) => return Ok(None),
    };
    Ok(weak.upgrade().filter(|f| !*f.stopped.borrow()).map(|f| (f, permit)))
}

/// What the peer sent that changes a membership, a folder's core or a channel's messages.
enum Apply {
    Members(Arc<Space>, Vec<seedwell_sync_proto::members::Statement>),
    /// The folder (or channel) secret from an owner (its key), for this device as a new co-owner.
    OwnerKey(Arc<Space>, [u8; 32], [u8; 32]),
    Index(Arc<FolderShared>, RemoteIndex),
    Chat(Arc<crate::chat::ChannelShared>, Vec<seedwell_sync_proto::chat::ChatMessage>),
    Direct(Vec<seedwell_sync_proto::direct::DirectMessage>),
}

/// Hands a frame to the applier. When its queue is full the session stops reading until the applier takes one, and
/// the answers to our requests (behind this frame on the connection) cannot arrive meanwhile. The applier may be
/// waiting for a folder's core that a pull holds while it waits for those very answers: so they are given up for the
/// time being ([`PeerHandle::hold_reading`]), the pull ends its round and lets the core go, and asks again after.
async fn to_apply(apply: &mpsc::Sender<Apply>, peer: &PeerHandle, a: Apply) -> Result<(), ()> {
    let a = match apply.try_send(a) {
        Ok(()) => return Ok(()),
        Err(mpsc::error::TrySendError::Closed(_)) => return Err(()),
        Err(mpsc::error::TrySendError::Full(a)) => a,
    };
    peer.hold_reading(true);
    let sent = apply.send(a).await;
    peer.hold_reading(false);
    sent.map_err(|_| ())
}

/// Index frames of one folder applied under one hold of its core, at most (those waiting in the queue when the first
/// one's turn comes): about 0.1 s of the core for full frames. Between frames applied one by one a pull round took the
/// core each time (the applier's next frame comes after a hop to another thread), and a round that reads every need of
/// a big folder holds it for most of a second. Each frame is its own transaction, as before.
const APPLY_GROUP: usize = APPLY_QUEUE;

/// When the folder's pulls hear of a peer's index ([`apply_loop`]). Changes wake them at once. A full send (a device's
/// first sync with the peer, or the peer's index reset) comes in batches, and a full pull pass reads every need the
/// folder has: woken after every batch, the passes over a growing list cost the square of its length (100 000 files:
/// 100 passes, most of the 44 s the list took). So during a full send a pass is asked for when what arrived since the
/// last one at least equals what arrived before it (the first batch, then each time the list doubled: the passes cost
/// about twice one pass over the whole list), and at its end, always: pulling starts with the first batch and never
/// waits for the whole list, and nothing of the list is left unpulled. A full send cut off (the session ended) asks
/// for a pass over what it brought since the last one (on drop). A pass cut short for a batch
/// ([`crate::shared::IndexTurn::cut_short`]) is owed one: at once after a change, and in a full send after
/// [`OWED_AFTER`] more frames (or with its next pass, if that comes first): while a list streams in, a batch nearly
/// always waits, so a pass is nearly always cut, and one owed until the list next doubled would leave the pull
/// standing for half the list (the pass after a cut goes to its end: `IndexTurn::begin_full_pass`). The end's pass
/// runs at once; the others are paced by the runtime ([`crate::shared::PullKind::Index`]). It holds each folder only
/// weakly, and forgets one that stopped or went stale on the session: a folder moved, removed or switched in the middle
/// of a full send closes at once (its later frames are dropped, so its end never comes here).
struct ListWakes<F: Wake> {
    /// Per folder: the full send in progress.
    full: std::collections::HashMap<FolderId, Listing<F>>,
}

/// Frames of a full send after which a pass cut short is paid ([`ListWakes`]).
const OWED_AFTER: u32 = APPLY_GROUP as u32;

/// A full send in progress, for [`ListWakes`].
struct Listing<F> {
    folder: F,
    /// Entries stored of it.
    got: u64,
    /// Of them, when a pass was last asked for.
    woke: u64,
    /// A pass cut short is owed: frames applied since.
    owed: Option<u32>,
}

/// What [`ListWakes`] wakes: a folder's pulls.
trait Wake: Clone {
    fn wake(&self);
    /// The folder stopped (or is gone): nothing to wake any more.
    fn gone(&self) -> bool;
}

impl Wake for std::sync::Weak<FolderShared> {
    fn wake(&self) {
        if let Some(f) = self.upgrade() {
            f.remote_changed.index_changed();
        }
    }

    fn gone(&self) -> bool {
        self.upgrade().is_none_or(|f| *f.stopped.borrow())
    }
}

impl<F: Wake> Default for ListWakes<F> {
    fn default() -> Self {
        ListWakes { full: Default::default() }
    }
}

impl<F: Wake> ListWakes<F> {
    /// A frame of `folder` was applied (`full`, `done`: the frame's; `stored`: the entries it stored; `cut`: a pass was
    /// cut short for it). True when the folder's pulls are to be woken now.
    fn applied(&mut self, id: FolderId, folder: &F, full: bool, done: bool, stored: usize, cut: bool) -> bool {
        if !full || done {
            let owed = self.full.remove(&id).is_some_and(|l| l.owes());
            return stored > 0 || done || cut || owed;
        }
        let l = self.full.entry(id).or_insert_with(|| Listing { folder: folder.clone(), got: 0, woke: 0, owed: None });
        l.got += stored as u64;
        l.owed = match (l.owed, cut) {
            (Some(n), _) => Some(n + 1),
            (None, true) => Some(0),
            (None, false) => None,
        };
        if (l.got > 0 && l.got >= 2 * l.woke) || l.owed.is_some_and(|n| n >= OWED_AFTER) {
            l.woke = l.got;
            l.owed = None;
            return true;
        }
        false
    }

    /// Forgets the full sends of folders that stopped, or that `stale` says the session no longer shares.
    fn forget_stopped(&mut self, stale: impl Fn(&FolderId) -> bool) {
        self.full.retain(|id, l| !l.folder.gone() && !stale(id));
    }
}

impl<F> Listing<F> {
    /// A pass is owed: one was cut short, or entries came that no pass saw.
    fn owes(&self) -> bool {
        self.owed.is_some() || self.got > self.woke
    }
}

impl<F: Wake> Drop for ListWakes<F> {
    fn drop(&mut self) {
        for l in self.full.values() {
            if l.owes() {
                l.folder.wake();
            }
        }
    }
}

/// Applies the peer's membership and index in the order they came, off the read loop: applying waits for the
/// folder's core, which a pull may hold while it waits for this very peer's answers. The first that fails
/// ends the session with its reason. Index frames of a folder that wait together are applied under one hold of the
/// core, before the next pull round ([`crate::shared::IndexTurn`]), in the order they came, each its own transaction.
async fn apply_loop(ctx: Arc<Ctx>, peer: Arc<PeerHandle>, mut queue: mpsc::Receiver<Apply>, failed: oneshot::Sender<io::Error>) {
    let who: ShortId = peer.device.short();
    let mut wakes = ListWakes::<std::sync::Weak<FolderShared>>::default();
    // A frame taken from the queue while gathering a group that is not of it: next.
    let mut next: Option<Apply> = None;
    loop {
        wakes.forget_stopped(|id| peer.is_stale(id));
        let a = match next.take() {
            Some(a) => a,
            None => match queue.recv().await {
                Some(a) => a,
                None => return,
            },
        };
        let (f, first) = match a {
            Apply::Members(f, statements) => {
                // Statements a member cannot have made are skipped, not fatal (an older view of the folder).
                if crate::roles::add(&f, statements) {
                    crate::roles::changed(&ctx, &f).await;
                }
                continue;
            }
            Apply::OwnerKey(f, from, secret) => {
                crate::roles::owner_key(&ctx, &f, &from, secret).await;
                continue;
            }
            Apply::Chat(c, msgs) => {
                crate::chat::on_messages(&ctx, peer.device, Some(&peer), &c, msgs).await;
                continue;
            }
            Apply::Direct(msgs) => {
                crate::direct::on_messages(&ctx, &peer, msgs).await;
                continue;
            }
            // A session that ended takes nothing more of its peer's index: the next one says what we hold, and the
            // peer sends from there (a late batch of this one would land after that one's).
            Apply::Index(..) if peer.is_closed() => continue,
            Apply::Index(f, ri) => (f, ri),
        };
        // The frames of the same folder right behind it, in their order; anything else ends the group and goes next.
        let mut group = vec![first];
        while group.len() < APPLY_GROUP {
            match queue.try_recv() {
                Ok(Apply::Index(g, ri)) if Arc::ptr_eq(&g, &f) => group.push(ri),
                Ok(other) => {
                    next = Some(other);
                    break;
                }
                Err(_) => break,
            }
        }
        let session = peer.clone();
        let f2 = f.clone();
        let res = tokio::task::spawn_blocking(move || {
            let f = f2;
            let asked = f.index_turn.ask();
            let mut core = lock(&f.core);
            drop(asked);
            // (Under the core: a pass cut short notes it before it lets the core go.)
            let cut = f.index_turn.take_cut();
            let mut applied = Vec::with_capacity(group.len());
            for ri in group {
                // Checked again under the core's lock: the session may have ended while this waited for it (a new
                // one's batches may be in already), or the folder gone stale on it.
                if session.is_closed() || session.is_stale(&f.id) {
                    break;
                }
                let (full, done) = (ri.full, ri.done);
                match core.apply_remote(who, ri) {
                    Ok(stored) => applied.push((full, done, stored)),
                    Err(e) => return (applied, cut, Some(e.to_string())),
                }
            }
            (applied, cut, None)
        })
        .await;
        let (applied, mut cut, why) = match res {
            Ok(x) => x,
            Err(e) => {
                let _ = failed.send(io::Error::other(e));
                return;
            }
        };
        // (A cut nothing was applied for, the session ended meanwhile: the pass it cut is asked for again at once.)
        let mut wake = cut && applied.is_empty();
        let mut ended = false;
        for (full, done, stored) in applied {
            wake |= wakes.applied(f.id, &Arc::downgrade(&f), full, done, stored, std::mem::take(&mut cut));
            ended |= full && done;
        }
        // The end of a full send: what it listed is all known now, its pass runs at once. Any other pass may wait for
        // its turn: see `PullKind::Index`.
        if wake && ended {
            f.remote_changed.notify_one();
        } else if wake {
            f.remote_changed.index_changed();
        }
        if let Some(why) = why {
            let _ = failed.send(bad(why));
            return;
        }
    }
}

/// A folder or channel this session shares with the peer (and is not paused).
fn shared_space(ctx: &Ctx, peer: &PeerHandle, id: &FolderId) -> Option<Arc<Space>> {
    peer.access(id)?;
    ctx.registry.space(id).filter(|f| f.allowed_with(peer.lan))
}

/// A channel this session shares with the peer.
fn shared_channel(ctx: &Ctx, peer: &PeerHandle, id: &FolderId) -> Option<Arc<crate::chat::ChannelShared>> {
    peer.access(id)?;
    ctx.registry.channel(id)
}

/// A folder this session shares with the peer (and is not paused).
/// Renames `from` to `to` for a writer that asked ([`seedwell_sync::folder::FolderCore::rename_for_peer`]), on the folder's
/// core, and tells the sessions of the change. The error is the reason sent back.
/// Longest time to live of a rename request this device honours.
const MAX_RENAME_TTL_MS: u64 = 60_000;

/// Renames `from` to `to` for a writer that asked ([`seedwell_sync::folder::FolderCore::rename_for_peer`]), on the folder's
/// core, if it gets the core by `by` (a pull may hold it): otherwise busy, and it never starts later. Tells the
/// sessions of the change. Returns the outcome and, when it is not done, why.
async fn rename_for_peer(f: Arc<FolderShared>, from: String, to: String, seen: [u8; 32], by: std::time::Instant) -> (seedwell_sync_proto::msg::RenameOutcome, String) {
    use seedwell_sync_proto::msg::RenameOutcome;
    let f2 = f.clone();
    let done = tokio::task::spawn_blocking(move || loop {
        let core = match f2.core.try_lock() {
            Ok(c) => Some(c),
            Err(std::sync::TryLockError::Poisoned(p)) => Some(p.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        };
        match core {
            Some(mut core) => {
                let r = core.rename_for_peer(&from, &to, &seen);
                break Some((r, core.index_state().map(|(_, s)| s).unwrap_or(0)));
            }
            None if std::time::Instant::now() >= by => break None,
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    })
    .await;
    match done {
        Ok(Some((r, seq))) => {
            f.local_seq.send_if_modified(|s| std::mem::replace(s, seq) != seq);
            match r {
                Ok(_) => (RenameOutcome::Done, String::new()),
                Err(e) => (RenameOutcome::Refused, e.to_string()),
            }
        }
        Ok(None) => (RenameOutcome::Busy, "busy (a scan or a transfer); try again in a moment".to_string()),
        Err(e) => (RenameOutcome::Refused, e.to_string()),
    }
}

/// A session's folders checked against what is open here and what the Joins covered (a folder opened or closed while
/// it was set up, or while a Join was handled), for every folder the peer is a member of:
/// - closed here but linked: stale ([`PeerHandle::close_folder`]);
/// - open here but stale, and named by the peer's Join: the session starts anew (its Join then says what we hold);
/// - open here, neither linked nor stale, and not in our Join: offered now (the peer answers if it has it open).
pub(crate) async fn reconcile(ctx: &Arc<Ctx>, peer: &Arc<PeerHandle>) {
    let mut restart = false;
    for f in ctx.registry.spaces().into_iter().filter(|f| f.kind == SpaceKind::Folder && f.role_of(&peer.device_pk).is_some()) {
        let open = ctx.registry.folder(&f.id).is_some_and(|x| x.allowed_with(peer.lan));
        let stale = peer.is_stale(&f.id);
        let linked = !stale && peer.folders.read().unwrap_or_else(|e| e.into_inner()).contains_key(&f.id);
        if !open {
            if linked {
                peer.close_folder(&f.id);
            }
        } else if stale {
            restart |= lock(&peer.got).contains(&f.id);
        } else if !linked && !lock(&peer.joined).contains(&f.id) {
            let join = own_join(ctx, &[f.id], &peer.exporter, &peer.device_pk, peer.lan).await;
            if join.folders.iter().any(|x| x.folder_id == f.id) {
                lock(&peer.joined).insert(f.id);
                lock(&peer.offered).insert(f.id);
                peer.control.send_now(Message::Join(join));
            }
        }
    }
    if restart {
        ctx.settle();
        peer.mark_restarting();
        let reason = "a folder opened while the session was set up: starting it anew".to_string();
        peer.control.send_now(Message::Close(Close { reason }));
    }
}

fn shared_folder(ctx: &Ctx, peer: &PeerHandle, id: &FolderId) -> Option<Arc<FolderShared>> {
    peer.access(id)?;
    ctx.registry.folder(id).filter(|f| f.allowed_with(peer.lan))
}

/// Reads one requested chunk: only from a file our index holds as a valid file with exactly this chunk at
/// this offset, and only if the bytes still hash right (the file may have changed since the scan).
fn serve_chunk(f: &FolderShared, req: &Request) -> Response {
    let fail = |code| Response { id: req.id, code, data: vec![] };
    let Some(rec) = f.index.local(&req.path).ok().flatten() else { return fail(ResponseCode::NoSuchFile) };
    let info = &rec.file.info;
    // (An ignored file is announced invalid: a device that asks anyway gets nothing, as for any file not synced.)
    if rec.invalid || rec.dataless || info.deleted || info.kind != FileKind::File || f.ignore.get().is_ignored(&req.path, false) {
        return fail(ResponseCode::NoSuchFile);
    }
    // An unhashed version of ours (SPEC §7G.11) has no list to look the chunk up in: a device asks for the chunks of its
    // hashed form, which we signed, and what is read below must hash to the chunk's hash all the same.
    let listed = info.is_unhashed() || seedwell_sync::index::offsets(&info.chunks).any(|(off, c)| off == req.offset && c.len == req.len && c.hash == req.hash);
    if !listed || req.len > seedwell_sync_proto::model::MAX_CHUNK || req.offset.saturating_add(u64::from(req.len)) > info.size {
        return fail(ResponseCode::Invalid);
    }
    let fs = f.fs();
    let Ok(fh) = fs.open_read(&req.path) else { return fail(ResponseCode::NoSuchFile) };
    let mut buf = vec![0u8; req.len as usize];
    let mut got = 0;
    while got < buf.len() {
        match fh.read_at(req.offset + got as u64, &mut buf[got..]) {
            Ok(0) | Err(_) => return fail(ResponseCode::Generic),
            Ok(n) => got += n,
        }
    }
    if ring::digest::digest(&ring::digest::SHA256, &buf).as_ref() != req.hash {
        return fail(ResponseCode::NoSuchFile);
    }
    Response { id: req.id, code: ResponseCode::Ok, data: buf }
}

/// Reads one piece of an unhashed file of ours for `from` (SPEC §7G.11, *hashed when first fetched*): only a file our
/// index holds as our own unhashed version, valid and at the version asked for; the piece at offset 0 starts a read,
/// each later one must follow the one before (else busy: start again). Every byte is read once and run through the
/// chunker; with the last piece, the file unchanged since its record and throughout, the version goes back signed
/// with its chunk list. A file that changed is answered *changed* and its read dropped: nothing of it is signed.
pub(crate) fn serve_stream(f: &FolderShared, ctx: &Ctx, from: seedwell_sync_proto::ids::ShortId, req: &seedwell_sync_proto::msg::StreamRequest) -> seedwell_sync_proto::msg::StreamData {
    use seedwell_sync::lazy::{Stream, StreamError};
    let fail = |code| seedwell_sync_proto::msg::StreamData { id: req.id, code, data: vec![], chunks: vec![], sig: None };
    let Some(rec) = f.index.local(&req.path).ok().flatten() else { return fail(ResponseCode::NoSuchFile) };
    let info = &rec.file.info;
    let ours = info.modified_by == ctx.me.short() && info.version == req.version && info.is_unhashed();
    if !ours || rec.invalid || rec.dataless || f.ignore.get().is_ignored(&req.path, false) {
        return fail(ResponseCode::NoSuchFile);
    }
    if req.len == 0 || req.len > seedwell_sync_proto::msg::STREAM_PIECE {
        return fail(ResponseCode::Invalid);
    }
    let key = (req.path.clone(), from);
    let fs = f.fs();
    let slot = {
        let mut all = lock(&f.streams);
        all.retain(|_, s| s.used.elapsed() < crate::shared::STREAM_IDLE);
        if req.offset == 0 {
            // This device's reads that came to their end (kept so a last answer lost on the way can be asked for
            // again): a device streams one file at a time, so starting another means those ended well.
            all.retain(|(p, d), s| !(*d == from && *p != req.path && s.stream.try_lock().is_ok_and(|x| x.ended())));
            match Stream::start(&*fs, &rec) {
                Ok(s) => {
                    let stream = Arc::new(Mutex::new(s));
                    all.insert(key.clone(), crate::shared::StreamSlot { stream: stream.clone(), used: std::time::Instant::now() });
                    stream
                }
                Err(StreamError::Changed) => {
                    // An on-demand folder has no watcher on its place: wake a rescan so the new stamp/version is recorded and announced.
                    f.rescan.notify_one();
                    return fail(ResponseCode::Changed);
                }
                Err(StreamError::Gone) => return fail(ResponseCode::NoSuchFile),
                Err(_) => return fail(ResponseCode::Generic),
            }
        } else {
            match all.get_mut(&key) {
                Some(s) => {
                    s.used = std::time::Instant::now();
                    s.stream.clone()
                }
                None => return fail(ResponseCode::Busy),
            }
        }
    };
    let mut s = lock(&slot);
    if *s.version() != req.version {
        return fail(ResponseCode::Busy);
    }
    let drop_read = || {
        let mut all = lock(&f.streams);
        if all.get(&key).is_some_and(|x| Arc::ptr_eq(&x.stream, &slot)) {
            all.remove(&key);
        }
    };
    match s.piece(&*fs, req.offset, req.len) {
        // (The read stays after the last piece, until this device starts another or it idles out: an answer lost on
        // the way is asked for again, once.)
        Ok(p) => {
            let sig = p.done.map(|h| {
                let signed = seedwell_sync::scan::Signer::sign(&seedwell_sync::folder::DeviceSigner::new(ctx.key.clone(), f.id), h.info);
                // What was signed, noted (the file unchanged throughout): this device's scans know the version's chunks
                // even if the receiver never announces them.
                if let Err(e) = seedwell_sync::lazy::note_hashed(&*fs, &signed) {
                    eprintln!("seedwell sync: {}: its hashes could not be noted ({e})", req.path);
                }
                signed.sig
            });
            seedwell_sync_proto::msg::StreamData { id: req.id, code: ResponseCode::Ok, data: p.data, chunks: p.chunks, sig }
        }
        Err(StreamError::OutOfOrder) => fail(ResponseCode::Busy),
        Err(StreamError::Changed) => {
            drop_read();
            f.rescan.notify_one();
            fail(ResponseCode::Changed)
        }
        Err(StreamError::Gone) => fail(ResponseCode::NoSuchFile),
        Err(StreamError::Io(_)) => {
            drop_read();
            fail(ResponseCode::Generic)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// Counts the wakes [`ListWakes`] gives on drop.
    #[derive(Clone, Default)]
    struct Count(Arc<AtomicUsize>);

    impl Wake for Count {
        fn wake(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn gone(&self) -> bool {
            false
        }
    }

    /// The failure: a peer that keeps its session up (it pings, so our reader is content) but reads nothing leaves
    /// our writer waiting in a write forever, and the session never ends: whatever is sent at once piles up behind it
    /// and every new session with that device is refused as "already connected". A frame that has not finished
    /// writing within the writer's stall time must end the session.
    #[tokio::test]
    async fn a_session_whose_peer_reads_nothing_ends_when_a_write_stalls() {
        let addr: std::net::SocketAddr = "127.0.0.1:1".parse().unwrap();
        let agreed = seedwell_sync_proto::msg::Agreed { protocol: seedwell_sync_proto::msg::PROTOCOL, features: 0 };
        let (peer, crx, drx) = PeerHandle::new([7; 32], "X".into(), "Seedwell".into(), agreed, addr, addr, [0; 32], true, crate::session::Via::Tcp);
        // The peer's end: kept open, never read.
        let (ours, _theirs) = tokio::io::duplex(1024);
        let (_r, w) = tokio::io::split(ours);
        let (_held, held) = tokio::sync::watch::channel(false);
        assert!(peer.data.try_send(Message::Response(Response { id: 1, code: ResponseCode::Generic, data: vec![7; 64 << 10] })).is_ok());
        let writer = tokio::spawn(write_loop(Writer::new(w), crx, drx, peer.clone(), held, Duration::from_millis(200), Duration::ZERO));
        tokio::time::timeout(Duration::from_secs(10), writer).await.expect("the writer gave up").unwrap();
        assert!(peer.is_closed(), "the session ended");
    }

    /// The failure: a peer that floods requests it may not make (a folder not shared with it) while its data channel
    /// is full gets a task per short answer, without end. At most [`ASIDES_MAX`] such answers may wait.
    #[tokio::test]
    async fn short_answers_waiting_for_room_are_bounded() {
        let addr: std::net::SocketAddr = "127.0.0.1:1".parse().unwrap();
        let agreed = seedwell_sync_proto::msg::Agreed { protocol: seedwell_sync_proto::msg::PROTOCOL, features: 0 };
        let (peer, _crx, mut drx) = PeerHandle::new([7; 32], "X".into(), "Seedwell".into(), agreed, addr, addr, [0; 32], true, crate::session::Via::Tcp);
        let filler = || Message::Response(Response { id: 0, code: ResponseCode::Generic, data: vec![] });
        while peer.data.try_send(filler()).is_ok() {}
        let asked = crate::shared::ASIDES_MAX as u32 + 500;
        for id in 1..=asked {
            answer_aside(peer.clone(), Message::Response(Response { id, code: ResponseCode::Invalid, data: vec![] }));
        }
        let mut answered = 0;
        while let Ok(Some(m)) = tokio::time::timeout(Duration::from_secs(2), drx.recv()).await {
            if matches!(m, Message::Response(r) if r.id > 0) {
                answered += 1;
            }
        }
        assert!(answered <= crate::shared::ASIDES_MAX, "{answered} short answers waited");
        assert!(answered > 0);
    }

    /// The failure: a request cut short (its folder stopped) is answered `busy` with a send that gives up when the
    /// session's data channel is full, which is most likely just then (the answer it was cut from waited for room): the
    /// peer gets no answer, waits for its request's time to run out (60 s) and shows an issue. With the channel full,
    /// the `busy` answer still goes out once there is room.
    #[tokio::test]
    async fn a_busy_answer_waits_for_room_on_a_full_data_channel() {
        let addr: std::net::SocketAddr = "127.0.0.1:1".parse().unwrap();
        let agreed = seedwell_sync_proto::msg::Agreed { protocol: seedwell_sync_proto::msg::PROTOCOL, features: 0 };
        let (peer, _crx, mut drx) = PeerHandle::new([7; 32], "X".into(), "Seedwell".into(), agreed, addr, addr, [0; 32], true, crate::session::Via::Tcp);
        let filler = || Message::Response(Response { id: 0, code: ResponseCode::Generic, data: vec![] });
        while peer.data.try_send(filler()).is_ok() {}
        answer_aside(peer.clone(), Message::Response(Response { id: 42, code: ResponseCode::Busy, data: vec![] }));
        let got = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                match drx.recv().await {
                    Some(Message::Response(r)) if r.id == 42 => return r.code,
                    Some(_) => {}
                    None => panic!("the channel closed"),
                }
            }
        })
        .await
        .expect("the busy answer came once there was room");
        assert_eq!(got, ResponseCode::Busy);
    }

    /// The failures: a full send wakes the pulls after every batch (each pass reads every need: passes over a list of
    /// 100 000 files, 100 of them, held its batches up for most of a minute), or its end wakes none (the last of the
    /// list is never pulled until something else changes). A full send of a hundred batches wakes them a handful of
    /// times, the first batch among them (pulling starts with it), and always at its end.
    #[test]
    fn a_full_send_wakes_the_pulls_as_the_list_doubles_and_at_its_end() {
        let (id, f) = (FolderId([1; 32]), Count::default());
        let mut w = ListWakes::<Count>::default();
        let woken: Vec<usize> = (0..100).filter(|_| w.applied(id, &f, true, false, MAX_INDEX_ENTRIES, false)).collect();
        assert_eq!(woken.first(), Some(&0), "the first batch wakes them: {woken:?}");
        assert!(woken.len() <= 8, "a pass each time the list doubled, not one a batch: {woken:?}");
        assert!(w.applied(id, &f, true, true, 0, false), "the end of the send wakes them");
        // Changes after it, each at once; one that stored nothing, none.
        assert!(w.applied(id, &f, false, false, 1, false));
        assert!(!w.applied(id, &f, false, false, 0, false));
        drop(w);
        assert_eq!(f.0.load(Ordering::SeqCst), 0, "nothing owed when the session ends");
    }

    /// The failure: a pull pass cut short for a batch waiting for the core (the rest of its work left for a later pass)
    /// gets none: what it did not reach waits for the next change or the retry timer. The pass is owed: at once after a
    /// change (even one that stored nothing), with the next pass of a full send, or when the session ends.
    #[test]
    fn a_pass_cut_short_for_a_batch_is_owed_another() {
        let (id, f) = (FolderId([2; 32]), Count::default());
        let mut w = ListWakes::<Count>::default();
        assert!(w.applied(id, &f, false, false, 0, true), "after a change: at once");
        assert!(w.applied(id, &f, true, false, 10, false));
        assert!(!w.applied(id, &f, true, false, 1, true), "in a full send: owed, not at once");
        assert!(w.applied(id, &f, true, true, 0, false), "its end pays it");
        assert!(w.applied(id, &f, true, false, 10, false));
        assert!(!w.applied(id, &f, true, false, 1, true));
        drop(w);
        assert_eq!(f.0.load(Ordering::SeqCst), 1, "the session ended owing a pass: woken");
    }

    /// The failure: while a list streams in, a batch nearly always waits for the core, so every pass it asks for is cut
    /// short after a few hundred steps, and the pass owed for it waits until the list next doubled: for a list of a
    /// million entries over a slow link, no pass between the half and the end, and no file queued meanwhile. A list of
    /// a thousand batches each of whose passes is cut wakes the pulls again within a few frames, all the way through.
    #[test]
    fn a_list_whose_every_pass_is_cut_still_wakes_the_pulls_every_few_frames() {
        let (id, f) = (FolderId([5; 32]), Count::default());
        let mut w = ListWakes::<Count>::default();
        let (mut last, mut cut, mut gaps) = (0usize, false, Vec::new());
        for k in 0..1000 {
            // The pass the last wake asked for was cut by this very batch.
            if w.applied(id, &f, true, false, MAX_INDEX_ENTRIES, std::mem::take(&mut cut)) {
                gaps.push(k - last);
                (last, cut) = (k, true);
            }
        }
        assert!(gaps.iter().all(|g| *g <= OWED_AFTER as usize + 1), "a pass every few frames: {gaps:?}");
        assert!(last >= 1000 - OWED_AFTER as usize - 1, "up to the end of the list: last at {last}");
    }

    /// The failure: a session ends in the middle of a full send (the peer went away) and what came of the list since
    /// the last pass is never pulled, though another device may hold those files. The pulls are woken when the
    /// applier goes; for a send whose every entry a pass saw already, not.
    #[test]
    fn a_full_send_cut_off_wakes_the_pulls_for_what_it_brought() {
        let (id, f) = (FolderId([3; 32]), Count::default());
        let mut w = ListWakes::<Count>::default();
        assert!(w.applied(id, &f, true, false, 1000, false));
        assert!(!w.applied(id, &f, true, false, 500, false));
        drop(w);
        assert_eq!(f.0.load(Ordering::SeqCst), 1, "what came since the last pass is pulled");
        let (id, f) = (FolderId([4; 32]), Count::default());
        let mut w = ListWakes::<Count>::default();
        assert!(w.applied(id, &f, true, false, 1000, false));
        drop(w);
        assert_eq!(f.0.load(Ordering::SeqCst), 0, "a pass saw all of it already");
    }
}
