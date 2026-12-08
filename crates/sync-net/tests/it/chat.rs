//! Channels between services on loopback (SPEC §7G.7): chat both ways, catching up from another member, who may
//! post, removed members, devices without channels, the wake-up command, and topics.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use seedwell_sync_net::chat::{MessageInfo, MessageKind};
use seedwell_sync_net::secrets::FileSecrets;
use seedwell_sync_net::{Options, SyncHandle};
use seedwell_sync_proto::chat::Draft;
use seedwell_sync_proto::ids::FolderId;
use seedwell_sync_proto::members::Role;

use crate::utp::{Device, addr, device_with, read, until};

async fn device(name: &str) -> Device {
    device_with(name, |_| {}).await
}

/// A service on a state folder that outlives it.
pub(crate) async fn start_at(state: &Path, name: &str, tune: impl FnOnce(&mut Options)) -> SyncHandle {
    let secrets = Arc::new(FileSecrets::new(state.join("secrets")));
    let mut opts = Options::new(state.to_path_buf(), "Seedwell test".into(), secrets);
    opts.default_device_name = name.into();
    opts.bind = IpAddr::V4(Ipv4Addr::LOCALHOST);
    opts.lan_discovery = false;
    tune(&mut opts);
    SyncHandle::start(opts).await.unwrap()
}

pub(crate) fn at(h: &SyncHandle) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), h.port())
}

fn texts(h: &SyncHandle, id: &FolderId) -> Vec<String> {
    h.chat_read(id, None, None, None).unwrap_or_default().into_iter().map(|m| m.body).collect()
}

pub(crate) fn role(h: &SyncHandle, id: &FolderId) -> Option<Role> {
    h.channel_status(id).and_then(|c| c.role)
}

/// `who` joins `owner`'s channel `id` at `role`, reaching it at `via`.
pub(crate) async fn join(who: &SyncHandle, owner: &SyncHandle, id: &FolderId, role_: Role, via: SocketAddr) {
    let link = owner.create_invite(id, role_, 1, 7).unwrap().link;
    assert!(link.starts_with("seedwell://chat/"), "{link}");
    let c = who.chat_join(&link).await.unwrap();
    assert!(c.joining && c.role.is_none());
    who.add_address(id, via).unwrap();
    until(30, "admitted", || role(who, id) == Some(role_)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_devices_chat_both_ways_and_a_read_only_member_reads() {
    let (a, b, c) = (device("Anna").await, device("Bo").await, device("Cy").await);
    let ch = a.h.chat_new("Plans", false).await.unwrap();
    let id: FolderId = ch.id.parse().unwrap();
    assert_eq!((ch.role, ch.members, ch.agents), (Some(Role::Owner), 1, false));
    join(&b.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    assert_eq!(b.h.channel_status(&id).unwrap().name, "Plans", "the link's name");

    let hello = a.h.chat_send(&id, None, MessageKind::Text, "hello Bo", None, None).await.unwrap();
    assert_eq!((hello.me, hello.trust.as_str(), hello.agent.as_deref()), (true, "this-device", None));
    until(20, "B has it", || texts(&b.h, &id) == ["hello Bo"]).await;
    let got: MessageInfo = b.h.chat_read(&id, None, None, None).unwrap().remove(0);
    assert_eq!((got.me, got.trust.as_str(), got.author_name.as_str(), got.id.as_str()), (false, "untrusted-peer", "Anna", hello.id.as_str()));
    assert_eq!(got.author_user, "", "no user name given");
    // The user names herself in Settings: every message of hers shows it, the earlier ones too.
    let mut s = a.h.settings();
    s.user_name = "Anna K".into();
    a.h.set_settings(s).unwrap();
    until(20, "B shows the user's name", || b.h.chat_read(&id, None, None, None).is_ok_and(|m| m[0].author_user == "Anna K")).await;
    assert_eq!(a.h.chat_read(&id, None, None, None).unwrap()[0].author_user, "Anna K");
    assert_eq!(b.h.channel_status(&id).unwrap().unread, 1);
    b.h.chat_mark_read(&id, None).unwrap();
    assert_eq!(b.h.channel_status(&id).unwrap().unread, 0);

    // An agent's reply: the label comes from the caller (the service's control socket), signed with it.
    let answer = b.h.chat_send(&id, None, MessageKind::Json, r#"{"ok":true}"#, Some(&hello.id), Some("claude")).await.unwrap();
    until(20, "A has the answer", || texts(&a.h, &id).len() == 2).await;
    let back = a.h.chat_read(&id, None, Some(&hello.id), None).unwrap().remove(0);
    assert_eq!((back.kind.as_str(), back.agent.as_deref(), back.reply_to.as_deref(), back.id.clone()), ("json", Some("claude"), Some(hello.id.as_str()), answer.id));
    assert!(b.h.chat_send(&id, None, MessageKind::Json, "not json", None, None).await.is_err());
    assert_eq!(a.h.chat_messages(&id, None, Some(&back.id), 10).unwrap().len(), 1, "a page before the answer");

    // Read only: reads, cannot post.
    join(&c.h, &a.h, &id, Role::ReadOnly, addr(&a)).await;
    until(20, "C caught up", || texts(&c.h, &id).len() == 2).await;
    let e = c.h.chat_send(&id, None, MessageKind::Text, "me too", None, None).await.unwrap_err().to_string();
    assert!(e.contains("Read only"), "{e}");
    // A message signed by it anyway is not taken.
    let forged = c.h.test_sign(&id, 1, "me too");
    a.h.test_receive(&id, c.h.device_id(), &[forged]).await.unwrap();
    assert_eq!(texts(&a.h, &id).len(), 2);
    let members = a.h.members(&id).unwrap();
    assert_eq!(members.len(), 3);
    for d in [&a, &b, &c] {
        d.h.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_device_that_was_away_catches_up_from_another_member() {
    let (a, b, c) = (device("Anna").await, device("Bo").await, device("Cy").await);
    let id: FolderId = a.h.chat_new("Team", false).await.unwrap().id.parse().unwrap();
    join(&b.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    join(&c.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    // B is away from A: it only reaches C, later.
    b.h.test_refuse_direct(a.h.device_id());
    for n in 1..=3 {
        a.h.chat_send(&id, None, MessageKind::Text, &format!("news {n}"), None, None).await.unwrap();
    }
    until(20, "C has them", || texts(&c.h, &id).len() == 3).await;
    a.h.shutdown().await;
    b.h.add_address(&id, addr(&c)).unwrap();
    until(30, "B caught up from C", || texts(&b.h, &id) == ["news 1", "news 2", "news 3"]).await;
    assert_eq!(b.h.chat_read(&id, None, None, Some(2)).unwrap().len(), 2, "the last two");
    // And what B posts now reaches C, with the owner away.
    b.h.chat_send(&id, None, MessageKind::Text, "back", None, None).await.unwrap();
    until(20, "C has B's message", || texts(&c.h, &id).last().is_some_and(|t| t == "back")).await;
    for d in [&b, &c] {
        d.h.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removed_members_later_messages_are_ignored_and_its_earlier_ones_stay() {
    let (a, b) = (device("Anna").await, device("Bo").await);
    let id: FolderId = a.h.chat_new("Team", false).await.unwrap().id.parse().unwrap();
    join(&b.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    b.h.chat_send(&id, None, MessageKind::Text, "while a member", None, None).await.unwrap();
    until(20, "A has it", || texts(&a.h, &id).len() == 1).await;
    a.h.remove_device(&id, &b.h.device_id()).unwrap();
    until(20, "B knows", || role(&b.h, &id).is_none()).await;
    let st = b.h.channel_status(&id).unwrap();
    assert!(st.error.as_deref().is_some_and(|e| e.contains("removed")), "{st:?}");
    assert!(b.h.chat_send(&id, None, MessageKind::Text, "after", None, None).await.is_err());
    // Signed anyway and passed on by someone: not taken.
    let late = b.h.test_sign(&id, 9, "after");
    a.h.test_receive(&id, b.h.device_id(), &[late]).await.unwrap();
    assert_eq!(texts(&a.h, &id), ["while a member"]);
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_device_without_channels_gets_no_messages_but_still_syncs_folders() {
    let dirs: Vec<tempfile::TempDir> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let a = start_at(dirs[0].path(), "Anna", |_| {}).await;
    let b = start_at(dirs[1].path(), "Bo", |_| {}).await;
    let docs = dirs[2].path().join("A");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("seed.txt"), b"x").unwrap();
    let folder: FolderId = a.add_folder(docs.clone()).await.unwrap().id.parse().unwrap();
    b.join_folder(&a.create_invite(&folder, Role::ReadWrite, 1, 7).unwrap().link, dirs[2].path().join("B")).await.unwrap();
    b.add_address(&folder, at(&a)).unwrap();
    let id: FolderId = a.chat_new("Team", false).await.unwrap().id.parse().unwrap();
    b.chat_join(&a.create_invite(&id, Role::ReadWrite, 1, 7).unwrap().link).await.unwrap();
    until(30, "B is in both", || role(&b, &id).is_some() && read(&dirs[2].path().join("B/seed.txt")).is_some()).await;

    // B comes back as a Seedwell without the chat feature (0.1.6).
    b.shutdown().await;
    let b = start_at(dirs[1].path(), "Bo", |o| o.features = 0).await;
    assert_eq!((b.snapshot().folders.len(), b.chat_channels().len()), (1, 1), "everything opens again at once");
    b.add_address(&folder, at(&a)).unwrap();
    a.chat_send(&id, None, MessageKind::Text, "anyone?", None, None).await.unwrap();
    std::fs::write(docs.join("after.txt"), b"y").unwrap();
    until(60, "the folder still syncs", || read(&dirs[2].path().join("B/after.txt")).is_some()).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(texts(&b, &id).is_empty(), "no channel messages over a session without the feature");
    assert_eq!(a.channel_status(&id).unwrap().online, 1, "B is not online in the channel");
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_wake_up_command_gets_each_message_from_others_on_stdin() {
    let (a, b) = (device("Anna").await, device("Bo").await);
    let id: FolderId = a.h.chat_new("Agents", false).await.unwrap().id.parse().unwrap();
    join(&b.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("woken");
    // (cmd.exe on Windows: findstr copies standard input; a command there gets no arguments either.)
    #[cfg(unix)]
    let cmd = format!("cat >> '{}'; echo \"args=$#\" >> '{}'", out.display(), out.display());
    #[cfg(windows)]
    let cmd = format!("findstr \"^\" >> \"{}\" & >> \"{}\" echo args=0", out.display(), out.display());
    b.h.chat_set_wake_command(&id, Some(&cmd)).unwrap();
    // Agents: No: nothing runs.
    a.h.chat_send(&id, None, MessageKind::Text, "first", None, None).await.unwrap();
    until(20, "B has it", || texts(&b.h, &id).len() == 1).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!out.exists(), "agents may not read it: no wake-up");
    a.h.chat_set_agents(&id, true).unwrap();
    until(20, "B knows the channel is open to agents", || b.h.channel_status(&id).is_some_and(|c| c.agents)).await;
    a.h.chat_send(&id, None, MessageKind::Text, "wake up", None, None).await.unwrap();
    until(20, "woken", || std::fs::read_to_string(&out).is_ok_and(|t| t.contains("args=0"))).await;
    let text = std::fs::read_to_string(&out).unwrap();
    let json: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!((json["body"].as_str(), json["trust"].as_str(), json["me"].as_bool()), (Some("wake up"), Some("untrusted-peer"), Some(false)), "{json}");
    // Its own messages do not wake it.
    b.h.chat_send(&id, None, MessageKind::Text, "mine", None, None).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(std::fs::read_to_string(&out).unwrap().lines().count(), 2);
    let st = b.h.channel_status(&id).unwrap();
    assert_eq!((st.agents, st.wake_command.as_deref()), (true, Some(cmd.as_str())));
    b.h.chat_leave(&id).unwrap();
    assert!(b.h.channel_status(&id).is_none() && b.h.chat_channels().is_empty());
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// The failure: a channel's Agents setting read the membership ("is it Yes already?", the next serial) on one look and
/// added its statement on another, with no lock across. The user's Yes, decided and not added yet when their No came,
/// let the No see "No already" and say nothing: the channel stayed open to agents after the later No. Forced here: the
/// Yes is held between its decision and its add while the No is made. Fails when the later choice does not count, or
/// two Agents statements share a serial.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn of_two_agents_changes_at_once_the_later_one_counts() {
    use seedwell_sync_proto::members::Body;
    let dir = tempfile::tempdir().unwrap();
    let a = start_at(dir.path(), "Anna", |_| {}).await;
    let id: FolderId = a.chat_new("Family", false).await.unwrap().id.parse().unwrap();
    let (decided_tx, decided_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    seedwell_sync_net::roles::test_while_deciding(
        &id,
        Some(Box::new(move || {
            decided_tx.send(()).unwrap();
            let _ = go_rx.recv_timeout(Duration::from_secs(10));
        })),
    );
    let yes = {
        let a = a.clone();
        std::thread::spawn(move || a.chat_set_agents(&id, true))
    };
    let decided = tokio::task::spawn_blocking(move || decided_rx.recv_timeout(Duration::from_secs(10))).await.unwrap();
    decided.expect("the Yes decided");
    let no = {
        let a = a.clone();
        std::thread::spawn(move || a.chat_set_agents(&id, false))
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    go_tx.send(()).unwrap();
    yes.join().unwrap().unwrap();
    no.join().unwrap().unwrap();
    seedwell_sync_net::roles::test_while_deciding(&id, None);

    assert!(!a.channel_status(&id).unwrap().agents, "the user's later No did not count");
    let serials: Vec<u64> = a
        .test_statements(&id)
        .iter()
        .filter_map(|st| match st.body {
            Body::Agents { serial, .. } => Some(serial),
            _ => None,
        })
        .collect();
    let unique: std::collections::BTreeSet<u64> = serials.iter().copied().collect();
    assert_eq!(unique.len(), serials.len(), "two Agents statements share a serial: {serials:?}");
    a.shutdown().await;
}

/// Agents: Yes/No (SPEC §7G.7): one setting for the whole channel, in its membership. A Yes channel joined by link is
/// open to agents on the joining device at once (the link says so while it waits; nothing to switch on there), and
/// its messages reach the wake-up command. An owner's No closes it on every member device, a Yes opens it again; an
/// admin may change it, a writer may not; it is kept over a restart, and a No channel's link says nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agents_yes_or_no_is_one_setting_for_every_member_device() {
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let a = start_at(dirs[0].path(), "Anna", |_| {}).await;
    let b = start_at(dirs[1].path(), "Bo", |_| {}).await;
    let ch = a.chat_new("Bridge", true).await.unwrap();
    assert_eq!((ch.role, ch.agents), (Some(Role::Owner), true));
    let id: FolderId = ch.id.parse().unwrap();
    let family = a.chat_new("Family", false).await.unwrap();
    assert!(!family.agents, "No: closed");

    // B joins by link: open to agents while it waits (the link says Yes), and once admitted (the membership does).
    let link = a.create_invite(&id, Role::ReadWrite, 1, 7).unwrap().link;
    assert!(link.contains("&agents=yes&a="), "Yes, then where Anna is: {link}");
    let c = b.chat_join(&link).await.unwrap();
    assert_eq!((c.joining, c.agents), (true, true));
    b.add_address(&id, at(&a)).unwrap();
    until(30, "admitted", || role(&b, &id) == Some(Role::ReadWrite)).await;
    assert!(b.channel_status(&id).unwrap().agents);

    // B's wake-up command runs with nothing switched on.
    let out = dirs[1].path().join("woken");
    #[cfg(unix)]
    let cmd = format!("cat >> '{}'", out.display());
    #[cfg(windows)]
    let cmd = format!("findstr \"^\" >> \"{}\"", out.display());
    b.chat_set_wake_command(&id, Some(&cmd)).unwrap();
    a.chat_send(&id, None, MessageKind::Text, "hello agents", None, Some("mac-agent")).await.unwrap();
    until(20, "woken", || std::fs::read_to_string(&out).is_ok_and(|t| t.contains("hello agents"))).await;

    // A writer cannot change it; the owner's No closes it on both devices.
    assert!(b.chat_set_agents(&id, false).unwrap_err().to_string().contains("owners and admins"));
    a.chat_set_agents(&id, false).unwrap();
    assert!(!a.channel_status(&id).unwrap().agents);
    until(20, "B knows it is closed", || b.channel_status(&id).is_some_and(|c| !c.agents)).await;
    a.chat_send(&id, None, MessageKind::Text, "not for agents", None, None).await.unwrap();
    until(20, "B has it", || texts(&b, &id).len() == 2).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!std::fs::read_to_string(&out).unwrap().contains("not for agents"), "closed: no wake-up");
    let closed_link = a.create_invite(&id, Role::ReadWrite, 1, 7).unwrap().link;
    assert!(!closed_link.contains("agents"), "{closed_link}");

    // Kept over a restart, on both devices.
    b.shutdown().await;
    a.shutdown().await;
    let (a, b) = (start_at(dirs[0].path(), "Anna", |_| {}).await, start_at(dirs[1].path(), "Bo", |_| {}).await);
    assert_eq!((a.channel_status(&id).map(|c| c.agents), b.channel_status(&id).map(|c| c.agents)), (Some(false), Some(false)));
    let family: FolderId = family.id.parse().unwrap();
    assert_eq!(a.channel_status(&family).map(|c| c.agents), Some(false));

    // B made an admin switches it back on: open on both devices again.
    b.add_address(&id, at(&a)).unwrap();
    a.set_role(&id, &b.device_id(), Role::Admin).unwrap();
    until(30, "B is an admin", || role(&b, &id) == Some(Role::Admin)).await;
    b.chat_set_agents(&id, true).unwrap();
    assert!(b.channel_status(&id).unwrap().agents);
    until(20, "A knows it is open", || a.channel_status(&id).is_some_and(|c| c.agents)).await;
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tag_seen_receipt_or_hook_notice_is_no_unread_message() {
    let (a, b) = (device("Anna").await, device("Bo").await);
    let id: FolderId = a.h.chat_new("Koding", false).await.unwrap().id.parse().unwrap();
    join(&b.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    let t = b.h.chat_new_topic(&id, "kglite", None).await.unwrap();
    for body in ["---\nmail: 1\ntype: seen\nre: 0392ba7c\n---\n", "---\nmail: 1\ntype: hook\nstate: on\n---\nhook on", "---\nmail: 1\ntype: tag\nre: 0392ba7c\ntags: backlog\n---\n", "---\nmail: 1\ntype: bug\n---\nreal work"] {
        b.h.chat_send(&id, Some(&t.id), MessageKind::Text, body, None, Some("kglite")).await.unwrap();
    }
    until(20, "A has all four", || a.h.chat_topics(&id).is_ok_and(|v| v.len() == 1 && v[0].messages == 4)).await;
    assert_eq!(a.h.chat_topics(&id).unwrap()[0].unread, 1, "only the bug is news");
    assert_eq!(a.h.channel_status(&id).unwrap().unread, 1);
    a.h.shutdown().await;
    b.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn topics_hold_their_own_messages_and_unread_counts() {
    let (a, b, c) = (device("Anna").await, device("Bo").await, device("Cy").await);
    let id: FolderId = a.h.chat_new("Family", false).await.unwrap().id.parse().unwrap();
    join(&b.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    let t = b.h.chat_new_topic(&id, "  Dinner on Saturday ", None).await.unwrap();
    assert_eq!((t.title.as_str(), t.messages, t.unread, t.author_name.as_str()), ("Dinner on Saturday", 0, 0, "Bo"));
    assert!(b.h.chat_new_topic(&id, "  ", None).await.is_err(), "a topic needs a title");
    b.h.chat_send(&id, Some(&t.id), MessageKind::Text, "18:00?", None, None).await.unwrap();
    b.h.chat_send(&id, Some("dinner on saturday"), MessageKind::Text, "I'll book", None, None).await.unwrap();
    b.h.chat_send(&id, None, MessageKind::Text, "unrelated", None, None).await.unwrap();
    until(20, "A has the topic and every message", || {
        a.h.chat_topics(&id).is_ok_and(|v| v.len() == 1 && v[0].messages == 2) && a.h.chat_messages(&id, None, None, 10).is_ok_and(|v| v.len() == 1)
    })
    .await;
    let at_a = a.h.chat_topics(&id).unwrap().remove(0);
    assert_eq!((at_a.id.as_str(), at_a.title.as_str(), at_a.unread, at_a.author_name.as_str()), (t.id.as_str(), "Dinner on Saturday", 2, "Bo"));
    let inside = a.h.chat_messages(&id, Some(&t.id[..6]), None, 10).unwrap();
    assert_eq!(inside.iter().map(|m| m.body.as_str()).collect::<Vec<_>>(), ["18:00?", "I'll book"]);
    assert!(inside.iter().all(|m| m.topic.as_deref() == Some(t.id.as_str()) && m.topic_title.as_deref() == Some("Dinner on Saturday")));
    assert_eq!(a.h.chat_messages(&id, None, None, 10).unwrap()[0].topic, None);
    assert_eq!(a.h.channel_status(&id).unwrap().unread, 3, "the channel's total: General's and the topic's");
    a.h.chat_mark_read(&id, Some(&t.id)).unwrap();
    assert_eq!(a.h.chat_topics(&id).unwrap()[0].unread, 0);
    assert_eq!(a.h.channel_status(&id).unwrap().unread, 1, "General's is left");
    a.h.chat_mark_read(&id, Some("general")).unwrap();
    assert_eq!(a.h.channel_status(&id).unwrap().unread, 0);
    // `chat_read`: every message (the new topic too), or one topic's.
    let all = a.h.chat_read(&id, None, None, None).unwrap();
    assert_eq!(all.iter().map(|m| m.kind.as_str()).collect::<Vec<_>>(), ["topic", "text", "text", "text"]);
    assert_eq!((all[0].id.as_str(), all[0].body.as_str()), (t.id.as_str(), "Dinner on Saturday"));
    assert_eq!(a.h.chat_read(&id, Some(None), None, None).unwrap().len(), 1);
    assert_eq!(a.h.chat_read(&id, Some(Some(&t.id)), None, None).unwrap().len(), 2);
    assert!(a.h.chat_messages(&id, Some("no such topic"), None, 10).is_err());
    assert!(a.h.chat_send(&id, Some("abcdef0123"), MessageKind::Text, "x", None, None).await.is_err());
    // Read only members read topics but cannot make one.
    join(&c.h, &a.h, &id, Role::ReadOnly, addr(&a)).await;
    until(20, "C has the topic", || c.h.chat_topics(&id).is_ok_and(|v| v.len() == 1 && v[0].messages == 2)).await;
    assert!(c.h.chat_new_topic(&id, "Mine", None).await.is_err());
    for d in [&a, &b, &c] {
        d.h.shutdown().await;
    }
}

/// The failure: a member's device gets a channel's messages from a member it does not know yet before the membership
/// that says that member may post, drops them, and asks for nothing more on that session (the "C has the topic"
/// timeout of `topics_hold_their_own_messages_and_unread_counts`). The answer to its ChatHave went from a task of its
/// own, and the link's Members from another that a busy runtime ran later. Here the link's task runs only after that
/// answer went out: the membership must still be first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_channel_link_sends_the_membership_before_any_message() {
    // Nothing came before the membership: a message that did would be dropped (and only got by asking again).
    assert_eq!(c_comes_back_after_bo_posted(|a| a.test_chat_link_late(true)).await, 0, "messages before the membership");
}

/// The failure: messages that come before the membership that admits their author are dropped and never asked for
/// again on that session: from Seedwell 0.1.24 and earlier, which answered a ChatHave before it sent the membership,
/// or passed on by a member whose session told of the admission later than another passed on the author's first
/// message. Once the membership comes, they must be asked for again. Here A plays 0.1.24's order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn messages_that_came_before_their_authors_admission_are_asked_for_again() {
    assert!(c_comes_back_after_bo_posted(|a| a.test_chat_old_order(true)).await > 0, "A's order put the message first");
}

/// C is a member of A's channel and away while Bo joins and posts; Bo is gone when C comes back, so only A can tell C
/// about Bo and give it Bo's message. `before` tunes A before C comes back. C must end up with Bo's message. Returns
/// how many messages C dropped because their author could not post there (not known as a member yet).
async fn c_comes_back_after_bo_posted(before: impl FnOnce(&SyncHandle)) -> u64 {
    let (a, b, c) = (device("Anna").await, device("Bo").await, device("Cy").await);
    let id: FolderId = a.h.chat_new("Family", false).await.unwrap().id.parse().unwrap();
    join(&c.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    let c = c.stop().await;
    join(&b.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    b.h.chat_send(&id, None, MessageKind::Text, "while you were away", None, None).await.unwrap();
    until(20, "A has it", || texts(&a.h, &id).len() == 1).await;
    b.h.shutdown().await;
    before(&a.h);
    let c = c.start("Cy").await;
    c.h.add_address(&id, addr(&a)).unwrap();
    until(20, "C knows Bo", || c.h.members(&id).is_ok_and(|m| m.len() == 3)).await;
    until(20, "C has Bo's message", || texts(&c.h, &id) == ["while you were away"]).await;
    let dropped = c.h.test_chat_dropped_cannot_post();
    a.h.shutdown().await;
    c.h.shutdown().await;
    dropped
}

/// The failure: a device that never kept a removed member's messages drops them as they come again (a member's
/// answer to its ChatHave holds every author's), notes them as from an author it does not know, and asks again on
/// every later change of the membership (an admission, a name signed again, the Agents setting), getting them all
/// again each time. A removed author's messages must cause no asking again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removed_members_messages_are_not_asked_for_again() {
    let (a, b, c) = (device("Anna").await, device("Bo").await, device("Cy").await);
    let id: FolderId = a.h.chat_new("Family", false).await.unwrap().id.parse().unwrap();
    join(&c.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    let c = c.stop().await;
    join(&b.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    b.h.chat_send(&id, None, MessageKind::Text, "while a member", None, None).await.unwrap();
    until(20, "A has it", || texts(&a.h, &id).len() == 1).await;
    a.h.remove_device(&id, &b.h.device_id()).unwrap();
    b.h.shutdown().await;
    let c = c.start("Cy").await;
    c.h.add_address(&id, addr(&a)).unwrap();
    until(20, "C dropped Bo's message", || c.h.test_chat_dropped_cannot_post() > 0).await;
    // Two later changes, applied in turn on C: once the second shows, the first was handled.
    for user in ["Anna K", "Anna L"] {
        let mut s = a.h.settings();
        s.user_name = user.into();
        a.h.set_settings(s).unwrap();
        until(20, "C has A's name", || c.h.members(&id).is_ok_and(|m| m.iter().any(|d| d.user == user))).await;
    }
    assert_eq!(c.h.test_chat_asked_again(), 0, "asked again for a removed member's messages");
    assert!(texts(&c.h, &id).is_empty());
    a.h.shutdown().await;
    c.h.shutdown().await;
}

/// A, Bo and C share channel "Family", and C is away. Returns them, the channel, and C's state.
async fn three_with_c_away() -> (Device, Device, crate::utp::Stopped, FolderId) {
    let (a, b, c) = (device("Anna").await, device("Bo").await, device("Cy").await);
    let id: FolderId = a.h.chat_new("Family", false).await.unwrap().id.parse().unwrap();
    join(&b.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    join(&c.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    // Prevent A from racing to dial C back (via Bo's PEX when C restarts), which can replace C's
    // incoming session on the tie-breaker and spuriously bump A's session counter.
    a.h.test_dials_left(Some(0));
    let c_id = c.h.device_id();
    let c = c.stop().await;
    until(20, "A sees C gone", || !a.h.test_chat_linked(&c_id, &id)).await;
    (a, b, c, id)
}

/// C comes back while A writes nothing to it (C's session's queue full from its start), and waits until A's session
/// with C has queued the channel's first membership (what follows is queued behind it).
async fn back_while_a_writes_nothing(a: &Device, c: crate::utp::Stopped, id: &FolderId) -> Device {
    a.h.test_hold_writes(true);
    let c = c.start("Cy").await;
    c.h.add_address(id, addr(a)).unwrap();
    until(20, "A's session with C has the channel's membership queued", || a.h.test_chat_linked(&c.h.device_id(), id)).await;
    c
}

/// Bo's messages `seqs` (of `body`) reach A, `per` at a time: a backlog to C while A writes nothing to it, more frames
/// than the session's control queue takes of the chat queue's at once.
async fn backlog(a: &Device, b: &Device, id: &FolderId, seqs: std::ops::RangeInclusive<u64>, per: usize, body: &str) {
    let msgs: Vec<Vec<u8>> = seqs.map(|seq| b.h.test_sign(id, seq, &format!("{body} {seq}"))).collect();
    for part in msgs.chunks(per) {
        a.h.test_receive(id, b.h.device_id(), part).await.unwrap();
    }
}

/// The failure: the messages waiting to be passed on to a slow peer held their channel (its store, every message in
/// memory) after it was left or deleted here, until the backlog drained. A channel left must go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_channel_left_is_not_kept_by_messages_waiting_for_a_slow_peer() {
    let (a, b, c, id) = three_with_c_away().await;
    let c = back_while_a_writes_nothing(&a, c, &id).await;
    backlog(&a, &b, &id, 1..=20, 1, "waiting").await;
    let kept = a.h.test_channel_kept(&id);
    assert!(kept());
    a.h.chat_leave(&id).unwrap();
    until(20, "the channel left is gone", || !kept()).await;
    a.h.test_hold_writes(false);
    for d in [&a, &b, &c] {
        d.h.shutdown().await;
    }
}

/// The failure: the messages waiting to be passed on to a slow peer had no bound. Past it the backlog is dropped, and
/// the peer must still get every message once it reads again (what came since the oldest one dropped goes again).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_relay_backlog_still_reaches_the_peer() {
    let (a, b, c, id) = three_with_c_away().await;
    a.h.test_relay_ids_max(100);
    let c = back_while_a_writes_nothing(&a, c, &id).await;
    let n = 300;
    backlog(&a, &b, &id, 1..=n, 25, "message").await;
    assert!(a.h.test_relay_dropped() >= 1, "the backlog was dropped");
    let sessions = a.h.test_sessions();
    a.h.test_hold_writes(false);
    until(30, "C has them all", || texts(&c.h, &id).len() == n as usize).await;
    assert_eq!(a.h.test_sessions(), sessions, "in the same session");
    for d in [&a, &b, &c] {
        d.h.shutdown().await;
    }
}

/// The order the messages came to `d` in channel `id`.
fn arrival(d: &Device, id: &FolderId) -> Vec<String> {
    d.h.chat_read_unread(id, None, "test", 10_000, true).unwrap().into_iter().map(|m| m.body).collect()
}

/// The failure: this device's own post waits behind the messages passed on to a slow peer (a backlog over the
/// internet), and reaches it minutes late. It must go ahead of that backlog.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_own_post_goes_ahead_of_a_relay_backlog() {
    let (a, b, c, id) = three_with_c_away().await;
    let c = back_while_a_writes_nothing(&a, c, &id).await;
    let n = 300;
    backlog(&a, &b, &id, 1..=n, 25, "passed on").await;
    a.h.chat_send(&id, None, MessageKind::Text, "mine", None, None).await.unwrap();
    a.h.chat_send(&id, None, MessageKind::Text, "mine too", None, None).await.unwrap();
    a.h.test_hold_writes(false);
    until(30, "C has them all", || texts(&c.h, &id).len() == n as usize + 2).await;
    let came = arrival(&c, &id);
    let (at, then) = (came.iter().position(|b| b == "mine").unwrap(), came.iter().position(|b| b == "mine too").unwrap());
    assert!(at < n as usize / 2 && at < then, "the own posts came {at}th and {then}th of {}", came.len());
    for d in [&a, &b, &c] {
        d.h.shutdown().await;
    }
}

/// C comes back while A writes nothing to it, its outgoing queue not filled: what is queued there waits, nothing
/// else; and waits until A's session with C has queued the channel's first membership.
async fn back_while_a_holds_its_writes(a: &Device, c: crate::utp::Stopped, id: &FolderId) -> Device {
    a.h.test_hold_writes_unfilled(true);
    let c = c.start("Cy").await;
    c.h.add_address(id, addr(a)).unwrap();
    until(20, "A's session with C has the channel's membership queued", || a.h.test_chat_linked(&c.h.device_id(), id)).await;
    c
}

/// The failure: the chat queue's task put every frame it had into the session's control queue (up to 256 frames of a
/// megabyte), and an own post, behind them there, waited for all of them on a slow link. At most a few of the queue's
/// frames may wait in the control queue (`shared::RELAY_FRAMES`, 4): the post comes behind those and the one the task
/// holds, whatever the machine's speed (A writes nothing until all is queued).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_own_post_waits_behind_a_few_frames_of_a_backlog() {
    let (a, b, c, id) = three_with_c_away().await;
    // Set before C reconnects (`test_write_pause` applies to sessions started after it): space frames past
    // Windows' 15.6 ms clock tick so `arrival` (sorted by received_ms, then random id) reflects true wire order.
    a.h.test_write_pause(Duration::from_millis(20));
    let c = back_while_a_holds_its_writes(&a, c, &id).await;
    // 40 frames of 10 messages wait to go to C, then A posts.
    let (n, per) = (400u64, 10usize);
    backlog(&a, &b, &id, 1..=n, per, "passed on").await;
    a.h.chat_send(&id, None, MessageKind::Text, "mine", None, None).await.unwrap();
    a.h.test_hold_writes(false);
    until(60, "C has them all", || texts(&c.h, &id).len() == n as usize + 1).await;
    let at = arrival(&c, &id).iter().position(|b| b == "mine").unwrap();
    assert!(at <= 5 * per, "the own post came {at}th");
    for d in [&a, &b, &c] {
        d.h.shutdown().await;
    }
}

/// The failure: a channel linked while a backlog of another channel waits to go to the peer queued its first
/// membership behind that backlog, and with it every own post in it: on a slow link the new channel stayed empty for
/// minutes. Its membership and own posts must go ahead of the other channel's backlog.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_channel_linked_meanwhile_goes_ahead_of_another_channels_backlog() {
    let (a, b, c, id) = three_with_c_away().await;
    // A slow link to C (every frame waits 50 ms), and nothing written until all is queued.
    a.h.test_write_pause(Duration::from_millis(50));
    let c = back_while_a_holds_its_writes(&a, c, &id).await;
    let n = 400;
    backlog(&a, &b, &id, 1..=n, 10, "passed on").await;
    // C joins a channel of A's while connected; A posts in it.
    let y: FolderId = a.h.chat_new("Other", false).await.unwrap().id.parse().unwrap();
    let link = a.h.create_invite(&y, Role::ReadWrite, 1, 7).unwrap().link;
    c.h.chat_join(&link).await.unwrap();
    until(20, "A's session with C has the new channel's membership queued", || a.h.test_chat_linked(&c.h.device_id(), &y)).await;
    a.h.chat_send(&y, None, MessageKind::Text, "in the new one", None, None).await.unwrap();
    a.h.test_hold_writes(false);
    until(30, "C has the post in the new channel", || texts(&c.h, &y) == ["in the new one"]).await;
    let behind = texts(&c.h, &id).len();
    assert!(behind < n as usize / 2, "{behind} of the backlog's {n} came first");
    until(60, "C has the backlog", || texts(&c.h, &id).len() == n as usize).await;
    for d in [&a, &b, &c] {
        d.h.shutdown().await;
    }
}

/// The failure: a member's post waits to be passed on to a slow peer while the member's removal goes at once: the
/// peer, told of the removal first, drops the post for good (a removed author is never asked for). The post must
/// reach the peer, also behind a backlog.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_post_passed_on_before_its_authors_removal_reaches_a_slow_peer() {
    let (a, b, c, id) = three_with_c_away().await;
    let c = back_while_a_writes_nothing(&a, c, &id).await;
    backlog(&a, &b, &id, 1..=100, 10, "earlier").await;
    // Bo's post reaches A, then A removes Bo, while A writes nothing to C.
    let post = b.h.test_sign(&id, 101, "before I was removed");
    a.h.test_receive(&id, b.h.device_id(), &[post]).await.unwrap();
    a.h.remove_device(&id, &b.h.device_id()).unwrap();
    until(20, "A removed Bo", || a.h.members(&id).is_ok_and(|m| m.len() == 2)).await;
    a.h.test_hold_writes(false);
    until(20, "C has the post", || texts(&c.h, &id).iter().any(|t| t == "before I was removed")).await;
    for d in [&a, &b, &c] {
        d.h.shutdown().await;
    }
}

/// The failure: a member made an owner gets the owner key at once while the membership that makes it an owner waits
/// behind a backlog: it is not an owner yet when the key comes, drops it, and never gets it again. The key must stay
/// behind its membership.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_owner_key_reaches_a_member_made_owner_behind_a_backlog() {
    let (a, b, c, id) = three_with_c_away().await;
    let c = back_while_a_writes_nothing(&a, c, &id).await;
    backlog(&a, &b, &id, 1..=100, 10, "earlier").await;
    a.h.set_role(&id, &c.h.device_id(), Role::Owner).unwrap();
    a.h.test_hold_writes(false);
    until(20, "C is an owner", || role(&c.h, &id) == Some(Role::Owner)).await;
    // Only an owner with the key changes roles.
    until(20, "C has the owner key", || c.h.set_role(&id, &b.h.device_id(), Role::ReadWrite).is_ok()).await;
    for d in [&a, &b, &c] {
        d.h.shutdown().await;
    }
}

/// The failure: the answer to a peer's ChatHave went outside the order of the session's chat frames, and a member's
/// removal queued after it overtook it: the peer, told of the removal first, dropped that member's messages in the
/// answer for good. The answer must keep its place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_to_a_chathave_is_not_overtaken_by_a_later_removal() {
    let (a, b, c, id) = three_with_c_away().await;
    // Bo posts while C is away: A's answer to C's ChatHave holds it.
    b.h.chat_send(&id, None, MessageKind::Text, "while you were away", None, None).await.unwrap();
    until(20, "A has it", || texts(&a.h, &id).len() == 1).await;
    let answers = a.h.test_chat_answers();
    let c = back_while_a_writes_nothing(&a, c, &id).await;
    until(20, "A answered C's ChatHave", || a.h.test_chat_answers() > answers).await;
    a.h.remove_device(&id, &b.h.device_id()).unwrap();
    until(20, "A removed Bo", || a.h.members(&id).is_ok_and(|m| m.len() == 2)).await;
    a.h.test_hold_writes(false);
    until(20, "C has Bo's post", || texts(&c.h, &id) == ["while you were away"]).await;
    for d in [&a, &b, &c] {
        d.h.shutdown().await;
    }
}

/// The failure: messages passed on to a slow peer (a link over the internet while this device catches up fast, a
/// large photo channel) went at once, counted against the cap that ends a session whose peer takes nothing, and a
/// healthy session ended over and over. More than that cap waiting for a peer must leave its session up, and the peer
/// must get them all once it reads again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn messages_passed_on_to_a_slow_peer_keep_its_session() {
    let (a, b, c, id) = three_with_c_away().await;
    let c = back_while_a_writes_nothing(&a, c, &id).await;
    let sessions = a.h.test_sessions();
    // Bo's messages reach A, about 18 MiB, more than the cap on what is sent at once.
    let n = 1100;
    backlog(&a, &b, &id, 1..=n, 50, &"x".repeat(16 * 1024 - 64)).await;
    a.h.test_hold_writes(false);
    until(60, "C has them all", || texts(&c.h, &id).len() == n as usize).await;
    assert_eq!(a.h.test_sessions(), sessions, "C's session stayed up");
    for d in [&a, &b, &c] {
        d.h.shutdown().await;
    }
}

/// The failure: a batch whose author is let write between its two looks took the author off the note, though an
/// earlier batch's message by it was dropped and noted too; the change that let it write, between its `add` and its
/// look at the sessions, then found no note, and the earlier message never came. One thread here, so that change
/// runs after the batch, as when it waits for its turn.
#[tokio::test]
async fn a_batch_whose_author_is_let_write_meanwhile_keeps_an_earlier_batchs_note() {
    let (a, b, c) = (device("Anna").await, device("Bo").await, device("Cy").await);
    let id: FolderId = a.h.chat_new("Family", false).await.unwrap().id.parse().unwrap();
    join(&b.h, &a.h, &id, Role::ReadOnly, addr(&a)).await;
    join(&c.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    let first = b.h.test_sign(&id, 1, "first");
    a.h.test_receive(&id, c.h.device_id(), &[first]).await.unwrap();
    // The second batch's author is let write between its two looks.
    let (h, bd) = (a.h.clone(), b.h.device_id());
    a.h.test_chat_before_recheck(Box::new(move || h.set_role(&id, &bd, Role::ReadWrite).unwrap()));
    let second = b.h.test_sign(&id, 2, "second");
    a.h.test_receive(&id, c.h.device_id(), &[second]).await.unwrap();
    assert_eq!(texts(&a.h, &id), ["second"]);
    until(20, "A asks C again for the first", || a.h.test_chat_asked_again() >= 1).await;
    for d in [&a, &b, &c] {
        d.h.shutdown().await;
    }
}

/// The failure: messages of a member at Read only (not noted, as its role is known) are never asked for again once
/// an owner lets it write: a device that dropped them while it could not post never gets them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn messages_of_a_member_let_write_are_asked_for_again() {
    let (a, b, c) = (device("Anna").await, device("Bo").await, device("Cy").await);
    let id: FolderId = a.h.chat_new("Family", false).await.unwrap().id.parse().unwrap();
    join(&b.h, &a.h, &id, Role::ReadOnly, addr(&a)).await;
    join(&c.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    // Signed by Bo while at Read only, passed on to A by C.
    let early = b.h.test_sign(&id, 1, "before I could post");
    a.h.test_receive(&id, c.h.device_id(), &[early]).await.unwrap();
    assert!(texts(&a.h, &id).is_empty());
    a.h.set_role(&id, &b.h.device_id(), Role::ReadWrite).unwrap();
    until(20, "A asks C again", || a.h.test_chat_asked_again() >= 1).await;
    for d in [&a, &b, &c] {
        d.h.shutdown().await;
    }
}

/// The failure: a removed member's messages are never asked for again, also once an owner lets it in again (a
/// channel's later grant overrides a removal): a device that dropped them while the member was out never gets them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_let_in_again_has_its_messages_asked_for_again() {
    let (a, b, c) = (device("Anna").await, device("Bo").await, device("Cy").await);
    let id: FolderId = a.h.chat_new("Family", false).await.unwrap().id.parse().unwrap();
    join(&c.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    let c = c.stop().await;
    join(&b.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    b.h.chat_send(&id, None, MessageKind::Text, "while a member", None, None).await.unwrap();
    until(20, "A has it", || texts(&a.h, &id).len() == 1).await;
    a.h.remove_device(&id, &b.h.device_id()).unwrap();
    until(20, "B knows", || role(&b.h, &id).is_none()).await;
    let b = b.stop().await;
    let c = c.start("Cy").await;
    c.h.add_address(&id, addr(&a)).unwrap();
    until(20, "C dropped Bo's message", || c.h.test_chat_dropped_cannot_post() > 0).await;
    // Bo leaves and joins again with a new link: the owner's new grant lets it in again.
    let b = b.start("Bo").await;
    b.h.chat_leave(&id).unwrap();
    join(&b.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    b.h.shutdown().await;
    until(20, "C has Bo's message", || texts(&c.h, &id) == ["while a member"]).await;
    a.h.shutdown().await;
    c.h.shutdown().await;
}

/// The failure: the one loop that handles every session's news (a new session told where we are, relay and
/// rendezvous messages, addresses) waits for room in one session's outgoing queue, and a peer that reads nothing
/// holds up that news for every other session. With B's queue full and B taking nothing, a new session with C must
/// still be handled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_news_of_a_session_is_handled_while_another_takes_nothing() {
    let (a, b, c) = (device("Anna").await, device("Bo").await, device("Cy").await);
    let id: FolderId = a.h.chat_new("Family", false).await.unwrap().id.parse().unwrap();
    join(&b.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    join(&c.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    let (bd, cd) = (b.h.device_id(), c.h.device_id());
    let (b, c) = (b.stop().await, c.stop().await);
    // Nothing is counted until a test starts it (the count would keep every device ever met).
    let told = (a.h.test_hub_told(&bd), a.h.test_hub_told(&cd));
    assert_eq!(told, (0, 0), "counted before a test asked");
    a.h.test_count_hub();
    a.h.test_hold_writes(true);
    let b = b.start("Bo").await;
    b.h.add_address(&id, addr(&a)).unwrap();
    // B's new session is up: its news waits for room in B's queue, which B never frees.
    until(20, "B is connected", || a.h.members(&id).is_ok_and(|m| m.iter().any(|d| d.device == bd && d.online))).await;
    let c = c.start("Cy").await;
    c.h.add_address(&id, addr(&a)).unwrap();
    until(20, "A handled C's session", || a.h.test_hub_told(&cd) > told.1).await;
    assert!(a.h.test_hub_told(&bd) > told.0, "and B's before it");
    a.h.test_hold_writes(false);
    for d in [&a, &b, &c] {
        d.h.shutdown().await;
    }
}

/// The failure: opening a folder offers it to every connected device, waiting for room in each session's queue: a
/// peer that takes nothing (its queue full) held up adding a folder, resuming one, or moving one, for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn adding_a_folder_does_not_wait_for_a_session_that_takes_nothing() {
    let (a, c) = (device("Anna").await, device("Cy").await);
    let id: FolderId = a.h.chat_new("Family", false).await.unwrap().id.parse().unwrap();
    join(&c.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    let c = c.stop().await;
    a.h.test_hold_writes(true);
    let c = c.start("Cy").await;
    c.h.add_address(&id, addr(&a)).unwrap();
    until(20, "C is connected", || a.h.members(&id).is_ok_and(|m| m.iter().any(|d| d.device == c.h.device_id() && d.online))).await;
    let dir = tempfile::tempdir().unwrap();
    tokio::time::timeout(Duration::from_secs(10), a.h.add_folder(dir.path().to_path_buf())).await.expect("the folder was added").unwrap();
    a.h.test_hold_writes(false);
    a.h.shutdown().await;
    c.h.shutdown().await;
}

/// The failure: a session waits for room in its outgoing queue before it reads on: in its start (a channel's
/// membership, the Join of a folder or channel it is joining), in its reader (the answer to a ChatJoin) or in its
/// applier (a changed membership told to the sessions), which stops the reader in turn. With that queue full (a full
/// index send) and the peer not reading either (waiting the same way), neither side ever reads again, the session
/// never ends (the quiet timeout is the reader's), and every new session with that device is refused as "already
/// connected" until an app restarts. Here A writes nothing and its queue is full from the start: A must still read
/// everything C sends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_reads_while_its_outgoing_queue_is_full() {
    let (a, c) = (device("Anna").await, device("Cy").await);
    let id: FolderId = a.h.chat_new("Family", false).await.unwrap().id.parse().unwrap();
    join(&c.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    // A joins a channel of C's while C is away: the session's start offers it.
    let other: FolderId = c.h.chat_new("Other", false).await.unwrap().id.parse().unwrap();
    let link = c.h.create_invite(&other, Role::ReadWrite, 1, 7).unwrap().link;
    let c = c.stop().await;
    a.h.chat_join(&link).await.unwrap();
    a.h.test_hold_writes(true);
    let c = c.start("Cy").await;
    c.h.add_address(&id, addr(&a)).unwrap();
    // C's user name, signed into the membership it sends A: A's membership changes, and A tells its sessions.
    let name = |user: &str| {
        let mut s = c.h.settings();
        s.user_name = user.into();
        c.h.set_settings(s).unwrap();
    };
    let ah = &a.h;
    let read = move |user: &'static str| move || ah.members(&id).is_ok_and(|m| m.iter().any(|d| d.user == user));
    name("Cy K");
    until(20, "A read C's name", read("Cy K")).await;
    // C joins a channel of A's while connected: A's reader admits it and answers its ChatJoin.
    let third: FolderId = a.h.chat_new("Third", false).await.unwrap().id.parse().unwrap();
    let link = a.h.create_invite(&third, Role::ReadWrite, 1, 7).unwrap().link;
    c.h.chat_join(&link).await.unwrap();
    until(20, "A admitted C", || a.h.members(&third).is_ok_and(|m| m.len() == 2)).await;
    name("Cy L");
    until(20, "A read C's next name", read("Cy L")).await;
    a.h.test_hold_writes(false);
    a.h.shutdown().await;
    c.h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_in_an_unknown_topic_shows_under_general_until_the_topic_arrives() {
    let (a, b) = (device("Anna").await, device("Bo").await);
    let id: FolderId = a.h.chat_new("Team", false).await.unwrap().id.parse().unwrap();
    join(&b.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let tid = [7u8; 16];
    let draft = |id: [u8; 16], seq: u64, topic: Option<[u8; 16]>, kind: MessageKind, body: &str| Draft { id, seq, at_ms: now + seq, reply_to: None, topic, agent: None, kind, body: body.as_bytes().to_vec() };
    let topic = b.h.test_sign_draft(&id, draft(tid, 1, None, MessageKind::Topic, "Later"));
    let early = b.h.test_sign_draft(&id, draft([8; 16], 2, Some(tid), MessageKind::Text, "early"));
    a.h.test_receive(&id, b.h.device_id(), &[early]).await.unwrap();
    let general = a.h.chat_messages(&id, None, None, 10).unwrap();
    assert_eq!((general.len(), general[0].body.as_str(), general[0].topic.as_deref()), (1, "early", None));
    assert!(a.h.chat_topics(&id).unwrap().is_empty());
    a.h.test_receive(&id, b.h.device_id(), &[topic]).await.unwrap();
    assert!(a.h.chat_messages(&id, None, None, 10).unwrap().is_empty(), "it moved into its topic");
    let t = a.h.chat_topics(&id).unwrap();
    assert_eq!((t.len(), t[0].title.as_str(), t[0].messages, t[0].unread), (1, "Later", 1, 1));
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// A watcher of the whole channel gets a new topic and the messages in it as they arrive from another device (an
/// agent that watches a channel must not miss its topics).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_watcher_gets_a_new_topic_and_its_messages_from_another_device() {
    let (a, b) = (device("Anna").await, device("Bo").await);
    let id: FolderId = a.h.chat_new("Dev", false).await.unwrap().id.parse().unwrap();
    join(&b.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    let mut events = a.h.chat_subscribe();
    let t = b.h.chat_new_topic(&id, "Seedwell", Some("Seedwell")).await.unwrap();
    b.h.chat_send(&id, Some(&t.id), MessageKind::Text, "in the thread", None, Some("Seedwell")).await.unwrap();
    b.h.chat_send(&id, None, MessageKind::Text, "in General", None, None).await.unwrap();
    let mut got = Vec::new();
    let end = tokio::time::Instant::now() + Duration::from_secs(20);
    while got.len() < 3 && tokio::time::Instant::now() < end {
        if let Ok(Ok(e)) = tokio::time::timeout(Duration::from_millis(500), events.recv()).await {
            got.push((e.message.kind.clone(), e.message.body.clone(), e.message.topic.clone()));
        }
    }
    assert_eq!(
        got,
        vec![
            ("topic".to_string(), "Seedwell".to_string(), None),
            ("text".to_string(), "in the thread".to_string(), Some(t.id.clone())),
            ("text".to_string(), "in General".to_string(), None),
        ]
    );
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// An agent's place (`chat_read_unread`): a first look gives the newest, then only what came after; never its own
/// posts; each agent and thread has its own place, and it is kept across a restart. Short ids answer messages.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_agent_reads_only_what_it_has_not_been_given() {
    let state = tempfile::tempdir().unwrap();
    let a = start_at(state.path(), "Anna", |_| {}).await;
    let id: FolderId = a.chat_new("Dev", false).await.unwrap().id.parse().unwrap();
    let body = |v: Vec<MessageInfo>| v.into_iter().map(|m| m.body).collect::<Vec<_>>();
    for n in 1..=3 {
        a.chat_send(&id, None, MessageKind::Text, &format!("old {n}"), None, Some("Docs")).await.unwrap();
    }
    assert_eq!(body(a.chat_read_unread(&id, None, "Seedwell", 2, false).unwrap()), ["old 2", "old 3"], "a first look: the newest");
    assert!(a.chat_read_unread(&id, None, "Seedwell", 50, false).unwrap().is_empty(), "then nothing new");
    let q = a.chat_send(&id, None, MessageKind::Text, "a question", None, Some("Docs")).await.unwrap();
    a.chat_send(&id, None, MessageKind::Text, "my own post", None, Some("Seedwell")).await.unwrap();
    a.chat_send(&id, None, MessageKind::Text, "an answer", Some(&q.id[..8]), Some("Seedwell")).await.unwrap();
    assert_eq!(body(a.chat_read_unread(&id, None, "Seedwell", 50, false).unwrap()), ["a question"], "its own posts are left out");
    assert_eq!(body(a.chat_read_unread(&id, None, "Docs", 50, false).unwrap()), ["my own post", "an answer"], "another agent's place");
    let answer = a.chat_read(&id, None, None, Some(1)).unwrap().remove(0);
    assert_eq!(answer.reply_to.as_deref(), Some(q.id.as_str()), "an 8-character id is enough to answer");
    assert!(a.chat_send(&id, None, MessageKind::Text, "x", Some("0123"), None).await.is_err(), "fewer than 8 is not");
    // More than asked for: the oldest first, and none skipped (a `watch --unread --count 1`, twice).
    for n in 1..=3 {
        a.chat_send(&id, None, MessageKind::Text, &format!("backlog {n}"), None, Some("Docs")).await.unwrap();
    }
    assert_eq!(body(a.chat_read_unread(&id, None, "Seedwell", 1, false).unwrap()), ["backlog 1"]);
    assert_eq!(body(a.chat_read_unread(&id, None, "Seedwell", 1, false).unwrap()), ["backlog 2"]);
    assert_eq!(body(a.chat_read_unread(&id, None, "Seedwell", 5, false).unwrap()), ["backlog 3"]);
    assert!(a.chat_read_unread(&id, None, "Seedwell", 5, false).unwrap().is_empty());
    // A peek says what is unread and leaves the place.
    a.chat_send(&id, None, MessageKind::Text, "peeked", None, Some("Docs")).await.unwrap();
    assert_eq!(body(a.chat_read_unread(&id, None, "Seedwell", 5, true).unwrap()), ["peeked"]);
    assert_eq!(body(a.chat_read_unread(&id, None, "Seedwell", 5, true).unwrap()), ["peeked"], "still unread");
    assert_eq!(body(a.chat_read_unread(&id, None, "Seedwell", 5, false).unwrap()), ["peeked"]);
    assert!(a.chat_read_unread(&id, None, "Seedwell", 5, true).unwrap().is_empty());
    // A thread has a place of its own.
    let t = a.chat_new_topic(&id, "Seedwell", Some("Seedwell")).await.unwrap();
    a.chat_send(&id, Some(&t.id), MessageKind::Text, "in the thread", None, Some("Docs")).await.unwrap();
    assert_eq!(body(a.chat_read_unread(&id, Some(Some(&t.id)), "Seedwell", 50, false).unwrap()), ["in the thread"]);
    assert!(a.chat_read_unread(&id, Some(Some(&t.id)), "Seedwell", 50, false).unwrap().is_empty());
    a.shutdown().await;
    // Kept across a restart.
    let a = start_at(state.path(), "Anna", |_| {}).await;
    a.chat_send(&id, None, MessageKind::Text, "after the restart", None, Some("Docs")).await.unwrap();
    // The whole channel is a place of its own: the thread's message is new there too.
    assert_eq!(body(a.chat_read_unread(&id, None, "Seedwell", 50, false).unwrap()), ["in the thread", "after the restart"], "the place survives");
    a.shutdown().await;
}

/// An agent's place follows arrival: a message from another device that comes in late, though written before
/// messages the agent was given already, is still given (the lost "please add eta_minutes" of the blind test).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_message_written_earlier_is_still_given_to_an_agent() {
    let (a, b) = (device("Anna").await, device("Bo").await);
    let id: FolderId = a.h.chat_new("Team", false).await.unwrap().id.parse().unwrap();
    join(&b.h, &a.h, &id, Role::ReadWrite, addr(&a)).await;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let body = |v: Vec<MessageInfo>| v.into_iter().map(|m| m.body).collect::<Vec<_>>();
    a.h.chat_send(&id, None, MessageKind::Text, "first", None, Some("docs")).await.unwrap();
    assert_eq!(body(a.h.chat_read_unread(&id, None, "api", 50, false).unwrap()), ["first"]);
    let late = b.h.test_sign_draft(&id, Draft { id: [9; 16], seq: 500, at_ms: now - 60_000, reply_to: None, topic: None, agent: Some("web".into()), kind: MessageKind::Text, body: b"please add eta_minutes".to_vec() });
    a.h.test_receive(&id, b.h.device_id(), &[late]).await.unwrap();
    a.h.chat_send(&id, None, MessageKind::Text, "second", None, Some("docs")).await.unwrap();
    assert_eq!(body(a.h.chat_read_unread(&id, None, "api", 50, false).unwrap()), ["please add eta_minutes", "second"], "in the order they came in");
    assert!(a.h.chat_read_unread(&id, None, "api", 50, false).unwrap().is_empty());
    a.h.shutdown().await;
    b.h.shutdown().await;
}

/// What a device keeps of another lives in the folders and channels they share (SPEC §7G.1 *Devices*): leaving one
/// keeps it in the others, leaving the last forgets the other device in `sync.toml`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leaving_the_last_shared_channel_forgets_the_other_device() {
    let dirs: Vec<tempfile::TempDir> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let a = start_at(dirs[0].path(), "Anna", |_| {}).await;
    let b = start_at(dirs[1].path(), "Bo", |_| {}).await;
    let mut ids = Vec::new();
    for name in ["Team", "Other"] {
        let id: FolderId = a.chat_new(name, false).await.unwrap().id.parse().unwrap();
        join(&b, &a, &id, Role::ReadWrite, at(&a)).await;
        ids.push(id);
    }
    let anna = a.device_id().to_string();
    let toml = || std::fs::read_to_string(dirs[1].path().join("sync.toml")).unwrap();
    until(20, "Anna is remembered in both channels", || toml().matches(&anna).count() == 2).await;
    assert!(!toml().contains("[[device]]"), "no list outside the channels:\n{}", toml());

    b.chat_leave(&ids[0]).unwrap();
    assert_eq!(toml().matches(&anna).count(), 1, "still met in Other");
    b.chat_leave(&ids[1]).unwrap();
    assert!(!toml().contains(&anna), "forgotten:\n{}", toml());
    b.shutdown().await;
    let b = start_at(dirs[1].path(), "Bo", |_| {}).await;
    assert!(b.chat_channels().is_empty() && !toml().contains(&anna));
    a.shutdown().await;
    b.shutdown().await;
}

/// The sidebar's groups (SPEC §7G.7 *Groups*) are this device's: the failures caught are a channel's group lost on a
/// restart, a deleted group leaving its id on its channels (they would vanish from the sidebar), a left channel's id
/// staying in `sync.toml`, a name used twice, an unknown icon or group taken, and the order not kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chat_groups_hold_channels_until_deleted_and_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let h = start_at(dir.path(), "Anna", |_| {}).await;
    let team: FolderId = h.chat_new("Team", true).await.unwrap().id.parse().unwrap();
    let bots: FolderId = h.chat_new("Bots", true).await.unwrap().id.parse().unwrap();
    assert!(h.chat_groups().is_empty() && h.channel_status(&team).unwrap().group.is_none());

    let agents = h.chat_group_new(" Agents ", "sparkles").unwrap();
    assert_eq!((agents.name.as_str(), agents.icon.as_str()), ("Agents", "sparkles"));
    let home = h.chat_group_new("Home", "").unwrap();
    assert_eq!(home.icon, "house", "no icon: the one its name suggests");
    assert_eq!(h.chat_group_new("Plans", "").unwrap().icon, "folder", "else a folder");
    assert!(h.chat_group_new("agents", "star").is_err(), "a name in use (any case)");
    assert!(h.chat_group_new("Work", "rocket").is_err(), "an unknown icon");
    assert!(h.chat_set_group(&team, Some("nope")).is_err(), "an unknown group");

    h.chat_set_group(&team, Some(&agents.id)).unwrap();
    h.chat_set_group(&bots, Some(&agents.id)).unwrap();
    h.chat_group_move(&home.id, 0).unwrap();
    h.chat_group_edit(&agents.id, Some("Agent chats"), Some("hammer")).unwrap();
    assert!(h.chat_group_edit(&agents.id, Some("Home"), None).is_err(), "renamed to a name in use");

    // A restart keeps the groups, their order and each channel's group.
    h.shutdown().await;
    let h = start_at(dir.path(), "Anna", |_| {}).await;
    let names: Vec<(String, String)> = h.chat_groups().into_iter().map(|g| (g.name, g.icon)).collect();
    assert_eq!(names, [("Home".to_string(), "house".to_string()), ("Agent chats".into(), "hammer".into()), ("Plans".into(), "folder".into())]);
    assert_eq!(h.channel_status(&team).unwrap().group.as_deref(), Some(agents.id.as_str()));

    // Leaving a channel takes its entry, and its place in the group, with it.
    h.chat_leave(&bots).unwrap();
    let toml = || std::fs::read_to_string(dir.path().join("sync.toml")).unwrap();
    assert_eq!(toml().matches(&format!("group = \"{}\"", agents.id)).count(), 1, "only Team's:\n{}", toml());

    // Deleting the group returns Team to the plain list; nothing else changes.
    h.chat_set_muted(&team, true).unwrap();
    h.chat_group_delete(&agents.id).unwrap();
    let t = h.channel_status(&team).unwrap();
    assert!(t.group.is_none() && t.muted && t.name == "Team");
    assert!(!toml().contains(&agents.id), "no dangling id:\n{}", toml());
    assert!(h.chat_group_delete(&agents.id).is_err(), "gone");
    assert_eq!(h.chat_groups().len(), 2, "Home and Plans stay, empty, until they are deleted");
    h.shutdown().await;
}

/// The failure: the page marks a channel read (its save queued on the service's threads), and the service stops while
/// that save has been taken but not written. The mark must be in `sync.toml` when `shutdown` returns, and nothing may
/// write after it (a late save would lose the mark on quit, or overwrite a new service's configuration on the same
/// state in this process).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_mark_being_saved_is_on_disk_when_shutdown_returns_and_nothing_writes_after() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("a");
    let h = start_at(&state, "Anna", |_| {}).await;
    let id: FolderId = h.chat_new("Plans", false).await.unwrap().id.parse().unwrap();
    assert!(h.test_keep_from(&id, [7; 32], 1, "news").unwrap());
    assert_eq!(h.channel_status(&id).unwrap().unread, 1);
    // The queued save is taken, then held up before it writes.
    h.test_queued_save_wait(Duration::from_millis(600));
    h.chat_mark_read(&id, None).unwrap();
    until(10, "the queued save is taken", || !h.test_save_queued()).await;
    h.shutdown().await;
    let cfg = state.join("sync.toml");
    let marked = std::fs::read_to_string(&cfg).unwrap().lines().any(|l| l.strip_prefix("read_at = ").is_some_and(|v| v.trim() != "0"));
    assert!(marked, "the mark is saved when shutdown returns");
    let written = std::fs::metadata(&cfg).unwrap().modified().unwrap();
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(std::fs::metadata(&cfg).unwrap().modified().unwrap(), written, "nothing writes after shutdown");
}

/// The failure: a save the stopped service made after `shutdown` returned (a task of it that noted a session's end
/// was still finishing) landed over the configuration of the service started again on the same state in this process
/// (as a port change does): the new one's change was lost, or its own save failed, both writing the same temporary
/// file. Here the late save is a call on the old handle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopped_service_saves_nothing_over_the_one_started_again() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("a");
    let old = start_at(&state, "Anna", |_| {}).await;
    old.shutdown().await;
    let new = start_at(&state, "Anna", |_| {}).await;
    let mut s = new.settings();
    s.up_kib = 123;
    new.set_settings(s).unwrap();
    let mut s = old.settings();
    s.down_kib = 456;
    // Said so in words the app can show (it may hold the old service for a moment while sync moves to another port).
    assert_eq!(old.set_settings(s).unwrap_err().to_string(), seedwell_sync_net::service::STOPPED);
    new.shutdown().await;
    // What the state says, as the next start reads it.
    let next = start_at(&state, "Anna", |_| {}).await;
    let s = next.settings();
    assert_eq!(s.up_kib, 123, "the new service's change is kept");
    assert_ne!(s.down_kib, 456, "the stopped service's is not");
    next.shutdown().await;
}
