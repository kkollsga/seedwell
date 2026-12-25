//! The messages two devices exchange inside TLS, one per frame ([`crate::codec`]).
//!
//! The decoder checks structure and caps: lengths, counts, UTF-8, enum values, sorted version vectors. Policy is
//! the receiver's: paths ([`crate::model::validate_path`], so one bad entry can be skipped without dropping its
//! whole batch), signatures ([`crate::sign::WriterTable`]) and membership ([`crate::members::Membership`]).
//!
//! How the format may change is in `PROTOCOL.md` (next to this crate's sources); in short:
//! * bytes after the last field of a message are ignored, so a later version can append fields that older devices
//!   skip;
//! * every record in a list (a folder of a [`Join`], an index entry, a statement, a progress update, an address
//!   record) carries its length, so it can grow the same way, and a record holding a value this version does not
//!   know (a file kind, a role) is skipped rather than failing its message;
//! * a frame of an unknown type decodes to [`Message::Unknown`], which the session ignores;
//! * behaviour that both sides must support is a feature bit ([`FEATURES`]) or a protocol version
//!   ([`PROTOCOL`], [`MIN_PROTOCOL`]), agreed in the [`Hello`]s ([`agree`]).

use crate::codec::{
    DecodeError, FLAG_COMPRESSED, Frame, Reader, put_bool, put_bytes, put_ivarint, put_len, put_str, put_varint,
};
use crate::device::{self, DeviceKey};
use crate::ids::{DeviceId, FolderId, ShortId};
use crate::keys::Proof;
use crate::model::{
    ChunkRef, Counter, FileInfo, FileKind, IndexEntry, MAX_CHUNK, MAX_COUNTERS, MAX_PATH, SignedFile, Version,
};
use crate::members::Statement;
use crate::sign::{flags_byte, kind_byte};

/// The highest protocol version this build speaks (in [`Hello`]). 2 is 0.1.6's, the first release with sync; 3 is
/// 0.1.19's: an index entry may be an unhashed file (a size and no chunks, [`crate::model::FileInfo::is_unhashed`]),
/// fetched with [`StreamRequest`] and [`StreamData`]. 4 is 0.1.20's: *Read only* is a folder setting its owners sign
/// ([`crate::members::Body::ReadOnly`], statement kind 12), and while it is on only the owners' versions count.
/// 5 is Chat-first encrypted rooms: owner-managed room epoch keys ([`crate::members::Body::RoomKey`], kind 13),
/// authenticated private sub-chats ([`crate::members::Body::SubChat`], kind 14), member X25519 keys (kind 15),
/// fail-closed encrypted chat messages (`MessageKind::Encrypted`), and optional blind storage (`FEATURE_BLIND_STORE`).
pub const PROTOCOL: u32 = 5;
/// The lowest protocol version this build still speaks. Protocol 5 raises it at once so older peers never silently
/// post plaintext into encrypted rooms or mishandle `MessageKind::Encrypted`.
pub const MIN_PROTOCOL: u32 = 5;
/// Most bytes one [`StreamRequest`] asks for: the receiver asks for an unhashed file in pieces of this, in order.
pub const STREAM_PIECE: u32 = 8 << 20;
/// Feature bit 0: channels, their topics and private messages (in 0.1.6, the baseline, so every device has it; the
/// bit documents the mechanism). Sessions that both have it carry types 17 to 22. Sessions that both have it carry [`ChatJoin`], [`ChatHave`] and
/// [`ChatMessages`]; a device without it is never sent them.
pub const FEATURE_CHAT: u64 = 1 << 0;
/// Feature bit 1 (0.1.9): private messages travel only between their two devices, over a session between them
/// that no other device relays, and a conversation may hold a session of its own ([`DirectJoin`], type 23). A
/// device with it takes a private message only from its author, sends one only to its recipient, and sends only
/// its own key record. A device without it is not written to privately.
pub const FEATURE_DIRECT: u64 = 1 << 1;
/// Feature bit 2: answers [`HoldQuery`] (type 24) with a [`HoldReply`] (type 25). Only a device with it is asked.
pub const FEATURE_HOLDS: u64 = 1 << 2;
/// Feature bit 3: answers [`RenameRequest`] (type 26) with a [`RenameReply`] (type 27). Only a device with it is asked.
pub const FEATURE_RENAMES: u64 = 1 << 3;
/// Feature bit 4 (0.1.13): a device's own devices trust each other. Sessions that both have it carry [`DevicesJoin`]
/// (type 28) and the [`Proof::Sibling`] proof (kind 6); a device without it is never sent either.
pub const FEATURE_DEVICES: u64 = 1 << 4;
/// Feature bit 5 (0.1.15): images and files in chat messages. Sessions that both have it carry [`BlobWant`] (type 29)
/// and [`BlobData`] (type 30); only a device with it is asked for an attachment's bytes.
pub const FEATURE_BLOBS: u64 = 1 << 5;
/// Feature bit 6 (0.1.20): answers [`ReachAsk`] (type 33) with a [`ReachAnswer`] (type 34): it dials the asker back
/// to tell it whether other devices can reach it (SPEC §7G.3, *Can other devices reach this one*). Only a device with
/// it is asked.
pub const FEATURE_REACH: u64 = 1 << 6;
/// Feature bit 7 (protocol 5): blind storage of opaque encrypted objects (private sub-chat invitations/messages,
/// encrypted attachments, and optional offline direct messages) across parent-channel peers without granting room
/// membership or decryption keys.
pub const FEATURE_BLIND_STORE: u64 = 1 << 7;
/// The optional behaviours this build supports, one bit each; a session uses those both sides have (the AND). A new
/// one takes the next free bit, documented here and in `PROTOCOL.md`; bits are never reused.
pub const FEATURES: u64 = FEATURE_CHAT
    | FEATURE_DIRECT
    | FEATURE_HOLDS
    | FEATURE_RENAMES
    | FEATURE_DEVICES
    | FEATURE_BLOBS
    | FEATURE_REACH
    | FEATURE_BLIND_STORE;
/// Most bytes of a blob in one [`BlobData`].
pub const MAX_BLOB_CHUNK: usize = 1 << 20;

/// Where an attachment asked for belongs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlobScope {
    /// A channel's message names it.
    Channel(FolderId),
    /// A private message between the two devices of this session names it (asked only over a direct session).
    Direct,
}

/// Type 29 (feature [`FEATURE_BLOBS`]): asks for part of an attachment by its hash: an image, a file's piece table or a
/// piece of a file a message names ([`crate::attach`]). Answered with a [`BlobData`] of the same id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobWant {
    /// Matches the [`BlobData`].
    pub id: u32,
    /// The channel, or the private conversation of the two devices.
    pub scope: BlobScope,
    /// SHA-256 of the blob (an image, a piece table, or a whole file whose piece is asked for).
    pub hash: [u8; 32],
    /// Where the part starts.
    pub offset: u64,
    /// Its length, at most [`MAX_BLOB_CHUNK`].
    pub len: u32,
}

/// Whether a [`BlobData`] carries the part asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlobCode {
    /// Here it is.
    Ok,
    /// The sender does not hold the blob (yet).
    Missing,
    /// Not for the asker (the channel is not shared with it, the request is bad).
    Refused,
    /// The sender had it and has it no more: the file was changed, moved or deleted, or its sender stopped sharing
    /// it. Asking again will not help.
    Gone,
}

/// Type 30 (feature [`FEATURE_BLOBS`]): the answer to a [`BlobWant`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobData {
    /// The request's id.
    pub id: u32,
    /// Whether the part is here.
    pub code: BlobCode,
    /// The whole blob's size.
    pub total: u64,
    /// The part (empty unless [`BlobCode::Ok`]).
    pub data: Vec<u8>,
}
/// Type 33 (feature [`FEATURE_REACH`]): "can you reach me at `addr`?" The receiver opens a TCP connection to `addr`
/// (and closes it at once) only when `addr`'s IP is the one it sees the session come from, so a device can only have
/// itself dialed; otherwise, and over a relayed session, it answers [`ReachOutcome::NotTried`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReachAsk {
    /// Matches the [`ReachAnswer`].
    pub id: u32,
    /// Where the asker listens, as it believes the receiver can dial it (`ip:port`, at most [`MAX_ADDR`] bytes).
    pub addr: String,
}

/// What a dial back for a [`ReachAsk`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReachOutcome {
    /// The connection opened: something listens there and lets the receiver in.
    Connected,
    /// It did not open (no answer in time, refused, unreachable).
    Failed,
    /// Not tried: the address is not the one the session comes from, the session is relayed, or the receiver was
    /// asked too often. Says nothing about the asker.
    NotTried,
}

/// Type 34 (feature [`FEATURE_REACH`]): the answer to a [`ReachAsk`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReachAnswer {
    /// The ask's id.
    pub id: u32,
    /// What the dial back did.
    pub outcome: ReachOutcome,
}

/// Type 35 (0.1.20, protocol 4): an admin's request that an owner's device remove `device` from a folder (SPEC §7G.1
/// *Removing a device*). Only owners sign membership changes: the owner's device that receives it checks that `by` is an
/// admin of the folder now and `device` a user there (not an owner or an admin, nor one of the owner's own devices),
/// then signs the removal by itself, with no question to its user, and answers with a [`RemoveReply`]. Signed with the
/// admin's device key over [`RemoveRequest::payload`], so it says who asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoveRequest {
    /// The folder.
    pub folder_id: FolderId,
    /// The device to remove (its public key).
    pub device: [u8; 32],
    /// The serial of the owners' latest statement about `device` the admin knew when it asked (0: none). An owner's
    /// device that holds a later one refuses: the owners decided about the device since (no clocks are compared).
    pub seen: u64,
    /// When the admin asked (its clock; shown only).
    pub at_s: u64,
    /// The admin's device key.
    pub by: [u8; 32],
    /// `by`'s signature.
    pub sig: [u8; 64],
}

impl RemoveRequest {
    /// The request of admin `key` to remove `device` from `folder_id`, knowing the owners' statements about it up to
    /// serial `seen`, signed.
    pub fn new(key: &DeviceKey, folder_id: FolderId, device: [u8; 32], seen: u64, at_s: u64) -> RemoveRequest {
        let by = *key.public_key();
        RemoveRequest { folder_id, device, seen, at_s, by, sig: key.sign(&Self::payload(&folder_id, &device, seen, at_s, &by)) }
    }

    /// What is signed: `"seedwell-sync/v1/remove-request" ‖ folder_id ‖ device ‖ seen (u64 BE) ‖ at_s (u64 BE) ‖ by`.
    pub fn payload(folder_id: &FolderId, device: &[u8; 32], seen: u64, at_s: u64, by: &[u8; 32]) -> Vec<u8> {
        [REMOVE_REQUEST.as_bytes(), &folder_id.0, device, &seen.to_be_bytes(), &at_s.to_be_bytes(), by].concat()
    }

    /// The signature is `by`'s.
    pub fn verify(&self) -> bool {
        device::verify(&self.by, &Self::payload(&self.folder_id, &self.device, self.seen, self.at_s, &self.by), &self.sig)
    }
}

/// The domain of a [`RemoveRequest`]'s signature.
const REMOVE_REQUEST: &str = "seedwell-sync/v1/remove-request";

/// Most bytes of a [`RemoveReply`]'s reason.
pub const MAX_REMOVE_REASON: usize = 300;

/// Type 36 (0.1.20, protocol 4): an owner's device's answer to a [`RemoveRequest`]: the removal is signed (`refused`
/// `None`), or not, and why (shown to the admin's user).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoveReply {
    /// The folder.
    pub folder_id: FolderId,
    /// The device the request named.
    pub device: [u8; 32],
    /// Why it was refused (at most [`MAX_REMOVE_REASON`] bytes); `None`: done.
    pub refused: Option<String>,
}

/// Channels in one [`ChatJoin`].
pub const MAX_JOIN_CHANNELS: usize = 1024;
/// Messages in one [`ChatMessages`] (and [`DirectMessages`]).
pub const MAX_CHAT_MESSAGES: usize = 1000;
/// Records in one [`DirectKeys`].
pub const MAX_DIRECT_KEYS: usize = 1024;

/// Longest client string (`Seedwell <version>`), bytes.
pub const MAX_CLIENT: usize = 128;
/// Longest device name, in characters.
pub const MAX_DEVICE_NAME: usize = 64;
/// Folders in one [`Join`].
pub const MAX_JOIN_FOLDERS: usize = 1024;
/// Proofs per folder in a [`Join`] (a member sends 1 or 2 grants, a joining device 1 invitation).
pub const MAX_PROOFS: usize = 8;
/// Bytes of one proof.
pub const MAX_PROOF_BYTES: usize = 1024;
/// Statements in one [`Members`].
pub const MAX_STATEMENTS: usize = crate::members::MAX_STATEMENTS;
/// Entries in one [`Index`] batch.
pub const MAX_INDEX_ENTRIES: usize = 1000;
/// Chunks of one file. At most 36 bytes each on the wire, so one entry with this many still fits a frame; that is
/// about 1.5 TiB at the 4 MiB average chunk.
pub const MAX_CHUNKS: usize = 400_000;
/// Bytes of data in one [`Response`] or [`RelayData`]: one chunk.
pub const MAX_DATA: usize = MAX_CHUNK as usize;
/// Updates in one [`Progress`].
pub const MAX_PROGRESS_UPDATES: usize = 1000;
/// Address records in one [`Addresses`].
pub const MAX_RECORDS: usize = 256;
/// Addresses (or hole-punch candidates) in one record or message.
pub const MAX_ADDRS: usize = 32;
/// Longest address or relay string, bytes.
pub const MAX_ADDR: usize = 256;
/// Longest [`Close`] reason, bytes.
pub const MAX_REASON: usize = 256;

/// Type 1, first in each direction: who is talking, and which protocol versions and features it speaks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    /// The highest version it speaks ([`PROTOCOL`]).
    pub protocol: u32,
    /// `Seedwell <version>`.
    pub client: String,
    /// The device's name as its owner set it (at most [`MAX_DEVICE_NAME`] characters).
    pub device_name: String,
    /// The lowest version it speaks ([`MIN_PROTOCOL`]; read as `protocol` when absent).
    pub min_protocol: u32,
    /// Its optional behaviours ([`FEATURES`]; 0 when absent).
    pub features: u64,
    /// Protocol 5: sender's X25519 public key (authenticated by the TLS peer key), so owners can wrap room
    /// encryption keys atomically at admission time without an extra round-trip.
    pub x25519: Option<[u8; 32]>,
}

impl Hello {
    /// This build's Hello.
    pub fn new(client: String, device_name: String) -> Hello {
        Hello { protocol: PROTOCOL, client, device_name, min_protocol: MIN_PROTOCOL, features: FEATURES, x25519: None }
    }
}

/// Why two devices cannot talk: their protocol ranges do not overlap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Incompatible {
    /// The other device's newest version is below what this one still speaks: it must be updated.
    PeerTooOld,
    /// This device's newest version is below what the other one still speaks: this one must be updated.
    PeerTooNew,
}

/// What a session runs at: the version both speak and the features both have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Agreed {
    /// The protocol version.
    pub protocol: u32,
    /// The feature bits both sides have.
    pub features: u64,
}

/// The version two devices speak: the lower of their highest, if both still speak it.
pub fn agree(mine: &Hello, theirs: &Hello) -> Result<Agreed, Incompatible> {
    let protocol = mine.protocol.min(theirs.protocol);
    if protocol < mine.min_protocol {
        return Err(Incompatible::PeerTooOld);
    }
    if protocol < theirs.min_protocol {
        return Err(Incompatible::PeerTooNew);
    }
    Ok(Agreed { protocol, features: mine.features & theirs.features })
}

/// One folder in a [`Join`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinFolder {
    /// The folder.
    pub folder_id: FolderId,
    /// The statements that make the sender a member, or the invitation it redeems ([`Proof`]).
    pub proofs: Vec<Proof>,
    /// The sender's index id for this folder (a new one means "my sequence numbers started again").
    pub my_index_id: u64,
    /// The receiver's index id as the sender last saw it.
    pub your_index_id: u64,
    /// The receiver's highest sequence the sender has, under `your_index_id`.
    pub your_max_seq: u64,
}

/// Most files one [`HoldQuery`] asks about.
pub const MAX_HOLD_FILES: usize = 1000;

/// Type 24: does the receiver hold these versions now (SPEC §7G.11, freeing space)? The sender is about to let go of
/// its copies and frees only what the answer confirms. A receiver that does not know the type ignores it (no answer:
/// the sender keeps its copies).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoldQuery {
    /// Matches the [`HoldReply`].
    pub id: u32,
    /// The folder.
    pub folder_id: FolderId,
    /// The files, at most [`MAX_HOLD_FILES`].
    pub files: Vec<HeldFile>,
}

/// A version asked about in a [`HoldQuery`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldFile {
    /// Its path.
    pub path: String,
    /// The version.
    pub version: Version,
    /// [`crate::model::FileInfo::content_digest`] of it.
    pub content: [u8; 32],
}

/// Type 25: the answer to a [`HoldQuery`], one flag per file, in its order: held now, with this content, and (when
/// the receiver is on demand itself) it ranks above the asker, so the asker may rely on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoldReply {
    /// The query's id.
    pub id: u32,
    /// Yes or no, per file.
    pub held: Vec<bool>,
}

/// Type 26: rename `from` to `to` (SPEC §7G.11): the sender, an on-demand writer without the bytes, asks the receiver,
/// which announces them held, to make the rename (a device records a version only if it holds its bytes). The receiver
/// renames as its own change when the sender writes the folder, its records are what the sender saw (`seen`) and it
/// holds every file there; the result reaches the sender by normal sync. A receiver that does not know the type ignores
/// it (no answer: the sender says the rename needs a device that has the files).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenameRequest {
    /// Matches the [`RenameReply`].
    pub id: u32,
    /// The folder.
    pub folder_id: FolderId,
    /// The path renamed (a file, or a folder and everything below it).
    pub from: String,
    /// Its new path.
    pub to: String,
    /// A digest of the paths and versions at and below `from` the sender has.
    pub seen: [u8; 32],
    /// The receiver starts the rename only within this many milliseconds of receiving the request (else it answers
    /// [`RenameOutcome::Busy`]); it answers with the outcome either way.
    pub ttl_ms: u32,
}

/// What became of a [`RenameRequest`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenameOutcome {
    /// Renamed, as the receiver's own change (on its way to the sender).
    Done,
    /// Not renamed, and it will not be (the reason says why).
    Refused,
    /// Not renamed: it could not start in time. It will not be.
    Busy,
}

/// Most bytes of a [`RenameReply`]'s reason.
pub const MAX_RENAME_REASON: usize = 512;

/// Type 27: the answer to a [`RenameRequest`]: renamed, or why not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenameReply {
    /// The request's id.
    pub id: u32,
    /// What became of it.
    pub outcome: RenameOutcome,
    /// Why not (empty when done).
    pub reason: String,
}

/// Type 2: the folders the sender shares with the receiver, and its proof for each.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Join {
    /// The folders.
    pub folders: Vec<JoinFolder>,
}

/// Type 3: membership statements of a folder the sender knows (each checked on arrival,
/// [`crate::members::Membership::add`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Members {
    /// The folder.
    pub folder_id: FolderId,
    /// The statements.
    pub statements: Vec<Statement>,
}

/// Type 16: the folder secret `S`, from an owner to a device it made a co-owner. Sent only inside the TLS
/// session, only to a device whose grant says Owner; the receiver checks that it gives the folder's key.
#[derive(Clone, PartialEq, Eq)]
pub struct OwnerKey {
    /// The folder.
    pub folder_id: FolderId,
    /// `S`.
    pub secret: [u8; 32],
}

impl std::fmt::Debug for OwnerKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "OwnerKey({:?})", self.folder_id)
    }
}

/// Type 4: a batch of the sender's index (at most 1000 entries or about 1 MiB).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Index {
    /// The folder.
    pub folder_id: FolderId,
    /// The sender's index id the sequences belong to.
    pub index_id: u64,
    /// Part of a full send (the receiver replaces what it had) rather than an update.
    pub full: bool,
    /// The entries.
    pub entries: Vec<IndexEntry>,
    /// The last batch of a full send.
    pub done: bool,
}

/// Type 5: a request for bytes of a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// Matches the [`Response`].
    pub id: u32,
    /// The folder.
    pub folder_id: FolderId,
    /// The file.
    pub path: String,
    /// First byte.
    pub offset: u64,
    /// Bytes wanted (one chunk).
    pub len: u32,
    /// SHA-256 the bytes must have (the chunk's hash in a signed entry).
    pub hash: [u8; 32],
    /// Read from the sender's temporary file of a download in progress.
    pub from_temp: bool,
}

/// How a [`Request`] went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResponseCode {
    /// 0: here is the data.
    Ok,
    /// 1: failed (also any code this version does not know).
    Generic,
    /// 2: no such file.
    NoSuchFile,
    /// 3: the request was invalid.
    Invalid,
    /// 4: busy, ask someone else or later.
    Busy,
    /// 5 (protocol 3, [`StreamData`] only): the file changed while it was read; nothing of it was recorded. Ask again
    /// once its new version is announced.
    Changed,
}

impl ResponseCode {
    fn byte(self) -> u8 {
        match self {
            ResponseCode::Ok => 0,
            ResponseCode::Generic => 1,
            ResponseCode::NoSuchFile => 2,
            ResponseCode::Invalid => 3,
            ResponseCode::Busy => 4,
            ResponseCode::Changed => 5,
        }
    }

    fn from_byte(b: u8) -> Self {
        match b {
            0 => ResponseCode::Ok,
            2 => ResponseCode::NoSuchFile,
            3 => ResponseCode::Invalid,
            4 => ResponseCode::Busy,
            5 => ResponseCode::Changed,
            // A newer peer's code still means the request failed.
            _ => ResponseCode::Generic,
        }
    }
}

/// Type 6: the answer to a [`Request`].
#[derive(Clone, PartialEq, Eq)]
pub struct Response {
    /// The request's id.
    pub id: u32,
    /// How it went.
    pub code: ResponseCode,
    /// The bytes (empty unless `code` is `Ok`).
    pub data: Vec<u8>,
}

impl std::fmt::Debug for Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Response {{ id: {}, code: {:?}, data: {} bytes }}", self.id, self.code, self.data.len())
    }
}

/// Type 31 (protocol 3): a piece of an unhashed file (SPEC §7G.11, *hashed when first fetched*), asked of the version's
/// maker in order from the first byte; it reads the piece once, hashing it as it goes. Answered with a [`StreamData`]
/// of the same id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamRequest {
    /// Matches the [`StreamData`].
    pub id: u32,
    /// The folder.
    pub folder_id: FolderId,
    /// The file.
    pub path: String,
    /// The unhashed version asked for.
    pub version: Version,
    /// First byte: 0, or where the last piece ended.
    pub offset: u64,
    /// Bytes wanted (at most [`STREAM_PIECE`]; less only for the file's last piece).
    pub len: u32,
}

/// Type 32 (protocol 3): the answer to a [`StreamRequest`].
#[derive(Clone, PartialEq, Eq)]
pub struct StreamData {
    /// The request's id.
    pub id: u32,
    /// How it went ([`ResponseCode::Busy`]: a piece out of order, start again from 0; [`ResponseCode::Changed`]: the
    /// file changed while it was read).
    pub code: ResponseCode,
    /// The bytes (empty unless `code` is `Ok`).
    pub data: Vec<u8>,
    /// The chunks that ended inside the bytes sent so far and were not sent before, in order.
    pub chunks: Vec<ChunkRef>,
    /// With the file's last piece: the maker's signature of the version asked for with its chunk list, the chunks
    /// sent in all the pieces (the receiver puts the version together from what it asked for and what came, and
    /// checks the signature against it). Only a signature: a whole chunk list would not fit in the last frame of a
    /// file of a terabyte or so.
    pub sig: Option<[u8; 64]>,
}

impl std::fmt::Debug for StreamData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "StreamData {{ id: {}, code: {:?}, data: {} bytes, chunks: {}, last: {} }}", self.id, self.code, self.data.len(), self.chunks.len(), self.sig.is_some())
    }
}

/// One file in a [`Progress`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgressUpdate {
    /// The file.
    pub path: String,
    /// The version being downloaded.
    pub version: Version,
    /// Chunk indexes the sender has of it (in its temporary file). Empty: forget this file.
    pub have: Vec<u32>,
}

/// Type 7: which chunks of files in progress the sender already has, so others can fetch them from it early.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Progress {
    /// The folder.
    pub folder_id: FolderId,
    /// The files.
    pub updates: Vec<ProgressUpdate>,
}

/// Where a device can be reached, signed by that device.
#[derive(Clone, PartialEq, Eq)]
pub struct AddressRecord {
    /// The device's public key (and signer).
    pub device_pk: [u8; 32],
    /// Addresses (`ip:port`, `utp://…`; the net layer's syntax).
    pub addrs: Vec<String>,
    /// A relay it can be reached through, or empty.
    pub relay: String,
    /// When it was issued, Unix seconds (a newer record replaces an older one).
    pub issued_s: u64,
    /// Ed25519 by `device_pk` over [`AddressRecord::signed_payload`].
    pub sig: [u8; 64],
}

const ADDRESSES: &str = "seedwell-sync/v1/addresses";

impl AddressRecord {
    /// A record signed by `key`.
    pub fn sign(key: &DeviceKey, addrs: Vec<String>, relay: String, issued_s: u64) -> Self {
        let mut r = AddressRecord { device_pk: *key.public_key(), addrs, relay, issued_s, sig: [0; 64] };
        r.sig = key.sign(&r.signed_payload());
        r
    }

    /// The signed bytes, in the same style as [`crate::sign::file_payload`] (big-endian, `str` = u32 length ‖
    /// UTF-8): `"seedwell-sync/v1/addresses" ‖ device_pk ‖ u32 n ‖ n × str(addr) ‖ str(relay) ‖ u64 issued_s`.
    pub fn signed_payload(&self) -> Vec<u8> {
        let mut out = ADDRESSES.as_bytes().to_vec();
        out.extend_from_slice(&self.device_pk);
        out.extend_from_slice(&(self.addrs.len() as u32).to_be_bytes());
        for a in self.addrs.iter().chain(std::iter::once(&self.relay)) {
            out.extend_from_slice(&(a.len() as u32).to_be_bytes());
            out.extend_from_slice(a.as_bytes());
        }
        out.extend_from_slice(&self.issued_s.to_be_bytes());
        out
    }

    /// Whether `device_pk` signed this record.
    pub fn verify(&self) -> bool {
        device::verify(&self.device_pk, &self.signed_payload(), &self.sig)
    }
}

impl std::fmt::Debug for AddressRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddressRecord")
            .field("device", &DeviceId::of_public_key(&self.device_pk))
            .field("addrs", &self.addrs)
            .field("relay", &self.relay)
            .field("issued_s", &self.issued_s)
            .finish_non_exhaustive()
    }
}

/// Type 8: where devices can be reached (peer exchange).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Addresses {
    /// The records.
    pub records: Vec<AddressRecord>,
}

/// Type 10: the sender is closing the session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Close {
    /// Why, for the other side's log.
    pub reason: String,
}

/// Type 11: asks a common peer to introduce the sender to `target`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rendezvous {
    /// The device to reach.
    pub target: DeviceId,
    /// The sender's candidate addresses.
    pub candidates: Vec<String>,
}

/// Type 12: sent by the common peer to both sides: punch towards these candidates at this time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Introduce {
    /// The other device.
    pub from: DeviceId,
    /// Its candidate addresses.
    pub candidates: Vec<String>,
    /// When both sides start punching, Unix milliseconds.
    pub punch_at_ms: u64,
}

/// Type 13: member relay, open a byte pipe to `target`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayOpen {
    /// The device at the other end.
    pub target: DeviceId,
    /// The pipe's id in this session.
    pub session: u64,
}

/// Type 14: bytes for a relay pipe.
#[derive(Clone, PartialEq, Eq)]
pub struct RelayData {
    /// The pipe.
    pub session: u64,
    /// The bytes.
    pub data: Vec<u8>,
}

impl std::fmt::Debug for RelayData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RelayData {{ session: {}, data: {} bytes }}", self.session, self.data.len())
    }
}

/// Type 15: closes a relay pipe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayClose {
    /// The pipe.
    pub session: u64,
}

/// One channel in a [`ChatJoin`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinChannel {
    /// The channel.
    pub channel_id: FolderId,
    /// As for a folder ([`JoinFolder::proofs`]).
    pub proofs: Vec<Proof>,
}

/// Type 17 (feature [`FEATURE_CHAT`]): the channels the sender shares with the receiver, and its proof for each. Sent
/// right after the [`Join`] while the session starts (and later for a channel joined meanwhile), by the same rule:
/// the dialer proves first, the other side answers for the channels the dialer proved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatJoin {
    /// The channels.
    pub channels: Vec<JoinChannel>,
}

/// Type 28 (feature [`FEATURE_DEVICES`], 0.1.13): the sender's devices group (the group of the user's own devices that
/// trust each other) and its proof, in the same records as a [`ChatJoin`]. Sent while a session starts, after the
/// [`DirectJoin`] (or later, for a group made or joined meanwhile), only to a device the sender believes is one of its
/// own (or, joining, to the one that made the pairing link): the other side answers only for a group the sender proved.
/// Empty when there is nothing to prove.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevicesJoin {
    /// The group (at most one in this version), as a channel's record: its id and the proofs.
    pub groups: Vec<JoinChannel>,
}

/// Type 18 (feature [`FEATURE_CHAT`]): which messages of a channel the sender holds, so the receiver sends what it
/// lacks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatHave {
    /// The channel.
    pub channel_id: FolderId,
    /// Older messages than this (Unix milliseconds) are not wanted: the sender's store is full and dropped them. 0:
    /// all.
    pub floor_at_ms: u64,
    /// Per author, the sequence numbers held.
    pub authors: Vec<crate::chat::AuthorHave>,
}

/// Type 19 (feature [`FEATURE_CHAT`]): messages of a channel (new ones, or what the receiver lacks).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatMessages {
    /// The channel.
    pub channel_id: FolderId,
    /// The messages, each checked by the receiver against the channel's membership.
    pub messages: Vec<crate::chat::ChatMessage>,
}

/// Type 20 (feature [`FEATURE_CHAT`]): devices' keys for private messages, each signed by its device: the sender's
/// own and those it knows of devices that share a channel with the receiver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectKeys {
    /// The records.
    pub records: Vec<crate::direct::DirectKey>,
}

/// Type 21 (feature [`FEATURE_CHAT`]): which private messages to the sender it holds (ranges per author), so the
/// receiver sends those it keeps for the sender and the sender lacks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectHave {
    /// Per author, the sequence numbers held.
    pub authors: Vec<crate::chat::AuthorHave>,
}

/// Type 22 (feature [`FEATURE_CHAT`]): private messages, for the receiver or for it to pass on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectMessages {
    /// The messages (sealed: only each one's recipient reads it).
    pub messages: Vec<crate::direct::DirectMessage>,
}

/// Type 23 (feature [`FEATURE_DIRECT`]): sent once while a session starts, after the [`ChatJoin`] (the dialer first,
/// as for the Join), and again when the sender's user renames itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectJoin {
    /// The sender keeps a private conversation with the receiver. When both do, the session stands for it even
    /// with no folder or channel in common. The side that answers says so only when the dialer did.
    pub conversation: bool,
    /// The name of the sender's user (empty: none given; at most [`MAX_DEVICE_NAME`] characters), so a
    /// conversation shows it without a channel in common.
    pub user_name: String,
}

/// Type 37 (feature [`FEATURE_BLIND_STORE`]): non-expired opaque blind-object ids this device holds for
/// `scope_channel` (parent-channel peers compare sets without learning what is inside any object).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlindHave {
    /// The shared parent channel whose blind storage is being synced.
    pub scope_channel: FolderId,
    /// Object ids held (`BlindObject::id()`, at most [`crate::blind::MAX_BLIND_IDS`]).
    pub ids: Vec<[u8; 32]>,
}

/// Type 38 (feature [`FEATURE_BLIND_STORE`]): requests missing opaque blind objects for `scope_channel` by id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlindWant {
    /// The shared parent channel.
    pub scope_channel: FolderId,
    /// Requested object ids (at most [`crate::blind::MAX_BLIND_WANT`]).
    pub ids: Vec<[u8; 32]>,
}

/// Type 39 (feature [`FEATURE_BLIND_STORE`]): opaque blind objects for `scope_channel` (new pushes or answers to
/// [`BlindWant`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlindObjects {
    /// The shared parent channel.
    pub scope_channel: FolderId,
    /// Opaque signed blind objects (at most [`crate::blind::MAX_BLIND_BATCH`]).
    pub objects: Vec<crate::blind::BlindObject>,
}

/// Every message, by frame type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    /// 1.
    Hello(Hello),
    /// 2.
    Join(Join),
    /// 3.
    Members(Members),
    /// 4.
    Index(Index),
    /// 5.
    Request(Request),
    /// 6.
    Response(Response),
    /// 7.
    Progress(Progress),
    /// 8.
    Addresses(Addresses),
    /// 9: keeps the session alive (empty).
    Ping,
    /// 10.
    Close(Close),
    /// 11.
    Rendezvous(Rendezvous),
    /// 12.
    Introduce(Introduce),
    /// 13.
    RelayOpen(RelayOpen),
    /// 14.
    RelayData(RelayData),
    /// 15.
    RelayClose(RelayClose),
    /// 16.
    OwnerKey(OwnerKey),
    /// 17.
    ChatJoin(ChatJoin),
    /// 18.
    ChatHave(ChatHave),
    /// 19.
    ChatMessages(ChatMessages),
    /// 20.
    DirectKeys(DirectKeys),
    /// 21.
    DirectHave(DirectHave),
    /// 22.
    DirectMessages(DirectMessages),
    /// 23.
    DirectJoin(DirectJoin),
    /// 24.
    HoldQuery(HoldQuery),
    /// 25.
    HoldReply(HoldReply),
    /// 26.
    RenameRequest(RenameRequest),
    /// 27.
    RenameReply(RenameReply),
    /// 28.
    DevicesJoin(DevicesJoin),
    /// 29.
    BlobWant(BlobWant),
    /// 30.
    BlobData(BlobData),
    /// 31.
    StreamRequest(StreamRequest),
    /// 32.
    StreamData(StreamData),
    /// 33.
    ReachAsk(ReachAsk),
    /// 34.
    ReachAnswer(ReachAnswer),
    /// 35.
    RemoveRequest(RemoveRequest),
    /// 36.
    RemoveReply(RemoveReply),
    /// 37.
    BlindHave(BlindHave),
    /// 38.
    BlindWant(BlindWant),
    /// 39.
    BlindObjects(BlindObjects),
    /// A type this version does not know: skipped, not an error. Encodes as an empty frame of that type.
    Unknown(u8),
}

impl Message {
    /// The frame type.
    pub fn kind(&self) -> u8 {
        match self {
            Message::Hello(_) => 1,
            Message::Join(_) => 2,
            Message::Members(_) => 3,
            Message::Index(_) => 4,
            Message::Request(_) => 5,
            Message::Response(_) => 6,
            Message::Progress(_) => 7,
            Message::Addresses(_) => 8,
            Message::Ping => 9,
            Message::Close(_) => 10,
            Message::Rendezvous(_) => 11,
            Message::Introduce(_) => 12,
            Message::RelayOpen(_) => 13,
            Message::RelayData(_) => 14,
            Message::RelayClose(_) => 15,
            Message::OwnerKey(_) => 16,
            Message::ChatJoin(_) => 17,
            Message::ChatHave(_) => 18,
            Message::ChatMessages(_) => 19,
            Message::DirectKeys(_) => 20,
            Message::DirectHave(_) => 21,
            Message::DirectMessages(_) => 22,
            Message::DirectJoin(_) => 23,
            Message::HoldQuery(_) => 24,
            Message::HoldReply(_) => 25,
            Message::RenameRequest(_) => 26,
            Message::RenameReply(_) => 27,
            Message::DevicesJoin(_) => 28,
            Message::BlobWant(_) => 29,
            Message::BlobData(_) => 30,
            Message::StreamRequest(_) => 31,
            Message::StreamData(_) => 32,
            Message::ReachAsk(_) => 33,
            Message::ReachAnswer(_) => 34,
            Message::RemoveRequest(_) => 35,
            Message::RemoveReply(_) => 36,
            Message::BlindHave(_) => 37,
            Message::BlindWant(_) => 38,
            Message::BlindObjects(_) => 39,
            Message::Unknown(k) => *k,
        }
    }

    /// Appends the whole frame (header with no flags, then the payload).
    pub fn encode(&self, out: &mut Vec<u8>) {
        let start = out.len();
        out.extend_from_slice(&[0; 4]);
        out.push(self.kind());
        out.push(0);
        self.encode_payload(out);
        let len = (out.len() - start - 4) as u32;
        out[start..start + 4].copy_from_slice(&len.to_be_bytes());
    }

    /// Appends the payload only, for a sender that compresses it before framing ([`Frame::write`]).
    pub fn encode_payload(&self, out: &mut Vec<u8>) {
        match self {
            Message::Hello(m) => {
                put_varint(out, u64::from(m.protocol));
                put_str(out, &m.client);
                put_str(out, &m.device_name);
                put_varint(out, u64::from(m.min_protocol));
                put_varint(out, m.features);
                if let Some(x) = m.x25519 {
                    out.extend_from_slice(&x);
                }
            }
            Message::Join(m) => {
                put_records(out, &m.folders, |out, f| {
                    out.extend_from_slice(&f.folder_id.0);
                    put_len(out, f.proofs.len());
                    f.proofs.iter().for_each(|p| put_proof(out, p));
                    put_varint(out, f.my_index_id);
                    put_varint(out, f.your_index_id);
                    put_varint(out, f.your_max_seq);
                });
            }
            Message::Members(m) => {
                out.extend_from_slice(&m.folder_id.0);
                put_len(out, m.statements.len());
                m.statements.iter().for_each(|st| put_bytes(out, &st.to_bytes()));
            }
            Message::Index(m) => {
                out.extend_from_slice(&m.folder_id.0);
                put_varint(out, m.index_id);
                put_bool(out, m.full);
                put_records(out, &m.entries, put_entry);
                put_bool(out, m.done);
            }
            Message::Request(m) => {
                put_varint(out, u64::from(m.id));
                out.extend_from_slice(&m.folder_id.0);
                put_str(out, &m.path);
                put_varint(out, m.offset);
                put_varint(out, u64::from(m.len));
                out.extend_from_slice(&m.hash);
                put_bool(out, m.from_temp);
            }
            Message::Response(m) => {
                put_varint(out, u64::from(m.id));
                out.push(m.code.byte());
                put_bytes(out, &m.data);
            }
            Message::Progress(m) => {
                out.extend_from_slice(&m.folder_id.0);
                put_records(out, &m.updates, |out, u| {
                    put_str(out, &u.path);
                    put_version(out, &u.version);
                    put_len(out, u.have.len());
                    u.have.iter().for_each(|&i| put_varint(out, u64::from(i)));
                });
            }
            Message::Addresses(m) => {
                put_records(out, &m.records, |out, r| {
                    out.extend_from_slice(&r.device_pk);
                    put_strs(out, &r.addrs);
                    put_str(out, &r.relay);
                    put_varint(out, r.issued_s);
                    out.extend_from_slice(&r.sig);
                });
            }
            Message::Ping | Message::Unknown(_) => {}
            Message::Close(m) => put_str(out, &m.reason),
            Message::Rendezvous(m) => {
                out.extend_from_slice(&m.target.0);
                put_strs(out, &m.candidates);
            }
            Message::Introduce(m) => {
                out.extend_from_slice(&m.from.0);
                put_strs(out, &m.candidates);
                put_varint(out, m.punch_at_ms);
            }
            Message::RelayOpen(m) => {
                out.extend_from_slice(&m.target.0);
                put_varint(out, m.session);
            }
            Message::RelayData(m) => {
                put_varint(out, m.session);
                put_bytes(out, &m.data);
            }
            Message::RelayClose(m) => put_varint(out, m.session),
            Message::OwnerKey(m) => {
                out.extend_from_slice(&m.folder_id.0);
                out.extend_from_slice(&m.secret);
            }
            Message::ChatJoin(m) => put_join_channels(out, &m.channels),
            Message::DevicesJoin(m) => put_join_channels(out, &m.groups),
            Message::ChatHave(m) => {
                out.extend_from_slice(&m.channel_id.0);
                put_varint(out, m.floor_at_ms);
                put_records(out, &m.authors, |out, a| a.put(out));
            }
            Message::ChatMessages(m) => {
                out.extend_from_slice(&m.channel_id.0);
                put_records(out, &m.messages, |out, msg| msg.put(out));
            }
            Message::DirectKeys(m) => put_records(out, &m.records, |out, k| k.put(out)),
            Message::DirectHave(m) => put_records(out, &m.authors, |out, a| a.put(out)),
            Message::DirectMessages(m) => put_records(out, &m.messages, |out, d| d.put(out)),
            Message::DirectJoin(m) => {
                put_bool(out, m.conversation);
                put_str(out, &m.user_name);
            }
            Message::HoldQuery(m) => {
                put_varint(out, u64::from(m.id));
                out.extend_from_slice(&m.folder_id.0);
                put_len(out, m.files.len());
                for f in &m.files {
                    put_str(out, &f.path);
                    put_version(out, &f.version);
                    out.extend_from_slice(&f.content);
                }
            }
            Message::HoldReply(m) => {
                put_varint(out, u64::from(m.id));
                put_len(out, m.held.len());
                out.extend(m.held.iter().map(|h| u8::from(*h)));
            }
            Message::RenameRequest(m) => {
                put_varint(out, u64::from(m.id));
                out.extend_from_slice(&m.folder_id.0);
                put_str(out, &m.from);
                put_str(out, &m.to);
                out.extend_from_slice(&m.seen);
                put_varint(out, u64::from(m.ttl_ms));
            }
            Message::RenameReply(m) => {
                put_varint(out, u64::from(m.id));
                out.push(match m.outcome {
                    RenameOutcome::Done => 0,
                    RenameOutcome::Refused => 1,
                    RenameOutcome::Busy => 2,
                });
                put_str(out, &m.reason);
            }
            Message::BlobWant(m) => {
                put_varint(out, u64::from(m.id));
                match m.scope {
                    BlobScope::Channel(id) => {
                        out.push(0);
                        out.extend_from_slice(&id.0);
                    }
                    BlobScope::Direct => out.push(1),
                }
                out.extend_from_slice(&m.hash);
                put_varint(out, m.offset);
                put_varint(out, u64::from(m.len));
            }
            Message::BlobData(m) => {
                put_varint(out, u64::from(m.id));
                out.push(match m.code {
                    BlobCode::Ok => 0,
                    BlobCode::Missing => 1,
                    BlobCode::Refused => 2,
                    BlobCode::Gone => 3,
                });
                put_varint(out, m.total);
                put_bytes(out, &m.data);
            }
            Message::StreamRequest(m) => {
                put_varint(out, u64::from(m.id));
                out.extend_from_slice(&m.folder_id.0);
                put_str(out, &m.path);
                put_version(out, &m.version);
                put_varint(out, m.offset);
                put_varint(out, u64::from(m.len));
            }
            Message::StreamData(m) => {
                put_varint(out, u64::from(m.id));
                out.push(m.code.byte());
                put_bytes(out, &m.data);
                put_len(out, m.chunks.len());
                for c in &m.chunks {
                    put_varint(out, u64::from(c.len));
                    out.extend_from_slice(&c.hash);
                }
                match &m.sig {
                    Some(sig) => {
                        put_bool(out, true);
                        out.extend_from_slice(sig);
                    }
                    None => put_bool(out, false),
                }
            }
            Message::ReachAsk(m) => {
                put_varint(out, u64::from(m.id));
                put_str(out, &m.addr);
            }
            Message::ReachAnswer(m) => {
                put_varint(out, u64::from(m.id));
                out.push(match m.outcome {
                    ReachOutcome::Connected => 0,
                    ReachOutcome::Failed => 1,
                    ReachOutcome::NotTried => 2,
                });
            }
            Message::RemoveRequest(m) => {
                out.extend_from_slice(&m.folder_id.0);
                out.extend_from_slice(&m.device);
                put_varint(out, m.seen);
                put_varint(out, m.at_s);
                out.extend_from_slice(&m.by);
                out.extend_from_slice(&m.sig);
            }
            Message::RemoveReply(m) => {
                out.extend_from_slice(&m.folder_id.0);
                out.extend_from_slice(&m.device);
                match &m.refused {
                    Some(why) => {
                        put_bool(out, true);
                        put_str(out, why);
                    }
                    None => put_bool(out, false),
                }
            }
            Message::BlindHave(m) => {
                out.extend_from_slice(&m.scope_channel.0);
                put_len(out, m.ids.len());
                for id in &m.ids {
                    out.extend_from_slice(id);
                }
            }
            Message::BlindWant(m) => {
                out.extend_from_slice(&m.scope_channel.0);
                put_len(out, m.ids.len());
                for id in &m.ids {
                    out.extend_from_slice(id);
                }
            }
            Message::BlindObjects(m) => {
                out.extend_from_slice(&m.scope_channel.0);
                put_records(out, &m.objects, |b, o| o.put(b));
            }
        }
    }

    /// Decodes one frame. Never panics, whatever the bytes.
    pub fn decode(frame: Frame<'_>) -> Result<Message, DecodeError> {
        if frame.flags & FLAG_COMPRESSED != 0 {
            return Err(DecodeError::Compressed);
        }
        let r = &mut Reader::new(frame.payload);
        Ok(match frame.kind {
            1 => {
                let protocol = r.u32("protocol")?;
                let client = r.str(MAX_CLIENT, "client")?;
                let device_name = device_name(r)?;
                let min_protocol = if r.remaining() > 0 { r.u32("min protocol")? } else { protocol };
                let features = if r.remaining() > 0 { r.varint("features")? } else { 0 };
                let x25519 = if r.remaining() >= 32 {
                    Some(r.array("x25519")?).filter(crate::room_crypto::is_valid_x25519)
                } else {
                    None
                };
                Message::Hello(Hello { protocol, client, device_name, min_protocol, features, x25519 })
            }
            2 => Message::Join(Join { folders: records(r, MAX_JOIN_FOLDERS, "folders", join_folder)? }),
            3 => Message::Members(Members {
                folder_id: FolderId(r.array("folder id")?),
                // A statement this version cannot even frame (a signer kind it does not know) is left out: it could
                // not be checked or passed on as it came.
                statements: records(r, MAX_STATEMENTS, "statements", |r| {
                    Statement::read(r).map_err(|_| DecodeError::Invalid("statement"))
                })?,
            }),
            4 => Message::Index(Index {
                folder_id: FolderId(r.array("folder id")?),
                index_id: r.varint("index id")?,
                full: r.bool("full")?,
                entries: records(r, MAX_INDEX_ENTRIES, "index entries", entry)?,
                done: r.bool("done")?,
            }),
            5 => Message::Request(Request {
                id: r.u32("request id")?,
                folder_id: FolderId(r.array("folder id")?),
                path: r.str(MAX_PATH, "path")?,
                offset: r.varint("offset")?,
                len: r.u32("length")?,
                hash: r.array("hash")?,
                from_temp: r.bool("from temp")?,
            }),
            6 => Message::Response(Response {
                id: r.u32("request id")?,
                code: ResponseCode::from_byte(r.u8("code")?),
                data: r.bytes(MAX_DATA, "data")?.to_vec(),
            }),
            7 => Message::Progress(Progress {
                folder_id: FolderId(r.array("folder id")?),
                updates: records(r, MAX_PROGRESS_UPDATES, "progress updates", progress_update)?,
            }),
            8 => Message::Addresses(Addresses { records: records(r, MAX_RECORDS, "address records", record)? }),
            9 => Message::Ping,
            10 => Message::Close(Close { reason: r.str(MAX_REASON, "reason")? }),
            11 => Message::Rendezvous(Rendezvous {
                target: DeviceId(r.array("target")?),
                candidates: strs(r, "candidates")?,
            }),
            12 => Message::Introduce(Introduce {
                from: DeviceId(r.array("from")?),
                candidates: strs(r, "candidates")?,
                punch_at_ms: r.varint("punch time")?,
            }),
            13 => Message::RelayOpen(RelayOpen {
                target: DeviceId(r.array("target")?),
                session: r.varint("session")?,
            }),
            14 => Message::RelayData(RelayData {
                session: r.varint("session")?,
                data: r.bytes(MAX_DATA, "data")?.to_vec(),
            }),
            15 => Message::RelayClose(RelayClose { session: r.varint("session")? }),
            16 => Message::OwnerKey(OwnerKey { folder_id: FolderId(r.array("folder id")?), secret: r.array("folder secret")? }),
            17 => Message::ChatJoin(ChatJoin { channels: join_channels(r)? }),
            28 => Message::DevicesJoin(DevicesJoin { groups: join_channels(r)? }),
            18 => Message::ChatHave(ChatHave {
                channel_id: FolderId(r.array("channel id")?),
                floor_at_ms: r.varint("floor")?,
                authors: records(r, crate::chat::MAX_AUTHORS, "authors", crate::chat::AuthorHave::read)?,
            }),
            19 => Message::ChatMessages(ChatMessages {
                channel_id: FolderId(r.array("channel id")?),
                messages: records(r, MAX_CHAT_MESSAGES, "chat messages", crate::chat::ChatMessage::read)?,
            }),
            20 => Message::DirectKeys(DirectKeys { records: records(r, MAX_DIRECT_KEYS, "direct keys", crate::direct::DirectKey::read)? }),
            21 => Message::DirectHave(DirectHave { authors: records(r, crate::chat::MAX_AUTHORS, "authors", crate::chat::AuthorHave::read)? }),
            22 => Message::DirectMessages(DirectMessages { messages: records(r, MAX_CHAT_MESSAGES, "direct messages", crate::direct::DirectMessage::read)? }),
            23 => Message::DirectJoin(DirectJoin { conversation: r.bool("conversation")?, user_name: device_name(r)? }),
            24 => Message::HoldQuery(HoldQuery {
                id: u32::try_from(r.varint("query id")?).map_err(|_| DecodeError::Invalid("query id"))?,
                folder_id: FolderId(r.array("folder id")?),
                files: r.list(MAX_HOLD_FILES, 35, "held files", |r| {
                    Ok(HeldFile { path: r.str(MAX_PATH, "path")?, version: version(r)?, content: r.array("content")? })
                })?,
            }),
            25 => Message::HoldReply(HoldReply {
                id: u32::try_from(r.varint("query id")?).map_err(|_| DecodeError::Invalid("query id"))?,
                held: r.list(MAX_HOLD_FILES, 1, "held", |r| r.bool("held"))?,
            }),
            26 => Message::RenameRequest(RenameRequest {
                id: u32::try_from(r.varint("request id")?).map_err(|_| DecodeError::Invalid("request id"))?,
                folder_id: FolderId(r.array("folder id")?),
                from: r.str(MAX_PATH, "path")?,
                to: r.str(MAX_PATH, "path")?,
                seen: r.array("seen")?,
                ttl_ms: u32::try_from(r.varint("time to live")?).map_err(|_| DecodeError::Invalid("time to live"))?,
            }),
            27 => Message::RenameReply(RenameReply {
                id: u32::try_from(r.varint("request id")?).map_err(|_| DecodeError::Invalid("request id"))?,
                outcome: match r.u8("outcome")? {
                    0 => RenameOutcome::Done,
                    1 => RenameOutcome::Refused,
                    2 => RenameOutcome::Busy,
                    _ => return Err(DecodeError::Invalid("outcome")),
                },
                reason: r.str(MAX_RENAME_REASON, "reason")?,
            }),
            29 => Message::BlobWant(BlobWant {
                id: u32::try_from(r.varint("request id")?).map_err(|_| DecodeError::Invalid("request id"))?,
                scope: match r.u8("scope")? {
                    0 => BlobScope::Channel(FolderId(r.array("channel id")?)),
                    1 => BlobScope::Direct,
                    _ => return Err(DecodeError::Invalid("scope")),
                },
                hash: r.array("hash")?,
                offset: r.varint("offset")?,
                len: r.u32("length")?,
            }),
            30 => Message::BlobData(BlobData {
                id: u32::try_from(r.varint("request id")?).map_err(|_| DecodeError::Invalid("request id"))?,
                code: match r.u8("code")? {
                    0 => BlobCode::Ok,
                    1 => BlobCode::Missing,
                    2 => BlobCode::Refused,
                    3 => BlobCode::Gone,
                    _ => return Err(DecodeError::Invalid("code")),
                },
                total: r.varint("total")?,
                data: r.bytes(MAX_BLOB_CHUNK, "data")?.to_vec(),
            }),
            31 => Message::StreamRequest(StreamRequest {
                id: r.u32("request id")?,
                folder_id: FolderId(r.array("folder id")?),
                path: r.str(MAX_PATH, "path")?,
                version: version(r)?,
                offset: r.varint("offset")?,
                len: r.u32("length")?,
            }),
            32 => Message::StreamData(StreamData {
                id: r.u32("request id")?,
                code: ResponseCode::from_byte(r.u8("code")?),
                data: r.bytes(MAX_DATA, "data")?.to_vec(),
                chunks: r.list(MAX_CHUNKS, 33, "chunks", chunk)?,
                sig: if r.bool("has signature")? { Some(r.array("signature")?) } else { None },
            }),
            33 => Message::ReachAsk(ReachAsk { id: r.u32("request id")?, addr: r.str(MAX_ADDR, "address")? }),
            34 => Message::ReachAnswer(ReachAnswer {
                id: r.u32("request id")?,
                // An outcome this version does not know says nothing about the asker.
                outcome: match r.u8("outcome")? {
                    0 => ReachOutcome::Connected,
                    1 => ReachOutcome::Failed,
                    _ => ReachOutcome::NotTried,
                },
            }),
            35 => Message::RemoveRequest(RemoveRequest {
                folder_id: FolderId(r.array("folder id")?),
                device: r.array("device key")?,
                seen: r.varint("serial seen")?,
                at_s: r.varint("time")?,
                by: r.array("admin key")?,
                sig: r.array("signature")?,
            }),
            36 => Message::RemoveReply(RemoveReply {
                folder_id: FolderId(r.array("folder id")?),
                device: r.array("device key")?,
                refused: if r.bool("refused")? { Some(r.str(MAX_REMOVE_REASON, "reason")?) } else { None },
            }),
            37 => Message::BlindHave(BlindHave {
                scope_channel: FolderId(r.array("scope channel")?),
                ids: r.list(crate::blind::MAX_BLIND_IDS, 32, "blind ids", |r| r.array("blind id"))?,
            }),
            38 => Message::BlindWant(BlindWant {
                scope_channel: FolderId(r.array("scope channel")?),
                ids: r.list(crate::blind::MAX_BLIND_WANT, 32, "blind want ids", |r| r.array("blind id"))?,
            }),
            39 => Message::BlindObjects(BlindObjects {
                scope_channel: FolderId(r.array("scope channel")?),
                objects: records(r, crate::blind::MAX_BLIND_BATCH, "blind objects", crate::blind::BlindObject::read)?,
            }),
            k => Message::Unknown(k),
        })
    }
}

fn device_name(r: &mut Reader<'_>) -> Result<String, DecodeError> {
    // 64 characters of up to 4 bytes each; the character count is the real limit.
    let name = r.str(MAX_DEVICE_NAME * 4, "device name")?;
    if name.chars().count() > MAX_DEVICE_NAME {
        return Err(DecodeError::TooLong { what: "device name", max: MAX_DEVICE_NAME });
    }
    Ok(name)
}

/// A list of records, each with its length first: `count ‖ n × (varint length ‖ record)`.
fn put_records<T>(out: &mut Vec<u8>, items: &[T], mut put: impl FnMut(&mut Vec<u8>, &T)) {
    put_len(out, items.len());
    let mut b = Vec::new();
    for item in items {
        b.clear();
        put(&mut b, item);
        put_bytes(out, &b);
    }
}

/// Reads a list written by [`put_records`]. Each record is read from its own bytes: what follows the fields this
/// version knows is ignored, and a record with a value it does not know ([`DecodeError::Invalid`]: a file kind, a
/// role) is skipped. Every other error fails the message.
fn records<T>(
    r: &mut Reader<'_>,
    max: usize,
    what: &'static str,
    mut item: impl FnMut(&mut Reader<'_>) -> Result<T, DecodeError>,
) -> Result<Vec<T>, DecodeError> {
    // Each record is one byte at least (its length); the count is checked against the bytes left.
    let n = r.count(max, 1, what)?;
    let mut out = Vec::with_capacity(n.min(1024));
    for _ in 0..n {
        let b = r.bytes(crate::codec::MAX_FRAME as usize, what)?;
        match item(&mut Reader::new(b)) {
            Ok(v) => out.push(v),
            Err(DecodeError::Invalid(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

fn put_strs(out: &mut Vec<u8>, list: &[String]) {
    put_len(out, list.len());
    list.iter().for_each(|s| put_str(out, s));
}

fn strs(r: &mut Reader<'_>, what: &'static str) -> Result<Vec<String>, DecodeError> {
    r.list(MAX_ADDRS, 1, what, |r| r.str(MAX_ADDR, "address"))
}

const PROOF_GRANT: u8 = 4;
const PROOF_INVITE: u8 = 5;
const PROOF_SIBLING: u8 = 6;

fn put_join_channels(out: &mut Vec<u8>, list: &[JoinChannel]) {
    put_records(out, list, |out, c| {
        out.extend_from_slice(&c.channel_id.0);
        put_len(out, c.proofs.len());
        c.proofs.iter().for_each(|p| put_proof(out, p));
    });
}

fn join_channels(r: &mut Reader<'_>) -> Result<Vec<JoinChannel>, DecodeError> {
    records(r, MAX_JOIN_CHANNELS, "channels", |r| Ok(JoinChannel { channel_id: FolderId(r.array("channel id")?), proofs: r.list(MAX_PROOFS, 2, "proofs", proof)? }))
}

/// A proof is `u8 kind ‖ bytes`, so a device can carry past a kind from a newer version.
fn put_proof(out: &mut Vec<u8>, p: &Proof) {
    let (kind, data): (u8, &[u8]) = match p {
        Proof::Grant(b) => (PROOF_GRANT, b),
        Proof::Invite(b) => (PROOF_INVITE, b),
        Proof::Sibling(b) => (PROOF_SIBLING, b),
        Proof::Unknown { kind, data } => (*kind, data),
    };
    out.push(kind);
    put_bytes(out, data);
}

fn proof(r: &mut Reader<'_>) -> Result<Proof, DecodeError> {
    let kind = r.u8("proof kind")?;
    let data = r.bytes(MAX_PROOF_BYTES, "proof")?;
    Ok(match kind {
        PROOF_GRANT => Proof::Grant(data.to_vec()),
        PROOF_INVITE => Proof::Invite(data.to_vec()),
        PROOF_SIBLING => Proof::Sibling(data.to_vec()),
        kind => Proof::Unknown { kind, data: data.to_vec() },
    })
}

fn join_folder(r: &mut Reader<'_>) -> Result<JoinFolder, DecodeError> {
    Ok(JoinFolder {
        folder_id: FolderId(r.array("folder id")?),
        proofs: r.list(MAX_PROOFS, 2, "proofs", proof)?,
        my_index_id: r.varint("index id")?,
        your_index_id: r.varint("index id")?,
        your_max_seq: r.varint("max sequence")?,
    })
}

/// A version: count ‖ n × (short id, fixed 8 bytes BE ‖ value varint). Short ids are hash prefixes, so a varint
/// would only make them longer.
fn put_version(out: &mut Vec<u8>, v: &Version) {
    put_len(out, v.counters().len());
    for c in v.counters() {
        out.extend_from_slice(&c.id.0.to_be_bytes());
        put_varint(out, c.value);
    }
}

fn version(r: &mut Reader<'_>) -> Result<Version, DecodeError> {
    let counters = r.list(MAX_COUNTERS, 9, "version", |r| {
        Ok(Counter { id: ShortId(u64::from_be_bytes(r.array("device")?)), value: r.varint("counter")? })
    })?;
    Version::from_counters(counters).map_err(|_| DecodeError::Invalid("version"))
}

/// Entry flags (the announcer's, not signed): bit 0 invalid, bit 1 dataless, bit 2 on demand. Other bits are reserved
/// and ignored.
const ENTRY_INVALID: u8 = 1;
const ENTRY_DATALESS: u8 = 2;
const ENTRY_ON_DEMAND: u8 = 4;
/// File flags (signed): bit 0 executable, bit 1 deleted. Other bits are refused, since the signature cannot cover
/// them.
const FILE_FLAGS: u8 = 0b11;

fn put_entry(out: &mut Vec<u8>, e: &IndexEntry) {
    // Inside an Index each entry has its length first (put_records); stores keep the bare form.
    encode_index_entry(out, e);
}

/// Appends one index entry in its wire form (as in `Index` and `IndexUpdate`), from its parts so a caller
/// holding a [`SignedFile`] elsewhere need not build an [`IndexEntry`]. Stores reuse it for their records.
pub fn encode_entry(out: &mut Vec<u8>, sequence: u64, invalid: bool, file: &SignedFile) {
    encode_flagged(out, sequence, if invalid { ENTRY_INVALID } else { 0 }, file);
}

/// [`encode_entry`] of a whole entry, every flag of it.
pub fn encode_index_entry(out: &mut Vec<u8>, e: &IndexEntry) {
    let flag = |on: bool, bit: u8| if on { bit } else { 0 };
    let flags = flag(e.invalid, ENTRY_INVALID) | flag(e.dataless, ENTRY_DATALESS) | flag(e.on_demand, ENTRY_ON_DEMAND);
    encode_flagged(out, e.sequence, flags, &e.file);
}

fn encode_flagged(out: &mut Vec<u8>, sequence: u64, flags: u8, file: &SignedFile) {
    put_varint(out, sequence);
    out.push(flags);
    let f = &file.info;
    put_str(out, &f.path);
    out.push(kind_byte(f.kind));
    put_varint(out, f.size);
    put_ivarint(out, f.mtime_ns);
    out.push(flags_byte(f));
    put_version(out, &f.version);
    out.extend_from_slice(&f.modified_by.0.to_be_bytes());
    out.extend_from_slice(&f.file_id);
    put_str(out, &f.symlink_target);
    match &f.conflict_of {
        Some(p) => {
            put_bool(out, true);
            put_str(out, p);
        }
        None => put_bool(out, false),
    }
    put_len(out, f.chunks.len());
    for c in &f.chunks {
        put_varint(out, u64::from(c.len));
        out.extend_from_slice(&c.hash);
    }
    out.extend_from_slice(&file.sig);
}

/// Reads one index entry written by [`encode_entry`], with every wire check (caps, kinds, flags, versions).
pub fn decode_entry(r: &mut Reader<'_>) -> Result<IndexEntry, DecodeError> {
    entry(r)
}

fn entry(r: &mut Reader<'_>) -> Result<IndexEntry, DecodeError> {
    let sequence = r.varint("sequence")?;
    let flags = r.u8("entry flags")?;
    let (invalid, dataless, on_demand) = (flags & ENTRY_INVALID != 0, flags & ENTRY_DATALESS != 0, flags & ENTRY_ON_DEMAND != 0);
    let path = r.str(MAX_PATH, "path")?;
    let kind = match r.u8("kind")? {
        0 => FileKind::File,
        1 => FileKind::Dir,
        2 => FileKind::Symlink,
        _ => return Err(DecodeError::Invalid("kind")),
    };
    let size = r.varint("size")?;
    let mtime_ns = r.ivarint("mtime")?;
    let flags = r.u8("file flags")?;
    if flags & !FILE_FLAGS != 0 {
        return Err(DecodeError::Invalid("file flags"));
    }
    let info = FileInfo {
        path,
        kind,
        size,
        mtime_ns,
        exec: flags & 1 != 0,
        deleted: flags & 2 != 0,
        version: version(r)?,
        modified_by: ShortId(u64::from_be_bytes(r.array("modified by")?)),
        file_id: r.array("file id")?,
        symlink_target: r.str(MAX_PATH, "symlink target")?,
        conflict_of: if r.bool("has conflict of")? { Some(r.str(MAX_PATH, "conflict of")?) } else { None },
        chunks: r.list(MAX_CHUNKS, 33, "chunks", chunk)?,
    };
    Ok(IndexEntry { sequence, invalid, dataless, on_demand, file: SignedFile { info, sig: r.array("signature")? } })
}

fn chunk(r: &mut Reader<'_>) -> Result<ChunkRef, DecodeError> {
    let len = r.u32("chunk length")?;
    if len > MAX_CHUNK {
        return Err(DecodeError::Invalid("chunk length"));
    }
    Ok(ChunkRef { len, hash: r.array("chunk hash")? })
}

fn progress_update(r: &mut Reader<'_>) -> Result<ProgressUpdate, DecodeError> {
    Ok(ProgressUpdate {
        path: r.str(MAX_PATH, "path")?,
        version: version(r)?,
        have: r.list(MAX_CHUNKS, 1, "chunk indexes", |r| r.u32("chunk index"))?,
    })
}

fn record(r: &mut Reader<'_>) -> Result<AddressRecord, DecodeError> {
    Ok(AddressRecord {
        device_pk: r.array("device key")?,
        addrs: strs(r, "addresses")?,
        relay: r.str(MAX_ADDR, "relay")?,
        issued_s: r.varint("issued")?,
        sig: r.array("signature")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(m: &Message) -> Message {
        let mut out = Vec::new();
        m.encode(&mut out);
        let (frame, used) = Frame::split(&out).unwrap().unwrap();
        assert_eq!(used, out.len());
        Message::decode(frame).unwrap()
    }

    /// The failure: a piece of an unhashed file whose chunks or signature is lost or garbled on the way, so the
    /// receiver cannot check what it was sent.
    #[test]
    fn stream_pieces_carry_their_chunks_and_the_signature_whole() {
        let version = Version::from_counters(vec![Counter { id: ShortId(7), value: 3 }]).unwrap();
        let q = Message::StreamRequest(StreamRequest { id: 9, folder_id: FolderId([1; 32]), path: "Film.mkv".into(), version, offset: 8 << 20, len: STREAM_PIECE });
        assert_eq!(roundtrip(&q), q);
        let chunks = vec![ChunkRef { len: 1, hash: [5; 32] }, ChunkRef { len: 2, hash: [6; 32] }];
        let last = Message::StreamData(StreamData { id: 9, code: ResponseCode::Ok, data: vec![1, 2, 3], chunks: chunks.clone(), sig: Some([8; 64]) });
        assert_eq!(roundtrip(&last), last);
        let piece = Message::StreamData(StreamData { id: 9, code: ResponseCode::Ok, data: vec![1], chunks, sig: None });
        assert_eq!(roundtrip(&piece), piece);
        let changed = Message::StreamData(StreamData { id: 9, code: ResponseCode::Changed, data: vec![], chunks: vec![], sig: None });
        assert_eq!(roundtrip(&changed), changed);
    }

    /// The failure: the last piece of a very big file (a terabyte: hundreds of thousands of chunks) does not fit in a
    /// frame, so that file can never be fetched. The last piece carries a full piece of bytes, the chunks that ended
    /// in it (as many as the smallest chunks allow) and a signature, never the whole file's list.
    #[test]
    fn the_last_piece_of_a_terabyte_file_fits_in_a_frame() {
        // (2 KiB: smaller than any chunk the chunker cuts but a file's last.)
        let chunks = vec![ChunkRef { len: 2048, hash: [5; 32] }; (STREAM_PIECE / 2048) as usize + 1];
        let last = Message::StreamData(StreamData { id: u32::MAX, code: ResponseCode::Ok, data: vec![7; STREAM_PIECE as usize], chunks, sig: Some([8; 64]) });
        let mut out = Vec::new();
        last.encode_payload(&mut out);
        assert!(out.len() + 2 <= crate::codec::MAX_FRAME as usize, "{} bytes", out.len());
        assert_eq!(roundtrip(&last), last);
    }

    /// The failure: a dial-back's answer read as another outcome than the one sent (a failure read as "connected" hides
    /// a blocked device; "not tried" read as "failed" blames one that is fine), or an outcome a later version adds read
    /// as evidence either way.
    #[test]
    fn reach_asks_and_answers_keep_their_outcome() {
        let ask = Message::ReachAsk(ReachAsk { id: 7, addr: "192.168.68.73:51710".into() });
        assert_eq!(roundtrip(&ask), ask);
        for outcome in [ReachOutcome::Connected, ReachOutcome::Failed, ReachOutcome::NotTried] {
            let a = Message::ReachAnswer(ReachAnswer { id: u32::MAX, outcome });
            assert_eq!(roundtrip(&a), a);
        }
        let mut out = Vec::new();
        Message::ReachAnswer(ReachAnswer { id: 1, outcome: ReachOutcome::Failed }).encode(&mut out);
        // The outcome is the payload's last byte: a later version's 9 is no evidence.
        *out.last_mut().unwrap() = 9;
        let (frame, _) = Frame::split(&out).unwrap().unwrap();
        assert_eq!(Message::decode(frame), Ok(Message::ReachAnswer(ReachAnswer { id: 1, outcome: ReachOutcome::NotTried })));
    }

    fn hello(protocol: u32, min_protocol: u32, features: u64) -> Hello {
        Hello { protocol, client: "Seedwell 0.1.6".into(), device_name: "Mac".into(), min_protocol, features, x25519: None }
    }

    #[test]
    fn hello_is_byte_exact_and_reads_without_its_range() {
        let m = Message::Hello(hello(2, 2, 0));
        let mut out = Vec::new();
        m.encode(&mut out);
        let mut want = vec![0, 0, 0, 24, 1, 0, 2, 14];
        want.extend_from_slice(b"Seedwell 0.1.6");
        want.push(3);
        want.extend_from_slice(b"Mac");
        want.extend_from_slice(&[2, 0]);
        assert_eq!(out, want);
        assert_eq!(roundtrip(&m), m);
        // Without the appended range: one version, no features.
        let f = Frame { kind: 1, flags: 0, payload: &want[6..want.len() - 2] };
        assert_eq!(Message::decode(f), Ok(Message::Hello(hello(2, 2, 0))));
        let f = Frame { kind: 1, flags: 0, payload: &[&want[6..], &[0xff, 0x01][..]].concat() };
        assert_eq!(Message::decode(f), Ok(Message::Hello(hello(2, 2, 0))), "later fields are ignored");
    }

    #[test]
    fn versions_are_agreed_from_both_ranges() {
        let me = hello(PROTOCOL, MIN_PROTOCOL, FEATURES);
        assert_eq!(agree(&me, &me), Ok(Agreed { protocol: PROTOCOL, features: FEATURES }));
        // A newer device that still speaks ours, with features we do not have.
        let newer = hello(PROTOCOL + 3, PROTOCOL, 1 << 40);
        assert_eq!(agree(&me, &newer), Ok(Agreed { protocol: PROTOCOL, features: 0 }), "no chat bit: no chat");
        // 0.1.8 has channels, not the direct bit.
        assert_eq!(agree(&me, &hello(PROTOCOL, PROTOCOL, FEATURE_CHAT)), Ok(Agreed { protocol: PROTOCOL, features: FEATURE_CHAT }));
        let chat = hello(PROTOCOL, PROTOCOL, FEATURE_CHAT | 1 << 40);
        assert_eq!(agree(&me, &chat), Ok(Agreed { protocol: PROTOCOL, features: FEATURE_CHAT }));
        assert_eq!(agree(&hello(5, 2, 0b0110), &hello(4, 3, 0b0011)), Ok(Agreed { protocol: 4, features: 0b0010 }));
        // 0.1.11 (channels and direct): none of the on-demand bits, so it is never asked their questions.
        let old = agree(&me, &hello(PROTOCOL, PROTOCOL, FEATURE_CHAT | FEATURE_DIRECT)).unwrap();
        assert_eq!(old.features & (FEATURE_HOLDS | FEATURE_RENAMES), 0);
        // One that no longer does, and one this device no longer speaks.
        assert_eq!(agree(&me, &hello(PROTOCOL + 2, PROTOCOL + 1, 0)), Err(Incompatible::PeerTooNew));
        assert_eq!(agree(&hello(4, 3, 0), &hello(2, 1, 0)), Err(Incompatible::PeerTooOld));
    }

    #[test]
    fn unknown_types_are_skipped_and_trailing_bytes_ignored() {
        let f = Frame { kind: 200, flags: 0, payload: b"whatever" };
        assert_eq!(Message::decode(f), Ok(Message::Unknown(200)));
        let f = Frame { kind: 15, flags: 0, payload: &[5, 0xff, 0xff] };
        assert_eq!(Message::decode(f), Ok(Message::RelayClose(RelayClose { session: 5 })));
        let f = Frame { kind: 9, flags: FLAG_COMPRESSED, payload: b"" };
        assert_eq!(Message::decode(f), Err(DecodeError::Compressed));
        let f = Frame { kind: 9, flags: 0x80, payload: b"" };
        assert_eq!(Message::decode(f), Ok(Message::Ping), "reserved flags are ignored");
    }

    #[test]
    fn device_names_are_capped_in_characters() {
        let name =
            |n: usize| Message::Hello(Hello { device_name: "ø".repeat(n), ..hello(2, 2, 0) });
        assert_eq!(roundtrip(&name(64)), name(64));
        let mut out = Vec::new();
        name(65).encode(&mut out);
        let (frame, _) = Frame::split(&out).unwrap().unwrap();
        assert_eq!(Message::decode(frame), Err(DecodeError::TooLong { what: "device name", max: 64 }));
    }

    #[test]
    fn hold_queries_and_replies_roundtrip() {
        let v = Version::from_counters(vec![Counter { id: ShortId(7), value: 3 }]).unwrap();
        let q = Message::HoldQuery(HoldQuery {
            id: 9,
            folder_id: FolderId([4; 32]),
            files: vec![HeldFile { path: "a/b.txt".into(), version: v, content: [5; 32] }],
        });
        assert_eq!(roundtrip(&q), q);
        let r = Message::HoldReply(HoldReply { id: 9, held: vec![true, false, true] });
        assert_eq!(roundtrip(&r), r);
        // A build before them reads the types as unknown and skips them (no answer: the asker keeps its copies).
        assert_eq!((q.kind(), r.kind()), (24, 25));
    }

    #[test]
    fn rename_requests_and_replies_roundtrip() {
        let q = Message::RenameRequest(RenameRequest { id: 3, folder_id: FolderId([4; 32]), from: "a/b".into(), to: "c/d".into(), seen: [6; 32], ttl_ms: 1500 });
        assert_eq!(roundtrip(&q), q);
        for outcome in [RenameOutcome::Done, RenameOutcome::Refused, RenameOutcome::Busy] {
            let r = Message::RenameReply(RenameReply { id: 3, outcome, reason: "changed".into() });
            assert_eq!(roundtrip(&r), r);
        }
        // A build before them skips them (no answer: the asker says no device that has the files is connected).
        assert_eq!((q.kind(), Message::RenameReply(RenameReply { id: 3, outcome: RenameOutcome::Done, reason: String::new() }).kind()), (26, 27));
        let mut out = Vec::new();
        Message::RenameReply(RenameReply { id: 3, outcome: RenameOutcome::Refused, reason: "x".repeat(MAX_RENAME_REASON + 1) }).encode(&mut out);
        let (frame, _) = Frame::split(&out).unwrap().unwrap();
        assert!(Message::decode(frame).is_err(), "a reason longer than the limit");
    }

    #[test]
    fn blob_wants_and_data_roundtrip() {
        let w = Message::BlobWant(BlobWant { id: 7, scope: BlobScope::Channel(FolderId([4; 32])), hash: [5; 32], offset: 1 << 20, len: MAX_BLOB_CHUNK as u32 });
        assert_eq!(roundtrip(&w), w);
        let dm = Message::BlobWant(BlobWant { id: 8, scope: BlobScope::Direct, hash: [6; 32], offset: 0, len: 32 });
        assert_eq!(roundtrip(&dm), dm);
        for code in [BlobCode::Ok, BlobCode::Missing, BlobCode::Refused, BlobCode::Gone] {
            let d = Message::BlobData(BlobData { id: 7, code, total: 3_000_000, data: vec![1, 2, 3] });
            assert_eq!(roundtrip(&d), d);
        }
        // A build before them (0.1.14) reads them as unknown types and skips them; it is never asked anyway.
        let mut out = Vec::new();
        w.encode(&mut out);
        out[4] = 200;
        let (frame, _) = Frame::split(&out).unwrap().unwrap();
        assert_eq!(Message::decode(frame), Ok(Message::Unknown(200)));
        let mut out = Vec::new();
        Message::BlobData(BlobData { id: 1, code: BlobCode::Ok, total: 1, data: vec![0; MAX_BLOB_CHUNK + 1] }).encode(&mut out);
        let (frame, _) = Frame::split(&out).unwrap().unwrap();
        assert!(Message::decode(frame).is_err(), "a part larger than the limit");
    }

    #[test]
    fn members_and_owner_keys_roundtrip() {
        use crate::members::{Body, Role, Statement};
        let secret = crate::keys::FolderSecret::from_bytes([1; 32]);
        let fid = FolderId::of_public_key(secret.public_key());
        let st = Statement::by_owner(&secret, Body::Grant { device: [2; 32], role: Role::Admin, serial: 3, at_s: 4, invite: None });
        let m = Message::Members(Members { folder_id: fid, statements: vec![st.clone(), st] });
        assert_eq!(roundtrip(&m), m);
        let k = Message::OwnerKey(OwnerKey { folder_id: fid, secret: [1; 32] });
        assert_eq!(roundtrip(&k), k);
        assert!(!format!("{k:?}").contains("[1, 1"), "the secret never prints");
        let j = Message::Join(Join {
            folders: vec![JoinFolder {
                folder_id: fid,
                proofs: vec![Proof::Grant(vec![1, 2]), Proof::Invite(vec![3]), Proof::Unknown { kind: 9, data: vec![] }],
                my_index_id: 1,
                your_index_id: 2,
                your_max_seq: 3,
            }],
        });
        assert_eq!(roundtrip(&j), j);
    }

    #[test]
    fn address_records_are_signed() {
        let key = DeviceKey::from_seed(&[3; 32]);
        let r = AddressRecord::sign(&key, vec!["192.0.2.1:22000".into()], String::new(), 1_760_000_000);
        assert!(r.verify());
        let mut moved = r.clone();
        moved.addrs[0] = "192.0.2.2:22000".into();
        assert!(!moved.verify());
        let mut relayed = r.clone();
        relayed.relay = "x".into();
        assert!(!relayed.verify());
        let mut later = r.clone();
        later.issued_s += 1;
        assert!(!later.verify());
        // An address moved into the relay field changes the signed bytes too.
        let a = AddressRecord::sign(&key, vec!["a".into()], String::new(), 1);
        let b = AddressRecord { addrs: vec![], relay: "a".into(), ..a.clone() };
        assert!(!b.verify());
    }

    #[test]
    fn response_codes_from_newer_peers_mean_failure() {
        let f = Frame { kind: 6, flags: 0, payload: &[7, 99, 0] };
        let Ok(Message::Response(r)) = Message::decode(f) else { panic!() };
        assert_eq!((r.id, r.code, r.data.len()), (7, ResponseCode::Generic, 0));
    }

    /// A removal request names who asked by its signature: fails when a request whose folder, device, serial seen,
    /// time or signer was changed on the way still verifies, or a request that came back through its bytes does not.
    #[test]
    fn a_removal_request_verifies_only_as_its_admin_signed_it() {
        let admin = DeviceKey::from_seed(&[2; 32]);
        let req = RemoveRequest::new(&admin, FolderId([3; 32]), [5; 32], 7, 1_800_000_000);
        assert!(req.verify());
        let mut out = Vec::new();
        Message::RemoveRequest(req.clone()).encode(&mut out);
        let Ok(Message::RemoveRequest(back)) = Message::decode(Frame { kind: 35, flags: 0, payload: &out[6..] }) else { panic!() };
        assert!(back == req && back.verify());
        let other = DeviceKey::from_seed(&[4; 32]);
        for bad in [
            RemoveRequest { folder_id: FolderId([9; 32]), ..req.clone() },
            RemoveRequest { device: [6; 32], ..req.clone() },
            RemoveRequest { at_s: req.at_s + 1, ..req.clone() },
            RemoveRequest { seen: req.seen + 1, ..req.clone() },
            RemoveRequest { by: *other.public_key(), ..req.clone() },
        ] {
            assert!(!bad.verify(), "{bad:?}");
        }
    }
}
