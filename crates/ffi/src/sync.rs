//! Folder sync and channels for the app (SPEC 7G): the records the Swift shell shows, the Keychain bridge for the
//! keys ([`SecretVault`]), and [`SyncBackend`], which the real backend (a `seedwell_sync_net::SyncHandle` next
//! to the engine) and the mock (a few fake folders and channels for design work) both implement. The membership
//! calls (`sync_members`, `sync_set_role`, …) take a folder's or a channel's id.
//!
//! The service starts in the background after the engine; until it is up (or when it failed) the
//! snapshot says so and every change is refused with a plain sentence. A sync failure never stops a
//! torrent.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use seedwell_control::sync::{SyncSlot, default_join_path, folder_path, start_sync_with};
use seedwell_engine::EngineHandle;
use seedwell_sync_net::chat::{AgentAccess, ChannelStatus, MessageInfo, MessageKind};
use seedwell_sync_net::secrets::SecretStore;
use seedwell_sync_net::status::{FolderState, FolderStatus};
use seedwell_sync_net::{Keep, SyncError, SyncHandle};
use seedwell_sync_proto::ids::FolderId;
use seedwell_sync_proto::keys::Access;
use seedwell_sync_proto::members::{InviteLink, Role};

use crate::Core;
use crate::chat_groups::{ChatGroupIcon, SyncChatGroup};
use crate::types::CoreError;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ------------------------------------------------------------------------------------------ records

/// What this Mac may do in a folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum SyncAccess {
    /// The Read & write key: changes go both ways.
    ReadWrite,
    /// The Read only key: changes only arrive.
    ReadOnly,
    /// The Encrypted key (v1.x): stores data it cannot read.
    Encrypted,
}

/// A device's role in a folder (SPEC 7G.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum SyncRole {
    /// Changes roles, removes devices, invites at any role.
    Owner,
    /// Invites at Read & write or Read only; cannot change roles.
    Admin,
    /// Changes go both ways.
    ReadWrite,
    /// Changes only arrive.
    ReadOnly,
}

/// What a folder is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum SyncState {
    Starting,
    UpToDate,
    Scanning,
    Syncing,
    WaitingForDevices,
    /// Joining: waits for one of the folder's owners or admins to be online and admit this Mac.
    WaitingForAdmin,
    Paused,
    /// `.seedwell` is gone: an unmounted disk or a deleted folder. Nothing is deleted anywhere.
    Missing,
    Error,
    /// Waiting for the user: more than 60 % of its files were deleted on this computer at once, and those deletes are
    /// held (`SyncFolder::deletes_held`; SPEC §7G.2, *Mass deletes*). Everything else still syncs.
    DeletesHeld,
}

/// Deletes held for the user (SPEC §7G.2, *Mass deletes*): `files` of the folder's `of` files were deleted on this
/// computer at once. None goes to another device until the user chooses on the folder's page: Delete Everywhere
/// (`Core::sync_delete_everywhere`), Restore Files (`Core::sync_restore_files`) or Stop Syncing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncDeletesHeld {
    pub files: u64,
    pub of: u64,
}

/// A path that cannot be synced, and why.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncIssue {
    pub path: String,
    pub reason: String,
}

/// One synced folder.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncFolder {
    pub id: String,
    /// Its name on this Mac (the directory's name).
    pub name: String,
    pub path: String,
    /// From the role (Read only while joining).
    pub access: SyncAccess,
    /// This Mac's role (Read only while joining, or after it was removed: the state says which).
    pub role: SyncRole,
    /// When the folder stops being shared (its owners' setting), Unix seconds; `None` = no end. After it only the
    /// owners sync: every other device is cut off (it keeps its files) and no link admits anyone.
    pub share_until_s: Option<u64>,
    pub state: SyncState,
    /// Files and directories (as last scanned; 0 when not counted yet).
    pub files: u64,
    pub bytes: u64,
    /// Paths and bytes still to fetch.
    pub need_files: u64,
    pub need_bytes: u64,
    /// Bytes per second fetched and served.
    pub rate_in: u64,
    pub rate_out: u64,
    /// Devices connected for this folder, and every device known in it.
    pub connected: u32,
    pub members: u32,
    /// Conflict copies not yet resolved.
    pub conflicts: u32,
    /// Synced only with devices on the local network.
    pub lan_only: bool,
    pub issues: Vec<SyncIssue>,
    /// The reason, when the state is `Error`.
    pub error: Option<String>,
    /// When it last had nothing left to do, Unix seconds.
    pub last_synced_s: Option<u64>,
    /// The channel that goes with it on this Mac ([`Core::sync_set_channel`], or a link for both).
    pub channel_id: Option<String>,
    /// On demand (SPEC 7G.11): every file is listed, only some are here (`files` and `bytes` count those); `path` is
    /// where the Finder shows it.
    pub on_demand: bool,
    /// A full folder here, every file at `path`, that is on demand on the devices that do not hold its files (they get
    /// placeholders; SPEC 7G.11, *Modes*): the Edit dialog's *Files on demand* is on for it.
    #[uniffi(default = false)]
    pub on_demand_others: bool,
    /// Files no device can give right now (SPEC 7G.11): not counted in `need_files`; "N files unavailable: no device
    /// has them".
    pub unavailable: u64,
    /// Joining: what it does now to find an owner or admin ("Looking for Anna's Mac mini on the local network…").
    pub progress: Option<String>,
    /// Joining: the last thing that went wrong ("Anna's Mac mini at 192.168.68.57:55799: no answer").
    pub problem: Option<String>,
    /// Admitted, with members of which none is connected: whom it waits for, since when, and why it cannot reach one
    /// ("Waiting for Kristian's Mac mini (last seen 3 days ago: nothing answers at 192.168.68.57:55799)"). The core's
    /// sentence: the row's grey line and the folder page show it.
    pub waiting: Option<String>,
    /// As an owner: members away for a day or more (or never here), each with *Remove…* (`sync_gone_prompt`).
    pub gone: Vec<SyncGoneDevice>,
    /// Every owner and admin of the folder is gone (nobody can let devices in or change roles any more): *Share Again
    /// from This Mac…* (`sync_reshare_prompt`, `Core::sync_reshare`).
    pub can_reshare: bool,
    /// Removing it here also removes it from Seedwell on the user's other devices, their files kept: it is on all of
    /// them and this computer owns it (`sync_remove_folder_question` says so).
    pub removes_everywhere: bool,
    /// While it scans: the phase and how far it is, which the row's grey line and ring say (`sync_folder_subtitle`,
    /// `sync_folder_badge`): never a bare spinner (SPEC §7G.2).
    #[uniffi(default = None)]
    pub scan: Option<SyncScan>,
    /// While it syncs: the time left to fetch what it needs, seconds, from a steady rate (the core's estimate). `None`
    /// before the rate is measured, while nothing arrives, under ten seconds left, and when it does not sync. The
    /// row's grey line says it ("Syncing · 42% · 12 MB/s · 4 min left", `sync_folder_subtitle`), as does the menu's
    /// Folder Sync line (`sync_summary`): a host draws those and needs nothing more.
    #[uniffi(default = None)]
    pub eta_secs: Option<u64>,
    /// Deletes held for the user ([`SyncDeletesHeld`]): the folder's page asks what to do (`SyncFolderPage::deletes`),
    /// and its grey line says it waits.
    #[uniffi(default = None)]
    pub deletes_held: Option<SyncDeletesHeld>,
}

/// What a scan does now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum SyncScanPhase {
    /// Walking the folder's tree.
    Listing,
    /// Reading the files found changed.
    CheckingContents,
}

/// How far a folder's scan is (SPEC §7G.2).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncScan {
    pub phase: SyncScanPhase,
    /// Files seen so far, and their bytes.
    pub files: u64,
    pub bytes: u64,
    /// Files found changed whose content is read, and their bytes (final once the listing is over).
    pub check_files: u64,
    pub check_bytes: u64,
    /// Of those, read already.
    pub checked_files: u64,
    pub checked_bytes: u64,
}

fn scan_of(p: &seedwell_sync::scan::ScanProgress) -> SyncScan {
    SyncScan {
        phase: match p.phase {
            seedwell_sync::scan::ScanPhase::Listing => SyncScanPhase::Listing,
            seedwell_sync::scan::ScanPhase::CheckingContents => SyncScanPhase::CheckingContents,
        },
        files: p.files,
        bytes: p.bytes,
        check_files: p.check_files,
        check_bytes: p.check_bytes,
        checked_files: p.checked_files,
        checked_bytes: p.checked_bytes,
    }
}

/// A member of a folder or channel not connected for a day or more (or never here).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncGoneDevice {
    pub device_id: String,
    pub name: String,
    /// When it was last connected, Unix seconds; `None`: never here.
    pub last_seen_s: Option<u64>,
}

/// A connected device.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncDevice {
    pub id: String,
    pub name: String,
    /// `Seedwell 0.1.5`.
    pub client: String,
    pub address: String,
    /// `LAN`, `Internet` or `Relay`.
    pub via: String,
    /// The folders shared with it (ids).
    pub folders: Vec<String>,
    /// Bytes received from it and sent to it in this session.
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

/// Everything the menu, the window and Settings show about folder sync.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncSnapshot {
    /// The service runs (false while it starts, or when it could not).
    pub running: bool,
    /// Why it does not run, in a plain sentence (`None` while it is still starting).
    pub problem: Option<String>,
    pub device_id: String,
    pub device_name: String,
    /// The port sync listens on (0 = not listening).
    pub port: u16,
    pub folders: Vec<SyncFolder>,
    pub devices: Vec<SyncDevice>,
}

/// A device of a folder, with its role.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncMember {
    pub device_id: String,
    /// Its name (empty when never met).
    pub name: String,
    /// Its user's name (empty: none given).
    pub user: String,
    pub role: SyncRole,
    /// A session with it is open now for this folder.
    pub online: bool,
    pub is_me: bool,
    /// When its access ends: the folder's share end, for a device that is not an owner (Unix seconds); `None` =
    /// no end.
    pub expires_s: Option<u64>,
    /// This computer (an admin) asked the owners to remove it: "Removal asked: waiting for the owner" while an owner's
    /// device has not done it yet, or why one refused it.
    pub removal: Option<String>,
    /// That request waits for an owner's device (Remove is not offered again meanwhile).
    pub removal_waiting: bool,
}

/// A device that joined a channel (also one that left since), in the order they joined: what each person's colour in
/// the conversation follows (`chat_page`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncJoined {
    pub device_id: String,
    /// When it joined (its first grant), Unix seconds.
    pub at_s: u64,
    /// Its user's name from its signed profile (empty: none): a person's devices share a colour.
    pub user: String,
}

/// An invitation to a folder. The link is a secret: shown and copied, never logged.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncInvite {
    /// Its id (for revoking).
    pub id: String,
    /// The `seedwell://sync/…` link (empty for one another device made).
    pub link: String,
    pub role: SyncRole,
    /// Devices it admits; 0 = unlimited. `uses == max_uses`: used up.
    pub max_uses: u32,
    pub uses: u32,
    /// When it stops admitting, Unix seconds; `None` = never.
    pub expires_s: Option<u64>,
    pub created_s: u64,
    pub revoked: bool,
    /// A link for the folder and a channel: the channel's id (revoking the link revokes both) and name.
    pub channel_id: Option<String>,
    pub channel_name: Option<String>,
}

/// What agents on this Mac may do with private messages (the Mac's agent permission level still applies). A channel
/// is open to agents or not: `SyncChannel::agents`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum SyncAgentAccess {
    Off,
    Read,
    ReadPost,
}

/// What a message holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum SyncMessageKind {
    Text,
    /// For agents.
    Json,
    /// A kind of a later version: not shown (no body).
    Other,
}

/// A channel: chat between devices, shared like a folder.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncChannel {
    pub id: String,
    /// Its name on this Mac.
    pub name: String,
    /// This Mac's role (Read only while joining or after it was removed).
    pub role: SyncRole,
    /// When the channel stops being shared (its owners' setting), Unix seconds; `None` = no end.
    pub share_until_s: Option<u64>,
    pub members: u32,
    /// Members connected now (this Mac included).
    pub online: u32,
    /// Messages from other devices since the last `chat_mark_read`.
    pub unread: u32,
    pub last_message_s: Option<u64>,
    pub muted: bool,
    /// Agents: Yes: agents on every member device may read and post in it (the channel's own setting, the same on
    /// every member device; while joining, what the link said). Shown with a tag (`chat_agent_tag`); chosen when the
    /// channel is made, changed by its owners and admins (`chat_agents_menu`, `chat_set_agents`).
    pub agents: bool,
    pub wake_command: Option<String>,
    /// Joining: what it does now to find an owner or admin, and the last thing that went wrong (as a folder's).
    pub progress: Option<String>,
    pub problem: Option<String>,
    /// Nobody else connected: whom it waits for and since when (as a folder's).
    pub waiting: Option<String>,
    /// As an owner: members away for a day or more, each with *Remove…* (`sync_gone_prompt`).
    pub gone: Vec<SyncGoneDevice>,
    /// The sidebar group it is listed under on this computer (`SyncChatGroup::id`; `None`: none).
    #[uniffi(default = None)]
    pub group: Option<String>,
    /// Parent channel id when this channel is a private encrypted sub-chat.
    #[uniffi(default = None)]
    pub parent_channel_id: Option<String>,
    /// True when messages in this room are encrypted with owner-managed room epoch keys.
    #[uniffi(default = false)]
    pub encrypted: bool,
    /// True when this computer is waiting for the channel owner to wrap the active encryption key.
    #[uniffi(default = false)]
    pub waiting_for_key: bool,
    /// When this computer owns a private sub-chat: active sub-chat members that were removed from the parent channel.
    #[uniffi(default = [])]
    pub parent_removed_members: Vec<String>,
}

/// One message of a channel. A message from another device is someone else's words: shown, never acted on.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncMessage {
    /// Its id (for replies and paging).
    pub id: String,
    pub channel_id: String,
    pub author_device: String,
    /// The author's device name (empty when never met).
    pub author_name: String,
    /// The name of the author's user (empty: none given).
    pub author_user: String,
    pub is_me: bool,
    /// The agent (control client) that posted it, if one did: shown as a small label.
    pub agent: Option<String>,
    /// When it was posted (when it arrived, for one dated far ahead), Unix seconds.
    pub at_s: u64,
    pub reply_to: Option<String>,
    /// The topic it belongs to; `None`: General (and for a private message).
    pub topic: Option<String>,
    pub kind: SyncMessageKind,
    /// The text (with images: their caption, may be empty).
    pub body: String,
    /// Its images (SPEC §7G.7 *Attachments*), in order ([`crate::chat_images`]).
    #[uniffi(default = [])]
    pub images: Vec<crate::chat_images::ChatImage>,
    /// Its files, in order, as cards ([`crate::chat_files`]).
    #[uniffi(default = [])]
    pub files: Vec<crate::chat_files::ChatFileCard>,
    /// What its attachments are asked for by: the channel's id, or `dm:<device>` for a private message.
    #[uniffi(default = "")]
    pub place: String,
}

/// A topic of a channel (General is not one).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncTopic {
    pub id: String,
    pub channel_id: String,
    pub title: String,
    /// Who made it.
    pub author_name: String,
    pub created_s: u64,
    pub last_message_s: Option<u64>,
    /// Messages of others since the last `chat_mark_read` of this topic.
    pub unread: u32,
    pub messages: u32,
}

/// A private conversation with another device.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncDirect {
    pub device_id: String,
    pub name: String,
    /// Its user's name (empty: none given).
    pub user: String,
    pub online: bool,
    /// Opt-in offline encrypted DM delivery via shared channels is available while not directly online.
    #[uniffi(default = false)]
    pub can_send_offline: bool,
    pub unread: u32,
    pub last_message_s: Option<u64>,
}

/// What a pasted link is, for the add modal ("Read & write · Photos").
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncLinkInfo {
    /// The role it admits at.
    pub role: SyncRole,
    /// The link's name hint, if it has one.
    pub name: Option<String>,
    pub folder_id: String,
    /// The folder is already synced on this Mac.
    pub already_synced: bool,
    /// When it stops admitting, Unix seconds; `None` = never.
    pub expires_s: Option<u64>,
    /// It has expired already.
    pub expired: bool,
    /// A link for a folder and a channel: the channel's name (joining joins both).
    pub channel_name: Option<String>,
    /// That channel is on this Mac already (only the folder is joined).
    pub channel_joined: bool,
}

/// A conflict copy in a folder: `Report (conflict, MacBook, 2026-10-25 14.32z).txt`.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncConflict {
    /// The copy, absolute.
    pub path: String,
    /// The copy, relative to the folder (what [`Core::sync_resolve_conflict`] takes).
    pub copy: String,
    /// The file it is a copy of, relative to the folder (`Docs/Report.txt`).
    pub original: String,
    /// The device whose version it is.
    pub device: String,
    /// When the losing version was made, in local time (`2026-10-25 15.32`; the name says it in UTC).
    pub when: String,
}

/// Which paths of a folder are busy, for Finder's badges (relative to the folder, `/`-separated). Cheap to
/// ask every second.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct SyncActivity {
    /// Paths still to fetch (or delete), the first in path order.
    pub pending: Vec<String>,
    /// More paths are pending than listed.
    pub pending_more: bool,
    /// Conflict copies not yet resolved.
    pub conflicts: Vec<String>,
    /// The folder has ignore patterns of its own: a path that is not pending is not necessarily synced.
    pub own_ignores: bool,
}

/// Which version of a conflict to keep. The other one goes to the folder's archive on this Mac.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum SyncKeep {
    /// The file at the original path.
    Original,
    /// The conflict copy: it replaces the original.
    Copy,
    /// Both: the copy becomes an ordinary file (`Report (MacBook, 2026-10-25 14.32z).txt`).
    Both,
}

/// Device-wide sync settings (Settings › Folder Sync).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SyncSettings {
    /// The name other devices see; empty = the computer's name.
    pub device_name: String,
    /// The computer's name (the placeholder of an empty device name).
    pub default_device_name: String,
    /// The name this Mac's user goes by in chats, shown with the device name; empty = none.
    pub user_name: String,
    /// The sync port in use (read only in the app).
    pub port: u16,
    /// Applies at the next start.
    pub lan_discovery: bool,
    pub dht_discovery: bool,
    pub relay_own_devices: bool,
    pub relay_everyone: bool,
    /// Internet limits in bytes per second, 0 = none. The LAN is never limited.
    pub up_limit: u64,
    pub down_limit: u64,
    /// Where joined folders go; empty = `~/Seedwell`.
    pub default_location: String,
}

// ------------------------------------------------------------------------------------------ keychain

/// Why the vault could not do something.
#[derive(Debug, uniffi::Error)]
pub enum VaultError {
    Failed { message: String },
}

impl std::error::Error for VaultError {}

impl std::fmt::Display for VaultError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VaultError::Failed { message } => f.write_str(message),
        }
    }
}

impl From<uniffi::UnexpectedUniFFICallbackError> for VaultError {
    fn from(e: uniffi::UnexpectedUniFFICallbackError) -> Self {
        VaultError::Failed { message: e.reason }
    }
}

/// Where folder keys and the device key live: the Keychain, implemented in Swift (generic passwords,
/// service `io.github.kkollsga.Seedwell.sync`, account = `name`). Called from core threads.
#[uniffi::export(with_foreign)]
pub trait SecretVault: Send + Sync {
    /// The secret called `name`, if stored.
    fn get(&self, name: String) -> Result<Option<Vec<u8>>, VaultError>;
    /// Stores or replaces a secret.
    fn put(&self, name: String, value: Vec<u8>) -> Result<(), VaultError>;
    /// Forgets a secret (no error when it was not there).
    fn delete(&self, name: String) -> Result<(), VaultError>;
}

/// [`SecretVault`] as the sync service's [`SecretStore`].
pub struct VaultStore(pub Arc<dyn SecretVault>);

fn vault_io(e: VaultError) -> std::io::Error {
    std::io::Error::other(format!("Keychain: {e}"))
}

impl SecretStore for VaultStore {
    fn get(&self, name: &str) -> std::io::Result<Option<Vec<u8>>> {
        self.0.get(name.to_owned()).map_err(vault_io)
    }
    fn put(&self, name: &str, value: &[u8]) -> std::io::Result<()> {
        self.0.put(name.to_owned(), value.to_vec()).map_err(vault_io)
    }
    fn delete(&self, name: &str) -> std::io::Result<()> {
        self.0.delete(name.to_owned()).map_err(vault_io)
    }
}

/// The store sync uses: the vault the app passed (the Mac's Keychain), else the state folder's own
/// (`seedwell_sync_net::secrets::open`): on Windows a vault of DPAPI-sealed files in `sync/vault`, into which the 0600 file
/// `sync/secrets` is moved once; elsewhere that file (tests, `--mock`, isolated QA runs, which must never touch the
/// user's Keychain). Both live in the state folder, so a run with its own state folder never sees the user's keys.
pub fn secret_store(vault: Option<Arc<dyn SecretVault>>, state_dir: &Path) -> Arc<dyn SecretStore> {
    secret_store_checked(vault, state_dir).0
}

/// [`secret_store`], and why its vault is not used when it failed (the keys then stay in the plain file: nothing is
/// lost): a problem for Settings ([`crate::Core::settings_problems`]).
pub fn secret_store_checked(vault: Option<Arc<dyn SecretVault>>, state_dir: &Path) -> (Arc<dyn SecretStore>, Option<String>) {
    match vault {
        Some(v) => (Arc::new(VaultStore(v)), None),
        None => seedwell_sync_net::secrets::open(&state_dir.join("sync"), started_here_before(state_dir)),
    }
}

/// This release has started fine in `state_dir` before (`launch-ok`, written by `Updates::started`): the plain key
/// file may go once it is in the vault. Until then an older version the installer goes back to (the new one did not
/// start) still finds its keys there.
fn started_here_before(state_dir: &Path) -> bool {
    let v = env!("CARGO_PKG_VERSION");
    std::fs::read_to_string(state_dir.join("launch-ok")).ok().and_then(|t| t.lines().next().map(str::to_owned)).is_some_and(|l| l == v || l.starts_with(&format!("{v}.")))
}

#[path = "sync_ondemand.rs"]
pub mod ondemand;

// ------------------------------------------------------------------------------------------ the contract

/// What the UI can ask of folder sync. Calls may block (moving a folder copies across disks): the app
/// calls the changing ones off the main thread.
pub trait SyncBackend: Send + Sync {
    /// The running service and its runtime, for the calls that work on it directly ([`crate::chat_images`]). `None`:
    /// not running, or not a real service (the mock).
    fn chat_service(&self) -> Option<(SyncHandle, tokio::runtime::Handle)> {
        None
    }
    /// Why the folder and channel keys are not in the system's vault, when it failed (they stay in the plain file).
    fn secrets_problem(&self) -> Option<String> {
        None
    }
    fn snapshot(&self) -> SyncSnapshot;
    fn add_folder(&self, path: &str) -> Result<SyncFolder, CoreError>;
    /// Adds a folder of this computer on demand for the devices without its files, its files kept where they are (the
    /// Add dialog's *Files on demand*): marked before it opens, so its first scan lists its files and reads none (SPEC
    /// §7G.11, *Listed first, hashed when first fetched*). Whole or not at all: never added without the mark (Start
    /// again would find it synced already). The default (the mock): added, then marked, and taken back when the mark
    /// fails.
    fn add_folder_offering(&self, path: &str) -> Result<SyncFolder, CoreError> {
        let f = self.add_folder(path)?;
        self.set_files_on_demand(&f.id, true, None).inspect_err(|_| {
            let _ = self.remove(&f.id);
        })
    }
    fn join(&self, key_or_link: &str, path: &str) -> Result<SyncFolder, CoreError>;
    /// Where a joined folder goes by default (`~/Seedwell/<name>`, numbered when taken).
    fn join_path(&self, key_or_link: &str) -> Option<String>;
    fn members(&self, id: &str) -> Vec<SyncMember>;
    fn set_role(&self, id: &str, device_id: &str, role: SyncRole) -> Result<(), CoreError>;
    fn remove_device(&self, id: &str, device_id: &str) -> Result<(), CoreError>;
    /// Folder `id`'s *Read only* as this computer has it (SPEC §7G.1; `None`: not a folder synced here).
    fn read_only_state(&self, _id: &str) -> Option<seedwell_sync_net::status::ReadOnlyState> {
        None
    }
    /// Turns folder `id`'s *Read only* on or off (an owner of the folder only).
    fn set_read_only(&self, _id: &str, _on: bool) -> Result<(), CoreError> {
        Err(failed("Folder sync is not available"))
    }
    /// Shares a folder again from this computer when its owners and admins are gone: a new folder owned here, at the
    /// same place, its files untouched; returns it.
    fn reshare(&self, _id: &str) -> Result<SyncFolder, CoreError> {
        Err(failed("Folder sync is not available"))
    }
    fn set_share_until(&self, id: &str, until_s: u64) -> Result<(), CoreError>;
    fn create_invite(&self, id: &str, role: SyncRole, max_uses: u32, valid_days: u32, channel_id: Option<&str>) -> Result<SyncInvite, CoreError>;
    fn set_channel(&self, id: &str, channel_id: Option<&str>) -> Result<(), CoreError>;
    fn invites(&self, id: &str) -> Vec<SyncInvite>;
    fn revoke_invite(&self, id: &str, invite_id: &str) -> Result<(), CoreError>;
    fn rename(&self, id: &str, name: &str) -> Result<SyncFolder, CoreError>;
    fn move_to(&self, id: &str, path: &str) -> Result<SyncFolder, CoreError>;
    /// Stops syncing; returns where the folder is (`Core::sync_remove` then moves it to the Trash when asked to).
    fn remove(&self, id: &str) -> Result<String, CoreError>;
    /// Where a folder's files are on this computer, when not at its place (an on-demand folder's cache).
    fn files_path(&self, _id: &str) -> Option<String> {
        None
    }
    /// How many of a folder's files no other device is known to hold (reads its whole index).
    fn only_here(&self, _id: &str) -> u64 {
        0
    }
    /// [`Self::remove`] for a folder whose files go to the Trash next, from where they are (an on-demand folder's
    /// from beside its cache, under its name); then [`Self::finish_removal`].
    fn remove_for_trash(&self, id: &str) -> Result<String, CoreError> {
        self.remove(id)
    }
    /// After [`Self::remove_for_trash`]: the files went to the Trash, or not (then an on-demand folder's go to its
    /// place as an ordinary folder). Returns where they are.
    fn finish_removal(&self, files: &str, place: &str, trashed: bool) -> Result<String, CoreError> {
        Ok(if trashed { place } else { files }.to_string())
    }
    fn pause(&self, id: &str, paused: bool) -> Result<(), CoreError>;
    fn rescan(&self, id: &str) -> Result<(), CoreError>;
    fn conflicts(&self, id: &str) -> Vec<SyncConflict>;
    fn activity(&self, id: &str) -> SyncActivity;
    fn resolve(&self, id: &str, copy: &str, keep: SyncKeep) -> Result<(), CoreError>;
    /// Delete Everywhere for the deletes held in a folder: how many were recorded.
    fn confirm_deletes(&self, id: &str) -> Result<u64, CoreError>;
    /// Restore Files for the deletes held in a folder: how many files are downloaded again.
    /// Restore Files for the deletes held in a folder: (files downloaded again, files only this computer had, which
    /// cannot come back).
    fn restore_deleted(&self, id: &str) -> Result<(u64, u64), CoreError>;
    /// Tests: the mock's folder `id` holds `files` of `of` deletes, as the service says when most of a folder was
    /// deleted here, `only_here` of them on this computer only.
    #[cfg(test)]
    fn mock_hold_deletes(&self, _id: &str, _files: u64, _of: u64, _only_here: u64) {}
    fn set_lan_only(&self, id: &str, lan_only: bool) -> Result<(), CoreError>;
    fn settings(&self) -> SyncSettings;
    fn set_settings(&self, s: &SyncSettings) -> Result<(), CoreError>;
    /// Moves sync to `port` now (SPEC 7G.5): refused at once when the port is taken; otherwise the service
    /// starts again on it in the background (a few seconds).
    fn set_port(&self, port: u16) -> Result<(), CoreError>;
    /// Whether the router opened the sync port. Cheap: the settings page polls it.
    fn port_reachability(&self) -> Option<crate::types::ReachabilityInfo>;
    fn default_location(&self) -> String;
    /// Every channel, by name. Cheap: called once a second.
    fn chat_channels(&self) -> Vec<SyncChannel>;
    /// What the Share dialog shows of folder or channel `id` (`None`: not here). The hosts draw the dialog on their UI
    /// thread, each time something in it changes: this reads that one folder or channel alone, never the status of
    /// every folder ([`Self::snapshot`]). The default (the mock): from the snapshot and the channels.
    fn share_target(&self, id: &str) -> Option<crate::sync_share::ShareTarget> {
        if let Some(x) = self.snapshot().folders.into_iter().find(|x| x.id == id) {
            return Some(crate::sync_share::ShareTarget { name: x.name, role: x.role, share_until_s: x.share_until_s, is_channel: false, channel_id: x.channel_id });
        }
        self.chat_channels()
            .into_iter()
            .find(|c| c.id == id)
            .map(|c| crate::sync_share::ShareTarget { name: c.name, role: c.role, share_until_s: c.share_until_s, is_channel: true, channel_id: None })
    }
    /// The channels, by name, as the Share dialog offers them to a folder's link: their names and roles only, none of
    /// their status (unread counts, members away). The default (the mock): from [`Self::chat_channels`].
    fn share_channels(&self) -> Vec<crate::sync_share::ShareChannel> {
        self.chat_channels().into_iter().map(|c| crate::sync_share::ShareChannel { id: c.id, name: c.name, role: c.role }).collect()
    }
    fn chat_new(&self, name: &str, agents: bool) -> Result<SyncChannel, CoreError>;
    fn chat_new_subchat(&self, _parent_id: &str, _title: &str, _member_device_ids: &[String], _agents: bool) -> Result<SyncChannel, CoreError> {
        Err(failed("Private sub-chats are not available"))
    }
    fn chat_subchat_add_member(&self, _sub_id: &str, _member_device_id: &str) -> Result<(), CoreError> {
        Err(failed("Private sub-chats are not available"))
    }
    fn chat_join(&self, link: &str) -> Result<SyncChannel, CoreError>;
    /// `limit` messages before `before` (or the newest), oldest first. Cheap: called on scroll.
    fn chat_messages(&self, id: &str, topic: Option<&str>, before: Option<&str>, limit: u32) -> Vec<SyncMessage>;
    fn chat_send(&self, id: &str, topic: Option<&str>, body: &str, reply_to: Option<&str>) -> Result<SyncMessage, CoreError>;
    fn chat_mark_read(&self, id: &str, topic: Option<&str>);
    /// Newest activity first. Cheap.
    fn chat_topics(&self, id: &str) -> Vec<SyncTopic>;
    /// The rendezvous (SPEC 7G.3): its status while sync runs.
    fn rendezvous_status(&self) -> Option<seedwell_sync_net::RendezvousStatus> {
        None
    }
    /// The rendezvous section's last action.
    fn rendezvous_job(&self) -> crate::sync_rendezvous::Job {
        crate::sync_rendezvous::Job::default()
    }
    /// Starts a rendezvous action in the background.
    fn rendezvous_start(&self, _task: crate::sync_rendezvous::Task) -> Result<(), CoreError> {
        Err(failed("Folder sync is not running."))
    }
    /// On demand (SPEC 7G.11, [`ondemand`]): this computer's local copies freed (`on`: its files move into Seedwell's
    /// storage; the user's explicit choice only) or the folder full again.
    fn set_on_demand(&self, _id: &str, _on: bool, _path: Option<&str>) -> Result<SyncFolder, CoreError> {
        Err(ondemand::not_on_demand().error)
    }
    /// *Files on demand* as the dialogs switch it: on a full folder it moves nothing (devices without the files get
    /// placeholders); off on an on-demand folder it is full again ([`seedwell_sync_net::SyncHandle::set_files_on_demand`]).
    fn set_files_on_demand(&self, _id: &str, _on: bool, _path: Option<&str>) -> Result<SyncFolder, CoreError> {
        Err(ondemand::not_on_demand().error)
    }
    fn join_on_demand(&self, _link: &str, _place: &str) -> Result<SyncFolder, CoreError> {
        Err(ondemand::not_on_demand().error)
    }
    fn od_item(&self, _id: &str, _item: &str) -> Result<Option<ondemand::SyncItem>, ondemand::OdError> {
        Err(ondemand::not_on_demand())
    }
    fn od_children(&self, _id: &str, _item: &str, _cursor: Option<&str>, _limit: u32) -> Result<ondemand::SyncItemPage, ondemand::OdError> {
        Err(ondemand::not_on_demand())
    }
    fn od_changes(&self, _id: &str, _anchor: u64, _limit: u32) -> Result<ondemand::SyncChangePage, ondemand::OdError> {
        Err(ondemand::not_on_demand())
    }
    /// The file manager's host of on-demand folders (the app's File Provider server), asked to let go of a folder
    /// before it is removed or switched to full, whoever asks.
    fn set_on_demand_host(&self, _host: Option<Arc<dyn seedwell_sync_net::OnDemandHost>>) {}
    /// The anchor for "now": changes from it report only what comes after (File Provider's current sync anchor).
    fn od_anchor(&self, _id: &str) -> Result<u64, ondemand::OdError> {
        Err(ondemand::not_on_demand())
    }
    fn od_fetch(&self, _id: &str, _item: &str, _wait_ms: u64) -> Result<ondemand::SyncFetch, ondemand::OdError> {
        Err(ondemand::not_on_demand())
    }
    fn od_cancel(&self, _id: &str, _item: &str) -> Result<(), ondemand::OdError> {
        Err(ondemand::not_on_demand())
    }
    fn od_pin(&self, _id: &str, _item: &str, _on: bool) -> Result<ondemand::SyncItem, ondemand::OdError> {
        Err(ondemand::not_on_demand())
    }
    fn od_evict(&self, _id: &str, _item: &str) -> Result<ondemand::SyncEvicted, ondemand::OdError> {
        Err(ondemand::not_on_demand())
    }
    fn od_create(&self, _id: &str, _parent: &str, _name: &str, _dir: bool, _contents: Option<&str>) -> Result<ondemand::SyncItem, ondemand::OdError> {
        Err(ondemand::not_on_demand())
    }
    fn od_modify(&self, _id: &str, _item: &str, _parent: Option<&str>, _name: Option<&str>, _contents: Option<&str>, _base: Option<&str>) -> Result<ondemand::SyncItem, ondemand::OdError> {
        Err(ondemand::not_on_demand())
    }
    /// A new link `name` in `parent`, pointing at `target`: a full folder's only (the Mac's hub), made at its place.
    fn od_create_link(&self, _id: &str, _parent: &str, _name: &str, _target: &str) -> Result<ondemand::SyncItem, ondemand::OdError> {
        Err(ondemand::not_on_demand())
    }
    /// A delete of what the host saw: `seen` is the folder's version then (`od_newest_below`).
    fn od_delete(&self, _id: &str, _item: &str, _seen: Option<seedwell_sync_net::DeleteSeen>) -> Result<ondemand::SyncDeleted, ondemand::OdError> {
        Err(ondemand::not_on_demand())
    }
    /// Whether an on-demand folder keeps its content in place (in the host's placeholders).
    fn od_in_place(&self, _id: &str) -> Result<bool, ondemand::OdError> {
        Err(ondemand::not_on_demand())
    }
    /// Keeps an on-demand folder's content in place, or in the cache.
    fn od_set_in_place(&self, _id: &str, _on: bool) -> Result<(), ondemand::OdError> {
        Err(ondemand::not_on_demand())
    }
    /// The host filled an item's placeholder with the content `content_version` a fetch handed it.
    fn od_hydrated(&self, _id: &str, _item: &str, _content_version: &str) -> Result<ondemand::SyncItem, ondemand::OdError> {
        Err(ondemand::not_on_demand())
    }
    /// What an item's placeholder holds against the core's record.
    fn od_local_change(&self, _id: &str, _item: &str) -> Result<ondemand::SyncLocalChange, ondemand::OdError> {
        Err(ondemand::not_on_demand())
    }
    /// The host's last change-feed anchor of a folder.
    fn od_host_anchor(&self, _id: &str) -> Result<Option<u64>, ondemand::OdError> {
        Err(ondemand::not_on_demand())
    }
    /// Keeps the host's last change-feed anchor of a folder.
    fn od_set_host_anchor(&self, _id: &str, _anchor: u64) -> Result<(), ondemand::OdError> {
        Err(ondemand::not_on_demand())
    }
    /// Why a path is a name an on-demand folder does not sync, if it is.
    fn od_ignored(&self, _id: &str, _path: &str, _dir: bool) -> Result<Option<ondemand::SyncIgnored>, ondemand::OdError> {
        Err(ondemand::not_on_demand())
    }
    /// What a folder's announcements wait for now (a delete the host made a moment ago may be a save by replace).
    fn od_replace_hold(&self, _id: &str) -> Option<seedwell_sync::ondemand::Hold> {
        None
    }
    /// Adds a folder of this computer on demand, whole or not at all (the mock: added, then switched).
    fn add_folder_on_demand(&self, path: &str) -> Result<SyncFolder, CoreError> {
        let f = self.add_folder(path)?;
        self.set_on_demand(&f.id, true, None)
    }
    /// Whether a folder is in the configuration, and on demand (`Some(None)`: it is not); `None` while folder sync
    /// is not running (nothing can be said).
    fn configured(&self, id: &str) -> Option<Option<bool>> {
        Some(self.snapshot().folders.iter().find(|f| f.id == id).map(|f| f.on_demand))
    }

    fn chat_new_topic(&self, id: &str, title: &str) -> Result<SyncTopic, CoreError>;
    /// Every private conversation, newest first. Cheap.
    fn chat_directs(&self) -> Vec<SyncDirect>;
    fn chat_direct_messages(&self, device_id: &str, before: Option<&str>, limit: u32) -> Vec<SyncMessage>;
    fn chat_send_direct(&self, device_id: &str, body: &str, reply_to: Option<&str>) -> Result<SyncMessage, CoreError>;
    fn chat_mark_direct_read(&self, device_id: &str);
    fn chat_delete_direct(&self, device_id: &str) -> Result<(), CoreError>;
    fn chat_direct_agents(&self) -> SyncAgentAccess;
    fn chat_set_direct_agents(&self, access: SyncAgentAccess);
    fn chat_direct_offline(&self) -> bool {
        false
    }
    fn chat_set_direct_offline(&self, _on: bool) -> Result<(), CoreError> {
        Ok(())
    }
    fn chat_set_muted(&self, id: &str, muted: bool);
    fn chat_set_agents(&self, id: &str, open: bool) -> Result<(), CoreError>;
    fn chat_set_wake_command(&self, id: &str, command: Option<&str>) -> Result<(), CoreError>;
    fn chat_leave(&self, id: &str) -> Result<(), CoreError>;
    fn chat_rename(&self, id: &str, name: &str) -> Result<(), CoreError>;
    /// The sidebar's groups of channels (SPEC §7G.7 *Groups*), in the user's order. Cheap.
    fn chat_groups(&self) -> Vec<SyncChatGroup> {
        Vec::new()
    }
    /// A new group, last in the order (its name new, in any case).
    fn chat_group_new(&self, _name: &str, _icon: ChatGroupIcon) -> Result<SyncChatGroup, CoreError> {
        Err(failed("Channels are not available"))
    }
    /// A group's name and/or icon (`None`: as it is).
    fn chat_group_edit(&self, _id: &str, _name: Option<&str>, _icon: Option<ChatGroupIcon>) -> Result<(), CoreError> {
        Err(failed("Channels are not available"))
    }
    /// Moves a group to `index` in the order.
    fn chat_group_move(&self, _id: &str, _index: u32) -> Result<(), CoreError> {
        Err(failed("Channels are not available"))
    }
    /// Deletes a group; its channels go back to the plain list.
    fn chat_group_delete(&self, _id: &str) -> Result<(), CoreError> {
        Err(failed("Channels are not available"))
    }
    /// Lists a channel under a group (`None`: under none).
    fn chat_set_group(&self, _channel_id: &str, _group_id: Option<&str>) -> Result<(), CoreError> {
        Err(failed("Channels are not available"))
    }
    /// The running service and its runtime, for the user's own devices (`devices_text`): `None` in the mock and while the
    /// service is not up.
    fn service(&self) -> Option<(SyncHandle, tokio::runtime::Handle)> {
        None
    }
    /// The user's own devices (Settings › Devices, "Your devices"), this one among them, as messages name their
    /// authors (`SyncMessage::author_device`): empty while this device is in no group (or was removed from it). Cheap.
    /// Every device that joined channel `id`, also those that left, in the order they joined (empty for a private
    /// conversation, or when unknown). Cheap.
    fn chat_joined(&self, id: &str) -> Vec<SyncJoined> {
        let (Some((h, _)), Ok(fid)) = (self.service(), folder_id(id)) else { return Vec::new() };
        h.joined(&fid)
            .unwrap_or_default()
            .into_iter()
            .map(|(d, at_s, user)| SyncJoined { device_id: d.to_string(), at_s, user })
            .collect()
    }
    fn own_devices(&self) -> Vec<String> {
        use seedwell_sync_net::devices::DevicesState;
        self.service()
            .map(|(h, _)| h.devices_status())
            .filter(|s| matches!(s.state, DevicesState::Paired | DevicesState::Alone))
            .map(|s| s.devices.iter().map(|d| d.id.to_string()).collect())
            .unwrap_or_default()
    }
}

/// Why a private message cannot be written now (`SyncDirect::online` is false).
pub(crate) const DIRECT_OFFLINE: &str =
    "Private messages go only over a direct connection between the two devices, never through another device. You can write once both are online and can reach each other.";

/// A sentence for people: the service's lowercase reasons get a capital and a full stop.
pub fn readable(msg: &str) -> String {
    let msg = msg.trim();
    let mut out: String = match msg.chars().next() {
        Some(c) if c.is_lowercase() => c.to_uppercase().chain(msg.chars().skip(1)).collect(),
        _ => msg.to_owned(),
    };
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

fn failed(msg: impl AsRef<str>) -> CoreError {
    CoreError::Failed { message: readable(msg.as_ref()) }
}

fn gone() -> CoreError {
    CoreError::Failed { message: concat!("This folder is no longer synced on this ", seedwell_platform::computer!(), ".").into() }
}

fn sync_err(e: SyncError) -> CoreError {
    match e {
        SyncError::NotFound => gone(),
        SyncError::Invalid(why) | SyncError::OnDemand(_, why) => failed(seedwell_control::redact::scrub_keys(&why)),
        SyncError::Io(e) => failed(seedwell_control::redact::scrub_keys(&e.to_string())),
    }
}

fn api_err(e: seedwell_control::ApiError) -> CoreError {
    failed(e.message)
}

pub fn access_of(a: Access) -> SyncAccess {
    match a {
        Access::Write => SyncAccess::ReadWrite,
        Access::Read => SyncAccess::ReadOnly,
        Access::Storage => SyncAccess::Encrypted,
    }
}

pub fn role_of(r: Role) -> SyncRole {
    match r {
        Role::Owner => SyncRole::Owner,
        Role::Admin => SyncRole::Admin,
        Role::ReadWrite => SyncRole::ReadWrite,
        Role::ReadOnly => SyncRole::ReadOnly,
    }
}

fn role_from(r: SyncRole) -> Role {
    match r {
        SyncRole::Owner => Role::Owner,
        SyncRole::Admin => Role::Admin,
        SyncRole::ReadWrite => Role::ReadWrite,
        SyncRole::ReadOnly => Role::ReadOnly,
    }
}

fn invite_of(i: &seedwell_sync_net::InviteInfo) -> SyncInvite {
    SyncInvite {
        id: i.id.clone(),
        link: i.link.clone(),
        role: role_of(i.role),
        max_uses: i.max_uses,
        uses: i.uses,
        expires_s: i.expires_s,
        created_s: i.created_s,
        revoked: i.revoked,
        channel_id: i.channel_id.clone(),
        channel_name: i.channel_name.clone(),
    }
}

fn state_of(s: &FolderState) -> SyncState {
    match s {
        FolderState::Starting => SyncState::Starting,
        FolderState::UpToDate => SyncState::UpToDate,
        FolderState::Scanning => SyncState::Scanning,
        FolderState::Syncing => SyncState::Syncing,
        FolderState::WaitingForDevices => SyncState::WaitingForDevices,
        FolderState::WaitingForAdmin => SyncState::WaitingForAdmin,
        FolderState::Paused => SyncState::Paused,
        FolderState::Missing => SyncState::Missing,
        FolderState::Error => SyncState::Error,
        FolderState::DeletesHeld => SyncState::DeletesHeld,
    }
}

fn folder_of(f: &FolderStatus) -> SyncFolder {
    SyncFolder {
        id: f.id.clone(),
        name: f.name.clone(),
        path: f.path.clone(),
        access: access_of(f.access),
        role: f.role.map_or(SyncRole::ReadOnly, role_of),
        share_until_s: f.share_until,
        state: state_of(&f.state),
        files: f.files,
        bytes: f.bytes,
        need_files: f.need_files,
        need_bytes: f.need_bytes,
        rate_in: f.rate_in,
        rate_out: f.rate_out,
        connected: f.connected,
        members: f.members,
        conflicts: f.conflicts,
        lan_only: f.lan_only,
        issues: f.issues.iter().take(200).map(|(p, r)| SyncIssue { path: p.clone(), reason: r.clone() }).collect(),
        error: f.error.as_deref().map(|e| readable(&seedwell_control::redact::scrub_keys(e))),
        last_synced_s: f.last_synced_s,
        channel_id: f.channel_id.clone(),
        on_demand: f.on_demand,
        on_demand_others: f.on_demand_others,
        unavailable: f.unavailable,
        progress: f.progress.clone(),
        problem: f.problem.as_deref().map(|e| readable(&seedwell_control::redact::scrub_keys(e))),
        waiting: f.waiting.clone(),
        gone: f.gone.iter().map(gone_of).collect(),
        can_reshare: f.reshare,
        removes_everywhere: false,
        scan: f.scan.as_ref().map(scan_of),
        eta_secs: f.eta_secs,
        deletes_held: f.deletes_held.map(|h| SyncDeletesHeld { files: h.files, of: h.of }),
    }
}

fn gone_of(d: &seedwell_sync_net::status::GoneDevice) -> SyncGoneDevice {
    SyncGoneDevice { device_id: d.id.clone(), name: d.name.clone(), last_seen_s: d.last_seen_s }
}

/// A pasted invitation link, decoded (nothing is joined). Bare keys of the test builds are not links.
pub fn parse_link(text: &str) -> Option<(SyncLinkInfo, InviteLink)> {
    let (link, chat) = InviteLink::parse_bundle(text).ok()?;
    let i = &link.invite;
    let now = now_s();
    let info = SyncLinkInfo {
        role: role_of(i.role),
        name: link.name.clone(),
        folder_id: i.folder_id().to_string(),
        already_synced: false,
        // A link for both stops admitting when either does.
        expires_s: [Some(i), chat.as_ref().map(|c| &c.invite)].into_iter().flatten().filter(|i| i.expires_s != 0).map(|i| i.expires_s).min(),
        expired: i.expired(now) || chat.as_ref().is_some_and(|c| c.invite.expired(now)),
        channel_name: chat.as_ref().map(|c| c.name.clone().unwrap_or_else(|| "Channel".into())),
        channel_joined: false,
    };
    Some((info, link))
}

/// The channel's id of a link for a folder and a channel.
fn bundled_channel(text: &str) -> Option<String> {
    InviteLink::parse_bundle(text).ok()?.1.map(|c| c.invite.folder_id().to_string())
}

/// A conflict copy of a folder at `root` as the app shows it (`copy` and `original` in wire form).
fn agents_of(a: AgentAccess) -> SyncAgentAccess {
    match a {
        AgentAccess::Off => SyncAgentAccess::Off,
        AgentAccess::Read => SyncAgentAccess::Read,
        AgentAccess::ReadPost => SyncAgentAccess::ReadPost,
    }
}

fn agents_from(a: SyncAgentAccess) -> AgentAccess {
    match a {
        SyncAgentAccess::Off => AgentAccess::Off,
        SyncAgentAccess::Read => AgentAccess::Read,
        SyncAgentAccess::ReadPost => AgentAccess::ReadPost,
    }
}

fn channel_of(c: &ChannelStatus) -> SyncChannel {
    SyncChannel {
        id: c.id.clone(),
        name: c.name.clone(),
        role: c.role.map_or(SyncRole::ReadOnly, role_of),
        share_until_s: c.share_until,
        members: c.members,
        online: c.online,
        unread: c.unread,
        last_message_s: c.last_message_s,
        muted: c.muted,
        agents: c.agents,
        wake_command: c.wake_command.clone(),
        progress: c.progress.clone(),
        problem: c.problem.as_deref().map(|e| readable(&seedwell_control::redact::scrub_keys(e))),
        waiting: c.waiting.clone(),
        gone: c.gone.iter().map(gone_of).collect(),
        group: c.group.clone(),
        parent_channel_id: c.parent_channel_id.clone(),
        encrypted: c.encrypted,
        waiting_for_key: c.waiting_for_key,
        parent_removed_members: c.parent_removed_members.clone(),
    }
}

fn group_of(g: &seedwell_sync_net::chat_groups::ChatGroupStatus) -> SyncChatGroup {
    SyncChatGroup { id: g.id.clone(), name: g.name.clone(), icon: ChatGroupIcon::from_name(&g.icon) }
}

pub(crate) fn message_of(m: &MessageInfo) -> SyncMessage {
    SyncMessage {
        id: m.id.clone(),
        channel_id: m.channel_id.clone(),
        author_device: m.author_device.clone(),
        author_name: m.author_name.clone(),
        author_user: m.author_user.clone(),
        is_me: m.me,
        agent: m.agent.clone(),
        at_s: m.at,
        reply_to: m.reply_to.clone(),
        topic: m.topic.clone(),
        kind: match m.kind.as_str() {
            "text" => SyncMessageKind::Text,
            "json" => SyncMessageKind::Json,
            _ => SyncMessageKind::Other,
        },
        body: m.body.clone(),
        images: m.attachments.iter().filter(|a| !a.is_file()).map(|a| crate::chat_images::image_of(a, false)).collect(),
        files: m.attachments.iter().filter(|a| a.is_file()).map(|a| crate::chat_files::card_of(a, &m.author_name)).collect(),
        place: m.place.clone(),
    }
}

fn topic_of(t: &seedwell_sync_net::chat::TopicStatus) -> SyncTopic {
    SyncTopic {
        id: t.id.clone(),
        channel_id: t.channel_id.clone(),
        title: t.title.clone(),
        author_name: t.author_name.clone(),
        created_s: t.created_s,
        last_message_s: t.last_message_s,
        unread: t.unread,
        messages: t.messages,
    }
}

fn direct_of(d: &seedwell_sync_net::direct::DirectStatus) -> SyncDirect {
    SyncDirect {
        device_id: d.device.to_string(),
        name: d.name.clone(),
        user: d.user.clone(),
        online: d.online,
        can_send_offline: d.can_send_offline,
        unread: d.unread,
        last_message_s: d.last_message_s,
    }
}

/// A pasted channel link, decoded (nothing is joined).
pub fn parse_chat_link(text: &str) -> Option<SyncLinkInfo> {
    let link = InviteLink::parse_chat(text).ok()?;
    let i = &link.invite;
    Some(SyncLinkInfo {
        role: role_of(i.role),
        name: link.name.clone(),
        folder_id: i.folder_id().to_string(),
        already_synced: false,
        expires_s: (i.expires_s != 0).then_some(i.expires_s),
        expired: i.expired(now_s()),
        channel_name: None,
        channel_joined: false,
    })
}

fn conflict_of(root: &Path, copy: String, original: String) -> SyncConflict {
    let name = seedwell_sync::conflict::parse_conflict(&copy);
    SyncConflict {
        path: root.join(&copy).display().to_string(),
        copy,
        original,
        device: name.as_ref().map(|n| n.device.clone()).unwrap_or_default(),
        when: name.map(|n| match n.utc_s {
            Some(t) => seedwell_sync::clock::local_stamp(t, seedwell_engine::util::local_utc_offset(t)),
            None => n.stamp,
        })
        .unwrap_or_default(),
    }
}

pub(crate) fn default_location_of(setting: &str) -> String {
    let base = if setting.trim().is_empty() { "~/Seedwell" } else { setting };
    crate::settings::expand_home(base).display().to_string()
}

// ------------------------------------------------------------------------------------------ real

/// The sync service next to the engine.
pub struct RealSync {
    rt: tokio::runtime::Handle,
    slot: SyncSlot,
    engine: EngineHandle,
    /// Why the service is not running, once its start failed.
    problem: Arc<Mutex<Option<String>>>,
    default_name: String,
    /// The file manager's host of on-demand folders, kept across restarts of the service (`set_on_demand_host`).
    od_host: seedwell_sync_net::OnDemandHostCell,
    /// The rendezvous section's last action ([`crate::sync_rendezvous`]).
    rendezvous: crate::sync_rendezvous::Jobs,
    /// Why the keys are not in the vault ([`secret_store_checked`]).
    secrets_problem: Option<String>,
}

fn is_test_run() -> bool {
    cfg!(test) || std::env::current_exe().ok().and_then(|p| p.parent().and_then(|d| d.file_name()).map(|n| n == "deps")).unwrap_or(false)
}

impl RealSync {
    /// Starts the service in the background with its keys in `secrets` ([`secret_store_checked`]: the store and why
    /// its vault is not used): on all interfaces, IPv4 and IPv6 (`::`), LAN discovery on,
    /// the engine's DHT and port mapping lent to it. Tests bind to loopback and stay off the LAN.
    /// `forbidden_root`: an isolated (test) run's real home: Folder Sync starts LAN only, keeps joined folders in the
    /// run's state and refuses folders inside it (`seedwell_sync_net::service::Options::forbidden_root`). `builds`: where
    /// the app's updater is, once the host made one: it hears what the devices this one talks to run (a newer
    /// Seedwell starts a check, SPEC 12A).
    pub fn start(
        rt: &tokio::runtime::Handle,
        engine: &EngineHandle,
        dir: &Path,
        secrets: (Arc<dyn SecretStore>, Option<String>),
        forbidden_root: Option<PathBuf>,
        builds: seedwell_control::BuildsSlot,
    ) -> Arc<Self> {
        let slot = SyncSlot::new();
        let problem = Arc::new(Mutex::new(None));
        let default_name = seedwell_control::sync::default_device_name();
        let od_host: seedwell_sync_net::OnDemandHostCell = Arc::new(Mutex::new(None));
        let (secrets, secrets_problem) = secrets;
        if let Some(p) = &secrets_problem {
            eprintln!("seedwell: {p}");
        }
        let me = Arc::new(RealSync {
            rt: rt.clone(),
            slot: slot.clone(),
            engine: engine.clone(),
            problem: problem.clone(),
            default_name: default_name.clone(),
            od_host: od_host.clone(),
            rendezvous: Default::default(),
            secrets_problem,
        });
        let (engine, dir) = (engine.clone(), dir.to_path_buf());
        // The same start again when the port changes (`SyncSlot::move_port`).
        let starter: seedwell_control::sync::Starter = Arc::new(move || {
            let (dir, secrets, engine, default_name, forbidden_root, od_host, builds) =
                (dir.clone(), secrets.clone(), engine.clone(), default_name.clone(), forbidden_root.clone(), od_host.clone(), builds.clone());
            Box::pin(async move {
                let client = format!("Seedwell {}", env!("CARGO_PKG_VERSION"));
                start_sync_with(&dir, client, secrets, Some(&engine), |o| {
                    o.default_device_name = default_name;
                    o.forbidden_root = forbidden_root;
                    o.on_demand_host = od_host;
                    o.peer_client = Some(Arc::new(move |client: &str| {
                        if let Some(updater) = builds.get() {
                            updater.peer_runs(client);
                        }
                    }));
                    if is_test_run() {
                        o.bind = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
                        o.lan_discovery = false;
                    } else {
                        o.bind = std::net::IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED);
                    }
                })
                .await
            })
        });
        slot.set_starter(starter.clone());
        rt.spawn(async move {
            let started = starter().await;
            match started {
                Ok(h) => slot.set(Some(h)),
                Err(e) => {
                    eprintln!("seedwell: folder sync did not start: {e}");
                    *lock(&problem) = Some(readable(&format!("Folder sync could not start: {e}")));
                }
            }
        });
        me
    }

    /// Where the control server finds the service.
    pub fn slot(&self) -> SyncSlot {
        self.slot.clone()
    }

    /// Stops the service (the app quits).
    pub async fn stop(&self) {
        if let Some(h) = self.slot.get() {
            self.slot.set(None);
            h.shutdown().await;
        }
    }

    /// The network changed (the host's path monitor, a wake from sleep): folder sync finds its devices again at once.
    pub fn network_changed(&self) {
        if let Some(h) = self.slot.get() {
            h.network_changed();
        }
    }

    /// A disk was mounted or unmounted: a folder waiting for the disk with its original files is tried again (in the
    /// background).
    pub fn volumes_changed(&self) {
        if let Some(h) = self.slot.get() {
            self.rt.spawn(async move { h.volumes_changed().await });
        }
    }

    fn handle(&self) -> Result<SyncHandle, CoreError> {
        self.slot.get().ok_or_else(|| {
            failed(lock(&self.problem).clone().unwrap_or_else(|| "Folder sync is still starting. Try again in a moment.".into()))
        })
    }

    fn status(&self, h: &SyncHandle, id: &str) -> Result<FolderStatus, CoreError> {
        h.snapshot().folders.into_iter().find(|f| f.id == id).ok_or_else(gone)
    }
}

impl SyncBackend for RealSync {
    fn service(&self) -> Option<(SyncHandle, tokio::runtime::Handle)> {
        self.slot.get().map(|h| (h, self.rt.clone()))
    }
    fn secrets_problem(&self) -> Option<String> {
        self.secrets_problem.clone()
    }
    fn set_on_demand(&self, id: &str, on: bool, path: Option<&str>) -> Result<SyncFolder, CoreError> {
        self.od_set_mode(id, on, path)
    }
    fn set_files_on_demand(&self, id: &str, on: bool, path: Option<&str>) -> Result<SyncFolder, CoreError> {
        self.od_set_files_on_demand(id, on, path)
    }
    fn join_on_demand(&self, link: &str, place: &str) -> Result<SyncFolder, CoreError> {
        self.od_join(link, place)
    }
    fn od_item(&self, id: &str, item: &str) -> Result<Option<ondemand::SyncItem>, ondemand::OdError> {
        RealSync::od_item(self, id, item)
    }
    fn od_children(&self, id: &str, item: &str, cursor: Option<&str>, limit: u32) -> Result<ondemand::SyncItemPage, ondemand::OdError> {
        RealSync::od_children(self, id, item, cursor, limit)
    }
    fn od_changes(&self, id: &str, anchor: u64, limit: u32) -> Result<ondemand::SyncChangePage, ondemand::OdError> {
        RealSync::od_changes(self, id, anchor, limit)
    }
    fn od_anchor(&self, id: &str) -> Result<u64, ondemand::OdError> {
        RealSync::od_anchor(self, id)
    }
    fn set_on_demand_host(&self, host: Option<Arc<dyn seedwell_sync_net::OnDemandHost>>) {
        *lock(&self.od_host) = host;
    }
    fn add_folder_on_demand(&self, path: &str) -> Result<SyncFolder, CoreError> {
        let h = self.handle()?;
        let p = folder_path(path, "the folder").map_err(api_err)?;
        let f = self.rt.block_on(h.add_folder_on_demand(p)).map_err(sync_err)?;
        Ok(folder_of(&f))
    }
    fn configured(&self, id: &str) -> Option<Option<bool>> {
        let h = self.slot.get()?;
        Some(folder_id(id).ok().and_then(|fid| h.configured(&fid)))
    }
    fn od_fetch(&self, id: &str, item: &str, wait_ms: u64) -> Result<ondemand::SyncFetch, ondemand::OdError> {
        RealSync::od_fetch(self, id, item, wait_ms)
    }
    fn od_cancel(&self, id: &str, item: &str) -> Result<(), ondemand::OdError> {
        RealSync::od_cancel(self, id, item)
    }
    fn od_pin(&self, id: &str, item: &str, on: bool) -> Result<ondemand::SyncItem, ondemand::OdError> {
        RealSync::od_pin(self, id, item, on)
    }
    fn od_evict(&self, id: &str, item: &str) -> Result<ondemand::SyncEvicted, ondemand::OdError> {
        RealSync::od_evict(self, id, item)
    }
    fn od_create(&self, id: &str, parent: &str, name: &str, dir: bool, contents: Option<&str>) -> Result<ondemand::SyncItem, ondemand::OdError> {
        RealSync::od_create(self, id, parent, name, dir, contents)
    }
    fn od_modify(&self, id: &str, item: &str, parent: Option<&str>, name: Option<&str>, contents: Option<&str>, base: Option<&str>) -> Result<ondemand::SyncItem, ondemand::OdError> {
        RealSync::od_modify(self, id, item, parent, name, contents, base)
    }
    fn od_create_link(&self, id: &str, parent: &str, name: &str, target: &str) -> Result<ondemand::SyncItem, ondemand::OdError> {
        RealSync::od_create_link(self, id, parent, name, target)
    }
    fn od_delete(&self, id: &str, item: &str, seen: Option<seedwell_sync_net::DeleteSeen>) -> Result<ondemand::SyncDeleted, ondemand::OdError> {
        RealSync::od_delete(self, id, item, seen)
    }
    fn od_in_place(&self, id: &str) -> Result<bool, ondemand::OdError> {
        RealSync::od_in_place(self, id)
    }
    fn od_set_in_place(&self, id: &str, on: bool) -> Result<(), ondemand::OdError> {
        RealSync::od_set_in_place(self, id, on)
    }
    fn od_hydrated(&self, id: &str, item: &str, content_version: &str) -> Result<ondemand::SyncItem, ondemand::OdError> {
        RealSync::od_hydrated(self, id, item, content_version)
    }
    fn od_local_change(&self, id: &str, item: &str) -> Result<ondemand::SyncLocalChange, ondemand::OdError> {
        RealSync::od_local_change(self, id, item)
    }
    fn od_host_anchor(&self, id: &str) -> Result<Option<u64>, ondemand::OdError> {
        RealSync::od_host_anchor(self, id)
    }
    fn od_set_host_anchor(&self, id: &str, anchor: u64) -> Result<(), ondemand::OdError> {
        RealSync::od_set_host_anchor(self, id, anchor)
    }
    fn od_ignored(&self, id: &str, path: &str, dir: bool) -> Result<Option<ondemand::SyncIgnored>, ondemand::OdError> {
        RealSync::od_ignored(self, id, path, dir)
    }
    fn od_replace_hold(&self, id: &str) -> Option<seedwell_sync::ondemand::Hold> {
        RealSync::od_replace_hold(self, id)
    }


    fn chat_channels(&self) -> Vec<SyncChannel> {
        self.slot.get().map(|h| h.chat_channels().iter().map(channel_of).collect()).unwrap_or_default()
    }

    fn share_target(&self, id: &str) -> Option<crate::sync_share::ShareTarget> {
        let b = self.slot.get()?.share_brief(&folder_id(id).ok()?)?;
        Some(crate::sync_share::ShareTarget {
            name: b.name,
            role: b.role.map_or(SyncRole::ReadOnly, role_of),
            share_until_s: b.share_until,
            is_channel: b.channel,
            channel_id: b.channel_id,
        })
    }

    fn share_channels(&self) -> Vec<crate::sync_share::ShareChannel> {
        let Some(h) = self.slot.get() else { return Vec::new() };
        h.channel_roles()
            .into_iter()
            .map(|(id, name, role)| crate::sync_share::ShareChannel { id: id.to_string(), name, role: role.map_or(SyncRole::ReadOnly, role_of) })
            .collect()
    }

    fn chat_new(&self, name: &str, agents: bool) -> Result<SyncChannel, CoreError> {
        let h = self.handle()?;
        let c = self.rt.block_on(h.chat_new(name, agents)).map_err(sync_err)?;
        Ok(channel_of(&c))
    }

    fn chat_new_subchat(&self, parent_id: &str, title: &str, member_device_ids: &[String], agents: bool) -> Result<SyncChannel, CoreError> {
        let h = self.handle()?;
        let pid = folder_id(parent_id)?;
        let c = self.rt.block_on(h.chat_new_subchat(&pid, title, member_device_ids, agents)).map_err(sync_err)?;
        Ok(channel_of(&c))
    }

    fn chat_subchat_add_member(&self, sub_id: &str, member_device_id: &str) -> Result<(), CoreError> {
        let h = self.handle()?;
        let sid = folder_id(sub_id)?;
        self.rt.block_on(h.chat_subchat_add_member(&sid, member_device_id)).map_err(sync_err)
    }

    fn chat_join(&self, link: &str) -> Result<SyncChannel, CoreError> {
        let h = self.handle()?;
        let c = self.rt.block_on(h.chat_join(link)).map_err(sync_err)?;
        Ok(channel_of(&c))
    }

    fn chat_service(&self) -> Option<(SyncHandle, tokio::runtime::Handle)> {
        Some((self.slot.get()?, self.rt.clone()))
    }

    fn chat_messages(&self, id: &str, topic: Option<&str>, before: Option<&str>, limit: u32) -> Vec<SyncMessage> {
        let (Some(h), Ok(id)) = (self.slot.get(), folder_id(id)) else { return Vec::new() };
        // An image on its way while no other member is connected waits for one that has it.
        let waiting = h.channel_status(&id).is_some_and(|c| c.online <= 1);
        let list = h.chat_messages(&id, topic, before, limit.clamp(1, 1000) as usize).unwrap_or_default();
        list.iter()
            .map(|m| SyncMessage { images: m.attachments.iter().filter(|a| !a.is_file()).map(|a| crate::chat_images::image_of(a, waiting)).collect(), ..message_of(m) })
            .collect()
    }

    fn chat_send(&self, id: &str, topic: Option<&str>, body: &str, reply_to: Option<&str>) -> Result<SyncMessage, CoreError> {
        let h = self.handle()?;
        let id = folder_id(id)?;
        // The app posts as the person at this Mac: no agent label.
        let m = self.rt.block_on(h.chat_send(&id, topic, MessageKind::Text, body, reply_to, None)).map_err(sync_err)?;
        Ok(message_of(&m))
    }

    fn chat_mark_read(&self, id: &str, topic: Option<&str>) {
        if let (Some(h), Ok(id)) = (self.slot.get(), folder_id(id)) {
            let _ = h.chat_mark_read(&id, topic);
        }
    }

    fn chat_topics(&self, id: &str) -> Vec<SyncTopic> {
        let (Some(h), Ok(id)) = (self.slot.get(), folder_id(id)) else { return Vec::new() };
        h.chat_topics(&id).map(|v| v.iter().map(topic_of).collect()).unwrap_or_default()
    }

    fn chat_new_topic(&self, id: &str, title: &str) -> Result<SyncTopic, CoreError> {
        let h = self.handle()?;
        let id = folder_id(id)?;
        let t = self.rt.block_on(h.chat_new_topic(&id, title, None)).map_err(sync_err)?;
        Ok(topic_of(&t))
    }

    fn chat_directs(&self) -> Vec<SyncDirect> {
        self.slot.get().map(|h| h.chat_directs().iter().map(direct_of).collect()).unwrap_or_default()
    }

    fn chat_direct_messages(&self, device_id: &str, before: Option<&str>, limit: u32) -> Vec<SyncMessage> {
        let (Some(h), Ok(dev)) = (self.slot.get(), device_id.parse::<seedwell_sync_proto::ids::DeviceId>()) else { return Vec::new() };
        h.chat_direct_messages(&dev, before, limit.clamp(1, 1000) as usize).map(|v| v.iter().map(message_of).collect()).unwrap_or_default()
    }

    fn chat_send_direct(&self, device_id: &str, body: &str, reply_to: Option<&str>) -> Result<SyncMessage, CoreError> {
        let h = self.handle()?;
        let dev = device_id.parse().map_err(|_| failed("Not a device"))?;
        let m = self.rt.block_on(h.chat_send_direct(&dev, MessageKind::Text, body, reply_to, None)).map_err(sync_err)?;
        Ok(message_of(&m))
    }

    fn chat_mark_direct_read(&self, device_id: &str) {
        if let (Some(h), Ok(dev)) = (self.slot.get(), device_id.parse()) {
            let _ = h.chat_mark_direct_read(&dev);
        }
    }

    fn chat_delete_direct(&self, device_id: &str) -> Result<(), CoreError> {
        let h = self.handle()?;
        let dev = device_id.parse().map_err(|_| failed("Not a device"))?;
        h.chat_delete_direct(&dev).map_err(sync_err)
    }

    fn chat_direct_agents(&self) -> SyncAgentAccess {
        self.slot.get().map_or(SyncAgentAccess::Off, |h| agents_of(h.chat_direct_agents()))
    }

    fn chat_set_direct_agents(&self, access: SyncAgentAccess) {
        if let Some(h) = self.slot.get() {
            let _ = h.chat_set_direct_agents(agents_from(access));
        }
    }

    fn chat_direct_offline(&self) -> bool {
        self.slot.get().is_some_and(|h| h.chat_direct_offline())
    }

    fn chat_set_direct_offline(&self, on: bool) -> Result<(), CoreError> {
        let h = self.handle()?;
        h.chat_set_direct_offline(on).map_err(sync_err)
    }

    fn chat_set_muted(&self, id: &str, muted: bool) {
        if let (Some(h), Ok(id)) = (self.slot.get(), folder_id(id)) {
            let _ = h.chat_set_muted(&id, muted);
        }
    }

    fn chat_set_agents(&self, id: &str, open: bool) -> Result<(), CoreError> {
        let h = self.handle()?;
        h.chat_set_agents(&folder_id(id)?, open).map_err(sync_err)
    }

    fn chat_set_wake_command(&self, id: &str, command: Option<&str>) -> Result<(), CoreError> {
        let h = self.handle()?;
        h.chat_set_wake_command(&folder_id(id)?, command).map_err(sync_err)
    }

    fn chat_leave(&self, id: &str) -> Result<(), CoreError> {
        let h = self.handle()?;
        h.chat_leave(&folder_id(id)?).map_err(sync_err)
    }

    fn chat_rename(&self, id: &str, name: &str) -> Result<(), CoreError> {
        let h = self.handle()?;
        h.chat_rename(&folder_id(id)?, name).map_err(sync_err)
    }

    fn chat_groups(&self) -> Vec<SyncChatGroup> {
        self.slot.get().map(|h| h.chat_groups().iter().map(group_of).collect()).unwrap_or_default()
    }

    fn chat_group_new(&self, name: &str, icon: ChatGroupIcon) -> Result<SyncChatGroup, CoreError> {
        self.handle()?.chat_group_new(name, icon.name()).map(|g| group_of(&g)).map_err(sync_err)
    }

    fn chat_group_edit(&self, id: &str, name: Option<&str>, icon: Option<ChatGroupIcon>) -> Result<(), CoreError> {
        self.handle()?.chat_group_edit(id, name, icon.map(ChatGroupIcon::name)).map(|_| ()).map_err(sync_err)
    }

    fn chat_group_move(&self, id: &str, index: u32) -> Result<(), CoreError> {
        self.handle()?.chat_group_move(id, index as usize).map_err(sync_err)
    }

    fn chat_group_delete(&self, id: &str) -> Result<(), CoreError> {
        self.handle()?.chat_group_delete(id).map_err(sync_err)
    }

    fn chat_set_group(&self, channel_id: &str, group_id: Option<&str>) -> Result<(), CoreError> {
        let h = self.handle()?;
        h.chat_set_group(&folder_id(channel_id)?, group_id).map_err(sync_err)
    }

    fn snapshot(&self) -> SyncSnapshot {
        let Some(h) = self.slot.get() else {
            return SyncSnapshot {
                running: false,
                problem: lock(&self.problem).clone(),
                device_id: String::new(),
                device_name: String::new(),
                port: 0,
                folders: Vec::new(),
                devices: Vec::new(),
            };
        };
        let s = h.snapshot();
        SyncSnapshot {
            running: true,
            problem: None,
            device_id: s.device_id,
            device_name: s.device_name,
            port: s.port,
            folders: s
                .folders
                .iter()
                .map(|f| {
                    let everywhere = f.id.parse().is_ok_and(|id| h.removes_everywhere(&id));
                    SyncFolder { removes_everywhere: everywhere, ..folder_of(f) }
                })
                .collect(),
            devices: s
                .devices
                .into_iter()
                .map(|d| SyncDevice {
                    id: d.id,
                    name: d.name,
                    client: d.client,
                    address: d.address,
                    via: d.via,
                    folders: d.folders,
                    rx_bytes: d.rx_bytes,
                    tx_bytes: d.tx_bytes,
                })
                .collect(),
        }
    }

    fn add_folder(&self, path: &str) -> Result<SyncFolder, CoreError> {
        let h = self.handle()?;
        let p = folder_path(path, "the folder").map_err(api_err)?;
        let f = self.rt.block_on(h.add_folder(p)).map_err(sync_err)?;
        Ok(folder_of(&f))
    }

    fn add_folder_offering(&self, path: &str) -> Result<SyncFolder, CoreError> {
        let h = self.handle()?;
        let p = folder_path(path, "the folder").map_err(api_err)?;
        let f = self.rt.block_on(h.add_folder_with(p, true)).map_err(sync_err)?;
        Ok(folder_of(&f))
    }

    fn join(&self, key_or_link: &str, path: &str) -> Result<SyncFolder, CoreError> {
        let h = self.handle()?;
        if let Err(e) = InviteLink::parse_bundle(key_or_link) {
            return Err(failed(e.to_string()));
        }
        let p = if path.trim().is_empty() {
            default_join_path(&h.settings().default_location, key_or_link).map_err(api_err)?
        } else {
            folder_path(path, "the location").map_err(api_err)?
        };
        let f = self.rt.block_on(h.join_folder(key_or_link, p)).map_err(sync_err)?;
        Ok(folder_of(&f))
    }

    fn join_path(&self, key_or_link: &str) -> Option<String> {
        let loc = self.slot.get().map(|h| h.settings().default_location).unwrap_or_default();
        let base = default_location_of(&loc);
        default_join_path(&base, key_or_link).ok().map(|p| p.display().to_string())
    }

    fn members(&self, id: &str) -> Vec<SyncMember> {
        let (Ok(h), Ok(fid)) = (self.handle(), folder_id(id)) else { return Vec::new() };
        h.members(&fid)
            .unwrap_or_default()
            .into_iter()
            .map(|m| SyncMember {
                device_id: m.device.to_string(),
                name: m.name,
                user: m.user,
                role: role_of(m.role),
                online: m.online,
                is_me: m.is_me,
                expires_s: m.expires_s,
                removal_waiting: m.removal == Some(seedwell_sync_net::removals::Asked::Waiting),
                removal: m.removal.as_ref().map(crate::sync_text::removal_line),
            })
            .collect()
    }

    fn set_role(&self, id: &str, device_id: &str, role: SyncRole) -> Result<(), CoreError> {
        let h = self.handle()?;
        let device = device_id.parse().map_err(|_| failed("Not a device of this folder"))?;
        h.set_role(&folder_id(id)?, &device, role_from(role)).map_err(sync_err)
    }

    fn remove_device(&self, id: &str, device_id: &str) -> Result<(), CoreError> {
        let h = self.handle()?;
        let device = device_id.parse().map_err(|_| failed("Not a device of this folder"))?;
        h.remove_device(&folder_id(id)?, &device).map_err(sync_err)
    }

    fn read_only_state(&self, id: &str) -> Option<seedwell_sync_net::status::ReadOnlyState> {
        self.handle().ok()?.read_only_state(&folder_id(id).ok()?)
    }

    fn set_read_only(&self, id: &str, on: bool) -> Result<(), CoreError> {
        self.handle()?.set_read_only(&folder_id(id)?, on).map_err(sync_err)
    }

    fn reshare(&self, id: &str) -> Result<SyncFolder, CoreError> {
        let h = self.handle()?;
        let f = self.rt.block_on(h.reshare(&folder_id(id)?)).map_err(sync_err)?;
        Ok(folder_of(&f))
    }

    fn set_share_until(&self, id: &str, until_s: u64) -> Result<(), CoreError> {
        let h = self.handle()?;
        h.set_share_until(&folder_id(id)?, until_s).map_err(sync_err)
    }

    fn create_invite(&self, id: &str, role: SyncRole, max_uses: u32, valid_days: u32, channel_id: Option<&str>) -> Result<SyncInvite, CoreError> {
        let h = self.handle()?;
        let i = match channel_id {
            None => h.create_invite(&folder_id(id)?, role_from(role), max_uses, valid_days),
            Some(c) => h.create_bundle_invite(&folder_id(id)?, role_from(role), max_uses, valid_days, &folder_id(c)?),
        }
        .map_err(sync_err)?;
        Ok(invite_of(&i))
    }

    fn set_channel(&self, id: &str, channel_id: Option<&str>) -> Result<(), CoreError> {
        let h = self.handle()?;
        let channel = channel_id.map(folder_id).transpose()?;
        h.set_folder_channel(&folder_id(id)?, channel.as_ref()).map_err(sync_err)
    }

    fn invites(&self, id: &str) -> Vec<SyncInvite> {
        let (Ok(h), Ok(fid)) = (self.handle(), folder_id(id)) else { return Vec::new() };
        h.invites(&fid).unwrap_or_default().iter().map(invite_of).collect()
    }

    fn revoke_invite(&self, id: &str, invite_id: &str) -> Result<(), CoreError> {
        let h = self.handle()?;
        h.revoke_invite(&folder_id(id)?, invite_id).map_err(sync_err)
    }

    fn rename(&self, id: &str, name: &str) -> Result<SyncFolder, CoreError> {
        let h = self.handle()?;
        let fid = folder_id(id)?;
        let f = self.rt.block_on(h.rename_folder(&fid, name)).map_err(sync_err)?;
        Ok(folder_of(&f))
    }

    fn move_to(&self, id: &str, path: &str) -> Result<SyncFolder, CoreError> {
        let h = self.handle()?;
        let fid = folder_id(id)?;
        let p = folder_path(path, "the new place").map_err(api_err)?;
        let f = self.rt.block_on(h.move_folder(&fid, p)).map_err(sync_err)?;
        Ok(folder_of(&f))
    }

    fn remove(&self, id: &str) -> Result<String, CoreError> {
        let h = self.handle()?;
        let fid = folder_id(id)?;
        let path = self.rt.block_on(h.remove_folder(&fid)).map_err(sync_err)?;
        Ok(path.display().to_string())
    }

    fn files_path(&self, id: &str) -> Option<String> {
        let (Ok(h), Ok(fid)) = (self.handle(), folder_id(id)) else { return None };
        h.folder_files(&fid).map(|p| p.display().to_string())
    }

    fn only_here(&self, id: &str) -> u64 {
        let (Ok(h), Ok(fid)) = (self.handle(), folder_id(id)) else { return 0 };
        h.only_here(&fid).unwrap_or(0)
    }

    fn remove_for_trash(&self, id: &str) -> Result<String, CoreError> {
        let h = self.handle()?;
        let fid = folder_id(id)?;
        let path = self.rt.block_on(h.remove_folder_for_trash(&fid)).map_err(sync_err)?;
        Ok(path.display().to_string())
    }

    fn finish_removal(&self, files: &str, place: &str, trashed: bool) -> Result<String, CoreError> {
        let h = self.handle()?;
        let at = self.rt.block_on(h.finish_removal(std::path::Path::new(files), std::path::Path::new(place), trashed)).map_err(sync_err)?;
        Ok(at.display().to_string())
    }

    fn pause(&self, id: &str, paused: bool) -> Result<(), CoreError> {
        let h = self.handle()?;
        let fid = folder_id(id)?;
        self.rt.block_on(h.set_paused(&fid, paused)).map_err(sync_err)
    }

    fn rescan(&self, id: &str) -> Result<(), CoreError> {
        let h = self.handle()?;
        h.rescan(&folder_id(id)?).map_err(sync_err)
    }

    fn activity(&self, id: &str) -> SyncActivity {
        let (Ok(h), Ok(fid)) = (self.handle(), folder_id(id)) else { return SyncActivity::default() };
        let Ok(a) = h.activity(&fid) else { return SyncActivity::default() };
        SyncActivity { pending: a.pending, pending_more: a.pending_more, conflicts: a.conflicts, own_ignores: a.own_ignores }
    }

    fn conflicts(&self, id: &str) -> Vec<SyncConflict> {
        let (Ok(h), Ok(fid)) = (self.handle(), folder_id(id)) else { return Vec::new() };
        let Ok(f) = self.status(&h, id) else { return Vec::new() };
        let list = self.rt.block_on(h.conflicts(&fid)).unwrap_or_default();
        let mut out: Vec<SyncConflict> = list.into_iter().map(|(c, o)| conflict_of(Path::new(&f.path), c, o)).collect();
        out.sort_by(|a, b| b.when.cmp(&a.when).then_with(|| a.copy.cmp(&b.copy)));
        out
    }

    fn resolve(&self, id: &str, copy: &str, keep: SyncKeep) -> Result<(), CoreError> {
        let h = self.handle()?;
        let fid = folder_id(id)?;
        let keep = match keep {
            SyncKeep::Original => Keep::Original,
            SyncKeep::Copy => Keep::Copy,
            SyncKeep::Both => Keep::Both,
        };
        self.rt.block_on(h.resolve_conflict(&fid, copy, keep)).map_err(sync_err)
    }

    fn confirm_deletes(&self, id: &str) -> Result<u64, CoreError> {
        let h = self.handle()?;
        let fid = folder_id(id)?;
        self.rt.block_on(h.confirm_deletes(&fid)).map_err(sync_err)
    }

    fn restore_deleted(&self, id: &str) -> Result<(u64, u64), CoreError> {
        let h = self.handle()?;
        let fid = folder_id(id)?;
        let r = self.rt.block_on(h.restore_deleted(&fid)).map_err(sync_err)?;
        Ok((r.fetching, r.only_here))
    }

    fn set_lan_only(&self, id: &str, lan_only: bool) -> Result<(), CoreError> {
        let h = self.handle()?;
        h.set_lan_only(&folder_id(id)?, lan_only).map_err(sync_err)
    }

    fn settings(&self) -> SyncSettings {
        let st = self.slot.get().map(|h| (h.settings(), h.port()));
        let (s, port) = st.unwrap_or_default();
        SyncSettings {
            device_name: s.device_name,
            default_device_name: self.default_name.clone(),
            user_name: s.user_name,
            port: if port != 0 { port } else { s.port },
            lan_discovery: s.lan_discovery,
            dht_discovery: s.dht_discovery,
            relay_own_devices: s.relay_own_devices,
            relay_everyone: s.relay_everyone,
            up_limit: u64::from(s.up_kib) * 1024,
            down_limit: u64::from(s.down_kib) * 1024,
            default_location: s.default_location,
        }
    }

    fn set_settings(&self, s: &SyncSettings) -> Result<(), CoreError> {
        let h = self.handle()?;
        let mut st = h.settings();
        st.device_name = s.device_name.trim().chars().filter(|c| !c.is_control()).take(64).collect();
        st.user_name = s.user_name.clone();
        st.lan_discovery = s.lan_discovery;
        st.dht_discovery = s.dht_discovery;
        st.relay_own_devices = s.relay_own_devices;
        st.relay_everyone = s.relay_everyone;
        st.up_kib = kib(s.up_limit);
        st.down_kib = kib(s.down_limit);
        st.default_location = if s.default_location.trim().is_empty() {
            String::new()
        } else {
            folder_path(&s.default_location, "the default location").map_err(api_err)?.display().to_string()
        };
        h.set_settings(st).map_err(sync_err)
    }

    fn set_port(&self, port: u16) -> Result<(), CoreError> {
        use seedwell_control::sync::PortChange;
        if port < 1024 {
            return Err(failed(PortChange::Invalid.to_string()));
        }
        let h = self.handle()?;
        if h.port() == port {
            return Ok(());
        }
        if !seedwell_control::sync::port_free(port) {
            return Err(failed(PortChange::InUse(port).to_string()));
        }
        let (slot, problem) = (self.slot.clone(), self.problem.clone());
        self.rt.spawn(async move {
            if let Err(e) = slot.move_port(port).await {
                eprintln!("seedwell: folder sync did not move to port {port}: {e}");
                *lock(&problem) = Some(readable(&e.to_string()));
            }
        });
        Ok(())
    }

    fn rendezvous_status(&self) -> Option<seedwell_sync_net::RendezvousStatus> {
        self.slot.get().map(|h| h.rendezvous_status())
    }

    fn rendezvous_job(&self) -> crate::sync_rendezvous::Job {
        lock(&self.rendezvous).clone()
    }

    fn rendezvous_start(&self, task: crate::sync_rendezvous::Task) -> Result<(), CoreError> {
        crate::sync_rendezvous::start(&self.rt, self.handle()?, &self.rendezvous, task)
    }

    fn port_reachability(&self) -> Option<crate::types::ReachabilityInfo> {
        let h = self.slot.get()?;
        let r = seedwell_control::sync_reachability_dto(&self.engine.reachability(), h.port());
        Some(crate::types::ReachabilityInfo { state: r.state, summary: r.summary })
    }

    fn default_location(&self) -> String {
        default_location_of(&self.slot.get().map(|h| h.settings().default_location).unwrap_or_default())
    }
}

fn folder_id(id: &str) -> Result<FolderId, CoreError> {
    id.parse().map_err(|_| gone())
}

fn kib(bytes: u64) -> u32 {
    u32::try_from(bytes.div_ceil(1024)).unwrap_or(u32::MAX)
}

// ------------------------------------------------------------------------------------------ not running

/// A backend without sync (none of the current ones; the trait's default).
pub struct NoSync;

impl SyncBackend for NoSync {
    fn chat_channels(&self) -> Vec<SyncChannel> {
        Vec::new()
    }
    fn chat_new(&self, _: &str, _: bool) -> Result<SyncChannel, CoreError> {
        Err(failed("Channels are not available"))
    }
    fn chat_join(&self, _: &str) -> Result<SyncChannel, CoreError> {
        Err(failed("Channels are not available"))
    }
    fn chat_messages(&self, _: &str, _: Option<&str>, _: Option<&str>, _: u32) -> Vec<SyncMessage> {
        Vec::new()
    }
    fn chat_send(&self, _: &str, _: Option<&str>, _: &str, _: Option<&str>) -> Result<SyncMessage, CoreError> {
        Err(failed("Channels are not available"))
    }
    fn chat_mark_read(&self, _: &str, _: Option<&str>) {}
    fn chat_topics(&self, _: &str) -> Vec<SyncTopic> {
        Vec::new()
    }
    fn chat_new_topic(&self, _: &str, _: &str) -> Result<SyncTopic, CoreError> {
        Err(failed("Channels are not available"))
    }
    fn chat_directs(&self) -> Vec<SyncDirect> {
        Vec::new()
    }
    fn chat_direct_messages(&self, _: &str, _: Option<&str>, _: u32) -> Vec<SyncMessage> {
        Vec::new()
    }
    fn chat_send_direct(&self, _: &str, _: &str, _: Option<&str>) -> Result<SyncMessage, CoreError> {
        Err(failed("Channels are not available"))
    }
    fn chat_mark_direct_read(&self, _: &str) {}
    fn chat_delete_direct(&self, _: &str) -> Result<(), CoreError> {
        Err(failed("Channels are not available"))
    }
    fn chat_direct_agents(&self) -> SyncAgentAccess {
        SyncAgentAccess::Off
    }
    fn chat_set_direct_agents(&self, _: SyncAgentAccess) {}
    fn chat_set_muted(&self, _: &str, _: bool) {}
    fn chat_set_agents(&self, _: &str, _: bool) -> Result<(), CoreError> {
        Err(failed("Channels are not available"))
    }
    fn chat_set_wake_command(&self, _: &str, _: Option<&str>) -> Result<(), CoreError> {
        Err(failed("Channels are not available"))
    }
    fn chat_leave(&self, _: &str) -> Result<(), CoreError> {
        Err(failed("Channels are not available"))
    }
    fn chat_rename(&self, _: &str, _: &str) -> Result<(), CoreError> {
        Err(failed("Channels are not available"))
    }
    fn snapshot(&self) -> SyncSnapshot {
        SyncSnapshot {
            running: false,
            problem: Some("Folder sync is not available.".into()),
            device_id: String::new(),
            device_name: String::new(),
            port: 0,
            folders: Vec::new(),
            devices: Vec::new(),
        }
    }
    fn add_folder(&self, _: &str) -> Result<SyncFolder, CoreError> {
        Err(failed("Folder sync is not available"))
    }
    fn join(&self, _: &str, _: &str) -> Result<SyncFolder, CoreError> {
        Err(failed("Folder sync is not available"))
    }
    fn join_path(&self, _: &str) -> Option<String> {
        None
    }
    fn members(&self, _: &str) -> Vec<SyncMember> {
        Vec::new()
    }
    fn set_role(&self, _: &str, _: &str, _: SyncRole) -> Result<(), CoreError> {
        Err(gone())
    }
    fn remove_device(&self, _: &str, _: &str) -> Result<(), CoreError> {
        Err(gone())
    }
    fn set_share_until(&self, _: &str, _: u64) -> Result<(), CoreError> {
        Err(gone())
    }
    fn set_channel(&self, _: &str, _: Option<&str>) -> Result<(), CoreError> {
        Err(failed("Folder sync is not available"))
    }
    fn create_invite(&self, _: &str, _: SyncRole, _: u32, _: u32, _: Option<&str>) -> Result<SyncInvite, CoreError> {
        Err(gone())
    }
    fn invites(&self, _: &str) -> Vec<SyncInvite> {
        Vec::new()
    }
    fn revoke_invite(&self, _: &str, _: &str) -> Result<(), CoreError> {
        Err(gone())
    }
    fn rename(&self, _: &str, _: &str) -> Result<SyncFolder, CoreError> {
        Err(gone())
    }
    fn move_to(&self, _: &str, _: &str) -> Result<SyncFolder, CoreError> {
        Err(gone())
    }
    fn remove(&self, _: &str) -> Result<String, CoreError> {
        Err(gone())
    }
    fn pause(&self, _: &str, _: bool) -> Result<(), CoreError> {
        Err(gone())
    }
    fn rescan(&self, _: &str) -> Result<(), CoreError> {
        Err(gone())
    }
    fn conflicts(&self, _: &str) -> Vec<SyncConflict> {
        Vec::new()
    }
    fn activity(&self, _: &str) -> SyncActivity {
        SyncActivity::default()
    }
    fn resolve(&self, _: &str, _: &str, _: SyncKeep) -> Result<(), CoreError> {
        Err(gone())
    }
    fn confirm_deletes(&self, _: &str) -> Result<u64, CoreError> {
        Err(gone())
    }
    fn restore_deleted(&self, _: &str) -> Result<(u64, u64), CoreError> {
        Err(gone())
    }
    fn set_lan_only(&self, _: &str, _: bool) -> Result<(), CoreError> {
        Err(gone())
    }
    fn settings(&self) -> SyncSettings {
        MockSync::default_settings()
    }
    fn set_settings(&self, _: &SyncSettings) -> Result<(), CoreError> {
        Err(failed("Folder sync is not available"))
    }
    fn set_port(&self, _: u16) -> Result<(), CoreError> {
        Err(failed("Folder sync is not available"))
    }
    fn port_reachability(&self) -> Option<crate::types::ReachabilityInfo> {
        None
    }
    fn default_location(&self) -> String {
        default_location_of("")
    }
}

// ------------------------------------------------------------------------------------------ mock

struct MockFolder {
    n: u32,
    f: SyncFolder,
    members: Vec<SyncMember>,
    invites: Vec<SyncInvite>,
    /// A channel: its messages and settings (its name, role and sharing are in `f`).
    chat: Option<MockChat>,
}

/// Makes a mock folder record: (n, name, access, state, members, connected).
type MockMaker<'a> = dyn Fn(u32, &str, SyncAccess, SyncState, u32, u32) -> SyncFolder + 'a;

struct MockChat {
    messages: Vec<SyncMessage>,
    /// The ids of the messages read.
    read: std::collections::HashSet<String>,
    /// Its topics (their counts are worked out from the messages).
    topics: Vec<SyncTopic>,
    muted: bool,
    /// Agents: Yes.
    agents: bool,
    wake: Option<String>,
    /// Its sidebar group's id.
    group: Option<String>,
}

/// The ids of the first `n` messages: read.
fn first_read(messages: &[SyncMessage], n: usize) -> std::collections::HashSet<String> {
    messages.iter().take(n).map(|m| m.id.clone()).collect()
}

struct MockDirect {
    device_id: String,
    name: String,
    online: bool,
    messages: Vec<SyncMessage>,
    read: usize,
}

struct MockState {
    folders: Vec<MockFolder>,
    /// Channels, kept like folders so the membership calls work on them too.
    channels: Vec<MockFolder>,
    directs: Vec<MockDirect>,
    direct_agents: SyncAgentAccess,
    settings: SyncSettings,
    next: u32,
    /// The folders made Read only (by id).
    read_only: std::collections::BTreeSet<String>,
    /// The sidebar's groups of channels, in order.
    groups: Vec<SyncChatGroup>,
    /// Restore Files: how many of the held files only this computer has (by folder id).
    only_here: std::collections::BTreeMap<String, u64>,
}

/// A few fake folders in every state the UI draws, for design work and the snapshot renderer. Nothing on
/// disk is touched; the syncing folder moves along with the clock.
pub struct MockSync {
    state: Mutex<MockState>,
    started: Instant,
    /// On-demand folders' items ([`ondemand::MockOd`]), made when a folder is made on demand.
    od: Mutex<std::collections::BTreeMap<String, ondemand::MockOd>>,
}

fn mock_id(n: u32) -> String {
    let groups = ["MFZWI3D", "BONSGYC", "YLTMRWG", "QKZ4XNA", "P2RFOJE", "HTU7WQB"];
    format!("{}-{}-{}-{n:07}", groups[n as usize % 6], groups[(n as usize + 1) % 6], groups[(n as usize + 2) % 6])
}

/// A real invitation link to mock folder (or channel) `n` (nothing listens for it).
fn mock_invite(n: u32, k: u32, name: &str, role: SyncRole, max_uses: u32, valid_days: u32, chat: bool) -> SyncInvite {
    let secret = seedwell_sync_proto::keys::FolderSecret::from_bytes([n as u8 + 1; 32]);
    let now = now_s();
    let expires_s = if valid_days == 0 { 0 } else { now + u64::from(valid_days) * 86_400 };
    let id = [k as u8 + 1; 16];
    let seed = [(n * 16 + k) as u8; 32];
    let invite = seedwell_sync_proto::members::new_invite(
        *secret.public_key(),
        id,
        seed,
        role_from(role),
        max_uses,
        expires_s,
        now,
        seedwell_sync_proto::members::Signer::Folder,
        &|m| secret.sign(m),
    );
    let l = InviteLink { invite, token_seed: seed, name: Some(name.to_owned()), agents: false, reach: None };
    let link = if chat { l.format_chat() } else { l.format() };
    SyncInvite {
        id: seedwell_sync_proto::members::hex(&id),
        link,
        role,
        max_uses,
        uses: 0,
        expires_s: (expires_s != 0).then_some(expires_s),
        created_s: now,
        revoked: false,
        channel_id: None,
        channel_name: None,
    }
}

/// A mock device's user: "Ola" for "Ola's MacBook Air", none for "Studio iMac".
fn mock_user(device: &str) -> String {
    device.split_once("'s ").map(|(u, _)| u.to_string()).unwrap_or_default()
}

/// The mock devices of a folder: this Mac at `mine`, and `others` (name, role, online).
fn mock_members(mine: SyncRole, others: &[(&str, SyncRole, bool)], share_until_s: Option<u64>) -> Vec<SyncMember> {
    let ends = |role: SyncRole| share_until_s.filter(|_| role != SyncRole::Owner);
    let mut out = vec![SyncMember {
        device_id: "HTU7WQB-QKZ4XNA-MFZWI3D-YLTMRWG".into(),
        name: "Kristian's MacBook Pro".into(),
        user: "Kristian".into(),
        role: mine,
        online: true,
        is_me: true,
        expires_s: ends(mine),
        removal: None,
        removal_waiting: false,
    }];
    for (i, (name, role, online)) in others.iter().enumerate() {
        out.push(SyncMember { device_id: MOCK_DEVICES[i % MOCK_DEVICES.len()].into(), name: (*name).into(), user: mock_user(name), role: *role, online: *online, is_me: false, expires_s: ends(*role), removal: None, removal_waiting: false });
    }
    out
}

/// The mock's own device (this Mac) and the user's phone, paired with it (`own_devices`).
const MOCK_ME: &str = "HTU7WQB-QKZ4XNA-MFZWI3D-YLTMRWG";
const MOCK_MY_PHONE: &str = "YLTMRWG-MFZWI3D-HTU7WQB-P2RFOJE";

/// The other mock devices' ids, by their place in a folder's member list.
const MOCK_DEVICES: [&str; 4] = ["MFZWI3D-BONSGYC-YLTMRWG-QKZ4XNA", "P2RFOJE-HTU7WQB-MFZWI3D-BONSGYC", "QKZ4XNA-YLTMRWG-P2RFOJE-HTU7WQB", "BONSGYC-P2RFOJE-QKZ4XNA-MFZWI3D"];

/// A member away for days (`days`), as an owner sees it: offered for removal (SPEC §7G.5). The last of `members`.
fn mock_gone(members: &[SyncMember], days: u64) -> Vec<SyncGoneDevice> {
    members
        .last()
        .filter(|m| !m.online && !m.is_me)
        .map(|m| SyncGoneDevice { device_id: m.device_id.clone(), name: m.name.clone(), last_seen_s: Some(now_s().saturating_sub(days * 86_400)) })
        .into_iter()
        .collect()
}

impl MockSync {
    pub fn new() -> Arc<Self> {
        let home = PathBuf::from(crate::mock::home());
        let base = home.join("Seedwell");
        let mk = |n: u32, name: &str, access: SyncAccess, state: SyncState, members: u32, connected: u32| SyncFolder {
            id: mock_id(n),
            name: name.into(),
            path: base.join(name).display().to_string(),
            access,
            role: if access == SyncAccess::ReadOnly { SyncRole::ReadOnly } else { SyncRole::ReadWrite },
            share_until_s: None,
            state,
            files: 1_200 + u64::from(n) * 731,
            bytes: (8 + u64::from(n) * 5) * 1_000_000_000,
            need_files: 0,
            need_bytes: 0,
            rate_in: 0,
            rate_out: 0,
            connected,
            members,
            conflicts: 0,
            lan_only: false,
            issues: Vec::new(),
            error: None,
            last_synced_s: Some(now_s().saturating_sub(120)),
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
        };
        let mut photos = mk(1, "Photos", SyncAccess::ReadWrite, SyncState::UpToDate, 4, 3);
        photos.role = SyncRole::Owner;
        // A folder with a chat: the Family channel goes with it.
        photos.channel_id = Some(mock_id(11));
        photos.path = home.join("Pictures").join("Photos").display().to_string();
        let mut docs = mk(2, "Documents", SyncAccess::ReadWrite, SyncState::Syncing, 2, 2);
        docs.need_files = 312;
        docs.role = SyncRole::Owner;
        // Shared for a while (the owner's setting).
        docs.share_until_s = Some(now_s() + 12 * 86_400);
        let docs_end = docs.share_until_s;
        let mut projects = mk(3, "Projects", SyncAccess::ReadWrite, SyncState::UpToDate, 2, 1);
        projects.conflicts = 1;
        projects.role = SyncRole::Admin;
        projects.issues = vec![SyncIssue { path: "Build/Icon\r".into(), reason: "The name cannot be used on every device".into() }];
        let mut camera = mk(4, "Camera Uploads from the Family iPhone and iPad", SyncAccess::ReadOnly, SyncState::WaitingForDevices, 1, 0);
        // Its only owner has been away for days: this Mac may share it again.
        camera.waiting = Some("Waiting for Family iPad (last seen 3 days ago: nothing answers at 192.168.68.57:55799)".into());
        camera.can_reshare = true;
        let mut archive = mk(5, "Archive", SyncAccess::ReadWrite, SyncState::Missing, 2, 0);
        archive.path = "/Volumes/Backup/Archive".into();
        archive.role = SyncRole::ReadWrite;
        let members = [
            // An old iPad, away for nine days: the owner may remove it.
            mock_members(
                SyncRole::Owner,
                &[("Studio iMac", SyncRole::Owner, true), ("Kristian's iPhone", SyncRole::ReadWrite, true), ("Office Mac mini", SyncRole::ReadOnly, true), ("Old iPad", SyncRole::ReadOnly, false)],
                None,
            ),
            mock_members(SyncRole::Owner, &[("Studio iMac", SyncRole::Admin, true), ("Kristian's iPhone", SyncRole::ReadWrite, true)], docs_end),
            mock_members(SyncRole::Admin, &[("Studio iMac", SyncRole::Owner, true), ("Ola's MacBook Air", SyncRole::ReadWrite, false)], None),
            mock_members(SyncRole::ReadOnly, &[("Family iPad", SyncRole::Owner, false)], None),
            mock_members(SyncRole::ReadWrite, &[("Studio iMac", SyncRole::Owner, false), ("Office Mac mini", SyncRole::ReadWrite, false)], None),
        ];
        let folders = [photos, docs, projects, camera, archive]
            .into_iter()
            .zip(members)
            .enumerate()
            .map(|(i, (mut f, members))| {
                let n = i as u32 + 1;
                if f.role == SyncRole::Owner && f.name == "Photos" {
                    f.gone = mock_gone(&members, 9);
                }
                let invites = if matches!(f.role, SyncRole::Owner | SyncRole::Admin) {
                    let mut used = mock_invite(n, 1, &f.name, SyncRole::ReadWrite, 1, 7, false);
                    used.uses = 1;
                    vec![mock_invite(n, 2, &f.name, SyncRole::ReadOnly, 5, 30, false), used]
                } else {
                    Vec::new()
                };
                MockFolder { n, f, members, invites, chat: None }
            })
            .collect();
        let channels = Self::mock_channels(&mk);
        let now = now_s();
        let ola = "QKZ4XNA-YLTMRWG-P2RFOJE-HTU7WQB";
        let pm = |id: &str, from_me: bool, ago: u64, body: &str| SyncMessage {
            id: id.into(),
            channel_id: String::new(),
            author_device: if from_me { "HTU7WQB-QKZ4XNA-MFZWI3D-YLTMRWG".into() } else { ola.into() },
            author_name: if from_me { "Kristian's MacBook Pro".into() } else { "Ola's MacBook Air".into() },
            author_user: if from_me { "Kristian".into() } else { "Ola".into() },
            is_me: from_me,
            agent: None,
            at_s: now.saturating_sub(ago),
            reply_to: None,
            topic: None,
            kind: SyncMessageKind::Text,
            body: body.into(),
            images: Vec::new(),
            files: Vec::new(),
            place: String::new(),
        };
        let directs = vec![MockDirect {
            device_id: ola.into(),
            name: "Ola's MacBook Air".into(),
            online: false,
            messages: vec![
                pm(&"e1".repeat(16), false, 5400, "Kan vi ta budsjettet på tomannshånd?"),
                pm(&"e2".repeat(16), true, 5000, "Ja, i morgen kl. 10?"),
                // A reply to the user's message.
                SyncMessage { reply_to: Some("e2".repeat(16)), ..pm(&"e3".repeat(16), false, 1200, "Passer fint 👍") },
                SyncMessage {
                    files: vec![crate::chat_files::card_of(&crate::chat_files::sample_info("Budsjett 2027.xlsx", 2_400_000, "available", 0, 0, None, None), "Ola's MacBook Air")],
                    place: format!("dm:{ola}"),
                    ..pm(&"e4".repeat(16), false, 900, "Her er utkastet")
                },
            ],
            read: 2,
        }];
        let state = MockState { folders, channels, directs, direct_agents: SyncAgentAccess::Off, settings: Self::default_settings(), next: 20, read_only: Default::default(), groups: Vec::new(), only_here: Default::default() };
        Arc::new(MockSync { state: Mutex::new(state), started: Instant::now(), od: Mutex::new(std::collections::BTreeMap::new()) })
    }

    /// Three channels: one with an agent's answer and a reply to it, one where agents read and post, one muted.
    fn mock_channels(mk: &MockMaker) -> Vec<MockFolder> {
        let now = now_s();
        let me = "HTU7WQB-QKZ4XNA-MFZWI3D-YLTMRWG";
        let msg = |id: &str, ch: &str, who: &str, name: &str, agent: Option<&str>, ago: u64, reply: Option<&str>, kind: SyncMessageKind, body: &str| SyncMessage {
            id: id.into(),
            channel_id: ch.into(),
            author_device: who.into(),
            author_name: name.into(),
            author_user: mock_user(name),
            is_me: who == me,
            agent: agent.map(str::to_string),
            at_s: now.saturating_sub(ago),
            reply_to: reply.map(str::to_string),
            topic: None,
            kind,
            body: body.into(),
            images: Vec::new(),
            files: Vec::new(),
            place: String::new(),
        };
        let in_topic = |mut m: SyncMessage, t: &str| {
            m.topic = Some(t.to_string());
            m
        };
        let (kari, studio, ola) = ("MFZWI3D-BONSGYC-YLTMRWG-QKZ4XNA", "P2RFOJE-HTU7WQB-MFZWI3D-BONSGYC", "QKZ4XNA-YLTMRWG-P2RFOJE-HTU7WQB");
        let mut out = Vec::new();
        let mut family = mk(11, "Family", SyncAccess::ReadWrite, SyncState::UpToDate, 4, 2);
        family.role = SyncRole::Owner;
        let fid = family.id.clone();
        // General, and a topic with an agent's answer and a reply to it.
        let dinner = "d1".repeat(16);
        let messages = vec![
            msg("a1".repeat(16).as_str(), &fid, kari, "Kari's iPhone", None, 3 * 3600, None, SyncMessageKind::Text, "Middag på lørdag? Noen som kan bestille bord?"),
            msg("a2".repeat(16).as_str(), &fid, me, "Kristian's MacBook Pro", None, 3 * 3600 - 300, None, SyncMessageKind::Text, "Jeg spør agenten min. Se tråden «Lørdag»."),
            // From the user's phone (paired with this Mac): the user's as much as what this Mac sent.
            msg("a7".repeat(16).as_str(), &fid, MOCK_MY_PHONE, "Kristian's iPhone", None, 3 * 3600 - 330, None, SyncMessageKind::Text, "Jeg tar med dessert 🍰"),
            in_topic(msg(
                "a3".repeat(16).as_str(),
                &fid,
                me,
                "Kristian's MacBook Pro",
                Some("claude-code"),
                3 * 3600 - 240,
                Some(&"a1".repeat(16)),
                SyncMessageKind::Text,
                "Booked a table for 4 at Lofoten Fiskerestaurant, Saturday 18:00. The confirmation is in Shared/Dinner.pdf.",
            ), &dinner),
            in_topic(msg("a4".repeat(16).as_str(), &fid, kari, "Kari's iPhone", None, 2 * 3600, Some(&"a3".repeat(16)), SyncMessageKind::Text, "Perfekt, takk! 🙌"), &dinner),
            in_topic(msg("a5".repeat(16).as_str(), &fid, studio, "Studio iMac", None, 600, None, SyncMessageKind::Text, "Jeg kan kjøre."), &dinner),
            msg("a6".repeat(16).as_str(), &fid, studio, "Studio iMac", None, 300, None, SyncMessageKind::Text, "Noen som vet om butikken er åpen søndag?"),
        ];
        let topics = vec![SyncTopic {
            id: dinner.clone(),
            channel_id: fid.clone(),
            title: "Lørdag".into(),
            author_name: "Kristian's MacBook Pro".into(),
            created_s: now.saturating_sub(3 * 3600 - 280),
            last_message_s: None,
            unread: 0,
            messages: 0,
        }];
        // Roles of every kind, one member offline and one away for twelve days (the owner may remove it).
        let members = mock_members(
            SyncRole::Owner,
            &[("Kari's iPhone", SyncRole::ReadWrite, true), ("Studio iMac", SyncRole::Admin, false), ("Office Mac mini", SyncRole::ReadOnly, true), ("Old iPad", SyncRole::ReadWrite, false)],
            None,
        );
        family.gone = mock_gone(&members, 12);
        out.push(MockFolder {
            n: 11,
            f: family,
            members,
            invites: vec![mock_invite(11, 1, "Family", SyncRole::ReadWrite, 1, 7, true)],
            chat: Some(MockChat { read: first_read(&messages, 4), messages, topics, muted: false, agents: false, wake: None, group: None }),
        });
        let mut build = mk(12, "Release notes", SyncAccess::ReadWrite, SyncState::UpToDate, 2, 2);
        build.role = SyncRole::Admin;
        let bid = build.id.clone();
        let messages = vec![
            msg("b1".repeat(16).as_str(), &bid, studio, "Studio iMac", Some("ci-bot"), 7200, None, SyncMessageKind::Json, r#"{"build":"0.1.6","status":"passed","tests":446}"#),
            msg(
                "b2".repeat(16).as_str(),
                &bid,
                me,
                "Kristian's MacBook Pro",
                Some("Seedwell"),
                7000,
                Some(&"b1".repeat(16)),
                SyncMessageKind::Text,
                "## Release notes drafted\n\nFrom the merged pull requests, in `docs/notes.md`:\n\n1. **Folder Sync**: links, roles, Finder badges\n2. **Chats**: topics and private messages\n\nTo check them:\n\n```sh\nseedwell chat read \"Release notes\" --project Seedwell\n```",
            ),
            msg("b3".repeat(16).as_str(), &bid, studio, "Studio iMac", Some("Website"), 6800, None, SyncMessageKind::Text, "Thanks. I'll link them from the download page.\n\n- [ ] screenshot\n- [x] changelog"),
            // The user and another person: every kind of author in one channel (yours, your agent's, theirs, theirs' agents).
            msg("b4".repeat(16).as_str(), &bid, me, "Kristian's MacBook Pro", None, 6500, None, SyncMessageKind::Text, "Looks good. Ship it once the screenshot is in."),
            msg("b5".repeat(16).as_str(), &bid, me, "Kristian's MacBook Pro", None, 6440, None, SyncMessageKind::Text, "And mention the new chat look in the notes."),
            msg("b6".repeat(16).as_str(), &bid, kari, "Kari's iPhone", None, 6300, Some(&"b4".repeat(16)), SyncMessageKind::Text, "I'll take the screenshot tonight 👍"),
            // A second person with an agent of their own, and the user answering them.
            msg("b7".repeat(16).as_str(), &bid, ola, "Ola's MacBook Air", None, 6000, None, SyncMessageKind::Text, "Can someone check the Windows notes too?"),
            msg("b8".repeat(16).as_str(), &bid, ola, "Ola's MacBook Air", Some("kglite"), 5940, None, SyncMessageKind::Text, "Checked: the Windows section lists build 47. Two links were stale; fixed in `docs/notes.md`."),
            msg("b9".repeat(16).as_str(), &bid, me, "Kristian's MacBook Pro", None, 5800, Some(&"b7".repeat(16)), SyncMessageKind::Text, "Thanks, Ola. Looks right now."),
        ];
        out.push(MockFolder {
            n: 12,
            f: build,
            members: mock_members(SyncRole::Admin, &[("Studio iMac", SyncRole::Owner, true)], None),
            invites: Vec::new(),
            chat: Some(MockChat {
                read: first_read(&messages, 8),
                messages,
                topics: Vec::new(),
                muted: false,
                agents: true,
                wake: Some("~/bin/wake-claude".into()),
                group: None,
            }),
        });
        let mut ola = mk(13, "Ola & Kristian", SyncAccess::ReadWrite, SyncState::UpToDate, 2, 0);
        ola.role = SyncRole::ReadWrite;
        ola.share_until_s = Some(now + 5 * 86_400);
        let oid = ola.id.clone();
        let messages = vec![msg("c1".repeat(16).as_str(), &oid, kari, "Ola's MacBook Air", None, 86_400, None, SyncMessageKind::Text, "Har du sett på tegningene?")];
        out.push(MockFolder {
            n: 13,
            f: ola,
            members: mock_members(SyncRole::ReadWrite, &[("Ola's MacBook Air", SyncRole::Owner, false)], Some(now + 5 * 86_400)),
            invites: Vec::new(),
            chat: Some(MockChat { read: first_read(&messages, 0), messages, topics: Vec::new(), muted: true, agents: false, wake: None, group: None }),
        });
        out
    }

    fn default_settings() -> SyncSettings {
        SyncSettings {
            device_name: String::new(),
            default_device_name: "Kristian's MacBook Pro".into(),
            user_name: "Kristian".into(),
            port: 22_100,
            lan_discovery: true,
            dht_discovery: true,
            relay_own_devices: true,
            relay_everyone: false,
            up_limit: 0,
            down_limit: 0,
            default_location: String::new(),
        }
    }

    fn with<T>(&self, id: &str, f: impl FnOnce(&mut MockFolder) -> T) -> Result<T, CoreError> {
        let mut s = lock(&self.state);
        let s = &mut *s;
        s.folders.iter_mut().chain(s.channels.iter_mut()).find(|m| m.f.id == id).map(f).ok_or_else(gone)
    }

    fn channel_of(m: &MockFolder) -> Option<SyncChannel> {
        let c = m.chat.as_ref()?;
        Some(SyncChannel {
            id: m.f.id.clone(),
            name: m.f.name.clone(),
            role: m.f.role,
            share_until_s: m.f.share_until_s,
            members: m.members.len() as u32,
            online: m.members.iter().filter(|d| d.online).count() as u32,
            unread: c.messages.iter().filter(|x| !x.is_me && !c.read.contains(&x.id)).count() as u32,
            last_message_s: c.messages.last().map(|x| x.at_s),
            muted: c.muted,
            agents: c.agents,
            wake_command: c.wake.clone(),
            progress: None,
            problem: None,
            waiting: None,
            gone: m.f.gone.clone(),
            group: c.group.clone(),
            parent_channel_id: None,
            encrypted: true,
            waiting_for_key: false,
            parent_removed_members: Vec::new(),
        })
    }

    fn with_chat<T>(&self, id: &str, f: impl FnOnce(&mut MockFolder) -> T) -> Result<T, CoreError> {
        let mut s = lock(&self.state);
        s.channels.iter_mut().find(|m| m.f.id == id).map(f).ok_or_else(|| failed(concat!("This channel is no longer on this ", seedwell_platform::computer!())))
    }

    fn add(&self, name: String, path: String, role: SyncRole, joining: bool) -> SyncFolder {
        let mut s = lock(&self.state);
        let n = s.next;
        s.next += 1;
        let access = if role == SyncRole::ReadOnly || joining { SyncAccess::ReadOnly } else { SyncAccess::ReadWrite };
        let f = SyncFolder {
            id: mock_id(n),
            name: name.clone(),
            path,
            access,
            role: if joining { SyncRole::ReadOnly } else { role },
            share_until_s: None,
            state: if joining { SyncState::WaitingForAdmin } else { SyncState::Starting },
            files: 0,
            bytes: 0,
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
        };
        let members = mock_members(if joining { SyncRole::ReadOnly } else { role }, &[], None);
        s.folders.push(MockFolder { n, f: f.clone(), members, invites: Vec::new(), chat: None });
        f
    }
}

fn now_s() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn parent_of(path: &str) -> String {
    Path::new(path).parent().map(|p| p.display().to_string()).unwrap_or_default()
}

impl SyncBackend for MockSync {
    fn set_on_demand(&self, id: &str, on: bool, _path: Option<&str>) -> Result<SyncFolder, CoreError> {
        self.od_set_mode(id, on)
    }
    fn set_files_on_demand(&self, id: &str, on: bool, _path: Option<&str>) -> Result<SyncFolder, CoreError> {
        self.od_set_files_on_demand(id, on)
    }
    fn join_on_demand(&self, link: &str, place: &str) -> Result<SyncFolder, CoreError> {
        ondemand::mock_join(self, link, place)
    }
    fn od_item(&self, id: &str, item: &str) -> Result<Option<ondemand::SyncItem>, ondemand::OdError> {
        MockSync::od_item(self, id, item)
    }
    fn od_children(&self, id: &str, item: &str, _cursor: Option<&str>, _limit: u32) -> Result<ondemand::SyncItemPage, ondemand::OdError> {
        MockSync::od_children(self, id, item)
    }
    fn od_changes(&self, id: &str, anchor: u64, _limit: u32) -> Result<ondemand::SyncChangePage, ondemand::OdError> {
        MockSync::od_changes(self, id, anchor)
    }
    /// This Mac and the user's phone.
    fn own_devices(&self) -> Vec<String> {
        vec![MOCK_ME.into(), MOCK_MY_PHONE.into()]
    }
    /// Every channel: the user (this Mac, then the phone), Kari, the Studio iMac, Ola, an old iPad that left.
    fn chat_joined(&self, _: &str) -> Vec<SyncJoined> {
        let at = 1_790_000_000;
        [(MOCK_ME, "Kristian"), (MOCK_MY_PHONE, "Kristian"), (MOCK_DEVICES[0], "Kari"), (MOCK_DEVICES[1], ""), (MOCK_DEVICES[3], "Old"), (MOCK_DEVICES[2], "Ola")]
            .iter()
            .enumerate()
            .map(|(n, (d, user))| SyncJoined { device_id: (*d).into(), at_s: at + n as u64 * 3_600, user: (*user).into() })
            .collect()
    }
    fn od_anchor(&self, id: &str) -> Result<u64, ondemand::OdError> {
        MockSync::od_changes(self, id, u64::MAX).map(|p| p.anchor)
    }
    fn od_fetch(&self, id: &str, item: &str, _wait_ms: u64) -> Result<ondemand::SyncFetch, ondemand::OdError> {
        MockSync::od_fetch(self, id, item)
    }
    fn od_cancel(&self, id: &str, item: &str) -> Result<(), ondemand::OdError> {
        MockSync::od_item(self, id, item).map(|_| ())
    }
    fn od_pin(&self, id: &str, item: &str, on: bool) -> Result<ondemand::SyncItem, ondemand::OdError> {
        MockSync::od_pin(self, id, item, on)
    }
    fn od_evict(&self, id: &str, item: &str) -> Result<ondemand::SyncEvicted, ondemand::OdError> {
        MockSync::od_evict(self, id, item)
    }
    fn od_create(&self, id: &str, parent: &str, name: &str, dir: bool, _contents: Option<&str>) -> Result<ondemand::SyncItem, ondemand::OdError> {
        MockSync::od_create(self, id, parent, name, dir)
    }
    fn od_modify(&self, id: &str, item: &str, parent: Option<&str>, name: Option<&str>, _contents: Option<&str>, _base: Option<&str>) -> Result<ondemand::SyncItem, ondemand::OdError> {
        self.od_rename(id, item, parent, name)
    }
    fn od_delete(&self, id: &str, item: &str, _seen: Option<seedwell_sync_net::DeleteSeen>) -> Result<ondemand::SyncDeleted, ondemand::OdError> {
        MockSync::od_delete(self, id, item)
    }
    fn od_in_place(&self, id: &str) -> Result<bool, ondemand::OdError> {
        MockSync::od_in_place(self, id)
    }
    fn od_set_in_place(&self, id: &str, on: bool) -> Result<(), ondemand::OdError> {
        MockSync::od_set_in_place(self, id, on)
    }
    fn od_hydrated(&self, id: &str, item: &str, content_version: &str) -> Result<ondemand::SyncItem, ondemand::OdError> {
        MockSync::od_hydrated(self, id, item, content_version)
    }
    fn od_local_change(&self, id: &str, item: &str) -> Result<ondemand::SyncLocalChange, ondemand::OdError> {
        MockSync::od_local_change(self, id, item)
    }
    fn od_host_anchor(&self, id: &str) -> Result<Option<u64>, ondemand::OdError> {
        MockSync::od_host_anchor(self, id)
    }
    fn od_set_host_anchor(&self, id: &str, anchor: u64) -> Result<(), ondemand::OdError> {
        MockSync::od_set_host_anchor(self, id, anchor)
    }
    fn od_ignored(&self, id: &str, path: &str, dir: bool) -> Result<Option<ondemand::SyncIgnored>, ondemand::OdError> {
        MockSync::od_ignored(self, id, path, dir)
    }


    fn chat_channels(&self) -> Vec<SyncChannel> {
        let mut out: Vec<SyncChannel> = lock(&self.state).channels.iter().filter_map(Self::channel_of).collect();
        out.sort_by_key(|c| c.name.to_lowercase());
        out
    }

    fn chat_new(&self, name: &str, agents: bool) -> Result<SyncChannel, CoreError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(failed("A channel needs a name"));
        }
        let mut s = lock(&self.state);
        let n = s.next;
        s.next += 1;
        let mut f = s.folders.first().map(|m| m.f.clone()).ok_or_else(gone)?;
        f.id = mock_id(n);
        f.name = name.into();
        f.role = SyncRole::Owner;
        f.share_until_s = None;
        let m = MockFolder {
            n,
            f,
            members: mock_members(SyncRole::Owner, &[], None),
            invites: Vec::new(),
            chat: Some(MockChat { messages: Vec::new(), read: Default::default(), topics: Vec::new(), muted: false, agents, wake: None, group: None }),
        };
        let c = Self::channel_of(&m).ok_or_else(gone)?;
        s.channels.push(m);
        Ok(c)
    }

    fn chat_join(&self, link: &str) -> Result<SyncChannel, CoreError> {
        InviteLink::parse_chat(link).map_err(|e| failed(e.to_string()))?;
        let info = parse_chat_link(link).ok_or_else(|| failed("Not a channel link"))?;
        if lock(&self.state).channels.iter().any(|m| m.f.id == info.folder_id) {
            return Err(failed(concat!("This channel is already on this ", seedwell_platform::computer!())));
        }
        // The link says whether the channel is open to agents.
        let agents = InviteLink::parse_chat(link).is_ok_and(|l| l.agents);
        let mut c = self.chat_new(info.name.as_deref().unwrap_or("Channel"), agents)?;
        self.with_chat(&c.id, |m| m.f.role = SyncRole::ReadOnly)?;
        c.role = SyncRole::ReadOnly;
        Ok(c)
    }

    fn chat_messages(&self, id: &str, topic: Option<&str>, before: Option<&str>, limit: u32) -> Vec<SyncMessage> {
        self.with_chat(id, |m| {
            let all: Vec<SyncMessage> = m.chat.as_ref().map(|c| c.messages.iter().filter(|x| x.topic.as_deref() == topic).cloned().collect()).unwrap_or_default();
            let end = before.and_then(|b| all.iter().position(|x| x.id == b)).unwrap_or(all.len());
            all[end.saturating_sub(limit as usize)..end].to_vec()
        })
        .unwrap_or_default()
    }

    fn chat_topics(&self, id: &str) -> Vec<SyncTopic> {
        self.with_chat(id, |m| {
            let Some(c) = m.chat.as_ref() else { return Vec::new() };
            let mut out: Vec<SyncTopic> = c
                .topics
                .iter()
                .map(|t| {
                    let msgs: Vec<&SyncMessage> = c.messages.iter().filter(|x| x.topic.as_deref() == Some(t.id.as_str())).collect();
                    SyncTopic {
                        last_message_s: msgs.last().map(|x| x.at_s),
                        unread: msgs.iter().filter(|x| !x.is_me && !c.read.contains(&x.id)).count() as u32,
                        messages: msgs.len() as u32,
                        ..t.clone()
                    }
                })
                .collect();
            out.sort_by_key(|t| std::cmp::Reverse(t.last_message_s.unwrap_or(t.created_s)));
            out
        })
        .unwrap_or_default()
    }

    fn chat_new_topic(&self, id: &str, title: &str) -> Result<SyncTopic, CoreError> {
        let title = title.trim();
        if title.is_empty() {
            return Err(failed("A topic needs a title"));
        }
        self.with_chat(id, |m| {
            if m.f.role == SyncRole::ReadOnly {
                return Err(failed("Read only members of a channel cannot post"));
            }
            let channel_id = m.f.id.clone();
            let c = m.chat.as_mut().ok_or_else(gone)?;
            let t = SyncTopic {
                id: format!("{:032x}", c.topics.len() as u128 + 1 + now_s() as u128 * 1000),
                channel_id,
                title: title.into(),
                author_name: "Kristian's MacBook Pro".into(),
                created_s: now_s(),
                last_message_s: None,
                unread: 0,
                messages: 0,
            };
            c.topics.push(t.clone());
            Ok(t)
        })?
    }

    fn chat_directs(&self) -> Vec<SyncDirect> {
        let mut out: Vec<SyncDirect> = lock(&self.state)
            .directs
            .iter()
            .map(|d| SyncDirect {
                device_id: d.device_id.clone(),
                name: d.name.clone(),
                user: mock_user(&d.name),
                online: d.online,
                can_send_offline: false,
                unread: d.messages.iter().skip(d.read).filter(|m| !m.is_me).count() as u32,
                last_message_s: d.messages.last().map(|m| m.at_s),
            })
            .collect();
        out.sort_by_key(|d| std::cmp::Reverse(d.last_message_s));
        out
    }

    fn chat_direct_messages(&self, device_id: &str, before: Option<&str>, limit: u32) -> Vec<SyncMessage> {
        let s = lock(&self.state);
        let Some(d) = s.directs.iter().find(|d| d.device_id == device_id) else { return Vec::new() };
        let end = before.and_then(|b| d.messages.iter().position(|x| x.id == b)).unwrap_or(d.messages.len());
        d.messages[end.saturating_sub(limit as usize)..end].to_vec()
    }

    fn chat_send_direct(&self, device_id: &str, body: &str, reply_to: Option<&str>) -> Result<SyncMessage, CoreError> {
        if body.trim().is_empty() {
            return Err(failed("Nothing to send"));
        }
        let mut s = lock(&self.state);
        if s.directs.iter().any(|d| d.device_id == device_id && !d.online) {
            return Err(failed(readable(DIRECT_OFFLINE)));
        }
        // Any member of a mock channel can be written to.
        let name = s
            .channels
            .iter()
            .flat_map(|c| c.members.iter())
            .find(|m| m.device_id == device_id && !m.is_me)
            .map(|m| m.name.clone())
            .ok_or_else(|| failed(concat!("This ", seedwell_platform::computer!(), " shares no channel with that device")))?;
        let msg = SyncMessage {
            id: format!("{:032x}", now_s() as u128 * 1000 + 7),
            channel_id: String::new(),
            author_device: "HTU7WQB-QKZ4XNA-MFZWI3D-YLTMRWG".into(),
            author_name: "Kristian's MacBook Pro".into(),
            author_user: "Kristian".into(),
            is_me: true,
            agent: None,
            at_s: now_s(),
            reply_to: reply_to.map(str::to_string),
            topic: None,
            kind: SyncMessageKind::Text,
            body: body.into(),
            images: Vec::new(),
            files: Vec::new(),
            place: String::new(),
        };
        if !s.directs.iter().any(|d| d.device_id == device_id) {
            s.directs.push(MockDirect { device_id: device_id.into(), name, online: true, messages: Vec::new(), read: 0 });
        }
        let d = s.directs.iter_mut().find(|d| d.device_id == device_id).ok_or_else(gone)?;
        d.messages.push(msg.clone());
        d.read = d.messages.len();
        Ok(msg)
    }

    fn chat_mark_direct_read(&self, device_id: &str) {
        if let Some(d) = lock(&self.state).directs.iter_mut().find(|d| d.device_id == device_id) {
            d.read = d.messages.len();
        }
    }

    fn chat_delete_direct(&self, device_id: &str) -> Result<(), CoreError> {
        let mut s = lock(&self.state);
        let before = s.directs.len();
        s.directs.retain(|d| d.device_id != device_id);
        if s.directs.len() == before { Err(failed(concat!("There is no conversation with that device on this ", seedwell_platform::computer!()))) } else { Ok(()) }
    }

    fn chat_direct_agents(&self) -> SyncAgentAccess {
        lock(&self.state).direct_agents
    }

    fn chat_set_direct_agents(&self, access: SyncAgentAccess) {
        lock(&self.state).direct_agents = access;
    }

    fn chat_send(&self, id: &str, topic: Option<&str>, body: &str, reply_to: Option<&str>) -> Result<SyncMessage, CoreError> {
        if body.trim().is_empty() {
            return Err(failed("Nothing to send"));
        }
        self.with_chat(id, |m| {
            if m.f.role == SyncRole::ReadOnly {
                return Err(failed("Read only members of a channel cannot post"));
            }
            let c = m.chat.as_mut().ok_or_else(gone)?;
            let msg = SyncMessage {
                id: format!("{:032x}", c.messages.len() as u128 + now_s() as u128 * 1000),
                channel_id: m.f.id.clone(),
                author_device: "HTU7WQB-QKZ4XNA-MFZWI3D-YLTMRWG".into(),
                author_name: "Kristian's MacBook Pro".into(),
                author_user: "Kristian".into(),
                is_me: true,
                agent: None,
                at_s: now_s(),
                reply_to: reply_to.map(str::to_string),
                topic: topic.map(str::to_string),
                kind: SyncMessageKind::Text,
                body: body.into(),
                images: Vec::new(),
                files: Vec::new(),
                place: String::new(),
            };
            c.messages.push(msg.clone());
            c.read.insert(msg.id.clone());
            Ok(msg)
        })?
    }

    fn chat_mark_read(&self, id: &str, topic: Option<&str>) {
        let _ = self.with_chat(id, |m| {
            if let Some(c) = m.chat.as_mut() {
                let ids: Vec<String> = c.messages.iter().filter(|x| x.topic.as_deref() == topic).map(|x| x.id.clone()).collect();
                c.read.extend(ids);
            }
        });
    }

    fn chat_set_muted(&self, id: &str, muted: bool) {
        let _ = self.with_chat(id, |m| {
            if let Some(c) = m.chat.as_mut() {
                c.muted = muted;
            }
        });
    }

    fn chat_set_agents(&self, id: &str, open: bool) -> Result<(), CoreError> {
        self.with_chat(id, |m| {
            if !matches!(m.f.role, SyncRole::Owner | SyncRole::Admin) {
                return Err(failed("Only the channel's owners and admins can change whether agents may use it."));
            }
            if let Some(c) = m.chat.as_mut() {
                c.agents = open;
            }
            Ok(())
        })?
    }

    fn chat_rename(&self, id: &str, name: &str) -> Result<(), CoreError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(failed("a channel needs a name"));
        }
        self.with_chat(id, |m| m.f.name = name.chars().take(200).collect())
    }

    fn chat_set_wake_command(&self, id: &str, command: Option<&str>) -> Result<(), CoreError> {
        self.with_chat(id, |m| {
            if let Some(c) = m.chat.as_mut() {
                c.wake = command.map(str::trim).filter(|w| !w.is_empty()).map(str::to_string);
            }
        })
    }

    fn chat_leave(&self, id: &str) -> Result<(), CoreError> {
        let mut s = lock(&self.state);
        let before = s.channels.len();
        s.channels.retain(|m| m.f.id != id);
        if s.channels.len() == before { Err(failed(concat!("This channel is no longer on this ", seedwell_platform::computer!()))) } else { Ok(()) }
    }

    fn chat_groups(&self) -> Vec<SyncChatGroup> {
        lock(&self.state).groups.clone()
    }

    fn chat_group_new(&self, name: &str, icon: ChatGroupIcon) -> Result<SyncChatGroup, CoreError> {
        let name: String = name.trim().chars().take(seedwell_sync_net::chat_groups::GROUP_NAME_MAX).collect();
        let mut s = lock(&self.state);
        if name.is_empty() || s.groups.iter().any(|g| g.name.to_lowercase() == name.to_lowercase()) {
            return Err(failed(if name.is_empty() { "a group needs a name".to_owned() } else { format!("there is already a group named “{name}”") }));
        }
        s.next += 1;
        let g = SyncChatGroup { id: format!("{:012x}", s.next), name, icon };
        s.groups.push(g.clone());
        Ok(g)
    }

    fn chat_group_edit(&self, id: &str, name: Option<&str>, icon: Option<ChatGroupIcon>) -> Result<(), CoreError> {
        let mut s = lock(&self.state);
        let g = s.groups.iter_mut().find(|g| g.id == id).ok_or_else(|| failed("no such group"))?;
        if let Some(n) = name.map(str::trim).filter(|n| !n.is_empty()) {
            g.name = n.to_owned();
        }
        if let Some(i) = icon {
            g.icon = i;
        }
        Ok(())
    }

    fn chat_group_move(&self, id: &str, index: u32) -> Result<(), CoreError> {
        let mut s = lock(&self.state);
        let from = s.groups.iter().position(|g| g.id == id).ok_or_else(|| failed("no such group"))?;
        let g = s.groups.remove(from);
        let to = (index as usize).min(s.groups.len());
        s.groups.insert(to, g);
        Ok(())
    }

    fn chat_group_delete(&self, id: &str) -> Result<(), CoreError> {
        let mut s = lock(&self.state);
        let before = s.groups.len();
        s.groups.retain(|g| g.id != id);
        if s.groups.len() == before {
            return Err(failed("no such group"));
        }
        for c in s.channels.iter_mut().filter_map(|m| m.chat.as_mut()) {
            if c.group.as_deref() == Some(id) {
                c.group = None;
            }
        }
        Ok(())
    }

    fn chat_set_group(&self, channel_id: &str, group_id: Option<&str>) -> Result<(), CoreError> {
        if group_id.is_some_and(|g| !lock(&self.state).groups.iter().any(|x| x.id == g)) {
            return Err(failed("no such group"));
        }
        self.with_chat(channel_id, |m| {
            if let Some(c) = m.chat.as_mut() {
                c.group = group_id.map(str::to_owned);
            }
        })
    }

    fn snapshot(&self) -> SyncSnapshot {
        let t = self.started.elapsed().as_secs();
        let s = lock(&self.state);
        let folders: Vec<SyncFolder> = s
            .folders
            .iter()
            .map(|m| {
                let mut f = m.f.clone();
                if f.state == SyncState::Syncing {
                    // 42 % at the start, a percent every two seconds, then up to date.
                    let done = (42 + t / 2).min(100);
                    f.need_bytes = f.bytes * (100 - done) / 100;
                    f.need_files = f.need_files * (100 - done) / 58;
                    f.rate_in = if done < 100 { 12_000_000 + (t % 5) * 400_000 } else { 0 };
                    // The core's steady estimate: what is left over the mean rate.
                    f.eta_secs = (done < 100).then_some(f.need_bytes / 12_800_000).filter(|&e| e >= 10);
                    if done >= 100 {
                        f.state = SyncState::UpToDate;
                    }
                }
                if f.state == SyncState::UpToDate && f.name == "Photos" {
                    f.rate_out = 0;
                }
                f
            })
            .collect();
        // The folders and channels a device is connected for: where it is a member online.
        let online_in = |device: &str| -> Vec<String> {
            s.folders.iter().chain(&s.channels).filter(|m| m.members.iter().any(|d| d.device_id == device && d.online)).map(|m| m.f.id.clone()).collect()
        };
        let devices = vec![
            SyncDevice {
                id: "MFZWI3D-BONSGYC-YLTMRWG-QKZ4XNA".into(),
                name: "Studio iMac".into(),
                client: "Seedwell 0.1.5".into(),
                address: "192.168.68.20:22100".into(),
                via: "LAN".into(),
                folders: online_in("MFZWI3D-BONSGYC-YLTMRWG-QKZ4XNA"),
                rx_bytes: 8_400_000_000,
                tx_bytes: 1_250_000_000,
            },
            SyncDevice {
                id: "P2RFOJE-HTU7WQB-MFZWI3D-BONSGYC".into(),
                name: "Kristian's iPhone".into(),
                client: "Seedwell 0.1.5".into(),
                address: "84.212.33.10:41200".into(),
                via: "Internet".into(),
                folders: online_in("P2RFOJE-HTU7WQB-MFZWI3D-BONSGYC"),
                rx_bytes: 120_000_000,
                tx_bytes: 3_900_000_000,
            },
            SyncDevice {
                id: "QKZ4XNA-YLTMRWG-P2RFOJE-HTU7WQB".into(),
                name: "Office Mac mini".into(),
                client: "Seedwell 0.1.5".into(),
                address: "relay".into(),
                via: "Relay".into(),
                folders: online_in("QKZ4XNA-YLTMRWG-P2RFOJE-HTU7WQB"),
                rx_bytes: 0,
                tx_bytes: 52_000_000,
            },
        ];
        let name = if s.settings.device_name.is_empty() { s.settings.default_device_name.clone() } else { s.settings.device_name.clone() };
        SyncSnapshot { running: true, problem: None, device_id: "HTU7WQB-QKZ4XNA-MFZWI3D-YLTMRWG".into(), device_name: name, port: s.settings.port, folders, devices }
    }

    fn add_folder(&self, path: &str) -> Result<SyncFolder, CoreError> {
        let p = crate::settings::expand_home(path.trim());
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).filter(|n| !n.is_empty()).ok_or_else(|| failed("Choose a folder"))?;
        let path = p.display().to_string();
        if lock(&self.state).folders.iter().any(|m| path.starts_with(&m.f.path) || m.f.path.starts_with(&path)) {
            return Err(failed(format!("{path} overlaps a synced folder")));
        }
        Ok(self.add(name, path, SyncRole::Owner, false))
    }

    fn join(&self, key_or_link: &str, path: &str) -> Result<SyncFolder, CoreError> {
        let (info, _) = parse_link(key_or_link).ok_or_else(|| failed("Not a folder link"))?;
        if info.expired {
            return Err(failed("This link has expired"));
        }
        let path = if path.trim().is_empty() { self.join_path(key_or_link).unwrap_or_default() } else { path.trim().to_owned() };
        let name = Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "Folder".into());
        // A link for both: the channel too (a new mock channel, unless it is here), linked to the folder.
        let channel = match InviteLink::parse_bundle(key_or_link).ok().and_then(|(_, c)| c) {
            Some(c) => {
                let cid = c.invite.folder_id().to_string();
                if !lock(&self.state).channels.iter().any(|m| m.f.id == cid) {
                    // Under the link's id, so the link knows it is here.
                    let new = self.chat_join(&c.format_chat())?.id;
                    if let Some(m) = lock(&self.state).channels.iter_mut().find(|m| m.f.id == new) {
                        m.f.id = cid.clone();
                    }
                }
                Some(cid)
            }
            None => None,
        };
        let mut f = self.add(name, path, info.role, true);
        if let Some(c) = channel {
            self.set_channel(&f.id, Some(&c))?;
            f.channel_id = Some(c);
        }
        Ok(f)
    }

    fn set_channel(&self, id: &str, channel_id: Option<&str>) -> Result<(), CoreError> {
        if let Some(c) = channel_id
            && !lock(&self.state).channels.iter().any(|m| m.f.id == c)
        {
            return Err(failed(concat!("No such channel on this ", seedwell_platform::computer!())));
        }
        self.with(id, |m| m.f.channel_id = channel_id.map(str::to_string))
    }

    fn join_path(&self, key_or_link: &str) -> Option<String> {
        let (info, _) = parse_link(key_or_link)?;
        let name = info.name.unwrap_or_else(|| info.folder_id.split('-').next().unwrap_or("Folder").to_owned());
        let name = seedwell_platform::fs::clean_name(&name);
        Some(std::path::Path::new(&self.default_location()).join(name.trim().trim_start_matches('.')).display().to_string())
    }

    fn members(&self, id: &str) -> Vec<SyncMember> {
        self.with(id, |m| m.members.clone()).unwrap_or_default()
    }

    fn set_role(&self, id: &str, device_id: &str, role: SyncRole) -> Result<(), CoreError> {
        self.with(id, |m| {
            if m.f.role != SyncRole::Owner {
                return Err(failed("Only the folder's owner can change roles"));
            }
            let d = m.members.iter_mut().find(|d| d.device_id == device_id).ok_or_else(|| failed("Not a device of this folder"))?;
            d.role = role;
            d.expires_s = m.f.share_until_s.filter(|_| role != SyncRole::Owner);
            Ok(())
        })?
    }

    fn read_only_state(&self, id: &str) -> Option<seedwell_sync_net::status::ReadOnlyState> {
        let s = lock(&self.state);
        let f = s.folders.iter().find(|m| m.f.id == id)?;
        let (on, owner) = (s.read_only.contains(id), f.f.role == SyncRole::Owner);
        let held = on && !owner && f.f.role != SyncRole::ReadOnly;
        Some(seedwell_sync_net::status::ReadOnlyState { on, owner, held })
    }

    fn set_read_only(&self, id: &str, on: bool) -> Result<(), CoreError> {
        let mut s = lock(&self.state);
        let f = s.folders.iter().find(|m| m.f.id == id).ok_or_else(gone)?;
        if f.f.role != SyncRole::Owner {
            return Err(failed("Only the folder's owner can make it read only, or turn that off."));
        }
        if on {
            s.read_only.insert(id.to_string());
        } else {
            s.read_only.remove(id);
        }
        Ok(())
    }

    fn remove_device(&self, id: &str, device_id: &str) -> Result<(), CoreError> {
        self.with(id, |m| {
            // An owner removes anyone; an admin asks the owners to remove a user (Read & write, Read only).
            let user = m.members.iter().any(|d| d.device_id == device_id && matches!(d.role, SyncRole::ReadWrite | SyncRole::ReadOnly));
            if m.f.role == SyncRole::Admin && user {
                let asked = seedwell_sync_net::removals::Asked::Waiting;
                for d in m.members.iter_mut().filter(|d| d.device_id == device_id) {
                    (d.removal, d.removal_waiting) = (Some(crate::sync_text::removal_line(&asked)), true);
                }
                return Ok(());
            }
            if m.f.role != SyncRole::Owner {
                return Err(failed("Only the folder's owner can remove a device, or an admin a member at Read & write or Read only"));
            }
            if m.members.iter().any(|d| d.device_id == device_id && d.is_me) {
                return Err(failed(concat!("To stop syncing on this ", seedwell_platform::computer!(), ", remove the folder instead")));
            }
            m.members.retain(|d| d.device_id != device_id);
            m.f.gone.retain(|d| d.device_id != device_id);
            Ok(())
        })?
    }

    fn reshare(&self, id: &str) -> Result<SyncFolder, CoreError> {
        self.with(id, |m| {
            if !m.f.can_reshare {
                return Err(failed(concat!("An owner or admin of this folder can still let devices in: ask it to share the folder, or to make this ", seedwell_platform::computer!(), " an admin")));
            }
            m.f.id = mock_id(m.n + 100);
            m.f.role = SyncRole::Owner;
            m.f.access = SyncAccess::ReadWrite;
            m.f.state = SyncState::UpToDate;
            (m.f.waiting, m.f.can_reshare, m.f.members, m.f.connected) = (None, false, 0, 0);
            m.f.gone.clear();
            m.members = mock_members(SyncRole::Owner, &[], None);
            m.invites.clear();
            Ok(m.f.clone())
        })?
    }

    fn set_share_until(&self, id: &str, until_s: u64) -> Result<(), CoreError> {
        self.with(id, |m| {
            if m.f.role != SyncRole::Owner {
                return Err(failed("Only the folder's owner can change how long it is shared."));
            }
            if until_s != 0 && until_s <= now_s() {
                return Err(failed("Pick an end in the future."));
            }
            m.f.share_until_s = (until_s != 0).then_some(until_s);
            for d in &mut m.members {
                d.expires_s = m.f.share_until_s.filter(|_| d.role != SyncRole::Owner);
            }
            Ok(())
        })?
    }

    fn create_invite(&self, id: &str, role: SyncRole, max_uses: u32, valid_days: u32, channel_id: Option<&str>) -> Result<SyncInvite, CoreError> {
        let may = |m: &MockFolder, noun: &str| match (m.f.role, role) {
            (SyncRole::Owner, _) | (SyncRole::Admin, SyncRole::ReadWrite | SyncRole::ReadOnly) => Ok(()),
            (SyncRole::Admin, _) => Err(failed(format!("Only the {noun}'s owner can invite admins or owners"))),
            _ => Err(failed(format!("Only the {noun}'s owner or an admin can share it"))),
        };
        let mut s = lock(&self.state);
        let chat = match channel_id {
            None => None,
            Some(c) => {
                let ch = s.channels.iter_mut().find(|m| m.f.id == c).ok_or_else(|| failed(concat!("No such channel on this ", seedwell_platform::computer!())))?;
                may(ch, "channel").map_err(|e| failed(format!(concat!("This ", seedwell_platform::computer!(), " may not share the channel {} at that role ({e})"), ch.f.name, e = e)))?;
                let i = mock_invite(ch.n, ch.invites.len() as u32 + 3, &ch.f.name, role, max_uses, valid_days, true);
                ch.invites.insert(0, i.clone());
                Some((i, ch.f.id.clone(), ch.f.name.clone()))
            }
        };
        let st = &mut *s;
        let m = st.folders.iter_mut().chain(st.channels.iter_mut()).find(|m| m.f.id == id).ok_or_else(gone)?;
        may(m, if m.chat.is_some() { "channel" } else { "folder" })?;
        let mut i = mock_invite(m.n, m.invites.len() as u32 + 3, &m.f.name, role, max_uses, valid_days, m.chat.is_some());
        if let Some((ci, cid, cname)) = chat {
            let (fl, cl) = (InviteLink::parse(&i.link), InviteLink::parse_chat(&ci.link));
            if let (Ok(fl), Ok(cl)) = (fl, cl) {
                i.link = fl.format_bundle(&cl);
            }
            if m.f.channel_id.is_none() {
                m.f.channel_id = Some(cid.clone());
            }
            (i.channel_id, i.channel_name) = (Some(cid), Some(cname));
        }
        m.invites.insert(0, i.clone());
        Ok(i)
    }

    fn invites(&self, id: &str) -> Vec<SyncInvite> {
        self.with(id, |m| m.invites.clone()).unwrap_or_default()
    }

    fn revoke_invite(&self, id: &str, invite_id: &str) -> Result<(), CoreError> {
        let bundled = self.with(id, |m| {
            let i = m.invites.iter_mut().find(|i| i.id == invite_id).ok_or_else(|| failed("No such link"))?;
            i.revoked = true;
            let half = InviteLink::parse_bundle(&i.link).ok().and_then(|(_, c)| c).map(|c| seedwell_sync_proto::members::hex(&c.invite.id));
            Ok::<_, CoreError>(i.channel_id.clone().zip(half))
        })??;
        // A link for both: the channel's invitation goes too.
        if let Some((cid, iid)) = bundled
            && let Some(ch) = lock(&self.state).channels.iter_mut().find(|m| m.f.id == cid)
            && let Some(i) = ch.invites.iter_mut().find(|i| i.id == iid)
        {
            i.revoked = true;
        }
        Ok(())
    }

    fn rename(&self, id: &str, name: &str) -> Result<SyncFolder, CoreError> {
        let name = name.trim();
        if name.is_empty() || name.contains('/') || name.starts_with('.') {
            return Err(failed("Not a usable folder name"));
        }
        self.with(id, |m| {
            m.f.path = format!("{}/{name}", parent_of(&m.f.path));
            m.f.name = name.to_owned();
            m.f.clone()
        })
    }

    fn move_to(&self, id: &str, path: &str) -> Result<SyncFolder, CoreError> {
        let path = path.trim().to_owned();
        self.with(id, |m| {
            m.f.name = Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| m.f.name.clone());
            m.f.path = path;
            m.f.clone()
        })
    }

    fn remove(&self, id: &str) -> Result<String, CoreError> {
        let mut s = lock(&self.state);
        let i = s.folders.iter().position(|m| m.f.id == id).ok_or_else(gone)?;
        Ok(s.folders.remove(i).f.path)
    }

    fn pause(&self, id: &str, paused: bool) -> Result<(), CoreError> {
        self.with(id, |m| m.f.state = if paused { SyncState::Paused } else { SyncState::UpToDate })
    }

    fn rescan(&self, id: &str) -> Result<(), CoreError> {
        self.with(id, |_| ())
    }

    fn conflicts(&self, id: &str) -> Vec<SyncConflict> {
        let s = lock(&self.state);
        let Some(m) = s.folders.iter().find(|m| m.f.id == id && m.f.conflicts > 0) else { return Vec::new() };
        vec![conflict_of(
            Path::new(&m.f.path),
            "Plans/Budget 2027 (conflict, Studio iMac, 2026-10-24 18.05z).numbers".into(),
            "Plans/Budget 2027.numbers".into(),
        )]
    }

    fn resolve(&self, id: &str, _: &str, _: SyncKeep) -> Result<(), CoreError> {
        self.with(id, |m| m.f.conflicts = m.f.conflicts.saturating_sub(1))
    }

    fn confirm_deletes(&self, id: &str) -> Result<u64, CoreError> {
        self.with(id, |m| {
            let h = m.f.deletes_held.take().ok_or_else(|| failed("No deletes are held in this folder"))?;
            m.f.files = m.f.files.saturating_sub(h.files);
            m.f.state = SyncState::UpToDate;
            Ok(h.files)
        })?
    }

    fn restore_deleted(&self, id: &str) -> Result<(u64, u64), CoreError> {
        let only_here = lock(&self.state).only_here.remove(id).unwrap_or(0);
        self.with(id, |m| {
            let h = m.f.deletes_held.take().ok_or_else(|| failed("No deletes are held in this folder"))?;
            m.f.state = SyncState::UpToDate;
            Ok((h.files - only_here, only_here))
        })?
    }

    #[cfg(test)]
    fn mock_hold_deletes(&self, id: &str, files: u64, of: u64, only_here: u64) {
        lock(&self.state).only_here.insert(id.to_string(), only_here);
        let _ = self.with(id, |m| {
            m.f.deletes_held = Some(SyncDeletesHeld { files, of });
            m.f.state = SyncState::DeletesHeld;
        });
    }

    fn activity(&self, id: &str) -> SyncActivity {
        let s = lock(&self.state);
        let Some(m) = s.folders.iter().find(|m| m.f.id == id) else { return SyncActivity::default() };
        let pending = if m.f.state == SyncState::Syncing { vec!["Scans/2026/Receipts.pdf".into()] } else { Vec::new() };
        let conflicts = if m.f.conflicts > 0 { vec!["Plans/Budget 2027 (conflict, Studio iMac, 2026-10-24 18.05z).numbers".into()] } else { Vec::new() };
        SyncActivity { pending, pending_more: false, conflicts, own_ignores: false }
    }

    fn set_lan_only(&self, id: &str, lan_only: bool) -> Result<(), CoreError> {
        self.with(id, |m| m.f.lan_only = lan_only)
    }

    fn settings(&self) -> SyncSettings {
        lock(&self.state).settings.clone()
    }

    fn set_settings(&self, s: &SyncSettings) -> Result<(), CoreError> {
        let mut st = lock(&self.state);
        let port = st.settings.port;
        st.settings = SyncSettings { port, default_device_name: st.settings.default_device_name.clone(), ..s.clone() };
        Ok(())
    }

    fn set_port(&self, port: u16) -> Result<(), CoreError> {
        if port < 1024 {
            return Err(failed(seedwell_control::sync::PortChange::Invalid.to_string()));
        }
        lock(&self.state).settings.port = port;
        Ok(())
    }

    fn port_reachability(&self) -> Option<crate::types::ReachabilityInfo> {
        Some(crate::types::ReachabilityInfo { state: "mapped".into(), summary: concat!("Opened on the router with UPnP: your devices can reach this ", seedwell_platform::computer!()).into() })
    }

    fn default_location(&self) -> String {
        default_location_of(&lock(&self.state).settings.default_location)
    }
}

// ------------------------------------------------------------------------------------------ Core

impl Core {
    /// Starts sharing a folder on this Mac (this Mac becomes its owner).
    pub fn sync_add_folder(&self, path: String) -> Result<SyncFolder, CoreError> {
        self.backend.sync().add_folder(&path)
    }

    /// Joins a shared folder with an invitation link, at `path` (empty: the default place). Created when
    /// missing. The folder waits until one of its owners or admins is online and admits this Mac.
    pub fn sync_join(&self, key_or_link: String, path: String) -> Result<SyncFolder, CoreError> {
        self.backend.sync().join(&key_or_link, &path)
    }

    /// Makes a channel (this Mac is its owner). `agents`: Agents: Yes (open to agents on every member device), else
    /// No. Share it with `sync_create_invite` on its id.
    pub fn chat_new(&self, name: String, agents: bool) -> Result<SyncChannel, CoreError> {
        self.backend.sync().chat_new(&name, agents)
    }

    /// Creates a creator-owned private encrypted sub-chat inside `parent_id`, selecting approved members directly
    /// from the parent channel.
    pub fn chat_new_subchat(&self, parent_id: String, title: String, member_device_ids: Vec<String>, agents: bool) -> Result<SyncChannel, CoreError> {
        self.backend.sync().chat_new_subchat(&parent_id, &title, &member_device_ids, agents)
    }

    /// Adds a member from the parent channel into a creator-owned private sub-chat `sub_id`.
    pub fn chat_subchat_add_member(&self, sub_id: String, member_device_id: String) -> Result<(), CoreError> {
        self.backend.sync().chat_subchat_add_member(&sub_id, &member_device_id)
    }

    /// Whether opt-in offline encrypted DMs via shared channels' blind storage are enabled.
    pub fn chat_direct_offline(&self) -> bool {
        self.backend.sync().chat_direct_offline()
    }

    /// Enables or disables opt-in offline encrypted DMs via shared channels' blind storage.
    pub fn chat_set_direct_offline(&self, on: bool) -> Result<(), CoreError> {
        self.backend.sync().chat_set_direct_offline(on)
    }

    /// Joins a channel by its `seedwell://chat/` link. It waits until one of its owners or admins admits this Mac.
    pub fn chat_join(&self, link: String) -> Result<SyncChannel, CoreError> {
        self.backend.sync().chat_join(&link)
    }

    /// Posts a text message in `topic` (`None`: General) as the person at this Mac (Owner, Admin and Read & write
    /// members post).
    pub fn chat_send(&self, id: String, topic: Option<String>, body: String, reply_to: Option<String>) -> Result<SyncMessage, CoreError> {
        self.backend.sync().chat_send(&id, topic.as_deref(), &body, reply_to.as_deref())
    }

    /// Makes a topic in the channel (anyone who may post).
    pub fn chat_new_topic(&self, channel_id: String, title: String) -> Result<SyncTopic, CoreError> {
        self.backend.sync().chat_new_topic(&channel_id, &title)
    }

    /// Writes a private message (end-to-end encrypted) to a device this Mac has a conversation with or shares a
    /// channel with, while the two are connected directly (`SyncDirect::online`). Refused, with a plain reason,
    /// otherwise.
    pub fn chat_send_direct(&self, device_id: String, body: String, reply_to: Option<String>) -> Result<SyncMessage, CoreError> {
        self.backend.sync().chat_send_direct(&device_id, &body, reply_to.as_deref())
    }

    /// Deletes the private conversation with a device on this Mac: its messages and all this Mac knows of the
    /// device through it (the other device keeps its copy).
    pub fn chat_delete_direct(&self, device_id: String) -> Result<(), CoreError> {
        self.backend.sync().chat_delete_direct(&device_id)
    }

    /// Leaves the channel on this Mac: its messages here go (other members keep theirs).
    pub fn chat_leave(&self, id: String) -> Result<(), CoreError> {
        self.backend.sync().chat_leave(&id)
    }

    /// No notifications for the channel (an @mention still notifies: the app's rule).
    pub fn chat_set_muted(&self, id: String, muted: bool) {
        self.backend.sync().chat_set_muted(&id, muted)
    }

    /// The channel's Agents: Yes/No, for every member device (owners and admins: `chat_agents_menu` says whether
    /// this Mac may).
    pub fn chat_set_agents(&self, id: String, open: bool) -> Result<(), CoreError> {
        self.backend.sync().chat_set_agents(&id, open)
    }

    /// The command run for each message from another device while agents may read the channel (the message as
    /// JSON on its standard input); `None` or empty: none.
    pub fn chat_set_wake_command(&self, id: String, command: Option<String>) -> Result<(), CoreError> {
        self.backend.sync().chat_set_wake_command(&id, command.as_deref())
    }

    /// The channel's name on this Mac (each device names its channels, as folders).
    pub fn chat_rename(&self, id: String, name: String) -> Result<(), CoreError> {
        self.backend.sync().chat_rename(&id, &name)
    }

    /// Saves the device-wide settings. The device name applies at once; LAN discovery at the next start.
    pub fn set_sync_settings(&self, settings: SyncSettings) -> Result<(), CoreError> {
        self.backend.sync().set_settings(&settings)
    }

    /// Moves folder sync to `port` (1024-65535) now: refused at once when another app has it; otherwise sync
    /// starts again on it in the background, and `sync_settings().port` shows it a few seconds later.
    pub fn set_sync_port(&self, port: u16) -> Result<(), CoreError> {
        self.backend.sync().set_port(port)
    }

    /// Changes a device's role (owners only; a folder keeps at least one owner).
    pub fn sync_set_role(&self, id: String, device_id: String, role: SyncRole) -> Result<(), CoreError> {
        self.backend.sync().set_role(&id, &device_id, role)
    }

    /// Removes a device from the folder (owners only). It is cut off at once and keeps the files it has.
    pub fn sync_remove_device(&self, id: String, device_id: String) -> Result<(), CoreError> {
        self.backend.sync().remove_device(&id, &device_id)
    }

    /// Shares a folder again from this computer when every owner and admin of it is gone (`SyncFolder::can_reshare`):
    /// it becomes a new folder owned here, at the same place, its files untouched (nothing is deleted, moved or
    /// downloaded again); the old folder is left. Returns the new folder (its Share dialog makes a link). Blocks while
    /// the folder stops: call it off the main thread.
    pub fn sync_reshare(&self, id: String) -> Result<SyncFolder, CoreError> {
        self.backend.sync().reshare(&id)
    }

    /// Sets how long the folder is shared (owners only): `until_s` Unix seconds, 0 = no end. After it every
    /// device but the owners is cut off (it keeps its files) and no link admits anyone; a later end, or none,
    /// lets them back in. An end in the past is refused (to cut a device off now, remove it).
    pub fn sync_set_share_until(&self, id: String, until_s: u64) -> Result<(), CoreError> {
        self.backend.sync().set_share_until(&id, until_s)
    }

    /// Makes an invitation link: `max_uses` 0 = unlimited, `valid_days` (how long the link admits) 0 = no
    /// expiry. Owners invite at any role, admins at Read & write or Read only. With `channel_id` (for a folder), one
    /// link for the folder and that channel, with the same role, uses and expiry: refused, with the reason, when this
    /// Mac may not share the channel at that role. The folder goes with the channel here if it had none.
    pub fn sync_create_invite(&self, id: String, role: SyncRole, max_uses: u32, valid_days: u32, channel_id: Option<String>) -> Result<SyncInvite, CoreError> {
        self.backend.sync().create_invite(&id, role, max_uses, valid_days, channel_id.as_deref())
    }

    /// Sets the channel that goes with a folder on this Mac (`None`: none). A channel that is not here is refused.
    pub fn sync_set_channel(&self, id: String, channel_id: Option<String>) -> Result<(), CoreError> {
        self.backend.sync().set_channel(&id, channel_id.as_deref())
    }

    /// Revokes an invitation: it admits nobody from now on.
    pub fn sync_revoke_invite(&self, id: String, invite_id: String) -> Result<(), CoreError> {
        self.backend.sync().revoke_invite(&id, &invite_id)
    }

    /// Renames the folder on this Mac (its directory); other devices keep their names.
    pub fn sync_rename(&self, id: String, name: String) -> Result<SyncFolder, CoreError> {
        self.backend.sync().rename(&id, &name)
    }

    /// Moves the folder on this Mac to `path` (the full new path). Blocks while the files move.
    pub fn sync_move(&self, id: String, path: String) -> Result<SyncFolder, CoreError> {
        self.backend.sync().move_to(&id, &path)
    }

    /// Stops syncing the folder on this computer; other devices keep their copy. With `trash_files` the folder then
    /// goes to the Trash (the Recycle Bin on Windows), checked first: a folder that cannot go there (one the Recycle Bin
    /// would delete at once; with a stand-in Trash folder, one on another volume) stays synced, and the error says why
    /// and what to do.
    /// `Some`: the folder stopped syncing but the move failed afterwards; the alert to show. A folder no longer on disk
    /// has nothing to move. Blocks while the folder stops and moves: call it off the main thread.
    pub fn sync_remove(&self, id: String, trash_files: bool) -> Result<Option<crate::sync_text::SyncAlert>, CoreError> {
        crate::sync_removal::sync_remove(&*self.backend, &id, trash_files)
    }

    pub fn sync_pause(&self, id: String, paused: bool) -> Result<(), CoreError> {
        self.backend.sync().pause(&id, paused)
    }

    /// Scans the whole folder now.
    pub fn sync_rescan(&self, id: String) -> Result<(), CoreError> {
        self.backend.sync().rescan(&id)
    }

    /// How many of a folder's files no other device is known to hold: they go from the others' reach when this
    /// computer stops syncing it (reads its whole index: call when its removal question opens, not every second).
    pub fn sync_only_here(&self, id: String) -> u64 {
        self.backend.sync().only_here(&id)
    }

    /// The conflict copies in a folder (reads its whole index: call when its page opens, not every second).
    pub fn sync_conflicts(&self, id: String) -> Vec<SyncConflict> {
        self.backend.sync().conflicts(&id)
    }

    /// Resolves a conflict (`copy` from [`SyncConflict::copy`]). Nothing is deleted: the version not
    /// kept goes to the folder's archive.
    pub fn sync_resolve_conflict(&self, id: String, copy: String, keep: SyncKeep) -> Result<(), CoreError> {
        self.backend.sync().resolve(&id, &copy, keep)
    }

    /// Delete Everywhere for the deletes held in a folder (SPEC §7G.2, *Mass deletes*; its page's
    /// `SyncPageCommand::DeleteEverywhere`): they are recorded and go to every device. Returns how many. Refused (an
    /// error the host shows, `sync_deletes_failed`) when nothing is held there any more (answered on another of the
    /// user's screens, or by an agent). Records every held delete before it returns, holding the folder's index while
    /// it does (about a second for 10 000 files on an SSD): the hosts await its `async` form, which runs it apart from
    /// their UI thread. The answer is kept before anything is recorded, so a quit or crash meanwhile finishes it at the
    /// next start.
    pub fn sync_delete_everywhere(&self, id: String) -> Result<u64, CoreError> {
        self.backend.sync().confirm_deletes(&id)
    }

    /// Restore Files for the deletes held in a folder (`SyncPageCommand::RestoreFiles`): this computer downloads them
    /// again from the devices that have them; nothing changes on those. Files only this computer had cannot come back
    /// (they were recorded deleted): then the alert the host shows, in the core's words (`Some`). Refused, and to be
    /// called, as [`Self::sync_delete_everywhere`].
    pub fn sync_restore_files(&self, id: String) -> Result<Option<crate::sync_text::SyncAlert>, CoreError> {
        let (fetching, only_here) = self.backend.sync().restore_deleted(&id)?;
        Ok(crate::sync_text::sync_restore_alert(fetching, only_here))
    }

    /// Only sync a folder with devices on the local network (or with every device again).
    pub fn sync_set_lan_only(&self, id: String, lan_only: bool) -> Result<(), CoreError> {
        self.backend.sync().set_lan_only(&id, lan_only)
    }
}

#[uniffi::export]
impl Core {
    /// Opens the core with the Keychain for folder sync's keys (the app's own run). `Core::new` keeps
    /// them in a 0600 file in the state folder instead (tests, `--mock`, isolated QA runs).
    #[uniffi::constructor]
    pub fn with_secret_vault(options: crate::CoreOptions, vault: Arc<dyn SecretVault>) -> Result<Arc<Self>, CoreError> {
        Core::open(options, Some(vault))
    }

    /// Every folder and connected device. Cheap; the menu and the window call it once a second while open.
    pub fn sync_snapshot(&self) -> SyncSnapshot {
        self.backend.sync().snapshot()
    }

    /// What a pasted text is: an invitation link (its role, name hint and expiry), or `None` (also for bare
    /// keys of the test builds).
    pub fn sync_parse_link(&self, text: String) -> Option<SyncLinkInfo> {
        let (mut info, _) = parse_link(&text)?;
        info.already_synced = self.backend.sync().snapshot().folders.iter().any(|f| f.id == info.folder_id);
        if let Some(cid) = bundled_channel(&text) {
            info.channel_joined = self.backend.sync().chat_channels().iter().any(|c| c.id == cid);
        }
        Some(info)
    }

    /// Why a pasted text is not a link this Mac can use, as a sentence for the add modal ("This link was made by a
    /// newer Seedwell: update Seedwell to use it."); `None` when [`Core::sync_parse_link`] reads it, or the text
    /// is empty.
    pub fn sync_link_problem(&self, text: String) -> Option<String> {
        if text.trim().is_empty() {
            return None;
        }
        InviteLink::parse_bundle(&text).err().map(|e| readable(&e.to_string()))
    }

    /// Every channel, by name. Cheap; called once a second.
    pub fn chat_channels(&self) -> Vec<SyncChannel> {
        self.backend.sync().chat_channels()
    }

    /// What a pasted channel link is (`folder_id` is the channel's id), or `None`.
    pub fn chat_parse_link(&self, text: String) -> Option<SyncLinkInfo> {
        let mut info = parse_chat_link(&text)?;
        info.already_synced = self.backend.sync().chat_channels().iter().any(|c| c.id == info.folder_id);
        Some(info)
    }

    /// A page of a channel's messages in `topic` (`None`: General), oldest first: the `limit` newest before
    /// `before` (a message id), or the newest. Cheap; called on scroll.
    pub fn chat_messages(&self, id: String, topic: Option<String>, before: Option<String>, limit: u32) -> Vec<SyncMessage> {
        self.backend.sync().chat_messages(&id, topic.as_deref(), before.as_deref(), limit)
    }

    /// Every message of the channel's `topic` (`None`: General) is read. Cheap (the mark is saved on the core's
    /// threads): the hosts call it on their UI thread.
    pub fn chat_mark_read(&self, id: String, topic: Option<String>) {
        self.backend.sync().chat_mark_read(&id, topic.as_deref())
    }

    /// The channel's topics, newest activity first (General is not listed). Cheap.
    pub fn chat_topics(&self, channel_id: String) -> Vec<SyncTopic> {
        self.backend.sync().chat_topics(&channel_id)
    }

    /// Every device this Mac has private messages with, newest first. Cheap.
    pub fn chat_directs(&self) -> Vec<SyncDirect> {
        self.backend.sync().chat_directs()
    }

    /// The private messages with a device, oldest first (`channel_id` is empty).
    pub fn chat_direct_messages(&self, device_id: String, before: Option<String>, limit: u32) -> Vec<SyncMessage> {
        self.backend.sync().chat_direct_messages(&device_id, before.as_deref(), limit)
    }

    /// Every private message from the device is read. Cheap (the mark is saved on the core's threads): the hosts
    /// call it on their UI thread.
    pub fn chat_mark_direct_read(&self, device_id: String) {
        self.backend.sync().chat_mark_direct_read(&device_id)
    }

    /// The line a private conversation's page shows instead of the message field while the other device is not
    /// connected directly.
    pub fn chat_direct_offline_text(&self) -> String {
        DIRECT_OFFLINE.into()
    }

    /// What agents on this Mac may do with private messages.
    pub fn chat_direct_agents(&self) -> SyncAgentAccess {
        self.backend.sync().chat_direct_agents()
    }

    /// Sets what agents on this Mac may do with private messages.
    pub fn chat_set_direct_agents(&self, access: SyncAgentAccess) {
        self.backend.sync().chat_set_direct_agents(access)
    }

    /// Where a joined folder goes by default: `<default location>/<name>`, numbered when taken. Looks at the disk (the
    /// numbering, and whether the default location is a folder that may be used): never on a host's UI thread (the Add
    /// dialog reads it with `sync_add_places`).
    pub fn sync_join_path(&self, key_or_link: String) -> Option<String> {
        self.backend.sync().join_path(&key_or_link)
    }

    /// The folder's devices and their roles (this Mac first). Never waits for the folder's core.
    pub fn sync_members(&self, id: String) -> Vec<SyncMember> {
        self.backend.sync().members(&id)
    }

    /// The folder's invitations, newest first (links for those this Mac made). Never waits for the core.
    pub fn sync_invites(&self, id: String) -> Vec<SyncInvite> {
        self.backend.sync().invites(&id)
    }

    /// Which paths of a folder are busy, for Finder's badges ([`SyncActivity`]).
    pub fn sync_activity(&self, id: String) -> SyncActivity {
        self.backend.sync().activity(&id)
    }

    pub fn sync_settings(&self) -> SyncSettings {
        self.backend.sync().settings()
    }

    /// Whether the router opened the sync port (`None` while sync is not running).
    pub fn sync_reachability(&self) -> Option<crate::types::ReachabilityInfo> {
        self.backend.sync().port_reachability()
    }

    /// Where joined folders go: the setting, else `~/Seedwell`.
    pub fn sync_default_location(&self) -> String {
        self.backend.sync().default_location()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_conflict_named_in_utc_is_shown_in_local_time() {
        let at = 1_792_938_720; // 2026-10-25 14:32 UTC
        let c = conflict_of(Path::new("/d"), "a (conflict, iMac, 2026-10-25 14.32z).txt".into(), "a.txt".into());
        let local = seedwell_sync::clock::local_stamp(at, seedwell_engine::util::local_utc_offset(at));
        assert_eq!((c.device.as_str(), c.when.as_str()), ("iMac", local.as_str()));
        let old = conflict_of(Path::new("/d"), "a (conflict, iMac, 2026-10-25 15.32).txt".into(), "a.txt".into());
        assert_eq!(old.when, "2026-10-25 15.32", "named before 0.1.9: local time already");
    }

    #[test]
    fn messages_read_as_sentences() {
        assert_eq!(readable("no such folder"), "No such folder.");
        assert_eq!(readable("/x overlaps the synced folder /y"), "/x overlaps the synced folder /y.");
        assert_eq!(readable("Done."), "Done.");
    }

    struct MemVault(Mutex<std::collections::HashMap<String, Vec<u8>>>);
    impl SecretVault for MemVault {
        fn get(&self, name: String) -> Result<Option<Vec<u8>>, VaultError> {
            Ok(lock(&self.0).get(&name).cloned())
        }
        fn put(&self, name: String, value: Vec<u8>) -> Result<(), VaultError> {
            if name.is_empty() {
                return Err(VaultError::Failed { message: "no name".into() });
            }
            lock(&self.0).insert(name, value);
            Ok(())
        }
        fn delete(&self, name: String) -> Result<(), VaultError> {
            lock(&self.0).remove(&name);
            Ok(())
        }
    }

    #[test]
    fn the_vault_serves_as_the_secret_store() {
        let v: Arc<dyn SecretVault> = Arc::new(MemVault(Mutex::new(Default::default())));
        let dir = tempfile::tempdir().unwrap();
        let s = secret_store(Some(v), dir.path());
        s.put("device", b"k").unwrap();
        assert_eq!(s.get("device").unwrap(), Some(b"k".to_vec()));
        s.delete("device").unwrap();
        assert_eq!(s.get("device").unwrap(), None);
        let e = s.put("", b"x").unwrap_err();
        assert!(e.to_string().contains("Keychain: no name"), "{e}");
        assert!(!dir.path().join("sync").exists(), "nothing written to disk");
        // Without a vault: the state folder's own (in `sync/`, which the service makes): on Windows DPAPI-sealed files
        // in `sync/vault`, elsewhere the 0600 file.
        std::fs::create_dir_all(dir.path().join("sync")).unwrap();
        let (f, problem) = secret_store_checked(None, dir.path());
        assert_eq!(problem, None);
        f.put("device", b"k").unwrap();
        assert_eq!(f.get("device").unwrap(), Some(b"k".to_vec()));
        assert_eq!((dir.path().join("sync/vault").is_dir(), dir.path().join("sync/secrets").exists()), (cfg!(windows), !cfg!(windows)));
    }

    fn mock_core() -> (Arc<Core>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(crate::CoreOptions {
            config_dir: dir.path().display().to_string(),
            mock: true,
            allow_loopback_trackers: false,
            forbidden_root: None,
        })
        .unwrap();
        (core, dir)
    }

    #[test]
    fn the_mock_serves_folders_in_every_state() {
        let (core, _d) = mock_core();
        let s = core.sync_snapshot();
        assert!(s.running && s.problem.is_none());
        let states: Vec<SyncState> = s.folders.iter().map(|f| f.state).collect();
        for want in [SyncState::UpToDate, SyncState::Syncing, SyncState::WaitingForDevices, SyncState::Missing] {
            assert!(states.contains(&want), "{want:?} in {states:?}");
        }
        assert!(s.folders.iter().any(|f| f.conflicts > 0 && f.access == SyncAccess::ReadWrite));
        assert!(s.folders.iter().any(|f| f.access == SyncAccess::ReadOnly));
        let syncing = s.folders.iter().find(|f| f.state == SyncState::Syncing).unwrap();
        assert!(syncing.rate_in > 0 && syncing.need_bytes > 0 && syncing.need_bytes < syncing.bytes);
        assert!(s.devices.iter().any(|d| d.via == "LAN") && s.devices.iter().any(|d| d.via == "Relay"));
        let projects = s.folders.iter().find(|f| f.conflicts > 0).unwrap();
        let c = core.sync_conflicts(projects.id.clone());
        assert_eq!(c.len(), 1);
        assert!(c[0].path.contains("(conflict, "));
        assert!(core.sync_conflicts(s.folders[0].id.clone()).is_empty());
    }

    /// The failures: a folder whose deletes are held looking like any other to the host (no box, no words, no
    /// notification), an answer that leaves the hold in place, a Restore Files that quietly lets go of files only this
    /// computer had, or a second answer (from another window, an agent) doing anything but saying it was refused. Walks it as the Mac and Windows hosts do: the snapshot, the folder's
    /// line and badge, its page's box and buttons, the poll that posts notifications, then each answer by its command.
    #[test]
    fn held_deletes_from_the_snapshot_to_each_answer() {
        use crate::sync_page::{SyncPageCommand, SyncPageInput, sync_page_model};
        let (core, _d) = mock_core();
        let page_of = |core: &Core, id: &str| {
            let input = SyncPageInput {
                snapshot: core.sync_snapshot(),
                selected: Some(id.to_string()),
                members: Vec::new(),
                conflicts: Vec::new(),
                channels: Vec::new(),
                on_demand_off: false,
                now_unix_s: now_s(),
            };
            sync_page_model(input, crate::sync_menu::SyncRemoval::new(), Arc::new(crate::library::tests::Clock), crate::host::host_windows_all(), Vec::new()).page.unwrap()
        };
        let mut told = std::collections::HashSet::new();
        for (answer, want) in [(SyncPageCommand::DeleteEverywhere, 1234), (SyncPageCommand::RestoreFiles, 1234)] {
            let id = core.sync_snapshot().folders.iter().find(|f| f.name == "Photos").unwrap().id.clone();
            core.backend.sync().mock_hold_deletes(&id, 1234, 1800, 3);
            let f = core.sync_snapshot().folders.into_iter().find(|f| f.id == id).unwrap();
            assert_eq!(f.state, SyncState::DeletesHeld);
            assert_eq!(crate::sync_text::sync_folder_subtitle(f.clone()), "Waiting for you: 1234 of 1800 files deleted here");
            assert_eq!(crate::sync_text::sync_folder_badge(f.clone()), crate::sync_text::SyncBadge::Attention);
            let page = page_of(&core, &id);
            let b = page.deletes.expect("the page asks");
            assert!(b.text.contains("nothing is deleted anywhere else"), "{}", b.text);
            let cmds: Vec<SyncPageCommand> = b.buttons.iter().map(|b| b.command.clone()).collect();
            assert_eq!(cmds, [SyncPageCommand::AskRemove, SyncPageCommand::DeleteEverywhere, SyncPageCommand::RestoreFiles]);
            let titles: Vec<&str> = b.buttons.iter().map(|b| b.title.as_str()).collect();
            assert_eq!(titles, ["Stop Syncing…", "Delete Everywhere…", "Restore Files"]);
            assert!(b.buttons[1].question.as_ref().is_some_and(|q| q.destructive && q.title == "Delete 1234 files everywhere?"), "asks first");
            // The poll posts it once, then not again while it waits.
            let snap = core.sync_snapshot();
            let posted = crate::notify::held_step(&mut told, &snap.folders);
            assert_eq!(posted.len(), 1);
            assert!(posted[0].title.contains("Photos") && posted[0].click == "folder-sync", "{:?}", posted[0]);
            assert!(crate::notify::held_step(&mut told, &snap.folders).is_empty());
            // The answer, as the page's command runs it. Restore Files says which files cannot come back.
            match answer {
                SyncPageCommand::DeleteEverywhere => assert_eq!(core.sync_delete_everywhere(id.clone()).unwrap(), want),
                _ => {
                    let alert = core.sync_restore_files(id.clone()).unwrap().expect("the user is told");
                    assert_eq!(alert.title, "3 files can't come back");
                    assert!(alert.text.contains("Downloading 1231 files again"), "{}", alert.text);
                    assert!(alert.text.contains("3 files only this") && alert.text.contains("they may be in the Trash"), "{}", alert.text);
                }
            }
            assert!(page_of(&core, &id).deletes.is_none(), "answered: the box goes");
            assert!(core.sync_snapshot().folders.iter().all(|f| f.deletes_held.is_none()));
            assert!(crate::notify::held_step(&mut told, &core.sync_snapshot().folders).is_empty());
            // A second answer is refused, in an alert's words.
            let e = core.sync_delete_everywhere(id.clone()).unwrap_err();
            let alert = crate::sync_text::sync_deletes_failed("Photos".into(), e.to_string());
            assert_eq!(alert.title, "Couldn't change the deleted files in “Photos”");
        }
    }

    /// The mock gives both hosts' renders a members panel to draw: roles of every kind, an owner's role menus, each
    /// way of reaching a device, and a member away for days on a folder and on a channel.
    #[test]
    fn the_mock_has_members_with_roles_reach_and_one_gone() {
        use crate::sync_page::{SyncMemberReach, SyncPageInput, sync_page_model};
        let (core, _d) = mock_core();
        let s = core.sync_snapshot();
        let photos = s.folders.iter().find(|f| f.name == "Photos").unwrap().clone();
        assert_eq!(photos.gone.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(), ["Old iPad"]);
        let input = SyncPageInput {
            snapshot: s.clone(),
            selected: Some(photos.id.clone()),
            members: core.sync_members(photos.id.clone()),
            conflicts: Vec::new(),
            channels: core.chat_channels(),
            on_demand_off: false,
            now_unix_s: now_s(),
        };
        let page = sync_page_model(input, crate::sync_menu::SyncRemoval::new(), Arc::new(crate::library::tests::Clock), crate::host::host_windows_all(), Vec::new()).page.unwrap();
        let reach: Vec<SyncMemberReach> = page.members.rows.iter().map(|r| r.reach).collect();
        for want in [SyncMemberReach::ThisDevice, SyncMemberReach::LocalNetwork, SyncMemberReach::Internet, SyncMemberReach::Relay, SyncMemberReach::Away] {
            assert!(reach.contains(&want), "{want:?} in {reach:?}");
        }
        assert!(page.members.rows.iter().filter(|r| !r.name.contains("(this")).all(|r| r.role_menu.is_some()), "an owner gets every other member's menu");
        assert_eq!(page.gone.len(), 1);

        let family = core.chat_channels().into_iter().find(|c| c.name == "Family").unwrap();
        assert_eq!((family.members, family.gone.len()), (5, 1));
        let members = core.sync_members(family.id.clone());
        for role in [SyncRole::Owner, SyncRole::Admin, SyncRole::ReadWrite, SyncRole::ReadOnly] {
            assert!(members.iter().any(|m| m.role == role), "{role:?}: a member of every role");
        }
        assert!(members.iter().any(|m| m.online && !m.is_me) && members.iter().any(|m| !m.online));
    }

    /// A mock folder where this Mac has `role`.
    fn s_folder(core: &Core, role: SyncRole) -> String {
        core.sync_snapshot().folders.into_iter().find(|f| f.role == role).map(|f| f.id).expect("a mock folder with that role")
    }

    #[test]
    fn the_mock_adds_joins_edits_and_removes() {
        let (core, _d) = mock_core();
        let n = core.sync_snapshot().folders.len();
        let f = core.sync_add_folder("/tmp/seedwell-mock/Notes".into()).unwrap();
        assert_eq!((f.name.as_str(), f.access), ("Notes", SyncAccess::ReadWrite));
        assert!(core.sync_add_folder("/tmp/seedwell-mock/Notes/Inner".into()).is_err(), "overlap");
        assert_eq!(f.role, SyncRole::Owner);
        let rw = core.sync_create_invite(f.id.clone(), SyncRole::ReadWrite, 1, 7, None).unwrap().link;
        let ro = core.sync_create_invite(f.id.clone(), SyncRole::ReadOnly, 0, 0, None).unwrap();
        assert!(rw.starts_with("seedwell://sync/") && rw.ends_with("?name=Notes"), "{rw}");
        assert_eq!((ro.max_uses, ro.expires_s), (0, None));
        assert_eq!(core.sync_invites(f.id.clone()).len(), 2);
        let info = core.sync_parse_link(rw.clone()).unwrap();
        assert_eq!((info.role, info.name.as_deref(), info.expired), (SyncRole::ReadWrite, Some("Notes"), false));
        assert!(info.expires_s.is_some());
        assert_eq!(core.sync_parse_link(ro.link.clone()).unwrap().role, SyncRole::ReadOnly);
        assert!(core.sync_parse_link("hello".into()).is_none());
        assert!(core.sync_parse_link("SWW-AAAA".into()).is_none(), "bare keys are no longer links");
        assert_eq!(core.sync_link_problem(rw.clone()), None);
        assert_eq!(core.sync_link_problem("  ".into()), None);
        assert_eq!(core.sync_link_problem("hello".into()).as_deref(), Some("Not a Seedwell folder link."));
        assert_eq!(core.sync_link_problem("SWW-AAAA".into()).as_deref(), Some("Folder keys are no longer shared: ask for a link to the folder."));
        assert_eq!(core.sync_link_problem(format!("{}X", &rw[..40])).as_deref(), Some("The folder link is damaged or incomplete."));
        let place = core.sync_join_path(rw.clone()).unwrap();
        assert!(std::path::Path::new(&place).ends_with("Seedwell/Notes"), "{place}");
        let j = core.sync_join(ro.link.clone(), "/tmp/seedwell-mock/Joined".into()).unwrap();
        assert_eq!((j.access, j.state), (SyncAccess::ReadOnly, SyncState::WaitingForAdmin));
        // Roles: the mock's own device is the owner of what it adds.
        let members = core.sync_members(f.id.clone());
        assert!(members[0].is_me && members[0].role == SyncRole::Owner);
        // How long it is shared: the owner's setting, shown on the folder and as non-owners' access end.
        let end = now_s() + 7 * 86_400;
        assert!(core.sync_set_share_until(f.id.clone(), now_s() - 1).is_err(), "an end in the past");
        core.sync_set_share_until(f.id.clone(), end).unwrap();
        assert_eq!(core.sync_snapshot().folders.iter().find(|x| x.id == f.id).unwrap().share_until_s, Some(end));
        assert_eq!(core.sync_members(f.id.clone())[0].expires_s, None, "an owner's access does not end");
        let admin = s_folder(&core, SyncRole::Admin);
        let e = core.sync_set_share_until(admin, end).unwrap_err();
        assert!(e.to_string().contains("Only the folder's owner"), "{e}");
        core.sync_set_share_until(f.id.clone(), 0).unwrap();
        assert_eq!(core.sync_snapshot().folders.iter().find(|x| x.id == f.id).unwrap().share_until_s, None);
        core.sync_revoke_invite(f.id.clone(), ro.id.clone()).unwrap();
        assert!(core.sync_invites(f.id.clone()).iter().any(|i| i.id == ro.id && i.revoked));
        // Channels: one with an agent's answer and a reply to it.
        let chans = core.chat_channels();
        assert_eq!(chans.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["Family", "Ola & Kristian", "Release notes"]);
        let fam = &chans[0];
        assert_eq!((fam.role, fam.unread, fam.agents), (SyncRole::Owner, 3, false), "General's 1 and the topic's 2");
        let general = core.chat_messages(fam.id.clone(), None, None, 50);
        assert!(general.iter().all(|m| m.topic.is_none()) && general.len() == 4, "with one from the user's phone");
        let topics = core.chat_topics(fam.id.clone());
        assert_eq!((topics.len(), topics[0].title.as_str(), topics[0].messages, topics[0].unread), (1, "Lørdag", 3, 2));
        let msgs = core.chat_messages(fam.id.clone(), Some(topics[0].id.clone()), None, 50);
        assert!(msgs.iter().any(|m| m.agent.is_some() && m.reply_to.is_some()) && msgs.iter().any(|m| !m.is_me));
        assert_eq!(core.chat_messages(fam.id.clone(), Some(topics[0].id.clone()), Some(msgs[2].id.clone()), 1), vec![msgs[1].clone()]);
        let sent = core.chat_send(fam.id.clone(), Some(topics[0].id.clone()), "På vei!".into(), Some(msgs[2].id.clone())).unwrap();
        assert!(sent.is_me && sent.agent.is_none() && sent.topic == Some(topics[0].id.clone()));
        core.chat_mark_read(fam.id.clone(), Some(topics[0].id.clone()));
        assert_eq!(core.chat_topics(fam.id.clone())[0].unread, 0);
        assert_eq!(core.chat_channels()[0].unread, 1, "General's is left");
        core.chat_mark_read(fam.id.clone(), None);
        let t = core.chat_new_topic(fam.id.clone(), "Søndag".into()).unwrap();
        assert_eq!(core.chat_topics(fam.id.clone()).len(), 2);
        assert_eq!(t.title, "Søndag");
        // A private conversation, and a new one with a channel member.
        let dms = core.chat_directs();
        assert_eq!((dms.len(), dms[0].unread), (1, 2));
        let pm = core.chat_direct_messages(dms[0].device_id.clone(), None, 10);
        assert!(pm.len() == 4 && pm.iter().all(|m| m.channel_id.is_empty()));
        // The last carries a file, asked for by the conversation's place.
        assert_eq!((pm[3].files.len(), pm[3].place.clone()), (1, format!("dm:{}", dms[0].device_id)));
        core.chat_mark_direct_read(dms[0].device_id.clone());
        assert_eq!(core.chat_directs()[0].unread, 0);
        let kari = core.sync_members(fam.id.clone()).into_iter().find(|m| !m.is_me).unwrap();
        core.chat_send_direct(kari.device_id.clone(), "Hei".into(), None).unwrap();
        assert_eq!(core.chat_directs().len(), 2);
        assert!(core.chat_send_direct("NOT-A-MEMBER".into(), "Hei".into(), None).is_err());
        assert_eq!(core.chat_direct_agents(), SyncAgentAccess::Off);
        core.chat_set_direct_agents(SyncAgentAccess::Read);
        assert_eq!(core.chat_direct_agents(), SyncAgentAccess::Read);
        core.chat_set_agents(fam.id.clone(), true).unwrap();
        core.chat_set_muted(fam.id.clone(), true);
        core.chat_rename(fam.id.clone(), " Family dinners ".into()).unwrap();
        assert!(core.chat_rename(fam.id.clone(), "  ".into()).is_err());
        assert!(core.chat_channels().iter().any(|c| c.id == fam.id && c.name == "Family dinners"));
        core.chat_rename(fam.id.clone(), "Family".into()).unwrap();
        core.chat_rename(fam.id.clone(), "Family".into()).unwrap();
        core.chat_set_wake_command(fam.id.clone(), Some("~/bin/wake".into())).unwrap();
        let fam2 = core.chat_channels().into_iter().find(|c| c.id == fam.id).unwrap();
        assert_eq!((fam2.unread, fam2.agents, fam2.muted, fam2.wake_command.as_deref()), (0, true, true, Some("~/bin/wake")));
        assert_eq!(core.sync_members(fam.id.clone()).len(), 5, "membership calls take a channel's id");
        let chat_link = core.sync_create_invite(fam.id.clone(), SyncRole::ReadWrite, 1, 7, None).unwrap().link;
        assert!(chat_link.starts_with("seedwell://chat/"), "{chat_link}");
        assert!(core.sync_parse_link(chat_link.clone()).is_none() && core.chat_parse_link(chat_link.clone()).is_some());
        assert!(core.sync_link_problem(chat_link).is_some_and(|p| p.contains("channel")));
        // A folder with a chat, and one link for both.
        let photos = core.sync_snapshot().folders.into_iter().find(|f| f.name == "Photos").unwrap();
        assert_eq!(photos.channel_id, Some(fam.id.clone()));
        let n_ch = core.sync_invites(fam.id.clone()).len();
        let both = core.sync_create_invite(photos.id.clone(), SyncRole::ReadWrite, 1, 7, Some(fam.id.clone())).unwrap();
        assert_eq!((both.channel_id.as_deref(), both.channel_name.as_deref()), (Some(fam.id.as_str()), Some("Family")));
        assert_eq!(core.sync_invites(fam.id.clone()).len(), n_ch + 1, "the channel lists its half");
        let info = core.sync_parse_link(both.link.clone()).unwrap();
        assert_eq!(info.channel_name.as_deref(), Some("Family"));
        let e = core.chat_join(both.link.clone()).unwrap_err().to_string();
        assert!(e.contains("This is a folder link: add it under Folder Sync."), "{e}");
        let joined = core.sync_join(both.link.clone(), "/tmp/seedwell-mock/Photos 2".into()).unwrap();
        let linked = joined.channel_id.clone().unwrap();
        assert!(core.chat_channels().iter().any(|c| c.id == linked), "its channel is joined too");
        assert!(core.sync_parse_link(both.link.clone()).unwrap().channel_joined);
        core.sync_remove(joined.id, false).unwrap();
        core.sync_revoke_invite(photos.id.clone(), both.id.clone()).unwrap();
        assert!(core.sync_invites(fam.id.clone())[0].revoked, "revoking it revokes the channel's half");
        assert!(core.sync_set_channel(photos.id.clone(), Some("nope".into())).is_err());
        core.sync_set_channel(photos.id.clone(), None).unwrap();
        assert_eq!(core.sync_snapshot().folders.into_iter().find(|f| f.id == photos.id).unwrap().channel_id, None);
        assert!(core.sync_create_invite(photos.id.clone(), SyncRole::ReadWrite, 1, 7, Some("nope".into())).is_err());
        let new = core.chat_new("Plans".into(), false).unwrap();
        assert_eq!((new.role, new.members, new.agents), (SyncRole::Owner, 1, false));
        core.chat_leave(new.id).unwrap();
        let reader = s_folder(&core, SyncRole::ReadOnly);
        assert!(core.sync_create_invite(reader, SyncRole::ReadOnly, 1, 7, None).is_err(), "a reader cannot share");
        assert!(matches!(core.sync_join("nope".into(), String::new()), Err(CoreError::Failed { .. })));
        let r = core.sync_rename(f.id.clone(), "Notebook".into()).unwrap();
        assert_eq!(r.path, "/tmp/seedwell-mock/Notebook"); // portable: the mock renames with "/" on every system
        assert!(core.sync_rename(f.id.clone(), ".hidden".into()).is_err());
        let m = core.sync_move(f.id.clone(), "/tmp/elsewhere/Notebook".into()).unwrap();
        assert_eq!(m.path, "/tmp/elsewhere/Notebook");
        core.sync_pause(f.id.clone(), true).unwrap();
        assert_eq!(core.sync_snapshot().folders.iter().find(|x| x.id == f.id).unwrap().state, SyncState::Paused);
        core.sync_rescan(f.id.clone()).unwrap();
        assert_eq!(core.sync_remove(f.id.clone(), true).unwrap(), None, "not on disk: nothing to move");
        assert_eq!(core.sync_snapshot().folders.len(), n + 1, "the joined one stays");
        let e = core.sync_remove(f.id.clone(), false).unwrap_err();
        assert_eq!(e.to_string(), concat!("This folder is no longer synced on this ", seedwell_platform::computer!(), "."));
        let mut st = core.sync_settings();
        assert!(st.lan_discovery && st.relay_own_devices && !st.relay_everyone && st.port > 0);
        st.device_name = "Desk".into();
        st.up_limit = 2_000_000;
        core.set_sync_settings(st.clone()).unwrap();
        assert_eq!(core.sync_settings(), st);
        assert_eq!(core.sync_snapshot().device_name, "Desk");
        assert!(std::path::Path::new(&core.sync_default_location()).ends_with("Seedwell"));
    }

    #[test]
    fn the_real_core_runs_folder_sync() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        // SAFETY: set before the core starts any thread; nothing else here reads the environment.
        unsafe { std::env::set_var("HOME", home.path()) };
        let dir = work.path().join("state");
        let store = crate::SettingsStore::new(&dir);
        let mut st = store.load_settings();
        st.folders.download_dir = work.path().join("done").display().to_string();
        st.folders.incomplete_dir = work.path().join("incomplete").display().to_string();
        st.folders.watch.clear();
        st.folders.torrent_after_add = crate::TorrentFileAction::Leave;
        st.network.port_mapping = false;
        st.network.dht = false;
        store.save_settings_since(&store.load_settings(), &st).unwrap();
        let core = Core::new(crate::CoreOptions { config_dir: dir.display().to_string(), mock: false, allow_loopback_trackers: false, forbidden_root: None }).unwrap();
        let t0 = Instant::now();
        while !core.sync_snapshot().running {
            assert!(t0.elapsed().as_secs() < 20, "sync did not start: {:?}", core.sync_snapshot().problem);
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let s = core.sync_snapshot();
        assert!(s.port > 0 && !s.device_id.is_empty() && s.folders.is_empty());
        // Keys are in the state folder's own store without a vault, never in sync.toml: on Windows DPAPI-sealed files
        // in `sync/vault` (the plain file is not made), elsewhere the 0600 file.
        let (vault, plain) = (dir.join("sync/vault"), dir.join("sync/secrets"));
        if cfg!(windows) {
            assert!(std::fs::read_dir(&vault).is_ok_and(|mut d| d.next().is_some()), "the keys are sealed in sync/vault");
            assert!(!plain.exists(), "no plain file next to the vault");
        } else {
            assert!(plain.exists() && !vault.exists(), "the keys are in the 0600 file");
        }

        let docs = work.path().join("Docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("a.txt"), b"hello").unwrap();
        let f = core.sync_add_folder(docs.display().to_string()).unwrap();
        assert_eq!((f.name.as_str(), f.access), ("Docs", SyncAccess::ReadWrite));
        assert!(docs.join(".seedwell").is_dir());
        let toml = std::fs::read_to_string(dir.join("sync.toml")).unwrap();
        assert_eq!(f.role, SyncRole::Owner);
        let inv = core.sync_create_invite(f.id.clone(), SyncRole::ReadWrite, 1, 7, None).unwrap();
        let link = inv.link.clone();
        assert!(!toml.contains(&link[16..]), "no link in sync.toml");
        let info = core.sync_parse_link(link.clone()).unwrap();
        assert!(info.already_synced && info.name.as_deref() == Some("Docs"));
        assert_eq!(core.sync_invites(f.id.clone())[0].id, inv.id);
        let members = core.sync_members(f.id.clone());
        assert_eq!(members.len(), 1);
        assert!(members[0].is_me && members[0].role == SyncRole::Owner && members[0].online);
        assert!(core.sync_set_role(f.id.clone(), members[0].device_id.clone(), SyncRole::ReadOnly).is_err(), "the only owner stays one");
        // A channel, through the same calls.
        let ch = core.chat_new("Plans".into(), false).unwrap();
        assert_eq!((ch.role, ch.agents, ch.members, ch.online), (SyncRole::Owner, false, 1, 1));
        let m = core.chat_send(ch.id.clone(), None, "hello".into(), None).unwrap();
        assert_eq!((m.is_me, m.kind, m.agent.clone()), (true, SyncMessageKind::Text, None));
        assert_eq!(core.chat_messages(ch.id.clone(), None, None, 10), vec![m.clone()]);
        let t = core.chat_new_topic(ch.id.clone(), "Plans for May".into()).unwrap();
        let in_t = core.chat_send(ch.id.clone(), Some(t.id.clone()), "first".into(), None).unwrap();
        assert_eq!(core.chat_messages(ch.id.clone(), Some(t.id.clone()), None, 10), vec![in_t]);
        assert_eq!(core.chat_messages(ch.id.clone(), None, None, 10).len(), 1, "General keeps its own");
        assert_eq!(core.chat_topics(ch.id.clone())[0].messages, 1);
        assert!(core.chat_send_direct(core.sync_snapshot().device_id, "me".into(), None).is_err());
        assert!(core.chat_directs().is_empty());
        let chat_link = core.sync_create_invite(ch.id.clone(), SyncRole::ReadOnly, 1, 7, None).unwrap().link;
        let info = core.chat_parse_link(chat_link).unwrap();
        assert!(info.already_synced && info.folder_id == ch.id && info.role == SyncRole::ReadOnly);
        // One link for the folder and the channel.
        let both = core.sync_create_invite(f.id.clone(), SyncRole::ReadWrite, 2, 3, Some(ch.id.clone())).unwrap();
        assert_eq!((both.channel_id.clone(), both.channel_name.as_deref()), (Some(ch.id.clone()), Some("Plans")));
        assert_eq!(core.sync_snapshot().folders[0].channel_id, Some(ch.id.clone()), "the folder goes with it");
        let info = core.sync_parse_link(both.link.clone()).unwrap();
        assert!(info.already_synced && info.channel_joined && info.channel_name.as_deref() == Some("Plans"));
        let half = core.sync_invites(ch.id.clone()).into_iter().find(|i| i.max_uses == 2).unwrap();
        assert_eq!((half.role, half.expires_s), (SyncRole::ReadWrite, both.expires_s));
        let e = core.chat_join(both.link.clone()).unwrap_err().to_string();
        assert!(e.contains("This is a folder link: add it under Folder Sync."), "{e}");
        core.sync_revoke_invite(f.id.clone(), both.id.clone()).unwrap();
        assert!(core.sync_invites(ch.id.clone()).into_iter().find(|i| i.id == half.id).unwrap().revoked);
        assert!(core.sync_set_channel(f.id.clone(), Some(f.id.clone())).is_err(), "a folder is not a channel");
        core.sync_set_channel(f.id.clone(), None).unwrap();
        assert_eq!(core.sync_snapshot().folders[0].channel_id, None);
        assert_eq!(core.sync_members(ch.id.clone()).len(), 1);
        core.chat_set_agents(ch.id.clone(), true).unwrap();
        assert!(core.chat_set_wake_command(ch.id.clone(), Some("cat\nrm".into())).is_err(), "one line");
        assert!(core.chat_channels()[0].agents);
        let yes_link = core.sync_create_invite(ch.id.clone(), SyncRole::ReadWrite, 1, 7, None).unwrap().link;
        assert!(yes_link.contains("&agents=yes"), "a Yes channel's link says so: {yes_link}");
        core.chat_leave(ch.id).unwrap();
        assert!(core.chat_channels().is_empty());
        let e = core.sync_set_share_until(f.id.clone(), 1).unwrap_err();
        assert!(e.to_string().contains("Pick an end in the future."), "{e}");
        let end = now_s() + 3 * 86_400;
        core.sync_set_share_until(f.id.clone(), end).unwrap();
        assert_eq!(core.sync_snapshot().folders[0].share_until_s, Some(end));
        core.sync_set_share_until(f.id.clone(), 0).unwrap();
        assert_eq!(core.sync_snapshot().folders[0].share_until_s, None);
        let e = core.sync_join(link, work.path().join("Again").display().to_string()).unwrap_err();
        assert!(e.to_string().contains("already synced"), "{e}");
        assert!(core.sync_add_folder(home.path().join("x").display().to_string()).is_err(), "never the real home under test");

        let r = core.sync_rename(f.id.clone(), "Papers".into()).unwrap();
        assert_eq!(r.path, work.path().join("Papers").display().to_string());
        assert!(work.path().join("Papers/a.txt").exists() && !docs.exists());
        core.sync_pause(f.id.clone(), true).unwrap();
        assert_eq!(core.sync_snapshot().folders[0].state, SyncState::Paused);
        core.sync_pause(f.id.clone(), false).unwrap();
        core.sync_rescan(f.id.clone()).unwrap();
        assert!(core.sync_conflicts(f.id.clone()).is_empty());

        let mut st = core.sync_settings();
        assert!(!st.default_device_name.is_empty());
        st.device_name = "Test Mac".into();
        st.down_limit = 1024 * 1024;
        core.set_sync_settings(st).unwrap();
        let back = core.sync_settings();
        assert_eq!((back.device_name.as_str(), back.down_limit), ("Test Mac", 1024 * 1024));
        assert_eq!(core.sync_snapshot().device_name, "Test Mac");
        assert_eq!(core.sync_default_location(), home.path().join("Seedwell").display().to_string());

        // Removed with its files: the folder goes to the Trash (the QA one: a test never uses the real Trash).
        let bin = work.path().join("bin");
        // SAFETY: nextest runs each test in a process of its own; the core reads it only during the removal.
        unsafe { std::env::set_var("SEEDWELL_QA_TRASH_DIR", &bin) };
        assert_eq!(core.sync_remove(f.id.clone(), true).unwrap(), None);
        assert!(bin.join("Papers/a.txt").is_file() && !work.path().join("Papers").exists(), "in the Trash");
        assert!(core.sync_snapshot().folders.is_empty());
        assert!(core.sync_create_invite(f.id, SyncRole::ReadOnly, 1, 7, None).is_err());
        assert!(core.shutdown(5).finished);
    }
}
