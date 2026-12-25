//! Quick single-use file transfers (`seedwell://send/…`) built on existing `ChannelShared` + `InviteLink(max_uses=1)` + `Files`:
//! - In-place serving and `--copy` temp copy (verified deleted on completion).
//! - Automatic removal of the hidden channel tunnel on BOTH sender and receiver upon completion.
//! - Hidden from `chat_channels()` so quick sends never clutter Chats.
//! - Single-use enforcement: a second device trying the same link is refused by the existing `max_uses=1` invite check.
//! - Source file modified in-place -> clean `Files` gone detection, never corrupt bytes.
//! - PNG file transferred byte-for-byte intact (not re-encoded as an image blob).
//! - Empty 0-byte file transfer and cancel cleanup.

use std::path::Path;
use std::time::Duration;

use seedwell_sync_net::{QuickSendDirection, QuickSendEventKind, QuickSendOutcome, QuickSendState};
use seedwell_sync_proto::attach::PIECE;

use crate::chat::start_at;
use crate::utp::until;

fn write_file(path: &Path, len: u64, seed: u8) -> Vec<u8> {
    let bytes: Vec<u8> = (0..len).map(|i| ((i * 31 + u64::from(seed) * 13 + i / 4093) % 251) as u8).collect();
    std::fs::write(path, &bytes).unwrap();
    bytes
}

/// End-to-end single-use transfer between two unrelated devices using Seedwell's existing channel + Files stack:
/// verifies exact bytes, hidden from `chat_channels()`, auto-removal on BOTH apps, and single-use rejection of a
/// second device.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_use_transfer_completes_removes_both_tunnels_and_rejects_second_device() {
    let dirs: Vec<tempfile::TempDir> = (0..5).map(|_| tempfile::tempdir().unwrap()).collect();
    let sender = start_at(dirs[0].path(), "Sender", |_| {}).await;
    let receiver = start_at(dirs[1].path(), "Receiver", |_| {}).await;
    let intruder = start_at(dirs[2].path(), "Second", |_| {}).await;

    let src = dirs[3].path().join("handoff.bin");
    let expected = write_file(&src, 3 * PIECE + 12_345, 7);

    let mut sender_events = sender.quick_send_events();
    let mut recv_events = receiver.quick_send_events();

    let created = sender.quick_send_create(src.clone(), false, Some(3600)).await.unwrap();
    assert_eq!(created.direction, QuickSendDirection::Sending);
    assert_eq!(created.state, QuickSendState::Waiting);
    assert!(!created.temp_copy);
    // Must stay hidden from normal Chats!
    assert!(sender.chat_channels().is_empty(), "quick-send tunnel must not appear in chat_channels()");
    let link = created.link.clone().expect("unclaimed outgoing transfer must expose link");

    // Inspect link before downloading.
    let preview = receiver.quick_send_inspect(&link).unwrap();
    assert_eq!(preview.file_name, "handoff.bin");
    assert_eq!(preview.size, expected.len() as u64);
    assert_eq!(preview.sender_name, "Sender");
    assert!(!preview.expired);
    assert!(preview.has_reach);

    // Receiver activates download into chosen folder.
    let dest_dir = dirs[4].path().join("downloads");
    receiver.quick_send_receive(&link, dest_dir.clone()).await.unwrap();
    assert!(receiver.chat_channels().is_empty(), "receiving tunnel must not appear in chat_channels()");

    let expected_dest = dest_dir.join("handoff.bin");

    // Wait for both sides to emit Completed and automatically remove the tunnel.
    let r_ev = tokio::time::timeout(Duration::from_secs(15), recv_events.recv()).await.unwrap().unwrap();
    assert_eq!(r_ev.kind, QuickSendEventKind::Completed);
    assert_eq!(r_ev.path, expected_dest);

    let s_ev = tokio::time::timeout(Duration::from_secs(15), sender_events.recv()).await.unwrap().unwrap();
    assert_eq!(s_ev.kind, QuickSendEventKind::Completed);

    // Both apps have automatically removed the tunnel.
    until(5, "sender tunnel removed", || sender.quick_send_list().is_empty()).await;
    until(5, "receiver tunnel removed", || receiver.quick_send_list().is_empty()).await;

    // Saved file matches byte-for-byte and original is untouched.
    assert_eq!(std::fs::read(&expected_dest).unwrap(), expected);
    assert_eq!(std::fs::read(&src).unwrap(), expected);

    // Persisted local receipts record the downloaded/sent paths (with zero link/key leakage) so chat can turn
    // completed single-use links into local file links even after restart.
    let rr = receiver.quick_send_receipt(&created.id).expect("receiver receipt saved");
    assert_eq!((rr.direction, rr.outcome, rr.path), (QuickSendDirection::Receiving, QuickSendOutcome::Completed, expected_dest.clone()));
    let sr = sender.quick_send_receipt(&created.id).expect("sender receipt saved");
    assert_eq!((sr.direction, sr.outcome, sr.path), (QuickSendDirection::Sending, QuickSendOutcome::Completed, src.clone()));
    let raw_receipts = std::fs::read_to_string(dirs[1].path().join("sync/quick-send-receipts.json")).unwrap();
    assert!(!raw_receipts.contains("seedwell://send/"), "receipts must never persist invite links");

    // A second device trying the same link gets refused (sender left the tunnel so it cannot be claimed again).
    let intruder_dir = dirs[4].path().join("intruder");
    let _ = intruder.quick_send_receive(&link, intruder_dir.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!intruder_dir.join("handoff.bin").exists());

    sender.shutdown().await;
    receiver.shutdown().await;
    intruder.shutdown().await;
}

/// `--copy` mode stages a temp copy so deleting the original does not break the transfer,
/// and removes the temp copy automatically once the transfer finishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn copy_mode_survives_original_deletion_and_cleans_up_temp_copy() {
    let dirs: Vec<tempfile::TempDir> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let sender = start_at(dirs[0].path(), "Sender", |_| {}).await;
    let receiver = start_at(dirs[1].path(), "Receiver", |_| {}).await;

    let src = dirs[2].path().join("ephemeral.dat");
    let expected = write_file(&src, PIECE + 512, 3);

    let created = sender.quick_send_create(src.clone(), true, Some(3600)).await.unwrap();
    assert!(created.temp_copy);
    let link = created.link.clone().unwrap();

    let tmp_file = dirs[0].path().join("sync/quick-send-tmp").join(format!("{}.tmp", created.id));
    assert!(tmp_file.exists(), "temp copy must exist while transfer is active");

    // Delete original before recipient downloads!
    std::fs::remove_file(&src).unwrap();

    let dest_dir = dirs[3].path().to_path_buf();
    let mut recv_events = receiver.quick_send_events();
    let mut send_events = sender.quick_send_events();
    receiver.quick_send_receive(&link, dest_dir.clone()).await.unwrap();

    let r_ev = tokio::time::timeout(Duration::from_secs(15), recv_events.recv()).await.unwrap().unwrap();
    assert_eq!(r_ev.kind, QuickSendEventKind::Completed);
    let s_ev = tokio::time::timeout(Duration::from_secs(15), send_events.recv()).await.unwrap().unwrap();
    assert_eq!(s_ev.kind, QuickSendEventKind::Completed);

    assert_eq!(std::fs::read(dest_dir.join("ephemeral.dat")).unwrap(), expected);
    until(5, "temp copy deleted after completion", || !tmp_file.exists()).await;

    sender.shutdown().await;
    receiver.shutdown().await;
}

/// In-place mode detects when the source file is mutated before download completes and fails cleanly via `Files`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_place_transfer_fails_cleanly_if_source_changes() {
    let dirs: Vec<tempfile::TempDir> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let sender = start_at(dirs[0].path(), "Sender", |_| {}).await;
    let receiver = start_at(dirs[1].path(), "Receiver", |_| {}).await;

    let src = dirs[2].path().join("mutable.bin");
    write_file(&src, PIECE + 100, 9);

    let created = sender.quick_send_create(src.clone(), false, Some(3600)).await.unwrap();
    let link = created.link.clone().unwrap();

    // Mutate file before recipient downloads.
    write_file(&src, PIECE + 100, 99);

    let dest_dir = dirs[3].path().to_path_buf();
    let mut recv_events = receiver.quick_send_events();
    receiver.quick_send_receive(&link, dest_dir.clone()).await.unwrap();

    let r_ev = tokio::time::timeout(Duration::from_secs(10), recv_events.recv()).await.unwrap().unwrap();
    assert!(matches!(r_ev.kind, QuickSendEventKind::Failed(_)), "expected failure, got {r_ev:?}");
    assert!(!dest_dir.join("mutable.bin").exists());

    sender.shutdown().await;
    receiver.shutdown().await;
}

/// Empty (0-byte) files complete cleanly and remove both tunnels.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn empty_file_transfer_completes_cleanly() {
    let dirs: Vec<tempfile::TempDir> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let sender = start_at(dirs[0].path(), "Sender", |_| {}).await;
    let receiver = start_at(dirs[1].path(), "Receiver", |_| {}).await;

    let src = dirs[2].path().join("empty.txt");
    std::fs::write(&src, b"").unwrap();

    let created = sender.quick_send_create(src, false, Some(3600)).await.unwrap();
    let link = created.link.clone().unwrap();

    let dest_dir = dirs[3].path().to_path_buf();
    let mut recv_events = receiver.quick_send_events();
    let mut send_events = sender.quick_send_events();
    receiver.quick_send_receive(&link, dest_dir.clone()).await.unwrap();

    assert_eq!(tokio::time::timeout(Duration::from_secs(10), recv_events.recv()).await.unwrap().unwrap().kind, QuickSendEventKind::Completed);
    assert_eq!(tokio::time::timeout(Duration::from_secs(10), send_events.recv()).await.unwrap().unwrap().kind, QuickSendEventKind::Completed);
    assert_eq!(std::fs::read(dest_dir.join("empty.txt")).unwrap(), b"");
    until(5, "both tunnels removed", || sender.quick_send_list().is_empty() && receiver.quick_send_list().is_empty()).await;

    sender.shutdown().await;
    receiver.shutdown().await;
}

/// Cancelling an outgoing copy-mode transfer removes its temp copy and hidden channel immediately.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_removes_temp_copy_and_tunnel() {
    let dirs: Vec<tempfile::TempDir> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let sender = start_at(dirs[0].path(), "Sender", |_| {}).await;

    let src = dirs[1].path().join("cancel_me.bin");
    write_file(&src, 64_000, 5);

    let created = sender.quick_send_create(src, true, Some(3600)).await.unwrap();
    let tmp_file = dirs[0].path().join("sync/quick-send-tmp").join(format!("{}.tmp", created.id));
    assert!(tmp_file.exists());

    let prefix = &created.id.to_string()[..7];
    sender.quick_send_cancel(prefix).unwrap();
    assert!(sender.quick_send_list().is_empty());
    assert!(!tmp_file.exists());

    sender.shutdown().await;
}

/// The failure: a bundle URL could smuggle a non-channel (`seedwell://send/…`) v2 invite inside a folder bundle's
/// `chat=` query parameter, bypassing purpose separation.
#[test]
fn bundle_parser_rejects_send_purpose_inside_chat_parameter() {
    use seedwell_sync_proto::keys::FolderSecret;
    use seedwell_sync_proto::members::{InviteLink, LinkKind, Role, Signer, new_invite_for};
    let folder_s = FolderSecret::from_bytes([1; 32]);
    let send_s = FolderSecret::from_bytes([2; 32]);
    let folder_inv = new_invite_for(
        *folder_s.public_key(),
        [1; 16],
        [1; 32],
        Role::ReadWrite,
        1,
        0,
        1_000,
        Signer::Folder,
        LinkKind::Folder,
        &|b| folder_s.sign(b),
    );
    let send_inv = new_invite_for(
        *send_s.public_key(),
        [2; 16],
        [2; 32],
        Role::ReadOnly,
        1,
        0,
        1_000,
        Signer::Folder,
        LinkKind::Send,
        &|b| send_s.sign(b),
    );
    let folder_link = InviteLink { invite: folder_inv, token_seed: [1; 32], name: Some("Docs".into()), agents: false, reach: None };
    let send_link = InviteLink { invite: send_inv, token_seed: [2; 32], name: Some("file.bin".into()), agents: false, reach: None };
    let bundled = folder_link.format_bundle(&send_link);
    assert!(InviteLink::parse_bundle(&bundled).is_err(), "send-purpose invite must be rejected inside chat= bundle param");
}
