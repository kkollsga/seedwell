//! Quick single-use file transfers (`seedwell://send/…`) for the GUI hosts (docs/CROSS-PLATFORM.md §1).
//!
//! Rust formats every label, progress, speed, expiry, preview and error message; the host draws the rows and sheets
//! and runs the async commands off the UI thread.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use seedwell_control::display as d;
use seedwell_sync_net::{QuickSendDirection as NetDir, QuickSendInfo, QuickSendOutcome, QuickSendReceipt, QuickSendState as NetState};
use seedwell_sync_proto::attach::safe_name;
use seedwell_sync_proto::ids::FolderId;
use seedwell_sync_proto::members::{InviteLink, SEND_PREFIX};

use crate::chat_files::{ChatFileIcon, ChatFileOpen, icon_of, open_check};
use crate::{Core, CoreError};

/// Direction of a quick single-use file transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum QuickSendDirection {
    Sending,
    Receiving,
}

/// Live state of a quick single-use file transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum QuickSendStatus {
    Preparing,
    Waiting,
    Connecting,
    Transferring,
    Finishing,
    Failed,
}

/// One expiry choice offered by the Send File sheet/dialog (`seconds == 0` means never).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct QuickSendExpiryOption {
    pub label: String,
    pub seconds: u64,
}

/// Every user-visible label, tooltip, prompt and expiry option for Quick Send (same across Mac, Windows and Linux).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct QuickSendTexts {
    pub title: String,
    pub send_help: String,
    pub receive_help: String,
    pub drop_one_file: String,
    pub copy_link: String,
    pub copied: String,
    pub copy_link_help: String,
    pub show_in_folder: String,
    pub cancel: String,
    pub dismiss: String,
    pub cancel_help: String,
    pub send_title: String,
    pub send_placeholder: String,
    pub choose_button: String,
    pub select_prompt: String,
    pub temp_copy_label: String,
    pub temp_copy_help: String,
    pub expires_label: String,
    pub expiry_options: Vec<QuickSendExpiryOption>,
    pub default_expiry_secs: u64,
    pub create_link: String,
    pub insert_link: String,
    pub preparing: String,
    pub link_ready_title: String,
    pub link_ready_hint: String,
    pub link_copied: String,
    pub done: String,
    pub receive_title: String,
    pub link_label: String,
    pub link_placeholder: String,
    pub download_to_label: String,
    pub choose_folder_button: String,
    pub choose_folder_prompt: String,
    pub default_folder_button: String,
    pub default_folder_help: String,
    pub download_button: String,
    pub starting: String,
    pub open: String,
    pub download_card_help: String,
}

/// All labels and options for Quick Send dialogs, rows, and inline chat cards.
#[uniffi::export]
pub fn quick_send_texts() -> QuickSendTexts {
    QuickSendTexts {
        title: "Direct".into(),
        send_help: "Pick a file to create a single-use Seedwell transfer link".into(),
        receive_help: "Paste a seedwell://send/ link to download a file".into(),
        drop_one_file: "Drop one file at a time.".into(),
        copy_link: "Copy Link".into(),
        copied: "Copied".into(),
        copy_link_help: "Copy the single-use Seedwell link to the clipboard".into(),
        show_in_folder: concat!("Show in ", seedwell_platform::file_manager!()).into(),
        cancel: "Cancel".into(),
        dismiss: "Dismiss".into(),
        cancel_help: "Cancel transfer and remove tunnel".into(),
        send_title: "Send a File (Single Use)".into(),
        send_placeholder: "Choose a file to send…".into(),
        choose_button: "Choose…".into(),
        select_prompt: "Select".into(),
        temp_copy_label: "Keep a temporary copy".into(),
        temp_copy_help: "Off: reads the file in place (no extra disk space). On: copies the file into Seedwell and deletes the copy when finished.".into(),
        expires_label: "Link expires".into(),
        expiry_options: vec![
            QuickSendExpiryOption { label: "1 hour".into(), seconds: 3_600 },
            QuickSendExpiryOption { label: "24 hours".into(), seconds: 86_400 },
            QuickSendExpiryOption { label: "7 days".into(), seconds: 604_800 },
            QuickSendExpiryOption { label: "Never".into(), seconds: 0 },
        ],
        default_expiry_secs: 86_400,
        create_link: "Create Link".into(),
        insert_link: "Insert Link".into(),
        preparing: "Preparing…".into(),
        link_ready_title: "Single-Use Link".into(),
        link_ready_hint: "Share this link with one Seedwell user. Once downloaded, the tunnel removes itself automatically from both apps.".into(),
        link_copied: "Link copied".into(),
        done: "Done".into(),
        receive_title: "Receive Single-Use File".into(),
        link_label: "Single-use link".into(),
        link_placeholder: "seedwell://send/…".into(),
        download_to_label: "Download to".into(),
        choose_folder_button: "Choose…".into(),
        choose_folder_prompt: "Choose".into(),
        default_folder_button: "Default".into(),
        default_folder_help: "Use Seedwell's default download folder".into(),
        download_button: "Download".into(),
        starting: "Starting…".into(),
        open: "Open".into(),
        download_card_help: "Download single-use file".into(),
    }
}

/// Result of dropping files or text/links onto the Quick Send page.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum QuickSendDropAction {
    /// Start Send File with this path.
    SendFile { path: String },
    /// Start Receive File with this `seedwell://send/…` link.
    ReceiveLink { link: String },
    /// Show a user-visible problem (for example, dropping multiple files).
    Problem { message: String },
    /// Nothing Quick Send can handle.
    Ignore,
}

/// Primary action when clicking an inline Quick Send chat card.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum ChatQuickSendAction {
    None,
    Receive,
    Open,
}

/// Visual tone for an inline Quick Send chat card (decided in Rust so every host maps to its theme).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum ChatQuickSendTone {
    Accent,
    Success,
    Danger,
    Neutral,
}

/// One active quick single-use transfer row, ready for the host to draw.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct QuickSendRow {
    pub id: String,
    pub direction: QuickSendDirection,
    pub status: QuickSendStatus,
    pub file_name: String,
    pub size_text: String,
    /// `0.0` to `1.0`.
    pub progress: f64,
    /// Whether the host should draw a progress bar (`Transferring` or `Finishing`).
    pub show_progress: bool,
    /// Whether the row is in a failed state (drives danger styling).
    pub is_failed: bool,
    pub transferred_text: String,
    pub status_text: String,
    pub speed_text: String,
    pub expires_text: String,
    /// Formatted header summary ("file · size · expires") for single-line hosts.
    pub header_line: String,
    /// Formatted status + speed line ("Downloading from Studio PC · 64% · ↓ 84.2 MB/s").
    pub detail_line: String,
    pub peer_name: String,
    pub path: String,
    /// Whether "Show in Finder / File Explorer" should be offered.
    pub can_reveal: bool,
    pub temp_copy: bool,
    /// Single-use `seedwell://send/…` link (only for unclaimed outgoing transfers).
    pub link: Option<String>,
    pub error: Option<String>,
    /// Label for the row's cancel/dismiss action ("Dismiss" on failure, "Cancel" otherwise).
    pub cancel_label: String,
    /// Tooltip for the row's cancel/dismiss action.
    pub cancel_help: String,
}

/// The Quick Send page model.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct QuickSendPageModel {
    pub title: String,
    pub summary: String,
    pub empty_title: String,
    pub empty_subtitle: String,
    pub send_button: String,
    pub receive_button: String,
    pub default_download_dir: String,
    pub rows: Vec<QuickSendRow>,
}

/// Preview of a pasted or opened `seedwell://send/…` link before the user activates the download.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct QuickSendPreview {
    pub valid: bool,
    pub file_name: String,
    pub size_text: String,
    pub sender_text: String,
    pub expires_text: String,
    pub expired: bool,
    pub problem: Option<String>,
    pub default_download_dir: String,
}

/// Full view state for the Receive Single-Use File dialog/sheet, computed in Rust from the inputs.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct QuickSendReceiveState {
    pub preview: QuickSendPreview,
    pub can_download: bool,
    pub show_default_button: bool,
    pub summary_line: String,
    pub meta_line: String,
    pub button_label: String,
}

/// Live state of a Quick Send link rendered inline inside a chat message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum ChatQuickSendState {
    /// Ready to download (incoming single-use link not yet claimed here).
    Available,
    /// Outgoing tunnel waiting for the single recipient to claim it.
    Waiting,
    /// Transfer actively connecting, sending, downloading, or verifying.
    Transferring,
    /// Downloaded locally and present on disk — the card becomes a local link to the file.
    Downloaded,
    /// Outgoing transfer finished and tunnel closed on both apps.
    Sent,
    /// Expired, cancelled, or downloaded earlier and since moved/removed from disk.
    Unavailable,
    /// Transfer failed with an error.
    Failed,
}

/// One Quick Send link in a chat message, ready for the host to draw as a single download link that transforms into
/// a local file link once downloaded.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct ChatQuickSendCard {
    /// Tunnel id (`FolderId` hex).
    pub id: String,
    /// Original `seedwell://send/…` link (used to open Receive when `state == Available`).
    pub link: String,
    /// Sanitized file name.
    pub file_name: String,
    /// Formatted byte size ("42.8 MB").
    pub size_text: String,
    /// File-type icon.
    pub icon: ChatFileIcon,
    pub state: ChatQuickSendState,
    /// Single-line status/path subtitle decided in Rust.
    pub subtitle: String,
    /// Primary pill label ("Download", "Open", "Cancel", or empty when unavailable).
    pub action_label: String,
    /// Progress `0.0..=1.0` while `state == Transferring`.
    pub progress: Option<f64>,
    /// Local path on this device once downloaded (or source path for outgoing transfers), when present on disk.
    pub local_path: Option<String>,
    /// Whether this device is the sender (`true`) or recipient (`false`).
    pub is_sender: bool,
    /// What clicking the card does (`Receive`, `Open`, or `None`).
    pub primary_action: ChatQuickSendAction,
    /// Visual tone for the card (`Accent`, `Success`, `Danger`, `Neutral`).
    pub tone: ChatQuickSendTone,
    /// Whether a Cancel/Dismiss button should be shown.
    pub can_cancel: bool,
    /// Whether a "Show in Finder / File Explorer" button should be shown.
    pub can_reveal: bool,
    /// Hover tooltip decided in Rust.
    pub help_text: String,
    /// Accessibility label decided in Rust.
    pub accessibility_label: String,
}

impl Eq for ChatQuickSendCard {}

/// Active or persisted quick-send state passed in [`crate::chat_page::ChatPageRead`] so [`crate::chat_page::chat_page_model`]
/// stays pure and deterministic with zero filesystem I/O.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ChatQuickSendSnapshot {
    pub id: String,
    pub direction: QuickSendDirection,
    pub active: bool,
    pub status: QuickSendStatus,
    /// `"completed"`, `"cancelled"`, or `"expired"` when `!active`.
    pub outcome: String,
    pub transferred: u64,
    pub size: u64,
    pub rate_bps: u64,
    pub peer_name: String,
    pub path: String,
    /// Whether `path` exists on disk (checked once in `Core::chat_page_read`).
    pub path_exists: bool,
    pub error: Option<String>,
}

/// Whether clipboard text looks like a `seedwell://send/…` link worth prefilling in the Receive sheet.
#[uniffi::export]
pub fn quick_send_looks_like_link(text: String) -> bool {
    let t = text.trim();
    t.chars().count() < 2_000 && t.to_ascii_lowercase().starts_with(SEND_PREFIX)
}

/// Decides what dropping files or a link onto the Quick Send page should do (identical across all hosts).
#[uniffi::export]
pub fn quick_send_route_drop(paths: Vec<String>, text: Option<String>) -> QuickSendDropAction {
    let files: Vec<String> = paths.into_iter().map(|p| p.trim().to_owned()).filter(|p| !p.is_empty()).collect();
    if files.len() > 1 {
        return QuickSendDropAction::Problem { message: "Drop one file at a time.".into() };
    }
    if let Some(path) = files.into_iter().next() {
        return QuickSendDropAction::SendFile { path };
    }
    if let Some(raw) = text
        && quick_send_looks_like_link(raw.clone())
    {
        return QuickSendDropAction::ReceiveLink { link: raw.trim().to_owned() };
    }
    QuickSendDropAction::Ignore
}

/// Inserts a `seedwell://send/…` link into a chat composer draft on its own line when there is already text,
/// so the message renders the link cleanly as an inline card beneath any note.
#[uniffi::export]
pub fn quick_send_insert_link(draft: String, link: String) -> String {
    if draft.is_empty() {
        link
    } else if draft.ends_with('\n') || draft.ends_with(' ') {
        format!("{draft}{link}")
    } else {
        format!("{draft}\n{link}")
    }
}

/// Whether the Send dialog's Create/Insert button should be enabled.
#[uniffi::export]
pub fn quick_send_can_create(path: String, busy: bool) -> bool {
    !busy && !path.trim().is_empty()
}

fn join_dots(parts: &[&str]) -> String {
    parts.iter().copied().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
}

fn now_s() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |x| x.as_secs())
}

fn format_expires(expires_s: u64, now: u64) -> String {
    if expires_s == 0 {
        return "No expiry".into();
    }
    if expires_s <= now {
        return "Expired".into();
    }
    let rem = expires_s - now;
    if rem >= 86_400 {
        let days = rem.div_ceil(86_400);
        format!("Expires in {days} {}", if days == 1 { "day" } else { "days" })
    } else if rem >= 3_600 {
        let hours = rem.div_ceil(3_600);
        format!("Expires in {hours} {}", if hours == 1 { "hour" } else { "hours" })
    } else {
        let mins = rem.div_ceil(60).max(1);
        format!("Expires in {mins} min")
    }
}

fn row_of(info: &QuickSendInfo, now: u64) -> QuickSendRow {
    let direction = match info.direction {
        NetDir::Sending => QuickSendDirection::Sending,
        NetDir::Receiving => QuickSendDirection::Receiving,
    };
    let status = match info.state {
        NetState::Preparing => QuickSendStatus::Preparing,
        NetState::Waiting => QuickSendStatus::Waiting,
        NetState::Connecting => QuickSendStatus::Connecting,
        NetState::Transferring => QuickSendStatus::Transferring,
        NetState::Finishing => QuickSendStatus::Finishing,
        NetState::Failed => QuickSendStatus::Failed,
    };
    let progress = if info.size == 0 {
        if matches!(status, QuickSendStatus::Finishing) { 1.0 } else { 0.0 }
    } else {
        (info.transferred as f64 / info.size as f64).clamp(0.0, 1.0)
    };
    let pct = (progress * 100.0).round() as u32;
    let speed_text = if status == QuickSendStatus::Transferring && info.rate_bps > 0 {
        let arrow = match direction {
            QuickSendDirection::Sending => "↑",
            QuickSendDirection::Receiving => "↓",
        };
        format!("{arrow} {}", d::rate(info.rate_bps))
    } else {
        String::new()
    };
    let status_text = match status {
        QuickSendStatus::Preparing => "Preparing file…".into(),
        QuickSendStatus::Waiting => {
            if info.temp_copy {
                "Waiting for recipient · Temporary copy".into()
            } else {
                "Waiting for recipient · Reading in place".into()
            }
        }
        QuickSendStatus::Connecting => {
            if info.peer_name.is_empty() {
                "Connecting to sender…".into()
            } else {
                format!("Connecting to {}…", info.peer_name)
            }
        }
        QuickSendStatus::Transferring => {
            let verb = match direction {
                QuickSendDirection::Sending => "Sending",
                QuickSendDirection::Receiving => "Downloading",
            };
            let to_from = if info.peer_name.is_empty() {
                String::new()
            } else {
                match direction {
                    QuickSendDirection::Sending => format!(" to {}", info.peer_name),
                    QuickSendDirection::Receiving => format!(" from {}", info.peer_name),
                }
            };
            format!("{verb}{to_from} · {pct}%")
        }
        QuickSendStatus::Finishing => "Verifying and closing tunnel…".into(),
        QuickSendStatus::Failed => info.error.clone().unwrap_or_else(|| "Transfer failed".into()),
    };

    let size_text = d::bytes(info.size);
    let is_failed = status == QuickSendStatus::Failed;
    let expires_text = if is_failed { String::new() } else { format_expires(info.expires_s, now) };
    let path = info.path.display().to_string();
    let header_line = join_dots(&[&info.file_name, &size_text, &expires_text]);
    let detail_line = join_dots(&[&status_text, &speed_text]);

    QuickSendRow {
        id: info.id.to_string(),
        direction,
        status,
        file_name: info.file_name.clone(),
        size_text,
        progress,
        show_progress: matches!(status, QuickSendStatus::Transferring | QuickSendStatus::Finishing),
        is_failed,
        transferred_text: format!("{} of {}", d::bytes(info.transferred.min(info.size)), d::bytes(info.size)),
        status_text,
        speed_text,
        expires_text,
        header_line,
        detail_line,
        peer_name: info.peer_name.clone(),
        can_reveal: !path.is_empty(),
        path,
        temp_copy: info.temp_copy,
        link: info.link.clone(),
        error: info.error.clone(),
        cancel_label: if is_failed { "Dismiss" } else { "Cancel" }.into(),
        cancel_help: if is_failed { "Dismiss" } else { "Cancel transfer and remove tunnel" }.into(),
    }
}

fn default_download_dir_of(core: &Core) -> String {
    let raw = core.settings.config().folders.download_dir;
    let trimmed = raw.trim();
    let chosen = if trimmed.is_empty() { "~/Downloads" } else { trimmed };
    crate::expand_home(chosen).display().to_string()
}

/// Summary text for the Quick Send page header.
pub(crate) fn quick_send_summary(count: usize) -> String {
    match count {
        0 => "Single-use file transfers".into(),
        1 => "1 active transfer".into(),
        n => format!("{n} active transfers"),
    }
}

#[uniffi::export]
impl Core {
    /// Current Quick Send page model (synchronous, cheap lock-only read for the UI refresh timer).
    pub fn quick_send_page(&self) -> QuickSendPageModel {
        let now = now_s();
        let rows: Vec<QuickSendRow> = self
            .backend
            .sync()
            .service()
            .map(|(h, _)| h.quick_send_list().iter().map(|i| row_of(i, now)).collect())
            .unwrap_or_default();
        QuickSendPageModel {
            title: "Direct".into(),
            summary: quick_send_summary(rows.len()),
            empty_title: "No active one-time transfers".into(),
            empty_subtitle: "Send a file to create a single-use Seedwell link that works over LAN or the Internet and removes itself from both apps once downloaded.".into(),
            send_button: "Send File…".into(),
            receive_button: "Receive Link…".into(),
            default_download_dir: default_download_dir_of(self),
            rows,
        }
    }

    /// Parses and previews a `seedwell://send/…` link without connecting or starting a download.
    pub fn quick_send_inspect(&self, link: String) -> QuickSendPreview {
        let default_download_dir = default_download_dir_of(self);
        let trimmed = link.trim();
        if trimmed.is_empty() {
            return QuickSendPreview {
                valid: false,
                file_name: String::new(),
                size_text: String::new(),
                sender_text: String::new(),
                expires_text: String::new(),
                expired: false,
                problem: None,
                default_download_dir,
            };
        }
        match InviteLink::parse_send(trimmed) {
            Ok((parsed, size)) => {
                let now = now_s();
                let expires_s = parsed.invite.expires_s;
                let expired = expires_s != 0 && now >= expires_s;
                let file_name = parsed
                    .name
                    .as_deref()
                    .map(safe_name)
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| "file".into());
                let sender_name = parsed.reach.as_ref().map(|r| r.name.clone()).unwrap_or_default();
                let sender_text = if sender_name.is_empty() {
                    String::new()
                } else {
                    format!("From {sender_name}")
                };
                let problem = expired.then(|| "This transfer link has expired.".into());
                QuickSendPreview {
                    valid: !expired,
                    file_name,
                    size_text: d::bytes(size),
                    sender_text,
                    expires_text: format_expires(expires_s, now),
                    expired,
                    problem,
                    default_download_dir,
                }
            }
            Err(e) => QuickSendPreview {
                valid: false,
                file_name: String::new(),
                size_text: String::new(),
                sender_text: String::new(),
                expires_text: String::new(),
                expired: false,
                problem: Some(e.to_string()),
                default_download_dir,
            },
        }
    }

    /// Computes the full Receive dialog/sheet view state (validation, preview lines, button states) from the user's inputs.
    pub fn quick_send_receive_state(&self, link: String, dest_dir: String, busy: bool) -> QuickSendReceiveState {
        let preview = self.quick_send_inspect(link);
        let dest = dest_dir.trim();
        let can_download = !busy && preview.valid && !preview.expired && !dest.is_empty();
        let show_default_button = !preview.default_download_dir.is_empty() && dest != preview.default_download_dir;
        let summary_line = if preview.valid {
            format!("{} ({})", preview.file_name, preview.size_text)
        } else {
            String::new()
        };
        let meta_line = if let Some(problem) = &preview.problem {
            problem.clone()
        } else if preview.valid {
            join_dots(&[&preview.sender_text, &preview.expires_text])
        } else {
            String::new()
        };
        let button_label = if busy { "Starting…" } else { "Download" }.into();
        QuickSendReceiveState { preview, can_download, show_default_button, summary_line, meta_line, button_label }
    }

    /// The expanded default download folder used when accepting a quick transfer.
    pub fn quick_send_default_dir(&self) -> String {
        default_download_dir_of(self)
    }

    /// Checks a locally downloaded (or sent) Quick Send file before opening it: returns the path and any safety
    /// confirmation prompt when it is an app, installer, or script (reusing the same check as `chat_file_open`).
    pub fn quick_send_open(&self, path: String) -> Result<ChatFileOpen, CoreError> {
        let trimmed = path.trim();
        let p = Path::new(trimmed);
        if trimmed.is_empty() || !p.exists() {
            return Err(CoreError::Failed {
                message: concat!("The file is no longer on this ", seedwell_platform::computer!(), ".").into(),
            });
        }
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .unwrap_or("file");
        Ok(ChatFileOpen { confirm: open_check(p, name), path: trimmed.to_owned() })
    }
}

/// Extracts valid `seedwell://send/…` links from a chat message body and returns `(cleaned_body, links)`.
///
/// Standalone `seedwell://send/…` lines (bare, `<…>`, or `[…](seedwell://send/…)`) are removed from `cleaned_body` so
/// the raw base32 link does not clutter the chat bubble above the card, while any accompanying note text stays intact.
pub(crate) fn extract_send_links(body: &str) -> (String, Vec<String>) {
    let mut links: Vec<String> = Vec::new();
    let mut kept_lines: Vec<String> = Vec::new();

    for line in body.lines() {
        let trimmed = line.trim();
        if let Some(link) = standalone_send_link(trimmed) {
            if !links.contains(&link) {
                links.push(link);
            }
            continue;
        }
        // Scan inline tokens for any `seedwell://send/…` link embedded in prose.
        let mut cursor = trimmed;
        while let Some(pos) = find_send_prefix(cursor) {
            let rest = &cursor[pos..];
            let end = rest
                .find(|c: char| c.is_whitespace() || matches!(c, '>' | ')' | ']' | '"' | '\''))
                .unwrap_or(rest.len());
            let mut candidate = &rest[..end];
            while candidate.ends_with(['.', ',', ';', ':', '!', '?']) {
                candidate = &candidate[..candidate.len() - 1];
            }
            if InviteLink::parse_send(candidate).is_ok() {
                let s = candidate.to_owned();
                if !links.contains(&s) {
                    links.push(s);
                }
            }
            cursor = &rest[end.max(SEND_PREFIX.len())..];
        }
        kept_lines.push(line.to_owned());
    }

    if links.is_empty() {
        return (body.to_owned(), links);
    }
    let cleaned = kept_lines.join("\n").trim().to_owned();
    (cleaned, links)
}

fn find_send_prefix(s: &str) -> Option<usize> {
    let lower = s.to_ascii_lowercase();
    lower.find(SEND_PREFIX)
}

fn standalone_send_link(trimmed: &str) -> Option<String> {
    if trimmed.is_empty() {
        return None;
    }
    // `<seedwell://send/…>`
    if let Some(inner) = trimmed.strip_prefix('<').and_then(|s| s.strip_suffix('>'))
        && InviteLink::parse_send(inner).is_ok()
    {
        return Some(inner.to_owned());
    }
    // `[label](seedwell://send/…)`
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some((_, after)) = rest.split_once("](")
        && let Some(url) = after.strip_suffix(')')
        && !url.contains(|c: char| c.is_whitespace())
        && InviteLink::parse_send(url).is_ok()
    {
        return Some(url.to_owned());
    }
    // Bare `seedwell://send/…` alone on the line
    if !trimmed.contains(|c: char| c.is_whitespace()) && InviteLink::parse_send(trimmed).is_ok() {
        return Some(trimmed.to_owned());
    }
    None
}

/// One-line preview for a message whose body is only Quick Send link(s): "Final Report.pdf · 42.8 MB".
pub(crate) fn quick_send_preview_line(body: &str) -> Option<String> {
    let (cleaned, links) = extract_send_links(body);
    if !cleaned.is_empty() || links.is_empty() {
        return None;
    }
    let parts: Vec<String> = links
        .iter()
        .filter_map(|l| {
            let (parsed, size) = InviteLink::parse_send(l).ok()?;
            let name = parsed
                .name
                .as_deref()
                .map(safe_name)
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "file".into());
            Some(format!("{name} · {}", d::bytes(size)))
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// Collects live + persisted Quick Send snapshots for all `seedwell://send/…` tunnel ids appearing in `bodies`.
pub(crate) fn snapshots_for_messages<'a>(
    active: &[QuickSendInfo],
    receipts: &HashMap<FolderId, QuickSendReceipt>,
    bodies: impl Iterator<Item = &'a str>,
) -> Vec<ChatQuickSendSnapshot> {
    let mut ids: Vec<FolderId> = Vec::new();
    for b in bodies {
        let (_, links) = extract_send_links(b);
        for l in links {
            if let Ok((parsed, _)) = InviteLink::parse_send(&l) {
                let id = parsed.invite.folder_id();
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
    }
    let mut out = Vec::new();
    for id in ids {
        if let Some(info) = active.iter().find(|i| i.id == id) {
            let direction = match info.direction {
                NetDir::Sending => QuickSendDirection::Sending,
                NetDir::Receiving => QuickSendDirection::Receiving,
            };
            let status = match info.state {
                NetState::Preparing => QuickSendStatus::Preparing,
                NetState::Waiting => QuickSendStatus::Waiting,
                NetState::Connecting => QuickSendStatus::Connecting,
                NetState::Transferring => QuickSendStatus::Transferring,
                NetState::Finishing => QuickSendStatus::Finishing,
                NetState::Failed => QuickSendStatus::Failed,
            };
            let path_exists = info.direction == NetDir::Sending && info.path.exists();
            out.push(ChatQuickSendSnapshot {
                id: id.to_string(),
                direction,
                active: true,
                status,
                outcome: String::new(),
                transferred: info.transferred,
                size: info.size,
                rate_bps: info.rate_bps,
                peer_name: info.peer_name.clone(),
                path: info.path.display().to_string(),
                path_exists,
                error: info.error.clone(),
            });
        } else if let Some(r) = receipts.get(&id) {
            let direction = match r.direction {
                NetDir::Sending => QuickSendDirection::Sending,
                NetDir::Receiving => QuickSendDirection::Receiving,
            };
            let outcome = match r.outcome {
                QuickSendOutcome::Completed => "completed",
                QuickSendOutcome::Cancelled => "cancelled",
                QuickSendOutcome::Expired => "expired",
            };
            let path_exists = r.outcome == QuickSendOutcome::Completed && r.path.exists();
            out.push(ChatQuickSendSnapshot {
                id: r.id.clone(),
                direction,
                active: false,
                status: QuickSendStatus::Finishing,
                outcome: outcome.into(),
                transferred: r.size,
                size: r.size,
                rate_bps: 0,
                peer_name: String::new(),
                path: r.path.display().to_string(),
                path_exists,
                error: None,
            });
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn build_chat_card(
    id: String,
    link: String,
    file_name: String,
    size_text: String,
    icon: ChatFileIcon,
    state: ChatQuickSendState,
    subtitle: String,
    action_label: String,
    progress: Option<f64>,
    local_path: Option<String>,
    is_sender: bool,
) -> ChatQuickSendCard {
    let primary_action = match state {
        ChatQuickSendState::Available => ChatQuickSendAction::Receive,
        ChatQuickSendState::Downloaded | ChatQuickSendState::Sent if local_path.is_some() => ChatQuickSendAction::Open,
        _ => ChatQuickSendAction::None,
    };
    let tone = match state {
        ChatQuickSendState::Available | ChatQuickSendState::Transferring => ChatQuickSendTone::Accent,
        ChatQuickSendState::Downloaded | ChatQuickSendState::Sent => ChatQuickSendTone::Success,
        ChatQuickSendState::Failed => ChatQuickSendTone::Danger,
        ChatQuickSendState::Waiting | ChatQuickSendState::Unavailable => ChatQuickSendTone::Neutral,
    };
    let can_cancel = matches!(state, ChatQuickSendState::Waiting | ChatQuickSendState::Transferring | ChatQuickSendState::Failed)
        && !action_label.is_empty();
    let can_reveal = local_path.is_some() && state != ChatQuickSendState::Unavailable;
    let help_text = match primary_action {
        ChatQuickSendAction::Receive => format!("Click to download {file_name}"),
        ChatQuickSendAction::Open => format!("Click to open {file_name}"),
        ChatQuickSendAction::None => subtitle.clone(),
    };
    let accessibility_label = format!("{file_name}, {subtitle}");
    ChatQuickSendCard {
        id,
        link,
        file_name,
        size_text,
        icon,
        state,
        subtitle,
        action_label,
        progress,
        local_path,
        is_sender,
        primary_action,
        tone,
        can_cancel,
        can_reveal,
        help_text,
        accessibility_label,
    }
}

/// Builds inline [`ChatQuickSendCard`]s for the `seedwell://send/…` links extracted from a chat message.
pub(crate) fn chat_quick_send_cards(
    links: &[String],
    snaps: &[ChatQuickSendSnapshot],
    now: u64,
) -> Vec<ChatQuickSendCard> {
    links
        .iter()
        .filter_map(|raw| {
            let (parsed, size) = InviteLink::parse_send(raw).ok()?;
            let id = parsed.invite.folder_id().to_string();
            let file_name = parsed
                .name
                .as_deref()
                .map(safe_name)
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "file".into());
            let size_text = d::bytes(size);
            let icon = icon_of(&file_name);
            let expires_s = parsed.invite.expires_s;
            let expires_text = format_expires(expires_s, now);

            if let Some(s) = snaps.iter().find(|s| s.id == id) {
                let is_sender = s.direction == QuickSendDirection::Sending;
                if s.active {
                    let progress = if s.size == 0 {
                        if s.status == QuickSendStatus::Finishing { 1.0 } else { 0.0 }
                    } else {
                        (s.transferred as f64 / s.size as f64).clamp(0.0, 1.0)
                    };
                    let pct = (progress * 100.0).round() as u32;
                    let local_path = (is_sender && s.path_exists).then(|| s.path.clone());
                    let (state, subtitle, progress_opt, action_label) = match (is_sender, s.status) {
                        (true, QuickSendStatus::Preparing) => (
                            ChatQuickSendState::Waiting,
                            format!("{size_text} · Preparing file…"),
                            None,
                            "Cancel".into(),
                        ),
                        (true, QuickSendStatus::Waiting) => (
                            ChatQuickSendState::Waiting,
                            format!("{size_text} · Waiting for recipient · {expires_text}"),
                            None,
                            "Cancel".into(),
                        ),
                        (true, QuickSendStatus::Connecting | QuickSendStatus::Transferring) => {
                            let to = if s.peer_name.is_empty() { String::new() } else { format!(" to {}", s.peer_name) };
                            let speed = if s.rate_bps > 0 { format!(" · ↑ {}", d::rate(s.rate_bps)) } else { String::new() };
                            (
                                ChatQuickSendState::Transferring,
                                format!("Sending{to} · {pct}%{speed}"),
                                Some(progress),
                                "Cancel".into(),
                            )
                        }
                        (true, QuickSendStatus::Finishing) => (
                            ChatQuickSendState::Transferring,
                            "Verifying and closing tunnel…".into(),
                            Some(1.0),
                            String::new(),
                        ),
                        (false, QuickSendStatus::Preparing | QuickSendStatus::Waiting | QuickSendStatus::Connecting) => {
                            let from = if s.peer_name.is_empty() { "sender".into() } else { s.peer_name.clone() };
                            (
                                ChatQuickSendState::Transferring,
                                format!("Connecting to {from}…"),
                                Some(0.0),
                                "Cancel".into(),
                            )
                        }
                        (false, QuickSendStatus::Transferring) => {
                            let speed = if s.rate_bps > 0 { format!(" · ↓ {}", d::rate(s.rate_bps)) } else { String::new() };
                            (
                                ChatQuickSendState::Transferring,
                                format!("Downloading {} of {size_text}{speed}", d::bytes(s.transferred.min(s.size))),
                                Some(progress),
                                "Cancel".into(),
                            )
                        }
                        (false, QuickSendStatus::Finishing) => (
                            ChatQuickSendState::Transferring,
                            "Verifying and saving…".into(),
                            Some(1.0),
                            String::new(),
                        ),
                        (_, QuickSendStatus::Failed) => (
                            ChatQuickSendState::Failed,
                            s.error.clone().unwrap_or_else(|| "Transfer failed".into()),
                            None,
                            "Cancel".into(),
                        ),
                    };
                    return Some(build_chat_card(
                        id,
                        raw.clone(),
                        file_name,
                        size_text,
                        icon,
                        state,
                        subtitle,
                        action_label,
                        progress_opt,
                        local_path,
                        is_sender,
                    ));
                }

                // Finished receipt.
                let (state, subtitle, action_label, local_path) = match (s.outcome.as_str(), is_sender) {
                    ("completed", false) if s.path_exists => {
                        let shown = seedwell_platform::dirs::shown(Path::new(&s.path));
                        (
                            ChatQuickSendState::Downloaded,
                            format!("{size_text} · {shown}"),
                            "Open".into(),
                            Some(s.path.clone()),
                        )
                    }
                    ("completed", false) => (
                        ChatQuickSendState::Unavailable,
                        format!("{size_text} · Downloaded (file moved or removed)"),
                        String::new(),
                        None,
                    ),
                    ("completed", true) => (
                        ChatQuickSendState::Sent,
                        format!("{size_text} · Sent · Tunnel closed"),
                        if s.path_exists { "Open".into() } else { String::new() },
                        s.path_exists.then(|| s.path.clone()),
                    ),
                    ("cancelled", _) => (
                        ChatQuickSendState::Unavailable,
                        format!("{size_text} · Cancelled"),
                        String::new(),
                        None,
                    ),
                    ("expired", _) => (
                        ChatQuickSendState::Unavailable,
                        format!("{size_text} · Link expired"),
                        String::new(),
                        None,
                    ),
                    _ => (
                        ChatQuickSendState::Unavailable,
                        format!("{size_text} · Transfer closed"),
                        String::new(),
                        None,
                    ),
                };
                return Some(build_chat_card(
                    id,
                    raw.clone(),
                    file_name,
                    size_text,
                    icon,
                    state,
                    subtitle,
                    action_label,
                    None,
                    local_path,
                    is_sender,
                ));
            }

            // Fresh link with no active local state or receipt yet.
            let expired = expires_s != 0 && now >= expires_s;
            if expired {
                Some(build_chat_card(
                    id,
                    raw.clone(),
                    file_name,
                    size_text.clone(),
                    icon,
                    ChatQuickSendState::Unavailable,
                    format!("{size_text} · Link expired"),
                    String::new(),
                    None,
                    None,
                    false,
                ))
            } else {
                let subtitle = if expires_s == 0 {
                    format!("{size_text} · Single-use download")
                } else {
                    format!("{size_text} · Single-use · {expires_text}")
                };
                Some(build_chat_card(
                    id,
                    raw.clone(),
                    file_name,
                    size_text,
                    icon,
                    ChatQuickSendState::Available,
                    subtitle,
                    "Download".into(),
                    None,
                    None,
                    false,
                ))
            }
        })
        .collect()
}

impl Core {
    /// Creates a single-use outgoing file transfer tunnel (run off the UI thread via `async_calls`).
    /// `expires_secs == 0` means no expiry.
    pub(crate) fn quick_send_create(
        &self,
        path: String,
        make_copy: bool,
        expires_secs: u64,
    ) -> Result<QuickSendRow, CoreError> {
        let (h, rt) = self
            .backend
            .sync()
            .service()
            .ok_or_else(|| CoreError::Failed { message: "Quick Send requires Folder Sync networking to be running.".into() })?;
        let p = crate::expand_home(path.trim());
        let info = rt
            .block_on(h.quick_send_create(p, make_copy, Some(expires_secs)))
            .map_err(|e| CoreError::Failed { message: e.to_string() })?;
        Ok(row_of(&info, now_s()))
    }

    /// Accepts a `seedwell://send/…` link and begins downloading into `dest_dir` (empty = default download folder).
    pub(crate) fn quick_send_receive(&self, link: String, dest_dir: String) -> Result<QuickSendRow, CoreError> {
        let (h, rt) = self
            .backend
            .sync()
            .service()
            .ok_or_else(|| CoreError::Failed { message: "Quick Send requires Folder Sync networking to be running.".into() })?;
        let dest = if dest_dir.trim().is_empty() {
            PathBuf::from(default_download_dir_of(self))
        } else {
            crate::expand_home(dest_dir.trim())
        };
        let info = rt
            .block_on(h.quick_send_receive(link.trim(), dest))
            .map_err(|e| CoreError::Failed { message: e.to_string() })?;
        Ok(row_of(&info, now_s()))
    }

    /// Cancels and removes an active or failed quick transfer.
    pub(crate) fn quick_send_cancel(&self, id: String) -> Result<(), CoreError> {
        let (h, _) = self
            .backend
            .sync()
            .service()
            .ok_or_else(|| CoreError::Failed { message: "Quick Send is not running.".into() })?;
        h.quick_send_cancel(&id)
            .map(|_| ())
            .map_err(|e| CoreError::Failed { message: e.to_string() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use seedwell_sync_proto::keys::FolderSecret;
    use seedwell_sync_proto::members::{LinkKind, Role, Signer, new_invite_for};

    /// Host-like test: pasting a `seedwell://send/…` link previews filename, size and expiry cleanly,
    /// while an expired or wrong-kind link reports a clear problem instead of letting Download enable.
    #[test]
    fn quick_send_link_preview_and_detection() {
        assert!(quick_send_looks_like_link("  SEEDWELL://send/ABCDEF  ".into()));
        assert!(!quick_send_looks_like_link("seedwell://sync/ABCDEF".into()));
        assert!(!quick_send_looks_like_link(format!("seedwell://send/{}", "A".repeat(2_000))));

        let s = FolderSecret::from_bytes([7; 32]);
        let inv = new_invite_for(*s.public_key(), [1; 16], [2; 32], Role::ReadWrite, 1, now_s() + 7_200, now_s(), Signer::Folder, LinkKind::Send, &|m| s.sign(m));
        let link = InviteLink { invite: inv, token_seed: [2; 32], name: Some("handoff.zip".into()), agents: false, reach: None }
            .format_send(5_242_880);
        let (parsed, size) = InviteLink::parse_send(&link).unwrap();
        assert_eq!(parsed.name.as_deref(), Some("handoff.zip"));
        assert_eq!(size, 5_242_880);
        assert_eq!(format_expires(parsed.invite.expires_s, now_s()), "Expires in 2 hours");
        assert_eq!(format_expires(0, now_s()), "No expiry");
        assert_eq!(format_expires(1, now_s()), "Expired");
    }

    /// Chat message quick-send cards: standalone links leave only the caption in the bubble, render as a single
    /// Download link before claiming, show live progress while downloading, and become a local file link once complete.
    #[test]
    fn chat_quick_send_cards_transition_from_download_link_to_local_file_link() {
        let now = 1_800_000_000;
        let s = FolderSecret::from_bytes([9; 32]);
        let inv = new_invite_for(*s.public_key(), [3; 16], [4; 32], Role::ReadWrite, 1, now + 86_400, now, Signer::Folder, LinkKind::Send, &|m| s.sign(m));
        let id = inv.folder_id().to_string();
        let link = InviteLink { invite: inv, token_seed: [4; 32], name: Some("Final Report.pdf".into()), agents: false, reach: None }
            .format_send(42_800_000);

        // Standalone link with caption strips the raw URL line and keeps the note.
        let (cleaned, links) = extract_send_links(&format!("Here is the latest draft.\n{link}"));
        assert_eq!(cleaned, "Here is the latest draft.");
        assert_eq!(links, vec![link.clone()]);

        // Link alone previews as filename · size instead of raw base32 URL.
        assert_eq!(quick_send_preview_line(&link).as_deref(), Some("Final Report.pdf · 43 MB"));

        // 1. Fresh incoming link -> Available single Download link.
        let avail = &chat_quick_send_cards(&links, &[], now)[0];
        assert_eq!(avail.state, ChatQuickSendState::Available);
        assert_eq!(avail.action_label, "Download");
        assert_eq!(avail.icon, ChatFileIcon::Pdf);
        assert!(avail.local_path.is_none());

        // 2. While downloading -> Transferring with progress.
        let dl_snap = ChatQuickSendSnapshot {
            id: id.clone(),
            direction: QuickSendDirection::Receiving,
            active: true,
            status: QuickSendStatus::Transferring,
            outcome: String::new(),
            transferred: 21_400_000,
            size: 42_800_000,
            rate_bps: 12_000_000,
            peer_name: "Studio Mac".into(),
            path: "/tmp/Downloads".into(),
            path_exists: false,
            error: None,
        };
        let dl = &chat_quick_send_cards(&links, &[dl_snap], now)[0];
        assert_eq!(dl.state, ChatQuickSendState::Transferring);
        assert_eq!(dl.progress, Some(0.5));
        assert!(dl.subtitle.contains("Downloading"), "{}", dl.subtitle);

        // 3. Completed download -> transforms into a local link to the downloaded file.
        let done_snap = ChatQuickSendSnapshot {
            id: id.clone(),
            direction: QuickSendDirection::Receiving,
            active: false,
            status: QuickSendStatus::Finishing,
            outcome: "completed".into(),
            transferred: 42_800_000,
            size: 42_800_000,
            rate_bps: 0,
            peer_name: String::new(),
            path: "/tmp/Downloads/Final Report.pdf".into(),
            path_exists: true,
            error: None,
        };
        let done = &chat_quick_send_cards(&links, &[done_snap], now)[0];
        assert_eq!(done.state, ChatQuickSendState::Downloaded);
        assert_eq!(done.action_label, "Open");
        assert_eq!(done.local_path.as_deref(), Some("/tmp/Downloads/Final Report.pdf"));

        // 4. Expired link without local receipt -> Unavailable.
        let exp = &chat_quick_send_cards(&links, &[], now + 100_000)[0];
        assert_eq!(exp.state, ChatQuickSendState::Unavailable);
        assert!(exp.action_label.is_empty());
    }

    /// Host-like test: every Quick Send label and expiry option comes from Rust, with platform-appropriate file manager
    /// naming and row-level cancel/progress flags that prevent host drift or duplicate error strings.
    #[test]
    fn quick_send_texts_and_row_view_model_are_complete() {
        let t = quick_send_texts();
        assert_eq!(
            t.expiry_options.iter().map(|o| (o.label.as_str(), o.seconds)).collect::<Vec<_>>(),
            [("1 hour", 3_600), ("24 hours", 86_400), ("7 days", 604_800), ("Never", 0)]
        );
        assert!(t.expiry_options.iter().any(|o| o.seconds == t.default_expiry_secs));
        #[cfg(target_os = "macos")]
        assert_eq!(t.show_in_folder, "Show in Finder");
        #[cfg(windows)]
        assert_eq!(t.show_in_folder, "Show in File Explorer");
        assert!(!t.send_title.is_empty() && !t.receive_title.is_empty() && !t.link_ready_hint.is_empty());

        let base = QuickSendInfo {
            id: FolderId::of_public_key(&[1; 32]),
            direction: NetDir::Receiving,
            state: NetState::Transferring,
            file_name: "archive.tar".into(),
            size: 1_000,
            transferred: 500,
            rate_bps: 100,
            created_s: 900,
            expires_s: 2_000,
            peer_name: "Studio PC".into(),
            path: PathBuf::from("/tmp/archive.tar"),
            temp_copy: false,
            link: None,
            error: None,
        };
        let active = row_of(&base, 1_000);
        assert!(active.show_progress);
        assert_eq!(active.cancel_label, "Cancel");
        assert!(!active.expires_text.is_empty());

        let failed = row_of(&QuickSendInfo { state: NetState::Failed, error: Some("Disk full".into()), ..base }, 1_000);
        assert!(!failed.show_progress);
        assert!(failed.is_failed);
        assert_eq!(failed.cancel_label, "Dismiss");
        assert_eq!(failed.cancel_help, "Dismiss");
        assert_eq!(failed.status_text, "Disk full");
        assert_eq!(failed.detail_line, "Disk full");
        assert!(failed.expires_text.is_empty(), "failed rows suppress expiry text");

        assert_eq!(quick_send_route_drop(vec!["/tmp/a".into()], None), QuickSendDropAction::SendFile { path: "/tmp/a".into() });
        assert!(matches!(
            quick_send_route_drop(vec!["/tmp/a".into(), "/tmp/b".into()], None),
            QuickSendDropAction::Problem { .. }
        ));
        assert_eq!(
            quick_send_route_drop(vec![], Some("  seedwell://send/ABC  ".into())),
            QuickSendDropAction::ReceiveLink { link: "seedwell://send/ABC".into() }
        );
        assert_eq!(quick_send_route_drop(vec![], Some("https://example.com".into())), QuickSendDropAction::Ignore);

        assert_eq!(quick_send_insert_link("".into(), "seedwell://send/X".into()), "seedwell://send/X");
        assert_eq!(quick_send_insert_link("See attached".into(), "seedwell://send/X".into()), "See attached\nseedwell://send/X");
        assert_eq!(quick_send_insert_link("See:\n".into(), "seedwell://send/X".into()), "See:\nseedwell://send/X");
        assert!(quick_send_can_create("/tmp/a".into(), false));
        assert!(!quick_send_can_create("   ".into(), false));
        assert!(!quick_send_can_create("/tmp/a".into(), true));
    }
}
