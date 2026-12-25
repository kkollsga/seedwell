//! Sync-via-Chat inline folder cards (`seedwell://sync/…` links in chat messages) and private sub-chat dialog
//! copy (docs/CROSS-PLATFORM.md §1).
//!
//! Rust extracts `seedwell://sync/…` links from messages, formats every label/state/action/tooltip, and lists
//! shareable synced folders for the composer's `"Share Folder…"` action. Clicking a card's Join button opens the
//! host's explicit Add Folder confirmation sheet/dialog with the link prefilled — never auto-joining silently.

use seedwell_control::display as d;
use seedwell_sync_proto::members::{InviteLink, LINK_PREFIX};

use crate::sync::{SyncFolder, SyncRole, SyncState};
use crate::sync_text::{role, sync_can_share};

/// Live state of an inline synced-folder invitation card inside a chat message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum ChatSyncFolderState {
    /// Not joined yet and still valid: offers `"Join Folder…"`.
    Available,
    /// Joining on this computer, waiting for admission.
    Joining,
    /// Joined and actively scanning or syncing.
    Syncing,
    /// Joined and up to date.
    Synced,
    /// Invitation link has expired and folder is not joined here.
    Expired,
    /// Joined locally, but currently paused, missing, or in an error state.
    Unavailable,
}

/// Primary action when clicking an inline synced-folder card.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum ChatSyncFolderAction {
    None,
    /// Open the host's explicit Add Folder sheet/dialog prefilled with `link`.
    Join,
    /// Open the joined folder in Finder / File Explorer.
    OpenFolder,
    /// Navigate to Folder Sync to inspect/resume the folder.
    OpenSyncPage,
}

/// Visual tone for an inline synced-folder card (mapped to each host's theme).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum ChatSyncFolderTone {
    Accent,
    Success,
    Danger,
    Neutral,
}

/// One inline `seedwell://sync/…` folder card rendered inside a chat message.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct ChatSyncFolderCard {
    /// The raw `seedwell://sync/…` invitation link.
    pub link: String,
    pub folder_id: String,
    pub folder_name: String,
    pub role_text: String,
    pub channel_name: Option<String>,
    pub state: ChatSyncFolderState,
    pub status_text: String,
    /// `0.0` to `1.0`.
    pub progress: f64,
    pub show_progress: bool,
    pub local_path: Option<String>,
    pub action_label: String,
    pub primary_action: ChatSyncFolderAction,
    pub tone: ChatSyncFolderTone,
    pub can_reveal: bool,
    pub help_text: String,
    pub accessibility_label: String,
}

/// One shareable folder offered by the composer's `"Share Folder…"` picker.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ChatShareFolderChoice {
    pub folder_id: String,
    pub name: String,
    pub detail: String,
    pub default_role: SyncRole,
    pub can_invite_admin: bool,
}

/// All labels and defaults for the composer's `"Share Folder in Chat"` sheet/dialog (same across Mac, Windows, Linux).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ChatShareFolderTexts {
    pub title: String,
    pub folder_label: String,
    pub access_label: String,
    pub read_write_label: String,
    pub read_only_label: String,
    pub empty_message: String,
    pub insert_button: String,
    pub cancel_button: String,
    pub failure_title: String,
    pub default_max_uses: u32,
    pub default_valid_days: u32,
}

/// Labels and defaults for sharing a synced folder into a chat.
#[uniffi::export]
pub fn chat_share_folder_texts() -> ChatShareFolderTexts {
    ChatShareFolderTexts {
        title: "Share Folder in Chat".into(),
        folder_label: "Folder".into(),
        access_label: "Access".into(),
        read_write_label: role(SyncRole::ReadWrite).into(),
        read_only_label: role(SyncRole::ReadOnly).into(),
        empty_message: concat!(
            "No shareable synced folders on this ",
            seedwell_platform::computer!(),
            " yet. Add a folder in Folder Sync first."
        )
        .into(),
        insert_button: "Insert Folder Link".into(),
        cancel_button: "Cancel".into(),
        failure_title: "Could not share folder".into(),
        default_max_uses: 0,
        default_valid_days: 7,
    }
}

/// All labels for adding parent-channel members to an existing private sub-chat.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ChatAddSubchatMemberTexts {
    pub title: String,
    pub subtitle: String,
    pub empty_members: String,
    pub add_button: String,
    pub cancel_button: String,
    pub failure_title: String,
}

/// Labels for adding parent-channel members to a private sub-chat.
#[uniffi::export]
pub fn chat_add_subchat_member_texts(chat_name: String, parent_name: String) -> ChatAddSubchatMemberTexts {
    ChatAddSubchatMemberTexts {
        title: "Add Members".into(),
        subtitle: format!("{chat_name} · from {parent_name}"),
        empty_members: format!("Every member of {parent_name} is already in {chat_name}."),
        add_button: "Add Selected".into(),
        cancel_button: "Cancel".into(),
        failure_title: "Could not add member".into(),
    }
}

/// All labels for the `"New Private Chat…"` sheet/dialog (same copy across Mac, Windows, and Linux).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ChatNewSubchatTexts {
    pub title: String,
    pub subtitle: String,
    pub name_label: String,
    pub name_placeholder: String,
    pub members_label: String,
    pub empty_members: String,
    pub create_button: String,
    pub cancel_button: String,
}

/// Labels for creating a private sub-chat inside `parent_name`.
#[uniffi::export]
pub fn chat_new_subchat_texts(parent_name: String) -> ChatNewSubchatTexts {
    ChatNewSubchatTexts {
        title: "New Private Chat".into(),
        subtitle: format!("Inside {parent_name}"),
        name_label: "Name".into(),
        name_placeholder: "Private chat name".into(),
        members_label: format!("Members from {parent_name}"),
        empty_members: "No other members in this channel yet. You can still start the private chat and add members later.".into(),
        create_button: "Create Private Chat".into(),
        cancel_button: "Cancel".into(),
    }
}

/// Lists every synced folder on this computer that this computer may share into a chat (`sync_can_share`), sorted by
/// name.
#[uniffi::export]
pub fn chat_share_folder_choices(folders: Vec<SyncFolder>) -> Vec<ChatShareFolderChoice> {
    let mut out: Vec<ChatShareFolderChoice> = folders
        .into_iter()
        .filter(|f| sync_can_share(f.role))
        .map(|f| {
            let detail = if f.files > 0 {
                format!("{} {} · {}", f.files, if f.files == 1 { "file" } else { "files" }, d::bytes(f.bytes))
            } else {
                f.path.clone()
            };
            ChatShareFolderChoice {
                folder_id: f.id,
                name: f.name,
                detail,
                default_role: SyncRole::ReadWrite,
                can_invite_admin: f.role == SyncRole::Owner,
            }
        })
        .collect();
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.folder_id.cmp(&b.folder_id)));
    out
}

/// Inserts a `seedwell://sync/…` folder invitation link into a chat composer draft cleanly.
#[uniffi::export]
pub fn chat_insert_sync_link(draft: String, link: String) -> String {
    let link = link.trim();
    if link.is_empty() {
        return draft;
    }
    let trimmed = draft.trim_end();
    if trimmed.is_empty() {
        link.to_string()
    } else {
        format!("{trimmed}\n{link}")
    }
}

fn normalize_sync_link(token: &str) -> Option<String> {
    if token.len() < LINK_PREFIX.len() {
        return None;
    }
    let (prefix, rest) = token.split_at_checked(LINK_PREFIX.len())?;
    if !prefix.eq_ignore_ascii_case(LINK_PREFIX) {
        return None;
    }
    Some(format!("{LINK_PREFIX}{rest}"))
}

fn parse_sync_link(token: &str) -> Option<(InviteLink, Option<String>)> {
    let normalized = normalize_sync_link(token)?;
    if let Ok((folder, channel)) = InviteLink::parse_bundle(&normalized) {
        return Some((folder, channel.and_then(|c| c.name)));
    }
    InviteLink::parse(&normalized).ok().map(|f| (f, None))
}

fn trim_link_trailing(raw: &str) -> &str {
    raw.trim_end_matches(['>', ')', ']', '"', '\'', '.', ',', ';'])
}

fn is_link_char(b: u8) -> bool {
    !b.is_ascii_whitespace() && !matches!(b, b'<' | b'>' | b'"' | b'\'' | b'(' | b')' | b'[' | b']')
}

/// Finds the next ASCII case-insensitive occurrence of `seedwell://sync/` in `s` starting at byte `from`.
fn find_sync_prefix(s: &str, from: usize) -> Option<usize> {
    let hay = s.as_bytes();
    let needle = LINK_PREFIX.as_bytes();
    if from + needle.len() > hay.len() {
        return None;
    }
    for i in from..=(hay.len() - needle.len()) {
        if hay[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            return Some(i);
        }
    }
    None
}

/// Extracts valid `seedwell://sync/…` links (including case-insensitive scheme and Markdown `[label](url)` links)
/// from `body`, preserving exact indentation, spacing, and Markdown formatting while stripping standalone link lines
/// so they draw as inline [`ChatSyncFolderCard`]s.
pub(crate) fn extract_sync_links(body: &str) -> (String, Vec<String>) {
    let mut links = Vec::new();
    let mut kept_lines: Vec<String> = Vec::new();
    let mut in_fence = false;

    for line in body.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            kept_lines.push(line.to_string());
            continue;
        }
        if in_fence {
            kept_lines.push(line.to_string());
            continue;
        }

        let mut out = String::with_capacity(line.len());
        let mut cursor = 0usize;
        let mut line_had_link = false;

        while let Some(pos) = find_sync_prefix(line, cursor) {
            let mut end = pos + LINK_PREFIX.len();
            let bytes = line.as_bytes();
            while end < bytes.len() && is_link_char(bytes[end]) {
                end += 1;
            }
            let raw_cand = trim_link_trailing(&line[pos..end]);
            let cand_end = pos + raw_cand.len();
            let Some(normalized) = normalize_sync_link(raw_cand).filter(|n| parse_sync_link(n).is_some()) else {
                out.push_str(&line[cursor..end]);
                cursor = end;
                continue;
            };

            line_had_link = true;
            if !links.iter().any(|l| l == &normalized) {
                links.push(normalized);
            }

            // Check if wrapped in Markdown `[label](url)`: replace with `label` (or strip if label is empty/same URL).
            let before = &line[cursor..pos];
            let after_is_close_paren = line.as_bytes().get(cand_end) == Some(&b')');
            if after_is_close_paren
                && let Some(label_prefix) = before.strip_suffix("](")
                && let Some(open_bracket) = label_prefix.rfind('[')
            {
                out.push_str(&label_prefix[..open_bracket]);
                let label = &label_prefix[open_bracket + 1..];
                if !label.trim().is_empty() && !label.trim().eq_ignore_ascii_case(raw_cand) {
                    out.push_str(label);
                }
                cursor = cand_end + 1;
                continue;
            }

            // Otherwise strip optional angle brackets `<url>` around the link.
            if before.ends_with('<') && line.as_bytes().get(cand_end) == Some(&b'>') {
                out.push_str(&before[..before.len() - 1]);
                cursor = cand_end + 1;
            } else {
                out.push_str(before);
                cursor = cand_end;
            }
        }

        if !line_had_link {
            kept_lines.push(line.to_string());
        } else {
            out.push_str(&line[cursor..]);
            let residual = out.trim();
            // Standalone link line (or only wrapping punctuation left behind): strip so the card replaces it cleanly.
            if !residual.is_empty() && !residual.chars().all(|c| matches!(c, '<' | '>' | '(' | ')' | '[' | ']' | '"' | '\'')) {
                // Trim only trailing whitespace introduced when stripping an inline link at the end of a line.
                kept_lines.push(out.trim_end().to_string());
            }
        }
    }

    if links.is_empty() {
        return (body.to_string(), links);
    }
    // Trim leading/trailing empty lines created when standalone link lines were stripped, preserving internal
    // indentation and spacing of every surviving line.
    while kept_lines.first().is_some_and(|l| l.trim().is_empty()) {
        kept_lines.remove(0);
    }
    while kept_lines.last().is_some_and(|l| l.trim().is_empty()) {
        kept_lines.pop();
    }
    (kept_lines.join("\n"), links)
}

/// One-line summary for notifications and reply quotes when a message shares a synced folder.
pub(crate) fn chat_sync_folder_preview_line(body: &str) -> Option<String> {
    let (_, links) = extract_sync_links(body);
    let first = links.first()?;
    let (parsed, _) = parse_sync_link(first)?;
    let name = parsed.name.unwrap_or_else(|| "Shared Folder".into());
    let role_str = role(crate::sync::role_of(parsed.invite.role));
    Some(format!("Shared folder: {name} ({role_str})"))
}

/// Builds inline [`ChatSyncFolderCard`]s for extracted `seedwell://sync/…` links against the local `folders` list.
pub(crate) fn chat_sync_folder_cards(links: &[String], folders: &[SyncFolder], now_s: u64) -> Vec<ChatSyncFolderCard> {
    links
        .iter()
        .filter_map(|link| {
            let (parsed, channel_name) = parse_sync_link(link)?;
            let folder_id = parsed.invite.folder_id().to_string();
            let role_text = role(crate::sync::role_of(parsed.invite.role)).to_string();
            let existing = folders.iter().find(|f| f.id == folder_id);
            let folder_name = existing
                .map(|f| f.name.clone())
                .or(parsed.name)
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| "Shared Folder".into());

            if let Some(f) = existing {
                let (state, status_text, progress, show_progress, action_label, primary_action, tone, can_reveal, help_text) = match f.state {
                    SyncState::WaitingForAdmin | SyncState::Starting => (
                        ChatSyncFolderState::Joining,
                        f.progress.clone().unwrap_or_else(|| "Waiting for admission…".into()),
                        0.0,
                        false,
                        "Show in Folder Sync".into(),
                        ChatSyncFolderAction::OpenSyncPage,
                        ChatSyncFolderTone::Accent,
                        false,
                        format!("Open Folder Sync to check {folder_name}"),
                    ),
                    SyncState::Syncing | SyncState::Scanning => {
                        let total = f.bytes.saturating_add(f.need_bytes);
                        let prog = if total > 0 { (f.bytes as f64 / total as f64).clamp(0.0, 1.0) } else { 0.0 };
                        let pct = (prog * 100.0).round() as u32;
                        let st = if f.state == SyncState::Scanning {
                            "Scanning…".into()
                        } else if f.rate_in > 0 {
                            format!("Syncing · {pct}% · ↓ {}", d::rate(f.rate_in))
                        } else {
                            format!("Syncing · {pct}%")
                        };
                        (
                            ChatSyncFolderState::Syncing,
                            st,
                            prog,
                            f.state == SyncState::Syncing,
                            "Open Folder".into(),
                            ChatSyncFolderAction::OpenFolder,
                            ChatSyncFolderTone::Accent,
                            !f.path.is_empty(),
                            format!("Open {folder_name} in {}", seedwell_platform::file_manager!()),
                        )
                    }
                    SyncState::UpToDate | SyncState::WaitingForDevices => {
                        let files_word = if f.files == 1 { "file" } else { "files" };
                        let st = if f.files > 0 {
                            format!("Synced · {} {files_word} · {}", f.files, d::bytes(f.bytes))
                        } else {
                            "Synced".into()
                        };
                        (
                            ChatSyncFolderState::Synced,
                            st,
                            1.0,
                            false,
                            "Open Folder".into(),
                            ChatSyncFolderAction::OpenFolder,
                            ChatSyncFolderTone::Success,
                            !f.path.is_empty(),
                            format!("Open {folder_name} in {}", seedwell_platform::file_manager!()),
                        )
                    }
                    SyncState::Paused | SyncState::Missing | SyncState::Error | SyncState::DeletesHeld => {
                        let st = match f.state {
                            SyncState::Paused => "Paused".into(),
                            SyncState::Missing => "Folder missing".into(),
                            SyncState::DeletesHeld => "Deletes waiting for review".into(),
                            _ => f.error.clone().unwrap_or_else(|| "Sync error".into()),
                        };
                        (
                            ChatSyncFolderState::Unavailable,
                            st,
                            0.0,
                            false,
                            "Show in Folder Sync".into(),
                            ChatSyncFolderAction::OpenSyncPage,
                            ChatSyncFolderTone::Danger,
                            false,
                            format!("Open Folder Sync to inspect {folder_name}"),
                        )
                    }
                };
                let accessibility_label = format!("Shared folder {folder_name}: {status_text}");
                return Some(ChatSyncFolderCard {
                    link: link.clone(),
                    folder_id,
                    folder_name,
                    role_text,
                    channel_name,
                    state,
                    status_text,
                    progress,
                    show_progress,
                    local_path: (!f.path.is_empty()).then(|| f.path.clone()),
                    action_label,
                    primary_action,
                    tone,
                    can_reveal,
                    help_text,
                    accessibility_label,
                });
            }

            if parsed.invite.expired(now_s) {
                let status_text = format!("Invitation expired · {role_text}");
                let accessibility_label = format!("Shared folder {folder_name}: {status_text}");
                return Some(ChatSyncFolderCard {
                    link: link.clone(),
                    folder_id,
                    folder_name,
                    role_text,
                    channel_name,
                    state: ChatSyncFolderState::Expired,
                    status_text,
                    progress: 0.0,
                    show_progress: false,
                    local_path: None,
                    action_label: String::new(),
                    primary_action: ChatSyncFolderAction::None,
                    tone: ChatSyncFolderTone::Neutral,
                    can_reveal: false,
                    help_text: "This folder invitation has expired".into(),
                    accessibility_label,
                });
            }

            let status_text = match &channel_name {
                Some(ch) => format!("Shared folder · {role_text} · with channel {ch}"),
                None => format!("Shared folder · {role_text}"),
            };
            let accessibility_label = format!("Shared folder {folder_name}: {status_text}");
            Some(ChatSyncFolderCard {
                link: link.clone(),
                folder_id,
                folder_name,
                role_text,
                channel_name,
                state: ChatSyncFolderState::Available,
                status_text,
                progress: 0.0,
                show_progress: false,
                local_path: None,
                action_label: "Join Folder…".into(),
                primary_action: ChatSyncFolderAction::Join,
                tone: ChatSyncFolderTone::Accent,
                can_reveal: false,
                help_text: "Choose where to save and join this shared folder".into(),
                accessibility_label,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::SyncAccess;
    use seedwell_sync_proto::keys::FolderSecret;
    use seedwell_sync_proto::members::{Role, Signer, new_invite};

    fn sample_sync_link(expires_s: u64, name: &str) -> (String, String) {
        let secret = FolderSecret::from_bytes([0x42; 32]);
        let inv = new_invite(
            *secret.public_key(),
            [0x11; 16],
            [0x22; 32],
            Role::ReadWrite,
            0,
            expires_s,
            1_000,
            Signer::Folder,
            &|b| secret.sign(b),
        );
        let fid = inv.folder_id().to_string();
        let link = InviteLink { invite: inv, token_seed: [0x22; 32], name: Some(name.into()), agents: false, reach: None }.format();
        (fid, link)
    }

    fn folder_stub(id: String, name: &str, state: SyncState) -> SyncFolder {
        SyncFolder {
            id,
            name: name.into(),
            path: "/tmp/Photos".into(),
            access: SyncAccess::ReadWrite,
            role: SyncRole::ReadWrite,
            share_until_s: None,
            state,
            files: 12,
            bytes: 4096,
            need_files: 0,
            need_bytes: 0,
            rate_in: 0,
            rate_out: 0,
            connected: 1,
            members: 2,
            conflicts: 0,
            lan_only: false,
            issues: vec![],
            error: None,
            last_synced_s: None,
            channel_id: None,
            on_demand: false,
            on_demand_others: false,
            unavailable: 0,
            progress: None,
            problem: None,
            waiting: None,
            gone: vec![],
            can_reshare: false,
            removes_everywhere: false,
            scan: None,
            eta_secs: None,
            deletes_held: None,
        }
    }

    /// Extracting `seedwell://sync/…` links preserves surrounding captions, ignores invalid text, and builds the
    /// right action/state card for available, synced, and expired links.
    #[test]
    fn sync_links_extract_and_render_cards() {
        let (fid, link) = sample_sync_link(10_000, "Photos");
        let body = format!("Here are the trip photos:\n{link}\nAlso seedwell://sync/notvalid");
        let (cleaned, links) = extract_sync_links(&body);
        assert_eq!(links, vec![link.clone()]);
        assert!(cleaned.contains("Here are the trip photos:"));
        assert!(cleaned.contains("seedwell://sync/notvalid"));
        assert!(!cleaned.contains(&link));

        // Available before joining (explicit Join action, never auto-joined).
        let cards = chat_sync_folder_cards(&links, &[], 5_000);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].state, ChatSyncFolderState::Available);
        assert_eq!(cards[0].primary_action, ChatSyncFolderAction::Join);
        assert_eq!(cards[0].folder_name, "Photos");

        // Expired link offers no join action.
        let expired = chat_sync_folder_cards(&links, &[], 20_000);
        assert_eq!(expired[0].state, ChatSyncFolderState::Expired);
        assert_eq!(expired[0].primary_action, ChatSyncFolderAction::None);

        // Already synced locally turns into an Open Folder card.
        let joined = chat_sync_folder_cards(&links, &[folder_stub(fid, "Photos", SyncState::UpToDate)], 5_000);
        assert_eq!(joined[0].state, ChatSyncFolderState::Synced);
        assert_eq!(joined[0].primary_action, ChatSyncFolderAction::OpenFolder);
        assert!(joined[0].can_reveal);

        // Preview line summarizes the shared folder.
        assert_eq!(chat_sync_folder_preview_line(&body).as_deref(), Some("Shared folder: Photos (Read & write)"));
    }

    /// Only folders this computer may share appear in `chat_share_folder_choices`.
    #[test]
    fn share_folder_choices_filters_by_role() {
        let mut owner = folder_stub("a".into(), "Beta", SyncState::UpToDate);
        owner.role = SyncRole::Owner;
        let mut ro = folder_stub("b".into(), "Alpha", SyncState::UpToDate);
        ro.role = SyncRole::ReadOnly;
        let choices = chat_share_folder_choices(vec![owner, ro]);
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].name, "Beta");
        assert!(choices[0].can_invite_admin);
    }

    /// The failure: `extract_sync_links` destroyed Markdown indentation/repeated spaces, failed on uppercase
    /// `SEEDWELL://SYNC/` prefixes, or left broken `[label]()` syntax when a link was inside Markdown link syntax.
    #[test]
    fn extract_sync_links_preserves_markdown_and_handles_case_and_md_links() {
        let (_, link) = sample_sync_link(10_000, "Designs");
        let upper = link.replacen("seedwell://sync/", "SEEDWELL://SYNC/", 1);
        let body = format!(
            "  - Item   with   spaces\nCheck [Project Designs]({link}) now\n```\n  {link}\n```\n{upper}"
        );
        let (cleaned, links) = extract_sync_links(&body);
        assert_eq!(links, vec![link.clone()], "deduplicated and normalized to lowercase scheme");
        assert!(cleaned.starts_with("  - Item   with   spaces\n"), "indentation & spaces preserved: {cleaned:?}");
        assert!(cleaned.contains("Check Project Designs now"), "markdown link replaced with label: {cleaned:?}");
        assert!(cleaned.contains(&format!("```\n  {link}\n```")), "fenced code block untouched: {cleaned:?}");

        let share_texts = chat_share_folder_texts();
        assert_eq!((share_texts.default_max_uses, share_texts.default_valid_days), (0, 7));
        let add_texts = chat_add_subchat_member_texts("Ops".into(), "Team".into());
        assert!(add_texts.subtitle.contains("Ops") && add_texts.subtitle.contains("Team"));
    }
}
