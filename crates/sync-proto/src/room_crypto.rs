//! Owner-managed room encryption keys for channels and private sub-chats (Protocol 5, Chat-first architecture).
//!
//! Security properties:
//! * **Single-writer authority:** only the room's designated signing owner device mints and rotates epochs
//!   ([`crate::members::Body::RoomKey`]). Non-owners and admins cannot mint or distribute room keys.
//! * **Per-context HKDF subkey derivation:** message encryption derives a unique 32-byte ChaCha20-Poly1305 key per
//!   `(room_id, epoch, author_pk, msg_id)` so distinct authors and messages never share an AEAD key/nonce pair.
//!   Room title/metadata encryption and attachment chunk encryption each use distinct HKDF domain salts.
//! * **Fail-closed epoch enforcement:** checked epoch increment (`u32::MAX` cannot wrap or reuse), explicit room
//!   encryption policy, and X25519 low-order key rejection.
//! * **Creator-authenticated private sub-chats:** `SubChat` headers carry both the sub-chat owner signature and the
//!   creator's Ed25519 device signature over `(sub_room_id, parent_id, creator_pk)`.

use std::collections::BTreeMap;
use std::fmt;

use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::hkdf::{HKDF_SHA256, KeyType, Salt};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::chat::{ChatError, MAX_AGENT, MAX_JSON, MessageKind, check_agent, check_body};
use crate::codec::{DecodeError, Reader, put_bool, put_bytes, put_str};
use crate::device::{self, DeviceKey};
use crate::ids::FolderId;
use crate::keys::FolderSecret;
use crate::random::{Random, RandomFailed, array};

const WRAP_SALT: &str = "seedwell-chat/v2/room-key-wrap";
const MSG_KEY_SALT: &str = "seedwell-chat/v2/msg-key";
const TITLE_KEY_SALT: &str = "seedwell-chat/v2/title-key";
const CHUNK_KEY_SALT: &str = "seedwell-chat/v2/chunk-key";
const BODY_AAD: &str = "seedwell-chat/v2/chat-body";
const TITLE_AAD: &str = "seedwell-chat/v2/subchat-title";
const CHUNK_AAD: &str = "seedwell-chat/v2/chunk";
const SUBCHAT_BINDING: &str = "seedwell-chat/v2/subchat-binding";

/// Wire version of [`EncryptedChatBody`].
pub const ENCRYPTED_BODY_VERSION: u8 = 1;
/// Exact length of a wrapped 32-byte room key (32 bytes ciphertext + 16 bytes Poly1305 tag).
pub const WRAPPED_KEY_LEN: usize = 48;
/// Maximum encrypted payload size (max JSON + attachments metadata + AEAD tag + envelope header).
pub const MAX_ENCRYPTED_PAYLOAD: usize = MAX_JSON + 4096;

/// Known low-order Curve25519 points rejected at key validation time.
const LOW_ORDER_X25519: [[u8; 32]; 7] = [
    [0; 32],
    [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [0xe0, 0xeb, 0x7a, 0x7c, 0x3b, 0x41, 0xb8, 0xae, 0x16, 0x56, 0xe3, 0xfa, 0xf1, 0x9f, 0xc4, 0x6a, 0xda, 0x09, 0x8d, 0xeb, 0x9c, 0x32, 0xb1, 0xfd, 0x86, 0x62, 0x05, 0x16, 0x5f, 0x49, 0xb8, 0x00],
    [0x5f, 0x9c, 0x95, 0xbc, 0xa3, 0x50, 0x8c, 0x24, 0xb1, 0xd0, 0xb1, 0x55, 0x9c, 0x83, 0xef, 0x5b, 0x04, 0x44, 0x5c, 0xc4, 0x58, 0x1c, 0x8e, 0x86, 0xd8, 0x22, 0x4e, 0xdd, 0xd0, 0x9f, 0x11, 0x57],
    [0xec, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f],
    [0xed, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f],
    [0xee, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f],
];

/// Checks that an X25519 public key is not all-zero or a known low-order point.
pub fn is_valid_x25519(pk: &[u8; 32]) -> bool {
    let mut masked = *pk;
    masked[31] &= 0x7f;
    !LOW_ORDER_X25519.contains(&masked)
}

struct Len32;

impl KeyType for Len32 {
    fn len(&self) -> usize {
        32
    }
}

fn hkdf_key(salt: &str, ikm: &[u8], info: &[&[u8]]) -> Result<LessSafeKey, ChatError> {
    let prk = Salt::new(HKDF_SHA256, salt.as_bytes()).extract(ikm);
    let mut okm = [0u8; 32];
    prk.expand(info, Len32)
        .and_then(|k| k.fill(&mut okm))
        .map_err(|_| ChatError::Key)?;
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, &okm).map_err(|_| ChatError::Key)?;
    Ok(LessSafeKey::new(unbound))
}

/// A 32-byte symmetric encryption key for one epoch of a channel or private sub-chat.
///
/// Secrets never print: `Debug` redacts the key bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct RoomKey([u8; 32]);

impl fmt::Debug for RoomKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RoomKey([redacted])")
    }
}

impl RoomKey {
    /// Generates a fresh 32-byte room key.
    pub fn generate(rng: &mut dyn Random) -> Result<Self, RandomFailed> {
        Ok(Self(array(rng)?))
    }

    /// Restores a room key from its raw bytes.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Raw key bytes (for local secret storage or wrapping to an approved member; never log).
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Independent 32-byte content encryption key for blind-hosted attachment blobs/chunks.
///
/// Stored only inside the encrypted chat message so blind storage peers host authenticated ciphertext chunks
/// without ever seeing plaintext bytes, filenames, or original content hashes.
#[derive(Clone, PartialEq, Eq)]
pub struct ContentKey([u8; 32]);

impl fmt::Debug for ContentKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ContentKey([redacted])")
    }
}

impl ContentKey {
    /// Generates a fresh random 32-byte content key.
    pub fn generate(rng: &mut dyn Random) -> Result<Self, RandomFailed> {
        Ok(Self(array(rng)?))
    }

    /// Restores a content key from raw bytes.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Raw bytes for embedding inside an encrypted message payload.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Seals attachment chunk `chunk_index` using an HKDF-derived per-chunk key.
    pub fn seal_chunk(&self, object_id: &[u8; 32], chunk_index: u32, plaintext: &[u8]) -> Result<Vec<u8>, ChatError> {
        let idx = chunk_index.to_be_bytes();
        let aead = hkdf_key(CHUNK_KEY_SALT, &self.0, &[object_id, &idx])?;
        let aad = [CHUNK_AAD.as_bytes(), object_id, &idx].concat();
        let mut buf = plaintext.to_vec();
        aead.seal_in_place_append_tag(Nonce::assume_unique_for_key([0; 12]), Aad::from(&aad), &mut buf)
            .map_err(|_| ChatError::Key)?;
        Ok(buf)
    }

    /// Opens and authenticates attachment chunk `chunk_index`.
    pub fn open_chunk(&self, object_id: &[u8; 32], chunk_index: u32, ciphertext: &[u8]) -> Option<Vec<u8>> {
        let idx = chunk_index.to_be_bytes();
        let aead = hkdf_key(CHUNK_KEY_SALT, &self.0, &[object_id, &idx]).ok()?;
        let aad = [CHUNK_AAD.as_bytes(), object_id, &idx].concat();
        let mut buf = ciphertext.to_vec();
        let plain = aead.open_in_place(Nonce::assume_unique_for_key([0; 12]), Aad::from(&aad), &mut buf).ok()?;
        Some(plain.to_vec())
    }
}

/// Signs the creator's parent-channel device binding for a private sub-chat so no other peer can forge a `SubChat`
/// statement claiming `creator_key` created `sub_room_id` under `parent_id`.
pub fn sign_subchat_binding(creator_key: &DeviceKey, sub_room_id: &FolderId, parent_id: &FolderId) -> [u8; 64] {
    let msg = subchat_binding_bytes(sub_room_id, parent_id, creator_key.public_key());
    creator_key.sign(&msg)
}

/// Verifies the creator's device signature on a [`crate::members::Body::SubChat`] statement.
pub fn verify_subchat_binding(creator_pk: &[u8; 32], sub_room_id: &FolderId, parent_id: &FolderId, sig: &[u8; 64]) -> bool {
    let msg = subchat_binding_bytes(sub_room_id, parent_id, creator_pk);
    device::verify(creator_pk, &msg, sig)
}

fn subchat_binding_bytes(sub_room_id: &FolderId, parent_id: &FolderId, creator_pk: &[u8; 32]) -> Vec<u8> {
    [SUBCHAT_BINDING.as_bytes(), &sub_room_id.0, &parent_id.0, creator_pk].concat()
}

/// Derives the ChaCha20-Poly1305 wrapping key from an ephemeral/member X25519 shared secret.
fn wrap_aead_key(
    shared: &[u8; 32],
    room_id: &FolderId,
    epoch: u32,
    ephemeral_pk: &[u8; 32],
    member_x25519_pk: &[u8; 32],
    member_device_pk: &[u8; 32],
) -> Result<LessSafeKey, ChatError> {
    if shared.iter().all(|&b| b == 0) {
        return Err(ChatError::Key);
    }
    let epoch_be = epoch.to_be_bytes();
    hkdf_key(WRAP_SALT, shared, &[&room_id.0, &epoch_be, ephemeral_pk, member_x25519_pk, member_device_pk])
}

fn wrap_aad(room_id: &FolderId, epoch: u32, member_device_pk: &[u8; 32], member_x25519_pk: &[u8; 32]) -> Vec<u8> {
    [WRAP_SALT.as_bytes(), &room_id.0, &epoch.to_be_bytes(), member_device_pk, member_x25519_pk].concat()
}

/// Wraps `room_key` for `member_device_pk` using its validated X25519 public key and a fresh ephemeral secret.
///
/// Returns `(ephemeral_x25519_pk, wrapped_48_bytes)` ready to place inside an owner-signed
/// [`crate::members::Body::RoomKey`] statement.
pub fn wrap_room_key(
    room_id: &FolderId,
    epoch: u32,
    room_key: &RoomKey,
    member_device_pk: &[u8; 32],
    member_x25519_pk: &[u8; 32],
    ephemeral_secret: [u8; 32],
) -> Result<([u8; 32], Vec<u8>), ChatError> {
    if !is_valid_x25519(member_x25519_pk) {
        return Err(ChatError::Key);
    }
    let eph = StaticSecret::from(ephemeral_secret);
    let eph_pk = PublicKey::from(&eph).to_bytes();
    let shared = eph.diffie_hellman(&PublicKey::from(*member_x25519_pk)).to_bytes();
    let key = wrap_aead_key(&shared, room_id, epoch, &eph_pk, member_x25519_pk, member_device_pk)?;
    let mut buf = room_key.0.to_vec();
    let aad = wrap_aad(room_id, epoch, member_device_pk, member_x25519_pk);
    key.seal_in_place_append_tag(Nonce::assume_unique_for_key([0; 12]), Aad::from(&aad), &mut buf)
        .map_err(|_| ChatError::Key)?;
    Ok((eph_pk, buf))
}

/// Unwraps an owner-signed [`crate::members::Body::RoomKey`] grant addressed to `my_device_pk`.
#[allow(clippy::too_many_arguments)]
pub fn unwrap_room_key(
    room_id: &FolderId,
    epoch: u32,
    member_device_pk: &[u8; 32],
    member_x25519_pk: &[u8; 32],
    ephemeral_x25519_pk: &[u8; 32],
    wrapped: &[u8],
    my_device_pk: &[u8; 32],
    my_x25519_secret: &[u8; 32],
) -> Option<RoomKey> {
    if member_device_pk != my_device_pk || wrapped.len() != WRAPPED_KEY_LEN || !is_valid_x25519(ephemeral_x25519_pk) {
        return None;
    }
    let my_secret = StaticSecret::from(*my_x25519_secret);
    let my_x25519_pk = PublicKey::from(&my_secret).to_bytes();
    if member_x25519_pk != &my_x25519_pk {
        return None;
    }
    let shared = my_secret.diffie_hellman(&PublicKey::from(*ephemeral_x25519_pk)).to_bytes();
    let key = wrap_aead_key(&shared, room_id, epoch, ephemeral_x25519_pk, &my_x25519_pk, my_device_pk).ok()?;
    let mut buf = wrapped.to_vec();
    let aad = wrap_aad(room_id, epoch, member_device_pk, &my_x25519_pk);
    let plain = key
        .open_in_place(Nonce::assume_unique_for_key([0; 12]), Aad::from(&aad), &mut buf)
        .ok()?;
    let raw: [u8; 32] = plain.try_into().ok()?;
    Some(RoomKey(raw))
}

/// Plaintext payload sealed inside an [`EncryptedChatBody`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomPlaintext {
    /// The message it answers, if any.
    pub reply_to: Option<[u8; 16]>,
    /// Optional topic id inside the room.
    pub topic: Option<[u8; 16]>,
    /// Optional agent label.
    pub agent: Option<String>,
    /// Inner message kind (`Text`, `Json`, `Topic`, etc.).
    pub kind: MessageKind,
    /// Inner message body bytes.
    pub body: Vec<u8>,
    /// Later tagged fields (for example [`crate::attach`] attachments), sealed with the rest.
    pub extra: Vec<u8>,
}

impl RoomPlaintext {
    /// Serialises the plaintext payload for sealing.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.body.len() + 64);
        match &self.reply_to {
            Some(r) => {
                put_bool(&mut out, true);
                out.extend_from_slice(r);
            }
            None => put_bool(&mut out, false),
        }
        match &self.topic {
            Some(t) => {
                put_bool(&mut out, true);
                out.extend_from_slice(t);
            }
            None => put_bool(&mut out, false),
        }
        put_str(&mut out, self.agent.as_deref().unwrap_or(""));
        out.push(self.kind.byte());
        put_bytes(&mut out, &self.body);
        out.extend_from_slice(&self.extra);
        out
    }

    /// Parses a decrypted plaintext payload.
    pub fn from_bytes(b: &[u8]) -> Result<Self, DecodeError> {
        let r = &mut Reader::new(b);
        let reply_to = if r.bool("has reply")? { Some(r.array("reply to")?) } else { None };
        let topic = if r.bool("has topic")? { Some(r.array("topic")?) } else { None };
        let agent = r.str(MAX_AGENT * 4, "agent")?;
        let agent = (!agent.is_empty()).then_some(agent);
        let kind = MessageKind::from_byte(r.u8("message kind")?);
        let body = r.bytes(MAX_JSON, "message body")?.to_vec();
        if check_agent(agent.as_deref()).is_err() || check_body(kind, &body).is_err() {
            return Err(DecodeError::Invalid("room plaintext"));
        }
        let extra = r.take(r.remaining(), "later fields")?.to_vec();
        Ok(Self { reply_to, topic, agent, kind, body, extra })
    }
}

/// Encrypted envelope carried in [`crate::chat::ChatMessage::body`] when `kind == MessageKind::Encrypted`,
/// or in [`crate::members::Body::SubChat`] for an encrypted private sub-chat title.
///
/// Wire format: `version u8 (1) ‖ epoch u32 BE ‖ salt(12) ‖ ciphertext(n + 16)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncryptedChatBody {
    /// Epoch of the [`RoomKey`] that derived this envelope's per-context subkey.
    pub epoch: u32,
    /// Random 12-byte per-envelope salt mixed into HKDF subkey derivation.
    pub nonce: [u8; 12],
    /// AEAD ciphertext + 16-byte Poly1305 authentication tag.
    pub ciphertext: Vec<u8>,
}

fn body_aad(room_id: &FolderId, epoch: u32, author_pk: &[u8; 32], msg_id: &[u8; 16]) -> Vec<u8> {
    [BODY_AAD.as_bytes(), &room_id.0, &epoch.to_be_bytes(), author_pk, msg_id].concat()
}

fn title_aad(room_id: &FolderId, parent_id: &FolderId, epoch: u32) -> Vec<u8> {
    [TITLE_AAD.as_bytes(), &room_id.0, &parent_id.0, &epoch.to_be_bytes()].concat()
}

impl EncryptedChatBody {
    /// Seals message plaintext using an HKDF subkey unique to `(room_id, epoch, author_pk, msg_id, salt)`.
    pub fn seal_message(
        room_id: &FolderId,
        epoch: u32,
        key: &RoomKey,
        author_pk: &[u8; 32],
        msg_id: &[u8; 16],
        salt: [u8; 12],
        plaintext: &[u8],
    ) -> Self {
        let ep = epoch.to_be_bytes();
        let aead = hkdf_key(MSG_KEY_SALT, &key.0, &[&room_id.0, &ep, author_pk, msg_id, &salt])
            .expect("32-byte HKDF message key");
        let aad = body_aad(room_id, epoch, author_pk, msg_id);
        Self::seal_with_aead(epoch, salt, &aead, &aad, plaintext)
    }

    /// Opens a sealed message using the matching epoch key in `ring`.
    pub fn open_message(
        &self,
        room_id: &FolderId,
        ring: &RoomKeyRing,
        author_pk: &[u8; 32],
        msg_id: &[u8; 16],
    ) -> Option<Vec<u8>> {
        let key = ring.key_for(self.epoch)?;
        let ep = self.epoch.to_be_bytes();
        let aead = hkdf_key(MSG_KEY_SALT, &key.0, &[&room_id.0, &ep, author_pk, msg_id, &self.nonce]).ok()?;
        let aad = body_aad(room_id, self.epoch, author_pk, msg_id);
        self.open_with_aead(&aead, &aad)
    }

    /// Seals a private sub-chat's UTF-8 title under a separate title HKDF domain.
    pub fn seal_title(
        room_id: &FolderId,
        parent_id: &FolderId,
        epoch: u32,
        key: &RoomKey,
        salt: [u8; 12],
        title: &str,
    ) -> Self {
        let ep = epoch.to_be_bytes();
        let aead = hkdf_key(TITLE_KEY_SALT, &key.0, &[&room_id.0, &parent_id.0, &ep, &salt])
            .expect("32-byte HKDF title key");
        let aad = title_aad(room_id, parent_id, epoch);
        Self::seal_with_aead(epoch, salt, &aead, &aad, title.as_bytes())
    }

    /// Opens a private sub-chat's sealed title using `ring`.
    pub fn open_title(&self, room_id: &FolderId, parent_id: &FolderId, ring: &RoomKeyRing) -> Option<String> {
        let key = ring.key_for(self.epoch)?;
        let ep = self.epoch.to_be_bytes();
        let aead = hkdf_key(TITLE_KEY_SALT, &key.0, &[&room_id.0, &parent_id.0, &ep, &self.nonce]).ok()?;
        let aad = title_aad(room_id, parent_id, self.epoch);
        let bytes = self.open_with_aead(&aead, &aad)?;
        String::from_utf8(bytes).ok()
    }

    fn seal_with_aead(epoch: u32, salt: [u8; 12], aead: &LessSafeKey, aad: &[u8], plaintext: &[u8]) -> Self {
        let mut buf = plaintext.to_vec();
        aead.seal_in_place_append_tag(Nonce::assume_unique_for_key([0; 12]), Aad::from(aad), &mut buf)
            .expect("ChaCha20-Poly1305 seal");
        Self { epoch, nonce: salt, ciphertext: buf }
    }

    fn open_with_aead(&self, aead: &LessSafeKey, aad: &[u8]) -> Option<Vec<u8>> {
        let mut buf = self.ciphertext.clone();
        let plain = aead.open_in_place(Nonce::assume_unique_for_key([0; 12]), Aad::from(aad), &mut buf).ok()?;
        Some(plain.to_vec())
    }

    /// Encodes the encrypted envelope to wire bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + 4 + 12 + self.ciphertext.len());
        out.push(ENCRYPTED_BODY_VERSION);
        out.extend_from_slice(&self.epoch.to_be_bytes());
        out.extend_from_slice(&self.nonce);
        out.extend_from_slice(&self.ciphertext);
        out
    }

    /// Decodes an encrypted envelope from wire bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DecodeError> {
        if bytes.len() < 1 + 4 + 12 + 16 || bytes.len() > MAX_ENCRYPTED_PAYLOAD {
            return Err(DecodeError::Invalid("encrypted chat body length"));
        }
        if bytes[0] != ENCRYPTED_BODY_VERSION {
            return Err(DecodeError::Invalid("encrypted chat body version"));
        }
        let epoch = u32::from_be_bytes(bytes[1..5].try_into().unwrap());
        let nonce: [u8; 12] = bytes[5..17].try_into().unwrap();
        let ciphertext = bytes[17..].to_vec();
        Ok(Self { epoch, nonce, ciphertext })
    }
}

/// All epoch encryption keys this device holds for one channel or private sub-chat.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoomKeyRing {
    keys: BTreeMap<u32, RoomKey>,
}

impl RoomKeyRing {
    /// An empty key ring (no epochs decrypted yet, or blind host).
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores a key for `epoch`.
    pub fn insert(&mut self, epoch: u32, key: RoomKey) {
        if epoch > 0 {
            self.keys.insert(epoch, key);
        }
    }

    /// Highest epoch key held by this device.
    pub fn current(&self) -> Option<(u32, &RoomKey)> {
        self.keys.iter().next_back().map(|(&e, k)| (e, k))
    }

    /// The key for a specific `epoch`.
    pub fn key_for(&self, epoch: u32) -> Option<&RoomKey> {
        self.keys.get(&epoch)
    }

    /// Whether this device holds at least one decryption key for the room.
    pub fn has_key(&self) -> bool {
        !self.keys.is_empty()
    }

    /// All `(epoch, key)` pairs held locally.
    pub fn iter(&self) -> impl Iterator<Item = (u32, &RoomKey)> {
        self.keys.iter().map(|(&e, k)| (e, k))
    }

    /// Unwraps every owner-signed [`crate::members::Body::RoomKey`] grant addressed to `my_device_pk` from `membership`.
    pub fn sync_from_membership(
        &mut self,
        room_id: &FolderId,
        membership: &crate::members::Membership,
        my_device_pk: &[u8; 32],
        my_x25519_secret: &[u8; 32],
    ) -> bool {
        let mut added = false;
        for g in membership.room_keys_for(my_device_pk) {
            if self.keys.contains_key(&g.epoch) {
                continue;
            }
            if let Some(key) = unwrap_room_key(
                room_id,
                g.epoch,
                &g.member,
                &g.member_x25519,
                &g.ephemeral,
                g.wrapped,
                my_device_pk,
                my_x25519_secret,
            ) {
                self.keys.insert(g.epoch, key);
                added = true;
            }
        }
        added
    }

    /// Prepares (without mutating `self` yet!) a fresh [`RoomKey`] for `next_epoch` (`checked_add(1)` from `current_max`)
    /// wrapped for every `(device_pk, x25519_pk)` in `approved_members`.
    ///
    /// Callers persist the returned statements durably BEFORE calling `self.insert(next_epoch, key)` so an in-memory
    /// rotated key is never used before its grants are safely on disk.
    pub fn prepare_rotation(
        &self,
        room_secret: &FolderSecret,
        current_max_epoch: u32,
        approved_members: &[([u8; 32], [u8; 32])],
        rng: &mut dyn Random,
    ) -> Result<(u32, RoomKey, Vec<crate::members::Statement>), ChatError> {
        let room_id = FolderId::of_public_key(room_secret.public_key());
        let base = current_max_epoch.max(self.keys.keys().next_back().copied().unwrap_or(0));
        let next_epoch = base.checked_add(1).ok_or(ChatError::Key)?;
        let key = RoomKey::generate(rng).map_err(|_| ChatError::Key)?;
        let mut statements = Vec::with_capacity(approved_members.len());
        for &(member_pk, member_x25519_pk) in approved_members {
            let eph_secret: [u8; 32] = array(rng).map_err(|_| ChatError::Key)?;
            let (ephemeral, wrapped) = wrap_room_key(&room_id, next_epoch, &key, &member_pk, &member_x25519_pk, eph_secret)?;
            statements.push(crate::members::Statement::by_owner(
                room_secret,
                crate::members::Body::RoomKey {
                    epoch: next_epoch,
                    member: member_pk,
                    member_x25519: member_x25519_pk,
                    ephemeral,
                    wrapped,
                },
            ));
        }
        Ok((next_epoch, key, statements))
    }

    /// Convenience for tests/creation: prepares and inserts the rotated epoch key.
    pub fn rotate_as_owner(
        &mut self,
        room_secret: &FolderSecret,
        approved_members: &[([u8; 32], [u8; 32])],
        rng: &mut dyn Random,
    ) -> Result<(u32, RoomKey, Vec<crate::members::Statement>), ChatError> {
        let (ep, key, stmts) = self.prepare_rotation(room_secret, 0, approved_members, rng)?;
        self.keys.insert(ep, key.clone());
        Ok((ep, key, stmts))
    }

    /// Serializes every retained `(epoch, key)` pair for durable local persistence in `SecretStore` so messages
    /// encrypted under older epochs remain readable across restarts even after membership prunes old grants.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + self.keys.len() * 36);
        out.push(1);
        for (&epoch, key) in &self.keys {
            out.extend_from_slice(&epoch.to_be_bytes());
            out.extend_from_slice(&key.0);
        }
        out
    }

    /// Restores retained `(epoch, key)` pairs from [`Self::to_bytes`].
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let (&ver, rest) = bytes.split_first()?;
        if ver != 1 || rest.len() % 36 != 0 {
            return None;
        }
        let mut ring = Self::new();
        let (chunks, rem) = rest.as_chunks::<36>();
        if !rem.is_empty() {
            return None;
        }
        for chunk in chunks {
            let epoch = u32::from_be_bytes(chunk[..4].try_into().ok()?);
            let raw: [u8; 32] = chunk[4..36].try_into().ok()?;
            if epoch > 0 {
                ring.insert(epoch, RoomKey(raw));
            }
        }
        Some(ring)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct::{public_of, secret_of};
    use crate::members::{Body, Membership, Role, Statement};

    struct SeedRng(u64);
    impl Random for SeedRng {
        fn fill(&mut self, dest: &mut [u8]) -> Result<(), RandomFailed> {
            for b in dest {
                self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                *b = (self.0 >> 32) as u8;
            }
            Ok(())
        }
    }

    fn dev(seed: u8) -> (DeviceKey, [u8; 32], [u8; 32]) {
        let dk = DeviceKey::from_seed(&[seed; 32]);
        let xsec = secret_of(&dk);
        let xpk = public_of(&xsec);
        (dk, xsec, xpk)
    }

    /// Only approved members receive and unwrap the epoch key; an unapproved peer hosting ciphertext cannot decrypt
    /// messages or sub-chat titles, and a removed member loses access after owner epoch rotation.
    #[test]
    fn only_approved_members_decrypt_and_removal_rotates_epoch_key() {
        let mut rng = SeedRng(42);
        let room_secret = FolderSecret::generate(&mut rng).unwrap();
        let room_id = FolderId::of_public_key(room_secret.public_key());
        let parent_id = FolderId::of_public_key(&[99; 32]);

        let (alice, _alice_xsec, alice_xpk) = dev(1);
        let (bob, bob_xsec, bob_xpk) = dev(2);
        let (charlie, charlie_xsec, charlie_xpk) = dev(3);

        let mut m = Membership::new(*room_secret.public_key());
        m.add([
            Statement::by_owner(&room_secret, Body::Grant { device: *alice.public_key(), role: Role::Owner, serial: 1, at_s: 100, invite: None }),
            Statement::by_owner(&room_secret, Body::Grant { device: *bob.public_key(), role: Role::ReadWrite, serial: 2, at_s: 100, invite: None }),
        ]);

        let mut alice_ring = RoomKeyRing::new();
        let (ep1, k1, stmts1) = alice_ring
            .rotate_as_owner(&room_secret, &[(*alice.public_key(), alice_xpk), (*bob.public_key(), bob_xpk)], &mut rng)
            .unwrap();
        assert_eq!(ep1, 1);
        assert!(m.add(stmts1));
        assert!(m.encrypted_room());
        assert_eq!(m.signing_authority(), Some(*alice.public_key()));

        let mut bob_ring = RoomKeyRing::new();
        assert!(bob_ring.sync_from_membership(&room_id, &m, bob.public_key(), &bob_xsec));
        assert_eq!(bob_ring.key_for(1), Some(&k1));

        let mut charlie_ring = RoomKeyRing::new();
        assert!(!charlie_ring.sync_from_membership(&room_id, &m, charlie.public_key(), &charlie_xsec));
        assert!(!charlie_ring.has_key());

        let title_env = EncryptedChatBody::seal_title(&room_id, &parent_id, 1, &k1, [7; 12], "Secret Launch Plan");
        assert_eq!(title_env.open_title(&room_id, &parent_id, &bob_ring).as_deref(), Some("Secret Launch Plan"));
        assert_eq!(title_env.open_title(&room_id, &parent_id, &charlie_ring), None);

        let plain = RoomPlaintext {
            reply_to: None,
            topic: None,
            agent: None,
            kind: MessageKind::Text,
            body: b"meet at 14:00".to_vec(),
            extra: Vec::new(),
        };
        let msg_id = [5; 16];
        let env1 = EncryptedChatBody::seal_message(&room_id, 1, &k1, alice.public_key(), &msg_id, [11; 12], &plain.to_bytes());
        let parsed = EncryptedChatBody::from_bytes(&env1.to_bytes()).unwrap();
        let opened = parsed.open_message(&room_id, &bob_ring, alice.public_key(), &msg_id).unwrap();
        assert_eq!(RoomPlaintext::from_bytes(&opened).unwrap(), plain);
        assert_eq!(parsed.open_message(&room_id, &charlie_ring, alice.public_key(), &msg_id), None);
        assert_eq!(parsed.open_message(&room_id, &bob_ring, bob.public_key(), &msg_id), None);
        assert_eq!(parsed.open_message(&parent_id, &bob_ring, alice.public_key(), &msg_id), None);

        // Alice removes Bob and rotates to epoch 2 (Alice + Charlie only).
        m.add([
            Statement::by_owner(&room_secret, Body::Remove { device: *bob.public_key(), serial: 3, at_s: 200 }),
            Statement::by_owner(&room_secret, Body::Grant { device: *charlie.public_key(), role: Role::ReadWrite, serial: 4, at_s: 200, invite: None }),
        ]);
        let (ep2, k2, stmts2) = alice_ring
            .rotate_as_owner(&room_secret, &[(*alice.public_key(), alice_xpk), (*charlie.public_key(), charlie_xpk)], &mut rng)
            .unwrap();
        assert_eq!(ep2, 2);
        m.add(stmts2);

        assert!(!bob_ring.sync_from_membership(&room_id, &m, bob.public_key(), &bob_xsec));
        assert!(charlie_ring.sync_from_membership(&room_id, &m, charlie.public_key(), &charlie_xsec));
        assert_eq!(charlie_ring.key_for(1), None);
        assert_eq!(charlie_ring.key_for(2), Some(&k2));

        let msg2_id = [6; 16];
        let env2 = EncryptedChatBody::seal_message(&room_id, 2, &k2, alice.public_key(), &msg2_id, [12; 12], b"post-removal secret");
        assert_eq!(env2.open_message(&room_id, &bob_ring, alice.public_key(), &msg2_id), None);
        assert_eq!(env2.open_message(&room_id, &charlie_ring, alice.public_key(), &msg2_id).as_deref(), Some(b"post-removal secret".as_slice()));
    }

    /// Strictly owner-only key grants, creator-authenticated SubChat bindings, expired member exclusion, and
    /// low-order X25519 key rejection.
    #[test]
    fn strict_owner_authority_expired_member_exclusion_and_subchat_binding() {
        let mut rng = SeedRng(7);
        let room_secret = FolderSecret::generate(&mut rng).unwrap();
        let room_id = FolderId::of_public_key(room_secret.public_key());
        let parent_secret = FolderSecret::generate(&mut rng).unwrap();
        let parent_id = FolderId::of_public_key(parent_secret.public_key());
        let (owner, _, owner_xpk) = dev(9);
        let (admin, _, admin_xpk) = dev(10);
        let (member, _, member_xpk) = dev(11);

        // Low-order X25519 rejected.
        assert!(!is_valid_x25519(&[0; 32]));
        let key = RoomKey::generate(&mut rng).unwrap();
        assert_eq!(wrap_room_key(&room_id, 1, &key, member.public_key(), &[0; 32], [3; 32]), Err(ChatError::Key));

        // Admin cannot sign RoomKey at all (strictly owner-only).
        let (eph, wrapped) = wrap_room_key(&room_id, 1, &key, member.public_key(), &member_xpk, [3; 32]).unwrap();
        let admin_key = Statement::by_device(
            &admin,
            &room_id,
            Body::RoomKey { epoch: 1, member: *member.public_key(), member_x25519: member_xpk, ephemeral: eph, wrapped },
        );
        assert!(!admin_key.verify(room_secret.public_key()), "RoomKey statements must be strictly owner-signed");

        // SubChat binding requires valid creator Ed25519 device signature.
        let good_sig = sign_subchat_binding(&owner, &room_id, &parent_id);
        let forged_creator_sub = Statement::by_owner(
            &room_secret,
            Body::SubChat {
                parent_pk: *parent_secret.public_key(),
                creator: *admin.public_key(),
                creator_sig: good_sig, // signed by owner, NOT admin!
                epoch: 1,
                encrypted_title: vec![1; 32],
            },
        );
        assert!(!forged_creator_sub.verify(room_secret.public_key()), "SubChat creator_sig must match creator");

        let valid_sub = Statement::by_owner(
            &room_secret,
            Body::SubChat {
                parent_pk: *parent_secret.public_key(),
                creator: *owner.public_key(),
                creator_sig: good_sig,
                epoch: 1,
                encrypted_title: vec![1; 32],
            },
        );
        assert!(valid_sub.verify(room_secret.public_key()));

        // Expired members must be excluded from approved_member_keys().
        let mut m = Membership::new(*room_secret.public_key());
        m.set_now(500);
        m.add([
            Statement::by_owner(&room_secret, Body::Grant { device: *owner.public_key(), role: Role::Owner, serial: 1, at_s: 100, invite: None }),
            Statement::by_owner(&room_secret, Body::Grant { device: *member.public_key(), role: Role::ReadWrite, serial: 2, at_s: 100, invite: None }),
            Statement::by_owner(&room_secret, Body::ShareUntil { until_s: 200, serial: 3, at_s: 100 }),
            Statement::by_device(&owner, &room_id, Body::MemberKey { x25519: owner_xpk, serial: 1, at_s: 100 }),
            Statement::by_device(&member, &room_id, Body::MemberKey { x25519: member_xpk, serial: 1, at_s: 100 }),
        ]);
        // At now_s = 500 > until_s = 200, member is expired; only owner remains approved.
        let approved = m.approved_member_keys();
        assert_eq!(approved, vec![(*owner.public_key(), owner_xpk)], "expired member must NOT receive rotated keys");

        // ContentKey seals and opens blind-hosted chunks.
        let ck = ContentKey::generate(&mut rng).unwrap();
        let obj = [0xAA; 32];
        let sealed = ck.seal_chunk(&obj, 0, b"chunk payload").unwrap();
        assert_eq!(ck.open_chunk(&obj, 0, &sealed).as_deref(), Some(b"chunk payload".as_slice()));
        assert_eq!(ck.open_chunk(&obj, 1, &sealed), None, "chunk index bound in AAD/key");
        let _ = admin_xpk;
    }

    /// Epoch checked increment refuses overflow at u32::MAX instead of wrapping/reusing.
    #[test]
    fn epoch_overflow_fails_closed() {
        let mut rng = SeedRng(1);
        let secret = FolderSecret::generate(&mut rng).unwrap();
        let (owner, _, owner_xpk) = dev(1);
        let ring = RoomKeyRing::new();
        assert_eq!(ring.prepare_rotation(&secret, u32::MAX, &[(*owner.public_key(), owner_xpk)], &mut rng), Err(ChatError::Key));
    }
}
