//! Folder sync's words and small decisions (SPEC 7G, 8.2 item 5) that the menu, the window, the modals and the file
//! manager's badges share (docs/CROSS-PLATFORM.md §1): a folder's grey line and status image, roles and what they may
//! do, the members' order and lines, pasted links, invitation links and the sharing period, the add and edit modals'
//! rules, the Share dialog's choices, and the sentences of errors and alerts. A text that names this computer says
//! what the system calls it ("Mac", "PC": `seedwell_platform::computer!`).
//!
//! A date in the user's own style ("1 Nov", "1. nov.") stays the host's, like the time of day: the functions that show
//! one take it already written (`…_day`).

use std::path::{Path, PathBuf};

use seedwell_control::display as d;
use seedwell_platform::fs::TrashError;
use seedwell_platform::{computer, file_manager, trash};

use crate::devices_text::FollowLine;
use crate::files::standard_order;
use crate::sync::{SyncAccess, SyncDevice, SyncFolder, SyncGoneDevice, SyncInvite, SyncLinkInfo, SyncMember, SyncRole, SyncState};
use crate::types::CoreError;

/// Longest folder name the menu shows before the middle is cut.
pub(crate) const TITLE_LIMIT: usize = 40;
/// Active links the Share dialog lists before "and N more".
const LINKS_SHOWN: usize = 6;
const DAY_S: u64 = 86_400;

/// Swift's `.whitespaces`, which the app trimmed with: spaces and tabs, not line breaks.
pub(crate) fn trim_spaces(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() && !matches!(c, '\n' | '\r' | '\u{0B}' | '\u{0C}' | '\u{85}' | '\u{2028}' | '\u{2029}'))
}

// MARK: A folder

/// How far the folder is (0...1): the bytes it has of the bytes it should have. `None` when not known.
pub(crate) fn fraction(f: &SyncFolder) -> Option<f64> {
    (f.bytes > 0 && f.need_bytes <= f.bytes).then(|| (f.bytes - f.need_bytes) as f64 / f.bytes as f64)
}

fn devices(n: u32) -> String {
    d::count(u64::from(n), "device")
}

/// A scan's phase and how far it is (SPEC §7G.2): "Listing · 1234 files (56 GB)" while the tree is walked, "Checking
/// contents · 3 of 407 files · 4.1 of 914 GB" while the files found changed are read; "Scanning…" before it says.
fn scan_words(f: &SyncFolder) -> Vec<String> {
    use crate::sync::SyncScanPhase;
    let Some(s) = &f.scan else { return vec!["Scanning…".into()] };
    if s.phase == SyncScanPhase::CheckingContents && s.check_files > 0 {
        return vec!["Checking contents".into(), format!("{} of {}", s.checked_files.min(s.check_files), d::count(s.check_files, "file")), d::progress(s.checked_bytes.min(s.check_bytes), s.check_bytes)];
    }
    if s.files == 0 {
        return vec!["Listing…".into()];
    }
    vec!["Listing".into(), format!("{} ({})", d::count(s.files, "file"), d::bytes(s.bytes))]
}

/// How far a scan that reads files is (0...1), `None` while it only lists.
fn scan_fraction(f: &SyncFolder) -> Option<f64> {
    let s = f.scan.as_ref().filter(|s| s.phase == crate::sync::SyncScanPhase::CheckingContents && s.check_bytes > 0)?;
    Some(s.checked_bytes.min(s.check_bytes) as f64 / s.check_bytes as f64)
}

pub(crate) fn subtitle(f: &SyncFolder) -> String {
    let conflicts = (f.conflicts > 0).then(|| d::count(u64::from(f.conflicts), "conflict"));
    let after_conflicts = |parts: Vec<String>| conflicts.iter().cloned().chain(parts).collect::<Vec<_>>().join(" · ");
    // Held deletes wait for the user whatever else the folder does (it scans and syncs meanwhile).
    if let Some(h) = &f.deletes_held
        && !matches!(f.state, SyncState::Missing | SyncState::Paused | SyncState::Error)
    {
        return d::deletes_held(h.files, h.of);
    }
    match f.state {
        SyncState::DeletesHeld => f.deletes_held.map_or_else(|| "Waiting for you".into(), |h| d::deletes_held(h.files, h.of)),
        SyncState::Missing => "Folder missing".into(),
        SyncState::Paused => "Paused".into(),
        SyncState::Error => f.error.as_ref().map_or_else(|| "Can't sync".into(), |e| format!("Can't sync · {e}")),
        SyncState::Starting => "Starting…".into(),
        SyncState::Scanning => after_conflicts(scan_words(f)),
        // Whom it waits for, from the core ("Waiting for Mac mini (last seen 3 days ago: …)").
        SyncState::WaitingForDevices => after_conflicts(vec![f.waiting.clone().unwrap_or_else(|| "Waiting for devices".into())]),
        // What the join does now, from the core ("Looking for Anna's Mac mini on the local network…").
        SyncState::WaitingForAdmin => f.progress.clone().unwrap_or_else(|| "Waiting for the owner or an admin".into()),
        SyncState::Syncing => {
            let mut parts = vec!["Syncing".to_string()];
            if let Some(p) = fraction(f) {
                // Never 100 % while it syncs.
                parts.push(format!("{}%", ((p * 100.0) as u64).min(99)));
            } else if f.need_files > 0 {
                parts.push(format!("{} to go", d::count(f.need_files, "file")));
            }
            if f.rate_in > 0 {
                parts.push(d::rate(f.rate_in));
            }
            // The core's steady estimate, in the words of a downloading torrent's menu row ("4 min left"); nothing
            // while it is not known (no "calculating…" on a sync that may be over in a second).
            if let Some(eta) = f.eta_secs {
                parts.push(d::remaining(Some(eta), true));
            }
            after_conflicts(parts)
        }
        // Alone (whom it waits for), or connected to devices that have not listed the folder yet: the core says which.
        SyncState::UpToDate if f.waiting.is_some() => after_conflicts(f.waiting.iter().cloned().collect()),
        SyncState::UpToDate => match (conflicts, f.connected) {
            (Some(c), 0) => c,
            (Some(c), n) => format!("{c} · {}", devices(n)),
            (None, 0) => "Up to date".into(),
            (None, n) => format!("Up to date · {}", devices(n)),
        },
    }
}

/// The grey line under a folder's name: "Up to date · 3 devices", "Syncing · 42% · 12 MB/s · 4 min left", "Waiting
/// for devices", "Folder missing", "1 conflict · 2 devices"; while it joins, what it does ("Trying Anna's Mac mini at
/// …").
#[uniffi::export]
pub fn sync_folder_subtitle(folder: SyncFolder) -> String {
    subtitle(&folder)
}

/// What a joining folder's page says where its members will be: what it does now and, on a line of its own, what
/// went wrong last; the plain sentence when the core said nothing more.
pub(crate) fn join_note(f: &SyncFolder) -> String {
    let mut out = f.progress.clone().unwrap_or_else(|| concat!("Waiting for the folder’s owner or an admin to let this ", seedwell_platform::computer!(), " in").into());
    if let Some(p) = &f.problem {
        out.push_str(&format!("\nLast problem: {p}"));
    }
    out
}

/// A joining folder's note on its page ([`join_note`]).
#[uniffi::export]
pub fn sync_folder_join_note(folder: SyncFolder) -> String {
    join_note(&folder)
}

/// The image at the left of a folder (the menu's rows, the window's list and page).
#[derive(Clone, Copy, Debug, PartialEq, uniffi::Enum)]
pub enum SyncBadge {
    /// A green check.
    UpToDate,
    /// A progress ring, 0...1 (the host draws at least a sliver).
    Progress { fraction: f64 },
    /// Waiting for another device (to come online, or to admit this one): nothing moves until it does. A clock.
    Waiting,
    Paused,
    /// A conflict copy or an error: something for the user to look at.
    Attention,
    Missing,
}

pub(crate) fn badge(f: &SyncFolder) -> SyncBadge {
    match f.state {
        SyncState::Missing => SyncBadge::Missing,
        SyncState::Paused => SyncBadge::Paused,
        SyncState::Error | SyncState::DeletesHeld => SyncBadge::Attention,
        _ if f.conflicts > 0 || f.deletes_held.is_some() => SyncBadge::Attention,
        SyncState::Syncing => SyncBadge::Progress { fraction: fraction(f).unwrap_or(0.0) },
        // Waiting is not progress: a ring would read as "almost done" (or done) while nothing moves (the user,
        // 2026-10-28). The subtitle says what is still to fetch.
        SyncState::WaitingForDevices | SyncState::WaitingForAdmin => SyncBadge::Waiting,
        SyncState::Starting | SyncState::Scanning => SyncBadge::Progress { fraction: scan_fraction(f).unwrap_or(0.0) },
        SyncState::UpToDate => SyncBadge::UpToDate,
    }
}

#[uniffi::export]
pub fn sync_folder_badge(folder: SyncFolder) -> SyncBadge {
    badge(&folder)
}

/// The badge in words, for a screen reader: "up to date", "syncing", "needs attention".
#[uniffi::export]
pub fn sync_badge_label(badge: SyncBadge) -> String {
    match badge {
        SyncBadge::UpToDate => "up to date",
        SyncBadge::Progress { .. } => "syncing",
        SyncBadge::Waiting => "waiting",
        SyncBadge::Paused => "paused",
        SyncBadge::Attention => "needs attention",
        SyncBadge::Missing => "folder missing",
    }
    .into()
}

/// The badge of a synced folder and its files in the file manager (Finder's sync badges, Explorer's overlays).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum SyncFileBadge {
    Synced,
    Syncing,
    Downloading,
    Uploading,
    Paused,
    /// No device to sync with is online.
    Offline,
    Conflict,
    Error,
}

/// A folder's own file-manager badge. A conflict waits for the user: it shows unless something is moving right now.
#[uniffi::export]
pub fn sync_file_badge(folder: SyncFolder) -> SyncFileBadge {
    use SyncFileBadge as B;
    let f = &folder;
    let b = match f.state {
        SyncState::Paused => return B::Paused,
        SyncState::Missing | SyncState::Error => return B::Error,
        // Waits for the user, as a conflict does.
        SyncState::DeletesHeld => return B::Conflict,
        SyncState::Starting | SyncState::Scanning => B::Syncing,
        SyncState::WaitingForDevices | SyncState::WaitingForAdmin => B::Offline,
        SyncState::Syncing => match (f.rate_in > 0 || f.need_files > 0, f.rate_out > 0) {
            (true, false) => B::Downloading,
            (false, true) => B::Uploading,
            _ => B::Syncing,
        },
        SyncState::UpToDate if f.rate_out > 0 => B::Uploading,
        SyncState::UpToDate if f.connected == 0 => B::Offline,
        SyncState::UpToDate => B::Synced,
    };
    if f.conflicts > 0 && matches!(b, B::Synced | B::Uploading | B::Offline) { B::Conflict } else { b }
}

// MARK: Roles and members

/// "Read & write", "Read only", "Encrypted".
#[uniffi::export]
pub fn sync_access_label(access: SyncAccess) -> String {
    match access {
        SyncAccess::ReadWrite => "Read & write",
        SyncAccess::ReadOnly => "Read only",
        SyncAccess::Encrypted => "Encrypted",
    }
    .into()
}

pub(crate) fn role(r: SyncRole) -> &'static str {
    match r {
        SyncRole::Owner => "Owner",
        SyncRole::Admin => "Admin",
        SyncRole::ReadWrite => "Read & write",
        SyncRole::ReadOnly => "Read only",
    }
}

/// A role as people read it: "Owner", "Admin", "Read & write", "Read only".
#[uniffi::export]
pub fn sync_role_label(role: SyncRole) -> String {
    self::role(role).into()
}

/// What a role may do, in one line (the Share dialog and the members' menu).
#[uniffi::export]
pub fn sync_role_note(role: SyncRole) -> String {
    match role {
        SyncRole::Owner => "Can do everything, including changing roles",
        SyncRole::Admin => "Can change files and share the folder",
        SyncRole::ReadWrite => "Can change files",
        SyncRole::ReadOnly => "Receives changes, never sends its own",
    }
    .into()
}

/// The device may share the folder or channel (make invitation links): owners and admins.
#[uniffi::export]
pub fn sync_can_share(role: SyncRole) -> bool {
    matches!(role, SyncRole::Owner | SyncRole::Admin)
}

fn rank(r: SyncRole) -> u8 {
    match r {
        SyncRole::Owner => 0,
        SyncRole::Admin => 1,
        SyncRole::ReadWrite => 2,
        SyncRole::ReadOnly => 3,
    }
}

/// Members in the order a folder or channel page lists them: this computer first, then by role (owners first), then
/// by name (the file manager's order: case aside, numbers by value).
#[uniffi::export]
pub fn sync_members_ordered(members: Vec<SyncMember>) -> Vec<SyncMember> {
    let mut m = members;
    m.sort_by(|a, b| b.is_me.cmp(&a.is_me).then(rank(a.role).cmp(&rank(b.role))).then_with(|| standard_order(&a.name, &b.name)));
    m
}

/// How a device is reached: "Local network", "Through a relay", "Internet".
fn via(v: &str) -> &'static str {
    match v {
        "LAN" => "Local network",
        "Relay" => "Through a relay",
        _ => "Internet",
    }
}

/// A member's grey line: "Local network · Seedwell 0.1.6", "Offline", and "until 1 Nov" when its access ends.
/// `device`: the connected device it is (when it is connected); `expires_day`: the member's `expires_s`, written as
/// the host writes a day. This computer's own line only says when its access ends.
#[uniffi::export]
pub fn sync_member_line(member: SyncMember, device: Option<SyncDevice>, expires_day: Option<String>) -> String {
    let until = expires_day.filter(|_| member.expires_s.is_some()).map(|day| format!("until {day}"));
    if member.is_me {
        return until.map(|u| format!("Access {u}")).unwrap_or_default();
    }
    let reach = device.filter(|_| member.online).map(|d| {
        [via(&d.via), d.client.as_str()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
    });
    [Some(reach.unwrap_or_else(|| "Offline".into())), until, member.removal].into_iter().flatten().collect::<Vec<_>>().join(" · ")
}

/// What a member's row says of a removal this computer (an admin) asked the owners for (SPEC §7G.1).
pub(crate) fn removal_line(asked: &seedwell_sync_net::removals::Asked) -> String {
    match asked {
        seedwell_sync_net::removals::Asked::Waiting => "Removal asked: waiting for the owner".into(),
        seedwell_sync_net::removals::Asked::Refused(why) => format!("The owner did not remove it: {}", sentence(why)),
    }
}

// MARK: Links

/// The core's lowercase reason as a line: a capital first letter, no full stop.
pub(crate) fn sentence(s: &str) -> String {
    let t = trim_spaces(s).trim_end_matches('.');
    let mut c = t.chars();
    c.next().map(|first| first.to_uppercase().chain(c).collect()).unwrap_or_default()
}

pub(crate) fn link_line(text: &str, info: Option<&SyncLinkInfo>, problem: Option<&str>) -> String {
    let t = text.trim();
    if t.is_empty() {
        return String::new();
    }
    let Some(info) = info else {
        if let Some(p) = problem {
            return sentence(p);
        }
        let upper = t.to_uppercase();
        return if ["SWW-", "SWR-", "SWE-"].iter().any(|k| upper.starts_with(k)) {
            "Folders are shared with links now: ask for a seedwell:// link".into()
        } else {
            "Not a Seedwell folder link".into()
        };
    };
    if info.already_synced {
        return concat!("This folder is already synced on this ", computer!()).into();
    }
    if info.expired {
        return "This link has expired: ask for a new one".into();
    }
    let chat = info.channel_name.as_ref().map(|c| {
        format!("with the channel “{c}”{}", if info.channel_joined { " (joined already)" } else { "" })
    });
    [Some(role(info.role).to_string()), info.name.clone(), chat].into_iter().flatten().collect::<Vec<_>>().join(" · ")
}

/// "Read & write · Photos" for a pasted link (and "· with the channel “Family”" when it joins one), or why it cannot
/// be used: the core's `problem` when it gave one ("This link was made by a newer Seedwell…"), an old key, not a
/// link, a folder synced here already, an expired link. Empty while nothing is pasted.
#[uniffi::export]
pub fn sync_link_line(text: String, info: Option<SyncLinkInfo>, problem: Option<String>) -> String {
    link_line(&text, info.as_ref(), problem.as_deref())
}

/// A pasteboard text worth prefilling the add modal with: a `seedwell://sync/` link.
#[uniffi::export]
pub fn sync_looks_like_link(text: String) -> bool {
    let t = text.trim();
    t.chars().count() < 2_000 && t.to_lowercase().starts_with("seedwell://sync/")
}

/// The folder's name a link gives: its name hint, else the first group of its id.
pub(crate) fn suggested_name(info: &SyncLinkInfo) -> String {
    match info.name.as_deref().map(trim_spaces) {
        Some(n) if !n.is_empty() => n.into(),
        _ => info.folder_id.split('-').find(|s| !s.is_empty()).unwrap_or("Folder").into(),
    }
}

#[uniffi::export]
pub fn sync_suggested_name(info: SyncLinkInfo) -> String {
    suggested_name(&info)
}

// MARK: Invitation links and the sharing period

/// Whether an invitation link still admits someone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum SyncInviteState {
    Open,
    Used,
    Expired,
    Revoked,
}

pub(crate) fn invite_state(i: &SyncInvite, now_s: u64) -> SyncInviteState {
    if i.revoked {
        SyncInviteState::Revoked
    } else if i.max_uses > 0 && i.uses >= i.max_uses {
        SyncInviteState::Used
    } else if i.expires_s.is_some_and(|e| e <= now_s) {
        SyncInviteState::Expired
    } else {
        SyncInviteState::Open
    }
}

#[uniffi::export]
pub fn sync_invite_state(invite: SyncInvite, now_unix_s: u64) -> SyncInviteState {
    invite_state(&invite, now_unix_s)
}

/// An invitation link's line in the Share dialog: "Read & write · 0 of 1 used", "· 3 uses, unlimited", or "· Used",
/// "· Expired", "· Revoked".
#[uniffi::export]
pub fn sync_invite_line(invite: SyncInvite, now_unix_s: u64) -> String {
    let i = &invite;
    let state = match invite_state(i, now_unix_s) {
        SyncInviteState::Revoked => "Revoked".into(),
        SyncInviteState::Used => "Used".into(),
        SyncInviteState::Expired => "Expired".into(),
        SyncInviteState::Open if i.max_uses == 0 => format!("{}, unlimited", d::count(u64::from(i.uses), "use")),
        SyncInviteState::Open => format!("{} of {} used", i.uses, i.max_uses),
    };
    format!("{} · {state}", role(i.role))
}

/// The grey line under an open link: "Link until 1 Nov · with the channel “Family”" (empty without either).
/// `expires_day`: the link's `expires_s`, written as the host writes a day.
#[uniffi::export]
pub fn sync_invite_detail(invite: SyncInvite, expires_day: Option<String>) -> String {
    let until = expires_day.filter(|_| invite.expires_s.is_some()).map(|day| format!("Link until {day}"));
    let chat = invite.channel_name.map(|c| format!("with the channel “{c}”"));
    [until, chat].into_iter().flatten().collect::<Vec<_>>().join(" · ")
}

/// The links of the Share dialog: the ones that still admit someone, newest first, at most six; "and 2 more" under
/// them for the rest.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncActiveLinks {
    pub links: Vec<SyncInvite>,
    pub more: Option<String>,
}

#[uniffi::export]
pub fn sync_active_links(invites: Vec<SyncInvite>, now_unix_s: u64) -> SyncActiveLinks {
    let mut open: Vec<SyncInvite> = invites.into_iter().filter(|i| invite_state(i, now_unix_s) == SyncInviteState::Open).collect();
    open.sort_by_key(|i| std::cmp::Reverse(i.created_s));
    let more = open.len().saturating_sub(LINKS_SHOWN);
    open.truncate(LINKS_SHOWN);
    SyncActiveLinks { links: open, more: (more > 0).then(|| format!("and {more} more")) }
}

/// What the Share dialog's next link does, in words: "One Mac can join with this link within 7 days, as Read &
/// write." `uses` and `link_days` 0: no limit. `chat`: the channel the link joins as well.
#[uniffi::export]
pub fn sync_share_summary(role: SyncRole, uses: u32, link_days: u32, chat: Option<String>) -> String {
    let who = match uses {
        1 => concat!("One ", computer!()).to_string(),
        0 => concat!("Any number of ", computer!(), "s").to_string(),
        n => format!(concat!("Up to {} ", computer!(), "s"), n),
    };
    let when = if link_days > 0 { format!(" within {}", d::count(u64::from(link_days), "day")) } else { String::new() };
    let also = chat.map(|c| format!(" It joins the channel “{c}” too.")).unwrap_or_default();
    format!("{who} can join with this link{when}, as {}.{also}", self::role(role))
}

/// The roles a device may hand out with a link: an owner any but Owner (co-owners are made on the folder page), an
/// admin Read & write and Read only. In the order the dialog offers them.
#[uniffi::export]
pub fn sync_share_roles(role: SyncRole) -> Vec<SyncRole> {
    if role == SyncRole::Owner {
        vec![SyncRole::ReadWrite, SyncRole::ReadOnly, SyncRole::Admin]
    } else {
        vec![SyncRole::ReadWrite, SyncRole::ReadOnly]
    }
}

/// One entry of a choice menu: the value and how it reads.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncChoice {
    pub value: u32,
    pub label: String,
}

fn choices(list: &[(u32, &str)]) -> Vec<SyncChoice> {
    list.iter().map(|(value, label)| SyncChoice { value: *value, label: (*label).into() }).collect()
}

/// How often a link may be used when it is not single use (0: unlimited).
#[uniffi::export]
pub fn sync_share_use_choices() -> Vec<SyncChoice> {
    choices(&[(5, "5 times"), (10, "10 times"), (0, "Unlimited")])
}

/// How long a link is valid, and the lengths of a sharing period, in days.
#[uniffi::export]
pub fn sync_share_day_choices() -> Vec<SyncChoice> {
    choices(&[(1, "1 day"), (7, "7 days"), (30, "30 days")])
}

/// The Extend menu of a running sharing period: "+ 1 day", "+ 7 days", "+ 30 days".
#[uniffi::export]
pub fn sync_sharing_extend_choices() -> Vec<SyncChoice> {
    sync_share_day_choices().into_iter().map(|c| SyncChoice { label: format!("+ {}", c.label), ..c }).collect()
}

/// The limits of the next link, 0 = none.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncLinkLimits {
    pub uses: u32,
    pub link_days: u32,
}

/// The next link from the dialog's switches: one use unless "Single use" is off (then `uses`), valid for `link_days`
/// while "Link expires" is on.
#[uniffi::export]
pub fn sync_link_limits(single_use: bool, uses: u32, expires: bool, link_days: u32) -> SyncLinkLimits {
    SyncLinkLimits { uses: if single_use { 1 } else { uses }, link_days: if expires { link_days } else { 0 } }
}

/// The end of a sharing period of `days` started now (Unix seconds); `days` 0: shared with no end (0).
#[uniffi::export]
pub fn sync_sharing_end(days: u32, now_unix_s: u64) -> u64 {
    if days == 0 { 0 } else { now_unix_s + u64::from(days) * DAY_S }
}

/// The end of a sharing period extended by `days` from its current end (or from now, when it ended already). Without
/// a period, one of `days` starts now.
#[uniffi::export]
pub fn sync_sharing_extended(until_s: Option<u64>, days: u32, now_unix_s: u64) -> u64 {
    match until_s {
        Some(until) => until.max(now_unix_s) + u64::from(days) * DAY_S,
        None => sync_sharing_end(days, now_unix_s),
    }
}

/// The time left of a sharing period: "Sharing ends in 6 days, 23 hours", "… in 5 hours, 12 minutes", "… in 12
/// minutes", "Sharing has ended".
#[uniffi::export]
pub fn sync_sharing_countdown(until_s: u64, now_unix_s: u64) -> String {
    if until_s <= now_unix_s {
        return "Sharing has ended".into();
    }
    let left = until_s - now_unix_s;
    let (days, hours, minutes) = (left / DAY_S, left % DAY_S / 3_600, left % 3_600 / 60);
    let parts = if days > 0 {
        [d::count(days, "day"), d::count(hours, "hour")].join(", ")
    } else if hours > 0 {
        [d::count(hours, "hour"), d::count(minutes, "minute")].join(", ")
    } else {
        d::count(minutes.max(1), "minute")
    };
    format!("Sharing ends in {parts}")
}

/// The folder's sharing period under its setting: "When it ends (1 Nov), every Mac but the owners' leaves the
/// folder, and links stop working." `until_day`: the end, written as the host writes a day (`None`: no end). `owner`:
/// this computer sets it.
#[uniffi::export]
pub fn sync_sharing_line(until_day: Option<String>, owner: bool) -> String {
    match until_day {
        Some(day) => format!(concat!("When it ends ({}), every ", computer!(), " but the owners’ leaves the folder, and links stop working."), day),
        None if owner => concat!("Shared until you stop it. ", computer!(), "s you remove keep the files they have.").into(),
        None => "Shared until the owner stops it.".into(),
    }
}

/// The Share dialog of a folder not synced yet (opened from the file manager's Share menu): what Copy Link does
/// first. `path_shown`: the folder as the host shows a path.
#[uniffi::export]
pub fn sync_share_new_note(path_shown: String) -> String {
    format!(concat!("{} is not synced yet. Copy Link starts syncing it from this ", computer!(), ", with you as its owner, and makes the link."), path_shown)
}

// MARK: The add and edit modals

/// The add modal's two ways in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum SyncAddMode {
    /// A folder of this computer, shared from here.
    Local,
    /// A folder someone shared: a pasted link.
    Shared,
}

/// The modes in the order the modal offers them.
#[uniffi::export]
pub fn sync_add_modes() -> Vec<SyncAddMode> {
    vec![SyncAddMode::Local, SyncAddMode::Shared]
}

/// "From this Mac", "Shared with me".
#[uniffi::export]
pub fn sync_add_mode_label(mode: SyncAddMode) -> String {
    match mode {
        SyncAddMode::Local => concat!("From this ", computer!()),
        SyncAddMode::Shared => "Shared with me",
    }
    .into()
}

/// The add modal's choices (SPEC 7G.5). The host keeps it as a value, edits `mode`, `on_demand`, `all_devices` and
/// `read_only` itself and asks the `sync_add_*` functions (and `Core::sync_add_*`) for the rest; `sync_add_window` draws it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncAddForm {
    pub mode: SyncAddMode,
    /// From this computer: the folder chosen.
    pub folder: String,
    /// Shared with me: what was pasted, what it is, why it is not usable (the core's words; none when it is a link
    /// or nothing is pasted), and where it goes.
    pub key: String,
    pub info: Option<SyncLinkInfo>,
    pub problem: Option<String>,
    pub location: String,
    /// The user picked the location: a new link does not move it any more.
    pub location_chosen: bool,
    /// Files on demand (SPEC 7G.11): every file listed, content fetched when opened. From this computer: added, then
    /// switched; shared with me: joined on demand.
    pub on_demand: bool,
    /// The place the core picks for the pasted link (`~/Seedwell/<name>`), offered first in the Location popup.
    pub default_location: Option<String>,
    /// A folder of that name already in that place and not synced (left over from an earlier join, say): offered
    /// next to the new one, which gets a number (`~/Seedwell/Team 2`).
    pub existing_folder: Option<String>,
    /// The pasted link's places (`default_location`, `existing_folder`) are still to be read: they look at the disk,
    /// which may be a network drive that does not answer, so `Core::sync_add_set_link` leaves them out. The host reads
    /// them off its UI thread (`Core::sync_add_places`) and gives the answer to `sync_add_set_places`.
    pub places_pending: bool,
    /// The folder `default_location` goes in was there when the places were read (the location picker opens in it).
    pub default_parent_there: bool,
    /// "On all my devices" for a folder of this computer as it was when the dialog opened (shown only while this
    /// computer is paired with others), and the choice: off by default.
    pub follow: FollowLine,
    pub all_devices: bool,
    /// Its "Read only" for the other devices (SPEC 7G.1; off by default, applied with `all_devices` only).
    pub read_only: bool,
}

/// A fresh form: From this computer, nothing chosen.
#[uniffi::export]
pub fn sync_add_form_new() -> SyncAddForm {
    SyncAddForm {
        mode: SyncAddMode::Local,
        folder: String::new(),
        key: String::new(),
        info: None,
        problem: None,
        location: String::new(),
        location_chosen: false,
        on_demand: false,
        default_location: None,
        existing_folder: None,
        places_pending: false,
        default_parent_there: false,
        follow: crate::devices_text::follow_line_new(&[], false),
        all_devices: false,
        read_only: false,
    }
}

/// The line under the link field (`sync_link_line` of what was pasted).
#[uniffi::export]
pub fn sync_add_key_line(form: SyncAddForm) -> String {
    link_line(&form.key, form.info.as_ref(), form.problem.as_deref())
}

pub(crate) fn key_usable(form: &SyncAddForm) -> bool {
    form.info.as_ref().is_some_and(|i| !i.expired && !i.already_synced)
}

/// The pasted text is a link that can be joined.
#[uniffi::export]
pub fn sync_add_key_usable(form: SyncAddForm) -> bool {
    key_usable(&form)
}

/// Start may be pressed: a folder is chosen, or a usable link is pasted and has a location.
#[uniffi::export]
pub fn sync_add_can_start(form: SyncAddForm) -> bool {
    match form.mode {
        SyncAddMode::Local => !trim_spaces(&form.folder).is_empty(),
        SyncAddMode::Shared => key_usable(&form) && !trim_spaces(&form.location).is_empty(),
    }
}

/// A new link was pasted (`info`: what the core read in it; `problem`: why not, when it read nothing): the location
/// follows it (`default_location`) unless the user chose one.
#[uniffi::export]
pub fn sync_add_set_key(
    form: SyncAddForm,
    text: String,
    info: Option<SyncLinkInfo>,
    default_location: Option<String>,
    problem: Option<String>,
) -> SyncAddForm {
    let location = if form.location_chosen {
        form.location
    } else if info.is_none() {
        String::new()
    } else {
        default_location.clone().unwrap_or_default()
    };
    let problem = if info.is_none() { problem } else { None };
    SyncAddForm { key: text, info, problem, location, default_location, ..form }
}

/// The user chose where the folder goes: `parent`; the folder itself is named after the link.
#[uniffi::export]
pub fn sync_add_choose_parent(form: SyncAddForm, parent: String) -> SyncAddForm {
    let name = form.info.as_ref().map_or_else(|| "Folder".into(), suggested_name);
    SyncAddForm { location: Path::new(&parent).join(name).display().to_string(), location_chosen: true, ..form }
}

/// The path with links resolved, as the file manager names it; a path that is not there stays as it is.
fn real_path(p: &str) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p))
}

/// The folder `name` next to `next` (the new place the core picked for a joined folder) when that name was taken by
/// a folder that exists and is not synced here, so `next` got a number: the one to offer for joining into. `synced`:
/// the paths of the folders synced here. Looks at the disk (and resolves each synced folder's path): never on a host's
/// UI thread (`Core::sync_add_places` calls it).
#[uniffi::export]
pub fn sync_existing_folder(name: String, next: String, synced: Vec<String>) -> Option<String> {
    let plain = Path::new(&next).parent().unwrap_or(Path::new("")).join(&name).display().to_string();
    if plain == next || !Path::new(&plain).is_dir() {
        return None;
    }
    let real = real_path(&plain);
    (!synced.iter().any(|s| real_path(s) == real)).then_some(plain)
}

/// Under the join form's Location: syncing into a folder that exists keeps its files and shares them; else, when a
/// folder of that name is there already (`existing`), that it can be chosen instead of a new one. `existing_shown`:
/// that folder as the host shows a path.
#[uniffi::export]
pub fn sync_location_note(location: String, existing: Option<String>, existing_shown: String) -> Option<String> {
    let existing = existing?;
    Some(if location == existing {
        format!("{existing_shown} exists already. The files in it stay and become part of the shared folder; where they differ from the others’, both versions are kept.")
    } else {
        format!("{existing_shown} exists already. Choose it in Location to sync into it instead of a new folder.")
    })
}

/// Why a folder name cannot be used (the edit modal's rename), or `None` when it can.
#[uniffi::export]
pub fn sync_folder_name_problem(name: String) -> Option<String> {
    let n = trim_spaces(&name);
    if n.is_empty() {
        Some("Give the folder a name.".into())
    } else if n.contains('/') || n.contains(':') {
        Some("A folder name cannot contain “/” or “:”.".into())
    } else if n.starts_with('.') {
        Some("A folder name cannot start with a dot.".into())
    } else if seedwell_platform::fs::name_problem(n).is_some() {
        // What else this system refuses (Windows: more characters, a trailing dot or space, device names).
        Some("A folder name cannot contain \\ * ? \" < > |, end with a dot or a space, or be a device name such as CON.".into())
    } else {
        None
    }
}

/// The edit modal's Share section: what this computer's role lets it do.
#[uniffi::export]
pub fn sync_edit_share_note(role: SyncRole) -> String {
    match role {
        SyncRole::Owner => "You own this folder. Links you make admit devices at the role you pick; roles are changed on the folder page.",
        SyncRole::Admin => "You are an admin: you can make links for others to join.",
        SyncRole::ReadWrite | SyncRole::ReadOnly => "Only the folder’s owner and admins can share it.",
    }
    .into()
}

// MARK: Removing, errors and alerts

/// The question of removing a folder (the menu's confirmation, the folder page). `only_here`: how many of its files no
/// other device is known to hold (`Core::sync_only_here`, asked when the question opens).
#[uniffi::export]
pub fn sync_remove_question(name: String, only_here: u64) -> String {
    format!(concat!("Stop syncing “{}” on this ", computer!(), "? {}"), name, seedwell_control::sync::others_after_removal(only_here))
}

/// The question of removing `folder` ([`sync_remove_question`]), and, when that removes it from Seedwell on the user's
/// other devices too (it is on all of them and this computer owns it), that it does, their files kept.
#[uniffi::export]
pub fn sync_remove_folder_question(folder: SyncFolder, only_here: u64) -> String {
    let q = sync_remove_question(folder.name, only_here);
    if folder.removes_everywhere { format!("{q} {EVERYWHERE}") } else { q }
}

/// What removing a folder on all the user's devices does there, after the question.
const EVERYWHERE: &str = "It is also removed from Seedwell on your other devices; their files stay where they are.";

/// The option of that question.
#[uniffi::export]
pub fn sync_remove_trash_label() -> String {
    concat!("Also move the files to the ", trash!()).into()
}

/// The hover text of Remove under that question, with the option (`trash`) or without.
#[uniffi::export]
pub fn sync_remove_help(trash: bool) -> String {
    if trash { concat!("Stop syncing and move the folder to the ", trash!()) } else { "Stop syncing; the files stay" }.into()
}

/// The plain sentence of a core error ("This folder is no longer synced on this Mac.").
#[uniffi::export]
pub fn core_error_message(error: CoreError) -> String {
    match error {
        CoreError::Failed { message } | CoreError::InvalidSource { message } | CoreError::OnDemand { message, .. } => message,
        CoreError::Invalid { problems } => problems.join("\n"),
        CoreError::NotFound { .. } => concat!("This folder is no longer synced on this ", computer!(), ".").into(),
    }
}

/// An alert: its title and its text.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncAlert {
    pub title: String,
    pub text: String,
}

/// The title of the button that closes an alert. (The Mac's NSAlert gives its own; a host that draws the alert itself
/// uses this.)
#[uniffi::export]
pub fn alert_ok_title() -> String {
    "OK".into()
}

/// The synced folder a path is in (the innermost one), for the file manager's Share menu.
#[uniffi::export]
pub fn sync_folder_containing(folders: Vec<SyncFolder>, path: String) -> Option<SyncFolder> {
    let real = real_path(&path);
    folders.into_iter().filter(|f| real.starts_with(real_path(&f.path))).fold(None, |best: Option<SyncFolder>, f| match best {
        Some(b) if b.path.chars().count() >= f.path.chars().count() => Some(b),
        _ => Some(f),
    })
}

/// Why this computer may not share `folder` (`None`: it may).
#[uniffi::export]
pub fn sync_share_refusal(folder: SyncFolder) -> Option<SyncAlert> {
    (!sync_can_share(folder.role)).then(|| SyncAlert {
        title: format!("Only the owner and admins can share “{}”", folder.name),
        text: format!(concat!("This ", computer!(), " is {} in it. Ask the owner or an admin for a link."), role(folder.role)),
    })
}

/// Stopping a folder failed (`error`: the core's sentence).
#[uniffi::export]
pub fn sync_remove_failed(name: String, error: String) -> SyncAlert {
    SyncAlert { title: format!("Couldn't stop syncing “{name}”"), text: error }
}

/// The folder stopped syncing but could not go to the Trash (`Core::sync_remove` returns it). `path_shown`: where it is,
/// as user-visible text writes a path.
pub(crate) fn sync_trash_failed(name: String, path_shown: String) -> SyncAlert {
    SyncAlert {
        title: format!(concat!("Couldn't move “{}” to the ", trash!()), name),
        text: format!(concat!("It is no longer synced on this ", computer!(), ". Its files are still in {}."), path_shown),
    }
}

/// Why the folder `name` cannot go to the Trash, and what to do instead: the text of [`sync_remove_failed`]. Checked
/// before the folder stops syncing, so it is still synced.
pub(crate) fn sync_trash_refusal(name: &str, e: &TrashError) -> String {
    let instead = format!("Turn off “{}” to stop syncing it", sync_remove_trash_label());
    match e {
        TrashError::OtherVolume { .. } => format!(
            concat!("“{}” is on another volume than the ", trash!(), ", so it can't be moved there. {}, then delete the folder in ", file_manager!(), "."),
            name, instead
        ),
        TrashError::WouldDelete { reason } => format!(
            concat!("The ", trash!(), " would delete “{}” at once instead of keeping it ({}). {}, then delete the folder in ", file_manager!(), "."),
            name, reason, instead
        ),
        TrashError::NoTrash => format!(concat!("There is no ", trash!(), " to move “{}” to. {}."), name, instead),
        TrashError::Io(err) => format!(concat!("“{}” can't be moved to the ", trash!(), " ({}). {}."), name, err, instead),
    }
}

/// Resolving the conflict of `original` failed.
#[uniffi::export]
pub fn sync_resolve_failed(original: String, error: String) -> SyncAlert {
    SyncAlert { title: format!("Couldn't resolve the conflict in “{original}”"), text: error }
}

/// What Restore Files says when some of the files only this computer had cannot come back (`None`: every one comes back
/// from the other devices, nothing to tell).
pub(crate) fn sync_restore_alert(fetching: u64, only_here: u64) -> Option<SyncAlert> {
    (only_here > 0).then(|| SyncAlert {
        title: if only_here == 1 { "1 file can't come back".into() } else { format!("{only_here} files can't come back") },
        text: d::restored(fetching, only_here, computer!()),
    })
}

/// Answering the deletes held in the folder `name` failed (Delete Everywhere or Restore Files).
#[uniffi::export]
pub fn sync_deletes_failed(name: String, error: String) -> SyncAlert {
    SyncAlert { title: format!("Couldn't change the deleted files in “{name}”"), text: error }
}

/// Giving the device `device` another role failed.
#[uniffi::export]
pub fn sync_set_role_failed(device: String, error: String) -> SyncAlert {
    SyncAlert { title: format!("Couldn't change {device}’s role"), text: error }
}

/// What a folder or channel page shows for a member that is gone, and how its owner removes it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncGonePrompt {
    /// "Mac mini was last seen 3 days ago".
    pub line: String,
    /// "Remove from Folder…" (the same words as the member's menu), and its tooltip ("Remove Mac mini from this folder").
    pub button: String,
    pub help: String,
    /// The question: "Remove Mac mini from “Photos”?", what it does, and the button that does it.
    pub title: String,
    pub text: String,
    pub confirm: String,
}

/// The prompt for `device`, gone from the folder (or, with `channel`, the channel) `name`. `now_s`: the clock.
#[uniffi::export]
pub fn sync_gone_prompt(device: SyncGoneDevice, name: String, channel: bool, now_s: u64) -> SyncGonePrompt {
    let who = if device.name.trim().is_empty() { "A device".to_string() } else { device.name.trim().to_string() };
    let line = match device.last_seen_s {
        Some(t) => format!("{who} was last seen {}", d::ago(t, now_s, false).to_lowercase()),
        None => format!(concat!("{} has never connected to this ", computer!()), who),
    };
    let noun = if channel { "channel" } else { "folder" };
    SyncGonePrompt {
        line,
        button: if channel { "Remove from Channel…" } else { "Remove from Folder…" }.into(),
        help: format!("Remove {who} from this {noun}"),
        title: format!("Remove {who} from “{name}”?"),
        text: if channel {
            "It is cut off at once, on every device. It keeps the messages it already has.".into()
        } else {
            "It stops syncing at once, on every device. It keeps the files it already has.".into()
        },
        confirm: "Remove".into(),
    }
}

/// What a folder page shows when every owner and admin of the folder is gone, and the question before sharing it again.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncResharePrompt {
    /// Why: "Nobody can let devices in or change roles any more: …".
    pub note: String,
    /// "Share Again from This Mac…", and its tooltip.
    pub button: String,
    pub help: String,
    pub title: String,
    pub text: String,
    pub confirm: String,
}

/// The prompt of a folder whose owners and admins are all gone (`SyncFolder::can_reshare`).
#[uniffi::export]
pub fn sync_reshare_prompt(folder: SyncFolder) -> SyncResharePrompt {
    let name = &folder.name;
    SyncResharePrompt {
        note: "Nobody can let devices in or change roles any more: every owner and admin of this folder is gone.".into(),
        button: concat!("Share Again from This ", computer!(), "…").into(),
        help: concat!("Make it a new folder owned by this ", computer!(), ", with its files where they are").into(),
        title: format!(concat!("Share “{}” again from this ", computer!(), "?"), name),
        text: format!(
            concat!(
                "“{}” becomes a new folder owned by this ",
                computer!(),
                ", in the same place. Nothing is deleted, moved or downloaded again. This ",
                computer!(),
                " leaves the old folder; the other devices keep it. Then make a link for the devices that should join."
            ),
            name
        ),
        confirm: "Share Again".into(),
    }
}

/// Sharing the folder `name` again failed.
#[uniffi::export]
pub fn sync_reshare_failed(name: String, error: String) -> SyncAlert {
    SyncAlert { title: format!("Couldn't share “{name}” again"), text: error }
}

/// Removing the device `device` from the folder or channel `name` failed.
#[uniffi::export]
pub fn sync_remove_device_failed(device: String, name: String, error: String) -> SyncAlert {
    SyncAlert { title: format!("Couldn't remove {device} from “{name}”"), text: error }
}

// MARK: On-demand folders in the file manager (SPEC 7G.11)

/// The window that asks the user to let on-demand folders into the Finder: macOS starts Seedwell's File Provider
/// switched off, and only the user turns it on (System Settings › General › Login Items & Extensions › File
/// Providers). `button` opens that list; the window notices by itself when the switch is on.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncOnDemandNotice {
    /// The small caption above the title.
    pub caption: String,
    pub title: String,
    pub text: String,
    /// Opens System Settings at the list (`None` once it is on), and its tooltip.
    pub button: Option<String>,
    pub help: String,
    /// Closes the window, and its tooltip.
    pub done: String,
    pub done_help: String,
}

/// The notice while the switch is off (`enabled` false), and what the window says once it is on.
#[uniffi::export]
pub fn sync_on_demand_notice(enabled: bool) -> SyncOnDemandNotice {
    if enabled {
        SyncOnDemandNotice {
            caption: "Folder Sync".into(),
            done: "Done".into(),
            done_help: "Close".into(),
            title: concat!("Seedwell Is in the ", file_manager!()).into(),
            text: concat!(
                "On-demand folders are in the ",
                file_manager!(),
                "’s sidebar, under Locations. Open a file to download it; Remove Download frees its space again."
            )
            .into(),
            button: None,
            help: String::new(),
        }
    } else {
        SyncOnDemandNotice {
            caption: "Folder Sync".into(),
            done: "Done".into(),
            done_help: "Close; the folder page has the way in too".into(),
            title: concat!("Allow Seedwell in the ", file_manager!()).into(),
            text: concat!(
                "macOS asks you once before an on-demand folder shows in the ",
                file_manager!(),
                ". Click Open Settings, then turn on Seedwell under File Providers. This window notices by itself."
            )
            .into(),
            button: Some("Open Settings".into()),
            help: "Open the list in System Settings where Seedwell is switched on".into(),
        }
    }
}

/// A switch of Files on demand, for its note.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum SyncOnDemandChange {
    /// Adding a folder of this computer on demand.
    Add,
    /// Joining a shared folder on demand.
    Join,
    /// An existing folder switched to on demand.
    TurnOn,
    /// An on-demand folder, unchanged.
    Stays,
    /// An on-demand folder switched back to full.
    TurnOff,
}

/// The switch's label, in the add and edit modals.
#[uniffi::export]
pub fn sync_on_demand_label() -> String {
    "Files on demand".into()
}

/// The switch's tooltip.
#[uniffi::export]
pub fn sync_on_demand_help() -> String {
    concat!("Where the files are not, list every file in the ", file_manager!(), " and download each only when it is opened; where they are, they stay").into()
}

/// Where a folder joined on demand is, said plainly where the system decides it: macOS keeps a File Provider folder in
/// its own place, not at the location the user picked.
#[cfg(target_os = "macos")]
const JOIN_PLACE: &str = "macOS keeps such a folder in ~/Library/CloudStorage; the location chosen here is where its files go if you turn Files on demand off. ";
#[cfg(not(target_os = "macos"))]
const JOIN_PLACE: &str = "";

/// Under the switch: what it means, said for the change it makes. `place_shown`: where a folder switched back to full
/// goes (its place), as the host shows a path.
#[uniffi::export]
pub fn sync_on_demand_note(change: SyncOnDemandChange, place_shown: String) -> String {
    let allow = concat!("macOS asks you once to allow Seedwell in the ", file_manager!(), ".");
    match change {
        SyncOnDemandChange::Join => format!(
            concat!(
                "Every file is listed in the ",
                file_manager!(),
                "’s sidebar, under Locations, but its content stays on your other devices until you open it. What you open stays on this ",
                computer!(),
                ". {}{}"
            ),
            JOIN_PLACE, allow
        ),
        // A folder whose files are here keeps them where they are: on demand is for the devices without them, and only
        // those that get it through On all my devices (one that joins with a link chooses in its own dialog).
        SyncOnDemandChange::Add | SyncOnDemandChange::TurnOn => concat!(
            "Every file stays on this ",
            computer!(),
            ", where it is: nothing is moved. Your other devices that get this folder through On all my devices list every file and download each only when it is opened; while On all my devices is off, nothing changes until you turn it on. A device that joins with a link chooses for itself."
        )
        .into(),
        SyncOnDemandChange::Stays => concat!(
            "Every file is listed; content is downloaded when you open it, or always for what you keep on this ",
            computer!(),
            "."
        )
        .into(),
        SyncOnDemandChange::TurnOff => format!(
            concat!("Every file is downloaded to this ", computer!(), " again, into {}. That needs room for the whole folder and can take a while."),
            place_shown
        ),
    }
}

/// Where the folder page says the folder is: an on-demand folder is in the file manager's sidebar (its place on disk
/// is only where it goes if it is switched back or removed). `path_shown`: the place as the host shows a path.
#[uniffi::export]
pub fn sync_place_line(folder: SyncFolder, path_shown: String) -> String {
    if folder.on_demand { concat!("In the ", file_manager!(), "’s sidebar, under Locations").into() } else { path_shown }
}

/// The folder page's line for an on-demand folder while macOS keeps it out of the file manager.
#[uniffi::export]
pub fn sync_on_demand_off_line() -> String {
    concat!("Not in the ", file_manager!(), " yet: macOS shows this folder once you allow Seedwell in System Settings.").into()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A folder of 1 GB, up to date, owned here (tests of this crate build on it).
    pub(crate) fn folder(name: &str, state: SyncState) -> SyncFolder {
        SyncFolder {
            id: format!("ID-{name}"),
            name: name.into(),
            path: format!("/Users/me/Seedwell/{name}"),
            access: SyncAccess::ReadWrite,
            role: SyncRole::Owner,
            share_until_s: None,
            state,
            files: 10,
            bytes: 1_000_000_000,
            need_files: 0,
            need_bytes: 0,
            rate_in: 0,
            rate_out: 0,
            connected: 0,
            members: 0,
            conflicts: 0,
            lan_only: false,
            issues: Vec::new(),
            error: None,
            last_synced_s: None,
            channel_id: None,
            on_demand: false,
            on_demand_others: false,
            unavailable: 0,
            progress: None,
            problem: None,
            waiting: None,
            gone: Vec::new(),
            can_reshare: false,
            removes_everywhere: false,
            scan: None,
            eta_secs: None,
            deletes_held: None,
        }
    }

    fn with(state: SyncState, f: impl FnOnce(&mut SyncFolder)) -> SyncFolder {
        let mut x = folder("Photos", state);
        f(&mut x);
        x
    }

    fn syncing(need: u64, rate: u64) -> SyncFolder {
        with(SyncState::Syncing, |f| {
            f.need_bytes = need;
            f.need_files = if need > 0 { 3 } else { 0 };
            f.rate_in = rate;
        })
    }

    /// A syncing folder's row says the core's time left last, in the words a downloading torrent's menu row uses for
    /// it (`display::remaining`, short). Fails if the time is missing, worded differently from torrents' (the same
    /// label everywhere), shown as "calculating…" while unknown (a sync over in a second would flash it), or shown on
    /// a folder that does not sync.
    #[test]
    fn a_syncing_row_says_the_time_left_like_a_torrent() {
        let timed = |eta| SyncFolder { eta_secs: eta, ..syncing(580_000_000, 12_000_000) };
        let line = subtitle(&timed(Some(240)));
        assert!(line.starts_with("Syncing · 42% · 12 MB/s"), "{line}");
        assert!(line.ends_with(&format!(" · {}", d::remaining(Some(240), true))), "torrents' words, last: {line}");
        let unknown = subtitle(&timed(None));
        assert!(!unknown.contains(&d::remaining(None, true)) && !unknown.contains("left"), "nothing while unknown: {unknown}");
        let done = SyncFolder { eta_secs: Some(240), ..folder("Photos", SyncState::UpToDate) };
        assert!(!subtitle(&done).contains("left"), "an up to date folder has no time left: {}", subtitle(&done));
        let paused = SyncFolder { eta_secs: Some(240), ..folder("Photos", SyncState::Paused) };
        assert_eq!(subtitle(&paused), "Paused");
    }

    /// The failure: a folder that scans for minutes (a big first scan) shows a bare "Scanning…" and an empty ring, so
    /// nobody can tell whether it moves or how long it takes (the user's report, 0.1.18).
    #[test]
    fn a_scan_says_its_phase_and_how_far_it_is() {
        use crate::sync::{SyncScan, SyncScanPhase};
        let scan = |phase, checked_bytes| {
            with(SyncState::Scanning, |f| {
                f.scan = Some(SyncScan { phase, files: 407, bytes: 914_000_000_000, check_files: 407, check_bytes: 914_000_000_000, checked_files: 3, checked_bytes })
            })
        };
        let listing = with(SyncState::Scanning, |f| {
            f.scan = Some(SyncScan { phase: SyncScanPhase::Listing, files: 1234, bytes: 56_000_000_000, check_files: 0, check_bytes: 0, checked_files: 0, checked_bytes: 0 })
        });
        let words = subtitle(&listing);
        assert!(words.contains("Listing") && words.contains("1234 files") && words.contains("56 GB"), "{words}");
        assert_eq!(badge(&listing), SyncBadge::Progress { fraction: 0.0 });
        let checking = scan(SyncScanPhase::CheckingContents, 457_000_000_000);
        let words = subtitle(&checking);
        assert!(words.contains("Checking contents") && words.contains("3 of 407 files") && words.contains("457 of 914 GB"), "{words}");
        assert_eq!(badge(&checking), SyncBadge::Progress { fraction: 0.5 }, "the ring at the bytes read");
    }

    #[test]
    fn row_subtitles_follow_the_state() {
        let up = |connected: u32, conflicts: u32| {
            subtitle(&with(SyncState::UpToDate, |f| {
                f.connected = connected;
                f.conflicts = conflicts;
            }))
        };
        assert_eq!(up(3, 0), "Up to date · 3 devices");
        assert_eq!(up(1, 0), "Up to date · 1 device");
        assert_eq!(up(0, 0), "Up to date");
        assert_eq!(up(2, 1), "1 conflict · 2 devices");
        assert_eq!(up(0, 2), "2 conflicts");
        assert_eq!(subtitle(&syncing(580_000_000, 12_000_000)), "Syncing · 42% · 12 MB/s");
        assert_eq!(subtitle(&with(SyncState::Syncing, |f| f.bytes = 0)), "Syncing", "nothing counted yet");
        assert_eq!(subtitle(&with(SyncState::Syncing, |f| { f.bytes = 0; f.need_files = 3 })), "Syncing · 3 files to go");
        assert_eq!(subtitle(&syncing(1, 0)), "Syncing · 99%", "never 100 % while syncing");
        assert_eq!(subtitle(&with(SyncState::Syncing, |f| f.conflicts = 1)), "1 conflict · Syncing · 99%");
        assert_eq!(subtitle(&folder("A", SyncState::WaitingForDevices)), "Waiting for devices");
        let mini = "Waiting for Mac mini (last seen 3 days ago: nothing answers at 192.168.68.57:55799)";
        assert_eq!(subtitle(&with(SyncState::WaitingForDevices, |f| f.waiting = Some(mini.into()))), mini, "whom it waits for, from the core");
        assert_eq!(subtitle(&with(SyncState::UpToDate, |f| f.waiting = Some(mini.into()))), mini, "up to date as far as it knows, but alone");
        assert_eq!(subtitle(&with(SyncState::UpToDate, |f| { f.waiting = Some(mini.into()); f.conflicts = 1 })), format!("1 conflict · {mini}"));
        assert_eq!(subtitle(&with(SyncState::Paused, |f| f.waiting = Some(mini.into()))), "Paused");
        assert_eq!(subtitle(&with(SyncState::Scanning, |f| f.conflicts = 1)), "1 conflict · Scanning…");
        assert_eq!(subtitle(&folder("A", SyncState::WaitingForAdmin)), "Waiting for the owner or an admin");
        let joining = SyncFolder {
            progress: Some("Trying Anna's Mac mini at 192.168.68.57:55799…".into()),
            problem: Some("Anna's Mac mini at 192.168.68.57:55799: no answer".into()),
            ..folder("A", SyncState::WaitingForAdmin)
        };
        assert_eq!(subtitle(&joining), "Trying Anna's Mac mini at 192.168.68.57:55799…", "the core's sentence");
        assert_eq!(join_note(&joining), "Trying Anna's Mac mini at 192.168.68.57:55799…\nLast problem: Anna's Mac mini at 192.168.68.57:55799: no answer");
        assert!(join_note(&folder("A", SyncState::WaitingForAdmin)).starts_with("Waiting for the folder’s owner or an admin"));
        assert_eq!(subtitle(&folder("A", SyncState::Missing)), "Folder missing");
        assert_eq!(subtitle(&with(SyncState::Paused, |f| f.connected = 2)), "Paused");
        assert_eq!(subtitle(&folder("A", SyncState::Starting)), "Starting…");
        assert_eq!(subtitle(&folder("A", SyncState::Error)), "Can't sync");
        assert_eq!(subtitle(&with(SyncState::Error, |f| f.error = Some("disk full".into()))), "Can't sync · disk full");
    }

    #[test]
    fn a_gone_device_and_a_folder_without_owners_are_offered_what_the_user_can_do() {
        let now = 1_800_000_000;
        let mini = SyncGoneDevice { device_id: "MFZWI3D-X".into(), name: "Mac mini".into(), last_seen_s: Some(now - 3 * 86_400) };
        let p = sync_gone_prompt(mini.clone(), "Photos".into(), false, now);
        assert_eq!(p.line, "Mac mini was last seen 3 days ago");
        assert_eq!((p.button.as_str(), p.help.as_str()), ("Remove from Folder…", "Remove Mac mini from this folder"));
        assert_eq!((p.title.as_str(), p.confirm.as_str()), ("Remove Mac mini from “Photos”?", "Remove"));
        assert!(p.text.contains("keeps the files"));
        let c = sync_gone_prompt(SyncGoneDevice { last_seen_s: None, name: String::new(), ..mini }, "Plans".into(), true, now);
        assert_eq!(c.line, concat!("A device has never connected to this ", computer!()));
        assert_eq!((c.button.as_str(), c.help.as_str()), ("Remove from Channel…", "Remove A device from this channel"));
        assert!(c.text.contains("messages"));
        let r = sync_reshare_prompt(folder("Photos", SyncState::UpToDate));
        assert!(r.note.starts_with("Nobody can let devices in"));
        assert_eq!(r.button, concat!("Share Again from This ", computer!(), "…"));
        assert_eq!(r.title, concat!("Share “Photos” again from this ", computer!(), "?"));
        assert!(r.text.contains("Nothing is deleted, moved or downloaded again"), "{}", r.text);
        assert_eq!(sync_reshare_failed("Photos".into(), "x".into()).title, "Couldn't share “Photos” again");
    }

    #[test]
    fn the_badge_says_what_needs_the_user_first() {
        assert_eq!(badge(&with(SyncState::UpToDate, |f| f.conflicts = 1)), SyncBadge::Attention);
        assert_eq!(badge(&syncing(500_000_000, 0)), SyncBadge::Progress { fraction: 0.5 });
        assert_eq!(badge(&with(SyncState::WaitingForDevices, |f| f.bytes = 0)), SyncBadge::Waiting);
        assert_eq!(badge(&with(SyncState::WaitingForDevices, |f| f.need_bytes = 0)), SyncBadge::Waiting, "has it all: still waiting, not a full ring");
        assert_eq!(badge(&with(SyncState::WaitingForDevices, |f| f.need_bytes = f.bytes / 2)), SyncBadge::Waiting, "half here: waiting, not a ring");
        assert_eq!(badge(&folder("A", SyncState::WaitingForAdmin)), SyncBadge::Waiting);
        assert_eq!(sync_badge_label(SyncBadge::Waiting), "waiting");
        assert_eq!(badge(&folder("A", SyncState::Scanning)), SyncBadge::Progress { fraction: 0.0 });
        assert_eq!(badge(&folder("A", SyncState::Missing)), SyncBadge::Missing);
        assert_eq!(badge(&with(SyncState::Missing, |f| f.conflicts = 1)), SyncBadge::Missing, "missing wins over conflicts");
        assert_eq!(badge(&folder("A", SyncState::Paused)), SyncBadge::Paused);
        assert_eq!(badge(&folder("A", SyncState::Error)), SyncBadge::Attention);
        assert_eq!(badge(&folder("A", SyncState::UpToDate)), SyncBadge::UpToDate);
        assert_eq!(sync_badge_label(SyncBadge::Progress { fraction: 0.3 }), "syncing");
        assert_eq!(sync_badge_label(SyncBadge::Attention), "needs attention");
    }

    #[test]
    fn the_file_manager_badge_shows_what_moves_and_a_conflict_when_nothing_does() {
        use SyncFileBadge as B;
        let b = |state, f: &dyn Fn(&mut SyncFolder)| {
            let mut x = folder("A", state);
            f(&mut x);
            sync_file_badge(x)
        };
        assert_eq!(b(SyncState::UpToDate, &|f| f.connected = 2), B::Synced);
        assert_eq!(b(SyncState::UpToDate, &|_| {}), B::Offline, "no device online");
        assert_eq!(b(SyncState::UpToDate, &|f| f.rate_out = 5), B::Uploading);
        assert_eq!(b(SyncState::Syncing, &|f| f.rate_in = 5), B::Downloading);
        assert_eq!(b(SyncState::Syncing, &|f| f.need_files = 2), B::Downloading);
        assert_eq!(b(SyncState::Syncing, &|f| { f.rate_in = 5; f.rate_out = 5 }), B::Syncing);
        assert_eq!(b(SyncState::Syncing, &|f| f.rate_out = 5), B::Uploading);
        assert_eq!(b(SyncState::Syncing, &|_| {}), B::Syncing);
        assert_eq!(b(SyncState::Scanning, &|_| {}), B::Syncing);
        assert_eq!(b(SyncState::WaitingForAdmin, &|_| {}), B::Offline);
        assert_eq!(b(SyncState::Paused, &|f| f.conflicts = 1), B::Paused);
        assert_eq!(b(SyncState::Missing, &|_| {}), B::Error);
        assert_eq!(b(SyncState::Error, &|_| {}), B::Error);
        assert_eq!(b(SyncState::UpToDate, &|f| { f.connected = 1; f.conflicts = 1 }), B::Conflict);
        assert_eq!(b(SyncState::WaitingForDevices, &|f| f.conflicts = 1), B::Conflict);
        assert_eq!(b(SyncState::Syncing, &|f| { f.rate_in = 5; f.conflicts = 1 }), B::Downloading, "moving wins over a conflict");
    }

    fn link(role: SyncRole, name: Option<&str>) -> SyncLinkInfo {
        SyncLinkInfo {
            role,
            name: name.map(Into::into),
            folder_id: "MFZWI3D-BONSGYC".into(),
            already_synced: false,
            expires_s: None,
            expired: false,
            channel_name: None,
            channel_joined: false,
        }
    }

    #[test]
    fn pasted_links_are_shown_for_what_they_are() {
        let line = |text: &str, info: Option<SyncLinkInfo>| link_line(text, info.as_ref(), None);
        assert_eq!(line("seedwell://sync/ABC", Some(link(SyncRole::ReadWrite, Some("Photos")))), "Read & write · Photos");
        let chat = SyncLinkInfo { channel_name: Some("Family".into()), ..link(SyncRole::ReadWrite, Some("Photos")) };
        assert_eq!(line("seedwell://sync/ABC", Some(chat)), "Read & write · Photos · with the channel “Family”", "one link joins the folder and its chat");
        let joined = SyncLinkInfo { channel_name: Some("Family".into()), channel_joined: true, ..link(SyncRole::ReadOnly, None) };
        assert_eq!(line("seedwell://sync/ABC", Some(joined)), "Read only · with the channel “Family” (joined already)");
        assert_eq!(line("seedwell://sync/ABC", Some(link(SyncRole::ReadOnly, None))), "Read only");
        assert_eq!(line("hello", None), "Not a Seedwell folder link");
        assert_eq!(line("SWW-ABCDEF", None), "Folders are shared with links now: ask for a seedwell:// link");
        assert_eq!(line("swr-abcdef", None), "Folders are shared with links now: ask for a seedwell:// link");
        assert_eq!(line("  ", None), "");
        assert_eq!(
            sync_link_line("seedwell://sync/9ABC".into(), None, Some("this link was made by a newer Seedwell: update Seedwell to use it.".into())),
            "This link was made by a newer Seedwell: update Seedwell to use it",
            "the core's reason, as a line"
        );
        let mine = SyncLinkInfo { already_synced: true, ..link(SyncRole::ReadWrite, None) };
        assert_eq!(line("x", Some(mine)), concat!("This folder is already synced on this ", computer!()));
        let old = SyncLinkInfo { expired: true, ..link(SyncRole::ReadWrite, None) };
        assert_eq!(line("x", Some(old)), "This link has expired: ask for a new one");
        assert!(sync_looks_like_link(" seedwell://sync/ABC?name=x\n".into()));
        assert!(sync_looks_like_link("SEEDWELL://SYNC/ABC".into()));
        assert!(!sync_looks_like_link("SWR-abc".into()), "bare keys are not links");
        assert!(!sync_looks_like_link("https://example.com".into()));
        assert!(!sync_looks_like_link("magnet:?xt=urn:btih:abc".into()));
        assert!(!sync_looks_like_link(format!("seedwell://sync/{}", "A".repeat(2_000))), "a whole document is no link");
    }

    #[test]
    fn a_reason_reads_as_a_line() {
        assert_eq!(sentence("  disk full.. "), "Disk full");
        assert_eq!(sentence("éclair"), "Éclair");
        assert_eq!(sentence(""), "");
        assert_eq!(sentence("..."), "");
    }

    #[test]
    fn a_link_names_its_folder_by_its_hint_or_its_id() {
        assert_eq!(suggested_name(&link(SyncRole::ReadOnly, None)), "MFZWI3D");
        assert_eq!(suggested_name(&link(SyncRole::ReadOnly, Some("  Photos "))), "Photos");
        assert_eq!(suggested_name(&link(SyncRole::ReadOnly, Some("  "))), "MFZWI3D");
        assert_eq!(suggested_name(&SyncLinkInfo { folder_id: "-X-Y".into(), ..link(SyncRole::ReadOnly, None) }), "X");
        assert_eq!(suggested_name(&SyncLinkInfo { folder_id: String::new(), ..link(SyncRole::ReadOnly, None) }), "Folder");
    }

    const NOW: u64 = 1_800_000_000;

    fn invite(uses: u32, max: u32, expires: Option<u64>, revoked: bool, chat: Option<&str>) -> SyncInvite {
        SyncInvite {
            id: format!("I{uses}{max}"),
            link: "seedwell://sync/I".into(),
            role: SyncRole::ReadWrite,
            max_uses: max,
            uses,
            expires_s: expires,
            created_s: NOW - 60,
            revoked,
            channel_id: chat.map(|c| format!("C-{c}")),
            channel_name: chat.map(Into::into),
        }
    }

    #[test]
    fn invitation_links_say_what_is_left() {
        let line = |i: SyncInvite| sync_invite_line(i, NOW);
        assert_eq!(invite_state(&invite(0, 1, None, false, None), NOW), SyncInviteState::Open);
        assert_eq!(line(invite(0, 1, None, false, None)), "Read & write · 0 of 1 used");
        assert_eq!(invite_state(&invite(1, 1, None, false, None), NOW), SyncInviteState::Used, "a single-use link is spent once used");
        assert_eq!(line(invite(1, 1, None, false, None)), "Read & write · Used");
        assert_eq!(line(invite(3, 0, None, false, None)), "Read & write · 3 uses, unlimited");
        assert_eq!(line(invite(1, 0, None, false, None)), "Read & write · 1 use, unlimited");
        assert_eq!(sync_invite_state(invite(0, 1, Some(NOW), false, None), NOW), SyncInviteState::Expired);
        assert_eq!(line(invite(0, 1, Some(NOW), false, None)), "Read & write · Expired");
        assert_eq!(invite_state(&invite(0, 1, Some(NOW + 1), false, None), NOW), SyncInviteState::Open);
        assert_eq!(line(invite(1, 1, Some(NOW), true, None)), "Read & write · Revoked", "revoked says so first");
        assert_eq!(sync_invite_detail(invite(0, 5, Some(NOW + DAY_S), false, None), Some("1 Nov".into())), "Link until 1 Nov");
        assert_eq!(sync_invite_detail(invite(0, 1, None, false, None), None), "", "no dates, no line");
        assert_eq!(sync_invite_detail(invite(0, 1, None, false, None), Some("1 Nov".into())), "", "a day without an end is not shown");
        assert_eq!(sync_invite_detail(invite(0, 1, None, false, Some("Family")), None), "with the channel “Family”");
        assert_eq!(
            sync_invite_detail(invite(0, 1, Some(NOW + 5), false, Some("Family")), Some("2 Nov".into())),
            "Link until 2 Nov · with the channel “Family”"
        );
    }

    #[test]
    fn the_share_dialog_lists_open_links_newest_first_and_counts_the_rest() {
        let mut list: Vec<SyncInvite> = (0..9)
            .map(|n| SyncInvite { id: format!("L{n}"), created_s: NOW - 100 + n, ..invite(0, 1, None, false, None) })
            .collect();
        list.push(SyncInvite { id: "used".into(), created_s: NOW, ..invite(1, 1, None, false, None) });
        list.push(SyncInvite { id: "revoked".into(), created_s: NOW, ..invite(0, 1, None, true, None) });
        let a = sync_active_links(list, NOW);
        assert_eq!(a.links.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["L8", "L7", "L6", "L5", "L4", "L3"]);
        assert_eq!(a.more.as_deref(), Some("and 3 more"));
        let few = sync_active_links(vec![invite(0, 1, None, false, None)], NOW);
        assert_eq!((few.links.len(), few.more), (1, None));
    }

    #[test]
    fn the_share_dialog_says_what_the_next_link_does() {
        let c = computer!();
        assert_eq!(
            sync_share_summary(SyncRole::ReadWrite, 1, 7, None),
            format!("One {c} can join with this link within 7 days, as Read & write.")
        );
        assert_eq!(sync_share_summary(SyncRole::ReadOnly, 0, 0, None), format!("Any number of {c}s can join with this link, as Read only."));
        assert_eq!(sync_share_summary(SyncRole::Admin, 5, 1, None), format!("Up to 5 {c}s can join with this link within 1 day, as Admin."));
        assert_eq!(
            sync_share_summary(SyncRole::ReadWrite, 1, 7, Some("Photos".into())),
            format!("One {c} can join with this link within 7 days, as Read & write. It joins the channel “Photos” too.")
        );
        assert_eq!(sync_link_limits(true, 5, true, 7), SyncLinkLimits { uses: 1, link_days: 7 });
        assert_eq!(sync_link_limits(false, 10, false, 7), SyncLinkLimits { uses: 10, link_days: 0 });
        assert_eq!(sync_share_roles(SyncRole::Owner), [SyncRole::ReadWrite, SyncRole::ReadOnly, SyncRole::Admin]);
        assert_eq!(sync_share_roles(SyncRole::Admin), [SyncRole::ReadWrite, SyncRole::ReadOnly]);
        let labels = |v: Vec<SyncChoice>| v.into_iter().map(|c| (c.value, c.label)).collect::<Vec<_>>();
        assert_eq!(labels(sync_share_use_choices()), [(5, "5 times".into()), (10, "10 times".into()), (0, "Unlimited".into())]);
        assert_eq!(labels(sync_share_day_choices()), [(1, "1 day".into()), (7, "7 days".into()), (30, "30 days".into())]);
        assert_eq!(labels(sync_sharing_extend_choices())[0], (1, "+ 1 day".into()));
    }

    #[test]
    fn the_sharing_period_counts_down_and_extends_from_its_end() {
        let t = NOW;
        assert_eq!(sync_sharing_countdown(t + 6 * DAY_S + 23 * 3_600 + 59 * 60, t), "Sharing ends in 6 days, 23 hours");
        assert_eq!(sync_sharing_countdown(t + 2 * DAY_S + 30, t), "Sharing ends in 2 days, 0 hours");
        assert_eq!(sync_sharing_countdown(t + 5 * 3_600 + 12 * 60, t), "Sharing ends in 5 hours, 12 minutes");
        assert_eq!(sync_sharing_countdown(t + 30, t), "Sharing ends in 1 minute");
        assert_eq!(sync_sharing_countdown(t + 12 * 60, t), "Sharing ends in 12 minutes");
        assert_eq!(sync_sharing_countdown(t, t), "Sharing has ended");
        assert_eq!(sync_sharing_countdown(t - 5, t), "Sharing has ended");
        assert_eq!(sync_sharing_line(None, false), "Shared until the owner stops it.");
        assert_eq!(sync_sharing_line(None, true), format!("Shared until you stop it. {}s you remove keep the files they have.", computer!()));
        assert_eq!(
            sync_sharing_line(Some("1 Nov".into()), true),
            format!("When it ends (1 Nov), every {} but the owners’ leaves the folder, and links stop working.", computer!())
        );
        assert_eq!(sync_sharing_end(7, t), t + 7 * DAY_S);
        assert_eq!(sync_sharing_end(0, t), 0, "no end");
        assert_eq!(sync_sharing_extended(Some(t + DAY_S), 7, t), t + 8 * DAY_S, "from the current end");
        assert_eq!(sync_sharing_extended(Some(t - DAY_S), 1, t), t + DAY_S, "an end in the past extends from now");
        assert_eq!(sync_sharing_extended(None, 30, t), t + 30 * DAY_S);
    }

    fn member(name: &str, role: SyncRole, me: bool) -> SyncMember {
        SyncMember { device_id: name.into(), name: name.into(), user: String::new(), role, online: true, is_me: me, expires_s: None, removal: None, removal_waiting: false }
    }

    #[test]
    fn roles_decide_who_shares_and_members_are_listed_mine_first_then_by_role() {
        assert!(sync_can_share(SyncRole::Owner) && sync_can_share(SyncRole::Admin));
        assert!(!sync_can_share(SyncRole::ReadWrite) && !sync_can_share(SyncRole::ReadOnly));
        let ordered = sync_members_ordered(vec![
            member("Zed", SyncRole::ReadOnly, false),
            member("Bo", SyncRole::Admin, false),
            member("Me", SyncRole::ReadWrite, true),
            member("Al", SyncRole::Owner, false),
            member("ann", SyncRole::Admin, false),
            member("Mac 10", SyncRole::ReadOnly, false),
            member("Mac 9", SyncRole::ReadOnly, false),
        ]);
        let names: Vec<_> = ordered.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["Me", "Al", "ann", "Bo", "Mac 9", "Mac 10", "Zed"], "case aside, numbers by value");
        assert_eq!(sync_role_label(SyncRole::ReadWrite), "Read & write");
        assert_eq!(sync_role_note(SyncRole::ReadOnly), "Receives changes, never sends its own");
        assert_eq!(sync_access_label(SyncAccess::Encrypted), "Encrypted");
    }

    #[test]
    fn a_members_line_says_how_it_is_reached_and_until_when() {
        let me = member("Me", SyncRole::ReadWrite, true);
        assert_eq!(sync_member_line(me.clone(), None, None), "", "this computer's role is on the right already");
        let mine_until = SyncMember { expires_s: Some(NOW), ..me };
        assert_eq!(sync_member_line(mine_until, None, Some("1 Nov".into())), "Access until 1 Nov");
        let off = SyncMember { online: false, ..member("X", SyncRole::ReadOnly, false) };
        assert_eq!(sync_member_line(off.clone(), None, None), "Offline");
        let guest = SyncMember { expires_s: Some(NOW), ..off };
        assert_eq!(sync_member_line(guest.clone(), None, Some("1 Nov".into())), "Offline · until 1 Nov", "time-limited access shows its end");
        // A removal this computer (an admin) asked the owner for: waiting, or refused and why.
        let asked = SyncMember { removal: Some(removal_line(&seedwell_sync_net::removals::Asked::Waiting)), ..guest.clone() };
        assert_eq!(sync_member_line(asked, None, None), "Offline · Removal asked: waiting for the owner");
        let refused = removal_line(&seedwell_sync_net::removals::Asked::Refused("only an admin of the folder can ask its owner to remove a device".into()));
        assert_eq!(refused, "The owner did not remove it: Only an admin of the folder can ask its owner to remove a device");
        let dev = |via: &str, client: &str| SyncDevice {
            id: "X".into(),
            name: "X".into(),
            client: client.into(),
            address: String::new(),
            via: via.into(),
            folders: Vec::new(),
            rx_bytes: 0,
            tx_bytes: 0,
        };
        let on = member("X", SyncRole::ReadOnly, false);
        assert_eq!(sync_member_line(on.clone(), Some(dev("LAN", "Seedwell 0.1.6")), None), "Local network · Seedwell 0.1.6");
        assert_eq!(sync_member_line(on.clone(), Some(dev("Relay", "")), None), "Through a relay");
        assert_eq!(sync_member_line(on.clone(), Some(dev("WAN", "Seedwell 0.1.7")), None), "Internet · Seedwell 0.1.7");
        assert_eq!(sync_member_line(on, None, None), "Offline", "online but not connected to this computer");
    }

    #[test]
    fn the_add_modal_starts_only_with_what_it_needs() {
        let mut f = sync_add_form_new();
        assert!(f.mode == SyncAddMode::Local && !sync_add_can_start(f.clone()));
        f.folder = "/Users/me/Novel".into();
        assert!(sync_add_can_start(f.clone()));
        f.mode = SyncAddMode::Shared;
        assert!(!sync_add_can_start(f.clone()));
        f = sync_add_set_key(f, "nonsense".into(), None, None, None);
        assert!(!sync_add_can_start(f.clone()) && f.location.is_empty());
        assert_eq!(sync_add_key_line(f.clone()), "Not a Seedwell folder link");
        let photos = SyncLinkInfo { folder_id: "F".into(), ..link(SyncRole::ReadWrite, Some("Photos")) };
        f = sync_add_set_key(f, "seedwell://sync/x".into(), Some(photos), Some("/Users/me/Seedwell/Photos".into()), Some("ignored".into()));
        assert!(sync_add_can_start(f.clone()) && sync_add_key_usable(f.clone()));
        assert_eq!((f.location.as_str(), f.problem.as_deref()), ("/Users/me/Seedwell/Photos", None), "a problem only without a link");
        // A location the user chose stays when the link changes.
        f = sync_add_choose_parent(f, "/Volumes/Disk".into());
        assert!(f.location == Path::new("/Volumes/Disk").join("Photos").display().to_string() && f.location_chosen);
        let other = SyncLinkInfo { folder_id: "G".into(), ..link(SyncRole::ReadOnly, Some("Other")) };
        f = sync_add_set_key(f, "seedwell://sync/y".into(), Some(other), Some("/Users/me/Seedwell/Other".into()), None);
        assert_eq!(f.location, Path::new("/Volumes/Disk").join("Photos").display().to_string());
        let mine = SyncLinkInfo { already_synced: true, ..link(SyncRole::ReadWrite, None) };
        f = sync_add_set_key(f, "seedwell://sync/z".into(), Some(mine), None, None);
        assert!(!sync_add_can_start(f.clone()), "already synced");
        let old = SyncLinkInfo { expired: true, ..link(SyncRole::ReadWrite, None) };
        f = sync_add_set_key(f, "seedwell://sync/z".into(), Some(old), None, None);
        assert!(!sync_add_can_start(f.clone()), "an expired link admits nobody");
        let bad = sync_add_set_key(sync_add_form_new(), "seedwell://sync/9".into(), None, None, Some("this link was made by a newer Seedwell.".into()));
        assert_eq!(sync_add_key_line(bad), "This link was made by a newer Seedwell");
        // Without a link, the folder is named "Folder".
        assert!(sync_add_choose_parent(sync_add_form_new(), "/x".into()).location.ends_with("Folder"));
        assert_eq!(sync_add_modes(), [SyncAddMode::Local, SyncAddMode::Shared]);
        assert_eq!(sync_add_mode_label(SyncAddMode::Local), format!("From this {}", computer!()));
        assert_eq!(sync_add_mode_label(SyncAddMode::Shared), "Shared with me");
    }

    #[test]
    fn folder_names_are_checked_before_a_rename() {
        assert!(sync_folder_name_problem(" ".into()).is_some());
        assert!(sync_folder_name_problem("a/b".into()).is_some());
        assert!(sync_folder_name_problem("a:b".into()).is_some());
        assert_eq!(sync_folder_name_problem(".x".into()).as_deref(), Some("A folder name cannot start with a dot."));
        assert_eq!(sync_folder_name_problem("Photos 2026".into()), None);
        assert_eq!(sync_folder_name_problem("  Photos ".into()), None);
        // What only Windows refuses.
        for n in ["why?", "a*b", "CON", "trailing."] {
            assert_eq!(sync_folder_name_problem(n.into()).is_some(), cfg!(windows), "{n}");
        }
        assert!(sync_edit_share_note(SyncRole::ReadOnly).starts_with("Only the folder’s owner"));
        assert!(sync_edit_share_note(SyncRole::Owner).starts_with("You own this folder."));
    }

    #[test]
    fn joining_offers_a_folder_of_that_name_that_is_there_already() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("Seedwell");
        std::fs::create_dir_all(base.join("Team")).unwrap();
        let s = |p: PathBuf| p.display().to_string();
        let (team, next) = (s(base.join("Team")), s(base.join("Team 2")));
        assert_eq!(sync_existing_folder("Team".into(), next.clone(), Vec::new()), Some(team.clone()));
        assert_eq!(sync_existing_folder("Team".into(), next.clone(), vec![team.clone()]), None, "a folder synced already is not offered");
        assert_eq!(sync_existing_folder("Team".into(), team.clone(), Vec::new()), None, "the name was free: nothing to offer");
        assert_eq!(sync_existing_folder("Other".into(), s(base.join("Other 2")), Vec::new()), None, "no such folder");
        std::fs::write(base.join("File"), b"x").unwrap();
        assert_eq!(sync_existing_folder("File".into(), s(base.join("File 2")), Vec::new()), None, "a file is no folder");
        let same = |l: &str, e: Option<&str>| sync_location_note(l.into(), e.map(Into::into), e.unwrap_or_default().replace("/Users/me", "~"));
        assert_eq!(same("/Users/me/Seedwell/Team 2", None), None);
        assert_eq!(
            same("/Users/me/Seedwell/Team 2", Some("/Users/me/Seedwell/Team")).as_deref(),
            Some("~/Seedwell/Team exists already. Choose it in Location to sync into it instead of a new folder.")
        );
        assert!(same("/Users/me/Seedwell/Team", Some("/Users/me/Seedwell/Team")).unwrap().starts_with("~/Seedwell/Team exists already. The files in it stay"));
    }

    #[cfg(unix)]
    #[test]
    fn a_synced_folder_reached_through_a_link_is_not_offered() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("real/Team")).unwrap();
        std::os::unix::fs::symlink(root.path().join("real"), root.path().join("via")).unwrap();
        let next = root.path().join("via/Team 2").display().to_string();
        let synced = root.path().join("real/Team").display().to_string();
        assert_eq!(sync_existing_folder("Team".into(), next, vec![synced]), None);
    }

    #[test]
    fn the_share_menu_finds_the_innermost_synced_folder() {
        let root = tempfile::tempdir().unwrap();
        let outer = root.path().join("Work");
        let inner = outer.join("Team");
        std::fs::create_dir_all(inner.join("Docs")).unwrap();
        let f = |name: &str, p: &Path| SyncFolder { path: p.display().to_string(), ..folder(name, SyncState::UpToDate) };
        let folders = vec![f("Work", &outer), f("Team", &inner)];
        let at = |p: PathBuf| sync_folder_containing(folders.clone(), p.display().to_string()).map(|f| f.name);
        assert_eq!(at(inner.join("Docs")).as_deref(), Some("Team"));
        assert_eq!(at(inner.clone()).as_deref(), Some("Team"));
        assert_eq!(at(outer.clone()).as_deref(), Some("Work"));
        assert_eq!(at(root.path().join("Work2")), None, "a name that only starts the same is not inside");
        assert_eq!(at(root.path().to_path_buf()), None);
        let reader = SyncFolder { role: SyncRole::ReadOnly, ..folder("Photos", SyncState::UpToDate) };
        let r = sync_share_refusal(reader).unwrap();
        assert_eq!(r.title, "Only the owner and admins can share “Photos”");
        assert_eq!(r.text, format!("This {} is Read only in it. Ask the owner or an admin for a link.", computer!()));
        assert_eq!(sync_share_refusal(folder("Photos", SyncState::UpToDate)), None);
    }

    #[test]
    fn errors_and_alerts_read_as_sentences() {
        assert_eq!(core_error_message(CoreError::Failed { message: "No space left.".into() }), "No space left.");
        assert_eq!(core_error_message(CoreError::Invalid { problems: vec!["a: x".into(), "b: y".into()] }), "a: x\nb: y");
        assert_eq!(
            core_error_message(CoreError::NotFound { id: "F".into() }),
            format!("This folder is no longer synced on this {}.", computer!())
        );
        assert_eq!(sync_remove_question("Photos".into(), 0), format!("Stop syncing “Photos” on this {}? Other devices keep their copy.", computer!()));
        assert_eq!(
            sync_remove_question("Photos".into(), 1),
            format!("Stop syncing “Photos” on this {c}? 1 file exists only on this {c}; other devices lose access to it.", c = computer!())
        );
        assert_eq!(
            sync_remove_question("Photos".into(), 3),
            format!("Stop syncing “Photos” on this {c}? 3 files exist only on this {c}; other devices lose access to them.", c = computer!())
        );
        let mut f = folder("Photos", SyncState::UpToDate);
        assert_eq!(sync_remove_folder_question(f.clone(), 0), sync_remove_question("Photos".into(), 0), "this computer only");
        f.removes_everywhere = true;
        assert_eq!(
            sync_remove_folder_question(f, 0),
            format!(
                "Stop syncing “Photos” on this {}? Other devices keep their copy. It is also removed from Seedwell on your other devices; their files stay where they are.",
                computer!()
            )
        );
        assert_eq!(sync_remove_trash_label(), concat!("Also move the files to the ", trash!()));
        assert_eq!(sync_remove_help(true), concat!("Stop syncing and move the folder to the ", trash!()));
        assert_eq!(sync_remove_help(false), "Stop syncing; the files stay");
        assert_eq!(alert_ok_title(), "OK");
        assert_eq!(sync_remove_failed("Photos".into(), "Busy.".into()), SyncAlert { title: "Couldn't stop syncing “Photos”".into(), text: "Busy.".into() });
        let t = sync_trash_failed("Photos".into(), "~/Seedwell/Photos".into());
        assert_eq!(t.title, concat!("Couldn't move “Photos” to the ", trash!()));
        assert_eq!(t.text, format!("It is no longer synced on this {}. Its files are still in ~/Seedwell/Photos.", computer!()));
        let other = TrashError::OtherVolume { trash: "/Users/me/.Trash".into() };
        assert_eq!(
            sync_trash_refusal("Photos", &other),
            concat!(
                "“Photos” is on another volume than the ", trash!(), ", so it can't be moved there. Turn off “Also move the files to the ", trash!(),
                "” to stop syncing it, then delete the folder in ", file_manager!(), "."
            )
        );
        let bin = TrashError::WouldDelete { reason: "the drive D:\\ has no Recycle Bin".into() };
        assert!(sync_trash_refusal("Photos", &bin).starts_with(concat!("The ", trash!(), " would delete “Photos” at once instead of keeping it (the drive D:\\ has no Recycle Bin). Turn off")));
        assert_eq!(sync_trash_refusal("Photos", &TrashError::NoTrash), concat!("There is no ", trash!(), " to move “Photos” to. Turn off “Also move the files to the ", trash!(), "” to stop syncing it."));
        let io = TrashError::Io(std::io::Error::other("Permission denied"));
        assert!(sync_trash_refusal("Photos", &io).starts_with(concat!("“Photos” can't be moved to the ", trash!(), " (Permission denied). Turn off")));
        assert_eq!(sync_resolve_failed("a.txt".into(), "x".into()).title, "Couldn't resolve the conflict in “a.txt”");
        assert_eq!(sync_set_role_failed("Kari".into(), "x".into()).title, "Couldn't change Kari’s role");
        assert_eq!(sync_remove_device_failed("Kari".into(), "Photos".into(), "x".into()).title, "Couldn't remove Kari from “Photos”");
        assert_eq!(
            sync_share_new_note("~/Novel".into()),
            format!("~/Novel is not synced yet. Copy Link starts syncing it from this {}, with you as its owner, and makes the link.", computer!())
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_mac_words_of_removing_a_folder_are_the_ones_it_always_had() {
        assert_eq!(sync_remove_trash_label(), "Also move the files to the Trash");
        assert_eq!(sync_remove_help(true), "Stop syncing and move the folder to the Trash");
        let t = sync_trash_failed("Photos".into(), "~/Seedwell/Photos".into());
        assert_eq!((t.title.as_str(), t.text.as_str()), ("Couldn't move “Photos” to the Trash", "It is no longer synced on this Mac. Its files are still in ~/Seedwell/Photos."));
    }

    #[test]
    fn files_on_demand_say_what_a_switch_does() {
        assert_eq!(sync_on_demand_label(), "Files on demand");
        assert!(!sync_add_form_new().on_demand, "full unless chosen");
        let join = sync_on_demand_note(SyncOnDemandChange::Join, String::new());
        assert!(join.contains("stays on your other devices until you open it") && join.contains("asks you once"), "{join}");
        // A folder whose files are here: nothing moves (the bug: they went into Seedwell's storage, from under torrents).
        let on = sync_on_demand_note(SyncOnDemandChange::TurnOn, String::new());
        // Placeholders only for the devices that get it through On all my devices (the review: it said every joiner).
        assert!(on.contains("nothing is moved") && on.contains("through On all my devices") && !on.contains("asks you once"), "{on}");
        assert!(on.contains("while On all my devices is off") && on.contains("joins with a link chooses"), "{on}");
        assert_eq!(sync_on_demand_note(SyncOnDemandChange::Add, String::new()), on);
        let off = sync_on_demand_note(SyncOnDemandChange::TurnOff, "~/Seedwell/Team".into());
        assert!(off.starts_with(concat!("Every file is downloaded to this ", computer!(), " again, into ~/Seedwell/Team.")), "{off}");
        let mut f = folder("Team", SyncState::UpToDate);
        assert_eq!(sync_place_line(f.clone(), "~/Seedwell/Team".into()), "~/Seedwell/Team");
        f.on_demand = true;
        assert_eq!(sync_place_line(f, "~/Seedwell/Team".into()), concat!("In the ", file_manager!(), "’s sidebar, under Locations"));
        let n = sync_on_demand_notice(false);
        assert_eq!((n.title.as_str(), n.button.as_deref()), (concat!("Allow Seedwell in the ", file_manager!()), Some("Open Settings")));
        assert!(sync_on_demand_notice(true).button.is_none());
    }
}
