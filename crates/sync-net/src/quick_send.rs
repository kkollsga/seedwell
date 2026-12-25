//! Quick single-use file transfers (`seedwell://send/…`), built directly on Seedwell's existing sync/channel/files
//! machinery (`ChannelShared`, `InviteLink` with `max_uses = 1`, `Files` / `BlobWant` / `BlobData`).
//!
//! No new wire protocol, discovery, or transfer engine is introduced:
//! * Each quick transfer is a hidden single-use channel (`ChannelEntry::quick_send = Some(...)`) that never appears
//!   in Chats, chat notifications, or `chat list`.
//! * Single-use enforcement, expiry, LAN discovery, Mainline DHT, Cloudflare Rendezvous, `LinkReach`, NAT-PMP/UPnP,
//!   uTP, hole-punching, member relays, and TLS 1.3 all come straight from the existing `Space` + `InviteLink` stack.
//! * File hashing, in-place serving (or optional `--copy` temp copy), SHA-256 piece verification, `.seedwell-part`
//!   resumption, rate limiting, `unique_path`, and `mark_downloaded` all come straight from [`crate::files`].
//! * When the recipient finishes downloading & verifying, it posts `{"quick_send":"completed"}` on the channel; the
//!   sender posts `{"quick_send":"ack"}`, deletes any temp copy, and both sides call `chat_leave` to tear down and
//!   remove the tunnel completely.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use seedwell_sync_proto::attach::safe_name;
use seedwell_sync_proto::ids::FolderId;
use seedwell_sync_proto::keys::FolderSecret;
use seedwell_sync_proto::members::{Body, InviteLink, Membership, Role, Statement, hex};

use crate::chat::{ChannelShared, MessageKind};
use crate::config::{ChannelEntry, QuickSendEntry};
use crate::files::DownloadTo;
use crate::room::Place;
use crate::service::{SyncError, SyncHandle, invalid};
use crate::shared::lock;

/// Default link expiry: 24 hours.
pub const DEFAULT_EXPIRES_SECS: u64 = 24 * 3600;
/// Maximum concurrent quick transfers (outgoing + incoming).
const MAX_ACTIVE: usize = 64;
/// Maximum persisted local receipts kept on disk (newest kept).
const MAX_RECEIPTS: usize = 500;
/// Grace period on receiver to wait for sender's `ack` after posting `completed`.
const ACK_WAIT: Duration = Duration::from_secs(3);

/// Persisted outcome of a finished quick transfer (for turning chat links into local file links after the tunnel closes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuickSendOutcome {
    /// Verified, saved locally, and tunnel removed from both apps.
    Completed,
    /// Cancelled before completion.
    Cancelled,
    /// Expired before completion.
    Expired,
}

/// Lightweight local record of a finished quick transfer, stored in `<state_dir>/quick-send-receipts.json`.
/// Never contains invite links, tokens, or keys — only the tunnel id, file metadata, local path, and outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuickSendReceipt {
    /// Tunnel identifier (`FolderId` hex).
    pub id: String,
    /// Whether this device sent or received the file.
    pub direction: QuickSendDirection,
    /// Sanitized file name.
    pub file_name: String,
    /// Byte size.
    pub size: u64,
    /// Final downloaded file path (Receiving) or original source file path (Sending).
    pub path: PathBuf,
    /// Terminal outcome.
    pub outcome: QuickSendOutcome,
    /// Unix timestamp (seconds) when the transfer ended.
    pub finished_s: u64,
}

fn receipts_path(state_dir: &Path) -> PathBuf {
    state_dir.join("quick-send-receipts.json")
}

/// Loads persisted quick-send receipts on startup (missing or corrupt files start empty).
pub(crate) fn load_receipts(state_dir: &Path) -> HashMap<FolderId, QuickSendReceipt> {
    let Ok(bytes) = std::fs::read(receipts_path(state_dir)) else {
        return HashMap::new();
    };
    let Ok(list) = serde_json::from_slice::<Vec<QuickSendReceipt>>(&bytes) else {
        return HashMap::new();
    };
    let mut out = HashMap::with_capacity(list.len());
    for r in list {
        if let Ok(id) = r.id.parse::<FolderId>() {
            out.insert(id, r);
        }
    }
    out
}

fn save_receipts(state_dir: &Path, map: &HashMap<FolderId, QuickSendReceipt>) {
    let mut list: Vec<&QuickSendReceipt> = map.values().collect();
    list.sort_by(|a, b| b.finished_s.cmp(&a.finished_s).then_with(|| a.id.cmp(&b.id)));
    list.truncate(MAX_RECEIPTS);
    let Ok(bytes) = serde_json::to_vec(&list) else {
        return;
    };
    let path = receipts_path(state_dir);
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, &bytes).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Direction of a quick single-use file transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuickSendDirection {
    /// Serving one file to one recipient.
    Sending,
    /// Downloading one file from the sender.
    Receiving,
}

/// Live state of a quick single-use file transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuickSendState {
    /// Preparing/hashing source file.
    Preparing,
    /// Outgoing: waiting for the single recipient to join and download.
    Waiting,
    /// Incoming: finding and connecting to the sender.
    Connecting,
    /// Transferring pieces via `Files` (`BlobWant`/`BlobData`).
    Transferring,
    /// File verified & saved; exchanging completion message to remove the tunnel from both apps.
    Finishing,
    /// Stopped with an error (already used, expired, source changed, cancelled).
    Failed,
}

/// Snapshot of one active quick single-use transfer, for CLI, FFI and tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuickSendInfo {
    /// Channel/tunnel identifier (`FolderId`).
    pub id: FolderId,
    /// Sending or receiving.
    pub direction: QuickSendDirection,
    /// Current state.
    pub state: QuickSendState,
    /// Sanitized file name.
    pub file_name: String,
    /// Exact total byte size.
    pub size: u64,
    /// Verified bytes transferred so far.
    pub transferred: u64,
    /// Current throughput in bytes per second.
    pub rate_bps: u64,
    /// Creation time (Unix seconds).
    pub created_s: u64,
    /// Expiry time (Unix seconds; `0` = no expiry).
    pub expires_s: u64,
    /// Source file path (Sending) or destination folder/file path (Receiving).
    pub path: PathBuf,
    /// Whether a temporary copy is held (Sending only).
    pub temp_copy: bool,
    /// The single-use `seedwell://send/…` link (Sending only, while unclaimed).
    pub link: Option<String>,
    /// Remote peer name, if known.
    pub peer_name: String,
    /// Failure reason when `state == Failed`.
    pub error: Option<String>,
}

/// Preview of a `seedwell://send/…` link without activating the download.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuickSendInspect {
    /// Tunnel identifier.
    pub id: FolderId,
    /// Sanitized file name.
    pub file_name: String,
    /// Advertised file size in bytes.
    pub size: u64,
    /// Expiry time (Unix seconds; `0` = no expiry).
    pub expires_s: u64,
    /// Whether the link has already expired.
    pub expired: bool,
    /// Sender device name from the sealed `LinkReach` block.
    pub sender_name: String,
    /// Whether the link includes sealed direct/rendezvous reachability addresses.
    pub has_reach: bool,
}

/// Terminal event emitted when a quick transfer completes, fails, is cancelled, or expires.
#[derive(Clone, Debug)]
pub struct QuickSendEvent {
    /// Tunnel identifier.
    pub id: FolderId,
    /// Sending or receiving.
    pub direction: QuickSendDirection,
    /// Sanitized file name.
    pub file_name: String,
    /// Source path (Sending) or final saved file path (Receiving).
    pub path: PathBuf,
    /// File size in bytes.
    pub size: u64,
    /// Outcome.
    pub kind: QuickSendEventKind,
}

/// Terminal outcome of a quick transfer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuickSendEventKind {
    /// Verified, saved, and tunnel removed from both apps.
    Completed,
    /// Cancelled locally or by the sender.
    Cancelled,
    /// Failed with a readable reason.
    Failed(String),
    /// Link expired before completion.
    Expired,
}

#[derive(Serialize, Deserialize)]
struct ControlMsg {
    quick_send: String,
    #[serde(default)]
    hash: String,
}

fn emit(h: &SyncHandle, ev: QuickSendEvent) {
    let outcome = match ev.kind {
        QuickSendEventKind::Completed => Some(QuickSendOutcome::Completed),
        QuickSendEventKind::Cancelled => Some(QuickSendOutcome::Cancelled),
        QuickSendEventKind::Expired => Some(QuickSendOutcome::Expired),
        QuickSendEventKind::Failed(_) => None,
    };
    if let Some(outcome) = outcome {
        let receipt = QuickSendReceipt {
            id: ev.id.to_string(),
            direction: ev.direction,
            file_name: ev.file_name.clone(),
            size: ev.size,
            path: ev.path.clone(),
            outcome,
            finished_s: now_s(),
        };
        let mut receipts = lock(&h.inner.ctx.quick_send_receipts);
        receipts.insert(ev.id, receipt);
        if receipts.len() > MAX_RECEIPTS {
            let mut entries: Vec<(FolderId, u64)> = receipts.iter().map(|(&k, v)| (k, v.finished_s)).collect();
            entries.sort_by_key(|a| a.1);
            let drop_n = entries.len().saturating_sub(MAX_RECEIPTS);
            for (k, _) in entries.into_iter().take(drop_n) {
                receipts.remove(&k);
            }
        }
        save_receipts(&h.inner.dir, &receipts);
    }
    {
        let mut recent = lock(&h.inner.ctx.quick_send_recent);
        recent.push_back(ev.clone());
        while recent.len() > 64 {
            recent.pop_front();
        }
    }
    let _ = h.inner.ctx.quick_send_events.send(ev);
}

fn dir_of(s: &str) -> QuickSendDirection {
    if s == "sending" { QuickSendDirection::Sending } else { QuickSendDirection::Receiving }
}

fn first_file_attachment(ch: &ChannelShared) -> Option<(String, [u8; 32], u64)> {
    let store = lock(&ch.store);
    let (&hash, named) = store.index.refs.iter().find(|(_, n)| n.r.is_file())?;
    Some((hex(&hash), hash, named.r.size))
}

fn channel_info(h: &SyncHandle, ch: &ChannelShared, meta: &QuickSendEntry) -> QuickSendInfo {
    let direction = dir_of(&meta.direction);
    let me = *h.inner.ctx.key.public_key();
    let (members, role) = {
        let m = ch.membership.read().unwrap_or_else(|e| e.into_inner());
        (m.members().count(), m.role(&me))
    };
    let refused = lock(&ch.notes).refused.clone();
    let peer_name = h
        .inner
        .ctx
        .registry
        .peers()
        .into_iter()
        .find(|p| p.access(&ch.id).is_some())
        .map(|p| p.name.clone())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| meta.peer_name.clone());

    let att = first_file_attachment(ch);
    let (state, transferred, rate_bps, path, error) = match direction {
        QuickSendDirection::Sending => {
            if let Some((_, hash, _)) = att {
                let fv = ch.files.view(&hash, true);
                if fv.state == "unshared" {
                    let msg = fv.problem.unwrap_or_else(|| "The source file is no longer available.".into());
                    (QuickSendState::Failed, 0, 0, meta.path.clone(), Some(msg))
                } else if members > 1 {
                    (QuickSendState::Transferring, 0, 0, meta.path.clone(), None)
                } else {
                    (QuickSendState::Waiting, 0, 0, meta.path.clone(), None)
                }
            } else {
                (QuickSendState::Preparing, 0, 0, meta.path.clone(), None)
            }
        }
        QuickSendDirection::Receiving => {
            if let Some(why) = refused {
                (QuickSendState::Failed, 0, 0, meta.path.clone(), Some(why))
            } else if role.is_none() && lock(&ch.invite).is_none() {
                (QuickSendState::Failed, 0, 0, meta.path.clone(), Some("This transfer is no longer active.".into()))
            } else if let Some((_, hash, size)) = att {
                let fv = ch.files.view(&hash, false);
                match fv.state {
                    "downloaded" => (
                        QuickSendState::Finishing,
                        size,
                        0,
                        fv.path.unwrap_or_else(|| meta.path.join(&meta.file_name)),
                        None,
                    ),
                    "downloading" => (QuickSendState::Transferring, fv.done, fv.rate, meta.path.clone(), None),
                    "paused" => (
                        if fv.done > 0 { QuickSendState::Transferring } else { QuickSendState::Connecting },
                        fv.done,
                        0,
                        meta.path.clone(),
                        None,
                    ),
                    "gone" => (
                        QuickSendState::Failed,
                        fv.done,
                        0,
                        meta.path.clone(),
                        Some(fv.problem.unwrap_or_else(|| "The source file is no longer available on the sender.".into())),
                    ),
                    "failed" => (
                        QuickSendState::Failed,
                        fv.done,
                        0,
                        meta.path.clone(),
                        Some(fv.problem.unwrap_or_else(|| "Download failed.".into())),
                    ),
                    _ => (QuickSendState::Connecting, 0, 0, meta.path.clone(), None),
                }
            } else {
                (QuickSendState::Connecting, 0, 0, meta.path.clone(), None)
            }
        }
    };

    let link = if direction == QuickSendDirection::Sending && members <= 1 && state != QuickSendState::Failed {
        lock(&ch.links).values().next().cloned()
    } else {
        None
    };

    QuickSendInfo {
        id: ch.id,
        direction,
        state,
        file_name: meta.file_name.clone(),
        size: meta.size,
        transferred: transferred.min(meta.size),
        rate_bps,
        created_s: meta.created_s,
        expires_s: meta.expires_s,
        path,
        temp_copy: meta.temp_copy.is_some(),
        link,
        peer_name,
        error,
    }
}

/// Background driver for hidden quick-send channels: triggers downloads when the sender's file message arrives,
/// sends the completion command when `files::finish` completes, tears down both ends on completion, and sweeps
/// expired or refused quick-send channels.
pub(crate) async fn run(h: SyncHandle) {
    let mut rx = h.inner.ctx.quick_send_msgs.subscribe();
    let watching: Arc<Mutex<HashSet<FolderId>>> = Arc::new(Mutex::new(HashSet::new()));
    let failed_emitted: Arc<Mutex<HashSet<FolderId>>> = Arc::new(Mutex::new(HashSet::new()));
    let mut tick = tokio::time::interval(Duration::from_millis(250));

    // Resume watching any quick-send channels loaded from disk on startup.
    check_existing(&h, &watching, &failed_emitted);

    loop {
        tokio::select! {
            msg = rx.recv() => {
                match msg {
                    Ok(m) => handle_msg(&h, m, &watching, &failed_emitted).await,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        check_existing(&h, &watching, &failed_emitted);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
            _ = tick.tick() => {
                if h.inner.stopping.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                check_existing(&h, &watching, &failed_emitted);
            }
        }
    }
}

fn check_existing(
    h: &SyncHandle,
    watching: &Arc<Mutex<HashSet<FolderId>>>,
    failed_emitted: &Arc<Mutex<HashSet<FolderId>>>,
) {
    let now = now_s();
    for ch in h.inner.ctx.registry.channels() {
        let Some(meta) = lock(&ch.quick_send).clone() else { continue };
        // Expiry sweep.
        if meta.expires_s != 0 && now >= meta.expires_s {
            if let Some(tmp) = &meta.temp_copy {
                let _ = std::fs::remove_file(tmp);
            }
            emit(
                h,
                QuickSendEvent {
                    id: ch.id,
                    direction: dir_of(&meta.direction),
                    file_name: meta.file_name.clone(),
                    path: meta.path.clone(),
                    size: meta.size,
                    kind: QuickSendEventKind::Expired,
                },
            );
            let _ = h.chat_leave(&ch.id);
            continue;
        }

        // Check join refusal on receiving channel (e.g. single-use link already used!).
        if meta.direction == "receiving" {
            if let Some(refused) = lock(&ch.notes).refused.clone() {
                if lock(failed_emitted).insert(ch.id) {
                    emit(
                        h,
                        QuickSendEvent {
                            id: ch.id,
                            direction: QuickSendDirection::Receiving,
                            file_name: meta.file_name.clone(),
                            path: meta.path.clone(),
                            size: meta.size,
                            kind: QuickSendEventKind::Failed(refused),
                        },
                    );
                }
                continue;
            }
            // If file attachment already arrived (e.g. after restart or lag), make sure download & watcher are running.
            if let Some((hash_hex, hash, _)) = first_file_attachment(&ch) {
                maybe_start_download(h, &ch, &meta, hash_hex, hash, watching, failed_emitted);
            }
        }
    }
}

async fn handle_msg(
    h: &SyncHandle,
    m: crate::chat::MessageInfo,
    watching: &Arc<Mutex<HashSet<FolderId>>>,
    failed_emitted: &Arc<Mutex<HashSet<FolderId>>>,
) {
    if m.me {
        return;
    }
    let Ok(id) = m.channel_id.parse::<FolderId>() else { return };
    let Some(ch) = h.inner.ctx.registry.channel(&id) else { return };
    let Some(meta) = lock(&ch.quick_send).clone() else { return };

    // Control JSON messages: completed / ack / cancelled.
    if m.kind == "json"
        && let Ok(ctrl) = serde_json::from_str::<ControlMsg>(&m.body)
    {
        match (meta.direction.as_str(), ctrl.quick_send.as_str()) {
            ("sending", "completed") => {
                // Verify the completion hash matches the actual offered file before acknowledging & tearing down.
                let expected_hash = first_file_attachment(&ch).map(|(h, _, _)| h);
                if expected_hash.as_deref() != Some(ctrl.hash.as_str()) {
                    return;
                }
                // Reply with ack, flush briefly, delete temp copy if any, emit Completed, and tear down tunnel!
                let ack = serde_json::to_string(&ControlMsg { quick_send: "ack".into(), hash: ctrl.hash }).unwrap_or_default();
                let _ = h.chat_send(&id, None, MessageKind::Json, &ack, None, None).await;
                tokio::time::sleep(Duration::from_millis(150)).await;
                if let Some(tmp) = &meta.temp_copy {
                    let _ = std::fs::remove_file(tmp);
                }
                emit(
                    h,
                    QuickSendEvent {
                        id,
                        direction: QuickSendDirection::Sending,
                        file_name: meta.file_name,
                        path: meta.path,
                        size: meta.size,
                        kind: QuickSendEventKind::Completed,
                    },
                );
                let _ = h.chat_leave(&id);
                return;
            }
            ("receiving", "cancelled") => {
                if lock(failed_emitted).insert(id) {
                    emit(
                        h,
                        QuickSendEvent {
                            id,
                            direction: QuickSendDirection::Receiving,
                            file_name: meta.file_name,
                            path: meta.path,
                            size: meta.size,
                            kind: QuickSendEventKind::Failed("The sender cancelled this transfer.".into()),
                        },
                    );
                }
                let _ = h.chat_leave(&id);
                return;
            }
            _ => {}
        }
    }

    // Receiving side: sender's file attachment message arrived -> trigger `files::download`!
    if meta.direction == "receiving"
        && let Some((hash_hex, hash, _)) = first_file_attachment(&ch)
    {
        maybe_start_download(h, &ch, &meta, hash_hex, hash, watching, failed_emitted);
    }
}

fn maybe_start_download(
    h: &SyncHandle,
    ch: &Arc<ChannelShared>,
    meta: &QuickSendEntry,
    hash_hex: String,
    hash: [u8; 32],
    watching: &Arc<Mutex<HashSet<FolderId>>>,
    failed_emitted: &Arc<Mutex<HashSet<FolderId>>>,
) {
    if !lock(watching).insert(ch.id) {
        return;
    }
    let h = h.clone();
    let ch = ch.clone();
    let meta = meta.clone();
    let watching = watching.clone();
    let failed_emitted = failed_emitted.clone();
    tokio::spawn(async move {
        let dest_dir = meta.path.clone();
        if let Err(e) = h.chat_file_download(Place::Channel(ch.id), &hash_hex, Some(DownloadTo::Folder(dest_dir))) {
            if lock(&failed_emitted).insert(ch.id) {
                emit(
                    &h,
                    QuickSendEvent {
                        id: ch.id,
                        direction: QuickSendDirection::Receiving,
                        file_name: meta.file_name.clone(),
                        path: meta.path.clone(),
                        size: meta.size,
                        kind: QuickSendEventKind::Failed(e.to_string()),
                    },
                );
            }
            lock(&watching).remove(&ch.id);
            return;
        }
        // Wait for `Files::finish` to complete, mark gone, or fail (zero polling: notified via `ch.files.changed`).
        loop {
            let notified = ch.files.changed.notified();
            let v = ch.files.view(&hash, false);
            match v.state {
                "downloaded" => {
                    let final_path = v.path.unwrap_or_else(|| meta.path.join(&meta.file_name));
                    // Subscribe BEFORE posting `completed` so we never miss the sender's `ack`.
                    let mut ack_rx = h.inner.ctx.quick_send_msgs.subscribe();
                    let body = serde_json::to_string(&ControlMsg {
                        quick_send: "completed".into(),
                        hash: hash_hex.clone(),
                    })
                    .unwrap_or_default();
                    let _ = h.chat_send(&ch.id, None, MessageKind::Json, &body, None, None).await;
                    let deadline = tokio::time::Instant::now() + ACK_WAIT;
                    loop {
                        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        match tokio::time::timeout(rem, ack_rx.recv()).await {
                            Ok(Ok(msg))
                                if !msg.me
                                    && msg.channel_id == ch.id.to_string()
                                    && msg.kind == "json"
                                    && serde_json::from_str::<ControlMsg>(&msg.body)
                                        .is_ok_and(|c| c.quick_send == "ack") =>
                            {
                                break;
                            }
                            Ok(Ok(_)) => continue,
                            _ => break,
                        }
                    }
                    emit(
                        &h,
                        QuickSendEvent {
                            id: ch.id,
                            direction: QuickSendDirection::Receiving,
                            file_name: meta.file_name.clone(),
                            path: final_path,
                            size: meta.size,
                            kind: QuickSendEventKind::Completed,
                        },
                    );
                    let _ = h.chat_leave(&ch.id);
                    break;
                }
                "gone" | "failed" => {
                    let msg = v.problem.unwrap_or_else(|| "The file is no longer available on the sender.".into());
                    if lock(&failed_emitted).insert(ch.id) {
                        emit(
                            &h,
                            QuickSendEvent {
                                id: ch.id,
                                direction: QuickSendDirection::Receiving,
                                file_name: meta.file_name.clone(),
                                path: meta.path.clone(),
                                size: meta.size,
                                kind: QuickSendEventKind::Failed(msg),
                            },
                        );
                    }
                    break;
                }
                _ => {}
            }
            if h.inner.ctx.registry.channel(&ch.id).is_none()
                || h.inner.stopping.load(std::sync::atomic::Ordering::Relaxed)
            {
                break;
            }
            let _ = tokio::time::timeout(Duration::from_secs(1), notified).await;
        }
        lock(&watching).remove(&ch.id);
    });
}

// MARK: SyncHandle public API

impl SyncHandle {
    /// Parses and previews a `seedwell://send/…` link without connecting or downloading.
    pub fn quick_send_inspect(&self, link: &str) -> Result<QuickSendInspect, SyncError> {
        let (parsed, size) = InviteLink::parse_send(link).map_err(|e| invalid(e.to_string()))?;
        let now = now_s();
        let expires_s = parsed.invite.expires_s;
        let expired = expires_s != 0 && now >= expires_s;
        let file_name = parsed.name.as_deref().map(safe_name).filter(|n| !n.is_empty()).unwrap_or_else(|| "file".into());
        let sender_name = parsed.reach.as_ref().map(|r| r.name.clone()).unwrap_or_default();
        let has_reach = parsed
            .reach
            .as_ref()
            .is_some_and(|r| r.addresses().next().is_some() || r.rendezvous.is_some());
        Ok(QuickSendInspect {
            id: parsed.invite.folder_id(),
            file_name,
            size,
            expires_s,
            expired,
            sender_name,
            has_reach,
        })
    }

    /// Lists all active outgoing and incoming quick single-use file transfers, newest first.
    pub fn quick_send_list(&self) -> Vec<QuickSendInfo> {
        let mut out: Vec<QuickSendInfo> = self
            .inner
            .ctx
            .registry
            .channels()
            .iter()
            .filter_map(|ch| {
                let meta = lock(&ch.quick_send).clone()?;
                Some(channel_info(self, ch, &meta))
            })
            .collect();
        out.sort_by(|a, b| b.created_s.cmp(&a.created_s).then_with(|| a.id.cmp(&b.id)));
        out
    }

    /// Subscribes to terminal quick-send events (completed, cancelled, failed, expired).
    pub fn quick_send_events(&self) -> tokio::sync::broadcast::Receiver<QuickSendEvent> {
        self.inner.ctx.quick_send_events.subscribe()
    }

    /// Looks up a persisted local receipt for a finished quick transfer by tunnel id.
    pub fn quick_send_receipt(&self, id: &FolderId) -> Option<QuickSendReceipt> {
        lock(&self.inner.ctx.quick_send_receipts).get(id).cloned()
    }

    /// Returns all persisted local receipts for finished quick transfers.
    pub fn quick_send_receipts(&self) -> HashMap<FolderId, QuickSendReceipt> {
        lock(&self.inner.ctx.quick_send_receipts).clone()
    }

    /// Looks up a recent terminal quick-send event matching `id_or_prefix` (for `send.wait`).
    pub fn quick_send_recent_event(&self, id_or_prefix: &str) -> Option<QuickSendEvent> {
        let q = id_or_prefix.trim().to_ascii_lowercase();
        if q.is_empty() {
            return None;
        }
        let recent = lock(&self.inner.ctx.quick_send_recent);
        recent
            .iter()
            .rev()
            .find(|e| e.id.to_string().to_ascii_lowercase().starts_with(&q))
            .cloned()
    }

    /// Creates a new single-use outgoing file transfer tunnel backed by a hidden channel + `Files` and a
    /// single-use `seedwell://send/…` invite link. Reads `path` in place by default; with `make_copy`, stages a
    /// temporary copy deleted automatically on completion, cancel, or expiry.
    pub async fn quick_send_create(
        &self,
        path: PathBuf,
        make_copy: bool,
        expires_secs: Option<u64>,
    ) -> Result<QuickSendInfo, SyncError> {
        if self.quick_send_list().len() >= MAX_ACTIVE {
            return Err(invalid("too many active quick transfers; cancel one first"));
        }
        let meta = std::fs::metadata(&path)
            .map_err(|e| invalid(format!("cannot open {}: {e}", path.display())))?;
        if !meta.is_file() {
            return Err(invalid(format!("{} is not a regular file", path.display())));
        }
        let raw_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .ok_or_else(|| invalid("the file path has no file name"))?;
        let file_name = safe_name(raw_name);
        let size = meta.len();

        let secret = FolderSecret::generate(&mut ring::rand::SystemRandom::new()).map_err(io::Error::other)?;
        let id = FolderId::of_public_key(secret.public_key());

        let temp_copy = if make_copy {
            let tmp_dir = self.inner.dir.join("quick-send-tmp");
            let tmp_dest = tmp_dir.join(format!("{id}.tmp"));
            let tmp_part = tmp_dir.join(format!("{id}.tmp.part"));
            let src = path.clone();
            tokio::task::spawn_blocking(move || {
                std::fs::create_dir_all(&tmp_dir)?;
                seedwell_platform::fs::copy_shared(&src, &tmp_part)?;
                std::fs::rename(&tmp_part, &tmp_dest)?;
                Ok::<PathBuf, io::Error>(tmp_dest)
            })
            .await
            .map_err(|e| SyncError::Io(io::Error::other(e)))?
            .map_err(SyncError::Io)?
            .into()
        } else {
            None
        };
        let serve_path = temp_copy.clone().unwrap_or_else(|| path.clone());

        let me = *self.inner.ctx.key.public_key();
        let now = now_s();
        let ttl = expires_secs.unwrap_or(DEFAULT_EXPIRES_SECS);
        let expires_s = if ttl == 0 { 0 } else { now.saturating_add(ttl) };

        let mut m = Membership::new(*secret.public_key());
        m.add([Statement::by_owner(
            &secret,
            Body::Grant { device: me, role: Role::Owner, serial: 1, at_s: now, invite: None },
        )]);
        crate::roles::save(&self.members_path(&id), &m)?;
        self.inner.secrets.put(&crate::roles::secret_name(&id), secret.as_bytes())?;

        let qs = QuickSendEntry {
            direction: "sending".into(),
            file_name: file_name.clone(),
            size,
            path: path.clone(),
            temp_copy: temp_copy.clone(),
            created_s: now,
            expires_s,
            peer_name: String::new(),
        };
        let entry = ChannelEntry {
            id: id.to_string(),
            channel_pk: hex(secret.public_key()),
            name: file_name.clone(),
            quick_send: Some(qs.clone()),
            ..ChannelEntry::default()
        };
        self.save_channel(entry.clone())?;
        if let Err(e) = self.open_channel(&entry).await {
            if let Some(tmp) = &temp_copy {
                let _ = std::fs::remove_file(tmp);
            }
            let _ = self.chat_leave(&id);
            return Err(e);
        }

        // Prepare, share via `Files`, and post the raw file attachment (never re-encoded).
        if let Err(e) = self.chat_send_raw_file(&id, serve_path, file_name.clone()).await {
            if let Some(tmp) = &temp_copy {
                let _ = std::fs::remove_file(tmp);
            }
            let _ = self.chat_leave(&id);
            return Err(e);
        }

        // Create single-use `seedwell://send/…` invite link (max_uses = 1, Role::ReadWrite, LinkReach).
        // Stored exclusively in secret storage (`ch.links` / `links_name`), never in plaintext `sync.toml`.
        if let Err(e) = self.make_send_invite(&id, file_name.clone(), size, expires_s) {
            if let Some(tmp) = &temp_copy {
                let _ = std::fs::remove_file(tmp);
            }
            let _ = self.chat_leave(&id);
            return Err(e);
        }

        let ch = self.inner.ctx.registry.channel(&id).ok_or(SyncError::NotFound)?;
        Ok(channel_info(self, &ch, &qs))
    }

    /// Accepts a `seedwell://send/…` single-use link, joins the hidden channel, and downloads into `dest_dir`
    /// using the existing `Files` engine.
    pub async fn quick_send_receive(&self, link: &str, dest_dir: PathBuf) -> Result<QuickSendInfo, SyncError> {
        let (parsed, size) = InviteLink::parse_send(link).map_err(|e| invalid(e.to_string()))?;
        let now = now_s();
        if parsed.invite.expired(now) {
            return Err(invalid("this transfer link has expired"));
        }
        if let Some(r) = &parsed.reach
            && r.device == self.inner.ctx.me
        {
            return Err(invalid("cannot receive a transfer created on this same device"));
        }
        let id = parsed.invite.folder_id();
        if self.inner.ctx.registry.channel(&id).is_some() {
            return Err(invalid("this transfer is already active on this device"));
        }
        if self.quick_send_list().len() >= MAX_ACTIVE {
            return Err(invalid("too many active quick transfers; cancel one first"));
        }
        if let Some(root) = &self.inner.forbidden_root
            && dest_dir.starts_with(root)
        {
            return Err(invalid("destination folder is outside the allowed test root"));
        }
        std::fs::create_dir_all(&dest_dir)
            .map_err(|e| invalid(format!("cannot use download folder {}: {e}", dest_dir.display())))?;
        if !std::fs::metadata(&dest_dir).is_ok_and(|m| m.is_dir()) {
            return Err(invalid(format!("{} is not a folder", dest_dir.display())));
        }

        let file_name = parsed
            .name
            .as_deref()
            .map(safe_name)
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "file".into());
        let sender_name = parsed.reach.as_ref().map(|r| r.name.clone()).unwrap_or_default();

        self.inner.secrets.put(&crate::roles::invite_name(&id), parsed.format_send(size).as_bytes())?;
        let qs = QuickSendEntry {
            direction: "receiving".into(),
            file_name: file_name.clone(),
            size,
            path: dest_dir,
            temp_copy: None,
            created_s: now,
            expires_s: parsed.invite.expires_s,
            peer_name: sender_name,
        };
        let entry = ChannelEntry {
            id: id.to_string(),
            channel_pk: hex(&parsed.invite.folder_pk),
            name: file_name,
            quick_send: Some(qs.clone()),
            ..ChannelEntry::default()
        };
        self.save_channel(entry.clone())?;
        self.open_channel(&entry).await?;

        let ch = self.inner.ctx.registry.channel(&id).ok_or(SyncError::NotFound)?;
        Ok(channel_info(self, &ch, &qs))
    }

    /// Cancels and removes an active or failed quick transfer, cleaning up any temp copy, partial file, and hidden
    /// channel state.
    pub fn quick_send_cancel(&self, id_or_prefix: &str) -> Result<QuickSendInfo, SyncError> {
        let q = id_or_prefix.trim().to_ascii_lowercase();
        if q.is_empty() {
            return Err(invalid("specify a transfer id"));
        }
        let matches: Vec<(Arc<ChannelShared>, QuickSendEntry)> = self
            .inner
            .ctx
            .registry
            .channels()
            .into_iter()
            .filter_map(|ch| {
                let meta = lock(&ch.quick_send).clone()?;
                ch.id.to_string().to_ascii_lowercase().starts_with(&q).then_some((ch, meta))
            })
            .collect();
        let (ch, meta) = match matches.len() {
            0 => return Err(invalid(format!("no active quick transfer matches “{id_or_prefix}”"))),
            1 => matches.into_iter().next().unwrap(),
            _ => return Err(invalid(format!("“{id_or_prefix}” matches more than one transfer; give more characters"))),
        };
        let info = channel_info(self, &ch, &meta);
        if meta.direction == "sending"
            && let Some((hash_hex, hash, _)) = first_file_attachment(&ch)
        {
            // Notify any connected receiver immediately without blocking the caller or requiring a runtime switch.
            let body = serde_json::to_string(&ControlMsg { quick_send: "cancelled".into(), hash: hash_hex }).unwrap_or_default();
            let seq = {
                let mut s = lock(&ch.settings);
                s.seq = s.seq.saturating_add(1);
                s.seq
            };
            let draft = seedwell_sync_proto::chat::Draft {
                id: crate::service::random_id(),
                seq,
                at_ms: now_s().saturating_mul(1000),
                reply_to: None,
                topic: None,
                agent: None,
                kind: MessageKind::Json,
                body: body.into_bytes(),
            };
            if let Ok(msg) = seedwell_sync_proto::chat::ChatMessage::sign(&self.inner.ctx.key, &ch.id, draft) {
                for peer in self.inner.ctx.registry.peers() {
                    if peer.chat() && peer.access(&ch.id).is_some() {
                        peer.control.send_now(seedwell_sync_proto::msg::Message::ChatMessages(
                            seedwell_sync_proto::msg::ChatMessages { channel_id: ch.id, messages: vec![msg.clone()] },
                        ));
                    }
                }
            }
            let _ = ch.files.stop_sharing(&hash);
        }
        if let Some(tmp) = &meta.temp_copy {
            let _ = std::fs::remove_file(tmp);
        }
        emit(
            self,
            QuickSendEvent {
                id: ch.id,
                direction: dir_of(&meta.direction),
                file_name: meta.file_name,
                path: meta.path,
                size: meta.size,
                kind: QuickSendEventKind::Cancelled,
            },
        );
        self.chat_leave(&ch.id)?;
        Ok(info)
    }
}
