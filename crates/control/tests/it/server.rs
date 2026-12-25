//! The control server against an in-memory backend: handshake, permissions, remove tokens,
//! limits, abuse, concurrency, events, redaction, settings and statistics.

use crate::common;

use std::time::Duration;

use common::*;
use serde_json::{Value, json};
use seedwell_control::client::ClientError;
use seedwell_control::proto::*;
use seedwell_control::types::*;
use seedwell_control::{Permission, ServerOptions};

fn api(e: ClientError) -> ApiError {
    match e {
        ClientError::Api(a) => a,
        other => panic!("expected an API error, got {other:?}"),
    }
}

async fn call(c: &mut seedwell_control::Client, method: &str, params: Value) -> Result<Value, ApiError> {
    let r = Request::decode(method, params).expect("params decode");
    c.call(&r).await.map_err(api)
}

#[tokio::test]
async fn handshake_status_list_info() {
    let rig = Rig::new(Permission::Control).await;
    let mut c = rig.client("claude").await;
    assert_eq!(c.hello.protocol, PROTOCOL_VERSION);
    assert_eq!(c.hello.permission, "control");
    assert!(c.hello.methods.contains(&"add".to_owned()) && !c.hello.methods.contains(&"settings_set".to_owned()));

    let s: StatusDto = serde_json::from_value(call(&mut c, "status", json!({})).await.unwrap()).unwrap();
    assert_eq!(s.total, 2);
    assert_eq!(s.counts["downloading"], 1);
    assert_eq!(s.totals.down_rate, 1_200_000);
    assert!(s.summary.contains("1.2 MB/s"), "{}", s.summary);

    let l: ListDto = serde_json::from_value(call(&mut c, "list", json!({"filter": "seeding"})).await.unwrap()).unwrap();
    assert_eq!(l.total, 1);
    assert_eq!(l.transfers[0].name, "Beta");
    assert_eq!(l.transfers[0].human.progress, "100.0%");

    // Prefix ids work.
    let d: DetailDto = serde_json::from_value(call(&mut c, "info", json!({"id": "aaaaaaaa", "max_peers": 10})).await.unwrap()).unwrap();
    assert_eq!(d.transfer.name, "Alpha");
    assert_eq!(d.files.len(), 3);
    assert_eq!(d.peers.len(), 10);
    assert_eq!(d.peers_truncated, 140);
    let e = call(&mut c, "info", json!({"id": "dddddddd"})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::NotFound);
}

#[tokio::test]
async fn secrets_never_leave() {
    let mut rows = vec![row(0xaa, "Alpha", "error")];
    rows[0].error = Some("announce https://t.example.org/a/0123456789abcdef0123456789abcdef/announce?passkey=SECRETKEY failed".into());
    rows[0].kind = "direct".into();
    rows[0].url = Some("https://dl.example.com/f.iso?token=SECRETKEY".into());
    let rig = Rig::with(Permission::Full, ServerOptions::default(), rows).await;
    let mut c = rig.client("claude").await;
    for (m, p) in [("list", json!({})), ("info", json!({"id": "aaaaaa"})), ("status", json!({})), ("reannounce", json!({"ids": ["aaaaaa"]}))] {
        let v = call(&mut c, m, p).await.unwrap().to_string();
        assert!(!v.contains("SECRETKEY") && !v.contains("0123456789abcdef"), "{m}: {v}");
    }
}

#[tokio::test]
async fn permission_matrix_every_method_every_level() {
    // Valid params for every method, so only the permission decides.
    let params = |m: Method| -> Value {
        match m {
            Method::Hello => json!({"client": "x"}),
            Method::Info => json!({"id": "aaaaaa"}),
            Method::Add => json!({"magnet": "magnet:?xt=urn:btih:abcdef"}),
            Method::Pause | Method::Resume => json!({"ids": ["aaaaaa"]}),
            Method::MoveToTop | Method::Reannounce | Method::Recheck => json!({"ids": ["aaaaaa"]}),
            Method::SetPriority => json!({"ids": ["aaaaaa"], "priority": "low"}),
            Method::SetFilePriorities => json!({"id": "aaaaaa", "set": [{"index": 0, "priority": "skip"}]}),
            Method::SetCategory => json!({"ids": ["aaaaaa"], "category": "tv"}),
            Method::SetSeedGoal => json!({"ids": ["aaaaaa"], "ratio": 2.0}),
            Method::SetLimits => json!({"down_limit": 1000}),
            Method::SetTrackerLimits => json!({"id": "nope", "down_limit": 1000}),
            Method::SetTrackerPex => json!({"id": "nope", "allow": true}),
            Method::Remove => json!({"ids": ["aaaaaa"]}),
            Method::RemoveConfirm => json!({"token": "nope"}),
            Method::TrackerStats => json!({"tracker": "all"}),
            Method::SimAllow => json!({"ids": ["aa".repeat(20)], "allow": false}),
            Method::Choice | Method::CancelChoice | Method::DebugPeers => json!({"id": "aaaaaa"}),
            Method::ChooseFiles => json!({"id": "aaaaaa", "accept_default": true}),
            Method::Move => json!({"ids": ["aaaaaa"], "path": "/tmp/seedwell-test-move"}),
            Method::CancelMove => json!({"ids": ["aaaaaa"]}),
            Method::StreamUrl => json!({"id": "aaaaaa"}),
            Method::StopStream => json!({"token": "nope"}),
            Method::SettingsSet => json!({"changes": {"transfers.max_active_downloads": 4}}),
            Method::WaitFor => json!({"ids": ["bbbbbb"], "timeout_secs": 1}),
            Method::AwakeSet => json!({"key": "matrix", "secs": 60}),
            Method::UpdateInstall => json!({"path": "/tmp/Seedwell-0.0.1.1.zip"}),
            Method::UpdateDevBuilds => json!({"on": false}),
            Method::ProxySet => json!({"on": false}),
            Method::ProxyKey => json!({"kind": "nordvpn", "user": "u", "pass": "p"}),
            Method::AgentsRequest => json!({"what": "full", "why": "the matrix"}),
            Method::SyncStatus
            | Method::SyncShare
            | Method::SyncPause
            | Method::SyncResume
            | Method::SyncRescan
            | Method::SyncConfirmDeletes
            | Method::SyncRestoreDeleted
            | Method::SyncRemove
            | Method::SyncConflicts
            | Method::SyncMembers
            | Method::SyncInvites
            | Method::SyncReshare
            | Method::SyncReadOnly => json!({"folder": "Docs"}),
            Method::SyncSetReadOnly => json!({"folder": "Docs", "read_only": true}),
            Method::SyncRevokeInvite => json!({"folder": "Docs", "invite": "00"}),
            Method::SyncSetRole => json!({"folder": "Docs", "device": "NOPE", "role": "admin"}),
            Method::SyncRemoveDevice => json!({"folder": "Docs", "device": "NOPE"}),
            Method::SyncSetShareUntil => json!({"folder": "Docs", "days": 7}),
            Method::SyncSetLanOnly => json!({"folder": "Docs", "lan_only": true}),
            Method::SyncResolve => json!({"folder": "Docs", "copy": "a (Mac, 2026-10-25 14.32).txt", "keep": "both"}),
            Method::SyncAdd => json!({"path": "/tmp/seedwell-test-sync"}),
            Method::SyncJoin => json!({"key_or_link": "SWR-NOTAKEY"}),
            Method::SyncRename => json!({"folder": "Docs", "name": "Papers"}),
            Method::SyncMove => json!({"folder": "Docs", "path": "/tmp/seedwell-test-sync-2"}),
            Method::SyncAddAddress => json!({"folder": "Docs", "address": "127.0.0.1:9"}),
            Method::SyncSetMode => json!({"folder": "Docs", "mode": "on_demand"}),
            Method::SyncItems | Method::SyncChanges | Method::SyncUnavailable => json!({"folder": "Docs"}),
            Method::SyncFetch
            | Method::SyncCancelFetch
            | Method::SyncPin
            | Method::SyncUnpin
            | Method::SyncEvict
            | Method::SyncHostMkdir
            | Method::SyncHostDelete => json!({"folder": "Docs", "path": "a.txt"}),
            Method::SyncHostWrite => json!({"folder": "Docs", "path": "a.txt", "from": "/tmp/seedwell-test-a.txt"}),
            Method::SyncHostRename => json!({"folder": "Docs", "from": "a.txt", "to": "b.txt"}),
            Method::SyncRemoveConfirm => json!({"token": "nope"}),
            Method::SyncSetSettings => json!({"device_name": "Studio"}),
            Method::ChatNew => json!({"name": "Plans"}),
            Method::ChatJoin => json!({"link": "seedwell://chat/NOPE"}),
            Method::ChatShare | Method::ChatMembers | Method::ChatLeave => json!({"channel": "Plans"}),
            Method::ChatSetRole => json!({"channel": "Plans", "device": "NOPE", "role": "admin"}),
            Method::ChatRemoveDevice => json!({"channel": "Plans", "device": "NOPE"}),
            Method::ChatSetShareUntil => json!({"channel": "Plans", "days": 7}),
            Method::ChatSend => json!({"channel": "Plans", "body": "hi"}),
            Method::ChatRead => json!({"channel": "Plans", "last": 5}),
            Method::ChatAttachment => json!({"channel": "Plans", "hash": "0a1b2c3d"}),
            Method::ChatDownload => json!({"channel": "Plans", "hash": "0a1b2c3d"}),
            Method::ChatCancelDownload | Method::ChatStopSharing => json!({"channel": "Plans", "hash": "0a1b2c3d"}),
            Method::ChatMute => json!({"channel": "Plans", "muted": true}),
            Method::ChatRename => json!({"channel": "Plans", "name": "Trips"}),
            Method::ChatGroupNew => json!({"name": "Agents", "icon": "sparkles"}),
            Method::ChatGroupEdit => json!({"group": "Agents", "icon": "star"}),
            Method::ChatGroupDelete => json!({"group": "Agents"}),
            Method::ChatSetGroup => json!({"channel": "Plans", "group": "Agents"}),
            Method::ChatAddAddress => json!({"channel": "Plans", "address": "127.0.0.1:9"}),
            Method::ChatTopics => json!({"channel": "Plans"}),
            Method::ChatNewTopic => json!({"channel": "Plans", "title": "Dinner"}),
            Method::ChatDmRead => json!({"device": "NOPE"}),
            Method::ChatDmSend => json!({"device": "NOPE", "body": "hi"}),
            Method::ChatDmDelete => json!({"device": "NOPE"}),
            Method::ChatSetWake => json!({"channel": "Plans", "command": "true"}),
            Method::ChatSetAgents => json!({"channel": "Plans", "agents": "no"}),
            Method::SendCreate => json!({"path": "/tmp/seedwell-test-send.bin"}),
            Method::SendReceive => json!({"link": "seedwell://send/NOPE"}),
            Method::SendCancel => json!({"id": "0a1b2c3d"}),
            Method::SendInspect => json!({"link": "seedwell://send/NOPE"}),
            Method::SendWait => json!({"id": "0a1b2c3d", "timeout_secs": 1}),
            Method::RulesRun => json!({"id": "*", "dry_run": true}),
            _ => json!({}),
        }
    };
    for level in [Permission::ReadOnly, Permission::Control, Permission::Full] {
        // Every method in a row: more calls than the default burst allows.
        let opts = ServerOptions { rate_per_sec: 500, burst: 500, ..ServerOptions::default() };
        let rig = Rig::with(level, opts, vec![row(0xaa, "Alpha", "downloading"), row(0xbb, "Beta", "seeding")]).await;
        let mut c = rig.client("matrix").await;
        for m in Method::ALL {
            if *m == Method::Hello {
                continue;
            }
            let r = call(&mut c, m.name(), params(*m)).await;
            let allowed = level >= m.required();
            match (&r, allowed) {
                (Err(e), false) => assert_eq!(e.code, ErrorCode::PermissionDenied, "{} at {level:?}", m.name()),
                (Err(e), true) => assert_ne!(e.code, ErrorCode::PermissionDenied, "{} at {level:?} must be allowed: {e}", m.name()),
                (Ok(_), false) => panic!("{} succeeded at {level:?} but needs {:?}", m.name(), m.required()),
                (Ok(_), true) => {}
            }
        }
    }
}

/// Agents: Yes means no other limits (SPEC §7G.7): no channel method needs more than Control (reads: read-only),
/// sharing and managing members included. Only what runs commands on this Mac (the wake-up command) and deleting a
/// private conversation stay at Full.
#[test]
fn no_channel_method_needs_more_than_control_but_the_wake_command() {
    for m in Method::ALL.iter().filter(|m| m.name().starts_with("chat.")) {
        let most = match *m {
            Method::ChatSetWake | Method::ChatDmDelete => Permission::Full,
            _ => Permission::Control,
        };
        assert!(m.required() <= most, "{} needs {:?}", m.name(), m.required());
    }
    for m in [Method::ChatShare, Method::ChatSetRole, Method::ChatRemoveDevice, Method::ChatSetShareUntil, Method::ChatSetAgents] {
        assert_eq!(m.required(), Permission::Control, "{}", m.name());
    }
    for m in [Method::ChatList, Method::ChatRead, Method::ChatMembers, Method::ChatTopics] {
        assert_eq!(m.required(), Permission::ReadOnly, "{}", m.name());
    }
}

#[tokio::test]
async fn an_agent_keeps_the_mac_awake_until_it_gives_the_lease_back() {
    let rig = Rig::new(Permission::Control).await;
    let mut c = rig.client("seedwell-cli").await;
    let a: AwakeDto = serde_json::from_value(call(&mut c, "awake.set", json!({"key": "agent:kglite", "who": "kglite", "secs": 600})).await.unwrap()).unwrap();
    assert_eq!(a.leases.len(), 1);
    assert_eq!((a.leases[0].who.as_str(), a.leases[0].client.as_str()), ("kglite", "seedwell-cli"));
    assert!(a.setting, "on by default");
    // A headless server cannot hold a power assertion, and says so.
    assert!(!a.host_keeps && !a.kept);
    assert_eq!(rig.server.awake().leases().len(), 1, "the host sees it");
    let e = call(&mut c, "awake.set", json!({"key": "", "secs": 60})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidParams);
    let a: AwakeDto = serde_json::from_value(call(&mut c, "awake.set", json!({"key": "agent:kglite"})).await.unwrap()).unwrap();
    assert!(a.leases.is_empty(), "given back");
    // Read-only agents may look, not take one.
    let rig = Rig::new(Permission::ReadOnly).await;
    let mut c = rig.client("x").await;
    assert!(call(&mut c, "awake.status", json!({})).await.is_ok());
    assert_eq!(call(&mut c, "awake.set", json!({"key": "k", "secs": 60})).await.unwrap_err().code, ErrorCode::PermissionDenied);
}

#[tokio::test]
async fn permission_is_checked_before_params() {
    let rig = Rig::new(Permission::ReadOnly).await;
    let mut r = Raw::connect(&rig.path()).await;
    assert!(r.hello("x").await.error.is_none());
    // Garbage params for a method the level may not use: denied, not "invalid params".
    r.send(b"{\"id\":2,\"method\":\"pause\",\"params\":{\"zzz\":1}}\n").await;
    assert_eq!(r.recv().await.unwrap().error.unwrap().code, ErrorCode::PermissionDenied);
    r.send(b"{\"id\":3,\"method\":\"settings_set\",\"params\":42}\n").await;
    assert_eq!(r.recv().await.unwrap().error.unwrap().code, ErrorCode::PermissionDenied);
    // And for a permitted method they are reported.
    r.send(b"{\"id\":4,\"method\":\"list\",\"params\":{\"nope\":1}}\n").await;
    assert_eq!(r.recv().await.unwrap().error.unwrap().code, ErrorCode::InvalidParams);
    // The permission error says what is needed.
    r.send(b"{\"id\":5,\"method\":\"pause\",\"params\":{\"ids\":[\"aaaaaa\"]}}\n").await;
    let e = r.recv().await.unwrap().error.unwrap();
    assert_eq!(e.data.unwrap()["required"], "control");
    assert!(rig.mock.calls().is_empty(), "nothing reached the backend");
}

#[tokio::test]
async fn off_refuses_connections_and_cuts_open_ones() {
    let rig = Rig::new(Permission::Off).await;
    let e = seedwell_control::Client::connect(rig.path(), "x").await.err().unwrap();
    assert_eq!(api(e).code, ErrorCode::AgentAccessOff);

    // A level lowered to off while connected: the next call is refused and the connection closes.
    rig.perm.set(Permission::Control);
    let mut c = rig.client("x").await;
    assert!(call(&mut c, "status", json!({})).await.is_ok());
    rig.perm.set(Permission::Off);
    assert_eq!(call(&mut c, "status", json!({})).await.unwrap_err().code, ErrorCode::AgentAccessOff);
    assert!(matches!(c.call(&Request::Ping(Empty {})).await, Err(ClientError::Io(_))));
}

#[tokio::test]
async fn level_changes_apply_to_open_connections() {
    let rig = Rig::new(Permission::Full).await;
    let mut c = rig.client("x").await;
    assert!(call(&mut c, "pause", json!({"ids": ["aaaaaa"]})).await.is_ok());
    rig.perm.set(Permission::ReadOnly);
    assert_eq!(call(&mut c, "resume", json!({"ids": ["aaaaaa"]})).await.unwrap_err().code, ErrorCode::PermissionDenied);
    assert!(call(&mut c, "list", json!({})).await.is_ok());
}

#[tokio::test]
async fn hello_is_required_first() {
    let rig = Rig::new(Permission::Full).await;
    let mut r = Raw::connect(&rig.path()).await;
    r.send(b"{\"id\":1,\"method\":\"list\"}\n").await;
    assert_eq!(r.recv().await.unwrap().error.unwrap().code, ErrorCode::HelloRequired);
    r.send(b"{\"id\":2,\"method\":\"hello\",\"params\":{\"client\":\"\"}}\n").await;
    assert_eq!(r.recv().await.unwrap().error.unwrap().code, ErrorCode::InvalidParams);
    assert!(r.hello("ok").await.error.is_none());
    r.send(b"{\"id\":3,\"method\":\"list\"}\n").await;
    assert!(r.recv().await.unwrap().result.is_some());
}

#[tokio::test]
async fn two_step_remove_happy_path_and_reuse() {
    let rig = Rig::new(Permission::Full).await;
    let mut c = rig.client("claude").await;
    let plan: RemovePlanDto = serde_json::from_value(call(&mut c, "remove", json!({"ids": ["bbbbbb"], "delete_files": true})).await.unwrap()).unwrap();
    assert!(plan.delete_files && plan.items.len() == 1 && plan.items[0].name == "Beta");
    assert_eq!(plan.token.len(), 32);
    assert!(plan.summary.contains("DELETE"), "{}", plan.summary);
    assert!(!rig.mock.calls().iter().any(|c| c.starts_with("remove")), "step 1 removes nothing");
    assert_eq!(rig.mock.inner.lock().unwrap().rows.len(), 2);

    let done: RemovedDto = serde_json::from_value(call(&mut c, "remove_confirm", json!({"token": plan.token})).await.unwrap()).unwrap();
    assert!(done.files_deleted && done.removed.len() == 1);
    assert!(rig.mock.calls().contains(&"remove 1 delete=true".to_owned()));
    assert_eq!(rig.mock.inner.lock().unwrap().rows.len(), 1);

    // Single use.
    let e = call(&mut c, "remove_confirm", json!({"token": plan.token})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidToken);
}

#[tokio::test]
async fn remove_token_wrong_expired_and_foreign() {
    let opts = ServerOptions { confirm_ttl: Duration::from_millis(300), ..Default::default() };
    let rig = Rig::with(Permission::Full, opts, vec![row(0xaa, "Alpha", "downloading"), row(0xbb, "Beta", "seeding")]).await;
    let mut c = rig.client("claude").await;
    let plan: RemovePlanDto = serde_json::from_value(call(&mut c, "remove", json!({"ids": ["aaaaaa"]})).await.unwrap()).unwrap();
    assert!(!plan.delete_files);

    // Wrong token.
    assert_eq!(call(&mut c, "remove_confirm", json!({"token": "0".repeat(32)})).await.unwrap_err().code, ErrorCode::InvalidToken);
    // Another client name cannot use it.
    let mut other = rig.client("someone-else").await;
    assert_eq!(call(&mut other, "remove_confirm", json!({"token": plan.token})).await.unwrap_err().code, ErrorCode::InvalidToken);
    // Expiry.
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert_eq!(call(&mut c, "remove_confirm", json!({"token": plan.token})).await.unwrap_err().code, ErrorCode::TokenExpired);
    assert!(rig.mock.calls().is_empty(), "nothing was removed");
    // The same client on another connection can redeem its own token.
    let plan2: RemovePlanDto = serde_json::from_value(call(&mut c, "remove", json!({"ids": ["aaaaaa"]})).await.unwrap()).unwrap();
    let mut c2 = rig.client("claude").await;
    assert!(call(&mut c2, "remove_confirm", json!({"token": plan2.token})).await.is_ok());
    assert!(rig.mock.calls().contains(&"remove 1 delete=false".to_owned()));
}

#[tokio::test]
async fn file_deletion_needs_full_at_both_steps() {
    let rig = Rig::new(Permission::Control).await;
    let mut c = rig.client("claude").await;
    let e = call(&mut c, "remove", json!({"ids": ["aaaaaa"], "delete_files": true})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    assert_eq!(e.data.unwrap()["required"], "full");
    // Keep-files removal is fine at control.
    assert!(call(&mut c, "remove", json!({"ids": ["aaaaaa"]})).await.is_ok());

    // Planned at full, level dropped before confirming: refused, and the token is spent.
    rig.perm.set(Permission::Full);
    let plan: RemovePlanDto = serde_json::from_value(call(&mut c, "remove", json!({"ids": ["aaaaaa"], "delete_files": true})).await.unwrap()).unwrap();
    rig.perm.set(Permission::Control);
    let e = call(&mut c, "remove_confirm", json!({"token": plan.token})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    assert!(rig.mock.calls().is_empty());
    // Deleting files at the seeding goal is file deletion as well.
    let e = call(&mut c, "set_seed_goal", json!({"ids": ["aaaaaa"], "ratio": 1.0, "at_goal": "remove_and_delete"})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    assert!(call(&mut c, "set_seed_goal", json!({"ids": ["aaaaaa"], "ratio": 1.0, "at_goal": "remove"})).await.is_ok());
    // Back to the rule's goal: its own call, alone.
    rig.mock.clear_calls();
    assert!(call(&mut c, "set_seed_goal", json!({"ids": ["aaaaaa"], "rule_default": true})).await.is_ok());
    assert_eq!(rig.mock.calls(), ["goal-clear 1"]);
    let e = call(&mut c, "set_seed_goal", json!({"ids": ["aaaaaa"], "rule_default": true, "ratio": 2.0})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidParams);
}

#[tokio::test]
async fn controls_reach_the_backend() {
    let rig = Rig::new(Permission::Control).await;
    let mut c = rig.client("claude").await;
    let a: ActionDto = serde_json::from_value(call(&mut c, "pause", json!({"ids": ["aaaaaa", "bbbbbb"]})).await.unwrap()).unwrap();
    assert_eq!(a.count, 2);
    assert_eq!(call(&mut c, "pause", json!({"ids": ["aaaaaa"], "all": true})).await.unwrap_err().code, ErrorCode::InvalidParams);
    assert_eq!(call(&mut c, "pause", json!({})).await.unwrap_err().code, ErrorCode::InvalidParams);
    call(&mut c, "resume", json!({"all": true})).await.unwrap();
    call(&mut c, "set_priority", json!({"ids": ["aaaaaa"], "priority": "high"})).await.unwrap();
    call(&mut c, "set_category", json!({"ids": ["aaaaaa"], "category": "TV"})).await.unwrap();
    assert_eq!(call(&mut c, "set_category", json!({"ids": ["aaaaaa"], "category": "games"})).await.unwrap_err().code, ErrorCode::InvalidParams);
    call(&mut c, "set_file_priorities", json!({"id": "aaaaaa", "set": [{"index": 1, "priority": "skip"}]})).await.unwrap();
    assert_eq!(call(&mut c, "set_file_priorities", json!({"id": "aaaaaa", "set": [{"index": 9, "priority": "skip"}]})).await.unwrap_err().code, ErrorCode::InvalidParams);
    assert_eq!(call(&mut c, "set_file_priorities", json!({"id": "aaaaaa", "priorities": ["skip"]})).await.unwrap_err().code, ErrorCode::InvalidParams);
    call(&mut c, "recheck", json!({"ids": ["aaaaaa"]})).await.unwrap();
    let calls = rig.mock.calls();
    for want in ["pause 2", "resume_all", "priority 1 high", "category 1 Some(\"tv\")", "files normal,skip,normal", "recheck 1"] {
        assert!(calls.contains(&want.to_owned()), "{want} not in {calls:?}");
    }
    // Reannounce surfaces "not before".
    let r = call(&mut c, "reannounce", json!({"ids": ["aaaaaa"]})).await.unwrap();
    assert_eq!(r["transfers"][0]["trackers"][0]["not_before"], 2_000_000_000u64);
}

#[tokio::test]
async fn add_validation_and_sources() {
    let rig = Rig::new(Permission::Control).await;
    let mut c = rig.client("claude").await;
    // A custom save folder needs `full`; at `control` downloads go where settings and rules say.
    let e = call(&mut c, "add", json!({"source": "magnet:?xt=urn:btih:abcdef", "save_path": "/tmp/x"})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied, "{e}");
    let a: AddedDto = serde_json::from_value(call(&mut c, "add", json!({"source": "magnet:?xt=urn:btih:abcdef", "paused": true})).await.unwrap()).unwrap();
    assert_eq!(a.kind, "torrent");
    let a: AddedDto = serde_json::from_value(call(&mut c, "add", json!({"source": "https://dl.example.com/a.iso"})).await.unwrap()).unwrap();
    assert_eq!(a.kind, "direct");
    // base64 .torrent bytes ("d3:foo3:bare" is not a valid torrent but the mock accepts any bytes)
    let a: AddedDto = serde_json::from_value(call(&mut c, "add", json!({"torrent_base64": "ZDM6Zm9vMzpiYXJl"})).await.unwrap()).unwrap();
    assert!(a.name.contains("file-12-bytes"), "{}", a.name);
    // A .torrent path is read by the server.
    let f = rig.dir.path().join("a.torrent");
    std::fs::write(&f, b"0123456789").unwrap();
    let a: AddedDto = serde_json::from_value(call(&mut c, "add", json!({"torrent_path": f.to_str().unwrap()})).await.unwrap()).unwrap();
    assert!(a.name.contains("file-10-bytes"));
    for bad in [
        json!({}),
        json!({"magnet": "magnet:?xt=a", "url": "https://x/y"}),
        json!({"source": "relative.torrent"}),
        json!({"source": "ftp://x/y"}),
        json!({"torrent_path": "/nonexistent/file.torrent"}),
        json!({"torrent_path": "/tmp"}),
        json!({"magnet": "magnet:?xt=a", "category": "nope"}),
        json!({"magnet": "magnet:?xt=a", "sha256": "ab"}),
        json!({"magnet": "magnet:?xt=a", "rule": "no-such-rule"}),
        json!({"magnet": "magnet:?xt=a", "peers": ["not-an-addr"]}),
    ] {
        let e = call(&mut c, "add", bad.clone()).await.unwrap_err();
        assert!(matches!(e.code, ErrorCode::InvalidParams | ErrorCode::Invalid), "{bad}: {e}");
    }
}

#[tokio::test]
async fn peer_exchange_is_set_per_private_tracker_and_needs_permission_full() {
    let mut private = row(0xaa, "Alpha", "seeding");
    private.private = true;
    private.tracker_host = "tracker.example.org".into();
    let public = row(0xbb, "Beta", "seeding");
    let rig = Rig::with(Permission::Full, ServerOptions::default(), vec![private, public]).await;
    let mut c = rig.client("claude").await;
    let t: TrackersDto = serde_json::from_value(call(&mut c, "trackers", json!({})).await.unwrap()).unwrap();
    let g = t.groups.iter().find(|g| g.id == "example.org").unwrap();
    assert!((g.private, g.allow_pex) == (true, false), "off by default: {g:?}");
    assert!(!t.groups.iter().find(|g| g.id == "test").is_some_and(|g| g.private), "the public tracker has no setting");
    assert!(t.pex_enabled, "the master switch is on by default");

    let v = call(&mut c, "set_tracker_pex", json!({"id": "example.org", "allow": true})).await.unwrap();
    assert_eq!((v["id"].as_str(), v["allow_pex"].as_bool()), (Some("example.org"), Some(true)));
    let text = std::fs::read_to_string(rig.state_dir().join("trackers.toml")).unwrap();
    assert!(text.contains("pex_trackers") && text.contains("example.org"), "{text}");
    let t: TrackersDto = serde_json::from_value(call(&mut c, "trackers", json!({})).await.unwrap()).unwrap();
    assert!(t.groups.iter().find(|g| g.id == "example.org").unwrap().allow_pex);
    call(&mut c, "set_tracker_pex", json!({"id": "example.org", "allow": false})).await.unwrap();
    let t: TrackersDto = serde_json::from_value(call(&mut c, "trackers", json!({})).await.unwrap()).unwrap();
    assert!(!t.groups.iter().find(|g| g.id == "example.org").unwrap().allow_pex);
    // Only private trackers have the setting.
    for id in ["test", "public", "nope.example", "other-private"] {
        assert_eq!(call(&mut c, "set_tracker_pex", json!({"id": id, "allow": true})).await.unwrap_err().code, ErrorCode::InvalidParams, "{id}");
    }
    // `control` is not enough.
    let rig = Rig::new(Permission::Control).await;
    let mut c = rig.client("claude").await;
    assert_eq!(call(&mut c, "set_tracker_pex", json!({"id": "example.org", "allow": true})).await.unwrap_err().code, ErrorCode::PermissionDenied);
}

#[tokio::test]
async fn a_favorites_shared_caps_are_set_and_saved_in_trackers_toml() {
    let rig = Rig::new(Permission::Control).await;
    std::fs::write(rig.state_dir().join("trackers.toml"), "version = 1\n\n[[tracker]]\nid = \"tl\"\nname = \"TL\"\nurls = [\"tracker.example.org\"]\n").unwrap();
    let mut c = rig.client("claude").await;
    let v = call(&mut c, "set_tracker_limits", json!({"id": "tl", "down_limit": 5_000_000, "up_limit": 250_000})).await.unwrap();
    assert_eq!((v["down_limit"].as_u64(), v["up_limit"].as_u64()), (Some(5_000_000), Some(250_000)));
    // Omitted fields stay, 0 clears.
    let v = call(&mut c, "set_tracker_limits", json!({"id": "tl", "down_limit": 0})).await.unwrap();
    assert_eq!((v["down_limit"].as_u64(), v["up_limit"].as_u64()), (None, Some(250_000)));
    let text = std::fs::read_to_string(rig.state_dir().join("trackers.toml")).unwrap();
    assert!(text.contains("up_limit = 250000") && !text.contains("down_limit"), "{text}");
    let t: TrackersDto = serde_json::from_value(call(&mut c, "trackers", json!({})).await.unwrap()).unwrap();
    assert_eq!((t.profiles[0].down_limit, t.profiles[0].up_limit), (None, Some(250_000)));
    // Only favorites have caps; nothing to change is an error; so is a limit out of range.
    assert_eq!(call(&mut c, "set_tracker_limits", json!({"id": "nope", "up_limit": 1})).await.unwrap_err().code, ErrorCode::InvalidParams);
    assert_eq!(call(&mut c, "set_tracker_limits", json!({"id": "tl"})).await.unwrap_err().code, ErrorCode::InvalidParams);
    assert_eq!(call(&mut c, "set_tracker_limits", json!({"id": "tl", "up_limit": u64::MAX})).await.unwrap_err().code, ErrorCode::InvalidParams);
}

#[tokio::test]
async fn limits_are_applied_and_persisted() {
    let rig = Rig::new(Permission::Control).await;
    let mut c = rig.client("claude").await;
    let l: LimitsDto = serde_json::from_value(call(&mut c, "set_limits", json!({"down_limit": 5_000_000, "up_limit": 1_000_000, "alt_speed": true})).await.unwrap()).unwrap();
    assert_eq!((l.down_limit, l.up_limit, l.alt_active), (Some(5_000_000), Some(1_000_000), true));
    assert_eq!(call(&mut c, "set_limits", json!({})).await.unwrap_err().code, ErrorCode::InvalidParams);
    assert_eq!(call(&mut c, "set_limits", json!({"down_limit": u64::MAX})).await.unwrap_err().code, ErrorCode::InvalidParams);
    let cfg = seedwell_state::DocStore::<seedwell_state::Config>::new(rig.state_dir()).load().value;
    assert_eq!(cfg.transfers.download_limit, 5_000_000);
    assert!(cfg.transfers.alt.enabled);
    // Status shows them.
    let s: StatusDto = serde_json::from_value(call(&mut c, "status", json!({})).await.unwrap()).unwrap();
    assert_eq!(s.limits.down_limit, Some(5_000_000));
}

#[tokio::test]
async fn settings_get_set_full_only_and_validated() {
    let rig = Rig::new(Permission::Full).await;
    let mut c = rig.client("claude").await;
    let g: SettingsDto = serde_json::from_value(call(&mut c, "settings_get", json!({"keys": ["transfers.max_active_downloads"]})).await.unwrap()).unwrap();
    assert_eq!(g.settings["transfers.max_active_downloads"], 3);
    let s: SettingsDto = serde_json::from_value(call(&mut c, "settings_set", json!({"changes": {"transfers.max_active_downloads": 7}})).await.unwrap()).unwrap();
    assert_eq!(s.changed, vec!["transfers.max_active_downloads"]);
    let cfg = seedwell_state::DocStore::<seedwell_state::Config>::new(rig.state_dir()).load().value;
    assert_eq!(cfg.transfers.max_active_downloads, 7);
    let e = call(&mut c, "settings_set", json!({"changes": {"transfers.max_active_downloads": 0}})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Invalid);
    assert!(e.message.contains("max_active_downloads"));
    let e = call(&mut c, "settings_set", json!({"changes": {"agents.permission": "full"}})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidParams);
    let cfg = seedwell_state::DocStore::<seedwell_state::Config>::new(rig.state_dir()).load().value;
    assert_eq!(cfg.agents.permission, seedwell_state::config::Permission::Off, "an agent cannot change its own permission");
}

#[tokio::test]
async fn activity_log_records_who_and_hides_secrets() {
    let rig = Rig::new(Permission::Full).await;
    let mut c = rig.client("claude").await;
    call(&mut c, "list", json!({})).await.unwrap();
    call(&mut c, "add", json!({"magnet": "magnet:?xt=urn:btih:abcdef&dn=Thing&tr=https%3A%2F%2Ft.org%2Fannounce%3Fpasskey%3DSECRETKEY"})).await.unwrap();
    call(&mut c, "pause", json!({"ids": ["aaaaaa", "bbbbbb"]})).await.unwrap();
    let _ = call(&mut c, "set_category", json!({"ids": ["aaaaaa"], "category": "nope"})).await;
    rig.perm.set(Permission::ReadOnly);
    let _ = call(&mut c, "resume", json!({"ids": ["aaaaaa"]})).await;

    let log = rig.server.activity().recent(50);
    assert!(log.iter().all(|e| e.client == "claude"));
    assert!(!log.iter().any(|e| e.method == "list" || e.method == "hello"), "reads are not logged: {log:?}");
    let methods: Vec<_> = log.iter().rev().map(|e| (e.method.as_str(), e.outcome.as_str())).collect();
    assert_eq!(methods, vec![("add", "ok"), ("pause", "ok"), ("set_category", "error: invalid_params"), ("resume", "denied")]);
    let text = serde_json::to_string(&log).unwrap();
    assert!(!text.contains("SECRETKEY") && !text.contains("passkey"), "{text}");
    assert!(text.contains("pause 2 transfers") || text.contains("paused Alpha"), "{text}");

    rig.perm.set(Permission::Full);
    let via: Value = call(&mut c, "activity", json!({"limit": 2})).await.unwrap();
    assert_eq!(via["entries"].as_array().unwrap().len(), 2);
}

/// An agent's `chat watch --unread` holds its place alone: a second open watch for it is refused (two would take
/// messages from each other), and a watch that went away (its connection closed) never blocks the next one.
#[tokio::test]
async fn a_hold_is_refused_while_another_open_connection_has_it_and_freed_when_that_closes() {
    let rig = Rig::new(Permission::ReadOnly).await;
    let place = json!({"kinds": ["chat.message"], "hold": "seedwell\u{1f}C\u{1f}general"});
    let mut first = rig.client("watch-a").await;
    assert_eq!(call(&mut first, "events_subscribe", place.clone()).await.unwrap()["subscribed"], true);
    assert_eq!(call(&mut first, "events_subscribe", place.clone()).await.unwrap()["subscribed"], true, "the same connection again: fine");
    let mut second = rig.client("watch-b").await;
    let e = call(&mut second, "events_subscribe", place.clone()).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Duplicate);
    assert_eq!(e.data.as_ref().and_then(|d| d["client"].as_str()), Some("watch-a"));
    // Another place, or none, is not held.
    assert!(call(&mut second, "events_subscribe", json!({"kinds": ["chat.message"], "hold": "other\u{1f}C\u{1f}general"})).await.is_ok());
    let mut third = rig.client("watch-c").await;
    assert!(call(&mut third, "events_subscribe", json!({"kinds": ["chat.message"]})).await.is_ok());
    // The first one dies: its place is free at once.
    drop(first);
    let started = std::time::Instant::now();
    loop {
        match call(&mut third, "events_subscribe", place.clone()).await {
            Ok(_) => break,
            Err(e) => {
                assert_eq!(e.code, ErrorCode::Duplicate);
                assert!(started.elapsed() < Duration::from_secs(5), "the closed connection's hold was never freed");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
    // Unsubscribing lets go too.
    call(&mut third, "events_unsubscribe", json!({})).await.unwrap();
    assert!(call(&mut second, "events_subscribe", place).await.is_ok());
}

#[tokio::test]
async fn events_push_poll_and_filter() {
    let rig = Rig::new(Permission::ReadOnly).await;
    let mut c = rig.client("watcher").await;
    let sub = call(&mut c, "events_subscribe", json!({"kinds": ["finished", "error"]})).await.unwrap();
    assert_eq!(sub["subscribed"], true);
    rig.mock.emit("added", "ignored");
    rig.mock.emit("finished", "Alpha");
    let e = c.next_event(Duration::from_secs(3)).await.unwrap().expect("an event");
    assert_eq!((e.kind.as_str(), e.name.as_deref()), ("finished", Some("Alpha")));
    assert!(e.seq >= 2 && e.at > 0);
    assert!(c.next_event(Duration::from_millis(200)).await.unwrap().is_none(), "filtered kinds are not pushed");

    // Polling sees everything, in order, with a cursor.
    let mut p = rig.client("poller").await;
    let all: EventsDto = serde_json::from_value(call(&mut p, "events", json!({})).await.unwrap()).unwrap();
    assert_eq!(all.events.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(), vec!["added", "finished"]);
    let again: EventsDto = serde_json::from_value(call(&mut p, "events", json!({"since": all.cursor})).await.unwrap()).unwrap();
    assert!(again.events.is_empty() && again.cursor == all.cursor);
    rig.mock.emit("error", "X");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let newer: EventsDto = serde_json::from_value(call(&mut p, "events", json!({"since": all.cursor, "kinds": ["error"]})).await.unwrap()).unwrap();
    assert_eq!(newer.events.len(), 1);

    let pushed = c.next_event(Duration::from_secs(2)).await.unwrap().expect("the error event was pushed too");
    assert_eq!(pushed.kind, "error");
    call(&mut c, "events_unsubscribe", json!({})).await.unwrap();
    rig.mock.emit("finished", "Beta");
    assert!(c.next_event(Duration::from_millis(300)).await.unwrap().is_none());
}

#[tokio::test]
async fn wait_for_returns_when_done_or_times_out() {
    let rig = Rig::new(Permission::ReadOnly).await;
    let mut c = rig.client("waiter").await;
    // Already seeding: immediate.
    let w: WaitDto = serde_json::from_value(call(&mut c, "wait_for", json!({"ids": ["bbbbbb"]})).await.unwrap()).unwrap();
    assert!(w.done && !w.timed_out);
    // Alpha finishes after a moment.
    let mock = rig.mock.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(700)).await;
        mock.set_state(0xaa, "seeding", Some(1_700_000_100));
    });
    let t = std::time::Instant::now();
    let w: WaitDto = serde_json::from_value(call(&mut c, "wait_for", json!({"ids": ["aaaaaa"], "timeout_secs": 10})).await.unwrap()).unwrap();
    assert!(w.done && t.elapsed() < Duration::from_secs(5));
    // A transfer that never finishes times out.
    let rig2 = Rig::new(Permission::ReadOnly).await;
    let mut c2 = rig2.client("waiter").await;
    let w: WaitDto = serde_json::from_value(call(&mut c2, "wait_for", json!({"ids": ["aaaaaa"], "timeout_secs": 1})).await.unwrap()).unwrap();
    assert!(!w.done && w.timed_out);
}

#[tokio::test]
async fn rate_limit_per_connection() {
    let opts = ServerOptions { rate_per_sec: 5, burst: 5, ..Default::default() };
    let rig = Rig::with(Permission::ReadOnly, opts, vec![]).await;
    let mut c = rig.client("fast").await;
    let mut limited = None;
    for _ in 0..20 {
        if let Err(e) = call(&mut c, "ping", json!({})).await {
            limited = Some(e);
            break;
        }
    }
    let e = limited.expect("rate limit reached");
    assert_eq!(e.code, ErrorCode::RateLimited);
    assert!(e.data.unwrap()["retry_after_ms"].as_u64().unwrap() > 0);
    // A second connection has its own bucket.
    let mut other = rig.client("other").await;
    assert!(call(&mut other, "ping", json!({})).await.is_ok());
    // And the first recovers.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(call(&mut c, "ping", json!({})).await.is_ok());
}

#[tokio::test]
async fn max_connections_is_enforced() {
    let rig = Rig::new(Permission::ReadOnly).await;
    let mut held = Vec::new();
    for i in 0..8 {
        held.push(rig.client(&format!("c{i}")).await);
    }
    let e = seedwell_control::Client::connect(rig.path(), "ninth").await.err().unwrap();
    assert_eq!(api(e).code, ErrorCode::TooManyConnections);
    assert!(rig.server.connections() <= 8);
    drop(held.pop());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(seedwell_control::Client::connect(rig.path(), "ninth").await.is_ok());
}

#[tokio::test]
async fn size_caps_and_garbage() {
    let opts = ServerOptions { max_line_bytes: 64 * 1024, prehello_line_bytes: 512, ..Default::default() };
    let rig = Rig::with(Permission::Full, opts, vec![row(0xaa, "Alpha", "downloading")]).await;

    // Before hello only tiny lines are accepted.
    let mut r = Raw::connect(&rig.path()).await;
    r.send(&vec![b'x'; 2000]).await;
    assert_eq!(r.recv().await.unwrap().error.unwrap().code, ErrorCode::RequestTooLarge);
    assert!(r.recv().await.is_none(), "connection closed");

    // After hello, up to the cap; beyond it the connection is closed with an error.
    let mut r = Raw::connect(&rig.path()).await;
    assert!(r.hello("big").await.error.is_none());
    let pad = "a".repeat(30_000);
    r.send(format!("{{\"id\":2,\"method\":\"list\",\"params\":{{\"text\":\"{pad}\"}}}}\n").as_bytes()).await;
    assert!(r.recv().await.unwrap().result.is_some(), "a 30 KB request is fine");
    let mut huge = vec![b'y'; 200 * 1024];
    huge.push(b'\n');
    r.send(&huge).await;
    assert_eq!(r.recv().await.unwrap().error.unwrap().code, ErrorCode::RequestTooLarge);

    // Garbage: errors, not crashes, and the connection survives a few bad lines.
    let mut r = Raw::connect(&rig.path()).await;
    assert!(r.hello("fuzz").await.error.is_none());
    for junk in [&b"not json\n"[..], b"{\n", b"[1,2,3]\n", b"\xff\xfe\xfd\n", b"{\"id\":9}\n", b"null\n", b"{\"id\":1,\"method\":42}\n", b"\n"] {
        r.send(junk).await;
        if junk == b"\n" {
            continue; // blank lines are ignored
        }
        let e = r.recv().await.unwrap().error.expect("an error");
        assert!(matches!(e.code, ErrorCode::ParseError | ErrorCode::InvalidRequest), "{junk:?} -> {e}");
    }
    r.send(b"{\"id\":10,\"method\":\"ping\"}\n").await;
    assert!(r.recv().await.unwrap().result.is_some(), "still alive after garbage");
    // Eight bad lines in a row end the connection.
    for _ in 0..8 {
        r.send(b"garbage\n").await;
    }
    let mut last_closed = false;
    for _ in 0..9 {
        if r.recv().await.is_none() {
            last_closed = true;
            break;
        }
    }
    assert!(last_closed, "connection dropped after repeated garbage");
    // The server is fine.
    assert!(rig.client("after").await.call(&Request::Ping(Empty {})).await.is_ok());
}

#[tokio::test]
async fn many_concurrent_clients() {
    let rows: Vec<_> = (1..=20u8).map(|i| row(i, &format!("T{i}"), if i % 2 == 0 { "seeding" } else { "downloading" })).collect();
    let opts = ServerOptions { max_connections: 8, rate_per_sec: 1000, burst: 1000, ..Default::default() };
    let rig = Rig::with(Permission::Control, opts, rows).await;
    let path = rig.path();
    let mut tasks = Vec::new();
    for n in 0..8 {
        let path = path.clone();
        tasks.push(tokio::spawn(async move {
            let mut c = seedwell_control::Client::connect(&path, &format!("worker-{n}")).await.unwrap();
            for i in 0..60u32 {
                match i % 4 {
                    0 => {
                        let v = c.call(&Request::List(ListParams { filter: ListFilter::Seeding, ..Default::default() })).await.unwrap();
                        assert_eq!(v["total"], 10);
                    }
                    1 => {
                        let v = c.call(&Request::Info(InfoParams { id: id_hex(&[(i % 20 + 1) as u8; 20]), files: Some(false), trackers: Some(false), peers: Some(false), max_files: None, max_peers: None })).await.unwrap();
                        assert_eq!(v["transfer"]["name"], format!("T{}", i % 20 + 1));
                    }
                    2 => {
                        c.call(&Request::SetPriority(SetPriorityParams { ids: vec![id_hex(&[((i + n) % 20 + 1) as u8; 20])], priority: PriorityParam::Low })).await.unwrap();
                    }
                    _ => {
                        let v = c.call(&Request::Status(Empty {})).await.unwrap();
                        assert_eq!(v["total"], 20);
                    }
                }
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    assert!(rig.server.calls() >= 8 * 60);
}

#[tokio::test]
async fn tracker_profiles_and_statistics() {
    use seedwell_state::{Day, StatsBucket, StatsScope};
    let rig = Rig::new(Permission::ReadOnly).await;
    // A real database and a profile file in the state dir.
    let dir = rig.state_dir();
    std::fs::write(dir.join("trackers.toml"), "version = 1\n\n[[tracker]]\nid = \"tl\"\nname = \"Example Tracker\"\nurls = [\"https://tracker.example.org/a/*/announce\"]\n").unwrap();
    let opened = seedwell_state::Store::open(&dir).unwrap();
    let today = Day::from_unix(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64, 0);
    opened.store.record_stats(&StatsScope::Profile("tl".into()), today, &StatsBucket { uploaded: 4_000_000, downloaded: 1_000_000, torrents_completed: 1, ..Default::default() }).unwrap();
    opened.store.record_stats(&StatsScope::Profile("tl".into()), today.minus(3), &StatsBucket { uploaded: 2_000_000, ..Default::default() }).unwrap();
    opened.store.flush_now().unwrap();
    let store: std::sync::Arc<dyn seedwell_control::state::StoreRef> = std::sync::Arc::new(opened.store);
    let rig2 = {
        // A second server on the same state dir, with the store attached.
        let mut other = row(3, "c", "seeding");
        other.tracker_host = "bttracker.debian.org".into();
        let mock = Mock::new(vec![row(1, "a", "seeding"), row(2, "b", "downloading"), other]);
        let (src, perm) = seedwell_control::PermissionSource::shared(Permission::ReadOnly);
        let state = seedwell_control::StateAccess::new(&dir, Some(store));
        let server = seedwell_control::serve_backend(mock.clone(), state, rig.dir.path().join("s2.sock"), src, ServerOptions::default()).await.unwrap();
        (mock, server, perm)
    };
    let mut c = seedwell_control::Client::connect(rig2.1.path(), "stats").await.unwrap();

    let t: TrackersDto = serde_json::from_value(call(&mut c, "trackers", json!({})).await.unwrap()).unwrap();
    assert_eq!(t.profiles.len(), 1);
    assert_eq!(t.profiles[0].id, "tl");
    assert!(t.profiles[0].favorite);
    // Everything no favorite claims is grouped by the registrable domain of its primary host.
    let g: Vec<_> = t.groups.iter().map(|g| (g.id.as_str(), g.name.as_str(), g.transfers, g.favorite)).collect();
    assert_eq!(g, vec![("tracker.test", "Tracker", 2, false), ("debian.org", "Debian", 1, false)]);
    assert_eq!(t.groups[1].urls, vec!["bttracker.debian.org".to_string()]);

    let s: TrackerStatsDto = serde_json::from_value(call(&mut c, "tracker_stats", json!({"tracker": "tl", "days": 7})).await.unwrap()).unwrap();
    assert_eq!(s.series.len(), 7);
    assert_eq!(s.today.uploaded, 4_000_000);
    assert_eq!(s.today.ratio, Some(4.0));
    assert_eq!(s.all_time.uploaded, 6_000_000);
    assert_eq!(s.series.last().unwrap().bucket.uploaded, 4_000_000);
    let all: TrackerStatsDto = serde_json::from_value(call(&mut c, "tracker_stats", json!({})).await.unwrap()).unwrap();
    assert_eq!(all.tracker, "all");
    assert_eq!(all.all_time.uploaded, 6_000_000);
    assert_eq!(call(&mut c, "tracker_stats", json!({"tracker": "nope"})).await.unwrap_err().code, ErrorCode::NotFound);
    // Without a database the answer says so instead of failing oddly.
    let mut c0 = rig.client("nodb").await;
    assert_eq!(call(&mut c0, "tracker_stats", json!({})).await.unwrap_err().code, ErrorCode::Unsupported);
}

#[tokio::test]
async fn tracker_log_is_read_only_and_serves_the_masked_lines() {
    let rig = Rig::new(Permission::ReadOnly).await;
    let logs = rig.state_dir().join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    let line = |ts: u64, ev: &str, err: bool| {
        let resp = if err { r#","response":{"fields":{},"error":"timeout"}"# } else { r#","response":{"status":200,"fields":{"interval":"1800"}}"# };
        format!(r#"{{"v":1,"ts_ms":{ts},"kind":"announce","torrent":"aabbccddeeff00112233445566778899aabbccdd","id":"aabbccdd","title":"Ubuntu","tracker":"https://t.example/announce?passkey=••••••","host":"t.example","transport":"https","event":"{ev}"{resp}}}"#)
    };
    std::fs::write(logs.join("trackers.log"), format!("{}\n{}\n{}\n", line(1000, "started", false), line(2000, "regular", true), line(3000, "regular", false))).unwrap();
    let mut c = rig.client("log").await;
    let v = call(&mut c, "tracker_log", json!({})).await.unwrap();
    assert_eq!(v["entries"].as_array().unwrap().len(), 3);
    assert_eq!(v["enabled"], false, "the setting, not the file");
    assert!(std::path::Path::new(v["path"].as_str().unwrap()).ends_with(std::path::Path::new("logs").join("trackers.log")));
    let e = call(&mut c, "tracker_log", json!({"errors_only": true})).await.unwrap();
    assert_eq!(e["entries"].as_array().unwrap().len(), 1);
    let f = call(&mut c, "tracker_log", json!({"since_ms": 2000, "tracker": "t.example", "torrent": "aabb", "limit": 5})).await.unwrap();
    assert_eq!(f["entries"].as_array().unwrap().len(), 1);
    assert_eq!(f["entries"][0]["ts_ms"], 3000);
    let n = call(&mut c, "tracker_log", json!({"event": "started", "limit": 1})).await.unwrap();
    assert_eq!(n["entries"].as_array().unwrap().len(), 1);
    // no secret can come out of the log, because none is in it; and no log is just an empty answer
    std::fs::remove_dir_all(&logs).unwrap();
    assert_eq!(call(&mut c, "tracker_log", json!({})).await.unwrap()["entries"].as_array().unwrap().len(), 0);
    // the method is allowed at read_only (the permission table test covers the other levels)
    assert!(seedwell_control::proto::Method::from_name("tracker_log").is_some());
}

#[tokio::test]
async fn rules_are_listed() {
    let rig = Rig::new(Permission::ReadOnly).await;
    std::fs::write(rig.state_dir().join("rules.toml"), "version = 1\n\n[default]\npriority = \"normal\"\n\n[[rule]]\nid = \"tz\"\nname = \"Z\"\nmatch = { private = true }\npriority = \"high\"\n").unwrap();
    let mut c = rig.client("r").await;
    let v = call(&mut c, "rules", json!({})).await.unwrap();
    assert_eq!(v["rule"][0]["id"], "tz");
    assert!(v.get("default").is_some());
}

#[tokio::test]
async fn socket_file_goes_away_with_the_server() {
    let rig = Rig::new(Permission::ReadOnly).await;
    let path = rig.path();
    // A socket file on Unix; on Windows the address names a pipe, which has no file.
    assert_eq!(path.exists(), cfg!(unix));
    let Rig { server, dir, .. } = rig;
    server.shutdown().await;
    assert!(!path.exists());
    assert!(seedwell_control::Client::connect(&path, "late").await.is_err());
    drop(dir);
}

/// A Unix-style absolute test path made absolute on this system: unchanged on Unix, a drive letter in front on Windows.
fn abs(p: &str) -> String {
    if cfg!(windows) { format!("C:{p}") } else { p.to_string() }
}

#[tokio::test]
async fn save_path_needs_full_and_never_targets_sensitive_folders() {
    let rig = Rig::new(Permission::Full).await;
    let mut c = rig.client("claude").await;
    let ok = call(&mut c, "add", json!({"source": "magnet:?xt=urn:btih:abcdef", "save_path": abs("/tmp/x")})).await;
    assert!(ok.is_ok(), "{ok:?}");
    let e = call(&mut c, "add", json!({"source": "magnet:?xt=urn:btih:abcdef", "save_path": "relative/dir"})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidParams, "{e}");
    // The system's own sensitive folders (a folder below each) and the settings folder of the user.
    let mut bad: Vec<String> = ["~/.ssh", "~"].map(String::from).into();
    bad.extend(seedwell_platform::dirs::sensitive_dirs().iter().map(|d| d.join("sub").display().to_string()));
    for bad in bad {
        let e = call(&mut c, "add", json!({"source": "magnet:?xt=urn:btih:abcdef", "save_path": bad})).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::Invalid, "{bad}: {e}");
    }
}


// ---- smart add and moving (SPEC 7A.5, 7A.6) ----------------------------------------------------

#[tokio::test]
async fn a_held_add_carries_needs_choice_and_the_structure() {
    let rig = Rig::new(Permission::Control).await;
    let mut c = rig.client("claude").await;
    let v = call(&mut c, "add", json!({"magnet": "magnet:?xt=urn:btih:abcdef&dn=held"})).await.unwrap();
    let a: AddedDto = serde_json::from_value(v).unwrap();
    assert!(a.needs_choice);
    let ch = a.choice.expect("structure");
    assert_eq!(ch.groups[0].items.len(), 2);
    assert!(!ch.groups[0].label.contains('\u{202e}'), "labels come from the torrent and are cleaned: {:?}", ch.groups[0].label);
    // A normal add says nothing about choices.
    let v = call(&mut c, "add", json!({"magnet": "magnet:?xt=urn:btih:abcdef&dn=plain"})).await.unwrap();
    assert!(v.get("needs_choice").is_none() && v.get("choice").is_none(), "{v}");
    // The held transfer is listed under its own state and filter.
    let l: ListDto = serde_json::from_value(call(&mut c, "list", json!({"filter": "awaiting-choice"})).await.unwrap()).unwrap();
    assert_eq!(l.total, 1);
    assert_eq!(l.transfers[0].state, "awaiting-choice");
}

#[tokio::test]
async fn an_add_reports_the_grace_period_and_now_skips_it() {
    let rig = Rig::new(Permission::Control).await;
    let mut c = rig.client("claude").await;
    let v = call(&mut c, "add", json!({"magnet": "magnet:?xt=urn:btih:abcdef&dn=graceful"})).await.unwrap();
    let a: AddedDto = serde_json::from_value(v).unwrap();
    let p = a.pending.expect("pending with its deadline");
    assert_eq!((p.starts_in_secs, p.starts_at_ms, p.paused), (10, 1_700_000_010_000, false));
    assert!(!a.needs_choice);
    // The row says so too, and `list pending` finds it.
    let l: ListDto = serde_json::from_value(call(&mut c, "list", json!({"filter": "pending"})).await.unwrap()).unwrap();
    assert_eq!(l.total, 1);
    assert_eq!(l.transfers[0].state, "pending");
    assert_eq!(l.transfers[0].pending.map(|p| p.starts_in_secs), Some(10));
    // `now` skips the wait; a plain add carries no pending at all.
    let v = call(&mut c, "add", json!({"magnet": "magnet:?xt=urn:btih:abcdee&dn=graceful-now", "now": true})).await.unwrap();
    assert!(v.get("pending").is_none(), "{v}");
    let v = call(&mut c, "add", json!({"magnet": "magnet:?xt=urn:btih:abcdef&dn=plain"})).await.unwrap();
    assert!(v.get("pending").is_none(), "{v}");
}

#[tokio::test]
async fn choose_files_validates_and_maps_to_priorities() {
    let rig = Rig::new(Permission::Control).await;
    let mut c = rig.client("claude").await;
    // The mock has 3 files.
    call(&mut c, "choose_files", json!({"id": "aaaaaa", "files": [0, 2]})).await.unwrap();
    call(&mut c, "choose_files", json!({"id": "aaaaaa", "skip": [1]})).await.unwrap();
    call(&mut c, "choose_files", json!({"id": "aaaaaa", "accept_default": true})).await.unwrap();
    let calls = rig.mock.calls();
    assert_eq!(calls[0], "choose normal,skip,normal");
    assert_eq!(calls[1], "choose normal,skip,normal");
    assert_eq!(calls[2], "choose default");
    for bad in [json!({"id": "aaaaaa"}), json!({"id": "aaaaaa", "files": [0], "skip": [1]}), json!({"id": "aaaaaa", "files": [9]})] {
        assert_eq!(call(&mut c, "choose_files", bad).await.unwrap_err().code, ErrorCode::InvalidParams);
    }
    call(&mut c, "cancel_choice", json!({"id": "aaaaaa"})).await.unwrap();
    assert!(rig.mock.calls().last().unwrap().starts_with("cancel_choice"));
    let ch: ChoiceDto = serde_json::from_value(call(&mut c, "choice", json!({"id": "aaaaaa"})).await.unwrap()).unwrap();
    assert!(ch.awaiting);
}

#[tokio::test]
async fn move_needs_full_and_refuses_sensitive_folders() {
    let rig = Rig::new(Permission::Control).await;
    let mut c = rig.client("claude").await;
    let e = call(&mut c, "move", json!({"ids": ["aaaaaa"], "path": abs("/Volumes/Media/Done")})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    assert_eq!(e.data.unwrap()["required"], "full");
    // Reading what is out of place and cancelling moves are not that sensitive.
    let m: MoveProposalDto = serde_json::from_value(call(&mut c, "location_moves", json!({})).await.unwrap()).unwrap();
    assert_eq!(m.items.len(), 1);
    call(&mut c, "cancel_move", json!({"ids": ["aaaaaa"]})).await.unwrap();

    let rig = Rig::new(Permission::Full).await;
    let mut c = rig.client("claude").await;
    let mut bad: Vec<String> = ["relative/dir"].map(String::from).into();
    bad.push(abs("/a/../b"));
    bad.extend(seedwell_platform::dirs::sensitive_dirs().iter().map(|d| d.join("x").display().to_string()));
    for bad in bad {
        let e = call(&mut c, "move", json!({"ids": ["aaaaaa"], "path": bad})).await.unwrap_err();
        assert!(matches!(e.code, ErrorCode::Invalid | ErrorCode::InvalidParams), "{bad}: {e}");
    }
    if let Some(home) = std::env::var_os("HOME") {
        let hidden = std::path::Path::new(&home).join(".ssh");
        let e = call(&mut c, "move", json!({"ids": ["aaaaaa"], "path": hidden.display().to_string()})).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::Invalid);
    }
    assert!(rig.mock.calls().is_empty(), "nothing reached the backend");
    let r: MoveReportDto = serde_json::from_value(call(&mut c, "move", json!({"ids": ["aaaaaa"], "path": abs("/Volumes/Media/Done")})).await.unwrap()).unwrap();
    assert_eq!(r.queued.len(), 1);
    assert_eq!(rig.mock.calls(), [format!("move 1 to Some({:?})", abs("/Volumes/Media/Done"))]);
    // Without a path: where the settings say.
    call(&mut c, "move", json!({"ids": ["aaaaaa"]})).await.unwrap();
    assert_eq!(rig.mock.calls()[1], "move 1 to None");
}

#[tokio::test]
async fn stream_url_and_stop_need_control_and_are_logged() {
    let rig = Rig::new(Permission::ReadOnly).await;
    let mut c = rig.client("ro").await;
    let e = call(&mut c, "stream_url", json!({"id": "aaaaaa"})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);

    let rig = Rig::new(Permission::Control).await;
    let mut c = rig.client("claude").await;
    let v = call(&mut c, "stream_url", json!({"id": "aaaaaa", "file": 3})).await.unwrap();
    let i: StreamInfoDto = serde_json::from_value(v).unwrap();
    assert_eq!(i.url.as_deref(), Some("http://127.0.0.1:5/tok/movie.mkv"));
    assert_eq!(i.file, 3);
    assert!(i.url.unwrap().starts_with("http://127.0.0.1:"), "loopback only");
    let v = call(&mut c, "stop_stream", json!({"token": "tok"})).await.unwrap();
    assert_eq!(v["closed"], true);
    let v = call(&mut c, "stop_stream", json!({"token": "other"})).await.unwrap();
    assert_eq!(v["closed"], false);
    // Unknown fields are refused like everywhere else.
    assert!(Request::decode("stream_url", json!({"id": "aaaaaa", "url": "x"})).is_err());
}

#[tokio::test]
async fn debug_methods_answer_at_read_only_and_never_leak_a_secret() {
    let rig = Rig::new(Permission::ReadOnly).await;
    let mut c = rig.client("claude").await;
    let t: DebugTrackersDto = serde_json::from_value(call(&mut c, "debug_trackers", json!({})).await.unwrap()).unwrap();
    assert!(t.online && !t.transfers.is_empty());
    let tr = &t.transfers[0].trackers[0];
    assert!(tr.url.contains("t.example.org") && !tr.url.contains("0123456789abcdef"), "{}", tr.url);
    assert!(!tr.next_reason.is_empty());
    let one = call(&mut c, "debug_trackers", json!({"id": "aaaaaa", "tracker": "example.org"})).await.unwrap();
    assert_eq!(one["transfers"].as_array().unwrap().len(), 1);
    let none = call(&mut c, "debug_trackers", json!({"id": "aaaaaa", "tracker": "nowhere.test"})).await.unwrap();
    assert!(none["transfers"].as_array().unwrap().is_empty());
    let p: DebugPeersDto = serde_json::from_value(call(&mut c, "debug_peers", json!({"id": "aaaaaa", "redact": true})).await.unwrap()).unwrap();
    assert_eq!(p.peers.len(), 150);
    assert!(p.peers[0].addr.ends_with(".x:6881"), "{}", p.peers[0].addr);
    let plain: DebugPeersDto = serde_json::from_value(call(&mut c, "debug_peers", json!({"id": "aaaaaa"})).await.unwrap()).unwrap();
    assert_eq!(plain.peers[0].addr, "10.0.0.0:6881");
    // What each peer asked of us reaches `debug peers` (a peer that never asked shows no age).
    let x = &plain.peers[5];
    assert_eq!((x.requests_received, x.blocks_served, x.requests_rejected, x.last_request_secs), (15, 10, 5, Some(5)));
    assert_eq!(plain.peers[0].last_request_secs, None);
    let perf: DebugPerfDto = serde_json::from_value(call(&mut c, "debug_perf", json!({})).await.unwrap()).unwrap();
    assert_eq!(perf.torrent_count, 2);
    assert!(perf.process.pid > 0);
    let h: DebugHealthDto = serde_json::from_value(call(&mut c, "debug_health", json!({})).await.unwrap()).unwrap();
    assert!(h.summary.len() > 3);
    for (m, p) in [("debug_trackers", json!({})), ("debug_peers", json!({"id": "aaaaaa"})), ("debug_perf", json!({})), ("debug_health", json!({}))] {
        let v = call(&mut c, m, p).await.unwrap().to_string();
        assert!(!v.contains("SECRETKEY") && !v.contains("0123456789abcdef"), "{m}: {v}");
    }
    assert_eq!(call(&mut c, "debug_peers", json!({"id": "dddddd"})).await.unwrap_err().code, ErrorCode::NotFound);
}

/// A stand-in for the app's updater: it refuses unless "on", and remembers what it was asked.
struct FakeBuilds {
    on: std::sync::atomic::AtomicBool,
    asked: std::sync::Mutex<Vec<String>>,
}

impl FakeBuilds {
    fn new(on: bool) -> std::sync::Arc<FakeBuilds> {
        std::sync::Arc::new(FakeBuilds { on: on.into(), asked: Default::default() })
    }

    fn on(&self) -> bool {
        self.on.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl seedwell_control::Builds for FakeBuilds {
    fn status(&self) -> UpdateStatusDto {
        UpdateStatusDto { version: "0.1.10.3".into(), development: true, dev_builds: self.on(), status: "fine".into(), ..Default::default() }
    }
    fn install(&self, zip: &std::path::Path, sha256: Option<&str>) -> Result<String, String> {
        if !self.on() {
            return Err("development builds are off".into());
        }
        self.asked.lock().unwrap().push(format!("{} {sha256:?}", zip.display()));
        Ok("Installing".into())
    }
    fn watch(&self, folder: Option<&std::path::Path>) -> Result<String, String> {
        self.asked.lock().unwrap().push(format!("watch {folder:?}"));
        Ok("Watching".into())
    }
    fn set_dev_builds(&self, on: bool) -> Result<String, String> {
        self.asked.lock().unwrap().push(format!("dev_builds {on}"));
        self.on.store(on, std::sync::atomic::Ordering::SeqCst);
        Ok(if on { "Development builds are allowed now" } else { "Development builds are off" }.into())
    }
    fn update_now(&self) -> Result<String, String> {
        self.asked.lock().unwrap().push("update now".into());
        Ok("Installing Seedwell 0.1.11".into())
    }
    fn restart(&self) -> Result<RestartDto, String> {
        self.asked.lock().unwrap().push("restart".into());
        Ok(RestartDto { note: "Restarting Seedwell".into(), ..Default::default() })
    }
}

#[tokio::test]
async fn update_calls_reach_the_apps_updater_and_a_daemon_says_it_has_none() {
    let rig = Rig::new(Permission::Control).await;
    let mut c = rig.client("seedwell-cli").await;
    let e = call(&mut c, "update.status", json!({})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Unsupported, "{e}");

    for on in [false, true] {
        let fake = FakeBuilds::new(on);
        let opts = ServerOptions::default();
        opts.builds.set(fake.clone());
        let rig = Rig::with(Permission::Control, opts, vec![]).await;
        let mut c = rig.client("seedwell-cli").await;
        let s: UpdateStatusDto = serde_json::from_value(call(&mut c, "update.status", json!({})).await.unwrap()).unwrap();
        assert_eq!((s.version.as_str(), s.dev_builds), ("0.1.10.3", on));
        assert_eq!(call(&mut c, "update.install", json!({"path": "relative.zip"})).await.unwrap_err().code, ErrorCode::InvalidParams);
        // Absolute as this system writes it ("/b" has no drive on Windows: it is not absolute there).
        let (up, zip) = if cfg!(windows) { (r"C:\a\..\b.zip", r"C:\b\Seedwell-0.1.10.4.zip") } else { ("/a/../b.zip", "/b/Seedwell-0.1.10.4.zip") };
        assert_eq!(call(&mut c, "update.install", json!({"path": up})).await.unwrap_err().code, ErrorCode::InvalidParams);
        let r = call(&mut c, "update.install", json!({"path": zip, "sha256": " AB "})).await;
        if on {
            let s: UpdateStatusDto = serde_json::from_value(r.unwrap()).unwrap();
            assert_eq!(s.note, "Installing");
            assert_eq!(*fake.asked.lock().unwrap(), [format!("{zip} Some(\"AB\")")]);
        } else {
            let e = r.unwrap_err();
            assert_eq!((e.code, e.message.as_str()), (ErrorCode::Invalid, "development builds are off"));
        }
    }
    // Read-only agents may look, not install.
    let opts = ServerOptions::default();
    opts.builds.set(FakeBuilds::new(true));
    let rig = Rig::with(Permission::ReadOnly, opts, vec![]).await;
    let mut c = rig.client("seedwell-cli").await;
    assert!(call(&mut c, "update.status", json!({})).await.is_ok());
    assert_eq!(call(&mut c, "update.watch", json!({"folder": "/b"})).await.unwrap_err().code, ErrorCode::PermissionDenied);
}

/// `update.dev_builds` is the "Allow development builds" switch for agents: at full only, through the app's updater
/// (which does what the Settings switch does), and in the activity log.
#[tokio::test]
async fn development_builds_are_switched_at_full_and_logged() {
    // Below full: refused, and the switch stays as it is.
    for level in [Permission::ReadOnly, Permission::Control] {
        let fake = FakeBuilds::new(false);
        let opts = ServerOptions::default();
        opts.builds.set(fake.clone());
        let rig = Rig::with(level, opts, vec![]).await;
        let mut c = rig.client("claude").await;
        let e = call(&mut c, "update.dev_builds", json!({"on": true})).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::PermissionDenied, "{level:?}");
        assert!(!fake.on() && fake.asked.lock().unwrap().is_empty());
    }
    // A daemon has no updater.
    let rig = Rig::new(Permission::Full).await;
    let mut c = rig.client("claude").await;
    assert_eq!(call(&mut c, "update.dev_builds", json!({"on": true})).await.unwrap_err().code, ErrorCode::Unsupported);

    let fake = FakeBuilds::new(false);
    let opts = ServerOptions::default();
    opts.builds.set(fake.clone());
    let rig = Rig::with(Permission::Full, opts, vec![]).await;
    let mut c = rig.client("claude").await;
    assert!(Request::decode("update.dev_builds", json!({})).is_err(), "`on` is required");
    assert!(Request::decode("update.dev_builds", json!({"on": "yes"})).is_err());
    let zip = if cfg!(windows) { r"C:\b\Seedwell-0.1.10.4.zip" } else { "/b/Seedwell-0.1.10.4.zip" };
    assert_eq!(call(&mut c, "update.install", json!({"path": zip})).await.unwrap_err().code, ErrorCode::Invalid, "off: no build");
    let s: UpdateStatusDto = serde_json::from_value(call(&mut c, "update.dev_builds", json!({"on": true})).await.unwrap()).unwrap();
    assert!(s.dev_builds && fake.on(), "{s:?}");
    assert_eq!(s.note, "Development builds are allowed now");
    let s: UpdateStatusDto = serde_json::from_value(call(&mut c, "update.status", json!({})).await.unwrap()).unwrap();
    assert!(s.dev_builds, "update.status shows it");
    call(&mut c, "update.install", json!({"path": zip})).await.unwrap();
    let s: UpdateStatusDto = serde_json::from_value(call(&mut c, "update.dev_builds", json!({"on": false})).await.unwrap()).unwrap();
    assert!(!s.dev_builds && !fake.on());
    assert_eq!(*fake.asked.lock().unwrap(), ["dev_builds true".to_owned(), format!("{zip} None"), "dev_builds false".to_owned()]);
    // Both changes are in the activity log, under the agent's name, also as the agent reads it.
    let log = rig.server.activity().recent(10);
    let mine: Vec<(&str, &str, &str)> =
        log.iter().filter(|e| e.method == "update.dev_builds").map(|e| (e.client.as_str(), e.summary.as_str(), e.outcome.as_str())).collect();
    assert_eq!(
        mine,
        [
            ("claude", "turn development builds off -> Development builds are off", "ok"),
            ("claude", "turn development builds on -> Development builds are allowed now", "ok")
        ]
    );
    let seen = call(&mut c, "activity", json!({})).await.unwrap().to_string();
    assert!(seen.contains("turn development builds on") && seen.contains("turn development builds off"), "{seen}");
}

/// Failure: an agent with permission full cannot reach a setting of the Settings window (the network, watch folders,
/// launch at login: the old allow-list left them out), or reaches its own permission.
#[tokio::test]
async fn an_agent_at_full_changes_any_setting_but_its_own_access() {
    let rig = Rig::new(Permission::Full).await;
    let mut c = rig.client("claude").await;
    let all: SettingsDto = serde_json::from_value(call(&mut c, "settings_get", json!({})).await.unwrap()).unwrap();
    assert!(all.settings.contains_key("network.listen_port") && !all.settings.keys().any(|k| k.starts_with("agents.")), "{:?}", all.settings.keys());
    let watch = if cfg!(windows) { "C:/Torrents" } else { "/tmp/torrents" };
    call(&mut c, "settings_set", json!({"changes": {"network.listen_port": 51515, "general.launch_at_login": true, "folders.watch": [{"path": watch}], "updates.auto_install": true}}))
        .await
        .unwrap();
    let cfg = seedwell_state::DocStore::<seedwell_state::Config>::new(rig.state_dir()).load().value;
    assert_eq!((cfg.network.listen_port, cfg.general.launch_at_login, cfg.updates.auto_install), (51515, true, true));
    assert_eq!(cfg.folders.watch.len(), 1);
    assert_eq!(cfg.folders.watch[0].path, watch);
    assert_eq!((cfg.folders.watch[0].mode, cfg.folders.watch[0].after_add), (seedwell_state::config::WatchMode::Ask, seedwell_state::config::AfterAdd::Leave));
    // Routed keys name their command and change nothing.
    let e = call(&mut c, "settings_set", json!({"changes": {"network.proxy.enabled": true, "transfers.download_limit": 5}})).await.unwrap_err();
    assert!(e.message.contains("seedwell proxy"), "{e}");
    let after = seedwell_state::DocStore::<seedwell_state::Config>::new(rig.state_dir()).load().value;
    assert_eq!((after.network.proxy.enabled, after.transfers.download_limit), (false, cfg.transfers.download_limit));
    // Logged with the keys.
    let log = rig.server.activity().recent(10);
    assert!(log.iter().any(|e| e.summary.contains("network.listen_port") && e.outcome == "ok"), "{log:?}");
}

/// Failure: an agent edits the Rules tab or the favourite trackers and a document that does not validate is saved,
/// or the rules it wrote are not the ones saved.
#[tokio::test]
async fn rules_and_trackers_are_read_and_replaced_whole() {
    let rig = Rig::new(Permission::Full).await;
    let mut c = rig.client("claude").await;
    let g: SettingsDto = serde_json::from_value(call(&mut c, "settings_get", json!({"file": "rules"})).await.unwrap()).unwrap();
    let mut doc = g.settings["rules"].clone();
    let mut rule = doc["default"].clone();
    rule["id"] = json!("linux");
    rule["name"] = json!("Linux ISOs");
    doc["rule"] = json!([rule]);
    let s: SettingsDto = serde_json::from_value(call(&mut c, "settings_set", json!({"file": "rules", "doc": doc})).await.unwrap()).unwrap();
    assert_eq!(s.changed, ["rules.toml"]);
    let rules = seedwell_state::DocStore::<seedwell_state::RuleSet>::new(rig.state_dir()).load().value;
    assert_eq!(rules.rules.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["Linux ISOs"]);
    let mut bad = g.settings["rules"].clone();
    bad["version"] = json!(99);
    assert_eq!(call(&mut c, "settings_set", json!({"file": "rules", "doc": bad})).await.unwrap_err().code, ErrorCode::Invalid);
    assert_eq!(seedwell_state::DocStore::<seedwell_state::RuleSet>::new(rig.state_dir()).load().value.rules.len(), 1, "unchanged");
    for p in [json!({"file": "config", "doc": {}}), json!({"file": "rules"}), json!({"file": "rules", "doc": {}, "changes": {"a": 1}})] {
        assert_eq!(call(&mut c, "settings_set", p.clone()).await.unwrap_err().code, ErrorCode::InvalidParams, "{p}");
    }
    let t: SettingsDto = serde_json::from_value(call(&mut c, "settings_get", json!({"file": "trackers"})).await.unwrap()).unwrap();
    call(&mut c, "settings_set", json!({"file": "trackers", "doc": t.settings["trackers"]})).await.unwrap();
    let log = rig.server.activity().recent(10);
    assert!(log.iter().any(|e| e.summary.starts_with("replace rules.toml (1 rule)")), "{log:?}");
}

struct FakeProxy {
    on: std::sync::atomic::AtomicBool,
    key: std::sync::Mutex<Option<(String, String)>>,
    country: std::sync::Mutex<String>,
    /// The next switch fails (a key test running).
    busy: std::sync::atomic::AtomicBool,
}

impl seedwell_control::ProxyControl for FakeProxy {
    fn status(&self) -> ProxyDto {
        let on = self.on.load(std::sync::atomic::Ordering::SeqCst);
        ProxyDto {
            enabled: on,
            kind: "nordvpn".into(),
            has_key: self.key.lock().unwrap().is_some(),
            country: self.country.lock().unwrap().clone(),
            status: if on { "On" } else { "Off" }.into(),
            ..Default::default()
        }
    }
    fn switch(&self, on: bool) -> Result<String, String> {
        if self.key.lock().unwrap().is_none() {
            return Err("No proxy key is installed.".into());
        }
        if self.busy.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err("Wait for the test to end.".into());
        }
        self.on.store(on, std::sync::atomic::Ordering::SeqCst);
        Ok(format!("The proxy is {}.", if on { "on" } else { "off" }))
    }
    fn country(&self, code: &str) -> Result<String, String> {
        *self.country.lock().unwrap() = code.to_owned();
        Ok(format!("Servers in {code} first."))
    }
    fn nordvpn(&self, user: String, pass: String) -> Result<String, String> {
        if pass == "wrong" {
            return Err("NordVPN refused the key.".into());
        }
        *self.key.lock().unwrap() = Some((user, pass));
        self.on.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok("NordVPN is on.".into())
    }
    fn custom(&self, _host: String, _port: u16, key: Option<(String, String)>) -> Result<String, String> {
        *self.key.lock().unwrap() = Some(key.unwrap_or_default());
        Ok("The proxy is on.".into())
    }
    fn remove_key(&self) -> Result<String, String> {
        *self.key.lock().unwrap() = None;
        self.on.store(false, std::sync::atomic::Ordering::SeqCst);
        Ok("The key was removed.".into())
    }
    fn faster(&self) -> Result<String, String> {
        Ok("Already on the best server.".into())
    }
}

/// Failure: the proxy's key (username or password) comes back in an answer, an error, `settings get`, a printed
/// request or the activity log; or the proxy calls do not reach the app's proxy; or a daemon pretends to have one.
#[tokio::test]
async fn the_proxy_key_is_set_from_the_cli_and_never_echoed() {
    let rig = Rig::new(Permission::Full).await;
    let mut c = rig.client("claude").await;
    assert_eq!(call(&mut c, "proxy.status", json!({})).await.unwrap_err().code, ErrorCode::Unsupported);

    let fake = std::sync::Arc::new(FakeProxy { on: false.into(), key: Default::default(), country: Default::default(), busy: false.into() });
    let opts = ServerOptions::default();
    opts.proxy.set(fake.clone());
    let rig = Rig::with(Permission::Full, opts, vec![]).await;
    let mut c = rig.client("claude").await;
    let (user, pass) = ("nord-SECRETUSER", "SECRETPASS");
    let mut answers = Vec::new();
    answers.push(call(&mut c, "proxy.key", json!({"kind": "nordvpn", "user": user, "pass": "wrong"})).await.unwrap_err().to_string());
    let on: ProxyDto = serde_json::from_value(call(&mut c, "proxy.key", json!({"kind": "nordvpn", "user": user, "pass": pass})).await.unwrap()).unwrap();
    assert!(on.enabled && on.has_key && on.note == "NordVPN is on.", "{on:?}");
    answers.push(serde_json::to_string(&on).unwrap());
    let got = call(&mut c, "settings_get", json!({})).await.unwrap();
    assert_eq!(got["settings"]["network.proxy.key"], "installed");
    answers.push(got.to_string());
    let off: ProxyDto = serde_json::from_value(call(&mut c, "proxy.set", json!({"on": false, "country": "NL"})).await.unwrap()).unwrap();
    assert!(!off.enabled && off.note.contains("NL"), "{off:?}");
    answers.push(call(&mut c, "proxy.status", json!({})).await.unwrap().to_string());
    answers.push(format!("{:?}", Request::decode("proxy.key", json!({"kind": "nordvpn", "user": user, "pass": pass})).unwrap()));
    for e in rig.server.activity().recent(50) {
        answers.push(format!("{} {}", e.method, e.summary));
    }
    for a in &answers {
        assert!(!a.contains("SECRET"), "the key leaked: {a}");
    }
    assert_eq!(*fake.key.lock().unwrap(), Some((user.to_owned(), pass.to_owned())), "the app got the key");
    let log = rig.server.activity().recent(50);
    assert!(log.iter().any(|e| e.method == "proxy.key" && e.summary.contains("key not logged")), "{log:?}");
    // Below full: refused.
    rig.perm.set(Permission::Control);
    assert_eq!(call(&mut c, "proxy.set", json!({"on": true})).await.unwrap_err().code, ErrorCode::PermissionDenied);
}

fn fake_proxy_rig_opts() -> (std::sync::Arc<FakeProxy>, ServerOptions) {
    let fake = std::sync::Arc::new(FakeProxy { on: false.into(), key: Default::default(), country: Default::default(), busy: false.into() });
    let opts = ServerOptions::default();
    opts.proxy.set(fake.clone());
    (fake, opts)
}

/// Failure: `proxy.set` with a country and a switch that cannot be made (no key; a key test running) saves the
/// country anyway, so the call fails but half of it happened.
#[tokio::test]
async fn proxy_set_is_all_or_nothing() {
    let (fake, opts) = fake_proxy_rig_opts();
    let rig = Rig::with(Permission::Full, opts, vec![]).await;
    let mut c = rig.client("claude").await;
    assert!(call(&mut c, "proxy.set", json!({"country": "NL", "on": true})).await.is_err(), "no key");
    assert_eq!(*fake.country.lock().unwrap(), "", "the country stays");
    *fake.key.lock().unwrap() = Some(("u".into(), "p".into()));
    fake.busy.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(call(&mut c, "proxy.set", json!({"country": "SE", "on": true})).await.is_err(), "a test runs");
    assert_eq!(*fake.country.lock().unwrap(), "", "the country went back");
    let ok: ProxyDto = serde_json::from_value(call(&mut c, "proxy.set", json!({"country": "SE", "on": true})).await.unwrap()).unwrap();
    assert!(ok.enabled && ok.country == "SE", "{ok:?}");
}

/// Failure: `settings get network.proxy.key` answers "unknown setting" (or `network` leaves it out), though help and
/// SPEC say it shows whether a key is installed; or the key itself appears.
#[tokio::test]
async fn the_proxy_key_line_is_answered_by_name_and_in_its_tables() {
    let (fake, opts) = fake_proxy_rig_opts();
    *fake.key.lock().unwrap() = Some(("SECRETUSER".into(), "SECRETPASS".into()));
    let rig = Rig::with(Permission::Full, opts, vec![]).await;
    let mut c = rig.client("claude").await;
    let g = call(&mut c, "settings_get", json!({"keys": ["network.proxy.key", "network", "network.proxy", "transfers.download_limit"]})).await.unwrap();
    let s = &g["settings"];
    assert_eq!((&s["network.proxy.key"], &s["network"]["proxy"]["key"], &s["network.proxy"]["key"]), (&json!("installed"), &json!("installed"), &json!("installed")), "{g}");
    assert!(s["transfers.download_limit"].is_number() && s["network"]["dht"].is_boolean(), "{g}");
    assert!(!g.to_string().contains("SECRET"));
    // Without the app's proxy (a daemon) it is no setting there.
    let rig = Rig::new(Permission::Full).await;
    let mut c = rig.client("claude").await;
    assert!(call(&mut c, "settings_get", json!({"keys": ["network.proxy.key"]})).await.is_err());
    assert!(call(&mut c, "settings_get", json!({"keys": ["network"]})).await.is_ok());
}

/// Failure: a `settings set` that changes nothing (a value already in force, an empty table) or a `--file` document
/// identical to the file is reported and logged as a change.
#[tokio::test]
async fn a_call_that_changes_nothing_says_so() {
    let rig = Rig::new(Permission::Full).await;
    let mut c = rig.client("claude").await;
    let s: SettingsDto = serde_json::from_value(call(&mut c, "settings_set", json!({"changes": {"transfers": {}, "transfers.max_active_downloads": 3}})).await.unwrap()).unwrap();
    assert!(s.changed.is_empty() && s.note.contains("nothing changed"), "{s:?}");
    let g: SettingsDto = serde_json::from_value(call(&mut c, "settings_get", json!({"file": "rules"})).await.unwrap()).unwrap();
    let s: SettingsDto = serde_json::from_value(call(&mut c, "settings_set", json!({"file": "rules", "doc": g.settings["rules"]})).await.unwrap()).unwrap();
    assert!(s.changed.is_empty(), "{s:?}");
    let s: SettingsDto = serde_json::from_value(call(&mut c, "settings_set", json!({"changes": {"transfers": {"max_active_downloads": 4, "upload_limit": 0}}})).await.unwrap()).unwrap();
    assert_eq!(s.changed, ["transfers.max_active_downloads"]);
    let log = rig.server.activity().recent(10);
    assert!(log.iter().any(|e| e.summary == "change settings -> nothing changed"), "{log:?}");
    assert!(log.iter().any(|e| e.summary == "change settings -> transfers.max_active_downloads"), "{log:?}");
}

/// `rules_run` (SPEC §7.6), as an agent or `seedwell rules run` calls it: it needs `full` (it moves files), a dry run
/// says what it would do and changes nothing, and the run moves exactly the torrents the plan named, those of the
/// group. Failure: a dry run moved files, the run moved a torrent outside the group, or the plan and the run disagreed.
#[tokio::test]
async fn rules_run_plans_then_moves_exactly_the_groups_torrents() {
    let rows = vec![row(0xaa, "Alpha", "seeding"), row(0xbb, "Below.Deck.S01", "seeding")];
    let rig = Rig::with(Permission::Control, ServerOptions::default(), rows).await;
    let doc = format!("version = 2\n[[content]]\nid = \"reality\"\nname = \"Reality\"\nterms = [\"below deck\"]\nfinished_dir = \"{}\"\n", abs("/media/Reality"));
    std::fs::write(rig.state_dir().join("rules.toml"), doc).unwrap();
    let mut c = rig.client("claude").await;
    let e = call(&mut c, "rules_run", json!({"id": "reality", "dry_run": true})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    rig.perm.set(Permission::Full);
    let e = call(&mut c, "rules_run", json!({"id": "nope"})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Invalid, "{e:?}");
    let plan: RulesRunDto = serde_json::from_value(call(&mut c, "rules_run", json!({"id": "reality", "dry_run": true})).await.unwrap()).unwrap();
    assert_eq!(plan.moves.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["Below.Deck.S01"]);
    assert!(plan.text.starts_with("Moves 1 torrent ("), "{}", plan.text);
    assert!(!plan.ran && !rig.mock.calls().iter().any(|l| l.starts_with("move ")), "a dry run moves nothing");
    let done: RulesRunDto = serde_json::from_value(call(&mut c, "rules_run", json!({"id": "reality"})).await.unwrap()).unwrap();
    assert!(done.ran);
    assert_eq!(done.report.as_deref(), Some("Moving 1 torrent; the rows show how far."));
    assert!(rig.mock.calls().iter().any(|l| l == "move 1 to None"), "{:?}", rig.mock.calls());
}

/// Failure: an agent saved the rules (`settings set --file rules`) and ran Run on Existing at once, and the run planned
/// against the rules the engine still had (it reads the file every few seconds): the new group's torrents did not
/// move. `rules_run` hands the saved rules to the engine before it asks where torrents belong.
#[tokio::test]
async fn rules_run_right_after_setting_the_rules_plans_with_them() {
    let rows = vec![row(0xaa, "Alpha", "seeding"), row(0xbb, "Below.Deck.S01", "seeding")];
    let rig = Rig::with(Permission::Full, ServerOptions::default(), rows).await;
    let mut c = rig.client("claude").await;
    let g: SettingsDto = serde_json::from_value(call(&mut c, "settings_get", json!({"file": "rules"})).await.unwrap()).unwrap();
    let mut doc = g.settings["rules"].clone();
    doc["content"] = json!([{"id": "reality", "name": "Reality", "terms": ["below deck"], "finished_dir": abs("/media/Reality")}]);
    call(&mut c, "settings_set", json!({"file": "rules", "doc": doc})).await.unwrap();
    let done: RulesRunDto = serde_json::from_value(call(&mut c, "rules_run", json!({"id": "reality"})).await.unwrap()).unwrap();
    assert!(done.ran, "{done:?}");
    let calls = rig.mock.calls();
    let applied = calls.iter().position(|l| l == "apply_rules 1 groups").unwrap_or_else(|| panic!("never applied: {calls:?}"));
    let moved = calls.iter().position(|l| l == "move 1 to None").unwrap_or_else(|| panic!("never moved: {calls:?}"));
    assert!(applied < moved, "{calls:?}");
}
