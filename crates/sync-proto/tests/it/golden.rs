//! The wire format as 0.1.6 writes it, frozen: every message type, statement kind, invitation link and proof, as
//! bytes (hex), channels included (types 17 to 22: channel messages and topics, a channel link, private messages
//! and the keys they are sealed to), and the types later versions added (23; 24 to 27, on-demand folders). Each decodes to its value and
//! encodes back to the same bytes, so a change to the format fails here first. 0.1.6 is the baseline every later
//! version must still read (`PROTOCOL.md`): these vectors only ever get new entries, never edits.
//!
//! `SEEDWELL_GOLDEN_PRINT=1 cargo test golden -- --nocapture` prints the table for a new entry.
//!
//! Then the rules for what later versions may send: appended fields, records that grew, kinds and values this
//! version does not know, and a peer with a newer protocol and features.

use seedwell_sync_proto::chat::{AuthorHave, ChatMessage, Draft, MessageKind};
use seedwell_sync_proto::direct::{DirectBody, DirectDraft, DirectKey, DirectMessage, secret_of};
use seedwell_sync_proto::codec::{DecodeError, Frame, Reader};
use seedwell_sync_proto::device::DeviceKey;
use seedwell_sync_proto::ids::{DeviceId, FolderId, ShortId};
use seedwell_sync_proto::keys::{FolderSecret, KeyError, Proof};
use seedwell_sync_proto::members::{
    Body, CHANNEL_AGENTS, FOLLOW_ON_DEMAND, FOLLOW_REMOVED, FollowTarget, Invite, InviteLink, Membership, Role, Signer, Statement, check_redeem, new_invite, redeem_proof,
};
use seedwell_sync_proto::model::{ChunkRef, Counter, FileInfo, FileKind, IndexEntry, SignedFile, Version};
use seedwell_sync_proto::msg::*;
use seedwell_sync_proto::reach::LinkReach;

const T: u64 = 1_793_491_200; // 2026-11-01

fn secret() -> FolderSecret {
    FolderSecret::from_bytes([1; 32])
}

fn dev(n: u8) -> DeviceKey {
    DeviceKey::from_seed(&[n; 32])
}

fn fid() -> FolderId {
    FolderId::of_public_key(secret().public_key())
}

fn version(pairs: &[(u64, u64)]) -> Version {
    Version::from_counters(pairs.iter().map(|&(id, value)| Counter { id: ShortId(id), value }).collect()).unwrap()
}

fn invite(issuer: Option<&DeviceKey>, role: Role, n: u8) -> Invite {
    let s = secret();
    let who = issuer.map_or(Signer::Folder, |k| Signer::Device(*k.public_key()));
    let sign = |m: &[u8]| match issuer {
        None => s.sign(m),
        Some(k) => k.sign(m),
    };
    new_invite(*s.public_key(), [n; 16], [n; 32], role, 1, T + 7 * 86_400, T, who, &sign)
}

/// One of each statement kind, and an admin's grant.
fn statements() -> Vec<(&'static str, Statement)> {
    let s = secret();
    let admin = dev(2);
    vec![
        ("statement 1 grant", Statement::by_owner(&s, Body::Grant { device: *dev(3).public_key(), role: Role::Owner, serial: 1, at_s: T, invite: None })),
        (
            "statement 1 grant by an admin",
            Statement::by_device(&admin, &fid(), Body::Grant { device: *dev(4).public_key(), role: Role::ReadWrite, serial: 0, at_s: T, invite: Some(invite(Some(&admin), Role::ReadWrite, 5)) }),
        ),
        ("statement 2 remove", Statement::by_owner(&s, Body::Remove { device: *dev(4).public_key(), serial: 3, at_s: T + 1 })),
        ("statement 3 invite", Statement::by_owner(&s, Body::Invite(invite(None, Role::ReadOnly, 6)))),
        ("statement 4 revoke", Statement::by_device(&admin, &fid(), Body::Revoke { id: [6; 16], at_s: T + 2 })),
        ("statement 5 share until", Statement::by_owner(&s, Body::ShareUntil { until_s: T + 30 * 86_400, serial: 4, at_s: T })),
        // Protocol 4 (0.1.20): the owners' Read only setting.
        ("statement 12 read only", Statement::by_owner(&s, Body::ReadOnly { on: true, serial: 5, at_s: T + 3 })),
        // 0.1.9
        (
            "statement 6 profile",
            Statement::by_device(&admin, &fid(), Body::Profile { device_name: "Kim's MacBook Air".into(), user_name: "kim".into(), serial: 1, at_s: T }),
        ),
        // 0.1.12
        ("statement 7 channel", Statement::by_owner(&s, Body::Channel { flags: CHANNEL_AGENTS, at_s: T })),
        // 0.1.13
        ("statement 8 agents", Statement::by_owner(&s, Body::Agents { open: true, serial: 1, at_s: T })),
        ("statement 8 agents by an admin", Statement::by_device(&admin, &fid(), Body::Agents { open: false, serial: 2, at_s: T + 5 })),
        // 0.1.13: "on all my devices", in a devices group.
        (
            "statement 9 follow",
            Statement::by_device(&admin, &fid(), Body::Follow { target: FollowTarget::Folder, target_pk: [0x3c; 32], name: "Seedwell Development".into(), on: true, serial: 1, at_s: T, flags: 0 }),
        ),
        ("statement 10 moved", Statement::by_device(&admin, &fid(), Body::Moved { target_pk: [0x3e; 32], at_s: T + 9 })),
        (
            "statement 11 rendezvous",
            Statement::by_device(&admin, &fid(), Body::Rendezvous { url: "https://seedwell-rendezvous.kim.workers.dev".into(), serial: 1, at_s: T }),
        ),
        // 0.1.14: a Follow with flags (on demand; removed by its owner), the 0.1.13 bytes and the flags after them.
        (
            "statement 9 follow on demand",
            Statement::by_device(&admin, &fid(), Body::Follow { target: FollowTarget::Folder, target_pk: [0x3c; 32], name: "Photos".into(), on: true, serial: 2, at_s: T, flags: FOLLOW_ON_DEMAND }),
        ),
        (
            "statement 9 follow removed",
            Statement::by_device(&admin, &fid(), Body::Follow { target: FollowTarget::Folder, target_pk: [0x3c; 32], name: "Photos".into(), on: false, serial: 3, at_s: T + 1, flags: FOLLOW_REMOVED }),
        ),
    ]
}

fn entry(seq: u64, path: &str, kind: FileKind, deleted: bool) -> IndexEntry {
    let file = kind == FileKind::File && !deleted;
    let info = FileInfo {
        path: path.into(),
        kind,
        size: if file { 5_000_000 } else { 0 },
        mtime_ns: 1_793_491_200_123_456_789,
        exec: path.ends_with(".sh"),
        deleted,
        version: version(&[(0x1122_3344_5566_7788, T), (0x99aa_bbcc_ddee_ff00, 3)]),
        modified_by: ShortId(0x1122_3344_5566_7788),
        file_id: [seq as u8; 16],
        symlink_target: if kind == FileKind::Symlink { "../target".into() } else { String::new() },
        conflict_of: path.contains("conflict").then(|| "Notes/plan.txt".into()),
        chunks: if file { vec![ChunkRef { len: 4_194_304, hash: [0xc1; 32] }, ChunkRef { len: 805_696, hash: [0xc2; 32] }] } else { vec![] },
    };
    IndexEntry { sequence: seq, invalid: seq == 4, dataless: false, on_demand: false, file: SignedFile { info, sig: [seq as u8 + 0x40; 64] } }
}

/// One of each message type.
fn messages() -> Vec<(&'static str, Message)> {
    let a = dev(7);
    // The statements 0.1.6 had (the message is frozen with them).
    let st = statements().into_iter().take(6).map(|(_, s)| s).collect::<Vec<_>>();
    vec![
        ("message 1 hello", Message::Hello(Hello { protocol: 2, client: "Seedwell 0.1.6".into(), device_name: "Kari's MacBook".into(), min_protocol: 2, features: 0, x25519: None })),
        (
            "message 2 join",
            Message::Join(Join {
                folders: vec![JoinFolder {
                    folder_id: fid(),
                    proofs: vec![Proof::Grant(st[0].to_bytes()), Proof::Invite(redeem()), Proof::Unknown { kind: 9, data: vec![1, 2] }],
                    my_index_id: 0x0102_0304_0506_0708,
                    your_index_id: 77,
                    your_max_seq: 1234,
                }],
            }),
        ),
        ("message 3 members", Message::Members(Members { folder_id: fid(), statements: st })),
        (
            "message 4 index",
            Message::Index(Index {
                folder_id: fid(),
                index_id: 0x0a0b_0c0d,
                full: true,
                entries: vec![
                    entry(1, "Notes/plan.txt", FileKind::File, false),
                    entry(2, "Notes", FileKind::Dir, false),
                    entry(3, "Notes/link", FileKind::Symlink, false),
                    entry(4, "Notes/old.sh", FileKind::File, true),
                    entry(5, "Notes/plan (conflict).txt", FileKind::File, false),
                ],
                done: true,
            }),
        ),
        (
            "message 5 request",
            Message::Request(Request { id: 9, folder_id: fid(), path: "Notes/plan.txt".into(), offset: 4_194_304, len: 805_696, hash: [0xc2; 32], from_temp: true }),
        ),
        ("message 6 response", Message::Response(Response { id: 9, code: ResponseCode::Ok, data: b"chunk bytes".to_vec() })),
        ("message 6 response busy", Message::Response(Response { id: 10, code: ResponseCode::Busy, data: vec![] })),
        (
            "message 7 progress",
            Message::Progress(Progress { folder_id: fid(), updates: vec![ProgressUpdate { path: "Big.mov".into(), version: version(&[(5, T)]), have: vec![0, 1, 7] }] }),
        ),
        (
            "message 8 addresses",
            Message::Addresses(Addresses { records: vec![AddressRecord::sign(&a, vec!["192.0.2.1:22100".into(), "utp://192.0.2.1:22100".into()], "relay://198.51.100.9:22067#ABC".into(), T)] }),
        ),
        ("message 9 ping", Message::Ping),
        ("message 10 close", Message::Close(Close { reason: "no folders in common".into() })),
        ("message 11 rendezvous", Message::Rendezvous(Rendezvous { target: DeviceId([0x21; 32]), candidates: vec!["203.0.113.5:40000".into()] })),
        ("message 12 introduce", Message::Introduce(Introduce { from: DeviceId([0x22; 32]), candidates: vec!["203.0.113.6:40001".into()], punch_at_ms: T * 1000 + 250 })),
        ("message 13 relay open", Message::RelayOpen(RelayOpen { target: DeviceId([0x23; 32]), session: 3 })),
        ("message 14 relay data", Message::RelayData(RelayData { session: 3, data: vec![0, 1, 2, 3] })),
        ("message 15 relay close", Message::RelayClose(RelayClose { session: 3 })),
        ("message 16 owner key", Message::OwnerKey(OwnerKey { folder_id: fid(), secret: [0x5e; 32] })),
        (
            "message 17 chat join",
            Message::ChatJoin(ChatJoin {
                channels: vec![JoinChannel { channel_id: fid(), proofs: vec![Proof::Grant(statements()[0].1.to_bytes()), Proof::Invite(redeem())] }],
            }),
        ),
        (
            "message 18 chat have",
            Message::ChatHave(ChatHave {
                channel_id: fid(),
                floor_at_ms: T * 1000 - 86_400_000,
                authors: vec![AuthorHave::of(*dev(3).public_key(), [1, 2, 3, 7]), AuthorHave::of(*a.public_key(), [5])],
            }),
        ),
        ("message 19 chat messages", Message::ChatMessages(ChatMessages { channel_id: fid(), messages: chat().into_iter().map(|(_, m)| m).collect() })),
        ("message 20 direct keys", Message::DirectKeys(DirectKeys { records: vec![direct_key(3), direct_key(7)] })),
        ("message 21 direct have", Message::DirectHave(DirectHave { authors: vec![AuthorHave::of(*dev(3).public_key(), [1, 2])] })),
        ("message 22 direct messages", Message::DirectMessages(DirectMessages { messages: direct().into_iter().map(|(_, m)| m).collect() })),
        // 0.1.9
        ("message 23 direct join", Message::DirectJoin(DirectJoin { conversation: true, user_name: "Kim".into() })),
        // 0.1.12 (on-demand folders)
        (
            "message 24 hold query",
            Message::HoldQuery(HoldQuery {
                id: 9,
                folder_id: fid(),
                files: vec![HeldFile { path: "Notes/plan.txt".into(), version: version(&[(0x1122_3344_5566_7788, T)]), content: [0xd1; 32] }],
            }),
        ),
        ("message 25 hold reply", Message::HoldReply(HoldReply { id: 9, held: vec![true, false] })),
        (
            "message 26 rename request",
            Message::RenameRequest(RenameRequest { id: 10, folder_id: fid(), from: "Notes".into(), to: "Papers/Notes".into(), seen: [0xd2; 32], ttl_ms: 10_000 }),
        ),
        ("message 27 rename reply", Message::RenameReply(RenameReply { id: 10, outcome: RenameOutcome::Busy, reason: "busy".into() })),
        // 0.1.13 (your devices): a sibling's proofs, a joining device's, and one for a folder that follows.
        (
            "message 28 devices join",
            Message::DevicesJoin(DevicesJoin {
                groups: vec![JoinChannel { channel_id: fid(), proofs: vec![Proof::Grant(statements()[0].1.to_bytes()), Proof::Invite(redeem())] }],
            }),
        ),
        // Protocol 4 (0.1.20): an admin asks an owner's device to remove a user, and its answer.
        ("message 35 remove request", Message::RemoveRequest(RemoveRequest::new(&dev(2), fid(), *dev(5).public_key(), 3, T + 7))),
        ("message 36 remove reply", Message::RemoveReply(RemoveReply { folder_id: fid(), device: *dev(5).public_key(), refused: Some("only an admin of the folder can ask its owner to remove a device".into()) })),
        ("message 36 remove reply done", Message::RemoveReply(RemoveReply { folder_id: fid(), device: *dev(5).public_key(), refused: None })),
        (
            "message 2 join with a sibling proof",
            Message::Join(Join {
                folders: vec![JoinFolder { folder_id: fid(), proofs: vec![Proof::Sibling(vec![0x3d; 32])], my_index_id: 5, your_index_id: 0, your_max_seq: 0 }],
            }),
        ),
    ]
}

/// A device's key for private messages.
fn direct_key(n: u8) -> DirectKey {
    DirectKey::of(&dev(n), T * 1000 + n as u64)
}

/// A private message each way between dev(3) and dev(7): text, and an agent's JSON answer to it.
fn direct() -> Vec<(&'static str, DirectMessage)> {
    let (anna, agent) = (dev(3), dev(7));
    let seal = |from: &DeviceKey, to: u8, d: DirectDraft| DirectMessage::seal(from, dev(to).public_key(), &direct_key(to).x25519, d).unwrap();
    vec![
        (
            "direct 1 text",
            seal(
                &anna,
                7,
                DirectDraft {
                    id: [0x31; 16],
                    seq: 1,
                    at_ms: T * 1000 + 10,
                    body: DirectBody { reply_to: None, agent: None, kind: MessageKind::Text, body: "Bare oss to?".as_bytes().to_vec(), extra: Vec::new() },
                    ephemeral_secret: [0x41; 32],
                },
            ),
        ),
        (
            "direct 2 json from an agent",
            seal(
                &agent,
                3,
                DirectDraft {
                    id: [0x32; 16],
                    seq: 1,
                    at_ms: T * 1000 + 20,
                    body: DirectBody { reply_to: Some([0x31; 16]), agent: Some("claude-code".into()), kind: MessageKind::Json, body: br#"{"ok":true}"#.to_vec(), extra: Vec::new() },
                    ephemeral_secret: [0x42; 32],
                },
            ),
        ),
    ]
}

/// One message of each kind: text, an agent's JSON answer, a kind of a later version, a new topic and a message in
/// it.
fn chat() -> Vec<(&'static str, ChatMessage)> {
    let (anna, agent) = (dev(3), dev(7));
    let ch = fid();
    let sign = |k: &DeviceKey, d: Draft| ChatMessage::sign(k, &ch, d).unwrap();
    vec![
        (
            "chat 1 text",
            sign(&anna, Draft { id: [0x11; 16], seq: 1, at_ms: T * 1000 + 5, reply_to: None, topic: None, agent: None, kind: MessageKind::Text, body: "Middag kl. 18?".as_bytes().to_vec() }),
        ),
        (
            "chat 2 json from an agent",
            sign(
                &agent,
                Draft {
                    id: [0x12; 16],
                    seq: 4,
                    at_ms: T * 1000 + 900,
                    reply_to: Some([0x11; 16]),
                    topic: None,
                    agent: Some("claude-code".into()),
                    kind: MessageKind::Json,
                    body: br#"{"answer":"yes","confidence":0.9}"#.to_vec(),
                },
            ),
        ),
        (
            "chat 3 later kind",
            sign(&anna, Draft { id: [0x13; 16], seq: 2, at_ms: T * 1000 + 1200, reply_to: Some([0x12; 16]), topic: None, agent: None, kind: MessageKind::Unknown(9), body: vec![0x12, 0x01] }),
        ),
        (
            "chat 4 topic",
            sign(&anna, Draft { id: [0x14; 16], seq: 3, at_ms: T * 1000 + 1500, reply_to: None, topic: None, agent: None, kind: MessageKind::Topic, body: "Lørdag".as_bytes().to_vec() }),
        ),
        (
            "chat 5 in a topic",
            sign(&agent, Draft { id: [0x15; 16], seq: 5, at_ms: T * 1000 + 1800, reply_to: None, topic: Some([0x14; 16]), agent: None, kind: MessageKind::Text, body: "Bord for 4 kl. 18".as_bytes().to_vec() }),
        ),
    ]
}

fn chat_link() -> InviteLink {
    InviteLink { invite: invite(None, Role::ReadWrite, 9), token_seed: [9; 32], name: Some("Middag".into()), agents: false, reach: None }
}

/// A link to a channel open to agents (0.1.13: `agents=yes`, which older versions ignore).
fn agents_chat_link() -> InviteLink {
    InviteLink { invite: invite(None, Role::ReadWrite, 11), token_seed: [11; 32], name: Some("Bridge".into()), agents: true, reach: None }
}

/// The channel a folder's link also invites to (`format_bundle`): another channel than [`chat_link`]'s folder key.
fn bundled_channel() -> InviteLink {
    let ch = FolderSecret::from_bytes([2; 32]);
    let invite = new_invite(*ch.public_key(), [10; 16], [10; 32], Role::ReadWrite, 1, T + 7 * 86_400, T, Signer::Folder, &|m: &[u8]| ch.sign(m));
    InviteLink { invite, token_seed: [10; 32], name: Some("Family Photos chat".into()), agents: false, reach: None }
}

fn link() -> InviteLink {
    InviteLink { invite: invite(None, Role::ReadWrite, 8), token_seed: [8; 32], name: Some("Family Photos".into()), agents: false, reach: None }
}

/// Where the maker of a link is (0.1.13: `a=`, sealed; older versions ignore it).
fn reach() -> LinkReach {
    LinkReach {
        device: DeviceId(*dev(5).public_key()),
        name: "Kristian's Mac mini".into(),
        lan: vec!["192.168.68.57:55799".parse().unwrap(), "[fd7a:115c:a1e0::5]:55799".parse().unwrap()],
        public: Some("84.212.3.4:41000".parse().unwrap()),
        rendezvous: None,
    }
}

fn redeem() -> Vec<u8> {
    redeem_proof(&invite(None, Role::ReadWrite, 8), &[8; 32], dev(9).public_key(), &[0xee; 32])
}

fn encode(m: &Message) -> Vec<u8> {
    let mut out = Vec::new();
    m.encode(&mut out);
    out
}

fn decode(b: &[u8]) -> Message {
    let (f, used) = Frame::split(b).unwrap().unwrap();
    assert_eq!(used, b.len());
    Message::decode(f).unwrap()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

/// Every vector as this build writes it.
fn written() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = messages().iter().map(|(n, m)| (n.to_string(), hex(&encode(m)))).collect();
    out.extend(statements().iter().map(|(n, s)| (n.to_string(), hex(&s.to_bytes()))));
    out.push(("link".into(), link().format()));
    out.push(("proof 5 redeem".into(), hex(&redeem())));
    out.extend(chat().iter().map(|(n, m)| (n.to_string(), hex(&m.to_bytes()))));
    out.push(("chat link".into(), chat_link().format_chat()));
    out.push(("folder and channel link".into(), link().format_bundle(&bundled_channel())));
    out.extend(direct().iter().map(|(n, m)| (n.to_string(), hex(&m.to_bytes()))));
    let mut key = Vec::new();
    direct_key(3).put(&mut key);
    out.push(("direct key".into(), hex(&key)));
    out.push(("chat link for agents".into(), agents_chat_link().format_chat()));
    out.push(("link with addresses".into(), InviteLink { reach: Some(reach()), ..link() }.format()));
    out.push(("chat link with addresses".into(), InviteLink { reach: Some(reach()), ..agents_chat_link() }.format_chat()));
    out.push(("folder and channel link with addresses".into(), InviteLink { reach: Some(reach()), ..link() }.format_bundle(&bundled_channel())));
    out.push(("devices link".into(), devices_link().format_devices()));
    out
}

/// A link to pair a device (0.1.13): an invitation of the devices group made by a device, with where it is.
fn devices_link() -> InviteLink {
    let me = dev(5);
    InviteLink { invite: invite(Some(&me), Role::ReadWrite, 12), token_seed: [12; 32], name: Some("Kristian's Mac mini".into()), agents: false, reach: Some(reach()) }
}

fn frozen(name: &str) -> &'static str {
    GOLDEN.iter().find(|(n, _)| *n == name).map(|(_, v)| *v).unwrap_or_else(|| panic!("no frozen vector for {name}"))
}

#[test]
fn golden_vectors_are_frozen() {
    if std::env::var_os("SEEDWELL_GOLDEN_PRINT").is_some() {
        // The entries not frozen yet (the frozen ones never change).
        for (n, v) in written().into_iter().filter(|(n, _)| !GOLDEN.iter().any(|(g, _)| g == n)) {
            println!("    (\"{n}\", \"{v}\"),");
        }
        return;
    }
    for (n, v) in written() {
        assert_eq!(v, frozen(&n), "{n} is not written as it was frozen");
    }
    assert_eq!(GOLDEN.len(), written().len(), "every frozen vector is still written");
    // And each reads back as its value.
    for (n, m) in messages() {
        assert_eq!(decode(&unhex(frozen(n))), m, "{n}");
    }
    for (n, s) in statements() {
        assert_eq!(Statement::from_bytes(&unhex(frozen(n))).unwrap(), s, "{n}");
        assert!(s.verify(secret().public_key()), "{n}");
    }
    assert_eq!(InviteLink::parse(frozen("link")).unwrap(), link());
    assert_eq!(InviteLink::parse_chat(frozen("chat link")).unwrap(), chat_link());
    assert_eq!(InviteLink::parse_chat(frozen("chat link for agents")).unwrap(), agents_chat_link());
    assert!(InviteLink::parse(frozen("chat link")).is_err() && InviteLink::parse_chat(frozen("link")).is_err(), "one kind each");
    let bundle = frozen("folder and channel link");
    assert_eq!(InviteLink::parse_bundle(bundle).unwrap(), (link(), Some(bundled_channel())));
    assert_eq!(InviteLink::parse(bundle).unwrap(), link(), "a folder link to anything that reads only that");
    assert_eq!(InviteLink::parse_chat(bundle), Err(KeyError::FolderLink));
    assert_eq!(InviteLink::parse_bundle(frozen("link")).unwrap(), (link(), None));
    // 0.1.13's address block: read here; the invitation is the same one an older version reads (it ignores `a=`,
    // as the frozen links without it show: the text before the block is exactly the older link).
    let with = InviteLink { reach: Some(reach()), ..link() };
    assert_eq!(InviteLink::parse(frozen("link with addresses")).unwrap(), with);
    assert_eq!(frozen("link with addresses").split_once("&a=").unwrap().0, frozen("link"));
    let chat_with = InviteLink { reach: Some(reach()), ..agents_chat_link() };
    assert_eq!(InviteLink::parse_chat(frozen("chat link with addresses")).unwrap(), chat_with);
    assert_eq!(frozen("chat link with addresses").split_once("&a=").unwrap().0, frozen("chat link for agents"));
    let both = frozen("folder and channel link with addresses");
    assert_eq!(InviteLink::parse_bundle(both).unwrap(), (with, Some(InviteLink { reach: Some(reach()), ..bundled_channel() })));
    assert_eq!(both.split_once("&a=").unwrap().0, frozen("folder and channel link"));
    for (n, m) in chat() {
        let back = ChatMessage::from_bytes(&unhex(frozen(n))).unwrap();
        assert_eq!(back, m, "{n}");
        assert!(back.verify(&fid()), "{n}");
    }
    for (n, m) in direct() {
        let back = DirectMessage::from_bytes(&unhex(frozen(n))).unwrap();
        assert_eq!(back, m, "{n}");
        assert!(back.verify(), "{n}");
        let to = if back.recipient == *dev(7).public_key() { dev(7) } else { dev(3) };
        assert!(back.open(&secret_of(&to)).is_some_and(|b| b.kind != MessageKind::Topic), "{n} opens for its recipient");
        assert!(back.open(&secret_of(&dev(9))).is_none(), "{n} opens for no one else");
    }
    let key = DirectKey::read(&mut Reader::new(&unhex(frozen("direct key")))).unwrap();
    assert!(key == direct_key(3) && key.verify());
    let invite = check_redeem(&unhex(frozen("proof 5 redeem")), dev(9).public_key(), &[0xee; 32]).unwrap();
    assert_eq!(invite, link().invite);
    // 0.1.13: a pairing link reads as its own kind only.
    assert_eq!(InviteLink::parse_devices(frozen("devices link")).unwrap(), devices_link());
    assert_eq!(InviteLink::parse(frozen("devices link")), Err(KeyError::DevicesLink));
    assert_eq!(InviteLink::parse_devices(frozen("link")), Err(KeyError::FolderLink));
}

/// Your devices (0.1.13) to the versions before it: a Follow is a statement kind they do not know (and they never
/// see one: it lives in a devices group only), a Sibling proof is a proof kind they carry and never trust, and
/// type 28 is a message type they skip. Nothing of it gives a role there.
#[test]
fn your_devices_is_unknown_to_the_versions_before_it() {
    let follow = statements().into_iter().find(|(n, _)| *n == "statement 9 follow").unwrap().1;
    let b = follow.to_bytes();
    let old = Statement { body: Body::Unknown { kind: 9, data: b[2..2 + b[1] as usize].to_vec() }, signer: follow.signer, sig: follow.sig, extra: Vec::new() };
    assert_eq!(old.to_bytes(), b, "passed on byte for byte");
    assert!(old.verify(secret().public_key()));
    // A reader without the Sibling kind keeps it as an unknown proof.
    let Message::Join(j) = decode(&unhex(frozen("message 2 join with a sibling proof"))) else { panic!() };
    assert_eq!(j.folders[0].proofs, vec![Proof::Sibling(vec![0x3d; 32])]);
    let frame = unhex(frozen("message 28 devices join"));
    let (f, _) = Frame::split(&frame).unwrap().unwrap();
    assert_eq!(f.kind, 28);
    assert_eq!(Message::decode(Frame { kind: 99, flags: 0, payload: f.payload }).unwrap(), Message::Unknown(99), "an unknown type is skipped");
    assert_eq!(FEATURE_DEVICES, 1 << 4);
}

#[test]
fn fields_appended_to_any_message_are_ignored() {
    for (n, m) in messages() {
        let mut payload = Vec::new();
        m.encode_payload(&mut payload);
        payload.extend_from_slice(&[0x01, 0x80, 0x01, 0xff, 0x00]);
        assert_eq!(Message::decode(Frame { kind: m.kind(), flags: 0, payload: &payload }), Ok(m), "{n}");
    }
}

/// `count ‖ records`, from records given as bytes.
fn records(recs: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![recs.len() as u8];
    for r in recs {
        out.push(r.len() as u8);
        out.extend_from_slice(r);
    }
    out
}

#[test]
fn records_that_grew_are_read_and_ones_with_unknown_values_skipped() {
    // An address record with a field appended inside its own length.
    let rec = AddressRecord::sign(&dev(7), vec!["192.0.2.1:22100".into()], String::new(), T);
    let mut one = Vec::new();
    Message::Addresses(Addresses { records: vec![rec.clone()] }).encode_payload(&mut one);
    let body = one[2..].to_vec();
    let grown = [body.clone(), vec![0x07, 0x07]].concat();
    let Ok(Message::Addresses(a)) = Message::decode(Frame { kind: 8, flags: 0, payload: &records(&[grown, body]) }) else { panic!() };
    assert_eq!(a.records, vec![rec.clone(), rec]);

    // An index batch with an entry of a file kind this version does not know: that one is skipped.
    let mut idx = Vec::new();
    let e = |seq| entry(seq, "a.txt", FileKind::File, false);
    Message::Index(Index { folder_id: fid(), index_id: 1, full: false, entries: vec![e(1), e(2), e(3)], done: false }).encode_payload(&mut idx);
    let mut bare = Vec::new();
    seedwell_sync_proto::msg::encode_entry(&mut bare, 2, false, &e(2).file);
    let kind_at = 1 + 1 + 1 + "a.txt".len(); // sequence, flags, path length, path
    assert_eq!(bare[kind_at], 0, "the kind byte of a file");
    let at = idx.windows(bare.len()).position(|w| w == bare).unwrap();
    idx[at + kind_at] = 9;
    let Ok(Message::Index(i)) = Message::decode(Frame { kind: 4, flags: 0, payload: &idx }) else { panic!() };
    assert_eq!(i.entries.iter().map(|e| e.sequence).collect::<Vec<_>>(), vec![1, 3]);

    // A Join folder record with a field appended.
    let mut j = Vec::new();
    let jf = JoinFolder { folder_id: fid(), proofs: vec![], my_index_id: 1, your_index_id: 2, your_max_seq: 3 };
    Message::Join(Join { folders: vec![jf.clone()] }).encode_payload(&mut j);
    let rec = [j[2..].to_vec(), vec![0x2a]].concat();
    assert_eq!(Message::decode(Frame { kind: 2, flags: 0, payload: &records(&[rec]) }), Ok(Message::Join(Join { folders: vec![jf] })));

    // A cut-off record is still an error, not a skip.
    assert!(matches!(Message::decode(Frame { kind: 8, flags: 0, payload: &[1, 40, 1, 2] }), Err(DecodeError::Truncated(_))));
}

#[test]
fn statements_of_unknown_kinds_or_values_are_kept_passed_on_and_give_no_role() {
    let s = secret();
    let me = dev(3);
    let mut m = Membership::new(*s.public_key());
    m.add([Statement::by_owner(&s, Body::Grant { device: *me.public_key(), role: Role::Owner, serial: 1, at_s: T, invite: None })]);

    // A kind from a later version, signed by the owner: kept as it came, and verified.
    let later = Statement::by_owner(&s, Body::Unknown { kind: 42, data: vec![9, 9, 9] });
    let back = Statement::from_bytes(&later.to_bytes()).unwrap();
    assert_eq!((back.body.clone(), back.to_bytes()), (Body::Unknown { kind: 42, data: vec![9, 9, 9] }, later.to_bytes()));
    assert!(back.verify(s.public_key()));
    m.add([back]);
    assert!(m.statements().any(|st| *st == later));
    // From a device that is no member, it is not kept (as for any statement).
    m.add([Statement::by_device(&dev(5), &fid(), Body::Unknown { kind: 42, data: vec![1] })]);
    assert_eq!(m.statements().count(), 2);

    // A grant with a role this version does not know: kept, no role.
    let st = Statement::by_owner(&s, Body::Grant { device: *dev(4).public_key(), role: Role::ReadWrite, serial: 2, at_s: T, invite: None });
    let mut b = st.to_bytes();
    assert_eq!(b[2 + 32], 3, "the role byte of a Read & write grant");
    b[2 + 32] = 9;
    let odd = Statement::from_bytes(&b).unwrap();
    assert!(matches!(odd.body, Body::Unknown { kind: 1, .. }));
    assert_eq!(odd.to_bytes(), b, "passed on unchanged");

    // A known kind whose body grew: read, the new bytes kept, the signature still good.
    let remove = statements()[2].1.to_bytes();
    let body = remove[2..2 + remove[1] as usize].to_vec();
    let grown = Statement::by_owner(&s, Body::Unknown { kind: 2, data: [body, vec![0xab, 0xcd]].concat() });
    let read = Statement::from_bytes(&grown.to_bytes()).unwrap();
    assert!(matches!(read.body, Body::Remove { serial: 3, at_s, .. } if at_s == T + 1), "{:?}", read.body);
    assert_eq!((read.extra.as_slice(), read.to_bytes()), (&[0xab, 0xcd][..], grown.to_bytes()));
    assert!(read.verify(s.public_key()));
    m.add([read.clone()]);
    assert!(m.is_removed(dev(4).public_key()), "its known part counts");

    // A Members message keeps them all; a statement it cannot frame (an unknown signer kind) is left out.
    let mut bad = later.to_bytes();
    let signer_at = bad.len() - 65;
    bad[signer_at] = 7;
    let mut p = fid().0.to_vec();
    p.extend(records(&[later.to_bytes(), bad, odd.to_bytes()]));
    let Ok(Message::Members(ms)) = Message::decode(Frame { kind: 3, flags: 0, payload: &p }) else { panic!() };
    assert_eq!(ms.statements, vec![later, odd]);
}

/// An agent channel's mark (statement kind 7, 0.1.12) to the versions before it (0.1.6 to 0.1.11), and their channels to
/// this one: each sees an ordinary channel, and nothing is lost on the way through an older device.
#[test]
fn an_agent_channel_is_an_ordinary_channel_to_a_device_before_its_mark_and_back() {
    let s = secret();
    let owner_grant = statements()[0].1.clone();
    let mark = statements().into_iter().find(|(n, _)| *n == "statement 7 channel").unwrap().1;
    let b = unhex(frozen("statement 7 channel"));
    assert_eq!((b[0], b.len()), (7, 2 + b[1] as usize + 1 + 64), "kind 7, its body, the owner as signer, the signature");

    // How those versions read it: a kind they do not know (their `read_body` knows 1 to 6), so the whole body as
    // `Unknown`. Its signature checks, it goes into their membership (an owner's statement always does) and is
    // stored and passed on byte for byte, and it gives no role and changes none.
    let old = Statement { body: Body::Unknown { kind: 7, data: b[2..2 + b[1] as usize].to_vec() }, signer: Signer::Folder, sig: mark.sig, extra: Vec::new() };
    assert_eq!(old.to_bytes(), b, "passed on unchanged");
    assert!(old.verify(s.public_key()));
    let mut older = Membership::new(*s.public_key());
    older.add([owner_grant.clone()]);
    let roles = |m: &Membership| m.members().map(|(pk, mm)| (*pk, mm.role)).collect::<Vec<_>>();
    let before = roles(&older);
    older.add([old.clone()]);
    assert!(older.statements().any(|st| *st == old) && roles(&older) == before && !older.agents());

    // What an older device then sends (its Members message, frozen layout) is the mark again for this version.
    let mut p = fid().0.to_vec();
    let sent: Vec<Vec<u8>> = older.statements().map(Statement::to_bytes).collect();
    p.extend(records(&sent));
    let Ok(Message::Members(ms)) = Message::decode(Frame { kind: 3, flags: 0, payload: &p }) else { panic!() };
    assert!(ms.statements.contains(&mark), "read as the channel statement it was");
    let mut newer = Membership::new(*s.public_key());
    newer.add(ms.statements);
    assert!(newer.agents() && newer.role(dev(3).public_key()) == Some(Role::Owner));

    // A channel those versions made has no channel statement: an ordinary channel here (closed to agents until its
    // user opens it), from their frozen Members message as from any other.
    let Message::Members(frozen_members) = decode(&unhex(frozen("message 3 members"))) else { panic!() };
    let mut theirs = Membership::new(*s.public_key());
    theirs.add(frozen_members.statements);
    assert!(theirs.role(dev(3).public_key()) == Some(Role::Owner) && !theirs.agents());
}

/// Agents: Yes/No (statement kind 8, 0.1.13) to the versions before it: a kind they do not know, kept and passed on
/// byte for byte (an admin's too, while it is an admin there), giving no role. To 0.1.12 a channel is then open to its
/// agents exactly while it carries the kind 7 mark, which 0.1.13 no longer writes: a channel made or switched on since
/// stays closed to agents on a 0.1.12 device, and one 0.1.12 marked stays open there even after a No (that device goes
/// by its mark alone; its user still closes it with its own per-Mac switch). Nothing breaks either way.
#[test]
fn agents_yes_or_no_is_an_unknown_kind_to_the_versions_before_it_and_passes_through() {
    let s = secret();
    let owner_grant = statements()[0].1.clone();
    let admin_grant = Statement::by_owner(&s, Body::Grant { device: *dev(2).public_key(), role: Role::Admin, serial: 2, at_s: T, invite: None });
    let named = |n: &str| statements().into_iter().find(|(name, _)| *name == n).unwrap().1;
    let (yes, no) = (named("statement 8 agents"), named("statement 8 agents by an admin"));
    let as_old = |st: &Statement| {
        let b = st.to_bytes();
        let body = b[2..2 + b[1] as usize].to_vec();
        Statement { body: Body::Unknown { kind: 8, data: body }, signer: st.signer, sig: st.sig, extra: Vec::new() }
    };
    let (old_yes, old_no) = (as_old(&yes), as_old(&no));
    assert_eq!((old_yes.to_bytes(), old_no.to_bytes()), (yes.to_bytes(), no.to_bytes()), "passed on unchanged");
    assert!(old_yes.verify(s.public_key()) && old_no.verify(s.public_key()));
    let mark = named("statement 7 channel");
    let mut older = Membership::new(*s.public_key());
    older.add([owner_grant.clone(), admin_grant.clone(), mark.clone()]);
    let roles = |m: &Membership| m.members().map(|(pk, mm)| (*pk, mm.role)).collect::<Vec<_>>();
    let before = roles(&older);
    older.add([old_yes.clone(), old_no.clone()]);
    assert!(older.statements().any(|st| *st == old_yes) && older.statements().any(|st| *st == old_no), "both kept");
    assert_eq!(roles(&older), before, "no role from them");

    // What it passes on is the Yes and the No again for this version, which goes by the latest: the admin's No.
    let mut p = fid().0.to_vec();
    let sent: Vec<Vec<u8>> = older.statements().map(Statement::to_bytes).collect();
    p.extend(records(&sent));
    let Ok(Message::Members(ms)) = Message::decode(Frame { kind: 3, flags: 0, payload: &p }) else { panic!() };
    assert!(ms.statements.contains(&yes) && ms.statements.contains(&no));
    let mut newer = Membership::new(*s.public_key());
    newer.add(ms.statements);
    assert!(!newer.agents(), "the admin's later No, over the owner's Yes and the 0.1.12 mark");
    assert_eq!(newer.next_agents_serial(), 3);
}

#[test]
fn a_bundled_channel_part_that_is_damaged_or_the_folder_itself_spoils_the_link() {
    let good = link().format_bundle(&bundled_channel());
    let (head, chat) = good.split_once("&chat=").unwrap();
    let mut damaged = chat.to_string();
    damaged.replace_range(3..4, if &chat[3..4] == "A" { "B" } else { "A" });
    assert_eq!(InviteLink::parse_bundle(&format!("{head}&chat={damaged}")), Err(KeyError::Damaged));
    let itself = link().format_bundle(&link());
    assert_eq!(InviteLink::parse_bundle(&itself), Err(KeyError::Damaged));
    // A channel's link ignores a `chat=` field; a bundle is only ever a folder's.
    let chat_with = format!("{}&chat={}", chat_link().format_chat(), &chat[..chat.find('&').unwrap_or(chat.len())]);
    assert_eq!(InviteLink::parse_chat(&chat_with).unwrap(), chat_link());
    assert_eq!(InviteLink::parse_bundle(&chat_with), Err(KeyError::ChannelLink));
}

#[test]
fn links_and_invitations_of_a_later_version_say_update() {
    let text = link().format();
    let body = text.strip_prefix("seedwell://sync/").unwrap().split('?').next().unwrap();
    let mut bytes = seedwell_sync_proto::base32::decode(body).unwrap();
    // Versions 1 and 2 are spoken by this build; version 3 is a future version.
    bytes[0] = 3;
    // A good check over the new bytes, as a newer Seedwell would write it.
    let n = bytes.len() - 2;
    let d = ring::digest::digest(&ring::digest::SHA256, &[b"seedwell-sync/v2/link".as_slice(), &bytes[..n]].concat());
    bytes[n..].copy_from_slice(&d.as_ref()[..2]);
    let newer = format!("seedwell://sync/{}", seedwell_sync_proto::base32::encode(&bytes));
    assert_eq!(InviteLink::parse(&newer), Err(KeyError::Newer));
    assert!(KeyError::Newer.to_string().contains("newer Seedwell"));
    // An invitation of a later version inside a proof is not read.
    let mut proof = redeem();
    proof[0] = 3;
    assert_eq!(check_redeem(&proof, dev(9).public_key(), &[0xee; 32]), None);
    assert!(Invite::read(&mut Reader::new(&proof)).is_err());
}

#[test]
fn a_peer_with_a_newer_protocol_and_features_is_spoken_to_at_ours() {
    let theirs = Hello { protocol: PROTOCOL + 4, client: "Seedwell 9.0.0".into(), device_name: "Future Mac".into(), min_protocol: PROTOCOL, features: u64::MAX, x25519: None };
    let mut payload = Vec::new();
    Message::Hello(theirs.clone()).encode_payload(&mut payload);
    payload.extend_from_slice(b"\x05later fields");
    let Ok(Message::Hello(h)) = Message::decode(Frame { kind: 1, flags: 0, payload: &payload }) else { panic!() };
    assert_eq!(h, theirs);
    let mine = Hello::new("Seedwell 0.1.6".into(), "Mac".into());
    assert_eq!(agree(&mine, &h), Ok(Agreed { protocol: PROTOCOL, features: FEATURES }));
    // A message type from a later version is skipped.
    assert_eq!(Message::decode(Frame { kind: 99, flags: 0, payload: b"anything" }), Ok(Message::Unknown(99)));
}

/// The frozen table. Add entries for new types and kinds; never change one.
const GOLDEN: &[(&str, &str)] = &[
    ("message 1 hello", "000000230100020e5365656477656c6c20302e312e360e4b6172692773204d6163426f6f6b0200"),
    ("message 2 join", "00000184020001ff029e64389090ed3bd0aecea44c8015b863a7eea036114e2aa1d76daa5ed1f14c5603046b0128ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d1010180829ad70600006e0fac6bc3157adbfa575e36b997a504aca780fd63baa2cfd3e3dfe8226c53a0c4dfb9e8356fa1463e3b6f3cefb254cfb512aefbdb4c250a5e9f72e6d73c4d0905de01019637b249c05e7c8e0191e443ba0d55bf87f417dd29ae535f51072e62af8ec13208080808080808080808080808080808030180f7bed70680829ad706001398f62c6d1a457c51ba6a4b5f3dbd2f69fca93216218dc8997e416bd17d93caadec86809f80941eb3d15ee572b6f1c98f498ec98279554f37107228c506d9c6d3ba625eedeb709fb1c7f99b0fa398e0741e1b7863f056ac5ba48d9549173406b4125bfe4ef842f5d4357d82bafc144a2e88a8dda4c437dd35886b034d025778159f67f11e7416e7c51c4edb90a87d6ba66f6ee7e802b07a152accae6b14380b09020102888e98a8c0e08081014dd209"),
    ("message 3 members", "000003f303009e64389090ed3bd0aecea44c8015b863a7eea036114e2aa1d76daa5ed1f14c56066b0128ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d1010180829ad70600006e0fac6bc3157adbfa575e36b997a504aca780fd63baa2cfd3e3dfe8226c53a0c4dfb9e8356fa1463e3b6f3cefb254cfb512aefbdb4c250a5e9f72e6d73c4d09cc0201e801ca93ac1705187071d67b83c7ff0efe8108e8ec4530575d7726879333dbdabe7c030080829ad70601be01019637b249c05e7c8e0191e443ba0d55bf87f417dd29ae535f51072e62af8ec13205050505050505050505050505050505030180f7bed70680829ad706018139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b3946e7a1cdd29b0b78fd13af4c5598feff4ef2a97166e3ca6f2e4fbfccd80505bf1de648af7dcdfe6f14c003efa20454c99e14e119cf5e21d5233cfc508e37b17ddff1d0cc279e05c7b468c82425b74ebcef43f80d12f68c04dfd8d352bda73eb00018139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b3946cf84f5ebf3c2c63cdbf2e73419a49bd8d1f9a893e851bde21da10cf81bd4cacfac8196124d66225f2c6e9c827ae125c5d6a14f2ae9d22ee42c6d26a91d73f0b690226ca93ac1705187071d67b83c7ff0efe8108e8ec4530575d7726879333dbdabe7c0381829ad70600c99b94f82405dea25a37d8fa12d6700efa8845caaa10e589915368d6bf52ba498d036d2824b9aebeb13c55a8ae81ffef4cfb3eb71c63dc1e893b02457366410ee201039e01019637b249c05e7c8e0191e443ba0d55bf87f417dd29ae535f51072e62af8ec13206060606060606060606060606060606040180f7bed70680829ad706008a875fff1eb38451577acd5afee405456568dd7c89e090863a0557bc7af49f17c492db27f15677af52794012d53ee66cf9a5afe3f550ebb02e0164e0fc886360467a3c3bebf1a2524340d1db7c89e7a50ac87d33490e52ead9252f63b5e4480c006c7ddcd7be02e2c50cc57f50fc671528fcddc08dc0dee1a6b5ed5766fce80ae8e87ffc63b70db958ad58b8d07a222aa87c1c458dc12e33578c66da47c41df5027804150606060606060606060606060606060682829ad706018139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394e9c48e8815846956795e5944cb6a1f46d79fe309d75c82b9145d887f8f32ff0b0fa88ea3d2cf1c59f912621bf5c31adf6a18fce95354d9f1b26f237fbb1b2e0d4e050b809cb8d8060480829ad706008dca1af0b9d0ccdaef792d18a367ccbcd2c4cb5423a3f3f6534f9c6089cbf842b39342e798c8597b5856331d2c9a8bb6b17e3fd18fa24e60f39c92968590be0c"),
    ("message 4 index", "000003a604009e64389090ed3bd0aecea44c8015b863a7eea036114e2aa1d76daa5ed1f14c568d98ac500105d90101000e4e6f7465732f706c616e2e74787400c096b102aab4aeb2d0afe1e3310002112233445566778880829ad70699aabbccddeeff000311223344556677880101010101010101010101010101010100000280808002c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c09631c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c24141414141414141414141414141414141414141414141414141414141414141414141414141414141414141414141414141414141414141414141414141414186010200054e6f7465730100aab4aeb2d0afe1e3310002112233445566778880829ad70699aabbccddeeff000311223344556677880202020202020202020202020202020200000042424242424242424242424242424242424242424242424242424242424242424242424242424242424242424242424242424242424242424242424242424242940103000a4e6f7465732f6c696e6b0200aab4aeb2d0afe1e3310002112233445566778880829ad70699aabbccddeeff0003112233445566778803030303030303030303030303030303092e2e2f7461726765740000434343434343434343434343434343434343434343434343434343434343434343434343434343434343434343434343434343434343434343434343434343438d0104010c4e6f7465732f6f6c642e73680000aab4aeb2d0afe1e3310302112233445566778880829ad70699aabbccddeeff000311223344556677880404040404040404040404040404040400000044444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444444f3010500194e6f7465732f706c616e2028636f6e666c696374292e74787400c096b102aab4aeb2d0afe1e3310002112233445566778880829ad70699aabbccddeeff000311223344556677880505050505050505050505050505050500010e4e6f7465732f706c616e2e7478740280808002c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c09631c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c24545454545454545454545454545454545454545454545454545454545454545454545454545454545454545454545454545454545454545454545454545454501"),
    ("message 5 request", "0000005a0500099e64389090ed3bd0aecea44c8015b863a7eea036114e2aa1d76daa5ed1f14c560e4e6f7465732f706c616e2e74787480808002c09631c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c201"),
    ("message 6 response", "00000010060009000b6368756e6b206279746573"),
    ("message 6 response busy", "0000000506000a0400"),
    ("message 7 progress", "0000003e07009e64389090ed3bd0aecea44c8015b863a7eea036114e2aa1d76daa5ed1f14c56011a074269672e6d6f7601000000000000000580829ad70603000107"),
    ("message 8 addresses", "000000b0080001ab01ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c020f3139322e302e322e313a3232313030157574703a2f2f3139322e302e322e313a32323130301e72656c61793a2f2f3139382e35312e3130302e393a32323036372341424380829ad706e0605a0e6ff801d19f367e05adae9906f9bc08fb4505620ecb7c7704d376e736e37f564fb3099be3752ae1fe09913140829451ac7342b8d007e6140b6341220e"),
    ("message 9 ping", "000000020900"),
    ("message 10 close", "000000170a00146e6f20666f6c6465727320696e20636f6d6d6f6e"),
    ("message 11 rendezvous", "000000350b00212121212121212121212121212121212121212121212121212121212121212101113230332e302e3131332e353a3430303030"),
    ("message 12 introduce", "0000003b0c00222222222222222222222222222222222222222222222222222222222222222201113230332e302e3131332e363a3430303031fad19fa39934"),
    ("message 13 relay open", "000000230d00232323232323232323232323232323232323232323232323232323232323232303"),
    ("message 14 relay data", "000000080e00030400010203"),
    ("message 15 relay close", "000000030f0003"),
    ("message 16 owner key", "0000004210009e64389090ed3bd0aecea44c8015b863a7eea036114e2aa1d76daa5ed1f14c565e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e"),
    ("statement 1 grant", "0128ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d1010180829ad70600006e0fac6bc3157adbfa575e36b997a504aca780fd63baa2cfd3e3dfe8226c53a0c4dfb9e8356fa1463e3b6f3cefb254cfb512aefbdb4c250a5e9f72e6d73c4d09"),
    ("statement 1 grant by an admin", "01e801ca93ac1705187071d67b83c7ff0efe8108e8ec4530575d7726879333dbdabe7c030080829ad70601be01019637b249c05e7c8e0191e443ba0d55bf87f417dd29ae535f51072e62af8ec13205050505050505050505050505050505030180f7bed70680829ad706018139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b3946e7a1cdd29b0b78fd13af4c5598feff4ef2a97166e3ca6f2e4fbfccd80505bf1de648af7dcdfe6f14c003efa20454c99e14e119cf5e21d5233cfc508e37b17ddff1d0cc279e05c7b468c82425b74ebcef43f80d12f68c04dfd8d352bda73eb00018139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b3946cf84f5ebf3c2c63cdbf2e73419a49bd8d1f9a893e851bde21da10cf81bd4cacfac8196124d66225f2c6e9c827ae125c5d6a14f2ae9d22ee42c6d26a91d73f0b"),
    ("statement 2 remove", "0226ca93ac1705187071d67b83c7ff0efe8108e8ec4530575d7726879333dbdabe7c0381829ad70600c99b94f82405dea25a37d8fa12d6700efa8845caaa10e589915368d6bf52ba498d036d2824b9aebeb13c55a8ae81ffef4cfb3eb71c63dc1e893b02457366410e"),
    ("statement 3 invite", "039e01019637b249c05e7c8e0191e443ba0d55bf87f417dd29ae535f51072e62af8ec13206060606060606060606060606060606040180f7bed70680829ad706008a875fff1eb38451577acd5afee405456568dd7c89e090863a0557bc7af49f17c492db27f15677af52794012d53ee66cf9a5afe3f550ebb02e0164e0fc886360467a3c3bebf1a2524340d1db7c89e7a50ac87d33490e52ead9252f63b5e4480c006c7ddcd7be02e2c50cc57f50fc671528fcddc08dc0dee1a6b5ed5766fce80ae8e87ffc63b70db958ad58b8d07a222aa87c1c458dc12e33578c66da47c41df502"),
    ("statement 4 revoke", "04150606060606060606060606060606060682829ad706018139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394e9c48e8815846956795e5944cb6a1f46d79fe309d75c82b9145d887f8f32ff0b0fa88ea3d2cf1c59f912621bf5c31adf6a18fce95354d9f1b26f237fbb1b2e0d"),
    ("statement 5 share until", "050b809cb8d8060480829ad706008dca1af0b9d0ccdaef792d18a367ccbcd2c4cb5423a3f3f6534f9c6089cbf842b39342e798c8597b5856331d2c9a8bb6b17e3fd18fa24e60f39c92968590be0c"),
    ("statement 12 read only", "0c07010583829ad706003c218bf6675e1958b0e28c2a5bb446c9e6f1c088293fd84d61d23f342afc78c75e1c4e4b126b8ddce3297010aa87436b9afab160a8abe96a723168eeb63d9f0e"),
    ("statement 6 profile", "061c114b696d2773204d6163426f6f6b20416972036b696d0180829ad706018139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394a40f439f872bb7b309aca4cad34859efd04de6e6b1e45ee38a9c831fe85f5683c746d56591982091ef0906e3d8281b099f4b5e6e86f45389928a7879c1363b09"),
    ("link", "seedwell://sync/AGLDPMSJYBPHZDQBSHSEHOQNKW7YP5AX3UU24U27KEDS4YVPR3ATECAIBAEAQCAIBAEAQCAIBAEAQCADAGAPPPWXA2AIFGWXAYAK33EGQCPYBFA6WPIV5ZLSW3Y4TD2JR3EYE6KVJ43RA4RIYUDNTRWTXJRF53PLOCP3DR7ZTMH2HGHAOQPBW6DD6BLKYW5ERWKUSFZUAYEAQCAIBAEAQCAIBAEAQCAIBAEAQCAIBAEAQCAIBAEAQCAIBAEAQA7S?name=Family%20Photos"),
    ("proof 5 redeem", "019637b249c05e7c8e0191e443ba0d55bf87f417dd29ae535f51072e62af8ec13208080808080808080808080808080808030180f7bed70680829ad706001398f62c6d1a457c51ba6a4b5f3dbd2f69fca93216218dc8997e416bd17d93caadec86809f80941eb3d15ee572b6f1c98f498ec98279554f37107228c506d9c6d3ba625eedeb709fb1c7f99b0fa398e0741e1b7863f056ac5ba48d9549173406b4125bfe4ef842f5d4357d82bafc144a2e88a8dda4c437dd35886b034d025778159f67f11e7416e7c51c4edb90a87d6ba66f6ee7e802b07a152accae6b14380b"),
    // Channels (feature bit 0).
    ("message 17 chat join", "00000174110001ef029e64389090ed3bd0aecea44c8015b863a7eea036114e2aa1d76daa5ed1f14c5602046b0128ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d1010180829ad70600006e0fac6bc3157adbfa575e36b997a504aca780fd63baa2cfd3e3dfe8226c53a0c4dfb9e8356fa1463e3b6f3cefb254cfb512aefbdb4c250a5e9f72e6d73c4d0905de01019637b249c05e7c8e0191e443ba0d55bf87f417dd29ae535f51072e62af8ec13208080808080808080808080808080808030180f7bed70680829ad706001398f62c6d1a457c51ba6a4b5f3dbd2f69fca93216218dc8997e416bd17d93caadec86809f80941eb3d15ee572b6f1c98f498ec98279554f37107228c506d9c6d3ba625eedeb709fb1c7f99b0fa398e0741e1b7863f056ac5ba48d9549173406b4125bfe4ef842f5d4357d82bafc144a2e88a8dda4c437dd35886b034d025778159f67f11e7416e7c51c4edb90a87d6ba66f6ee7e802b07a152accae6b14380b"),
    ("message 18 chat have", "0000007312009e64389090ed3bd0aecea44c8015b863a7eea036114e2aa1d76daa5ed1f14c56809886fa98340225ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d1020103070123ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c010501"),
    ("message 19 chat messages", "0000032213009e64389090ed3bd0aecea44c8015b863a7eea036114e2aa1d76daa5ed1f14c56058b014a11111111111111111111111111111111ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d10185d09fa39934000000010e4d6964646167206b6c2e2031383fedba3f0c694cd649b510f16a07cfccda7fac2ca260f6c25e566e026b20c487e6c32c0f0473350806f96dc6574c296433eafaa70454272c219eb1e5e062737202b9017812121212121212121212121212121212ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c0484d79fa399340111111111111111111111111111111111000b636c617564652d636f646502217b22616e73776572223a22796573222c22636f6e666964656e6365223a302e397d2fb3819dd7205c335f24b5f925064d97f4c3f81dca1241b417f75dcfcba7764ff31a07a30db2fe96543ea608bf7c82c188d6aee022335570793a96a4f0b7480d8f014e13131313131313131313131313131313ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d102b0d99fa399340112121212121212121212121212121212000009021201e44a90951db802165f476de9cd2c2cf20b603d1e03462b790d653ce61ce9f0aa0955c0506dedbb32e1c4663c415881e89bde6022f9190c77ebe348d4aa4d800184014314141414141414141414141414141414ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d103dcdb9fa3993400000003074cc3b872646167be7a1e57f0c6f0ece1367904783f29f3869907a375f66490977974da39a82f9408bccb3be92f5b914a7c630e69822411bd51a684a0fa14ade932d1de3f3db90c9e015d15151515151515151515151515151515ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c0588de9fa39934000114141414141414141414141414141414000111426f726420666f722034206b6c2e20313831d3eca909e8cb31a70b8ce00b1e54c76945393e81a495a3773b07adfb3c95b941fa389fa2fbcb69a13d61a8e63d1e7bf9b445cc4c1b19400f90dbac5d78310a"),
    ("message 20 direct keys", "000001131400028601ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d1d584d8f13a009997bc3a40d9ceb3ff937883ea52b9f3df921545eb1f4fd7c74583d09fa39934ddaa4b273fd0f10fb2854e587bb52ab7f6345b25c6d006f35c53b6a9d531f52ae51063d89cc58d9622ce55dd8f5917ce83bd4ea91b428c35f8b4bde34d689a0f8601ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c27917c7be2f2e90a3c73ee90dfb8079b6e7505021ac5eb9b0cc4071b8669361587d09fa39934832fd198b3bdc0c6bf76a736d8302ff4615d291afb3de0433c20e488397a825e52b3787e771f68d0d57951ac5ea1d21d46b9a95a855fbdba5a33400a7b8e9106"),
    ("message 21 direct have", "0000002715000123ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d1010102"),
    ("message 22 direct messages", "000001d5160002da01980131313131313131313131313131313131ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d1ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c018ad09fa399347a1a4e709bf085ac494aba0469b9b1eda0ab1f78b16aabb79ffeda90623e852220d7c381f7888d09181b9a45b8b88bea9031c1ffba7d0ebc08d2f80a2afbef403961eb711b2a293e7b95baffa6d083620c9a5f439c48edaa248f25a74b66efcb7ffabdb236d49f34f3509f6dffbd9415ae4450171eca405ae599d6eff4caf5ad0cf401b20132323232323232323232323232323232ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22ced4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d10194d09fa39934132c442be010fbd57e72603328aa76e71fccc1503aae219327d14d9c9993f4723ad01b8d60854b1bef3dd8b14d4977d0a7fc20ab56685ff96d74aadbffbfef77d51a5dae49064736efb21f061c44861e31c452e8f2dc70a370e671ef2812d1b179bab2849c306cc293d92cbd6d7c2a239668bc9376af70f9eb5df90e751e5deff1696d0f1d62a706115c257161c346dc47832e252a5dac34d00901"),
    ("message 23 direct join", "00000007170001034b696d"),
    ("message 24 hold query", "000000611800099e64389090ed3bd0aecea44c8015b863a7eea036114e2aa1d76daa5ed1f14c56010e4e6f7465732f706c616e2e74787401112233445566778880829ad706d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1"),
    ("message 25 hold reply", "00000006190009020100"),
    ("message 26 rename request", "000000581a000a9e64389090ed3bd0aecea44c8015b863a7eea036114e2aa1d76daa5ed1f14c56054e6f7465730c5061706572732f4e6f746573d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2904e"),
    ("message 27 rename reply", "000000091b000a020462757379"),
    ("chat link", "seedwell://chat/AGLDPMSJYBPHZDQBSHSEHOQNKW7YP5AX3UU24U27KEDS4YVPR3ATECIJBEEQSCIJBEEQSCIJBEEQSCIDAGAPPPWXA2AIFGWXAYAETOGXKKOVBZZL32EIKJZMYZ7FRB34MUHHNKPNXPZD4LTP3Q3M7VNBL5ZVVH3A2OBPLDYOARUX4KIIQF75P7LKQK77YXO74N2OQSLPAYEQSCIJBEEQSCIJBEEQSCIJBEEQSCIJBEEQSCIJBEEQSCIJBEEQSJP3?name=Middag"),
    ("folder and channel link", "seedwell://sync/AGLDPMSJYBPHZDQBSHSEHOQNKW7YP5AX3UU24U27KEDS4YVPR3ATECAIBAEAQCAIBAEAQCAIBAEAQCADAGAPPPWXA2AIFGWXAYAK33EGQCPYBFA6WPIV5ZLSW3Y4TD2JR3EYE6KVJ43RA4RIYUDNTRWTXJRF53PLOCP3DR7ZTMH2HGHAOQPBW6DD6BLKYW5ERWKUSFZUAYEAQCAIBAEAQCAIBAEAQCAIBAEAQCAIBAEAQCAIBAEAQCAIBAEAQA7S?name=Family%20Photos&chat=AHJ2NEPDOIMGW22BOYRL7KSRFX3WCEVK4ZSNTOZJEBBZ6O7LY6PZKCQKBIFAUCQKBIFAUCQKBIFAUCQDAGAPPPWXA2AIFGWXAYAL7HHNX2BNDVW7V27HC3BOBZ5U43WQO3MDHBCH4U77UTZ5ZTQ56Y2GWPHDD3KYXGLK35XGLEGTPKRUXLZW3ZKCM3FCYYWXY7GFL37YAMFAUCQKBIFAUCQKBIFAUCQKBIFAUCQKBIFAUCQKBIFAUCQKBIFAVR6D&chat_name=Family%20Photos%20chat"),
    ("chat 1 text", "4a11111111111111111111111111111111ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d10185d09fa39934000000010e4d6964646167206b6c2e2031383fedba3f0c694cd649b510f16a07cfccda7fac2ca260f6c25e566e026b20c487e6c32c0f0473350806f96dc6574c296433eafaa70454272c219eb1e5e062737202"),
    ("chat 2 json from an agent", "7812121212121212121212121212121212ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c0484d79fa399340111111111111111111111111111111111000b636c617564652d636f646502217b22616e73776572223a22796573222c22636f6e666964656e6365223a302e397d2fb3819dd7205c335f24b5f925064d97f4c3f81dca1241b417f75dcfcba7764ff31a07a30db2fe96543ea608bf7c82c188d6aee022335570793a96a4f0b7480d"),
    ("chat 3 later kind", "4e13131313131313131313131313131313ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d102b0d99fa399340112121212121212121212121212121212000009021201e44a90951db802165f476de9cd2c2cf20b603d1e03462b790d653ce61ce9f0aa0955c0506dedbb32e1c4663c415881e89bde6022f9190c77ebe348d4aa4d8001"),
    ("chat 4 topic", "4314141414141414141414141414141414ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d103dcdb9fa3993400000003074cc3b872646167be7a1e57f0c6f0ece1367904783f29f3869907a375f66490977974da39a82f9408bccb3be92f5b914a7c630e69822411bd51a684a0fa14ade932d1de3f3db90c"),
    ("chat 5 in a topic", "5d15151515151515151515151515151515ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c0588de9fa39934000114141414141414141414141414141414000111426f726420666f722034206b6c2e20313831d3eca909e8cb31a70b8ce00b1e54c76945393e81a495a3773b07adfb3c95b941fa389fa2fbcb69a13d61a8e63d1e7bf9b445cc4c1b19400f90dbac5d78310a"),
    ("direct 1 text", "980131313131313131313131313131313131ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d1ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c018ad09fa399347a1a4e709bf085ac494aba0469b9b1eda0ab1f78b16aabb79ffeda90623e852220d7c381f7888d09181b9a45b8b88bea9031c1ffba7d0ebc08d2f80a2afbef403961eb711b2a293e7b95baffa6d083620c9a5f439c48edaa248f25a74b66efcb7ffabdb236d49f34f3509f6dffbd9415ae4450171eca405ae599d6eff4caf5ad0c"),
    ("direct 2 json from an agent", "b20132323232323232323232323232323232ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22ced4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d10194d09fa39934132c442be010fbd57e72603328aa76e71fccc1503aae219327d14d9c9993f4723ad01b8d60854b1bef3dd8b14d4977d0a7fc20ab56685ff96d74aadbffbfef77d51a5dae49064736efb21f061c44861e31c452e8f2dc70a370e671ef2812d1b179bab2849c306cc293d92cbd6d7c2a239668bc9376af70f9eb5df90e751e5deff1696d0f1d62a706115c257161c346dc47832e252a5dac34d00901"),
    ("direct key", "ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d1d584d8f13a009997bc3a40d9ceb3ff937883ea52b9f3df921545eb1f4fd7c74583d09fa39934ddaa4b273fd0f10fb2854e587bb52ab7f6345b25c6d006f35c53b6a9d531f52ae51063d89cc58d9622ce55dd8f5917ce83bd4ea91b428c35f8b4bde34d689a0f"),
    // 0.1.12: what a channel is (an agent channel's mark).
    ("statement 7 channel", "07060180829ad70600d379078c8c77bfff6e35d134bb17c1669619b660cb7b7185b6787d50bfd4a237809d1b68789016dac2b85cf4fe9f4285ea9b76b8406b095a2570631d468e5e0f"),
    // 0.1.13: Agents: Yes/No, and a channel's link that says Yes.
    ("statement 8 agents", "0807010180829ad7060099d639eb924c52681174bffe5ac18ac6d4d482594f8c9ea0df349577ed5a1d04e656e29c82b2506f7a2cdd810d3b10134d8f7074c912b0c0429f7c1ce8bd0e0f"),
    ("statement 8 agents by an admin", "0807000285829ad706018139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394fe8b1cdd576ade5fbae9c0229f951cfa16e39d906280a50fabc6c4158848b05a60823c09bccb869897c56700428c07fa4a2ee71fb6378ffdc98ae452a0746701"),
    ("chat link for agents", "seedwell://chat/AGLDPMSJYBPHZDQBSHSEHOQNKW7YP5AX3UU24U27KEDS4YVPR3ATECYLBMFQWCYLBMFQWCYLBMFQWCYDAGAPPPWXA2AIFGWXAYAKW3BPP6PTIIM57OU724KRQVOJPQXXCVSZJG6KTAE566B3MX6INNMZMM2Y2BSQP7ETEYASKPDP3FUKBXGXUL4Z277N43BLGSUMC76WAUFQWCYLBMFQWCYLBMFQWCYLBMFQWCYLBMFQWCYLBMFQWCYLBMFQXI4X?name=Bridge&agents=yes"),
    // 0.1.13: links that say, sealed, where their maker can be reached (`a=`, which older versions ignore).
    ("link with addresses", "seedwell://sync/AGLDPMSJYBPHZDQBSHSEHOQNKW7YP5AX3UU24U27KEDS4YVPR3ATECAIBAEAQCAIBAEAQCAIBAEAQCADAGAPPPWXA2AIFGWXAYAK33EGQCPYBFA6WPIV5ZLSW3Y4TD2JR3EYE6KVJ43RA4RIYUDNTRWTXJRF53PLOCP3DR7ZTMH2HGHAOQPBW6DD6BLKYW5ERWKUSFZUAYEAQCAIBAEAQCAIBAEAQCAIBAEAQCAIBAEAQCAIBAEAQCAIBAEAQA7S?name=Family%20Photos&a=AHNQMMVEW4G6RVSKTHA3IZPVQNYL5JXJYMQ2AAU6AHIMOHVVAV3EXTI4LAJ2ANCU2LZDVRWUEISK3O2ZN6BZTDJLPB4VVNDHMZHKHZHYRAKVX5BVVNMF3TJ5FQIEEAJ36RRW7OSRPAXRAMNHBWE36ME77NLMKOCR3RTJ4J3MFIXZKWCTVSEQ5JC4"),
    ("chat link with addresses", "seedwell://chat/AGLDPMSJYBPHZDQBSHSEHOQNKW7YP5AX3UU24U27KEDS4YVPR3ATECYLBMFQWCYLBMFQWCYLBMFQWCYDAGAPPPWXA2AIFGWXAYAKW3BPP6PTIIM57OU724KRQVOJPQXXCVSZJG6KTAE566B3MX6INNMZMM2Y2BSQP7ETEYASKPDP3FUKBXGXUL4Z277N43BLGSUMC76WAUFQWCYLBMFQWCYLBMFQWCYLBMFQWCYLBMFQWCYLBMFQWCYLBMFQXI4X?name=Bridge&agents=yes&a=AGGK6ZZ7I3X7BBTBA7EBLAINEACU4MO2OH6UGOLGTEJVFCY5B6U4ZVGEATVGMBLOXOFUSVQZ3AJCGCFL6LPRDRT75B2K7SM56BYUBB44PQEFPVNRQQLE4LERIXSRJR75LXI6AF345RTKSRW66CGNQD4SCRP4MZC7QXFTCUXBK67ERQYZ45M7QXSV"),
    ("folder and channel link with addresses", "seedwell://sync/AGLDPMSJYBPHZDQBSHSEHOQNKW7YP5AX3UU24U27KEDS4YVPR3ATECAIBAEAQCAIBAEAQCAIBAEAQCADAGAPPPWXA2AIFGWXAYAK33EGQCPYBFA6WPIV5ZLSW3Y4TD2JR3EYE6KVJ43RA4RIYUDNTRWTXJRF53PLOCP3DR7ZTMH2HGHAOQPBW6DD6BLKYW5ERWKUSFZUAYEAQCAIBAEAQCAIBAEAQCAIBAEAQCAIBAEAQCAIBAEAQCAIBAEAQA7S?name=Family%20Photos&chat=AHJ2NEPDOIMGW22BOYRL7KSRFX3WCEVK4ZSNTOZJEBBZ6O7LY6PZKCQKBIFAUCQKBIFAUCQKBIFAUCQDAGAPPPWXA2AIFGWXAYAL7HHNX2BNDVW7V27HC3BOBZ5U43WQO3MDHBCH4U77UTZ5ZTQ56Y2GWPHDD3KYXGLK35XGLEGTPKRUXLZW3ZKCM3FCYYWXY7GFL37YAMFAUCQKBIFAUCQKBIFAUCQKBIFAUCQKBIFAUCQKBIFAUCQKBIFAVR6D&chat_name=Family%20Photos%20chat&a=AHNQMMVEW4G6RVSKTHA3IZPVQNYL5JXJYMQ2AAU6AHIMOHVVAV3EXTI4LAJ2ANCU2LZDVRWUEISK3O2ZN6BZTDJLPB4VVNDHMZHKHZHYRAKVX5BVVNMF3TJ5FQIEEAJ36RRW7OSRPAXRAMNHBWE36ME77NLMKOCR3RTJ4J3MFIXZKWCTVSEQ5JC4"),
    // 0.1.13: your own devices (a Follow statement, a devices group's join with a sibling proof, a pairing link).
    ("statement 9 follow", "093d013c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c145365656477656c6c20446576656c6f706d656e74010180829ad706018139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b3940094639d396f8697573b582b92270381a84ebfa71cbfefff32572076c72376d85d33e1f9e47996765113d2ebbec20949796881ce36b2202c7b66758c24e06c0e"),
    ("statement 10 moved", "0a253e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e89829ad706018139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394c881c4dd5f9fa1f83aab5c85a0da344567a98953a28e3d006b492145c79dd6bf1a0adaa3aa44915778d7e6ade8d4f64680384a66e0f90b0fc7e9cc38ef6ec807"),
    ("statement 11 rendezvous", "0b322b68747470733a2f2f7365656477656c6c2d72656e64657a766f75732e6b696d2e776f726b6572732e6465760180829ad706018139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394e622d2e58c744dad54bc23e563b7489b2c3e8985d491ae6bcddc37eb773d8482a306206f014198d77c586874e352bfedd78a1541f4924853bc4a8634ca23ff0e"),
    // 0.1.14
    ("statement 9 follow on demand", "0930013c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c0650686f746f73010280829ad70601018139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b39492fc30411ad66b5aa16d023a999d9dde15ceeaecf2c9fa05a92409a8a7346cd8c52fdc0c033f134bdeb2aac1b4792a74e24d25f11643b6eb9d9a8464627e9a06"),
    ("statement 9 follow removed", "0930013c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c0650686f746f73000381829ad70602018139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394ec6bcefebffb8a48969ef37a8ce7360d6159e9f5c9705111cfca79637ffe27b2e9885d0209b5871f537738c62d98c3a22725c321725e8db75fa56495a5a52b06"),
    ("message 28 devices join","000001741c0001ef029e64389090ed3bd0aecea44c8015b863a7eea036114e2aa1d76daa5ed1f14c5602046b0128ed4928c628d1c2c6eae90338905995612959273a5c63f93636c14614ac8737d1010180829ad70600006e0fac6bc3157adbfa575e36b997a504aca780fd63baa2cfd3e3dfe8226c53a0c4dfb9e8356fa1463e3b6f3cefb254cfb512aefbdb4c250a5e9f72e6d73c4d0905de01019637b249c05e7c8e0191e443ba0d55bf87f417dd29ae535f51072e62af8ec13208080808080808080808080808080808030180f7bed70680829ad706001398f62c6d1a457c51ba6a4b5f3dbd2f69fca93216218dc8997e416bd17d93caadec86809f80941eb3d15ee572b6f1c98f498ec98279554f37107228c506d9c6d3ba625eedeb709fb1c7f99b0fa398e0741e1b7863f056ac5ba48d9549173406b4125bfe4ef842f5d4357d82bafc144a2e88a8dda4c437dd35886b034d025778159f67f11e7416e7c51c4edb90a87d6ba66f6ee7e802b07a152accae6b14380b"),
    ("message 2 join with a sibling proof", "0000004a020001469e64389090ed3bd0aecea44c8015b863a7eea036114e2aa1d76daa5ed1f14c560106203d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d050000"),
    ("message 35 remove request", "000000a823009e64389090ed3bd0aecea44c8015b863a7eea036114e2aa1d76daa5ed1f14c566e7a1cdd29b0b78fd13af4c5598feff4ef2a97166e3ca6f2e4fbfccd80505bf10387829ad7068139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b39405034eec38fd08e1e26bf2a5cce78ece90dacab83f3042abb3f72f2a07c49a2d13554273a26513796c1e3c7b507192753a15ea735c7fde0c0a753deb525ba502"),
    ("message 36 remove reply", "0000008424009e64389090ed3bd0aecea44c8015b863a7eea036114e2aa1d76daa5ed1f14c566e7a1cdd29b0b78fd13af4c5598feff4ef2a97166e3ca6f2e4fbfccd80505bf101406f6e6c7920616e2061646d696e206f662074686520666f6c6465722063616e2061736b20697473206f776e657220746f2072656d6f7665206120646576696365"),
    ("message 36 remove reply done", "0000004324009e64389090ed3bd0aecea44c8015b863a7eea036114e2aa1d76daa5ed1f14c566e7a1cdd29b0b78fd13af4c5598feff4ef2a97166e3ca6f2e4fbfccd80505bf100"),
    ("devices link", "seedwell://devices/AGLDPMSJYBPHZDQBSHSEHOQNKW7YP5AX3UU24U27KEDS4YVPR3ATEDAMBQGAYDAMBQGAYDAMBQGAYDADAGAPPPWXA2AIFGWXAYAW46Q43UU3BN4P2E5PJRKZR7X7J3ZKS4LG4PFG6LSPX7GNQBIFX4LAKC6RDCDFYUJDWIGLQERDHDKQ2UBILDPPXLH26BKLIJU44XOU7UEG6N46OSKWTVYFWTULSCV75MYPV65I2KDYKQSRWIZYSZNNLWBQ6DAMBQGAYDAMBQGAYDAMBQGAYDAMBQGAYDAMBQGAYDAMBQGAYDAMYGRA?name=Kristian%27s%20Mac%20mini&a=AH5VI2P6YFI5TR4MFIAMR5G5MXQ6V5KKVYTZSIFJCKRH3XTVOBMRMOWS4ODSCYR4SHJFSUVSKLYFDIYDE4HLH7AELDE7QUZTCASBRWA72PGVLOJGZ7MUURQS4I7WBSLZYZ7OBCVVRB6L5KVM7APO7BVT4GEIDQTWCH4EFRS4BV2P5JD6JGZ6FXCB"),
];
