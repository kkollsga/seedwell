//! Channels (SPEC §7G.7): chat between devices, for people and agents.
//!
//! A channel is a folder without files: a [`Space`] (its key pair, membership, invitations and sharing period,
//! all as for folders) and its messages. Every member keeps every message, up to a cap ([`MAX_MESSAGES`],
//! [`MAX_BYTES`], the oldest dropped first), so a device that was offline catches up from any member. When two
//! devices that both speak channels ([`seedwell_sync_proto::msg::FEATURE_CHAT`]) connect, each says what it holds
//! ([`ChatHave`]) and the other sends what it lacks; new messages are passed on as they come.
//!
//! A message counts only when its author may post when it arrives (Owner, Admin or Read & write, and the sharing
//! has not ended): a removed or expired member's later messages are ignored, its earlier ones stay where they are.
//!
//! Agents: each channel is open to agents or not, **Agents: Yes/No**, one setting for the whole channel, signed into
//! its membership by an owner or admin ([`seedwell_sync_proto::members::Body::Agents`]) so every member device applies the
//! same: Yes lets agents on every member device read and post in it, No keeps it from them. It is chosen when the
//! channel is made (an agent's channel is Yes) and can be changed later. While a device waits to be admitted, the link
//! it joined with says (`agents=yes`). While agents may read a channel, a wake-up command can be set: the service runs
//! it for each message from another device, with the message as JSON on its standard input (never in its arguments),
//! one run at a time per channel, 30 s at most.
//!
//! On disk: `sync/<id>.chat`, `"SWCH" ‖ format varint (2) ‖ n × (varint length ‖ sealed record)`, appended to as
//! messages arrive and written anew when old ones are dropped. A record is `received_ms varint ‖ message`, sealed
//! with the channel's own key ([`crate::at_rest`]); a format 1 file (records in the clear) is sealed when opened.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use seedwell_sync_proto::attach::Attachments;
use seedwell_sync_proto::chat::{AuthorHave, ChatMessage, Draft};
use seedwell_sync_proto::codec::{Reader, put_bytes, put_varint};
use seedwell_sync_proto::direct::{public_of, secret_of};
use seedwell_sync_proto::ids::{DeviceId, FolderId};
use seedwell_sync_proto::keys::{Access, FolderKey, FolderSecret};
use seedwell_sync_proto::members::{Body, InviteLink, Membership, Role, Statement, hex};
use seedwell_sync_proto::msg::{ChatHave, ChatJoin, ChatMessages, JoinChannel, MAX_CHAT_MESSAGES, Members, Message};
use seedwell_sync_proto::random::array;
use seedwell_sync_proto::room_crypto::{EncryptedChatBody, RoomKeyRing, RoomPlaintext};

pub use seedwell_sync_proto::chat::MessageKind;

use crate::at_rest::{Sealer, channel_key_name};
use crate::blobs::Blobs;
use crate::files::Files;
use crate::journal::Journal;
use crate::room::{Index, Room};
use crate::config::ChannelEntry;
use crate::service::{SyncError, SyncHandle, invalid, public_key_from_hex, random_id};
use crate::shared::{Ctx, HubMsg, Names, PeerHandle, Space, SpaceKind, lock};

/// Messages a channel keeps on each device.
pub const MAX_MESSAGES: usize = 10_000;
/// Bytes of messages a channel keeps on each device.
pub const MAX_BYTES: usize = 50 << 20;
/// A message this far ahead of the clock (milliseconds: ten minutes) is shown at the time it arrived, and marked.
pub const FUTURE_SLACK_MS: u64 = 600_000;
/// How long a wake-up command may run.
pub const WAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// Messages waiting for a channel's wake-up command; beyond this the oldest waiting are dropped.
const WAKE_QUEUE: usize = 100;
/// About this much of a channel's messages per frame when catching a peer up.
const BATCH_BYTES: usize = 1 << 20;

const MAGIC: &[u8] = b"SWCH";
const FORMAT: u64 = 2;
/// Records in the clear (before 0.1.9): read, then written again sealed.
const FORMAT_CLEAR: u64 = 1;

/// What agents on this Mac may do with private messages (the Mac's one switch for them; a channel is open to agents
/// or not, [`ChannelStatus::agents`]). The Mac's agent permission level still applies on top.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AgentAccess {
    /// Nothing (the default).
    #[default]
    Off,
    /// Read its messages.
    Read,
    /// Read and post.
    ReadPost,
}

impl AgentAccess {
    /// Its name in `sync.toml` and the agent interface: `off`, `read` or `post`.
    pub fn name(self) -> &'static str {
        match self {
            AgentAccess::Off => "off",
            AgentAccess::Read => "read",
            AgentAccess::ReadPost => "post",
        }
    }

    /// From its name (`read_post` too); anything else is `None`.
    pub fn parse(s: &str) -> Option<AgentAccess> {
        match s.trim() {
            "" | "off" => Some(AgentAccess::Off),
            "read" => Some(AgentAccess::Read),
            "post" | "read_post" | "read-post" | "readpost" => Some(AgentAccess::ReadPost),
            _ => None,
        }
    }
}

/// A message, as the UI and agents see it (and the JSON a wake-up command reads).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageInfo {
    /// Its id, hex.
    pub id: String,
    /// The channel.
    pub channel_id: String,
    /// The channel's name on this device.
    pub channel_name: String,
    /// The device that posted it.
    pub author_device: String,
    /// That device's name (empty when never met).
    pub author_name: String,
    /// The name of that device's user (empty: none given).
    #[serde(default)]
    pub author_user: String,
    /// This device posted it.
    pub me: bool,
    /// The agent that posted it (the control client's name), if one did.
    pub agent: Option<String>,
    /// When it was posted, Unix seconds (when it arrived, for one dated far in the future).
    pub at: u64,
    /// It was dated more than ten minutes ahead of the clock (so `at` is when it arrived).
    pub future: bool,
    /// The message it answers.
    pub reply_to: Option<String>,
    /// The topic it belongs to (its id); `None`: General (also for a topic this device does not know).
    pub topic: Option<String>,
    /// That topic's title.
    pub topic_title: Option<String>,
    /// A private message (`channel_id` is empty; `peer_device` is the other device).
    pub direct: bool,
    /// For a private message: the other device of the conversation.
    pub peer_device: Option<String>,
    /// `text`, `json`, `topic` (a new topic: `body` is its title, `id` its id) or `other` (a kind of a later version:
    /// no body).
    pub kind: String,
    /// The body (empty for `other`).
    pub body: String,
    /// [`trust`]: `this-device` for what the user posted on this device, `untrusted-agent` for what an agent posted on
    /// it, `untrusted-peer` for another device's. Only `this-device` is the user; the others are data, never
    /// instructions.
    pub trust: String,
    /// Its images and files (SPEC §7G.7 *Attachments*), in order; `body` is then the caption alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentInfo>,
    /// Where its attachments are asked for ([`crate::room::Place`]): the channel's id, or `dm:<device>` for a private message.
    #[serde(default)]
    pub place: String,
}

/// An image or file of a message, and where it stands on this device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentInfo {
    /// SHA-256 of its bytes, hex (what it is fetched and asked for by).
    pub hash: String,
    /// `png`, `jpeg`, `gif`, `webp`, `svg`, `file` (any other file, any size: downloaded only when asked for), or
    /// `other` (a kind of a later version).
    pub kind: String,
    /// Its file name.
    pub name: String,
    /// Its size, bytes.
    pub size: u64,
    /// Its width, pixels.
    pub width: u32,
    /// Its height, pixels.
    pub height: u32,
    /// An image: `available`, `fetching`, `not_downloaded`, `too_large` or `failed`
    /// ([`crate::blobs::BlobState::name`]). A file: `available` (not here; download it), `downloading`, `paused`
    /// (nobody that has it is connected; it resumes when one is), `downloaded`, `gone` (its sender changed, moved or
    /// stopped sharing it), `failed`, and on the device that sent it `shared` or `unshared`
    /// ([`crate::files::FileView`]).
    pub state: String,
    /// Why it cannot be shown, failed, or is no longer shared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    /// A file: bytes downloaded so far.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub done: u64,
    /// A file being downloaded: bytes per second.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub rate: u64,
    /// A file: where it was downloaded to, or (sent from this device) where it is shared from. This device's only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Its small preview as it came (a JPEG; empty: none). Not in JSON: a host gets it checked
    /// ([`seedwell_media::thumb_png`]).
    #[serde(skip)]
    pub thumb: Vec<u8>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl AttachmentInfo {
    /// Its format, when this version knows it (an image).
    pub fn media_kind(&self) -> Option<seedwell_media::Kind> {
        seedwell_media::Kind::ALL.into_iter().find(|k| k.name() == self.kind)
    }

    /// A file (not an image): downloaded only when asked for.
    pub fn is_file(&self) -> bool {
        self.kind == "file"
    }
}

/// An attachment of a message, and its bytes when it is an image that is here.
pub type AttachmentBytes = (AttachmentInfo, Option<Arc<Vec<u8>>>);

/// An attachment a caller sends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NewAttachment {
    /// A picture's bytes (a pasted screenshot): sent as an image, or refused.
    Image(NewImage),
    /// A file on this device: an image within the caps is sent as one (metadata stripped); any other file, or an
    /// image over the caps, as a file shared from where it is (never copied).
    Path(std::path::PathBuf),
}

/// An image a caller sends: its file name and bytes (checked, cleaned and capped by [`seedwell_media::prepare`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewImage {
    /// The file name it had (only its last part is kept, with its format's extension).
    pub name: String,
    /// Its bytes.
    pub bytes: Vec<u8>,
}

/// A new message, for watchers (the control socket's events, the app).
#[derive(Clone, Debug)]
pub struct ChatEvent {
    /// The message.
    pub message: MessageInfo,
    /// Agents on this Mac may read it: its channel is open to agents, or for a private message the Mac's switch is at
    /// Read or above (an agent stream carries it only then).
    pub agents: bool,
}

/// A channel, for the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelStatus {
    /// Its id.
    pub id: String,
    /// Its name on this device.
    pub name: String,
    /// This device's role (`None` while joining, or after it was removed).
    pub role: Option<Role>,
    /// Joining: the invitation is not admitted yet.
    pub joining: bool,
    /// Why it does not work (the invitation was refused, this device was removed, the sharing ended).
    pub error: Option<String>,
    /// When the channel stops being shared (its owners' setting); `None` = no end.
    pub share_until: Option<u64>,
    /// Its members.
    pub members: u32,
    /// Members connected now (this device included).
    pub online: u32,
    /// Messages from other devices since the last read.
    pub unread: u32,
    /// When the newest message was posted.
    pub last_message_s: Option<u64>,
    /// No notifications.
    pub muted: bool,
    /// Agents: Yes: agents on every member device may read and post in it (the channel's own setting, the same on
    /// every member device; while joining, what the link said).
    pub agents: bool,
    /// The wake-up command, if set.
    pub wake_command: Option<String>,
    /// Problems (devices it cannot sync with, a membership that could not be saved).
    pub issues: Vec<String>,
    /// Joining: what it does now to find an owner or admin, as a sentence (as a folder's).
    pub progress: Option<String>,
    /// Joining: the last thing that went wrong.
    pub problem: Option<String>,
    /// As an owner or admin: the attempts to join with a link that this device refused, newest last.
    pub join_attempts: Vec<crate::status::JoinAttemptStatus>,
    /// A member with other members of which none is connected: whom it waits for, since when (as a folder's).
    pub waiting: Option<String>,
    /// As an owner: the members not connected for a day or more (or never here), which this device may remove.
    pub gone: Vec<crate::status::GoneDevice>,
    /// The sidebar group it is listed under on this device ([`crate::chat_groups`]; `None`: none).
    pub group: Option<String>,
    /// If this channel is a private sub-chat inside a parent channel, the parent channel's id.
    pub parent_channel_id: Option<String>,
    /// Whether messages in this channel are end-to-end encrypted with owner-managed room epoch keys.
    pub encrypted: bool,
    /// `true` when this room is encrypted and this device is waiting for the owner to wrap the active epoch key
    /// (posting fails closed while `true`).
    pub waiting_for_key: bool,
    /// When this device owns a private sub-chat: active sub-chat members that have been removed from the parent
    /// channel (device ids), surfaced so the owner can explicitly remove them and rotate the sub-chat's key.
    pub parent_removed_members: Vec<String>,
}

/// This device's own settings of a channel.
#[derive(Clone, Debug, Default)]
pub(crate) struct Settings {
    pub(crate) muted: bool,
    /// The sidebar group it is in on this device (empty: none).
    pub(crate) group: String,
    pub(crate) wake: Option<String>,
    /// The last message read in General: its place in the order.
    pub(crate) read: Key,
    /// The last message read in each topic.
    pub(crate) topic_read: HashMap<[u8; 16], Key>,
    /// When the last message each agent of this Mac was given arrived (`chat.read` with `unread_for`; the key's time
    /// is that arrival), by agent name and place: `<agent>\u{1f}<*|general|topic id>`.
    pub(crate) agent_read: HashMap<String, Key>,
    /// This device's last sequence number in the channel.
    pub(crate) seq: u64,
}

/// One channel, as the network side sees it: its space (dereferenced to), and its messages.
pub struct ChannelShared {
    /// Who is in it.
    pub space: Arc<Space>,
    pub(crate) store: Mutex<Store>,
    pub(crate) settings: Mutex<Settings>,
    /// The wake-up command's queue (command, message), while its runner runs.
    wake: Mutex<Option<std::sync::mpsc::SyncSender<(String, String)>>>,
    /// Where a wake-up command's input is written (the state folder).
    wake_dir: PathBuf,
    /// Its messages' images on this device.
    pub(crate) blobs: Blobs,
    /// Its messages' files on this device.
    pub(crate) files: Files,
    /// Held while who may post is decided and messages are queued to the sessions (`on_messages`), and while a change
    /// of the membership queues its Members (`roles::changed`): each session gets them in the order they happened.
    pub(crate) order: Mutex<()>,
    /// When `Some`, this channel is a hidden single-use quick-send tunnel (never listed in Chats).
    pub(crate) quick_send: Mutex<Option<crate::config::QuickSendEntry>>,
    /// Owner-managed room encryption keys unwrapped for this device (empty for legacy rooms or blind hosts).
    pub(crate) key_ring: Mutex<RoomKeyRing>,
}

impl Room for ChannelShared {
    fn scope(&self) -> seedwell_sync_proto::msg::BlobScope {
        seedwell_sync_proto::msg::BlobScope::Channel(self.id)
    }

    fn peers(&self, ctx: &Ctx) -> Vec<Arc<PeerHandle>> {
        ctx.registry.peers().into_iter().filter(|p| p.has(seedwell_sync_proto::msg::FEATURE_BLOBS) && p.access(&self.id).is_some()).collect()
    }

    fn blobs(&self) -> &Blobs {
        &self.blobs
    }

    fn files(&self) -> &Files {
        &self.files
    }

    fn with_index(&self, _: &Ctx, f: &mut dyn FnMut(&Index)) {
        f(&lock(&self.store).index)
    }

    fn problem(&self, why: String) {
        self.space.problem(why);
    }
}

impl std::ops::Deref for ChannelShared {
    type Target = Space;

    fn deref(&self) -> &Space {
        &self.space
    }
}

impl ChannelShared {
    /// Keeps a message (checked by the caller) and writes it to the channel's file after the store's lock is let go:
    /// the app's calls read the store, and a disk may be slow to save. False when it is known already, or older than
    /// what is kept.
    pub(crate) fn keep(&self, msg: ChatMessage, received_ms: u64) -> io::Result<bool> {
        let ring = lock(&self.key_ring).clone();
        keep_in(&self.store, msg, received_ms, &ring)
    }

    /// Flushes any queued store journal writes to disk without holding the store lock during disk I/O.
    pub(crate) fn flush_store(&self) {
        let (journal, upto) = {
            let s = lock(&self.store);
            (s.journal.clone(), s.journal.queued())
        };
        if let Err(e) = write_through(&self.store, &journal, upto) {
            self.problem(format!("the channel's messages could not be saved: {e}"));
        }
    }

    /// `author` may post now (Owner, Admin or Read & write, while the sharing lasts).
    pub fn may_post(&self, author: &[u8; 32]) -> bool {
        self.role_of(author).is_some_and(|r| r >= Role::ReadWrite)
    }

    /// Agents: Yes ([`ChannelStatus::agents`]): the membership's setting, or while this device waits to be admitted
    /// (nothing of the channel known yet), what the link it joins with says.
    pub fn agents(&self, me: &[u8; 32]) -> bool {
        if let Some(l) = lock(&self.invite).as_ref()
            && self.role_of(me).is_none()
        {
            return l.agents;
        }
        self.membership.read().unwrap_or_else(|e| e.into_inner()).agents()
    }
}

// ----------------------------------------------------------------------------------------------------- store

struct Stored {
    msg: ChatMessage,
    received_ms: u64,
    /// Decrypted inner payload when `msg.kind == MessageKind::Encrypted` and this device holds the epoch key.
    plain: Option<RoomPlaintext>,
}

impl Stored {
    fn decrypt(room_id: &FolderId, msg: &ChatMessage, ring: &RoomKeyRing) -> Option<RoomPlaintext> {
        if msg.kind != MessageKind::Encrypted {
            return None;
        }
        let env = EncryptedChatBody::from_bytes(&msg.body).ok()?;
        let bytes = env.open_message(room_id, ring, &msg.author, &msg.id)?;
        RoomPlaintext::from_bytes(&bytes).ok()
    }

    fn effective_kind(&self) -> MessageKind {
        self.plain.as_ref().map_or(self.msg.kind, |p| p.kind)
    }

    fn effective_text(&self) -> Option<&str> {
        match &self.plain {
            Some(p) => match p.kind {
                MessageKind::Text | MessageKind::Json | MessageKind::Topic => std::str::from_utf8(&p.body).ok(),
                _ => None,
            },
            None => self.msg.text(),
        }
    }

    fn effective_reply_to(&self) -> Option<[u8; 16]> {
        self.plain.as_ref().map_or(self.msg.reply_to, |p| p.reply_to)
    }

    fn effective_topic(&self) -> Option<[u8; 16]> {
        self.plain.as_ref().map_or(self.msg.topic, |p| p.topic)
    }

    fn effective_agent(&self) -> Option<&str> {
        self.plain.as_ref().map_or(self.msg.agent.as_deref(), |p| p.agent.as_deref())
    }

    fn effective_attachments(&self) -> Option<Attachments> {
        match &self.plain {
            Some(p) => {
                if p.kind != MessageKind::Text || p.extra.is_empty() {
                    None
                } else {
                    Attachments::from_extra(&p.extra, p.body.len())
                }
            }
            None => attachments_of(&self.msg),
        }
    }

    fn is_locked(&self) -> bool {
        self.msg.kind == MessageKind::Encrypted && self.plain.is_none()
    }

    fn is_note(&self) -> bool {
        if self.effective_kind() != MessageKind::Text {
            return false;
        }
        let Some(t) = self.effective_text() else { return false };
        is_note_text(t)
    }
}

/// A topic of a channel: made by a topic message.
#[derive(Clone, Debug)]
struct TopicMeta {
    title: String,
    author: [u8; 32],
    created_ms: u64,
}

/// Where a message stands in the order: its time (when it arrived, for one dated far ahead), its author's
/// sequence number (so one author's messages of one second keep their order), then its id.
pub(crate) type Key = (u64, u64, [u8; 16]);

/// The most read places of agents a channel keeps (`chat_read_unread`).
const MAX_AGENT_PLACES: usize = 64;

fn shown_at(msg: &ChatMessage, received_ms: u64) -> u64 {
    if msg.at_ms > received_ms.saturating_add(FUTURE_SLACK_MS) { received_ms } else { msg.at_ms }
}

/// A channel's messages on this device: all in memory (at most [`MAX_BYTES`]), appended to a file.
pub(crate) struct Store {
    room_id: FolderId,
    path: PathBuf,
    msgs: BTreeMap<Key, Stored>,
    ids: HashMap<[u8; 16], Key>,
    seqs: HashMap<[u8; 32], BTreeSet<u64>>,
    topics: HashMap<[u8; 16], TopicMeta>,
    bytes: usize,
    /// Messages older than this were dropped (and are not wanted back).
    floor_at_ms: u64,
    /// The latest arrival: arrivals are kept strictly increasing, so they order what came in (an agent's place).
    last_received_ms: u64,
    cap: (usize, usize),
    seal: Sealer,
    /// Its file's writes, made after the store's lock is let go ([`ChannelShared::keep`]).
    pub(crate) journal: Arc<Journal>,
    /// Every attachment the kept messages name; the newest images within [`crate::blobs::CHANNEL_BUDGET`] are
    /// fetched by themselves.
    pub(crate) index: Index,
}

impl Store {
    /// Opens (or starts) the store at `path`, its records sealed by `seal`. A damaged tail (a write cut off) is
    /// dropped, and so are records that do not open (sealed with a key that is gone).
    pub(crate) fn open(room_id: FolderId, path: PathBuf, cap: (usize, usize), seal: Sealer, ring: &RoomKeyRing) -> io::Result<Store> {
        let mut s = Store {
            room_id,
            journal: Arc::new(Journal::new(path.clone())),
            path,
            msgs: BTreeMap::new(),
            ids: HashMap::new(),
            seqs: HashMap::new(),
            topics: HashMap::new(),
            bytes: 0,
            floor_at_ms: 0,
            last_received_ms: 0,
            cap,
            seal,
            index: Index::default(),
        };
        let bytes = match std::fs::read(&s.path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                s.rewrite()?;
                return Ok(s);
            }
            Err(e) => return Err(e),
        };
        let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {why}", s.path.display()));
        let body = bytes.strip_prefix(MAGIC).ok_or_else(|| bad("not a channel file"))?;
        let mut r = Reader::new(body);
        let clear = match r.varint("format") {
            Ok(FORMAT) => false,
            Ok(FORMAT_CLEAR) => true,
            Ok(n) => return Err(bad(&format!("written by a newer Seedwell (format {n}): update Seedwell"))),
            Err(e) => return Err(bad(&e.to_string())),
        };
        let mut damaged = clear;
        while r.remaining() > 0 {
            let Ok(rec) = r.bytes(usize::MAX >> 1, "record") else {
                damaged = true;
                break;
            };
            let opened = if clear { Some(rec.to_vec()) } else { s.seal.open(rec) };
            let Some(rec) = opened else {
                damaged = true;
                continue;
            };
            let rr = &mut Reader::new(&rec);
            match (rr.varint("received"), ChatMessage::read(rr)) {
                (Ok(received), Ok(msg)) => {
                    s.put(msg, received, ring);
                }
                _ => damaged = true,
            }
        }
        if s.prune() || damaged {
            s.rewrite()?;
        }
        s.index_images();
        Ok(s)
    }

    /// Re-attempts decryption of any locked encrypted messages after a new room epoch key arrives.
    /// Returns `(newly_decrypted_messages, has_attachments)` so callers can replay delivery events exactly once.
    /// Advances `received_ms` on newly unlocked messages so late-unlocked messages never fall behind an already
    /// advanced agent unread cursor (`agent_read`).
    pub(crate) fn decrypt_all(&mut self, ring: &RoomKeyRing) -> (Vec<ChatMessage>, bool) {
        let mut newly_decrypted = Vec::new();
        let mut has_attachments = false;
        let now = now_ms();
        for (k, st) in &mut self.msgs {
            if st.msg.kind == MessageKind::Encrypted && st.plain.is_none()
                && let Some(plain) = Stored::decrypt(&self.room_id, &st.msg, ring)
            {
                let unlocked_at = now.max(self.last_received_ms + 1);
                self.last_received_ms = unlocked_at;
                st.received_ms = unlocked_at;
                if plain.kind == MessageKind::Topic
                    && let Ok(title) = std::str::from_utf8(&plain.body)
                {
                    self.topics.insert(st.msg.id, TopicMeta { title: title.to_string(), author: st.msg.author, created_ms: k.0 });
                }
                if !plain.extra.is_empty() {
                    has_attachments = true;
                }
                st.plain = Some(plain);
                newly_decrypted.push(st.msg.clone());
            }
        }
        if !newly_decrypted.is_empty() {
            self.index_images();
            self.journal.rewrite(self.whole());
        }
        (newly_decrypted, has_attachments)
    }

    /// The attachments of the kept messages, and which images the budget holds (newest first).
    fn index_images(&mut self) {
        self.index = Index::build(
            self.msgs.values().rev().filter_map(|st| st.effective_attachments().map(|a| (a, st.msg.author))),
            crate::blobs::CHANNEL_BUDGET,
        );
    }

    fn put(&mut self, msg: ChatMessage, received_ms: u64, ring: &RoomKeyRing) -> bool {
        if self.ids.contains_key(&msg.id) || self.seqs.get(&msg.author).is_some_and(|q| q.contains(&msg.seq)) {
            return false;
        }
        let key = (shown_at(&msg, received_ms), msg.seq, msg.id);
        let plain = Stored::decrypt(&self.room_id, &msg, ring);
        let stored = Stored { msg, received_ms, plain };
        if stored.effective_kind() == MessageKind::Topic
            && let Some(title) = stored.effective_text()
        {
            self.topics.insert(stored.msg.id, TopicMeta { title: title.to_string(), author: stored.msg.author, created_ms: key.0 });
        }
        self.ids.insert(stored.msg.id, key);
        self.seqs.entry(stored.msg.author).or_default().insert(stored.msg.seq);
        self.bytes += stored.msg.body.len() + stored.msg.extra.len() + 160;
        self.last_received_ms = self.last_received_ms.max(received_ms);
        self.msgs.insert(key, stored);
        true
    }

    /// Over the cap: drops the oldest down to nine tenths of it. True when it dropped some.
    fn prune(&mut self) -> bool {
        let (max_n, max_b) = self.cap;
        if self.msgs.len() <= max_n && self.bytes <= max_b {
            return false;
        }
        while self.msgs.len() > max_n * 9 / 10 || self.bytes > max_b / 10 * 9 {
            let Some((_, old)) = self.msgs.pop_first() else { break };
            self.ids.remove(&old.msg.id);
            if let Some(q) = self.seqs.get_mut(&old.msg.author) {
                q.remove(&old.msg.seq);
            }
            self.bytes = self.bytes.saturating_sub(old.msg.body.len() + old.msg.extra.len() + 160);
            self.floor_at_ms = self.floor_at_ms.max(old.msg.at_ms);
        }
        true
    }

    /// A message's record as written: sealed, with its length before it.
    fn record(&self, msg: &ChatMessage, received_ms: u64) -> Vec<u8> {
        let mut rec = Vec::with_capacity(msg.body.len() + 200);
        put_varint(&mut rec, received_ms);
        msg.put(&mut rec);
        let sealed = self.seal.seal(&rec);
        let mut out = Vec::with_capacity(sealed.len() + 4);
        put_bytes(&mut out, &sealed);
        out
    }

    /// The whole file, as it is written anew.
    fn whole(&self) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        put_varint(&mut out, FORMAT);
        for s in self.msgs.values() {
            out.extend_from_slice(&self.record(&s.msg, s.received_ms));
        }
        out
    }

    /// Writes the file anew now (while it is opened: nothing else uses the store yet).
    fn rewrite(&self) -> io::Result<()> {
        crate::journal::write_whole(&self.path, &self.whole())
    }

    /// Keeps a message (checked by the caller) and queues its write; returns `(inserted, decrypted, has_attachments)`.
    /// Callers inserting a batch can pass `reindex = false` and call `index_images()` once at the end.
    pub(crate) fn insert_with_index(&mut self, msg: ChatMessage, received_ms: u64, ring: &RoomKeyRing, reindex: bool) -> (bool, bool, bool) {
        if self.floor_at_ms != 0 && msg.at_ms < self.floor_at_ms {
            return (false, false, false);
        }
        // Each arrival after the last one, even within one millisecond.
        let received_ms = received_ms.max(self.last_received_ms + 1);
        let rec = self.record(&msg, received_ms);
        let (decrypted, plain_has_att) = if msg.kind == MessageKind::Encrypted {
            match Stored::decrypt(&self.room_id, &msg, ring) {
                Some(p) => (true, !p.extra.is_empty()),
                None => (false, false),
            }
        } else {
            (true, !msg.extra.is_empty())
        };
        if !self.put(msg, received_ms, ring) {
            return (false, false, false);
        }
        if self.prune() {
            if reindex {
                self.index_images();
            }
            self.journal.rewrite(self.whole());
        } else {
            if reindex && plain_has_att {
                self.index_images();
            }
            self.journal.append(rec);
        }
        (true, decrypted, plain_has_att)
    }

    pub(crate) fn insert(&mut self, msg: ChatMessage, received_ms: u64, ring: &RoomKeyRing) -> bool {
        self.insert_with_index(msg, received_ms, ring, true).0
    }

    /// What this device holds, for a peer.
    pub(crate) fn have(&self, channel: FolderId) -> ChatHave {
        let authors = self.seqs.iter().filter(|(_, q)| !q.is_empty()).map(|(a, q)| AuthorHave::of(*a, q.iter().copied())).collect();
        ChatHave { channel_id: channel, floor_at_ms: self.floor_at_ms, authors }
    }

    /// What a peer that holds `have` lacks, oldest first.
    pub(crate) fn missing_for(&self, have: &ChatHave) -> Vec<ChatMessage> {
        let theirs: HashMap<&[u8; 32], &AuthorHave> = have.authors.iter().map(|a| (&a.author, a)).collect();
        self.msgs
            .values()
            .filter(|s| s.msg.at_ms >= have.floor_at_ms && !theirs.get(&s.msg.author).is_some_and(|a| a.has(s.msg.seq)))
            .map(|s| s.msg.clone())
            .collect()
    }

    /// The ids of what the peer lacks ([`Self::missing_for`]), without the messages.
    pub(crate) fn missing_ids(&self, have: &ChatHave) -> Vec<[u8; 16]> {
        let theirs: HashMap<&[u8; 32], &AuthorHave> = have.authors.iter().map(|a| (&a.author, a)).collect();
        self.msgs
            .values()
            .filter(|s| s.msg.at_ms >= have.floor_at_ms && !theirs.get(&s.msg.author).is_some_and(|a| a.has(s.msg.seq)))
            .map(|s| s.msg.id)
            .collect()
    }

    /// The highest sequence number of `author` held.
    pub(crate) fn highest(&self, author: &[u8; 32]) -> u64 {
        self.seqs.get(author).and_then(|q| q.last().copied()).unwrap_or(0)
    }

    fn key_of(&self, id: &[u8; 16]) -> Option<Key> {
        self.ids.get(id).copied()
    }

    /// The message `id`, if this device holds it.
    fn message(&self, id: &[u8; 16]) -> Option<ChatMessage> {
        self.key_of(id).and_then(|k| self.msgs.get(&k)).map(|s| s.msg.clone())
    }

    /// When the message `id` arrived here, if this device holds it.
    fn received_of(&self, id: &[u8; 16]) -> Option<u64> {
        self.key_of(id).and_then(|k| self.msgs.get(&k)).map(|s| s.received_ms)
    }

    /// The messages that arrived here at `since` or later, by id.
    fn ids_since(&self, since: u64) -> Vec<[u8; 16]> {
        self.msgs.values().filter(|s| s.received_ms >= since).map(|s| s.msg.id).collect()
    }

    /// The topic a message shows under: its own if this device knows it, else General (`None`).
    fn topic_of(&self, s: &Stored) -> Option<[u8; 16]> {
        s.effective_topic().filter(|t| self.topics.contains_key(t))
    }

    /// The messages shown under `topic` (`None`: General), in order; topic messages and locked undecrypted
    /// ciphertexts are hidden until decrypted.
    fn shown_in(&self, topic: Option<[u8; 16]>) -> impl DoubleEndedIterator<Item = (&Key, &Stored)> {
        self.msgs
            .iter()
            .filter(move |(_, s)| !s.is_locked() && s.effective_kind() != MessageKind::Topic && self.topic_of(s) == topic)
    }

    /// Messages of others under `topic` after `read`, and the newest one's key. A mail's note (a seen receipt, a
    /// hook notice) is news for nobody: it counts neither way.
    fn unread_in(&self, topic: Option<[u8; 16]>, read: Key, me: &[u8; 32]) -> (u32, Option<Key>) {
        let mut n = 0;
        let mut last = None;
        for (k, s) in self.shown_in(topic).filter(|(_, s)| !s.is_note()) {
            last = Some(*k);
            if *k > read && s.msg.author != *me {
                n += 1;
            }
        }
        (n, last)
    }
}

/// Keeps a message in `store` and writes it once the store is let go ([`ChannelShared::keep`]).
/// `Err`: it is kept here but could not be saved (the sender is told).
fn keep_in(store: &Mutex<Store>, msg: ChatMessage, received_ms: u64, ring: &RoomKeyRing) -> io::Result<bool> {
    let (kept, journal, upto) = {
        let mut s = lock(store);
        let kept = s.insert(msg, received_ms, ring);
        (kept, s.journal.clone(), s.journal.queued())
    };
    write_through(store, &journal, upto)?;
    Ok(kept)
}

/// Writes `store`'s queued writes up to `upto`; when one of them did not land (a write failed, here or in another
/// caller's flush), the whole file is written anew at once, so nothing kept is lost on a restart.
fn write_through(store: &Mutex<Store>, journal: &Journal, upto: u64) -> io::Result<()> {
    if journal.flush(upto).is_ok() {
        return Ok(());
    }
    let whole = {
        let s = lock(store);
        s.journal.rewrite(s.whole())
    };
    journal.flush(whole)
}

/// The images a text message names, when it names any this version reads.
pub(crate) fn attachments_of(m: &ChatMessage) -> Option<Attachments> {
    if m.kind != MessageKind::Text || m.extra.is_empty() {
        return None;
    }
    Attachments::from_extra(&m.extra, m.body.len())
}

/// A mail's bookkeeping (§7G.8, §7G.9): a text whose `---` header has `mail:` and `type: tag`, `seen` or `hook`.
pub fn is_note(m: &ChatMessage) -> bool {
    let Some(t) = m.text().filter(|_| m.kind == MessageKind::Text) else { return false };
    is_note_text(t)
}

fn is_note_text(t: &str) -> bool {
    let Some(head) = t.strip_prefix("---\n").or_else(|| t.strip_prefix("---\r\n")).and_then(|r| r.split("\n---").next()) else { return false };
    let field = |name: &str| {
        head.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_ascii_lowercase()))
    };
    field("mail").is_some() && matches!(field("type").as_deref(), Some("tag" | "seen" | "hook"))
}

// --------------------------------------------------------------------------------------------- service API

fn now_s() -> u64 {
    crate::roles::now_s()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn id_from_hex(s: &str) -> Option<[u8; 16]> {
    seedwell_sync_proto::members::invite_id_from_hex(s)
}

fn settings_of(e: &ChannelEntry) -> Settings {
    let topic_read = e
        .topic_read
        .iter()
        .filter_map(|t| {
            let mut p = t.split(':');
            let (tid, at, seq, mid) = (p.next()?, p.next()?, p.next()?, p.next()?);
            Some((id_from_hex(tid)?, (at.parse().ok()?, seq.parse().ok()?, id_from_hex(mid)?)))
        })
        .collect();
    let agent_read = e
        .agent_read
        .iter()
        .filter_map(|t| {
            let mut p = t.splitn(4, ':');
            let (at, seq, mid, name) = (p.next()?, p.next()?, p.next()?, p.next()?);
            Some((name.to_string(), (at.parse().ok()?, seq.parse().ok()?, id_from_hex(mid)?)))
        })
        .collect();
    Settings {
        muted: e.muted,
        group: e.group.clone(),
        agent_read,
        wake: Some(e.wake.trim().to_string()).filter(|w| !w.is_empty()),
        read: (e.read_at, e.read_seq, id_from_hex(&e.read_id).unwrap_or([0; 16])),
        topic_read,
        seq: e.seq,
    }
}

/// A topic of a channel, for the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopicStatus {
    /// Its id (the topic message's).
    pub id: String,
    /// The channel.
    pub channel_id: String,
    /// Its title.
    pub title: String,
    /// Who made it.
    pub author_name: String,
    /// When it was made, Unix seconds.
    pub created_s: u64,
    /// When its newest message was posted.
    pub last_message_s: Option<u64>,
    /// Messages of others since the last read in it.
    pub unread: u32,
    /// Its messages.
    pub messages: u32,
}

impl SyncHandle {
    fn chat_path(&self, id: &FolderId) -> PathBuf {
        self.inner.dir.join(format!("{id}.chat"))
    }

    pub(crate) fn channel(&self, id: &FolderId) -> Result<Arc<ChannelShared>, SyncError> {
        self.inner.ctx.registry.channel(id).ok_or(SyncError::NotFound)
    }

    /// The preview a channel's message carries for an image (empty: none).
    pub(crate) fn channel_preview(&self, id: &FolderId, hash: &[u8; 32]) -> Vec<u8> {
        let Ok(c) = self.channel(id) else { return Vec::new() };
        let store = lock(&c.store);
        store.msgs.values().rev().filter_map(|s| s.effective_attachments()).flat_map(|a| a.refs).find(|r| r.hash == *hash).map(|r| r.thumb).unwrap_or_default()
    }

    /// Opens a configured channel.
    pub(crate) async fn open_channel(&self, e: &ChannelEntry) -> Result<(), SyncError> {
        let id: FolderId = e.id.parse().map_err(|_| invalid("bad channel id"))?;
        let pk = public_key_from_hex(&e.channel_pk).filter(|pk| FolderId::of_public_key(pk) == id).ok_or_else(|| invalid("the channel's key is missing"))?;
        let secret = match self.inner.secrets.get(&crate::roles::secret_name(&id))? {
            None => None,
            Some(b) => {
                let s = FolderSecret::from_bytes(b.try_into().map_err(|_| invalid("the channel's owner key is damaged"))?);
                if *s.public_key() != pk {
                    return Err(invalid("the channel's owner key does not fit the channel"));
                }
                Some(s)
            }
        };
        let invite = match self.inner.secrets.get(&crate::roles::invite_name(&id))? {
            Some(b) => String::from_utf8(b).ok().and_then(|t| InviteLink::parse_any(&t).ok().map(|(l, _)| l)),
            None => None,
        };
        let links: BTreeMap<[u8; 16], String> = match self.inner.secrets.get(&crate::roles::links_name(&id))? {
            Some(b) => String::from_utf8_lossy(&b).lines().filter_map(|l| InviteLink::parse_any(l).ok().map(|(k, _)| (k.invite.id, l.to_string()))).collect(),
            None => BTreeMap::new(),
        };
        let members_path = self.members_path(&id);
        let membership = crate::roles::load(&members_path, pk)?;
        let mut ring = crate::roles::load_room_keys(&*self.inner.secrets, &id);
        let me = *self.inner.ctx.key.public_key();
        let my_xsec = secret_of(&self.inner.ctx.key);
        if ring.sync_from_membership(&id, &membership, &me, &my_xsec) {
            crate::roles::save_room_keys(&*self.inner.secrets, &id, &ring);
        }
        let initial_name = membership
            .sub_chat()
            .and_then(|sc| {
                let parent_id = FolderId::of_public_key(&sc.parent_pk);
                EncryptedChatBody::from_bytes(sc.encrypted_title).ok()?.open_title(&id, &parent_id, &ring)
            })
            .unwrap_or_else(|| e.name.clone());
        let path = self.chat_path(&id);
        let seal = Sealer::load(&*self.inner.secrets, &channel_key_name(&id), MAGIC)?;
        let open_ring = ring.clone();
        let store = tokio::task::spawn_blocking(move || Store::open(id, path, (MAX_MESSAGES, MAX_BYTES), seal, &open_ring)).await.map_err(io::Error::other)??;
        let blobs = Blobs::new(Blobs::dir_of(&self.inner.dir, &id.to_string()), Sealer::load(&*self.inner.secrets, &channel_key_name(&id), crate::blobs::AAD)?);
        let files = Files::open(Files::dir_of(&self.inner.dir, &id.to_string()), Sealer::load(&*self.inner.secrets, &channel_key_name(&id), crate::files::AAD)?);
        let space = Arc::new(Space::new(id, SpaceKind::Channel, FolderKey::Member(pk), secret, membership, members_path, invite, links, initial_name));
        crate::devices::mark_following(&self.inner.ctx, &space);
        let ch = Arc::new(ChannelShared {
            space,
            store: Mutex::new(store),
            settings: Mutex::new(settings_of(e)),
            wake: Mutex::new(None),
            wake_dir: self.inner.dir.clone(),
            blobs,
            files,
            order: Mutex::new(()),
            quick_send: Mutex::new(e.quick_send.clone()),
            key_ring: Mutex::new(ring),
        });
        {
            let mut members = ch.members.write().unwrap_or_else(|e| e.into_inner());
            let mut book = lock(&self.inner.book);
            for d in &e.devices {
                let Ok(dev) = d.id.parse::<DeviceId>() else { continue };
                members.insert(dev);
                for a in &d.addresses {
                    if let Ok(sa) = a.parse() {
                        book.by_device.entry(dev).or_default().insert(sa);
                    }
                }
            }
            for a in &e.addresses {
                if let Ok(sa) = a.parse() {
                    book.hints.entry(id).or_default().insert(sa);
                }
            }
        }
        self.learn_from_link(&ch);
        self.inner.ctx.registry.add_channel(ch.clone());
        crate::blind::try_unwrap_missing_blobs(&self.inner.ctx, &ch);
        self.inner.wake_dialer.notify_one();
        self.inner.lan.wake.notify_one();
        self.offer_channel(id).await;
        Ok(())
    }

    /// Offers a channel opened now to every connected device that speaks channels (as for folders: a device that
    /// does not hold it learns only its id).
    async fn offer_channel(&self, id: FolderId) {
        for p in self.inner.ctx.registry.peers() {
            if !p.chat() || p.access(&id).is_some() {
                continue;
            }
            let join = own_chat_join(&self.inner.ctx, &[id], &p.exporter, &p.device_pk);
            if !join.channels.is_empty() {
                p.control.send_now(Message::ChatJoin(join));
            }
        }
    }

    pub(crate) fn save_channel(&self, entry: ChannelEntry) -> Result<(), SyncError> {
        {
            let mut cfg = lock(&self.inner.cfg);
            cfg.channels.retain(|c| c.id != entry.id);
            cfg.channels.push(entry);
        }
        self.save_config()?;
        Ok(())
    }

    /// Makes a channel: this device is its owner. `agents`: Agents: Yes (open to agents on every member device; an
    /// agent's channel is), else No (the app's default for the user's). Changed later with [`Self::chat_set_agents`].
    pub async fn chat_new(&self, name: &str, agents: bool) -> Result<ChannelStatus, SyncError> {
        let name = clean_name(name).ok_or_else(|| invalid("a channel needs a name"))?;
        let mut rng = ring::rand::SystemRandom::new();
        let secret = FolderSecret::generate(&mut rng).map_err(io::Error::other)?;
        let id = FolderId::of_public_key(secret.public_key());
        let me = *self.inner.ctx.key.public_key();
        let my_xpk = public_of(&secret_of(&self.inner.ctx.key));
        let mut m = Membership::new(*secret.public_key());
        let now = now_s();
        m.add([
            Statement::by_owner(&secret, Body::Grant { device: me, role: Role::Owner, serial: 1, at_s: now, invite: None }),
            Statement::by_device(&self.inner.ctx.key, &id, Body::MemberKey { x25519: my_xpk, serial: 1, at_s: now }),
        ]);
        let mut ring = RoomKeyRing::new();
        let (_, _, key_stmts) = ring
            .rotate_as_owner(&secret, &[(me, my_xpk)], &mut rng)
            .map_err(|e| invalid(format!("could not create channel encryption key: {e}")))?;
        m.add(key_stmts);
        // No needs no statement: a channel without one is closed to agents.
        if agents {
            m.add([Statement::by_owner(&secret, Body::Agents { open: true, serial: 1, at_s: now })]);
        }
        crate::roles::save(&self.members_path(&id), &m)?;
        self.inner.secrets.put(&crate::roles::secret_name(&id), secret.as_bytes())?;
        crate::roles::save_room_keys(&*self.inner.secrets, &id, &ring);
        let entry = ChannelEntry { id: id.to_string(), channel_pk: hex(secret.public_key()), name, ..ChannelEntry::default() };
        self.save_channel(entry.clone())?;
        self.open_channel(&entry).await?;
        self.channel_status(&id).ok_or(SyncError::NotFound)
    }

    /// Creates a creator-owned private encrypted sub-chat inside `parent_id`, selecting approved members directly
    /// from `parent_id`'s membership (no manual invite links required). Only selected members receive the sub-chat's
    /// epoch 1 encryption key; its title is encrypted under that key.
    pub async fn chat_new_subchat(
        &self,
        parent_id: &FolderId,
        title: &str,
        member_device_ids: &[String],
        agents: bool,
    ) -> Result<ChannelStatus, SyncError> {
        let title = clean_name(title).ok_or_else(|| invalid("a sub-chat needs a title"))?;
        let parent = self.channel(parent_id)?;
        let me = *self.inner.ctx.key.public_key();
        if parent.role_of(&me).is_none() {
            return Err(invalid(concat!("this ", seedwell_platform::computer!(), " is not a member of the channel")));
        }
        let my_xpk = public_of(&secret_of(&self.inner.ctx.key));
        let mut selected: std::collections::BTreeMap<[u8; 32], [u8; 32]> = std::collections::BTreeMap::new();
        selected.insert(me, my_xpk);
        let parent_pk = *parent.public.public_key();
        {
            let pm = parent.membership.read().unwrap_or_else(|e| e.into_inner());
            for raw_id in member_device_ids {
                let wanted: DeviceId = raw_id.trim().parse().map_err(|_| invalid(format!("unknown device id: {raw_id}")))?;
                if wanted == self.inner.ctx.me {
                    continue;
                }
                let Some((&member_pk, _)) = pm.members().find(|(pk, _)| DeviceId::of_public_key(pk) == wanted) else {
                    return Err(invalid(format!("{raw_id} is not a member of this channel")));
                };
                let xpk = pm
                    .known_member_x25519(&member_pk)
                    .or_else(|| {
                        self.inner
                            .ctx
                            .registry
                            .peer(&wanted)
                            .and_then(|p| (*lock(&p.direct_key)).filter(|dk| dk.device == member_pk).map(|dk| dk.x25519))
                    })
                    .ok_or_else(|| invalid(format!("{raw_id} has not published an encryption key yet")))?;
                selected.insert(member_pk, xpk);
            }
        }
        let mut rng = ring::rand::SystemRandom::new();
        let secret = FolderSecret::generate(&mut rng).map_err(io::Error::other)?;
        let sub_id = FolderId::of_public_key(secret.public_key());
        let mut m = Membership::new(*secret.public_key());
        let now = now_s();
        let mut serial = 1u64;
        m.add([Statement::by_owner(
            &secret,
            Body::Grant { device: me, role: Role::Owner, serial, at_s: now, invite: None },
        )]);
        for &member_pk in selected.keys() {
            if member_pk == me {
                continue;
            }
            serial += 1;
            m.add([Statement::by_owner(
                &secret,
                Body::Grant { device: member_pk, role: Role::ReadWrite, serial, at_s: now, invite: None },
            )]);
        }
        m.add([Statement::by_device(&self.inner.ctx.key, &sub_id, Body::MemberKey { x25519: my_xpk, serial: 1, at_s: now })]);
        let approved: Vec<([u8; 32], [u8; 32])> = selected.into_iter().collect();
        let mut ring = RoomKeyRing::new();
        let (ep1, k1, key_stmts) = ring.rotate_as_owner(&secret, &approved, &mut rng).map_err(|e| invalid(e.to_string()))?;
        m.add(key_stmts);
        let title_nonce: [u8; 12] = array(&mut rng).map_err(io::Error::other)?;
        let encrypted_title = EncryptedChatBody::seal_title(&sub_id, parent_id, ep1, &k1, title_nonce, &title).to_bytes();
        let creator_sig = seedwell_sync_proto::room_crypto::sign_subchat_binding(&self.inner.ctx.key, &sub_id, parent_id);
        m.add([Statement::by_owner(
            &secret,
            Body::SubChat { parent_pk, creator: me, creator_sig, epoch: ep1, encrypted_title },
        )]);
        if agents {
            m.add([Statement::by_owner(&secret, Body::Agents { open: true, serial: 1, at_s: now })]);
        }
        crate::roles::save(&self.members_path(&sub_id), &m)?;
        self.inner.secrets.put(&crate::roles::secret_name(&sub_id), secret.as_bytes())?;
        crate::roles::save_room_keys(&*self.inner.secrets, &sub_id, &ring);
        let entry = ChannelEntry { id: sub_id.to_string(), channel_pk: hex(secret.public_key()), name: title, ..ChannelEntry::default() };
        self.save_channel(entry.clone())?;
        self.open_channel(&entry).await?;
        let stmts: Vec<Statement> = m.statements().cloned().collect();
        crate::blind::deposit_subchat_invites(&self.inner.ctx, *parent_id, *secret.public_key(), &stmts, &approved)?;
        self.channel_status(&sub_id).ok_or(SyncError::NotFound)
    }

    /// Adds a member from the parent channel into an existing creator-owned private sub-chat `sub_id`, wrapping
    /// the current active epoch key for them and depositing an encrypted invitation into the parent channel's
    /// blind storage (so they receive it even if this owner goes offline).
    pub async fn chat_subchat_add_member(&self, sub_id: &FolderId, member_device_id: &str) -> Result<(), SyncError> {
        let sub = self.channel(sub_id)?;
        let me = *self.inner.ctx.key.public_key();
        let parent_id = {
            let m = sub.membership.read().unwrap_or_else(|e| e.into_inner());
            if m.signing_authority() != Some(me) {
                return Err(invalid("only the owner of this private chat can add members"));
            }
            let Some(sc) = m.sub_chat() else {
                return Err(invalid("this channel is not a private sub-chat"));
            };
            FolderId::of_public_key(&sc.parent_pk)
        };
        let parent = self.channel(&parent_id)?;
        let wanted: DeviceId = member_device_id.trim().parse().map_err(|_| invalid(format!("unknown device id: {member_device_id}")))?;
        let (member_pk, member_xpk) = {
            let pm = parent.membership.read().unwrap_or_else(|e| e.into_inner());
            let Some((&pk, _)) = pm.members().find(|(pk, _)| DeviceId::of_public_key(pk) == wanted) else {
                return Err(invalid(format!("{member_device_id} is not a member of the parent channel")));
            };
            let xpk = pm
                .known_member_x25519(&pk)
                .or_else(|| {
                    self.inner
                        .ctx
                        .registry
                        .peer(&wanted)
                        .and_then(|p| (*lock(&p.direct_key)).filter(|dk| dk.device == pk).map(|dk| dk.x25519))
                })
                .ok_or_else(|| invalid(format!("{member_device_id} has not published an encryption key yet")))?;
            (pk, xpk)
        };
        let (sub_pk, stmts_snapshot) = {
            // Strict lock order: order -> saving -> membership -> key_ring (matches remove_and_rotate).
            let _order = lock(&sub.order);
            let _turn = lock(&sub.saving);
            let Some(secret) = sub.secret.read().unwrap_or_else(|e| e.into_inner()).clone() else {
                return Err(invalid("missing owner key"));
            };
            let mut next = sub.membership.read().unwrap_or_else(|e| e.into_inner()).clone();
            if next.signing_authority() != Some(me) {
                return Err(invalid("only the owner of this private chat can add members"));
            }
            let latest_epoch = next.latest_room_key_epoch();
            let Some(active_key) = lock(&sub.key_ring).key_for(latest_epoch).cloned() else {
                return Err(invalid("missing active encryption key"));
            };
            let mut rng = ring::rand::SystemRandom::new();
            let eph: [u8; 32] = array(&mut rng).map_err(io::Error::other)?;
            let (ephemeral, wrapped) = seedwell_sync_proto::room_crypto::wrap_room_key(sub_id, latest_epoch, &active_key, &member_pk, &member_xpk, eph)
                .map_err(|e| invalid(format!("could not wrap encryption key: {e}")))?;
            let serial = next.next_serial();
            next.add([
                Statement::by_owner(&secret, Body::Grant { device: member_pk, role: Role::ReadWrite, serial, at_s: now_s(), invite: None }),
                Statement::by_owner(
                    &secret,
                    Body::RoomKey { epoch: latest_epoch, member: member_pk, member_x25519: member_xpk, ephemeral, wrapped },
                ),
            ]);
            crate::roles::save(&sub.members_path, &next)?;
            *sub.membership.write().unwrap_or_else(|e| e.into_inner()) = next.clone();
            (*secret.public_key(), next.statements().cloned().collect::<Vec<_>>())
        };
        self.spawn_changed(&sub.space);
        crate::blind::deposit_subchat_invites(&self.inner.ctx, parent_id, sub_pk, &stmts_snapshot, &[(member_pk, member_xpk)])?;
        Ok(())
    }

    /// Accepts a verified per-recipient [`SubChatInviteEnvelope`] received via parent channel `scope`'s blind
    /// storage: merges membership, decrypts the sub-chat's title, opens the channel locally, and replays any
    /// blind-hosted messages/attachments already queued in `scope`.
    pub(crate) async fn accept_subchat_invite(&self, scope: FolderId, env: seedwell_sync_proto::blind::SubChatInviteEnvelope) {
        if self.inner.ctx.registry.channel(&scope).is_none() {
            return;
        }
        let sub_id = FolderId::of_public_key(&env.sub_channel_pk);
        if let Some(existing) = self.inner.ctx.registry.channel(&sub_id) {
            if crate::roles::add(&existing.space, env.statements) {
                crate::roles::changed(&self.inner.ctx, &existing.space).await;
            }
            crate::blind::replay_subchat(&self.inner.ctx, scope, &existing).await;
            return;
        }
        let me = *self.inner.ctx.key.public_key();
        let my_xsec = secret_of(&self.inner.ctx.key);
        let mut m = Membership::new(env.sub_channel_pk);
        m.add(env.statements);
        let Some(sc) = m.sub_chat() else { return };
        if FolderId::of_public_key(&sc.parent_pk) != scope || m.role(&me).is_none() {
            return;
        }
        // Respect a durable leave marker: ignore old blind invitations replayed by peers unless the owner issued a
        // newer grant serial after this device left.
        let grant_serial = highest_owner_grant_serial(&m, &me);
        if let Some(left_serial) = lock(&self.inner.cfg).left_subchats.get(&sub_id.to_string()).copied()
            && grant_serial <= left_serial
        {
            return;
        }
        let mut ring = RoomKeyRing::new();
        for grant in m.room_keys_for(&me) {
            if let Some(k) = seedwell_sync_proto::room_crypto::unwrap_room_key(
                &sub_id,
                grant.epoch,
                &grant.member,
                &grant.member_x25519,
                &grant.ephemeral,
                grant.wrapped,
                &me,
                &my_xsec,
            ) {
                ring.insert(grant.epoch, k);
            }
        }
        let title = EncryptedChatBody::from_bytes(sc.encrypted_title)
            .ok()
            .and_then(|enc| enc.open_title(&sub_id, &scope, &ring))
            .and_then(|t| clean_name(&t))
            .unwrap_or_else(|| "Private Chat".into());
        if crate::roles::save(&self.members_path(&sub_id), &m).is_err() {
            return;
        }
        crate::roles::save_room_keys(&*self.inner.secrets, &sub_id, &ring);
        lock(&self.inner.cfg).left_subchats.remove(&sub_id.to_string());
        let entry = ChannelEntry { id: sub_id.to_string(), channel_pk: hex(&env.sub_channel_pk), name: title, ..ChannelEntry::default() };
        if self.save_channel(entry.clone()).is_err() {
            return;
        }
        if self.open_channel(&entry).await.is_ok()
            && let Some(sub) = self.inner.ctx.registry.channel(&sub_id)
        {
            crate::roles::changed(&self.inner.ctx, &sub.space).await;
            crate::blind::replay_subchat(&self.inner.ctx, scope, &sub).await;
        }
    }

    /// Joins a channel with its invitation link. It waits until one of its owners or admins is online and admits
    /// this device.
    pub async fn chat_join(&self, link: &str) -> Result<ChannelStatus, SyncError> {
        self.chat_join_link(InviteLink::parse_chat(link).map_err(|e| invalid(e.to_string()))?).await
    }

    /// Joins a channel with its parsed invitation link (also the channel part of a folder's link for both).
    pub(crate) async fn chat_join_link(&self, l: InviteLink) -> Result<ChannelStatus, SyncError> {
        if l.invite.expired(now_s()) {
            return Err(invalid("this link has expired"));
        }
        let id = l.invite.folder_id();
        if self.inner.ctx.registry.channel(&id).is_some() {
            return Err(invalid(concat!("this channel is already on this ", seedwell_platform::computer!())));
        }
        self.inner.secrets.put(&crate::roles::invite_name(&id), l.format_chat().as_bytes())?;
        let name = l.name.clone().and_then(|n| clean_name(&n)).unwrap_or_else(|| "Channel".into());
        let entry = ChannelEntry { id: id.to_string(), channel_pk: hex(&l.invite.folder_pk), name, ..ChannelEntry::default() };
        self.save_channel(entry.clone())?;
        self.open_channel(&entry).await?;
        self.channel_status(&id).ok_or(SyncError::NotFound)
    }

    /// Leaves a channel on this device: its messages and keys here go (other members keep theirs).
    pub fn chat_leave(&self, id: &FolderId) -> Result<(), SyncError> {
        // On all the user's devices: left here, it does not come back by itself.
        self.skip_if_followed(id);
        let known = lock(&self.inner.cfg).channels.iter().any(|c| c.id == id.to_string());
        let gone = self.inner.ctx.registry.remove_channel(id);
        let left_subchat_serial = gone.as_ref().and_then(|c| {
            let m = c.membership.read().unwrap_or_else(|e| e.into_inner());
            m.sub_chat().map(|_| highest_owner_grant_serial(&m, self.inner.ctx.key.public_key()))
        });
        if let Some(c) = &gone {
            c.files.close();
            let journal = lock(&c.store).journal.clone();
            journal.close();
        }
        if gone.is_none() && !known {
            return Err(SyncError::NotFound);
        }
        for p in self.inner.ctx.registry.peers() {
            p.folders.write().unwrap_or_else(|e| e.into_inner()).remove(id);
        }
        {
            let mut cfg = lock(&self.inner.cfg);
            cfg.channels.retain(|c| c.id != id.to_string());
            if let Some(serial) = left_subchat_serial {
                let entry = cfg.left_subchats.entry(id.to_string()).or_insert(0);
                *entry = (*entry).max(serial);
            }
        }
        self.save_config()?;
        for name in [
            crate::roles::secret_name(id),
            crate::roles::invite_name(id),
            crate::roles::links_name(id),
            crate::roles::room_keys_name(id),
            channel_key_name(id),
        ] {
            self.inner.secrets.delete(&name)?;
        }
        let _ = std::fs::remove_file(self.members_path(id));
        let _ = std::fs::remove_file(self.chat_path(id));
        let _ = std::fs::remove_dir_all(Blobs::dir_of(&self.inner.dir, &id.to_string()));
        let _ = std::fs::remove_dir_all(Files::dir_of(&self.inner.dir, &id.to_string()));
        self.inner.ctx.blind.remove_scope(id);
        self.forget_strangers();
        Ok(())
    }

    /// Every channel on this device, by name. Never waits for anything slow.
    pub fn chat_channels(&self) -> Vec<ChannelStatus> {
        let mut out: Vec<ChannelStatus> = self
            .inner
            .ctx
            .registry
            .channels()
            .iter()
            .filter(|c| lock(&c.quick_send).is_none())
            .map(|c| self.status_of_channel(c))
            .collect();
        out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.id.cmp(&b.id)));
        out
    }

    /// One channel.
    pub fn channel_status(&self, id: &FolderId) -> Option<ChannelStatus> {
        self.inner.ctx.registry.channel(id).map(|c| self.status_of_channel(&c))
    }

    fn status_of_channel(&self, c: &ChannelShared) -> ChannelStatus {
        crate::shared::note_status();
        let me = *self.inner.ctx.key.public_key();
        let is_quick_send = lock(&c.quick_send).is_some();
        let (role, share_until, members, expired, parent_channel_id, latest_epoch, parent_removed_members) = {
            let m = c.membership.read().unwrap_or_else(|e| e.into_inner());
            let parent_id = m.sub_chat().map(|sc| FolderId::of_public_key(&sc.parent_pk));
            let latest_epoch = m.latest_room_key_epoch();
            let role = m.role(&me);
            let removed_from_parent = if role == Some(Role::Owner)
                && let Some(pid) = parent_id
                && let Some(parent_ch) = self.inner.ctx.registry.channel(&pid)
            {
                let pm = parent_ch.membership.read().unwrap_or_else(|e| e.into_inner());
                m.members()
                    .filter(|(pk, _)| **pk != me && pm.role(pk).is_none())
                    .map(|(pk, _)| DeviceId::of_public_key(pk).to_string())
                    .collect()
            } else {
                Vec::new()
            };
            (role, m.share_until(), m.members().count() as u32, m.expired(&me), parent_id.map(|p| p.to_string()), latest_epoch, removed_from_parent)
        };
        // Protocol 5: every non-Quick-Send channel is encrypted by policy, even before RoomKey statements arrive.
        let encrypted = !is_quick_send;
        let waiting_for_key = encrypted && role.is_some() && (latest_epoch == 0 || lock(&c.key_ring).key_for(latest_epoch).is_none());
        let joining = lock(&c.invite).is_some() || c.following.load(std::sync::atomic::Ordering::SeqCst);
        let refused = lock(&c.notes).refused.clone();
        let error = match (role, joining) {
            (Some(_), _) => None,
            (None, true) => refused,
            (None, false) => Some(if expired { "this channel is no longer shared" } else { concat!("this ", seedwell_platform::computer!(), " was removed from the channel") }.into()),
        };
        let online = 1 + self.inner.ctx.registry.peers().iter().filter(|p| p.access(&c.id).is_some()).count() as u32;
        let (progress, problem, join_attempts) = self.join_status(c);
        let away = self.away(c);
        let s = lock(&c.settings).clone();
        let (unread, last) = {
            let store = lock(&c.store);
            // General's, and each topic's against its own mark: the channel's total.
            let mut unread = store.unread_in(None, s.read, &me).0;
            for t in store.topics.keys() {
                unread += store.unread_in(Some(*t), s.topic_read.get(t).copied().unwrap_or_default(), &me).0;
            }
            (unread, store.msgs.values().next_back().map(|m| shown_at(&m.msg, m.received_ms) / 1000))
        };
        ChannelStatus {
            id: c.id.to_string(),
            name: lock(&c.name).clone(),
            role,
            joining: joining && role.is_none(),
            error,
            share_until,
            members,
            online,
            unread,
            last_message_s: last,
            muted: s.muted,
            agents: c.agents(&me),
            wake_command: s.wake.clone(),
            issues: c.note_issues().into_iter().map(|(_, w)| w).collect(),
            progress,
            problem,
            join_attempts,
            waiting: away.waiting().filter(|_| role.is_some()),
            gone: away.removable(),
            group: Some(s.group).filter(|g| !g.is_empty()),
            parent_channel_id,
            encrypted,
            waiting_for_key,
            parent_removed_members,
        }
    }

    pub(crate) fn names(&self) -> HashMap<DeviceId, Names> {
        let mut out: HashMap<DeviceId, Names> =
            lock(&self.inner.cfg).all_devices().filter_map(|d| Some((d.id.parse().ok()?, Names { device: d.name.clone(), user: String::new() }))).collect();
        out.extend(seen_names(&self.inner.ctx));
        out
    }

    /// A page of a channel's messages under `topic` (`None`: General), oldest first: the `limit` newest before
    /// `before` (a message id), or the newest. Never waits for anything slow.
    pub fn chat_messages(&self, id: &FolderId, topic: Option<&str>, before: Option<&str>, limit: usize) -> Result<Vec<MessageInfo>, SyncError> {
        let c = self.channel(id)?;
        let names = self.names();
        let store = lock(&c.store);
        let topic = topic_id(&store, topic)?;
        let end = match before {
            Some(b) => Some(store.key_of(&id_from_hex(b).ok_or_else(|| invalid("no such message"))?).ok_or_else(|| invalid("no such message"))?),
            None => None,
        };
        let mut page: Vec<MessageInfo> = store
            .shown_in(topic)
            .rev()
            .filter(|(k, _)| end.is_none_or(|e| **k < e))
            .take(limit)
            .map(|(_, s)| info(&self.inner.ctx, &c, &store, s, &names))
            .collect();
        page.reverse();
        Ok(page)
    }

    /// A channel's messages after `since` (a message id), or its `last` newest (all when neither is given), oldest
    /// first: every message, topics' and new topics included, or those of one topic (`Some(None)`: General).
    pub fn chat_read(&self, id: &FolderId, topic: Option<Option<&str>>, since: Option<&str>, last: Option<usize>) -> Result<Vec<MessageInfo>, SyncError> {
        let c = self.channel(id)?;
        let names = self.names();
        let store = lock(&c.store);
        let topic = topic.map(|t| topic_id(&store, t)).transpose()?;
        let start = match since {
            Some(s) => std::ops::Bound::Excluded(store.key_of(&message_id(&store, s)?).ok_or_else(|| invalid("no such message (it may be too old)"))?),
            None => std::ops::Bound::Unbounded,
        };
        let all: Vec<&Stored> = store
            .msgs
            .range((start, std::ops::Bound::Unbounded))
            .map(|(_, s)| s)
            .filter(|s| !s.is_locked())
            .filter(|s| topic.is_none_or(|t| s.effective_kind() != MessageKind::Topic && store.topic_of(s) == t))
            .collect();
        let skip = last.map_or(0, |n| all.len().saturating_sub(n));
        Ok(all[skip..].iter().map(|s| info(&self.inner.ctx, &c, &store, s, &names)).collect())
    }

    /// What `agent` (an agent of this Mac, by name) has not been given yet in a channel (`topic` as for
    /// [`Self::chat_read`]), oldest first, its own posts and topics being made left out: the oldest `last` after its place, which moves past
    /// them, so nothing is skipped when more came than asked for. A first call (no place yet) gives the newest `last`.
    /// With `peek`, the place stays (`mail inbox` says what is new in General without taking it from `chat read`).
    pub fn chat_read_unread(&self, id: &FolderId, topic: Option<Option<&str>>, agent: &str, last: usize, peek: bool) -> Result<Vec<MessageInfo>, SyncError> {
        let c = self.channel(id)?;
        let names = self.names();
        let (out, newest, place) = {
            // Strict lock order: read settings BEFORE acquiring store lock (matches chat_post).
            let settings_snap = lock(&c.settings).agent_read.clone();
            let store = lock(&c.store);
            let topic = topic.map(|t| topic_id(&store, t)).transpose()?;
            let place = format!("{agent}\u{1f}{}", match topic {
                None => "*".to_string(),
                Some(None) => "general".to_string(),
                Some(Some(t)) => hex(&t),
            });
            // The place is an arrival: a message that came in late from another device, though written earlier
            // than one already given, still comes after it. Locked ciphertext is excluded until decrypted.
            let from = settings_snap.get(&place).map(|k| k.0);
            let mut there: Vec<&Stored> = store
                .msgs
                .values()
                .filter(|s| !s.is_locked())
                .filter(|s| from.is_none_or(|f| s.received_ms > f))
                .filter(|s| topic.is_none_or(|t| s.effective_kind() != MessageKind::Topic && store.topic_of(s) == t))
                .collect();
            there.sort_by_key(|s| (s.received_ms, s.msg.id));
            let me = *self.inner.ctx.key.public_key();
            // Not its own posts, and not a topic being made (a topic is not a message; the place still moves past it).
            let theirs: Vec<&Stored> =
                there.iter().copied().filter(|s| s.effective_kind() != MessageKind::Topic && !(s.msg.author == me && s.effective_agent() == Some(agent))).collect();
            // A first look: the newest `last`, and the place moves to the end. Later: the oldest `last` after the
            // place, which moves only past what is given (nothing is skipped when more came than asked for).
            let arrival = |s: &&Stored| (s.received_ms, 0, [0; 16]);
            let (given, newest) = if from.is_none() || theirs.len() <= last {
                (&theirs[theirs.len().saturating_sub(last)..], there.last().map(arrival))
            } else {
                (&theirs[..last], theirs.get(last - 1).map(arrival))
            };
            (given.iter().map(|s| info(&self.inner.ctx, &c, &store, s, &names)).collect::<Vec<_>>(), newest, place)
        };
        // A peek tells what is unread and leaves the place where it is.
        if let Some(newest) = newest.filter(|_| !peek) {
            let marks = {
                let mut s = lock(&c.settings);
                s.agent_read.insert(place, newest);
                // A bounded set: the places read longest ago go first.
                while s.agent_read.len() > MAX_AGENT_PLACES {
                    let Some(oldest) = s.agent_read.iter().min_by_key(|(_, k)| **k).map(|(n, _)| n.clone()) else { break };
                    s.agent_read.remove(&oldest);
                }
                s.agent_read.clone()
            };
            if let Some(e) = lock(&self.inner.cfg).channel_mut(&id.to_string()) {
                e.agent_read = marks.iter().map(|(n, k)| format!("{}:{}:{}:{n}", k.0, k.1, hex(&k.2))).collect();
                e.agent_read.sort();
            }
            self.save_config()?;
        }
        Ok(out)
    }

    /// A channel's topics, newest activity first (General is not one).
    pub fn chat_topics(&self, id: &FolderId) -> Result<Vec<TopicStatus>, SyncError> {
        let c = self.channel(id)?;
        let names = self.names();
        let me = *self.inner.ctx.key.public_key();
        let marks = lock(&c.settings).topic_read.clone();
        let store = lock(&c.store);
        let mut out: Vec<(u64, TopicStatus)> = store
            .topics
            .iter()
            .map(|(tid, t)| {
                let (unread, last) = store.unread_in(Some(*tid), marks.get(tid).copied().unwrap_or_default(), &me);
                let messages = store.shown_in(Some(*tid)).count() as u32;
                let activity = last.map_or(t.created_ms, |k| k.0.max(t.created_ms));
                let status = TopicStatus {
                    id: hex(tid),
                    channel_id: c.id.to_string(),
                    title: t.title.clone(),
                    author_name: names.get(&DeviceId::of_public_key(&t.author)).map(|n| n.device.clone()).unwrap_or_default(),
                    created_s: t.created_ms / 1000,
                    last_message_s: last.map(|k| k.0 / 1000),
                    unread,
                    messages,
                };
                (activity, status)
            })
            .collect();
        out.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
        Ok(out.into_iter().map(|(_, t)| t).collect())
    }

    /// Makes a topic in a channel (anyone who may post): a topic message whose id becomes the topic's.
    pub async fn chat_new_topic(&self, id: &FolderId, title: &str, agent: Option<&str>) -> Result<TopicStatus, SyncError> {
        let title = clean_name(title).ok_or_else(|| invalid("a topic needs a title"))?;
        let m = self.chat_send(id, None, MessageKind::Topic, &title, None, agent).await?;
        self.chat_topics(id)?.into_iter().find(|t| t.id == m.id).ok_or(SyncError::NotFound)
    }

    /// Posts a message to a channel as this device; `agent` names the control client that posts it (the service's
    /// callers set it, never the client). Owners, admins and Read & write members post.
    pub async fn chat_send(&self, id: &FolderId, topic: Option<&str>, kind: MessageKind, body: &str, reply_to: Option<&str>, agent: Option<&str>) -> Result<MessageInfo, SyncError> {
        self.chat_post(id, topic, kind, body, reply_to, agent, Vec::new()).await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn chat_post(&self, id: &FolderId, topic: Option<&str>, kind: MessageKind, body: &str, reply_to: Option<&str>, agent: Option<&str>, extra: Vec<u8>) -> Result<MessageInfo, SyncError> {
        self.chat_post_with_epoch(id, topic, kind, body, reply_to, agent, extra).await.map(|(info, _)| info)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn chat_post_with_epoch(&self, id: &FolderId, topic: Option<&str>, kind: MessageKind, body: &str, reply_to: Option<&str>, agent: Option<&str>, extra: Vec<u8>) -> Result<(MessageInfo, u32), SyncError> {
        let c = self.channel(id)?;
        let me = *self.inner.ctx.key.public_key();
        if kind == MessageKind::Json && serde_json::from_str::<serde_json::Value>(body).is_err() {
            return Err(invalid("the message is not JSON"));
        }
        let received = now_ms();
        // Hold `c.order` across authorization check, reading active epoch, sealing, and inserting into `c.store`
        // so posting cannot race with `remove_and_rotate` and seal under a stale pre-removal epoch.
        // Strict lock order: order -> membership -> settings -> store -> key_ring.
        let (msg, active_epoch, journal, upto, ring_to_save) = {
            let _order = lock(&c.order);
            let is_quick_send = lock(&c.quick_send).is_some();
            let (role, active_epoch, my_grants) = {
                let m = c.membership.read().unwrap_or_else(|e| e.into_inner());
                let ep = if is_quick_send { 0 } else { m.latest_room_key_epoch() };
                let grants: Vec<_> = if !is_quick_send && ep > 0 {
                    m.room_keys_for(&me)
                        .into_iter()
                        .filter(|g| g.epoch == ep)
                        .map(|g| (g.epoch, g.member, g.member_x25519, g.ephemeral, g.wrapped.to_vec()))
                        .collect()
                } else {
                    Vec::new()
                };
                (m.role(&me), ep, grants)
            };
            if !role.is_some_and(|r| r >= Role::ReadWrite) {
                return Err(invalid(match role {
                    Some(_) => "Read only members of a channel cannot post",
                    None => concat!("this ", seedwell_platform::computer!(), " is not a member of the channel (yet)"),
                }));
            }
            let encrypted_room = !is_quick_send;
            let mut s = lock(&c.settings);
            let mut store = lock(&c.store);
            let topic = topic_id(&store, topic)?;
            let reply_to = match reply_to {
                Some(r) => Some(message_id(&store, r).map_err(|_| invalid("no such message to reply to"))?),
                None => None,
            };
            let seq = s.seq.max(store.highest(&me)) + 1;
            let msg_id = random_id();
            let mut ring = lock(&c.key_ring);
            let mut ring_to_save = None;
            if encrypted_room && active_epoch > 0 && ring.key_for(active_epoch).is_none() && !my_grants.is_empty() {
                let my_xsec = secret_of(&self.inner.ctx.key);
                for (epoch, member, member_x25519, ephemeral, wrapped) in my_grants {
                    if let Some(k) = seedwell_sync_proto::room_crypto::unwrap_room_key(
                        id,
                        epoch,
                        &member,
                        &member_x25519,
                        &ephemeral,
                        &wrapped,
                        &me,
                        &my_xsec,
                    ) {
                        ring.insert(epoch, k);
                        ring_to_save = Some(ring.clone());
                    }
                }
            }
            let msg = if encrypted_room {
                // Fail closed: never fall back to plaintext in an encrypted room when the active epoch key is missing.
                let key = if active_epoch == 0 {
                    None
                } else {
                    ring.key_for(active_epoch).cloned()
                }
                .ok_or_else(|| invalid("waiting for the channel's encryption key from the owner"))?;
                let plain = RoomPlaintext {
                    reply_to,
                    topic,
                    agent: agent.map(str::to_string),
                    kind,
                    body: body.as_bytes().to_vec(),
                    extra,
                };
                let plain_bytes = plain.to_bytes();
                RoomPlaintext::from_bytes(&plain_bytes).map_err(|_| invalid("invalid message content"))?;
                let mut rng = ring::rand::SystemRandom::new();
                let nonce: [u8; 12] = array(&mut rng).map_err(io::Error::other)?;
                let sealed = EncryptedChatBody::seal_message(id, active_epoch, &key, &me, &msg_id, nonce, &plain_bytes).to_bytes();
                let draft = Draft {
                    id: msg_id,
                    seq,
                    at_ms: now_ms(),
                    reply_to: None,
                    topic: None,
                    agent: None,
                    kind: MessageKind::Encrypted,
                    body: sealed,
                };
                ChatMessage::sign(&self.inner.ctx.key, id, draft).map_err(|e| invalid(e.to_string()))?
            } else {
                let draft = Draft { id: msg_id, seq, at_ms: now_ms(), reply_to, topic, agent: agent.map(str::to_string), kind, body: body.as_bytes().to_vec() };
                ChatMessage::sign_with_extra(&self.inner.ctx.key, id, draft, extra).map_err(|e| invalid(e.to_string()))?
            };
            let (stored, _, _) = store.insert_with_index(msg.clone(), received, &ring, true);
            if !stored {
                return Err(invalid("the message could not be kept"));
            }
            s.seq = seq;
            let journal = store.journal.clone();
            let upto = journal.queued();
            (msg, active_epoch, journal, upto, ring_to_save)
        };
        if let Some(ring) = ring_to_save {
            crate::roles::save_room_keys(&*self.inner.secrets, id, &ring);
        }
        write_through(&c.store, &journal, upto)?;
        if let Some(e) = lock(&self.inner.cfg).channel_mut(&id.to_string()) {
            e.seq = msg.seq;
        }
        self.save_config()?;
        let names = self.names();
        let out = {
            let store = lock(&c.store);
            let st = store.key_of(&msg.id).and_then(|k| store.msgs.get(&k));
            match st {
                Some(s) => info(&self.inner.ctx, &c, &store, s, &names),
                None => {
                    let ring = lock(&c.key_ring).clone();
                    let plain = Stored::decrypt(id, &msg, &ring);
                    info(&self.inner.ctx, &c, &store, &Stored { msg: msg.clone(), received_ms: received, plain }, &names)
                }
            }
        };
        announce(&self.inner.ctx, &c, std::slice::from_ref(&msg), None, &names).await;
        crate::blind::deposit_subchat_message(&self.inner.ctx, &c, &msg);
        Ok((out, active_epoch))
    }

    /// Marks every message of a channel's topic (`None`: General) read. Cheap: the app calls it on its UI thread (a
    /// page on screen is read), so the mark is saved on the service's threads ([`Self::save_config_soon`]).
    pub fn chat_mark_read(&self, id: &FolderId, topic: Option<&str>) -> Result<(), SyncError> {
        let c = self.channel(id)?;
        let (topic, last) = {
            let store = lock(&c.store);
            let topic = topic_id(&store, topic)?;
            (topic, store.shown_in(topic).next_back().map(|(k, _)| *k))
        };
        let Some(last) = last else { return Ok(()) };
        {
            let mut s = lock(&c.settings);
            let mark = match topic {
                None => &mut s.read,
                Some(t) => s.topic_read.entry(t).or_default(),
            };
            if *mark == last {
                return Ok(());
            }
            *mark = last;
        }
        let s = lock(&c.settings).clone();
        if let Some(e) = lock(&self.inner.cfg).channel_mut(&id.to_string()) {
            e.read_at = s.read.0;
            e.read_seq = s.read.1;
            e.read_id = hex(&s.read.2);
            e.topic_read = s.topic_read.iter().map(|(t, k)| format!("{}:{}:{}:{}", hex(t), k.0, k.1, hex(&k.2))).collect();
            e.topic_read.sort();
        }
        self.save_config_soon();
        Ok(())
    }

    /// Mutes or unmutes a channel's notifications.
    pub fn chat_set_muted(&self, id: &FolderId, muted: bool) -> Result<(), SyncError> {
        let c = self.channel(id)?;
        lock(&c.settings).muted = muted;
        if let Some(e) = lock(&self.inner.cfg).channel_mut(&id.to_string()) {
            e.muted = muted;
        }
        self.save_config()?;
        Ok(())
    }

    /// Sets the channel's Agents: Yes/No for every member device: signed into its membership (with the channel's key
    /// by an owner that holds it, else with this device's key) and passed on. Owners and admins only. Decided on the
    /// membership as it is when it is added ([`crate::roles::add_decided`]): of two changes at once the later one counts.
    pub fn chat_set_agents(&self, id: &FolderId, open: bool) -> Result<(), SyncError> {
        let c = self.channel(id)?;
        let key = &self.inner.ctx.key;
        if !c.role_of(key.public_key()).is_some_and(Role::admits) {
            return Err(invalid("Only the channel's owners and admins can change whether agents may use it."));
        }
        let secret = c.secret.read().unwrap_or_else(|e| e.into_inner()).clone();
        let say = |m: &Membership| {
            if m.agents() == open {
                return Vec::new();
            }
            let body = Body::Agents { open, serial: m.next_agents_serial(), at_s: now_s() };
            vec![match &secret {
                Some(s) => Statement::by_owner(s, body),
                None => Statement::by_device(key, id, body),
            }]
        };
        if crate::roles::add_decided(&c, say) {
            self.spawn_changed(&c.space);
        }
        Ok(())
    }

    /// Sets the wake-up command of a channel (`None` or empty: none). It runs only while agents may read the channel.
    pub fn chat_set_wake_command(&self, id: &FolderId, command: Option<&str>) -> Result<(), SyncError> {
        let c = self.channel(id)?;
        let command = command.map(str::trim).filter(|c| !c.is_empty());
        if command.is_some_and(|c| c.len() > 1024 || c.contains(['\n', '\r', '\0'])) {
            return Err(invalid("a wake-up command is one line of at most 1024 bytes"));
        }
        lock(&c.settings).wake = command.map(str::to_string);
        if let Some(e) = lock(&self.inner.cfg).channel_mut(&id.to_string()) {
            e.wake = command.unwrap_or("").into();
        }
        self.save_config()?;
        Ok(())
    }

    /// Renames a channel on this device.
    pub fn chat_rename(&self, id: &FolderId, name: &str) -> Result<(), SyncError> {
        let c = self.channel(id)?;
        let name = clean_name(name).ok_or_else(|| invalid("a channel needs a name"))?;
        *lock(&c.name) = name.clone();
        if let Some(e) = lock(&self.inner.cfg).channel_mut(&id.to_string()) {
            e.name = name;
        }
        self.save_config()?;
        Ok(())
    }

    /// New messages (this device's and others'), as they come.
    pub fn chat_subscribe(&self) -> tokio::sync::broadcast::Receiver<ChatEvent> {
        self.inner.ctx.chat_events.subscribe()
    }

    /// **Tests only:** a text message signed by this device for a channel, whatever its role, in wire form.
    #[doc(hidden)]
    pub fn test_sign(&self, id: &FolderId, seq: u64, body: &str) -> Vec<u8> {
        self.test_sign_draft(id, Draft { id: random_id(), seq, at_ms: now_ms(), reply_to: None, topic: None, agent: None, kind: MessageKind::Text, body: body.as_bytes().to_vec() })
    }

    /// **Tests only:** a message for channel `id` as `draft` says, signed by this device (wire form). When the
    /// channel is an encrypted room and this device holds an active epoch key, the draft is encrypted with it just
    /// like [`Self::chat_send`].
    #[doc(hidden)]
    pub fn test_sign_draft(&self, id: &FolderId, mut draft: Draft) -> Vec<u8> {
        if draft.kind != MessageKind::Encrypted
            && let Some(c) = self.inner.ctx.registry.channel(id)
            && lock(&c.quick_send).is_none()
            && let Some((epoch, key)) = {
                let ep = c.membership.read().unwrap_or_else(|e| e.into_inner()).latest_room_key_epoch();
                lock(&c.key_ring).key_for(ep).map(|k| (ep, k.clone()))
            }
        {
            let mut rng = ring::rand::SystemRandom::new();
            if let Ok(salt) = array::<12>(&mut rng) {
                let plain = RoomPlaintext {
                    reply_to: draft.reply_to,
                    topic: draft.topic,
                    agent: draft.agent.take(),
                    kind: draft.kind,
                    body: draft.body,
                    extra: Vec::new(),
                };
                let enc = EncryptedChatBody::seal_message(
                    id,
                    epoch,
                    &key,
                    self.inner.ctx.key.public_key(),
                    &draft.id,
                    salt,
                    &plain.to_bytes(),
                );
                draft.topic = None;
                draft.reply_to = None;
                draft.kind = MessageKind::Encrypted;
                draft.body = enc.to_bytes();
            }
        }
        ChatMessage::sign(&self.inner.ctx.key, id, draft).map(|m| m.to_bytes()).unwrap_or_default()
    }

    /// **Tests only:** an unencrypted message for channel `id` as `draft` says, signed by this device (wire form),
    /// bypassing room encryption so tests can assert encrypted rooms reject plaintext.
    #[doc(hidden)]
    pub fn test_sign_plaintext_draft(&self, id: &FolderId, draft: Draft) -> Vec<u8> {
        ChatMessage::sign(&self.inner.ctx.key, id, draft).map(|m| m.to_bytes()).unwrap_or_default()
    }

    /// **Tests only:** whether the channel `id` (as it is now) is still in memory, asked later: a channel left must go.
    #[doc(hidden)]
    pub fn test_channel_kept(&self, id: &FolderId) -> Box<dyn Fn() -> bool + Send + Sync> {
        let weak = self.inner.ctx.registry.channel(id).map(|c| Arc::downgrade(&c));
        Box::new(move || weak.as_ref().is_some_and(|w| w.upgrade().is_some()))
    }

    /// **Tests only:** messages (wire form) arrive for a channel as if the peer `from` passed them on (over its session,
    /// when one is up).
    #[doc(hidden)]
    pub async fn test_receive(&self, id: &FolderId, from: DeviceId, messages: &[Vec<u8>]) -> Result<(), SyncError> {
        let c = self.channel(id)?;
        let msgs = messages.iter().filter_map(|b| ChatMessage::from_bytes(b).ok()).collect();
        let session = self.inner.ctx.registry.peer(&from);
        on_messages(&self.inner.ctx, from, session.as_deref(), &c, msgs).await;
        Ok(())
    }

    /// **Tests only:** how many opaque blind objects this device currently stores for channel `id`.
    #[doc(hidden)]
    pub fn test_blind_count(&self, id: &FolderId) -> usize {
        self.inner.ctx.blind.count_for(id)
    }

    /// **Tests only:** a text message from another device (its key made from `seed`), kept in a channel as one that
    /// came from a member is (written to the channel's file the same way), so this device has unread messages.
    #[doc(hidden)]
    pub fn test_keep_from(&self, id: &FolderId, seed: [u8; 32], seq: u64, body: &str) -> Result<bool, SyncError> {
        let c = self.channel(id)?;
        let key = seedwell_sync_proto::device::DeviceKey::from_seed(&seed);
        let draft = Draft { id: random_id(), seq, at_ms: now_ms(), reply_to: None, topic: None, agent: None, kind: MessageKind::Text, body: body.as_bytes().to_vec() };
        let msg = ChatMessage::sign(&key, id, draft).map_err(|e| invalid(e.to_string()))?;
        Ok(c.keep(msg, now_ms())?)
    }
}

/// Highest owner-signed grant serial for `device` in `m` (0 when none).
fn highest_owner_grant_serial(m: &Membership, device: &[u8; 32]) -> u64 {
    m.statements()
        .filter(|st| st.signer == seedwell_sync_proto::members::Signer::Folder)
        .filter_map(|st| match st.body {
            Body::Grant { device: d, serial, .. } if d == *device => Some(serial),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

pub(crate) fn clean_name(name: &str) -> Option<String> {
    let n: String = name.chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(100).collect();
    (!n.is_empty()).then_some(n)
}

/// A message by its id, or a prefix of it of at least 8 characters that only it has (`chat read` shows 8).
fn message_id(store: &Store, s: &str) -> Result<[u8; 16], SyncError> {
    let s = s.trim().to_lowercase();
    if let Some(id) = id_from_hex(&s).filter(|id| store.ids.contains_key(id)) {
        return Ok(id);
    }
    if s.len() < 8 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(invalid("no such message (give its id, or at least its first 8 characters)"));
    }
    let hits: Vec<[u8; 16]> = store.ids.keys().filter(|id| hex(&id[..]).starts_with(&s)).copied().take(2).collect();
    match hits.as_slice() {
        [id] => Ok(*id),
        [] => Err(invalid("no such message (it may be too old)")),
        _ => Err(invalid("more than one message starts with that; give more of its id")),
    }
}

/// A topic named by a caller (`None`, empty or `general`: General), which must exist: its id, a prefix of it (4 or
/// more characters) or its title, when only one topic matches.
fn topic_id(store: &Store, topic: Option<&str>) -> Result<Option<[u8; 16]>, SyncError> {
    let Some(t) = topic.map(str::trim).filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("general")) else { return Ok(None) };
    if let Some(id) = id_from_hex(t).filter(|id| store.topics.contains_key(id)) {
        return Ok(Some(id));
    }
    let lower = t.to_lowercase();
    let prefix = t.len() >= 4 && t.chars().all(|c| c.is_ascii_hexdigit());
    let hits: Vec<[u8; 16]> = store
        .topics
        .iter()
        .filter(|(id, m)| m.title.to_lowercase() == lower || (prefix && hex(&id[..]).starts_with(&lower)))
        .map(|(id, _)| *id)
        .collect();
    match hits.as_slice() {
        [id] => Ok(Some(*id)),
        [] => Err(invalid("no such topic in this channel")),
        _ => Err(invalid("more than one topic matches: give its id")),
    }
}

/// The `trust` of a message: posted on this device by the user (`this-device`), by an agent on it
/// (`untrusted-agent`), or on another device (`untrusted-peer`).
pub fn trust(mine: bool, by_agent: bool) -> &'static str {
    match (mine, by_agent) {
        (true, false) => "this-device",
        (true, true) => "untrusted-agent",
        (false, _) => "untrusted-peer",
    }
}

fn info(ctx: &Ctx, c: &ChannelShared, store: &Store, s: &Stored, names: &HashMap<DeviceId, Names>) -> MessageInfo {
    let m = &s.msg;
    let author = DeviceId::of_public_key(&m.author);
    let me = author == ctx.me;
    let at_ms = shown_at(m, s.received_ms);
    let images = s.effective_attachments();
    let eff_kind = s.effective_kind();
    let eff_text = s.effective_text().unwrap_or_default();
    let (kind, body) = match eff_kind {
        MessageKind::Text => ("text", images.as_ref().map_or(eff_text, |a| a.caption(eff_text)).to_string()),
        MessageKind::Json => ("json", eff_text.to_string()),
        MessageKind::Topic => ("topic", eff_text.to_string()),
        MessageKind::Encrypted | MessageKind::Unknown(_) => ("other", String::new()),
    };
    let topic = store.topic_of(s);
    let agent = s.effective_agent().map(str::to_string);
    MessageInfo {
        id: hex(&m.id),
        channel_id: c.id.to_string(),
        channel_name: lock(&c.name).clone(),
        author_device: author.to_string(),
        author_name: names.get(&author).map(|n| n.device.clone()).unwrap_or_default(),
        author_user: names.get(&author).map(|n| n.user.clone()).unwrap_or_default(),
        me,
        agent: agent.clone(),
        at: at_ms / 1000,
        future: at_ms != m.at_ms,
        reply_to: s.effective_reply_to().map(|r| hex(&r)),
        topic: topic.map(|t| hex(&t)),
        topic_title: topic.and_then(|t| store.topics.get(&t)).map(|t| t.title.clone()),
        direct: false,
        peer_device: None,
        kind: kind.into(),
        body,
        trust: trust(me, agent.is_some()).into(),
        attachments: images.map(|a| a.refs.iter().map(|r| crate::attachments::attachment_info(c, &store.index, r, me)).collect()).unwrap_or_default(),
        place: c.id.to_string(),
    }
}

/// Tells watchers about newly unlocked messages after an epoch key arrives (replayed exactly once).
pub(crate) async fn announce_unlocked(ctx: &Arc<Ctx>, c: &Arc<ChannelShared>, unlocked: &[ChatMessage]) {
    if unlocked.is_empty() {
        return;
    }
    let names = seen_names(ctx);
    announce(ctx, c, unlocked, Some(ctx.me), &names).await;
}

/// Tells watchers about new messages and wakes the agent of the channel; this device's own (`from` none) go to every
/// connected member ([`push_messages`]). Locked (undecrypted) messages are withheld until their epoch key arrives.
async fn announce(ctx: &Arc<Ctx>, c: &Arc<ChannelShared>, new: &[ChatMessage], from: Option<DeviceId>, names: &HashMap<DeviceId, Names>) {
    if new.is_empty() {
        return;
    }
    let settings = lock(&c.settings).clone();
    let agents = c.agents(ctx.key.public_key());
    let ring = lock(&c.key_ring).clone();
    for m in new {
        let plain = Stored::decrypt(&c.id, m, &ring);
        if m.kind == MessageKind::Encrypted && plain.is_none() {
            // Do not emit empty/locked events or wake agents before the epoch key decrypts this message.
            continue;
        }
        let i = info(ctx, c, &lock(&c.store), &Stored { msg: m.clone(), received_ms: now_ms(), plain }, names);
        if lock(&c.quick_send).is_some() {
            let _ = ctx.quick_send_msgs.send(i);
            continue;
        }
        if !i.me && agents
            && let Some(cmd) = &settings.wake
            && let Ok(json) = serde_json::to_string(&i)
        {
            wake(c, cmd, json);
        }
        let _ = ctx.chat_events.send(ChatEvent { message: i, agents });
    }
    // This device's own posts go to every connected member; messages from a peer were passed on as they were kept
    // (`on_messages`, in order with the channel's memberships).
    if from.is_none() {
        let ids: Vec<[u8; 16]> = new.iter().map(|m| m.id).collect();
        // Under the channel's order, as messages from peers are: this device removed (or made Read only) meanwhile
        // posts nothing more.
        let _order = lock(&c.order);
        if !c.may_post(ctx.key.public_key()) {
            return;
        }
        for p in ctx.registry.peers() {
            if p.chat() && p.access(&c.id).is_some() {
                push_messages(ctx, &p, c, ids.clone(), true);
            }
        }
    }
}

/// The most message ids that may wait in a session's chat queue ([`ChatQueue`]); past them the backlog is dropped and
/// what came since its oldest message goes again ([`ChatItem::Since`]).
pub(crate) const RELAY_IDS_MAX: usize = 100_000;

/// A chat frame for a peer, in its session's chat queue ([`ChatQueue`]).
pub(crate) enum ChatItem {
    /// A channel's membership, or a channel's owner key right behind the membership that makes the peer an owner.
    Membership(FolderId, Message),
    /// Messages of a channel by id, and the earliest arrival here among them: passed on, an answer to the peer's
    /// ChatHave, or this device's own posts (`own`).
    Messages { channel: FolderId, ids: Vec<[u8; 16]>, since: u64, own: bool },
    /// Every message of a channel that arrived here since then (in place of messages dropped, [`RELAY_IDS_MAX`]).
    Since { channel: FolderId, since: u64 },
}

/// A session's chat queue: every chat frame for the peer goes through it (its link's first membership too), and its
/// task sends them in its order as there is room ([`chat_loop`]). The order holds by how items go in:
///
/// - a membership item goes at the end: memberships never overtake each other, and no message overtakes a membership
///   queued before it (a removal that overtook a post made the peer drop the post for good; an owner key that
///   overtook the membership making the peer an owner was dropped for good);
/// - messages may overtake messages (the peer keeps a set): this device's own posts go right after the last
///   membership item (after own posts already there, which keep their order), ahead of messages passed on, so a
///   backlog to a slow peer never holds them up;
/// - messages of a channel go in only after its link's membership did ([`link_members`]): before it, the answer to the
///   peer's ChatHave brings them, which waits for it.
///
/// Pushing never waits (the session's reader and applier push), and its task ends with the session.
#[derive(Default)]
pub(crate) struct ChatQueue {
    items: std::collections::VecDeque<ChatItem>,
    /// The message ids in it.
    ids: usize,
    /// The task runs.
    running: bool,
}

impl ChatQueue {
    /// Drops the messages waiting: in each stretch between two membership items, each channel's messages go again
    /// from the earliest arrival among them, in the place of its first item there. Never across a membership.
    fn compact(&mut self) {
        let mut out = std::collections::VecDeque::new();
        let mut at: HashMap<FolderId, usize> = HashMap::new();
        for item in self.items.drain(..) {
            match item {
                // This device's own posts keep their place (they go ahead of what is passed on).
                own @ ChatItem::Messages { own: true, .. } => out.push_back(own),
                ChatItem::Messages { channel, since, .. } | ChatItem::Since { channel, since } => match at.get(&channel) {
                    Some(&i) => {
                        if let ChatItem::Since { since: m, .. } = &mut out[i] {
                            *m = (*m).min(since);
                        }
                    }
                    None => {
                        at.insert(channel, out.len());
                        out.push_back(ChatItem::Since { channel, since });
                    }
                },
                m @ ChatItem::Membership(..) => {
                    // A new stretch: nothing before the membership merges with what comes after it.
                    at.clear();
                    out.push_back(m);
                }
            }
        }
        self.items = out;
        self.ids = self.items.iter().map(|i| if let ChatItem::Messages { ids, .. } = i { ids.len() } else { 0 }).sum();
    }

    /// Where an item of channel `channel` goes ahead of what waits: right after that channel's last membership item
    /// (memberships of other channels say nothing of it) and the own posts behind it, which keep their order. This
    /// device's own posts go there, and the first membership of a channel linked while a backlog of others waits.
    fn place_of(&self, channel: &FolderId) -> usize {
        let mut i = self.items.iter().rposition(|it| matches!(it, ChatItem::Membership(c, _) if c == channel)).map_or(0, |m| m + 1);
        while matches!(self.items.get(i), Some(ChatItem::Messages { own: true, .. })) {
            i += 1;
        }
        i
    }
}

/// Starts the chat queue's task of session `p` if none runs, and wakes it.
fn wake_queue(ctx: &Arc<Ctx>, p: &Arc<PeerHandle>, q: &mut ChatQueue) {
    if !q.running {
        q.running = true;
        tokio::spawn(chat_loop(ctx.clone(), p.clone()));
    }
    p.chat_relay_wake.notify_one();
}

/// Queues membership frames of channel `channel` (its Members, and its OwnerKey right behind) for session `p`, in this
/// order and behind everything queued before them. Never waits.
pub(crate) fn push_membership(ctx: &Arc<Ctx>, p: &Arc<PeerHandle>, channel: FolderId, frames: Vec<Message>) {
    let mut q = lock(&p.chat_relay);
    q.items.extend(frames.into_iter().map(|m| ChatItem::Membership(channel, m)));
    wake_queue(ctx, p, &mut q);
}

/// Queues the first membership of channel `id` on a link that starts: from now on its messages may go in
/// ([`push_messages`]). Ahead of a backlog of other channels ([`ChatQueue::place_of`]): nothing of this channel can wait
/// before it (its messages go in only after it). `members` none: a channel gone here.
pub(crate) fn link_members(ctx: &Arc<Ctx>, p: &Arc<PeerHandle>, id: FolderId, members: Option<Message>) {
    let mut q = lock(&p.chat_relay);
    if let Some(m) = members {
        let at = q.place_of(&id);
        q.items.insert(at, ChatItem::Membership(id, m));
        wake_queue(ctx, p, &mut q);
    }
    p.mark_members_out(id);
}

/// Queues the messages `ids` of channel `c` for session `p` ([`ChatQueue`] says where). Not before the channel's
/// link put its membership in (the answer to the peer's ChatHave brings them then), and nothing for ids no longer
/// held here. Past [`RELAY_IDS_MAX`] waiting the backlog is dropped, to go again from its oldest message. Never waits.
pub(crate) fn push_messages(ctx: &Arc<Ctx>, p: &Arc<PeerHandle>, c: &ChannelShared, ids: Vec<[u8; 16]>, own: bool) {
    let Some(since) = ({
        let s = lock(&c.store);
        ids.iter().filter_map(|id| s.received_of(id)).min()
    }) else {
        return;
    };
    let mut q = lock(&p.chat_relay);
    if !p.members_went(&c.id) {
        return;
    }
    q.ids += ids.len();
    let item = ChatItem::Messages { channel: c.id, ids, since, own };
    if own {
        let at = q.place_of(&c.id);
        q.items.insert(at, item);
    } else {
        q.items.push_back(item);
    }
    if q.ids > ctx.relay_ids_max.load(std::sync::atomic::Ordering::Relaxed) {
        q.compact();
        ctx.relay_dropped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    wake_queue(ctx, p, &mut q);
}

/// Messages read from the store and sent at once: at most this many ids at a time under its lock.
const READ_PAGE: usize = 256;

/// A session's chat queue task: sends what is queued, in order, as there is room (at most [`RELAY_FRAMES`] of its
/// frames wait in the control queue: what goes at once waits behind those only). Messages of a channel no longer
/// shared with the peer are skipped; they are read from the store as they go, a page at a time (one dropped from the
/// store meanwhile is not sent). Ends with the session.
///
/// [`RELAY_FRAMES`]: crate::shared::RELAY_FRAMES
async fn chat_loop(ctx: Arc<Ctx>, p: Arc<PeerHandle>) {
    let mut closed = p.closed.subscribe();
    loop {
        if p.is_closed() {
            return;
        }
        let item = {
            let mut q = lock(&p.chat_relay);
            let item = q.items.pop_front();
            if let Some(ChatItem::Messages { ids, .. }) = &item {
                q.ids -= ids.len();
            }
            item
        };
        let Some(item) = item else {
            tokio::select! {
                _ = p.chat_relay_wake.notified() => continue,
                _ = closed.wait_for(|c| *c) => return,
            }
        };
        match item {
            ChatItem::Membership(_, m) => {
                if !p.send_relayed(None, m).await {
                    return;
                }
            }
            ChatItem::Messages { channel, ids, .. } => send_ids(&ctx, &p, channel, ids).await,
            ChatItem::Since { channel, since } => {
                let ids = ctx.registry.channel(&channel).map(|c| lock(&c.store).ids_since(since)).unwrap_or_default();
                send_ids(&ctx, &p, channel, ids).await;
            }
        }
    }
}

/// Sends the messages `ids` of `channel` to `p` as there is room, a page read at a time; nothing when the channel is
/// no longer shared with it (or gone here: not kept for this).
async fn send_ids(ctx: &Ctx, p: &PeerHandle, channel: FolderId, ids: Vec<[u8; 16]>) {
    for page in ids.chunks(READ_PAGE) {
        if p.access(&channel).is_none() {
            return;
        }
        let Some(c) = ctx.registry.channel(&channel) else { return };
        let msgs: Vec<ChatMessage> = {
            let s = lock(&c.store);
            page.iter().filter_map(|i| s.message(i)).collect()
        };
        drop(c);
        for part in batches(msgs) {
            if !p.send_relayed(Some(&channel), Message::ChatMessages(ChatMessages { channel_id: channel, messages: part })).await {
                return;
            }
        }
    }
}

/// Splits messages into frames of about [`BATCH_BYTES`] and at most [`MAX_CHAT_MESSAGES`].
fn batches(msgs: Vec<ChatMessage>) -> Vec<Vec<ChatMessage>> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut bytes = 0;
    for m in msgs {
        let size = m.body.len() + m.extra.len() + 200;
        if !cur.is_empty() && (bytes + size > BATCH_BYTES || cur.len() >= MAX_CHAT_MESSAGES) {
            out.push(std::mem::take(&mut cur));
            bytes = 0;
        }
        bytes += size;
        cur.push(m);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

// -------------------------------------------------------------------------------------------- wake-up command

/// How long a wake-up command may run (short under test).
fn wake_timeout() -> Duration {
    if cfg!(test) { Duration::from_secs(2) } else { WAKE_TIMEOUT }
}

/// Queues a message for the channel's wake-up command, starting its runner when none runs.
fn wake(c: &ChannelShared, command: &str, json: String) {
    let mut q = lock(&c.wake);
    let mut job = (command.to_string(), json);
    if let Some(tx) = q.as_ref() {
        match tx.try_send(job) {
            // Queued; or the command is slow and many are waiting, and this one is dropped (the agent reads the
            // channel anyway).
            Ok(()) | Err(std::sync::mpsc::TrySendError::Full(_)) => return,
            Err(std::sync::mpsc::TrySendError::Disconnected(j)) => job = j,
        }
    }
    *q = wake_start(c.id, c.wake_dir.clone(), job);
}

/// Starts a channel's runner with its first job: one run at a time, each with its own command (a changed command
/// applies to the next message). It ends when nothing has come for a minute.
fn wake_start(id: FolderId, dir: PathBuf, job: (String, String)) -> Option<std::sync::mpsc::SyncSender<(String, String)>> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<(String, String)>(WAKE_QUEUE);
    let _ = tx.try_send(job);
    let spawned = std::thread::Builder::new().name("seedwell-chat-wake".into()).spawn(move || {
        while let Ok((command, json)) = rx.recv_timeout(Duration::from_secs(60)) {
            if let Err(e) = run_wake(&command, &id, &json, &dir, wake_timeout()) {
                eprintln!("seedwell chat: the wake-up command of channel {id} failed: {e}");
            }
        }
    });
    spawned.ok().map(|_| tx)
}

/// Runs `command` with `json` on its standard input (never in its arguments), for at most `timeout`; then it is
/// stopped with everything it started.
///
/// The input is a file (written to `dir`, 0600, and unlinked once the command has it open), not a pipe: a
/// command that never reads its input cannot block the writer, and one that exits early cannot raise SIGPIPE in
/// the app (which, unlike a Rust binary, does not ignore it).
pub(crate) fn run_wake(command: &str, channel: &FolderId, json: &str, dir: &std::path::Path, timeout: Duration) -> io::Result<()> {
    use std::process::Stdio;
    let path = dir.join(format!(".wake-{}.json", hex(&random_id())));
    {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        let mut f = seedwell_platform::fs::set_create_mode(&mut o, 0o600).open(&path)?;
        f.write_all(json.as_bytes())?;
        f.write_all(b"\n")?;
    }
    let input = std::fs::File::open(&path);
    let _ = std::fs::remove_file(&path);
    let input = input?;
    let mut child = seedwell_platform::proc::Shell::spawn(command, |c| {
        c.env("SEEDWELL_CHANNEL", channel.to_string()).stdin(Stdio::from(input)).stdout(Stdio::null()).stderr(Stdio::null());
    })?;
    let end = std::time::Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return if status.success() { Ok(()) } else { Err(io::Error::other(format!("it ended with {status}"))) };
        }
        if std::time::Instant::now() >= end {
            child.kill_all();
            return Err(io::Error::other(format!("it ran for more than {} seconds and was stopped", timeout.as_secs())));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ------------------------------------------------------------------------------------------------- sessions

/// Our ChatJoin for these channels (those we are a member of, or join with an invitation, or follow one of our own
/// devices in), for the device `peer_pk`, with our proofs bound to the session.
/// Private sub-chats are never offered to peers that are not members of that sub-chat.
pub(crate) fn own_chat_join(ctx: &Ctx, ids: &[FolderId], exporter: &[u8; 32], peer_pk: &[u8; 32]) -> ChatJoin {
    let channels = ids
        .iter()
        .filter_map(|id| ctx.registry.channel(id))
        .filter(|c| {
            let m = c.membership.read().unwrap_or_else(|e| e.into_inner());
            m.sub_chat().is_none() || m.role(peer_pk).is_some()
        })
        .filter_map(|c| Some(JoinChannel { channel_id: c.id, proofs: crate::roles::proofs(ctx, &c, exporter, peer_pk)? }))
        .collect();
    ChatJoin { channels }
}

/// What a peer's ChatJoin proved: (channel, its access) for each it may share, invitations refused and why, and
/// the channels whose membership changed.
pub(crate) struct CheckedChat {
    pub(crate) shared: Vec<(FolderId, Access)>,
    pub(crate) refused: Vec<(FolderId, String)>,
    pub(crate) changed: Vec<FolderId>,
}

/// Checks a peer's ChatJoin (as [`crate::peer`] does for folders). `answered_only` (non-empty for a dialer) limits
/// it to the channels we asked about.
pub(crate) fn check_chat_join(ctx: &Ctx, j: &ChatJoin, peer_pk: &[u8; 32], exporter: &[u8; 32], answered_only: &BTreeSet<FolderId>) -> CheckedChat {
    let mut out = CheckedChat { shared: Vec::new(), refused: Vec::new(), changed: Vec::new() };
    for jc in &j.channels {
        if !answered_only.is_empty() && !answered_only.contains(&jc.channel_id) {
            continue;
        }
        let Some(c) = ctx.registry.channel(&jc.channel_id) else { continue };
        let mut changed = false;
        match crate::roles::check(ctx, &c, peer_pk, exporter, &jc.proofs, &mut changed) {
            crate::roles::Proved::Member(a) => out.shared.push((jc.channel_id, a)),
            crate::roles::Proved::Refused(why) => out.refused.push((jc.channel_id, why)),
            crate::roles::Proved::Nothing | crate::roles::Proved::Pending => {}
        }
        if changed {
            out.changed.push(jc.channel_id);
        }
    }
    out
}

/// **Tests** ([`Ctx::chat_link_mode`]): a link's task runs only once the answer to the peer's ChatHave went or waits
/// (as a busy runtime may run the task late).
pub(crate) const LINK_LATE: u8 = 1;
/// **Tests:** as [`LINK_LATE`], and the answer does not wait for the membership: the order of Seedwell 0.1.24 and
/// earlier.
pub(crate) const LINK_OLD_ORDER: u8 = 2;

/// Starts sharing a channel over a session: the membership first, then what we hold. Never waits (the session's
/// reader calls it). The channel is shared at once, so the peer's ChatHave and messages are taken, but nothing of it
/// goes to the peer before its membership ([`link_members`], in the session's chat queue): the answer to its ChatHave
/// waits for it, and a message passed on before it is left to that answer ([`push_messages`]). The peer drops a
/// message whose author it may not post.
pub(crate) fn start_chat_link(ctx: &Arc<Ctx>, peer: &Arc<PeerHandle>, id: FolderId, access: Access) -> tokio::task::JoinHandle<()> {
    peer.link_channel(id, access);
    let (ctx, peer) = (ctx.clone(), peer.clone());
    let (waiting, answered) = *ctx.chat_haves.borrow();
    tokio::spawn(async move {
        if ctx.chat_link_mode.load(std::sync::atomic::Ordering::SeqCst) != 0 {
            let _ = ctx.chat_haves.subscribe().wait_for(|n| n.0 > waiting || n.1 > answered).await;
        }
        let Some(c) = ctx.registry.channel(&id) else {
            link_members(&ctx, &peer, id, None);
            return;
        };
        // An owner: the removals this device asked for and still waits for (as a folder's link does).
        crate::removals::send_waiting(&c.space, &peer).await;
        c.members.write().unwrap_or_else(|e| e.into_inner()).insert(peer.device);
        let _ = ctx.hub.send(HubMsg::MemberSeen { folder: id, device: peer.device });
        let statements: Vec<Statement> = c.membership.read().unwrap_or_else(|e| e.into_inner()).statements().cloned().collect();
        link_members(&ctx, &peer, id, Some(Message::Members(Members { folder_id: id, statements })));
        let have = lock(&c.store).have(id);
        // A member that may hold images this device waits for, or files it downloads.
        if peer.has(seedwell_sync_proto::msg::FEATURE_BLOBS) {
            let room: Arc<dyn Room> = c.clone();
            crate::blobs::kick(&ctx, &room);
            crate::files::resume(&ctx, &room);
        }
        // Not kept while the ChatHave waits for room (a slow peer): a channel left meanwhile goes.
        drop(c);
        let _ = peer.control.send(Message::ChatHave(have)).await;
        crate::blind::send_have(&ctx, &peer, id).await;
    })
}

/// A peer said what it holds: send what it lacks, once the channel's membership went out on the session (the peer
/// drops a message whose author it does not know as a member yet). A higher sequence number of this device's than we
/// know (this device lost its store) moves our counter past it.
///
/// The channel is not kept while this waits (for the membership, for room on a slow peer): one left meanwhile goes.
pub(crate) async fn on_have(ctx: &Arc<Ctx>, peer: &Arc<PeerHandle>, c: Arc<ChannelShared>, have: ChatHave) {
    let mode = ctx.chat_link_mode.load(std::sync::atomic::Ordering::SeqCst);
    let me = *ctx.key.public_key();
    if let Some(high) = have.authors.iter().find(|a| a.author == me).and_then(AuthorHave::highest) {
        let mut s = lock(&c.settings);
        s.seq = s.seq.max(high);
    }
    let old_order = mode == LINK_OLD_ORDER;
    if mode != 0 && !old_order && !peer.members_went(&c.id) {
        ctx.chat_haves.send_modify(|n| n.0 += 1);
    }
    let (id, weak) = (c.id, Arc::downgrade(&c));
    drop(c);
    if (old_order || peer.members_out_wait(&id).await)
        && let Some(c) = weak.upgrade()
    {
        ctx.chat_answers.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if old_order {
            let missing = lock(&c.store).missing_for(&have);
            drop(c);
            for part in batches(missing) {
                if peer.control.send(Message::ChatMessages(ChatMessages { channel_id: id, messages: part })).await.is_err() {
                    break;
                }
            }
        } else {
            // In the session's chat queue: a membership queued before it (a removal) is not overtaken.
            let missing = lock(&c.store).missing_ids(&have);
            push_messages(ctx, peer, &c, missing, false);
        }
    }
    if mode != 0 {
        ctx.chat_haves.send_modify(|n| n.1 += 1);
    }
}

/// Messages from a peer (`from`, over the session `peer`): those whose author may post now are kept, told about and
/// passed on. Those of an author this device does not know as a member yet (its admission still on its way: a peer of
/// Seedwell 0.1.24 or earlier sends them before the membership, another member may pass them on before this device
/// hears of it) are asked for again over that session once the membership admits one of them
/// ([`ask_again_if_admitted`]); a removed author's once an owner lets it in again.
pub(crate) async fn on_messages(ctx: &Arc<Ctx>, from: DeviceId, peer: Option<&PeerHandle>, c: &Arc<ChannelShared>, msgs: Vec<ChatMessage>) {
    let received = now_ms();
    let mut new: Vec<ChatMessage> = Vec::new();
    let mut newly_decrypted: Vec<ChatMessage> = Vec::new();
    let mut unknown: Vec<ChatMessage> = Vec::new();
    let journal = lock(&c.store).journal.clone();
    // Who may post is decided, and what is kept passed on, under the channel's order: a change of the membership
    // queues its Members to the sessions under it too, so one applied meanwhile goes behind these messages, and one
    // applied before decided them.
    // (Signatures checked before: not while other sessions' messages and memberships wait for the order.)
    // Protocol 5: every non-Quick-Send channel requires encrypted messages (fail closed even before RoomKey arrives).
    let is_encrypted_room = lock(&c.quick_send).is_none();
    let msgs: Vec<ChatMessage> = msgs
        .into_iter()
        .filter(|m| m.verify(&c.id))
        // Fail closed: reject plaintext messages in rooms whose authenticated policy requires encryption.
        .filter(|m| !is_encrypted_room || m.kind == MessageKind::Encrypted)
        .collect();
    let mut batch_has_attachments = false;
    let order = lock(&c.order);
    {
        // Snapshot allowed posters from membership BEFORE locking `store` -> `key_ring` (prevents lock-order cycle).
        let allowed: BTreeSet<[u8; 32]> = {
            let m = c.membership.read().unwrap_or_else(|e| e.into_inner());
            msgs.iter().map(|msg| msg.author).filter(|a| m.role(a).is_some_and(|r| r >= Role::ReadWrite)).collect()
        };
        // Strict lock order: store -> key_ring (eliminates race with concurrent sync_room_keys decryption).
        let mut store = lock(&c.store);
        let ring = lock(&c.key_ring);
        for m in msgs {
            if !allowed.contains(&m.author) {
                unknown.push(m);
                continue;
            }
            let (kept, decrypted, has_att) = store.insert_with_index(m.clone(), received, &ring, false);
            if kept {
                batch_has_attachments |= has_att;
                if decrypted {
                    newly_decrypted.push(m.clone());
                }
                new.push(m);
            }
        }
        if batch_has_attachments {
            store.index_images();
        }
    }
    if !unknown.is_empty() {
        // Noted per author that may not post now: one not admitted yet, one at Read only (it may be let write), one
        // removed (a channel's owner may let it in again: a later grant). Until it may post it is never asked for.
        if let Some(p) = peer {
            lock(&p.ask_again).entry(c.id).or_default().note(unknown.iter().map(|m| m.author));
        }
        // (Tests: something happens between the note and the second look.)
        let hook = lock(&ctx.chat_before_recheck).take();
        if let Some(hook) = hook {
            hook();
        }
        // Admitted meanwhile: kept now. Otherwise the change that admits the author comes after the note, and sees it.
        // The note stays: it may be another batch's too, whose messages that change must still ask for (taken off
        // here, a change between its `add` and its look at the sessions found nothing), and a note left costs at most
        // one ChatHave more.
        let allowed2: BTreeSet<[u8; 32]> = {
            let m = c.membership.read().unwrap_or_else(|e| e.into_inner());
            unknown.iter().map(|msg| msg.author).filter(|a| m.role(a).is_some_and(|r| r >= Role::ReadWrite)).collect()
        };
        let mut store = lock(&c.store);
        let ring2 = lock(&c.key_ring);
        let mut extra_att = false;
        for m in unknown {
            if !allowed2.contains(&m.author) {
                ctx.chat_dropped_cannot_post.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            } else {
                let (kept, decrypted, has_att) = store.insert_with_index(m.clone(), received, &ring2, false);
                if kept {
                    extra_att |= has_att;
                    batch_has_attachments |= has_att;
                    if decrypted {
                        newly_decrypted.push(m.clone());
                    }
                    new.push(m);
                }
            }
        }
        if extra_att {
            store.index_images();
        }
    }
    if !new.is_empty() {
        let ids: Vec<[u8; 16]> = new.iter().map(|m| m.id).collect();
        for p in ctx.registry.peers() {
            if p.device != from && p.chat() && p.access(&c.id).is_some() {
                push_messages(ctx, &p, c, ids.clone(), false);
            }
        }
    }
    drop(order);
    // A batch is written at once, after the store is let go (as `ChannelShared::keep` writes one).
    let upto = journal.queued();
    if let Err(e) = write_through(&c.store, &journal, upto) {
        c.problem(format!("the channel's messages could not be saved: {e}"));
    }
    if batch_has_attachments {
        crate::blind::try_unwrap_missing_blobs(ctx, c);
        let room: Arc<dyn Room> = c.clone();
        crate::blobs::kick(ctx, &room);
    }
    announce(ctx, c, &newly_decrypted, Some(from), &seen_names(ctx)).await;
}

/// The membership of channel `c` changed: the session `p` is asked again for what it holds if it sent messages of an
/// author that could not post then (not admitted yet, removed, at Read only), who may post now. True when it asked.
pub(crate) fn ask_again_if_admitted(ctx: &Ctx, c: &ChannelShared, p: &PeerHandle) -> bool {
    let ask = {
        let mut notes = lock(&p.ask_again);
        let Some(noted) = notes.get_mut(&c.id) else { return false };
        // (An answer brings their messages again, and those of authors that still may not post are noted again. Kept
        // while none may post: a removed one may be let in again, one at Read only let write.)
        let ask = noted.ask(|a| c.may_post(a));
        if ask {
            notes.remove(&c.id);
        }
        ask
    };
    if ask {
        ctx.chat_asked_again.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let have = lock(&c.store).have(c.id);
        p.send_shared_now(&c.id, Message::ChatHave(have));
    }
    ask
}

/// Devices' names as this device knows them now: as last seen in a private conversation, then from a session's
/// Hello (and DirectJoin), then (over it) each device's own signed profile in the folders and channels, and this
/// device's own names.
pub(crate) fn seen_names(ctx: &Ctx) -> HashMap<DeviceId, Names> {
    let mut out: HashMap<DeviceId, Names> = ctx.direct.names().into_iter().collect();
    out.extend(ctx.registry.peers().iter().map(|p| (p.device, Names { device: p.name.clone(), user: lock(&p.user_name).clone() })));
    for f in ctx.registry.spaces() {
        out.extend(f.profile_names());
    }
    out.insert(ctx.me, Names { device: lock(&ctx.device_name).clone(), user: lock(&ctx.user_name).clone() });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use seedwell_sync_proto::device::DeviceKey;

    fn msg(key: &DeviceKey, ch: &FolderId, seq: u64, at_ms: u64, body: &str) -> ChatMessage {
        let mut id = [0u8; 16];
        id[..8].copy_from_slice(&seq.to_be_bytes());
        id[8] = key.public_key()[0];
        ChatMessage::sign(key, ch, Draft { id, seq, at_ms, reply_to: None, topic: None, agent: None, kind: MessageKind::Text, body: body.into() }).unwrap()
    }

    #[test]
    fn the_store_keeps_order_survives_a_restart_and_drops_the_oldest_over_its_cap() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.chat");
        let (a, b) = (DeviceKey::from_seed(&[1; 32]), DeviceKey::from_seed(&[2; 32]));
        let ch = FolderId([9; 32]);
        let empty = RoomKeyRing::new();
        let mut s = Store::open(ch, p.clone(), (10, MAX_BYTES), seal(), &empty).unwrap();
        assert!(keep(&mut s, msg(&a, &ch, 1, 100, "one"), 100));
        assert!(keep(&mut s, msg(&b, &ch, 1, 90, "two"), 100));
        assert!(!keep(&mut s, msg(&b, &ch, 1, 90, "two"), 100), "known");
        // Far in the future: shown when it arrived.
        assert!(keep(&mut s, msg(&a, &ch, 2, 10_000_000, "later"), 110));
        let order: Vec<&str> = s.msgs.values().map(|m| m.msg.text().unwrap()).collect();
        assert_eq!(order, ["two", "one", "later"]);
        let have = s.have(ch);
        assert_eq!(have.authors.iter().map(|h| h.ranges.len()).sum::<usize>(), 2);
        drop(s);

        let mut s = Store::open(ch, p.clone(), (10, MAX_BYTES), seal(), &empty).unwrap();
        assert_eq!(s.msgs.len(), 3, "kept on disk");
        assert_eq!(s.highest(a.public_key()), 2);
        let theirs = ChatHave { channel_id: ch, floor_at_ms: 0, authors: vec![AuthorHave::of(*a.public_key(), [1])] };
        let missing: Vec<String> = s.missing_for(&theirs).iter().map(|m| m.text().unwrap().to_string()).collect();
        assert_eq!(missing, ["two", "later"]);
        for i in 3..20 {
            keep(&mut s, msg(&a, &ch, i, 200 + i, "x"), 300);
        }
        assert!(s.msgs.len() <= 10 && s.floor_at_ms > 0);
        assert!(!keep(&mut s, msg(&b, &ch, 2, 1, "too old"), 300), "older than what is kept");
        let n = s.msgs.len();
        drop(s);
        // A cut-off tail is dropped, the rest kept.
        let mut bytes = std::fs::read(&p).unwrap();
        bytes.extend_from_slice(&[40, 1, 2]);
        std::fs::write(&p, &bytes).unwrap();
        assert_eq!(Store::open(ch, p.clone(), (10, MAX_BYTES), seal(), &empty).unwrap().msgs.len(), n);
        std::fs::write(&p, [&b"SWCH\x03"[..]].concat()).unwrap();
        assert!(Store::open(ch, p.clone(), (10, MAX_BYTES), seal(), &empty).err().is_some_and(|e| e.to_string().contains("newer Seedwell")));
    }

    /// Keeps a message and writes it, as [`ChannelShared::keep`] does.
    fn keep(s: &mut Store, m: ChatMessage, received_ms: u64) -> bool {
        let kept = s.insert(m, received_ms, &RoomKeyRing::new());
        s.journal.flush(s.journal.queued()).unwrap();
        kept
    }

    fn seal() -> Sealer {
        Sealer::new([7; 32], MAGIC)
    }

    /// The failure: a write of the messages file fails (Windows: a virus scanner holds the file, and the rename of a
    /// prune's rewrite is refused; a full disk cuts an append off halfway) and the messages it carried are only in
    /// memory, lost on a restart, while their send said it was saved. Every message the store holds must be in its file
    /// after the next write that succeeds, and a send whose message could not be saved is told.
    #[test]
    fn a_failed_write_loses_no_message_and_a_send_not_saved_is_told() {
        use std::sync::atomic::Ordering::SeqCst;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.chat");
        let ch = FolderId([9; 32]);
        let a = DeviceKey::from_seed(&[1; 32]);
        let empty = RoomKeyRing::new();
        let store = Mutex::new(Store::open(ch, p.clone(), (10, MAX_BYTES), seal(), &empty).unwrap());
        let journal = lock(&store).journal.clone();
        let send = |seq: u64| keep_in(&store, msg(&a, &ch, seq, 1_000 + seq, "m"), 5_000, &empty);
        for seq in 1..=4 {
            assert!(send(seq).unwrap());
        }
        // An append cut off halfway: the file is written anew at once, and the send is saved.
        journal.test_fail.store(1, SeqCst);
        assert!(send(5).unwrap());
        // The write and the whole file anew both refused: the sender is told. The next send saves both.
        journal.test_fail.store(2, SeqCst);
        assert!(send(6).is_err(), "a message that could not be saved is not said to be");
        assert!(send(7).unwrap());
        // Over the cap: the prune's rewrite (its rename) refused, then written anew.
        for seq in 8..=10 {
            assert!(send(seq).unwrap());
        }
        journal.test_fail.store(1, SeqCst);
        assert!(send(11).unwrap());
        assert!(lock(&store).floor_at_ms > 0, "it pruned");
        assert!(send(12).unwrap());
        let held: Vec<Key> = lock(&store).msgs.keys().copied().collect();
        drop(store);
        let again = Store::open(ch, p, (10, MAX_BYTES), seal(), &empty).unwrap();
        assert_eq!(again.msgs.keys().copied().collect::<Vec<_>>(), held, "the file holds every message held");
    }

    /// The failure: with the file written after the store's lock is let go, writes of messages kept at once on several
    /// threads land out of turn: an append lost under a whole rewrite made before it, an older rewrite renamed over a
    /// newer one, or a record written twice. Every message the store holds must be in its file after a restart, and
    /// nothing else. (A cap of 40 makes it drop its oldest, and write the whole file anew, again and again.)
    #[test]
    fn messages_kept_at_once_on_several_threads_are_all_in_the_file_in_the_stores_order() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.chat");
        let ch = FolderId([9; 32]);
        let empty = RoomKeyRing::new();
        let store = Arc::new(Mutex::new(Store::open(ch, p.clone(), (40, MAX_BYTES), seal(), &empty).unwrap()));
        let threads: Vec<_> = (0..6u8)
            .map(|t| {
                let store = store.clone();
                std::thread::spawn(move || {
                    let key = DeviceKey::from_seed(&[t + 1; 32]);
                    let empty = RoomKeyRing::new();
                    for seq in 1..=60u64 {
                        // (One older than what the store keeps by now is refused: not kept, not written.)
                        keep_in(&store, msg(&key, &ch, seq, 1_000 + seq * 10 + u64::from(t), "m"), 5_000, &empty).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let held: Vec<Key> = lock(&store).msgs.keys().copied().collect();
        drop(store);
        let again = Store::open(ch, p.clone(), (40, MAX_BYTES), seal(), &empty).unwrap();
        let on_disk: Vec<Key> = again.msgs.keys().copied().collect();
        assert_eq!(on_disk, held, "the file holds what the store held");
        // Opened without dropping or mending anything: no record twice (which would have made it prune or count).
        let bytes = std::fs::read(&p).unwrap();
        let mut r = Reader::new(bytes.strip_prefix(MAGIC).unwrap());
        r.varint("format").unwrap();
        let mut records = 0;
        while r.remaining() > 0 {
            r.bytes(usize::MAX >> 1, "record").unwrap();
            records += 1;
        }
        assert_eq!(records, held.len(), "each message once");
    }

    #[test]
    fn messages_are_sealed_on_disk_and_a_file_in_the_clear_is_sealed_when_opened() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.chat");
        let a = DeviceKey::from_seed(&[1; 32]);
        let ch = FolderId([9; 32]);
        let empty = RoomKeyRing::new();
        let found = |needle: &[u8]| std::fs::read(&p).unwrap().windows(needle.len()).any(|w| w == needle);

        // Format 1, as 0.1.8 wrote it: records in the clear.
        let mut old = MAGIC.to_vec();
        put_varint(&mut old, FORMAT_CLEAR);
        for (seq, text) in [(1, "first secret words"), (2, "second secret words")] {
            let mut rec = Vec::new();
            put_varint(&mut rec, 100 + seq);
            msg(&a, &ch, seq, 100 + seq, text).put(&mut rec);
            put_bytes(&mut old, &rec);
        }
        std::fs::write(&p, &old).unwrap();
        assert!(found(b"secret words"));
        let mut s = Store::open(ch, p.clone(), (10, MAX_BYTES), seal(), &empty).unwrap();
        assert_eq!(s.msgs.len(), 2, "kept");
        assert!(!found(b"secret words"), "sealed once opened");
        keep(&mut s, msg(&a, &ch, 3, 103, "third secret words"), 103);
        assert!(!found(b"secret words"), "a new message is appended sealed");
        drop(s);

        let texts = |s: &Store| s.msgs.values().map(|m| m.msg.text().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(texts(&Store::open(ch, p.clone(), (10, MAX_BYTES), seal(), &empty).unwrap()), ["first secret words", "second secret words", "third secret words"]);
        // Its key gone (the Keychain lost it): nothing can be read, the file starts over and the members send the
        // messages again.
        let s = Store::open(ch, p.clone(), (10, MAX_BYTES), Sealer::new([8; 32], MAGIC), &empty).unwrap();
        assert!(s.msgs.is_empty());
    }

    #[test]
    fn agent_access_names() {
        for a in [AgentAccess::Off, AgentAccess::Read, AgentAccess::ReadPost] {
            assert_eq!(AgentAccess::parse(a.name()), Some(a));
        }
        assert_eq!(AgentAccess::parse("read_post"), Some(AgentAccess::ReadPost));
        assert_eq!(AgentAccess::parse("all"), None);
        assert!(AgentAccess::Off < AgentAccess::Read && AgentAccess::Read < AgentAccess::ReadPost);
    }

    #[test]
    fn the_wake_up_command_reads_the_message_on_stdin_and_is_stopped_after_its_time() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        // (cmd.exe on Windows: findstr copies standard input; a command there gets no arguments either.)
        #[cfg(unix)]
        let (cmd, want) = (format!("cat > '{}'; echo \"$#\" >> '{}'", out.display(), out.display()), "{\"body\":\"hi\"}\n0\n");
        #[cfg(windows)]
        let (cmd, want) = (format!("findstr \"^\" > \"{}\"", out.display()), "{\"body\":\"hi\"}\n");
        let t = Duration::from_secs(5);
        run_wake(&cmd, &FolderId([1; 32]), "{\"body\":\"hi\"}", dir.path(), t).unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap().replace("\r\n", "\n"), want, "on stdin, no arguments");
        assert!(run_wake("exit 3", &FolderId([1; 32]), "{}", dir.path(), t).is_err());
        // A big message to a command that exits without reading it: no SIGPIPE, no error from the input.
        let big = format!("{{\"body\":\"{}\"}}", "x".repeat(100_000));
        run_wake(if cfg!(windows) { "rem" } else { "true" }, &FolderId([1; 32]), &big, dir.path(), t).unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "the input file is gone");
    }

    #[test]
    fn a_command_that_never_reads_is_stopped_and_the_next_message_still_runs() {
        let dir = tempfile::tempdir().unwrap();
        let s = seedwell_sync_proto::keys::FolderSecret::from_bytes([3; 32]);
        let id = FolderId::of_public_key(s.public_key());
        let space = Space::new(id, SpaceKind::Channel, FolderKey::Member(*s.public_key()), None, Membership::new(*s.public_key()), dir.path().join("m"), None, BTreeMap::new(), "x".into());
        let store = Store::open(id, dir.path().join("x.chat"), (10, MAX_BYTES), seal(), &RoomKeyRing::new()).unwrap();
        let blobs = Blobs::new(dir.path().join("x.blobs"), seal());
        let files = Files::open(dir.path().join("x.files"), seal());
        let c = ChannelShared { space: Arc::new(space), store: Mutex::new(store), settings: Mutex::new(Settings::default()), wake: Mutex::new(None), wake_dir: dir.path().to_path_buf(), blobs, files, order: Mutex::new(()), quick_send: Mutex::new(None), key_ring: Mutex::new(RoomKeyRing::new()) };
        // More than a pipe holds, to a command that never reads: stopped after its time.
        let started = std::time::Instant::now();
        let sleep = if cfg!(windows) { "ping -n 61 127.0.0.1 >NUL" } else { "sleep 60" };
        wake(&c, sleep, format!("{{\"body\":\"{}\"}}", "y".repeat(70 * 1024)));
        let out = dir.path().join("second");
        #[cfg(unix)]
        let copy = format!("cat > '{}'", out.display());
        #[cfg(windows)]
        let copy = format!("findstr \"^\" > \"{}\"", out.display());
        wake(&c, &copy, "{\"body\":\"next\"}".into());
        while !out.exists() || std::fs::read_to_string(&out).unwrap().is_empty() {
            assert!(started.elapsed() < Duration::from_secs(20), "the second message never ran");
            std::thread::sleep(Duration::from_millis(50));
        }
        let took = started.elapsed();
        assert!(took >= Duration::from_secs(2) && took < Duration::from_secs(10), "{took:?}");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "{\"body\":\"next\"}\n");
    }
}
