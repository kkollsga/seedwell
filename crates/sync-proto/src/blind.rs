//! Blind storage envelopes for opaque encrypted objects (Protocol 5, `FEATURE_BLIND_STORE`).
//!
//! Blind storage separates **delivery / hosting** from **authorization / membership**: parent-channel participants can
//! store and relay opaque encrypted objects (private sub-chat invitations, private sub-chat ciphertext, encrypted
//! attachment blobs, and opt-in offline direct messages) within bounded quotas and expiry without holding room keys,
//! opening payloads, or appearing as members of the private rooms they help relay.

use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::digest::{SHA256, digest};
use ring::hkdf::{HKDF_SHA256, Salt};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::chat::ChatError;
use crate::codec::{DecodeError, Reader, put_bytes, put_len, put_varint};
use crate::device::{self, DeviceKey};
use crate::ids::FolderId;
use crate::members::{MAX_STATEMENTS, Statement};
use crate::room_crypto::is_valid_x25519;

/// Wire format version for [`BlindObject`].
pub const BLIND_VERSION: u8 = 1;
/// Maximum payload bytes of one [`BlindObject`] (fits encrypted messages, sub-chat invites, offline DMs, and 1 MiB
/// encrypted attachment chunks with framing overhead).
pub const MAX_BLIND_PAYLOAD: usize = (1 << 20) + 4096;
/// Hard ceiling on a blind object's lifetime (`expires_s - created_s`): 30 days.
pub const MAX_BLIND_TTL_S: u64 = 30 * 86_400;
/// Default lifetime of a newly deposited blind object: 14 days.
pub const DEFAULT_BLIND_TTL_S: u64 = 14 * 86_400;
/// Maximum object ids in one [`crate::msg::BlindHave`].
pub const MAX_BLIND_IDS: usize = 2048;
/// Maximum object ids requested in one [`crate::msg::BlindWant`].
pub const MAX_BLIND_WANT: usize = 64;
/// Maximum objects carried in one [`crate::msg::BlindObjects`].
pub const MAX_BLIND_BATCH: usize = 32;

const SIGN_DOMAIN: &[u8] = b"seedwell-sync/v5/blind-object";
const ID_DOMAIN: &[u8] = b"seedwell-sync/v5/blind-id";
const TAG_RECIPIENT_DOMAIN: &[u8] = b"seedwell-blind/v1/recipient";
const TAG_ROOM_DOMAIN: &[u8] = b"seedwell-blind/v1/room";
const TAG_BLOB_DOMAIN: &[u8] = b"seedwell-blind/v1/blob";
const SUBCHAT_INVITE_SALT: &[u8] = b"seedwell-blind/v1/subchat-invite";
const SUBCHAT_INVITE_NONCE: [u8; 12] = [0; 12];

/// What kind of opaque payload a [`BlindObject`] holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BlindKind {
    /// Per-recipient X25519-sealed [`SubChatInviteEnvelope`].
    SubChatInvite,
    /// Signed encrypted [`crate::chat::ChatMessage`] of a private sub-chat.
    SubChatCiphertext,
    /// `ContentKey`-encrypted attachment chunk for a private sub-chat.
    EncryptedBlob,
    /// Opt-in offline E2E-encrypted [`crate::direct::DirectMessage`].
    OfflineDirect,
    /// Forward-compatible unknown kind (stored and relayed blindly within quotas).
    Unknown(u8),
}

impl BlindKind {
    /// Wire byte.
    pub fn byte(self) -> u8 {
        match self {
            BlindKind::SubChatInvite => 1,
            BlindKind::SubChatCiphertext => 2,
            BlindKind::EncryptedBlob => 3,
            BlindKind::OfflineDirect => 4,
            BlindKind::Unknown(b) => b,
        }
    }

    /// Reads the wire byte.
    pub fn from_byte(b: u8) -> Self {
        match b {
            1 => BlindKind::SubChatInvite,
            2 => BlindKind::SubChatCiphertext,
            3 => BlindKind::EncryptedBlob,
            4 => BlindKind::OfflineDirect,
            other => BlindKind::Unknown(other),
        }
    }
}

/// Domain-separated opaque routing tag for objects addressed to `recipient_pk` within `scope_channel`.
/// Non-recipient blind hosts cannot invert this tag to identify the recipient without knowing `recipient_pk`.
pub fn recipient_tag(scope_channel: &FolderId, recipient_pk: &[u8; 32]) -> [u8; 32] {
    let mut ctx = ring::digest::Context::new(&SHA256);
    ctx.update(TAG_RECIPIENT_DOMAIN);
    ctx.update(&scope_channel.0);
    ctx.update(recipient_pk);
    let d = ctx.finish();
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

/// Domain-separated opaque routing tag for objects belonging to private sub-chat `sub_room_id` hosted in
/// `scope_channel`. Non-members do not know `sub_room_id`.
pub fn room_tag(scope_channel: &FolderId, sub_room_id: &FolderId) -> [u8; 32] {
    let mut ctx = ring::digest::Context::new(&SHA256);
    ctx.update(TAG_ROOM_DOMAIN);
    ctx.update(&scope_channel.0);
    ctx.update(&sub_room_id.0);
    let d = ctx.finish();
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

/// Domain-separated opaque routing tag for an encrypted attachment blob of `sub_room_id` hosted in `scope_channel`.
pub fn blob_tag(scope_channel: &FolderId, sub_room_id: &FolderId, plain_hash: &[u8; 32]) -> [u8; 32] {
    let mut ctx = ring::digest::Context::new(&SHA256);
    ctx.update(TAG_BLOB_DOMAIN);
    ctx.update(&scope_channel.0);
    ctx.update(&sub_room_id.0);
    ctx.update(plain_hash);
    let d = ctx.finish();
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

/// One signed opaque object stored and relayed by members of `scope_channel`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlindObject {
    /// The parent channel whose peers host and relay this object.
    pub scope_channel: FolderId,
    /// What kind of opaque payload it carries.
    pub kind: BlindKind,
    /// Domain-separated routing tag (`recipient_tag`, `room_tag`, or `blob_tag`).
    pub tag: [u8; 32],
    /// Ed25519 device public key of the `scope_channel` member who deposited it.
    pub author: [u8; 32],
    /// Creation timestamp (Unix seconds).
    pub created_s: u64,
    /// Expiry timestamp (Unix seconds; must satisfy `created_s <= expires_s <= created_s + MAX_BLIND_TTL_S`).
    pub expires_s: u64,
    /// Opaque encrypted payload (at most [`MAX_BLIND_PAYLOAD`] bytes).
    pub payload: Vec<u8>,
    /// Ed25519 signature by `author`.
    pub sig: [u8; 64],
}

impl BlindObject {
    fn put_unsigned(&self, out: &mut Vec<u8>) {
        out.push(BLIND_VERSION);
        out.extend_from_slice(&self.scope_channel.0);
        out.push(self.kind.byte());
        out.extend_from_slice(&self.tag);
        out.extend_from_slice(&self.author);
        put_varint(out, self.created_s);
        put_varint(out, self.expires_s);
        put_bytes(out, &self.payload);
    }

    fn signed_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(SIGN_DOMAIN.len() + 128 + self.payload.len());
        out.extend_from_slice(SIGN_DOMAIN);
        self.put_unsigned(&mut out);
        out
    }

    /// Content-addressed object identifier (SHA-256 of the unsigned body), used for deduplication and sync.
    pub fn id(&self) -> [u8; 32] {
        let mut buf = Vec::with_capacity(ID_DOMAIN.len() + 128 + self.payload.len());
        buf.extend_from_slice(ID_DOMAIN);
        self.put_unsigned(&mut buf);
        let d = digest(&SHA256, &buf);
        let mut out = [0u8; 32];
        out.copy_from_slice(d.as_ref());
        out
    }

    /// Signs a new blind object as `key`. Clamps `expires_s` to `[created_s, created_s + MAX_BLIND_TTL_S]`.
    pub fn sign(
        key: &DeviceKey,
        scope_channel: FolderId,
        kind: BlindKind,
        tag: [u8; 32],
        created_s: u64,
        expires_s: u64,
        payload: Vec<u8>,
    ) -> Result<Self, DecodeError> {
        if payload.len() > MAX_BLIND_PAYLOAD {
            return Err(DecodeError::TooLong { what: "blind payload", max: MAX_BLIND_PAYLOAD });
        }
        let max_exp = created_s.saturating_add(MAX_BLIND_TTL_S);
        let expires_s = expires_s.clamp(created_s, max_exp);
        let mut obj = BlindObject {
            scope_channel,
            kind,
            tag,
            author: *key.public_key(),
            created_s,
            expires_s,
            payload,
            sig: [0; 64],
        };
        obj.sig = key.sign(&obj.signed_bytes());
        Ok(obj)
    }

    /// Verifies bounds, TTL cap, and `author`'s Ed25519 signature.
    pub fn verify(&self) -> bool {
        if self.payload.len() > MAX_BLIND_PAYLOAD {
            return false;
        }
        if self.expires_s < self.created_s || self.expires_s.saturating_sub(self.created_s) > MAX_BLIND_TTL_S {
            return false;
        }
        device::verify(&self.author, &self.signed_bytes(), &self.sig)
    }

    /// True once `now_s` is strictly past `expires_s`.
    pub fn expired(&self, now_s: u64) -> bool {
        now_s > self.expires_s
    }

    /// Approximate storage footprint in bytes (for quota accounting).
    pub fn approx_bytes(&self) -> usize {
        self.payload.len().saturating_add(200)
    }

    /// Encodes the wire form.
    pub fn put(&self, out: &mut Vec<u8>) {
        self.put_unsigned(out);
        out.extend_from_slice(&self.sig);
    }

    /// Decodes the wire form (signature checked separately by [`Self::verify`]).
    pub fn read(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let ver = r.u8("blind object version")?;
        if ver != BLIND_VERSION {
            return Err(DecodeError::Invalid("blind object version"));
        }
        let scope_channel = FolderId(r.array("scope channel")?);
        let kind = BlindKind::from_byte(r.u8("blind kind")?);
        let tag = r.array("blind tag")?;
        let author = r.array("blind author")?;
        let created_s = r.varint("blind created")?;
        let expires_s = r.varint("blind expires")?;
        let payload = r.bytes(MAX_BLIND_PAYLOAD, "blind payload")?.to_vec();
        let sig = r.array("blind signature")?;
        Ok(BlindObject { scope_channel, kind, tag, author, created_s, expires_s, payload, sig })
    }

    /// Serializes to bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.payload.len() + 200);
        self.put(&mut out);
        out
    }

    /// Deserializes from bytes.
    pub fn from_bytes(b: &[u8]) -> Result<Self, DecodeError> {
        Self::read(&mut Reader::new(b))
    }
}

/// Per-recipient invitation payload for a private sub-chat, encrypted to the recipient's X25519 key and delivered
/// through the parent channel's blind storage (even when the creator goes offline before the recipient connects).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubChatInviteEnvelope {
    /// Sub-chat's Ed25519 public key (`FolderId::of_public_key(&sub_channel_pk)` is its room id).
    pub sub_channel_pk: [u8; 32],
    /// Sub-chat's owner-signed membership statements (grants, `RoomKey`, `SubChat` with `creator_sig`, optional `Agents`).
    pub statements: Vec<Statement>,
}

fn subchat_invite_aad(scope_channel: &FolderId, recipient_pk: &[u8; 32], recipient_x25519: &[u8; 32], eph_pk: &[u8; 32]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(SUBCHAT_INVITE_SALT.len() + 128);
    aad.extend_from_slice(SUBCHAT_INVITE_SALT);
    aad.extend_from_slice(&scope_channel.0);
    aad.extend_from_slice(recipient_pk);
    aad.extend_from_slice(recipient_x25519);
    aad.extend_from_slice(eph_pk);
    aad
}

fn derive_invite_key(shared: &[u8; 32], scope_channel: &FolderId, recipient_pk: &[u8; 32], eph_pk: &[u8; 32]) -> LessSafeKey {
    let salt = Salt::new(HKDF_SHA256, SUBCHAT_INVITE_SALT);
    let prk = salt.extract(shared);
    let info: [&[u8]; 3] = [&scope_channel.0, recipient_pk, eph_pk];
    let okm = prk.expand(&info, &CHACHA20_POLY1305).expect("chacha20-poly1305 key len");
    let mut key_bytes = [0u8; 32];
    okm.fill(&mut key_bytes).expect("fill key");
    LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &key_bytes).expect("valid key"))
}

impl SubChatInviteEnvelope {
    /// Encodes the plaintext envelope.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + self.statements.len() * 128);
        out.push(1); // envelope format version
        out.extend_from_slice(&self.sub_channel_pk);
        put_len(&mut out, self.statements.len());
        for st in &self.statements {
            put_bytes(&mut out, &st.to_bytes());
        }
        out
    }

    /// Decodes the plaintext envelope.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DecodeError> {
        let r = &mut Reader::new(bytes);
        if r.u8("subchat invite version")? != 1 {
            return Err(DecodeError::Invalid("subchat invite version"));
        }
        let sub_channel_pk = r.array("subchat key")?;
        let statements = r.list(MAX_STATEMENTS, 1, "subchat statements", |r| {
            let rec = r.bytes(MAX_BLIND_PAYLOAD, "statement")?;
            Statement::from_bytes(rec)
        })?;
        Ok(SubChatInviteEnvelope { sub_channel_pk, statements })
    }

    /// Seals this invite envelope to `(recipient_pk, recipient_x25519)` bound to `scope_channel`.
    pub fn seal(
        &self,
        scope_channel: &FolderId,
        recipient_pk: &[u8; 32],
        recipient_x25519: &[u8; 32],
        ephemeral_secret: [u8; 32],
    ) -> Result<Vec<u8>, ChatError> {
        if !is_valid_x25519(recipient_x25519) {
            return Err(ChatError::Key);
        }
        let eph_sec = StaticSecret::from(ephemeral_secret);
        let eph_pk = PublicKey::from(&eph_sec).to_bytes();
        let shared = eph_sec.diffie_hellman(&PublicKey::from(*recipient_x25519));
        if shared.as_bytes().iter().all(|&b| b == 0) {
            return Err(ChatError::Key);
        }
        let key = derive_invite_key(shared.as_bytes(), scope_channel, recipient_pk, &eph_pk);
        let aad = subchat_invite_aad(scope_channel, recipient_pk, recipient_x25519, &eph_pk);
        let mut sealed = self.to_bytes();
        key.seal_in_place_append_tag(Nonce::assume_unique_for_key(SUBCHAT_INVITE_NONCE), Aad::from(&aad), &mut sealed)
            .map_err(|_| ChatError::Key)?;
        let mut out = Vec::with_capacity(32 + sealed.len());
        out.extend_from_slice(&eph_pk);
        out.extend_from_slice(&sealed);
        Ok(out)
    }

    /// Opens a sealed invite envelope addressed to `(recipient_pk, recipient_x25519_secret)` in `scope_channel`.
    pub fn open(
        scope_channel: &FolderId,
        recipient_pk: &[u8; 32],
        recipient_x25519_secret: &[u8; 32],
        bytes: &[u8],
    ) -> Option<Self> {
        if bytes.len() <= 32 + 16 {
            return None;
        }
        let eph_pk: [u8; 32] = bytes[..32].try_into().ok()?;
        if !is_valid_x25519(&eph_pk) {
            return None;
        }
        let sec = StaticSecret::from(*recipient_x25519_secret);
        let my_xpk = PublicKey::from(&sec).to_bytes();
        let shared = sec.diffie_hellman(&PublicKey::from(eph_pk));
        if shared.as_bytes().iter().all(|&b| b == 0) {
            return None;
        }
        let key = derive_invite_key(shared.as_bytes(), scope_channel, recipient_pk, &eph_pk);
        let aad = subchat_invite_aad(scope_channel, recipient_pk, &my_xpk, &eph_pk);
        let mut buf = bytes[32..].to_vec();
        let plain = key.open_in_place(Nonce::assume_unique_for_key(SUBCHAT_INVITE_NONCE), Aad::from(&aad), &mut buf).ok()?;
        Self::from_bytes(plain).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct::{public_of, secret_of};
    use crate::keys::FolderSecret;
    use crate::members::{Body, Role};

    fn dev(seed: u8) -> DeviceKey {
        DeviceKey::from_seed(&[seed; 32])
    }

    /// BlindObject signing, round-trip, TTL clamping, and tamper detection: fails if a tampered object verifies,
    /// if TTL past `MAX_BLIND_TTL_S` is accepted, or if payload caps are ignored.
    #[test]
    fn blind_object_roundtrip_and_tamper_rejection() {
        let author = dev(1);
        let scope = FolderId([0xaa; 32]);
        let tag = recipient_tag(&scope, dev(2).public_key());
        let obj = BlindObject::sign(&author, scope, BlindKind::SubChatInvite, tag, 1_000, 1_000 + MAX_BLIND_TTL_S + 999, b"opaque".to_vec()).unwrap();
        assert_eq!(obj.expires_s, 1_000 + MAX_BLIND_TTL_S, "TTL clamped");
        assert!(obj.verify());
        assert!(!obj.expired(obj.expires_s));
        assert!(obj.expired(obj.expires_s + 1));

        let back = BlindObject::from_bytes(&obj.to_bytes()).unwrap();
        assert_eq!(back, obj);
        assert_eq!(back.id(), obj.id());

        let mut tampered = obj.clone();
        tampered.payload[0] ^= 1;
        assert!(!tampered.verify(), "tampered payload rejected");
        assert_ne!(tampered.id(), obj.id(), "id is content-addressed");

        let mut bad_ttl = obj.clone();
        bad_ttl.expires_s = bad_ttl.created_s + MAX_BLIND_TTL_S + 1;
        assert!(!bad_ttl.verify(), "overlong TTL rejected");

        let too_big = BlindObject::sign(&author, scope, BlindKind::EncryptedBlob, tag, 1_000, 2_000, vec![0; MAX_BLIND_PAYLOAD + 1]);
        assert!(too_big.is_err());
    }

    /// SubChatInviteEnvelope seals only to the intended recipient and scope: fails if a wrong recipient, wrong
    /// scope, tampered ciphertext, or low-order X25519 key succeeds.
    #[test]
    fn subchat_invite_envelope_binds_recipient_and_scope() {
        let scope = FolderId([0x11; 32]);
        let other_scope = FolderId([0x22; 32]);
        let bob = dev(2);
        let carol = dev(3);
        let bob_sec = secret_of(&bob);
        let bob_xpk = public_of(&bob_sec);
        let carol_sec = secret_of(&carol);

        let sub_secret = FolderSecret::from_bytes([0x55; 32]);
        let st = Statement::by_owner(
            &sub_secret,
            Body::Grant { device: *bob.public_key(), role: Role::ReadWrite, serial: 1, at_s: 100, invite: None },
        );
        let env = SubChatInviteEnvelope { sub_channel_pk: *sub_secret.public_key(), statements: vec![st] };
        let sealed = env.seal(&scope, bob.public_key(), &bob_xpk, [0x77; 32]).unwrap();

        assert_eq!(SubChatInviteEnvelope::open(&scope, bob.public_key(), &bob_sec, &sealed), Some(env));
        assert!(SubChatInviteEnvelope::open(&other_scope, bob.public_key(), &bob_sec, &sealed).is_none(), "wrong scope");
        assert!(SubChatInviteEnvelope::open(&scope, carol.public_key(), &carol_sec, &sealed).is_none(), "wrong recipient");
        let mut flipped = sealed.clone();
        *flipped.last_mut().unwrap() ^= 1;
        assert!(SubChatInviteEnvelope::open(&scope, bob.public_key(), &bob_sec, &flipped).is_none(), "tampered ciphertext");

        assert!(SubChatInviteEnvelope { sub_channel_pk: [1; 32], statements: vec![] }
            .seal(&scope, bob.public_key(), &[0; 32], [0x77; 32])
            .is_err(), "low-order key rejected");
    }

    /// Routing tags are domain-separated across scopes and kinds so blind hosts cannot correlate tags.
    #[test]
    fn blind_tags_are_domain_separated() {
        let s1 = FolderId([1; 32]);
        let s2 = FolderId([2; 32]);
        let id = [3; 32];
        let t_rec_1 = recipient_tag(&s1, &id);
        let t_rec_2 = recipient_tag(&s2, &id);
        let t_room = room_tag(&s1, &FolderId(id));
        let t_blob = blob_tag(&s1, &FolderId(id), &id);
        assert_ne!(t_rec_1, t_rec_2);
        assert_ne!(t_rec_1, t_room);
        assert_ne!(t_room, t_blob);
    }
}
