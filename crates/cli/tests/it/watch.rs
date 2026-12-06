//! `watch` across a restart of Seedwell, against a stand-in control server: the app quits (its answers say it is
//! shutting down, then its socket goes), and the new one answers "folder sync is not running" for its first moments
//! (its control socket is up before its folder sync).

use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::common::BIN;
use serde_json::{Value, json};
use seedwell_control::proto::{ApiError, ErrorCode, Request, SYNC_NOT_RUNNING, ServerLine, decode_request};
use seedwell_control::types::{ChatChannelDto, ChatListDto, ChatMessageDto, ChatMessagesDto, EventDto, HelloDto};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// How a stand-in server answers a `chat.read` (the n-th of its run, from 0), and whether it then hangs up.
type Reads = Arc<dyn Fn(usize) -> (Result<Value, ApiError>, bool) + Send + Sync>;

/// Serves one connection: hello, the channel list and the subscription as the app does, `chat.read` as `reads` says.
/// After the first read of the first run it pushes a new message's event, so the watch reads again.
async fn serve(conn: seedwell_control::transport::Conn, reads: Reads, count: Arc<AtomicUsize>, push: bool) {
    let (rd, mut wr) = tokio::io::split(conn);
    let mut rd = BufReader::new(rd);
    let mut line = String::new();
    loop {
        line.clear();
        if rd.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        let Ok(d) = decode_request(line.trim_end().as_bytes()) else { return };
        let id = Some(d.id);
        let read = matches!(d.request, Request::ChatRead(_));
        let (answer, hang_up) = match d.request {
            Request::Hello(_) => (Ok(serde_json::to_value(HelloDto::default()).unwrap()), false),
            Request::ChatList(_) => {
                let ch = ChatChannelDto { id: "c1".into(), name: "Plans".into(), ..Default::default() };
                (Ok(serde_json::to_value(ChatListDto { channels: vec![ch], ..Default::default() }).unwrap()), false)
            }
            Request::EventsSubscribe(_) => (Ok(json!({})), false),
            Request::ChatRead(_) => reads(count.fetch_add(1, Ordering::SeqCst)),
            _ => (Err(ApiError::new(ErrorCode::UnknownMethod, "not in this stand-in")), false),
        };
        let first_read = read && answer.is_ok() && count.load(Ordering::SeqCst) == 1;
        let out = match answer {
            Ok(v) => ServerLine::ok(id, v),
            Err(e) => ServerLine::err(id, e),
        };
        if wr.write_all(&out.to_line()).await.is_err() || hang_up {
            return;
        }
        if push && first_read {
            let e = EventDto { seq: 1, kind: "chat.message".into(), id: Some("c1".into()), data: serde_json::to_value(ChatMessageDto { id: "m0abcdef00".into(), channel_id: "c1".into(), ..Default::default() }).unwrap(), ..Default::default() };
            let _ = wr.write_all(&ServerLine::event(&e).to_line()).await;
        }
    }
}

fn message() -> Value {
    let m = ChatMessageDto { id: "m1abcdef00".into(), channel_id: "c1".into(), body: "hello again".into(), ..Default::default() };
    serde_json::to_value(ChatMessagesDto { messages: vec![m], ..Default::default() }).unwrap()
}

/// The app quits and comes back while an agent's `chat watch --unread --batch` waits: its last answers say it is
/// shutting down, its socket goes for a moment, and the new app answers "folder sync is not running" for its first
/// 2 s. The watch waits through all of it and then gives the message. The failure: either answer ended the watch
/// (exit 1, "seedwell: folder sync is not running", as an agent's watch did while `install.sh` replaced the app),
/// although its help promises that it waits for Seedwell and catches up by itself. `mail watch` and `dm watch` take
/// up a lost connection the same way (`chat::lost`).
#[test]
fn a_watch_waits_through_a_restart_and_the_new_apps_first_moments() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s.sock");
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();

    // The app as it runs, then quits: the first read finds nothing new, the next (after a new message's event) is
    // answered "shutting down" and the connection closes, and then the socket goes.
    let first = rt.block_on(seedwell_control::transport::bind(&socket)).unwrap();
    let mut watch = Command::new(BIN)
        .arg("--socket")
        .arg(&socket)
        .args(["chat", "watch", "Plans", "--unread", "--batch", "--lean", "--timeout", "60", "--as", "Tester"])
        .env_remove("SEEDWELL_SOCKET")
        .env_remove("SEEDWELL_AGENT")
        .current_dir(dir.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let quitting: Reads = Arc::new(|n| match n {
        0 => (Ok(serde_json::to_value(ChatMessagesDto::default()).unwrap()), false),
        _ => (Err(ApiError::new(ErrorCode::ShuttingDown, "Seedwell is shutting down")), true),
    });
    rt.block_on(async {
        let mut l = first.listener;
        let conn = tokio::time::timeout(Duration::from_secs(30), l.accept()).await.expect("the watch never came").unwrap();
        let served = tokio::time::timeout(Duration::from_secs(30), serve(conn, quitting, Arc::new(AtomicUsize::new(0)), true)).await;
        assert!(served.is_ok(), "the watch did not read again after a new message's event");
    });
    seedwell_control::transport::remove_if_ours(&socket, &first.owner);
    std::thread::sleep(Duration::from_millis(1500));

    // The new app: its control socket is up, its folder sync for 2 s not.
    let second = rt.block_on(seedwell_control::transport::bind(&socket)).unwrap();
    let up = Instant::now();
    let refused = Arc::new(AtomicUsize::new(0));
    let r = refused.clone();
    let starting: Reads = Arc::new(move |_| {
        if up.elapsed() < Duration::from_secs(2) {
            r.fetch_add(1, Ordering::SeqCst);
            (Err(ApiError::new(ErrorCode::Unsupported, SYNC_NOT_RUNNING)), false)
        } else {
            (Ok(message()), false)
        }
    });
    rt.spawn(async move {
        let mut l = second.listener;
        while let Ok(conn) = l.accept().await {
            tokio::spawn(serve(conn, starting.clone(), Arc::new(AtomicUsize::new(0)), false));
        }
    });
    let out = wait_with_timeout(&mut watch, Duration::from_secs(60));
    assert_eq!(out.0, Some(0), "the watch ended: {}", out.2);
    assert!(out.1.contains("hello again"), "the message after the restart: {}", out.1);
    assert!(refused.load(Ordering::SeqCst) > 0, "the new app's first moments were not met");
    drop(rt);
}

/// An app whose folder sync did not start runs on without it, and answers "folder sync is not running" for good. The
/// watch waits through that for a bounded time (3 s here; `chat::SYNC_DOWN_WAIT` otherwise), then ends with the app's
/// answer and exit 1. The failure: it asked again every second until its `--timeout` (forever without one) and ended
/// with exit 6, "no new message came", which hid the cause.
#[test]
fn a_watch_ends_with_the_apps_answer_when_folder_sync_never_comes() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s.sock");
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let bound = rt.block_on(seedwell_control::transport::bind(&socket)).unwrap();
    let down: Reads = Arc::new(|_| (Err(ApiError::new(ErrorCode::Unsupported, SYNC_NOT_RUNNING)), false));
    rt.spawn(async move {
        let mut l = bound.listener;
        while let Ok(conn) = l.accept().await {
            tokio::spawn(serve(conn, down.clone(), Arc::new(AtomicUsize::new(0)), false));
        }
    });
    let t = Instant::now();
    let mut watch = Command::new(BIN)
        .arg("--socket")
        .arg(&socket)
        .args(["chat", "watch", "Plans", "--unread", "--batch", "--timeout", "30", "--as", "Tester"])
        .env_remove("SEEDWELL_SOCKET")
        .env_remove("SEEDWELL_AGENT")
        .env("SEEDWELL_TEST_SYNC_DOWN_WAIT_MS", "3000")
        .current_dir(dir.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out = wait_with_timeout(&mut watch, Duration::from_secs(40));
    assert_eq!(out.0, Some(1), "{}", out.2);
    assert!(out.2.contains("folder sync is not running") && out.2.contains("answered so for 3 s"), "{}", out.2);
    assert!(t.elapsed() < Duration::from_secs(20), "it ended only after {:?}", t.elapsed());
    // Said once that it waits, not once a try.
    assert_eq!(out.2.matches("waiting for it").count(), 1, "{}", out.2);
    drop(rt);
}

/// The child's exit code, standard output and error, killed after `limit`.
fn wait_with_timeout(child: &mut std::process::Child, limit: Duration) -> (Option<i32>, String, String) {
    let t = Instant::now();
    while t.elapsed() < limit {
        if child.try_wait().ok().flatten().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let status = child.wait().ok().and_then(|s| s.code());
    let mut out = String::new();
    let mut err = String::new();
    use std::io::Read as _;
    if let Some(mut o) = child.stdout.take() {
        let _ = o.read_to_string(&mut out);
    }
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_string(&mut err);
    }
    (status, out, err)
}
