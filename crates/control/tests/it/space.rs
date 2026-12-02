//! The space rule through the control protocol, against a real engine: what agents and `seedwell start` send for a
//! held torrent that could never fit is refused with the reason, and the torrent stays held. The free space is the
//! engine's test hook; no disk is filled.

use std::sync::Arc;

use serde_json::{Value, json};
use seedwell_control::client::ClientError;
use seedwell_control::proto::*;
use seedwell_control::{EngineBackend, Permission, PermissionSource, ServerOptions, StateAccess, serve_backend};
use seedwell_engine::config::{AskMode, DetectionConfig};
use seedwell_engine::{Engine, EngineConfig, MemStore};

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

fn bstr(out: &mut Vec<u8>, s: &[u8]) {
    out.extend(format!("{}:", s.len()).bytes());
    out.extend(s);
}

/// A two-file `.torrent` ("big.bin" 60 kB, "small.bin" 5 kB) nobody serves.
fn torrent() -> Vec<u8> {
    let piece = 16_384usize;
    let total = 65_000usize;
    let mut info = b"d5:filesl".to_vec();
    for (name, len) in [("big.bin", 60_000), ("small.bin", 5_000)] {
        info.extend(format!("d6:lengthi{len}e4:pathl").bytes());
        bstr(&mut info, name.as_bytes());
        info.extend(b"ee");
    }
    info.extend(b"e4:name");
    bstr(&mut info, b"Two.Files");
    info.extend(format!("12:piece lengthi{piece}e6:pieces").bytes());
    bstr(&mut info, &vec![7u8; total.div_ceil(piece) * 20]);
    info.push(b'e');
    let mut t = b"d4:info".to_vec();
    t.extend(info);
    t.push(b'e');
    t
}

/// `seedwell start` (every file: `skip` with nothing) and `choose_files` with the default, or with files that could
/// never fit, are refused with the engine's reason, and the torrent stays held; files that fit start. Fails when a
/// choice that does not fit starts, or the agent hears only "invalid".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_that_could_never_fit_is_refused_with_the_reason() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = EngineConfig {
        listen_addr: "127.0.0.1".parse().unwrap(),
        listen_port: 0,
        default_save_dir: dir.path().join("dl"),
        dht_enabled: false,
        trackers_enabled: false,
        ..EngineConfig::default()
    };
    let mut cfg = cfg;
    // Every add is held for a choice (`--ask`), and there is room for small.bin, not for big.bin.
    cfg.detect = Some(DetectionConfig::default());
    cfg.smart_add.mode = AskMode::Always;
    cfg.smart_add.free_space_override = Some(seedwell_engine::space::RESERVE + 20_000);
    let engine = Engine::start(cfg, Arc::new(MemStore::new())).await.unwrap();
    let backend = Arc::new(EngineBackend::new(engine.handle()));
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let (src, _perm) = PermissionSource::shared(Permission::Full);
    let server = serve_backend(backend, StateAccess::new(&state_dir, None), dir.path().join("c.sock"), src, ServerOptions::default()).await.unwrap();
    let mut c = seedwell_control::Client::connect(server.path(), "claude").await.unwrap();

    let file = dir.path().join("two.torrent");
    std::fs::write(&file, torrent()).unwrap();
    call(&mut c, "add", json!({"torrent_path": file.display().to_string()})).await.unwrap();
    let list = call(&mut c, "list", json!({})).await.unwrap();
    let id = list["transfers"][0]["id"].as_str().expect("an id").to_owned();
    let state = |v: &Value| v["transfers"].as_array().and_then(|a| a.iter().find(|t| t["id"] == id.as_str())).map(|t| t["state"].clone());
    assert_eq!(state(&list), Some(json!("awaiting-choice")), "{list}");

    // `seedwell start` sends every file.
    let e = call(&mut c, "choose_files", json!({"id": id, "skip": []})).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Invalid, "{e:?}");
    assert!(e.message.starts_with("Not enough space:") && e.message.contains("pick what to download"), "{}", e.message);
    // `choose_files` with the default: nothing in it fits, and it says so.
    let e = call(&mut c, "choose_files", json!({"id": id, "accept_default": true})).await.unwrap_err();
    assert!(e.message.starts_with("Not enough space for all of it"), "{}", e.message);
    let list = call(&mut c, "list", json!({})).await.unwrap();
    assert_eq!(state(&list), Some(json!("awaiting-choice")), "still held: {list}");
    // small.bin alone fits.
    call(&mut c, "choose_files", json!({"id": id, "files": [1]})).await.unwrap();
    let list = call(&mut c, "list", json!({})).await.unwrap();
    assert_ne!(state(&list), Some(json!("awaiting-choice")), "{list}");
    engine.shutdown(std::time::Duration::from_secs(3)).await;
}
